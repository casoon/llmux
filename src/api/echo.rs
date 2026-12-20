//! Eingebauter Echo-/Demo-Provider (keine Cloud, kein API-Key).

use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};

use super::pipeline::{PluginCtx, PluginPipeline, PluginOutcome};
use super::{extract_user_text, truncate, AppState, Plan, SemanticCache};
use crate::config::ModelEntry;

/// Synthetische Antwort des eingebauten Echo-/Demo-Providers (kein HTTP). Baut eine
/// OpenAI-Completion (oder SSE bei `stream`) und läuft durch dieselben post-Hooks
/// (Cache-Store + Logging) wie eine echte Erfolgsantwort.
#[allow(clippy::too_many_arguments)]
pub(super) fn echo_respond(
    state: &Arc<AppState>,
    entry: &ModelEntry,
    plan: &Plan,
    task_key: &str,
    tool: &str,
    session: &Option<String>,
    used_fallback: bool,
    is_stream: bool,
    input_tokens: u64,
    attempts: u32,
    trail: Vec<Value>,
    cache_key: Option<String>,
    semantic: Option<SemanticCache>,
    started: Instant,
    body: &Value,
) -> Response {
    let trail_json = serde_json::to_string(&trail).ok();
    let user = extract_user_text(body, 1);
    let snippet = truncate(user.trim(), 160);
    let content = format!(
        "llmux demo · echo provider.\nRouted to {}/{} (tier {}, task: {}). No external call \
         was made — this is a synthetic response so you can see routing and the dashboard \
         end-to-end.\n\nYour message: \"{}\"",
        entry.provider,
        entry.model,
        plan.tier,
        task_key,
        if snippet.is_empty() { "(empty)" } else { &snippet }
    );
    let prompt_tokens = input_tokens.max(1);
    let completion_tokens = (content.len() as u64).div_ceil(4);
    let real_cost = entry.est_cost(prompt_tokens, completion_tokens);
    let created = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let (response, body_str) = if is_stream {
        let delta = json!({
            "id": "chatcmpl-echo", "object": "chat.completion.chunk", "created": created,
            "model": entry.model,
            "choices": [{ "index": 0, "delta": { "role": "assistant", "content": content }, "finish_reason": null }]
        });
        let done = json!({
            "id": "chatcmpl-echo", "object": "chat.completion.chunk", "created": created,
            "model": entry.model,
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
            "usage": { "prompt_tokens": prompt_tokens, "completion_tokens": completion_tokens, "total_tokens": prompt_tokens + completion_tokens }
        });
        let sse = format!("data: {delta}\n\ndata: {done}\n\ndata: [DONE]\n\n");
        let resp = (
            StatusCode::OK,
            [("content-type", "text/event-stream"), ("x-llmux-echo", "1")],
            sse.clone(),
        )
            .into_response();
        (resp, Some(sse))
    } else {
        let payload = json!({
            "id": "chatcmpl-echo", "object": "chat.completion", "created": created,
            "model": entry.model,
            "choices": [{ "index": 0, "message": { "role": "assistant", "content": content }, "finish_reason": "stop" }],
            "usage": { "prompt_tokens": prompt_tokens, "completion_tokens": completion_tokens, "total_tokens": prompt_tokens + completion_tokens }
        });
        let s = serde_json::to_string(&payload).ok();
        let resp = (StatusCode::OK, [("x-llmux-echo", "1")], Json(payload)).into_response();
        (resp, s)
    };

    let out = PluginOutcome {
        status: 200,
        used_fallback,
        degraded: plan.degraded,
        estimated_tokens: input_tokens,
        prompt_tokens,
        completion_tokens,
        estimated_cost_usd: entry.est_cost(input_tokens, plan.expected_output),
        real_cost_usd: real_cost,
        attempts,
        attempt_trail: trail_json,
        stop_reason: Some("stop".into()),
        error: None,
        tool_call_present: false,
        body: body_str,
    };
    let ctx = PluginCtx {
        state,
        entry,
        task_key,
        tool,
        session,
        project: &plan.project,
        skill: &plan.skill,
        tier: plan.tier,
        pressure: plan.pressure,
        forced: plan.forced,
        tools_expected: plan.tools_expected,
        expected_output: plan.expected_output,
        input_tokens,
        cached_prefix_tokens: 0,
        max_cost: None,
        cache_key: cache_key.as_ref(),
        semantic: semantic.as_ref(),
        is_stream,
        started,
    };
    PluginPipeline::default().run_post(&ctx, &out);

    tracing::info!(task = task_key, model = %entry.model, "echo response");
    response
}
