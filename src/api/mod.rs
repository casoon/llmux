//! HTTP-Layer: OpenAI-kompatibler Endpoint + State + dynamische Request-Pipeline
//! mit Cache, Retry/Fehlerklassifikation und Per-Request-Overrides.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::{
    body::Body,
    extract::State,
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};

use crate::config::{Config, ModelEntry, Profile, ProviderKind, RetryConfig};
use crate::logging::{RequestLog, Store};
use crate::router::{self, SelectError, SelectInput, SessionStore};
mod dashboard;
mod echo;
mod pipeline;
mod stats;
mod streaming;
#[cfg(test)]
mod tests;

use dashboard::serve_dashboard;
use echo::echo_respond;
use pipeline::{PluginCtx, PluginOutcome, PluginPipeline};
use stats::{
    stats_budget_series, stats_latency, stats_models, stats_overview, stats_policy,
    stats_projects, stats_quality, stats_requests,
};
use streaming::{cache_hit_response, stream_response, StreamCtx};
#[cfg(test)]
use pipeline::Plugin;
#[cfg(test)]
use streaming::parse_stream_usage;

use crate::{cache, classifier, cost, privacy, providers};

pub struct AppState {
    pub cfg: Config,
    pub http: reqwest::Client,
    pub store: Store,
    pub sessions: SessionStore,
    pub skill_sessions: crate::skills::SkillSessionStore,
    pub breakers: router::CircuitBreaker,
}

/// Routing-Metadaten, unabhängig davon ob dynamisch gewählt oder per Header erzwungen.
#[derive(Debug)]
pub(self) struct Plan {
    chain: Vec<ModelEntry>,
    tier: u8,
    degraded: bool,
    pressure: f64,
    expected_output: u64,
    /// Modell wurde per Override erzwungen (Policy-Dimension, #28).
    forced: bool,
    /// Aufgelöster Projekt-Scope-Name aus `x-llmux-project` (für Logging, #33).
    project: Option<String>,
    /// Der Request erwartete Tool-Calling (Qualitätssignal, #29).
    tools_expected: bool,
    /// Aktiver Skill-Name (aus Header, Session oder Config-Default), für Logging.
    skill: Option<String>,
}

/// Daten für den Semantic-Cache-Store (#14): unter welchem Modell-Scope und mit welchem
/// Query-Embedding eine erfolgreiche Antwort abgelegt wird. `None` = Semantic-Cache aus.
pub(self) struct SemanticCache {
    scope: String,
    embedding: Vec<f32>,
}

/// Klassifikation eines Provider-Fehlers für die Retry-/Fallback-Strategie.
enum Outcome {
    Transient,    // 5xx/408 -> gleicher Key erneut (mit Backoff), dann nächstes Modell
    KeyExhausted, // 401/402/403/429 -> nächster Key, dann nächstes Modell
    BadRequest,   // sonstige 4xx -> Abbruch, kein Fallback (Request ist fehlerhaft)
}

pub fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .route("/v1/models", get(list_models))
        .route("/v1/chat/completions", post(chat_completions))
        .route("/v1/messages", post(anthropic_messages))
        .route("/v1/responses", post(openai_responses))
        // Read-only Stats-API (#18) — gleicher llmux_key wie der Proxy.
        .route("/api/stats/overview", get(stats_overview))
        .route("/api/stats/requests", get(stats_requests))
        .route("/api/stats/models", get(stats_models))
        .route("/api/stats/policy", get(stats_policy))
        .route("/api/stats/projects", get(stats_projects))
        .route("/api/stats/quality", get(stats_quality))
        .route("/api/stats/latency", get(stats_latency))
        .route("/api/stats/budget-series", get(stats_budget_series))
        .with_state(state)
        // Fallback: das eingebettete Dashboard. Registriert NACH /healthz, /v1/* und
        // /api/* — diese behalten Vorrang, nur unbelegte Pfade landen hier. (#20)
        .fallback(serve_dashboard)
}


/// OpenAI-kompatible Modellliste (`GET /v1/models`): Katalogmodelle, konfigurierte
/// Aliase und der virtuelle Eintrag `auto` für dynamisches Routing.
async fn list_models(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if !check_auth(&state.cfg, &headers) {
        return error_response(StatusCode::UNAUTHORIZED, "ungültiger oder fehlender API-Key");
    }
    let created = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut data: Vec<Value> = Vec::new();
    data.push(json!({
        "id": "auto",
        "object": "model",
        "created": created,
        "owned_by": "llmux"
    }));
    for m in &state.cfg.models {
        data.push(json!({
            "id": format!("{}/{}", m.provider, m.model),
            "object": "model",
            "created": created,
            "owned_by": m.provider,
        }));
    }
    for alias in state.cfg.aliases.keys() {
        data.push(json!({
            "id": alias,
            "object": "model",
            "created": created,
            "owned_by": "llmux-alias",
        }));
    }
    Json(json!({ "object": "list", "data": data })).into_response()
}

/// Nativer Anthropic-Ingress (`POST /v1/messages`, z. B. für Claude Code).
/// Übersetzt Request/Response zwischen Anthropic `/messages` und der internen Pipeline.
async fn anthropic_messages(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    // Anthropic-Clients senden den Key oft über `x-api-key` statt `Authorization: Bearer`.
    let mut auth_headers = headers.clone();
    if !auth_headers.contains_key(header::AUTHORIZATION) {
        if let Some(key) = headers.get("x-api-key").cloned() {
            if let Ok(s) = key.to_str() {
                if let Ok(val) = axum::http::HeaderValue::from_str(&format!("Bearer {s}")) {
                    auth_headers.insert(header::AUTHORIZATION, val);
                }
            }
        }
    }
    if !check_auth(&state.cfg, &auth_headers) {
        return error_response(StatusCode::UNAUTHORIZED, "ungültiger oder fehlender API-Key");
    }

    let is_stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let mut openai_body = providers::from_anthropic_request(&body);
    if is_stream {
        if let Some(obj) = openai_body.as_object_mut() {
            obj.insert("stream".into(), json!(false));
        }
    }

    let resp = chat_completions(State(state), auth_headers, Json(openai_body)).await;
    if !resp.status().is_success() {
        return resp;
    }

    let status = resp.status();
    let Ok(bytes) = axum::body::to_bytes(resp.into_body(), 8 * 1024 * 1024).await else {
        return error_response(StatusCode::BAD_GATEWAY, "Antwort konnte nicht gelesen werden");
    };
    let Ok(oai) = serde_json::from_slice::<Value>(&bytes) else {
        return error_response(StatusCode::BAD_GATEWAY, "Antwort ist kein gültiges JSON");
    };
    let anth = providers::to_anthropic_response(&oai);

    if is_stream {
        let mut sse = String::new();
        sse.push_str(&format!(
            "event: message_start\ndata: {}\n\n",
            json!({ "type": "message_start", "message": {
                "id": anth["id"], "type": "message", "role": "assistant",
                "model": anth["model"], "content": [], "stop_reason": Value::Null,
                "usage": { "input_tokens": anth["usage"]["input_tokens"], "output_tokens": 0 }
            }})
        ));
        if let Some(blocks) = anth.get("content").and_then(Value::as_array) {
            for (idx, b) in blocks.iter().enumerate() {
                if b.get("type").and_then(Value::as_str) == Some("text") {
                    sse.push_str(&format!(
                        "event: content_block_start\ndata: {}\n\n",
                        json!({ "type": "content_block_start", "index": idx, "content_block": { "type": "text", "text": "" } })
                    ));
                    sse.push_str(&format!(
                        "event: content_block_delta\ndata: {}\n\n",
                        json!({ "type": "content_block_delta", "index": idx, "delta": { "type": "text_delta", "text": b["text"] } })
                    ));
                    sse.push_str(&format!(
                        "event: content_block_stop\ndata: {}\n\n",
                        json!({ "type": "content_block_stop", "index": idx })
                    ));
                } else {
                    sse.push_str(&format!(
                        "event: content_block_start\ndata: {}\n\n",
                        json!({ "type": "content_block_start", "index": idx, "content_block": b })
                    ));
                    sse.push_str(&format!(
                        "event: content_block_stop\ndata: {}\n\n",
                        json!({ "type": "content_block_stop", "index": idx })
                    ));
                }
            }
        }
        sse.push_str(&format!(
            "event: message_delta\ndata: {}\n\n",
            json!({ "type": "message_delta", "delta": { "stop_reason": anth["stop_reason"] }, "usage": { "output_tokens": anth["usage"]["output_tokens"] } })
        ));
        sse.push_str("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n");
        return Response::builder()
            .status(status)
            .header("content-type", "text/event-stream")
            .body(Body::from(sse))
            .unwrap();
    }

    (status, Json(anth)).into_response()
}

/// OpenAI Responses-API-Adapter (`POST /v1/responses`): bildet `instructions`/`input`
/// auf die bestehende Routing-/Governance-Pipeline ab und liefert ein Responses-Objekt.
async fn openai_responses(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    if !check_auth(&state.cfg, &headers) {
        return error_response(StatusCode::UNAUTHORIZED, "ungültiger oder fehlender API-Key");
    }

    let mut messages: Vec<Value> = Vec::new();
    if let Some(instr) = body.get("instructions").and_then(Value::as_str) {
        if !instr.is_empty() {
            messages.push(json!({ "role": "system", "content": instr }));
        }
    }
    match body.get("input") {
        Some(Value::String(s)) => messages.push(json!({ "role": "user", "content": s })),
        Some(Value::Array(items)) => {
            for item in items {
                if let Some(role) = item.get("role").and_then(Value::as_str) {
                    messages.push(json!({
                        "role": role,
                        "content": item.get("content").cloned().unwrap_or(json!(""))
                    }));
                } else {
                    messages.push(item.clone());
                }
            }
        }
        _ => {}
    }
    let mut oai_req = json!({ "messages": messages });
    let obj = oai_req.as_object_mut().unwrap();
    for k in ["model", "temperature", "top_p", "tools", "tool_choice"] {
        if let Some(v) = body.get(k) {
            obj.insert(k.into(), v.clone());
        }
    }
    if let Some(max_out) = body.get("max_output_tokens") {
        obj.insert("max_tokens".into(), max_out.clone());
    }

    let resp = chat_completions(State(state), headers, Json(oai_req)).await;
    if !resp.status().is_success() {
        return resp;
    }
    let status = resp.status();
    let Ok(bytes) = axum::body::to_bytes(resp.into_body(), 8 * 1024 * 1024).await else {
        return error_response(StatusCode::BAD_GATEWAY, "Antwort konnte nicht gelesen werden");
    };
    let Ok(oai) = serde_json::from_slice::<Value>(&bytes) else {
        return error_response(StatusCode::BAD_GATEWAY, "Antwort ist kein gültiges JSON");
    };
    let text = oai
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .unwrap_or("");
    let resp_obj = json!({
        "id": oai.get("id").cloned().unwrap_or_else(|| json!("resp_llmux")),
        "object": "response",
        "created_at": oai.get("created").cloned().unwrap_or_else(|| json!(0)),
        "status": "completed",
        "model": oai.get("model").cloned().unwrap_or_else(|| json!("")),
        "output": [{
            "type": "message",
            "role": "assistant",
            "status": "completed",
            "content": [{ "type": "output_text", "text": text, "annotations": [] }]
        }],
        "output_text": text,
        "usage": {
            "input_tokens": oai.pointer("/usage/prompt_tokens").and_then(Value::as_u64).unwrap_or(0),
            "output_tokens": oai.pointer("/usage/completion_tokens").and_then(Value::as_u64).unwrap_or(0),
            "total_tokens": oai.pointer("/usage/total_tokens").and_then(Value::as_u64).unwrap_or(0)
        }
    });
    (status, Json(resp_obj)).into_response()
}

async fn chat_completions(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(mut body): Json<Value>,
) -> Response {
    if !check_auth(&state.cfg, &headers) {
        return error_response(StatusCode::UNAUTHORIZED, "ungültiger oder fehlender API-Key");
    }

    let started = Instant::now();
    let tool = header(&headers, "x-llmux-tool").unwrap_or_else(|| "unknown".into());
    let session = header(&headers, "x-llmux-session");
    let project = header(&headers, "x-llmux-project");
    // Routing-Profil: Header vor Config-Default; unbekannte Werte fallen auf Default (#30).
    let profile = header(&headers, "x-llmux-profile")
        .and_then(|p| Profile::parse(&p))
        .unwrap_or(state.cfg.routing.default_profile);
    let is_stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);

    // Per-Request-Overrides. x-llmux-model erzwingt direkt (Alias wird aufgelöst);
    // das `model`-Feld des Requests erzwingt nur, wenn es ein definierter Alias ist
    // (sonst greift wie bisher die dynamische Auswahl).
    let force_model = match header(&headers, "x-llmux-model") {
        Some(m) => Some(state.cfg.resolve_alias(&m).unwrap_or(&m).to_string()),
        None => body
            .get("model")
            .and_then(Value::as_str)
            .and_then(|m| state.cfg.resolve_alias(m))
            .map(String::from),
    };
    let no_cache = header_bool(&headers, "x-llmux-no-cache");
    let no_fallback = header_bool(&headers, "x-llmux-no-fallback");
    let max_cost = header(&headers, "x-llmux-max-cost").and_then(|s| s.parse::<f64>().ok());

    // Skill-Injection: aktiven Skill bestimmen, ggf. in Session persistieren und
    // den Skill-Inhalt in den System-Prompt des Requests injizieren.
    let skill_header = header(&headers, "x-llmux-skill");
    let active_skill = crate::skills::resolve_skill(
        skill_header.as_deref(),
        session.as_deref(),
        &state.skill_sessions,
        state.cfg.skills.default.as_deref(),
    );
    if let Some(sid) = session.as_deref() {
        let stored = skill_header.as_deref().unwrap_or(active_skill.as_deref().unwrap_or("off"));
        state.skill_sessions.set(sid, stored);
    }
    if let Some(ref name) = active_skill {
        if let Some(content) = crate::skills::load_skill(&state.cfg.skills.directory, name) {
            crate::skills::inject_skill(&mut body, &content, &state.cfg.skills.inject_as);
        }
    }

    // Request verstehen
    let input_tokens = cost::estimate_request_tokens(&body);
    let cached_prefix_tokens = cost::estimate_cached_prefix_tokens(&body);
    let requires_tools = classifier::requires_tools(&body);
    // Aus dem Request abgeleitete Pflicht-Capabilities jenseits von Tools (#31).
    let req_capabilities = classifier::request_capabilities(&body);
    // Privacy prüft eine breitere Oberfläche (User-/Tool-Content + Tool-Schemas) als
    // die Keyword-Klassifikation, die nur die letzte(n) User-Message(s) betrachtet
    // (#22/#23). Privacy hat Vorrang und erzwingt private_sensitive (-> local_only).
    let task = if privacy::request_is_sensitive(
        &body,
        &state.cfg.privacy.block_cloud_patterns,
        state.cfg.privacy.scan_system,
    ) {
        classifier::TaskType::PrivateSensitive
    } else {
        let user_text = extract_user_text(&body, state.cfg.classifier.user_messages);
        // Optionaler LLM-Klassifikator (#13); fällt bei Fehler/Timeout auf die Regeln zurück.
        classifier::classify_with_llm(&state.http, state.cfg.classifier.llm.as_ref(), &user_text)
            .await
    };
    let task_key = task.as_key();

    // Plan bestimmen: erzwungenes Modell oder dynamische Auswahl
    let mut plan = match build_plan(&state, &force_model, task_key, requires_tools, &req_capabilities, input_tokens, cached_prefix_tokens, &session, &project, profile) {
        Ok(p) => p,
        Err(resp) => {
            log_failure(&state.store, &tool, &session, &project, task_key, input_tokens, "plan", resp.0.as_u16(), &resp.1, force_model.is_some());
            return error_response(resp.0, &resp.1);
        }
    };

    plan.skill = active_skill.clone();

    if no_fallback {
        plan.chain.truncate(1);
    }

    let primary = plan.chain[0].clone();

    // Cache-Voraussetzungen (opt-out per Header, History-Guard). Streaming-Antworten
    // werden separat gecacht (eigener Key-Suffix, SSE-Replay).
    let cacheable = state.cfg.cache.enabled
        && !no_cache
        && cache::conversation_len(&body) <= state.cfg.cache.max_conversation_messages;
    let cache_key = cacheable.then(|| {
        let k = cache::cache_key(&primary, &body);
        if is_stream {
            format!("{k}#stream")
        } else {
            k
        }
    });

    // Cross-cutting Pre-Hooks: Budget-Gate, dann Exact-Cache-Lookup (erster Halt gewinnt).
    // `ctx.semantic` ist hier None — der Semantic-Schritt folgt unten, weil er erst nach
    // einem Exact-Miss einen async Embedding-Fetch auslösen soll (Effizienz wie #14). (#15)
    let pipeline = PluginPipeline::default();
    let ctx = PluginCtx {
        state: &state,
        entry: &primary,
        task_key,
        tool: &tool,
        session: &session,
        project: &project,
        skill: &plan.skill,
        tier: plan.tier,
        pressure: plan.pressure,
        forced: force_model.is_some(),
        tools_expected: plan.tools_expected,
        expected_output: plan.expected_output,
        input_tokens,
        cached_prefix_tokens,
        max_cost,
        cache_key: cache_key.as_ref(),
        semantic: None,
        is_stream,
        started,
    };
    if let Some(resp) = pipeline.run_pre(&ctx) {
        return resp;
    }

    // Semantic-Cache (zweite Stufe, #14): erst nach bestandenem Budget-Gate und Exact-Miss
    // das Embedding holen (einziger async-Schritt), damit Exact-Treffer und Budget-
    // Ablehnungen keinen Embedding-Call kosten. Treffer schließt kurz; sonst wird das
    // Embedding für den CachePlugin-`post`-Store gemerkt.
    let semantic = if cacheable && !is_stream {
        match state.cfg.cache.semantic.as_ref().filter(|s| s.enabled) {
            Some(scfg) => {
                let text = extract_user_text(&body, usize::MAX);
                match cache::fetch_embedding(&state.http, scfg, &text).await {
                    Some(emb) => {
                        let scope = cache::semantic_scope(&primary);
                        if let Some(cached) =
                            state.store.semantic_cache_lookup(&scope, &emb, scfg.threshold)
                        {
                            return cache_hit_response(&ctx, cached);
                        }
                        Some(SemanticCache { scope, embedding: emb })
                    }
                    None => None,
                }
            }
            None => None,
        }
    } else {
        None
    };

    // `ctx` wird ab hier nicht mehr verwendet; seine Borrows (u. a. cache_key) enden, sodass
    // body/plan/cache_key/semantic ins Forwarding moven können.

    tracing::info!(
        task = task_key, tier = plan.tier, degraded = plan.degraded,
        tools = requires_tools, input_tokens,
        pressure = format!("{:.2}", plan.pressure),
        candidates = plan.chain.len(), forced = force_model.is_some(),
        project = project.as_deref().unwrap_or("-"),
        "routing"
    );

    forward_with_retries(&state, body, plan, task_key, &tool, &session, is_stream, input_tokens, cache_key, semantic, started).await
}

/// Baut den Plan: entweder erzwungenes Modell (Header) oder dynamische Auswahl.
#[allow(clippy::too_many_arguments)]
fn build_plan(
    state: &AppState,
    force_model: &Option<String>,
    task_key: &str,
    requires_tools: bool,
    req_capabilities: &[String],
    input_tokens: u64,
    cached_prefix_tokens: u64,
    session: &Option<String>,
    project: &Option<String>,
    profile: Profile,
) -> Result<Plan, (StatusCode, String)> {
    // Projekt-Scope auflösen (#33). Unbekannte Projektnamen ändern nichts.
    let profile_rules = project
        .as_deref()
        .and_then(|p| state.cfg.project_profile(p));

    if let Some(name) = force_model {
        let entry = state
            .cfg
            .models
            .iter()
            .find(|m| m.model == *name || format!("{}/{}", m.provider, m.model) == *name)
            .cloned()
            .ok_or((
                StatusCode::BAD_REQUEST,
                format!("erzwungenes Modell '{name}' nicht im Katalog"),
            ))?;

        // Ein erzwungenes Modell darf die günstigste-gültige Auswahl überspringen,
        // nicht aber die harten Sicherheits-/Fähigkeitsbedingungen des Selektors (#25).
        let rule = state.cfg.classification.get(task_key);
        let need_tools = requires_tools || rule.map(|r| r.require_tools).unwrap_or(false);
        // Projekt-Scope verschärft auch erzwungene Overrides (#33, konsistent zu #25/#28).
        let local_only =
            rule.map(|r| r.local_only).unwrap_or(false) || profile_rules.map(|p| p.local_only).unwrap_or(false);
        let expected_output = match rule {
            Some(r) => ((input_tokens as f64) * r.expected_output_ratio).ceil() as u64,
            None => input_tokens,
        };

        if !state
            .cfg
            .provider_ready_for_model(&entry.provider, &entry.model)
        {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("erzwungenes Modell '{name}': Provider '{}' nicht bereit oder kein nutzbarer Key", entry.provider),
            ));
        }
        // Geforderte Capabilities (Tools + Task-Regel + Request) auch bei Overrides erzwingen (#31).
        let mut required_caps: Vec<&str> = Vec::new();
        if need_tools {
            required_caps.push("tools");
        }
        if let Some(r) = rule {
            required_caps.extend(r.require_capabilities.iter().map(String::as_str));
        }
        required_caps.extend(req_capabilities.iter().map(String::as_str));
        if let Some(missing) = required_caps.iter().find(|c| !entry.has_capability(c)) {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("erzwungenes Modell '{name}' bietet die geforderte Capability '{missing}' nicht"),
            ));
        }
        if local_only && !state.cfg.provider_is_local(&entry.provider) {
            return Err((
                StatusCode::FORBIDDEN,
                format!("erzwungenes Modell '{name}' ist kein lokaler Provider — '{task_key}' (local_only) abgelehnt"),
            ));
        }
        if let Some(p) = profile_rules {
            if !p.allows_provider(&entry.provider) {
                return Err((
                    StatusCode::FORBIDDEN,
                    format!("erzwungenes Modell '{name}': Provider '{}' durch Projekt-Scope gesperrt", entry.provider),
                ));
            }
        }
        let needed_context = input_tokens + expected_output;
        if entry.context < needed_context {
            return Err((
                StatusCode::BAD_REQUEST,
                format!("erzwungenes Modell '{name}': Kontextfenster {} < benötigt {needed_context}", entry.context),
            ));
        }
        // Budget: auch ein erzwungenes Modell darf das Restbudget nicht sprengen
        // (Prefix-Rabatt konsistent zur Routing-Schätzung).
        let billed = state.cfg.prompt_cache_billed_fraction(&entry.provider);
        let eff_input = cost::effective_input_tokens(input_tokens, cached_prefix_tokens, billed);
        let est = entry.est_cost(eff_input, expected_output);
        let remaining = router::remaining_budget(&state.cfg, &state.store);
        if est > remaining {
            return Err((
                StatusCode::PAYMENT_REQUIRED,
                format!("erzwungenes Modell '{name}': Schätzkosten {est:.5} USD über Restbudget {remaining:.5}"),
            ));
        }

        return Ok(Plan {
            tier: entry.tier,
            chain: vec![entry],
            degraded: false,
            pressure: router::current_pressure(&state.cfg, &state.store),
            expected_output,
            forced: true,
            project: project.clone(),
            tools_expected: requires_tools,
            skill: None,
        });
    }

    let select_input = SelectInput {
        task_key,
        requires_tools,
        input_tokens,
        cached_prefix_tokens,
        session: session.as_deref(),
        project: profile_rules,
        req_capabilities,
        profile,
    };
    match router::select(&state.cfg, &state.store, &state.sessions, &select_input) {
        Ok(s) => Ok(Plan {
            chain: s.chain,
            tier: s.tier,
            degraded: s.degraded,
            pressure: s.budget_pressure,
            expected_output: s.expected_output_tokens,
            forced: false,
            project: project.clone(),
            tools_expected: requires_tools,
            skill: None,
        }),
        Err(e) => Err(match e {
            SelectError::BudgetExceeded => (
                StatusCode::PAYMENT_REQUIRED,
                "Budgetlimit erreicht — kein Modell im Restbudget".into(),
            ),
            SelectError::NoCandidate(d) => (
                StatusCode::BAD_GATEWAY,
                format!("kein passendes Modell verfügbar ({d})"),
            ),
            SelectError::UnknownTask(t) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("keine Regel für task_type '{t}'"),
            ),
        }),
    }
}

#[allow(clippy::too_many_arguments)]
async fn forward_with_retries(
    state: &Arc<AppState>,
    body: Value,
    plan: Plan,
    task_key: &str,
    tool: &str,
    session: &Option<String>,
    is_stream: bool,
    input_tokens: u64,
    cache_key: Option<String>,
    semantic: Option<SemanticCache>,
    started: Instant,
) -> Response {
    let mut trail: Vec<Value> = Vec::new();
    let mut attempts: u32 = 0;
    let mut last_err = String::from("kein Versuch ausgeführt");
    let mut last_status = StatusCode::BAD_GATEWAY;

    let chain_len = plan.chain.len();
    for (idx, entry) in plan.chain.iter().enumerate() {
        let target = entry.target();

        // Circuit Breaker: wiederholt ausgefallene Ziele temporär überspringen,
        // solange mindestens ein weiterer Kandidat in der Kette existiert.
        if chain_len > 1
            && idx + 1 < chain_len
            && state.breakers.is_open(&target.provider, &target.model)
        {
            trail.push(json!({ "provider": target.provider, "model": target.model, "skipped": "circuit_open" }));
            continue;
        }

        // Eingebauter Echo-/Demo-Provider: keine Cloud, kein Key — synthetische 200er-
        // Antwort, ohne HTTP. So zeigt das Dashboard sofort grüne Routen.
        if state.cfg.provider_kind(&target.provider) == ProviderKind::Echo {
            attempts += 1;
            trail.push(json!({ "provider": target.provider, "model": target.model, "echo": true, "status": 200 }));
            let used_fallback =
                entry.provider != plan.chain[0].provider || entry.model != plan.chain[0].model;
            return echo_respond(
                state, entry, &plan, task_key, tool, session, used_fallback, is_stream,
                input_tokens, attempts, trail, cache_key, semantic, started, &body,
            );
        }

        // Einsatzbereite Keys für dieses Modell auflösen und gewichtet ordnen.
        let resolved = match state.cfg.providers.get(&target.provider) {
            Some(p) => providers::resolve_keys(p, &target.model),
            None => Vec::new(),
        };
        if resolved.is_empty() {
            last_err = format!("kein nutzbarer API-Key für Provider '{}'", target.provider);
            trail.push(json!({ "provider": target.provider, "model": target.model, "error": last_err.clone() }));
            continue; // nächstes Modell
        }
        let order = providers::order_keys_weighted(resolved, random_unit());

        'keys: for (key_idx, key) in order.into_iter().enumerate() {
            let mut attempt: u32 = 0;
            loop {
                attempts += 1;
                match providers::forward(&state.cfg, &state.http, &target, body.clone(), key.auth.as_deref()).await {
                    Ok(resp) if resp.status().is_success() => {
                        state.breakers.record_success(&target.provider, &target.model);
                        trail.push(json!({ "provider": target.provider, "model": target.model, "key": key_idx, "status": resp.status().as_u16() }));
                        return handle_success(
                            state, resp, entry, &plan, task_key, tool, session,
                            entry.provider != plan.chain[0].provider || entry.model != plan.chain[0].model,
                            is_stream, input_tokens, attempts, trail, cache_key, semantic, started,
                        )
                        .await;
                    }
                    Ok(resp) => {
                        let status = resp.status();
                        last_status = status;
                        let detail = resp.text().await.unwrap_or_default();
                        last_err = format!("{status}: {}", truncate(&detail, 300));
                        trail.push(json!({ "provider": target.provider, "model": target.model, "key": key_idx, "status": status.as_u16(), "error": truncate(&detail, 200) }));

                        match classify_status(status) {
                            Outcome::Transient => {
                                if attempt < state.cfg.retry.max_retries {
                                    let ms = backoff_ms(&state.cfg.retry, attempt);
                                    tracing::warn!(provider = %target.provider, model = %target.model, "transient {status}, retry #{} in {ms}ms", attempt + 1);
                                    tokio::time::sleep(Duration::from_millis(ms)).await;
                                    attempt += 1;
                                    continue;
                                }
                                break 'keys; // transiente Fehler erschöpft -> nächstes Modell
                            }
                            Outcome::KeyExhausted => {
                                tracing::warn!(provider = %target.provider, model = %target.model, key = key_idx, "key-fehler {status}, rotiere Key");
                                break; // nächster Key
                            }
                            Outcome::BadRequest => {
                                // Request ist fehlerhaft -> kein Fallback, Status durchreichen.
                                let _ = state.store.insert(&RequestLog {
                                    tool: tool.into(),
                                    session: session.clone(),
                                    task_type: task_key.into(),
                                    model: entry.model.clone(),
                                    provider: entry.provider.clone(),
                                    tier: plan.tier,
                                    degraded: plan.degraded,
                                    budget_pressure: plan.pressure,
                                    estimated_tokens: input_tokens,
                                    status: status.as_u16(),
                                    attempts,
                                    attempt_trail: serde_json::to_string(&trail).ok(),
                                    error: Some(last_err.clone()),
                                    forced: plan.forced,
                                    project: plan.project.clone(),
                                    ..Default::default()
                                });
                                return error_response(status, &last_err);
                            }
                        }
                    }
                    Err(e) => {
                        last_err = e.to_string();
                        trail.push(json!({ "provider": target.provider, "model": target.model, "key": key_idx, "error": last_err.clone() }));
                        if attempt < state.cfg.retry.max_retries {
                            let ms = backoff_ms(&state.cfg.retry, attempt);
                            tracing::warn!(provider = %target.provider, model = %target.model, "netzwerkfehler, retry #{} in {ms}ms", attempt + 1);
                            tokio::time::sleep(Duration::from_millis(ms)).await;
                            attempt += 1;
                            continue;
                        }
                        break 'keys; // Netzwerkfehler erschöpft -> nächstes Modell
                    }
                }
            }
        }
        state.breakers.record_failure(&target.provider, &target.model);
    }

    let _ = last_status;
    let trail_json = serde_json::to_string(&trail).ok();
    let _ = state.store.insert(&RequestLog {
        tool: tool.into(),
        session: session.clone(),
        task_type: task_key.into(),
        tier: plan.tier,
        degraded: plan.degraded,
        budget_pressure: plan.pressure,
        estimated_tokens: input_tokens,
        attempts,
        attempt_trail: trail_json,
        status: StatusCode::BAD_GATEWAY.as_u16(),
        error: Some(last_err.clone()),
        forced: plan.forced,
        project: plan.project.clone(),
        ..Default::default()
    });
    error_response(
        StatusCode::BAD_GATEWAY,
        &format!("alle Modelle fehlgeschlagen: {last_err}"),
    )
}

#[allow(clippy::too_many_arguments)]
async fn handle_success(
    state: &Arc<AppState>,
    resp: reqwest::Response,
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
) -> Response {
    let status = resp.status();
    let trail_json = serde_json::to_string(&trail).ok();

    if is_stream {
        // Bytes durchreichen, parallel akkumulieren; am Stream-Ende reale Usage
        // aus dem finalen Chunk loggen und (falls cachebar) die SSE-Antwort ablegen.
        return stream_response(
            Arc::clone(state),
            resp,
            status,
            StreamCtx {
                entry: entry.clone(),
                tier: plan.tier,
                degraded: plan.degraded,
                pressure: plan.pressure,
                expected_output: plan.expected_output,
                task_key: task_key.to_string(),
                tool: tool.to_string(),
                session: session.clone(),
                used_fallback,
                forced: plan.forced,
                project: plan.project.clone(),
                skill: plan.skill.clone(),
                tools_expected: plan.tools_expected,
                input_tokens,
                attempts,
                trail_json,
                cache_key,
                started,
            },
        );
    }

    let payload: Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => {
            return error_response(
                StatusCode::BAD_GATEWAY,
                &format!("Antwort des Providers nicht lesbar: {e}"),
            )
        }
    };

    // Native Anthropic-Antwort ins OpenAI-Format übersetzen, bevor Usage/Cache/Logging greifen.
    let payload = if state.cfg.provider_kind(&entry.provider) == ProviderKind::Anthropic {
        let created = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        providers::to_openai_response(&payload, created)
    } else {
        payload
    };

    let prompt_tokens = payload
        .pointer("/usage/prompt_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(input_tokens);
    let completion_tokens = payload
        .pointer("/usage/completion_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let stop_reason = payload
        .pointer("/choices/0/finish_reason")
        .and_then(Value::as_str)
        .map(String::from);
    let tool_call_present = response_has_tool_call(&payload);
    // Reale Cache-Tokens berücksichtigen (OpenAI `cached_tokens` / Anthropic `cache_read_input_tokens`).
    let cached_read = cost::extract_cached_tokens(&payload).min(prompt_tokens);
    let billed_frac = state.cfg.prompt_cache_billed_fraction(&entry.provider);
    let eff_prompt = (prompt_tokens - cached_read) as f64 + cached_read as f64 * billed_frac;
    let real_cost = entry.est_cost(eff_prompt.round() as u64, completion_tokens);

    // Cache-Store + Logging laufen über die post-Hooks der Plugin-Pipeline (#15).
    let out = PluginOutcome {
        status: status.as_u16(),
        used_fallback,
        degraded: plan.degraded,
        estimated_tokens: input_tokens,
        prompt_tokens,
        completion_tokens,
        estimated_cost_usd: entry.est_cost(input_tokens, plan.expected_output),
        real_cost_usd: real_cost,
        attempts,
        attempt_trail: trail_json,
        stop_reason,
        error: None,
        tool_call_present,
        body: serde_json::to_string(&payload).ok(),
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

    tracing::info!(
        task = task_key, provider = %entry.provider, model = %entry.model,
        tier = plan.tier, fallback = used_fallback, attempts,
        prompt_tokens, completion_tokens, cost_usd = real_cost, "request ok"
    );

    (status, Json(payload)).into_response()
}



fn classify_status(status: StatusCode) -> Outcome {
    let c = status.as_u16();
    if c == 401 || c == 402 || c == 403 || c == 429 {
        Outcome::KeyExhausted
    } else if c == 408 || status.is_server_error() {
        Outcome::Transient
    } else {
        Outcome::BadRequest
    }
}

/// Pseudozufälliger Wert in [0,1) aus der Systemzeit — für die gewichtete Key-Wahl.
fn random_unit() -> f64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    (nanos % 1_000_000) as f64 / 1_000_000.0
}

/// Exponentielles Backoff mit ±20 % Jitter, gedeckelt auf backoff_max_ms.
fn backoff_ms(cfg: &RetryConfig, attempt: u32) -> u64 {
    let base = cfg
        .backoff_initial_ms
        .saturating_mul(1u64 << attempt.min(16))
        .min(cfg.backoff_max_ms);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let factor = 0.8 + (nanos % 400) as f64 / 1000.0; // 0.8 .. 1.199
    (base as f64 * factor) as u64
}

fn check_auth(cfg: &Config, headers: &HeaderMap) -> bool {
    let expected = &cfg.auth.llmux_key;
    if expected.is_empty() {
        return true;
    }
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .map(|token| constant_time_eq(token.as_bytes(), expected.as_bytes()))
        .unwrap_or(false)
}

/// Konstantzeit-Vergleich gegen Timing-Seitenkanäle beim API-Key-Vergleich.
/// Die Länge gilt nicht als geheim; bei gleicher Länge wird ohne Early-Exit
/// über alle Bytes akkumuliert.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn header(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
}

fn header_bool(headers: &HeaderMap, name: &str) -> bool {
    matches!(
        header(headers, name).as_deref(),
        Some("1") | Some("true") | Some("yes")
    )
}

/// Text der letzten `n` `user`-Messages (mind. 1), für die regelbasierte
/// Klassifikation. System-/Assistant-/Tool-Rollen bleiben außen vor, damit der
/// große statische Prefix von Agent-Clients den `task_type` nicht verzerrt (#22).
fn extract_user_text(body: &Value, n: usize) -> String {
    let Some(messages) = body.get("messages").and_then(Value::as_array) else {
        return String::new();
    };
    let users: Vec<&Value> = messages
        .iter()
        .filter(|m| m.get("role").and_then(Value::as_str) == Some("user"))
        .collect();
    let start = users.len().saturating_sub(n.max(1));
    let mut out = String::new();
    for msg in &users[start..] {
        push_content(&mut out, msg.get("content"));
    }
    out
}

/// Hängt den Text-Content einer Message an `out` an (String oder OpenAI-Content-Parts).
fn push_content(out: &mut String, content: Option<&Value>) {
    match content {
        Some(Value::String(s)) => {
            out.push_str(s);
            out.push('\n');
        }
        Some(Value::Array(parts)) => {
            for part in parts {
                if let Some(t) = part.get("text").and_then(Value::as_str) {
                    out.push_str(t);
                    out.push('\n');
                }
            }
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn log_failure(
    store: &Store,
    tool: &str,
    session: &Option<String>,
    project: &Option<String>,
    task: &str,
    est: u64,
    _stage: &str,
    status: u16,
    err: &str,
    forced: bool,
) {
    let _ = store.insert(&RequestLog {
        tool: tool.into(),
        session: session.clone(),
        task_type: task.into(),
        estimated_tokens: est,
        status,
        error: Some(err.into()),
        forced,
        project: project.clone(),
        ..Default::default()
    });
}

/// True, wenn die OpenAI-Antwort einen Tool-Call enthält (Qualitätssignal #29).
fn response_has_tool_call(payload: &Value) -> bool {
    if payload.pointer("/choices/0/finish_reason").and_then(Value::as_str) == Some("tool_calls") {
        return true;
    }
    payload
        .pointer("/choices/0/message/tool_calls")
        .and_then(Value::as_array)
        .map(|a| !a.is_empty())
        .unwrap_or(false)
}

fn error_response(status: StatusCode, message: &str) -> Response {
    (
        status,
        Json(json!({
            "error": { "message": message, "type": "llmux_error" }
        })),
    )
        .into_response()
}

/// UTF-8-sichere Kürzung auf max. `max` Bytes (an Zeichengrenze).
fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let end = s
        .char_indices()
        .take_while(|(i, _)| *i <= max)
        .last()
        .map(|(i, _)| i)
        .unwrap_or(0);
    format!("{}…", &s[..end])
}

