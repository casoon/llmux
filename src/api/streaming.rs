//! SSE-Streaming-Passthrough, Live-Anthropic-SSE-Übersetzung und Stream-Cache-Replay.

use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use axum::{
    body::Body,
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use futures_util::StreamExt;
use serde_json::{json, Value};

use super::pipeline::{PluginCtx, PluginOutcome, PluginPipeline};
use super::{response_has_tool_call, AppState};
use crate::config::{ModelEntry, ProviderKind};
use crate::logging::RequestLog;
use crate::{cost, providers};


/// Eigentümer-Kontext für das verzögerte Logging/Caching einer Streaming-Antwort,
/// die nach Rückkehr des Handlers weiter gepollt wird.
pub(super) struct StreamCtx {
    pub(super) entry: ModelEntry,
    pub(super) tier: u8,
    pub(super) degraded: bool,
    pub(super) pressure: f64,
    pub(super) expected_output: u64,
    pub(super) task_key: String,
    pub(super) tool: String,
    pub(super) session: Option<String>,
    pub(super) used_fallback: bool,
    pub(super) forced: bool,
    pub(super) project: Option<String>,
    pub(super) skill: Option<String>,
    pub(super) tools_expected: bool,
    pub(super) input_tokens: u64,
    pub(super) attempts: u32,
    pub(super) trail_json: Option<String>,
    pub(super) cache_key: Option<String>,
    pub(super) started: Instant,
}

const MAX_STREAM_CACHE_BYTES: usize = 2 * 1024 * 1024;

/// Baut die SSE-Antwort: leitet jeden Chunk durch, parst Usage/finish_reason
/// inkrementell und puffert Bytes nur, wenn Caching aktiv ist (gedeckt auf 2 MiB).
/// Für native Anthropic-Provider wird der SSE-Stream live ins OpenAI-Format übersetzt.
pub(super) fn stream_response(
    app: Arc<AppState>,
    resp: reqwest::Response,
    status: StatusCode,
    ctx: StreamCtx,
) -> Response {
    let is_anthropic = app.cfg.provider_kind(&ctx.entry.provider) == ProviderKind::Anthropic;
    let want_cache = ctx.cache_key.is_some();
    let created = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let anth_state = providers::AnthropicStreamState {
        created,
        model: ctx.entry.model.clone(),
        ..Default::default()
    };

    struct StreamAcc {
        line_buf: String,
        cache_buf: Vec<u8>,
        cache_overflow: bool,
        want_cache: bool,
        is_anthropic: bool,
        anth: providers::AnthropicStreamState,
        prompt_tokens: Option<u64>,
        completion_tokens: Option<u64>,
        cached_tokens: u64,
        finish_reason: Option<String>,
    }

    let init = (
        Box::pin(resp.bytes_stream()),
        StreamAcc {
            line_buf: String::new(),
            cache_buf: Vec::new(),
            cache_overflow: false,
            want_cache,
            is_anthropic,
            anth: anth_state,
            prompt_tokens: None,
            completion_tokens: None,
            cached_tokens: 0,
            finish_reason: None,
        },
        app,
        ctx,
        false,
    );

    let stream = futures_util::stream::unfold(
        init,
        |(mut up, mut acc, app, ctx, finished)| async move {
            if finished {
                return None;
            }
            match up.next().await {
                Some(Ok(chunk)) => {
                    let out_bytes: Vec<u8> = if acc.is_anthropic {
                        acc.line_buf.push_str(&String::from_utf8_lossy(&chunk));
                        let mut translated = String::new();
                        while let Some(pos) = acc.line_buf.find('\n') {
                            let line = acc.line_buf[..pos].trim_end_matches('\r').to_string();
                            acc.line_buf.drain(..=pos);
                            if let Some(data) = line.trim_start().strip_prefix("data:") {
                                let data = data.trim();
                                if let Ok(v) = serde_json::from_str::<Value>(data) {
                                    for sse_line in providers::translate_anthropic_sse_event(&mut acc.anth, &v) {
                                        update_usage_from_sse_line(
                                            &sse_line,
                                            &mut acc.prompt_tokens,
                                            &mut acc.completion_tokens,
                                            &mut acc.cached_tokens,
                                            &mut acc.finish_reason,
                                        );
                                        translated.push_str(&sse_line);
                                    }
                                }
                            }
                        }
                        translated.into_bytes()
                    } else {
                        acc.line_buf.push_str(&String::from_utf8_lossy(&chunk));
                        while let Some(pos) = acc.line_buf.find('\n') {
                            let line = acc.line_buf[..pos].to_string();
                            acc.line_buf.drain(..=pos);
                            update_usage_from_sse_line(
                                &line,
                                &mut acc.prompt_tokens,
                                &mut acc.completion_tokens,
                                &mut acc.cached_tokens,
                                &mut acc.finish_reason,
                            );
                        }
                        chunk.to_vec()
                    };

                    if acc.want_cache && !acc.cache_overflow {
                        if acc.cache_buf.len() + out_bytes.len() <= MAX_STREAM_CACHE_BYTES {
                            acc.cache_buf.extend_from_slice(&out_bytes);
                        } else {
                            acc.cache_buf.clear();
                            acc.cache_overflow = true;
                        }
                    }

                    Some((
                        Ok::<_, reqwest::Error>(axum::body::Bytes::from(out_bytes)),
                        (up, acc, app, ctx, false),
                    ))
                }
                Some(Err(e)) => {
                    finalize_stream(
                        &app,
                        &ctx,
                        acc.prompt_tokens,
                        acc.completion_tokens,
                        acc.cached_tokens,
                        acc.finish_reason.clone(),
                        None,
                        Some(e.to_string()),
                    );
                    Some((Err(e), (up, acc, app, ctx, true)))
                }
                None => {
                    let cached_body = (acc.want_cache && !acc.cache_overflow)
                        .then(|| String::from_utf8_lossy(&acc.cache_buf).into_owned());
                    finalize_stream(
                        &app,
                        &ctx,
                        acc.prompt_tokens,
                        acc.completion_tokens,
                        acc.cached_tokens,
                        acc.finish_reason,
                        cached_body,
                        None,
                    );
                    None
                }
            }
        },
    );

    Response::builder()
        .status(status)
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(stream))
        .unwrap()
}

fn update_usage_from_sse_line(
    line: &str,
    prompt: &mut Option<u64>,
    completion: &mut Option<u64>,
    cached: &mut u64,
    finish: &mut Option<String>,
) {
    let Some(payload) = line.trim_start().strip_prefix("data:") else {
        return;
    };
    let payload = payload.trim();
    if payload == "[DONE]" || payload.is_empty() {
        return;
    }
    let Ok(v) = serde_json::from_str::<Value>(payload) else {
        return;
    };
    if let Some(p) = v.pointer("/usage/prompt_tokens").and_then(Value::as_u64) {
        *prompt = Some(p);
    }
    if let Some(c) = v.pointer("/usage/completion_tokens").and_then(Value::as_u64) {
        *completion = Some(c);
    }
    let ct = cost::extract_cached_tokens(&v);
    if ct > 0 {
        *cached = ct;
    }
    if let Some(f) = v.pointer("/choices/0/finish_reason").and_then(Value::as_str) {
        *finish = Some(f.to_string());
    }
}

/// Loggt den abgeschlossenen Stream und legt bei Erfolg (und Cache-Limit nicht
/// überschritten) die vollständige SSE-Antwort im Cache ab.
#[allow(clippy::too_many_arguments)]
fn finalize_stream(
    app: &AppState,
    ctx: &StreamCtx,
    pt: Option<u64>,
    ct: Option<u64>,
    cached_read: u64,
    finish: Option<String>,
    cached_body: Option<String>,
    stream_err: Option<String>,
) {
    let prompt_tokens = pt.unwrap_or(ctx.input_tokens);
    let completion_tokens = ct.unwrap_or(0);
    let tool_call_present = finish.as_deref() == Some("tool_calls");
    let cached_clamped = cached_read.min(prompt_tokens);
    let billed_frac = app.cfg.prompt_cache_billed_fraction(&ctx.entry.provider);
    let eff_prompt = (prompt_tokens - cached_clamped) as f64 + cached_clamped as f64 * billed_frac;
    let real_cost = ctx.entry.est_cost(eff_prompt.round() as u64, completion_tokens);

    let out = PluginOutcome {
        status: if stream_err.is_some() { StatusCode::BAD_GATEWAY.as_u16() } else { 200 },
        used_fallback: ctx.used_fallback,
        degraded: ctx.degraded,
        estimated_tokens: ctx.input_tokens,
        prompt_tokens,
        completion_tokens,
        estimated_cost_usd: ctx.entry.est_cost(ctx.input_tokens, ctx.expected_output),
        real_cost_usd: real_cost,
        attempts: ctx.attempts,
        attempt_trail: ctx.trail_json.clone(),
        stop_reason: finish,
        error: stream_err,
        tool_call_present,
        body: cached_body,
    };
    let pctx = PluginCtx {
        state: app,
        entry: &ctx.entry,
        task_key: &ctx.task_key,
        tool: &ctx.tool,
        session: &ctx.session,
        project: &ctx.project,
        skill: &ctx.skill,
        tier: ctx.tier,
        pressure: ctx.pressure,
        forced: ctx.forced,
        tools_expected: ctx.tools_expected,
        expected_output: ctx.expected_output,
        input_tokens: ctx.input_tokens,
        cached_prefix_tokens: 0,
        max_cost: None,
        cache_key: ctx.cache_key.as_ref(),
        semantic: None,
        is_stream: true,
        started: ctx.started,
    };
    PluginPipeline::default().run_post(&pctx, &out);
}

/// Extrahiert prompt-/completion_tokens und finish_reason aus einer SSE-Antwort.
/// Der letzte `data:`-Chunk mit `usage` gewinnt (include_usage liefert ihn am Ende).
pub(super) fn parse_stream_usage(acc: &[u8]) -> (Option<u64>, Option<u64>, Option<String>) {
    let text = String::from_utf8_lossy(acc);
    let mut prompt = None;
    let mut completion = None;
    let mut finish = None;
    for line in text.lines() {
        let Some(payload) = line.trim_start().strip_prefix("data:") else {
            continue;
        };
        let payload = payload.trim();
        if payload == "[DONE]" {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(payload) else {
            continue;
        };
        if let Some(p) = v.pointer("/usage/prompt_tokens").and_then(Value::as_u64) {
            prompt = Some(p);
        }
        if let Some(c) = v.pointer("/usage/completion_tokens").and_then(Value::as_u64) {
            completion = Some(c);
        }
        if let Some(f) = v.pointer("/choices/0/finish_reason").and_then(Value::as_str) {
            finish = Some(f.to_string());
        }
    }
    (prompt, completion, finish)
}

/// Cache-Treffer für eine Streaming-Anfrage: gespeicherte SSE als Stream zurückspielen.
pub(super) fn cache_hit_stream_response(ctx: &PluginCtx, cached: String) -> Response {
    let (pt, ct, finish) = parse_stream_usage(cached.as_bytes());
    let _ = ctx.state.store.insert(&RequestLog {
        tool: ctx.tool.into(),
        session: ctx.session.clone(),
        task_type: ctx.task_key.into(),
        model: ctx.entry.model.clone(),
        provider: ctx.entry.provider.clone(),
        tier: ctx.tier,
        budget_pressure: ctx.pressure,
        prompt_tokens: pt.unwrap_or(0),
        completion_tokens: ct.unwrap_or(0),
        latency_ms: ctx.started.elapsed().as_millis() as u64,
        status: 200,
        cache_hit: true,
        forced: ctx.forced,
        project: ctx.project.clone(),
        skill: ctx.skill.clone(),
        tools_expected: ctx.tools_expected,
        tool_call_present: finish.as_deref() == Some("tool_calls"),
        ..Default::default()
    });

    tracing::info!(task = ctx.task_key, model = %ctx.entry.model, "cache hit (stream)");
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .header("x-llmux-cache", "hit")
        .body(Body::from(cached))
        .unwrap()
}

pub(super) fn cache_hit_response(ctx: &PluginCtx, cached: String) -> Response {
    let payload: Value = serde_json::from_str(&cached).unwrap_or_else(|_| json!({}));
    let prompt_tokens = payload.pointer("/usage/prompt_tokens").and_then(Value::as_u64).unwrap_or(0);
    let completion_tokens = payload.pointer("/usage/completion_tokens").and_then(Value::as_u64).unwrap_or(0);

    let _ = ctx.state.store.insert(&RequestLog {
        tool: ctx.tool.into(),
        session: ctx.session.clone(),
        task_type: ctx.task_key.into(),
        model: ctx.entry.model.clone(),
        provider: ctx.entry.provider.clone(),
        tier: ctx.tier,
        budget_pressure: ctx.pressure,
        prompt_tokens,
        completion_tokens,
        latency_ms: ctx.started.elapsed().as_millis() as u64,
        status: 200,
        cache_hit: true,
        forced: ctx.forced,
        project: ctx.project.clone(),
        skill: ctx.skill.clone(),
        tools_expected: ctx.tools_expected,
        tool_call_present: response_has_tool_call(&payload),
        ..Default::default()
    });

    tracing::info!(task = ctx.task_key, model = %ctx.entry.model, "cache hit");
    (
        StatusCode::OK,
        [("x-llmux-cache", "hit")],
        Json(payload),
    )
        .into_response()
}
