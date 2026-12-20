//! Read-only Stats-API (`/api/stats/*`).

use std::sync::Arc;

use axum::{
    extract::{Query, State},
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use serde_json::json;

use super::AppState;
use crate::router;

/// Query-Parameter für `/api/stats/requests`.
#[derive(Debug, Deserialize)]
pub(super) struct RequestsQuery {
    limit: Option<usize>,
}

// Hinweis: Die read-only Stats-API (`/api/stats/*`) ist bewusst NICHT auth-pflichtig.
// llmux ist eine lokale Instanz; das eingebettete Dashboard (#19/#20) ruft diese
// Endpunkte vom Browser aus same-origin auf. Der Proxy (`/v1/...`) bleibt auth-pflichtig.
pub(super) async fn stats_overview(State(state): State<Arc<AppState>>) -> Response {
    let mut v = state.store.stats_overview();
    if let Some(o) = v.as_object_mut() {
        o.insert("cost_today".into(), json!(state.store.spent_today()));
        o.insert("cost_month".into(), json!(state.store.spent_this_month()));
        o.insert(
            "budget_pressure".into(),
            json!(router::current_pressure(&state.cfg, &state.store)),
        );
        o.insert("daily_max_usd".into(), json!(state.cfg.budgets.daily_max_usd));
        o.insert("monthly_max_usd".into(), json!(state.cfg.budgets.monthly_max_usd));
    }
    Json(v).into_response()
}

pub(super) async fn stats_requests(
    State(state): State<Arc<AppState>>,
    Query(q): Query<RequestsQuery>,
) -> Response {
    let limit = q.limit.unwrap_or(50).clamp(1, 500);
    Json(json!({ "requests": state.store.recent_requests(limit) })).into_response()
}

pub(super) async fn stats_models(State(state): State<Arc<AppState>>) -> Response {
    Json(json!({ "models": state.store.model_stats() })).into_response()
}

pub(super) async fn stats_policy(State(state): State<Arc<AppState>>) -> Response {
    Json(state.store.policy_stats()).into_response()
}

pub(super) async fn stats_projects(State(state): State<Arc<AppState>>) -> Response {
    Json(json!({ "projects": state.store.project_stats() })).into_response()
}

pub(super) async fn stats_quality(State(state): State<Arc<AppState>>) -> Response {
    Json(state.store.quality_stats()).into_response()
}

pub(super) async fn stats_latency(State(state): State<Arc<AppState>>) -> Response {
    Json(state.store.latency_stats()).into_response()
}

/// Budget-Zeitreihe (#19): Kosten je Stunde der letzten 24 h plus die Cap-Schwellen,
/// damit das Dashboard den Budgetdruck über die Zeit statt nur als Skalar zeigt.
pub(super) async fn stats_budget_series(State(state): State<Arc<AppState>>) -> Response {
    Json(json!({
        "buckets": state.store.budget_series(24),
        "daily_max_usd": state.cfg.budgets.daily_max_usd,
        "monthly_max_usd": state.cfg.budgets.monthly_max_usd,
        "spent_today": state.store.spent_today(),
    }))
    .into_response()
}
