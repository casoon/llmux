//! Plugin-Pipeline für Cross-cutting Concerns (Budget, Cache, Logging).

use std::time::Instant;

use axum::http::StatusCode;
use axum::response::Response;

use super::streaming::{cache_hit_response, cache_hit_stream_response};
use super::{error_response, log_failure, AppState, SemanticCache};
use crate::config::ModelEntry;
use crate::cost;
use crate::logging::RequestLog;


// ===========================================================================
// Plugin-Pipeline für Cross-cutting Concerns (#15)
//
// Die request-übergreifenden Belange Budget, Cache und Logging sind als geordnete
// Plugin-Liste ausgedrückt. Jedes Plugin hat `pre()` (vor dem Forwarding; darf per
// `Some(Response)` kurzschließen — Cache-Treffer, Budget-Ablehnung) und `post()`
// (nach Vorliegen des Ergebnisses; läuft in umgekehrter Reihenfolge). Ein neues
// Plugin wird durch Eintrag in `PluginPipeline::default` eingehängt, ohne den
// Kern-Request-Pfad zu ändern.
//
// Privacy ist bewusst KEIN Pipeline-Plugin: der Privacy-Scan ist ein Routing-Input
// (erzwingt `private_sensitive`/`local_only` bei der Klassifikation, schließt nie
// kurz und verarbeitet kein Ergebnis nach) und bleibt im Klassifikations-Schritt.
// ===========================================================================

/// Request-invarianter Kontext, den alle Plugins teilen. `entry` ist phasenabhängig:
/// in `pre` das geplante Primärmodell, in `post` das Modell, das geantwortet hat.
pub(super) struct PluginCtx<'a> {
    pub(super) state: &'a AppState,
    pub(super) entry: &'a ModelEntry,
    pub(super) task_key: &'a str,
    pub(super) tool: &'a str,
    pub(super) session: &'a Option<String>,
    pub(super) project: &'a Option<String>,
    pub(super) skill: &'a Option<String>,
    pub(super) tier: u8,
    pub(super) pressure: f64,
    pub(super) forced: bool,
    pub(super) tools_expected: bool,
    pub(super) expected_output: u64,
    pub(super) input_tokens: u64,
    pub(super) cached_prefix_tokens: u64,
    pub(super) max_cost: Option<f64>,
    pub(super) cache_key: Option<&'a String>,
    pub(super) semantic: Option<&'a SemanticCache>,
    pub(super) is_stream: bool,
    pub(super) started: Instant,
}

/// Terminal-Ergebnis eines erfolgreich weitergeleiteten Requests, das die `post`-Hooks
/// (Cache-Store, Logging) verarbeiten. Cache-Treffer und Fehler-Gates loggen selbst in
/// `pre` und durchlaufen `run_post` nicht.
pub(super) struct PluginOutcome {
    pub(super) status: u16,
    pub(super) used_fallback: bool,
    pub(super) degraded: bool,
    pub(super) estimated_tokens: u64,
    pub(super) prompt_tokens: u64,
    pub(super) completion_tokens: u64,
    pub(super) estimated_cost_usd: f64,
    pub(super) real_cost_usd: f64,
    pub(super) attempts: u32,
    pub(super) attempt_trail: Option<String>,
    pub(super) stop_reason: Option<String>,
    pub(super) error: Option<String>,
    pub(super) tool_call_present: bool,
    /// Serialisierte Antwort für den Cache-Store. Gespeichert wird nur, wenn zusätzlich
    /// `error` None ist und ein `cache_key` vorliegt (siehe `CachePlugin::post`); `None`
    /// hier unterdrückt den Store ebenfalls.
    pub(super) body: Option<String>,
}

pub(super) trait Plugin: Send + Sync {
    fn pre(&self, _ctx: &PluginCtx) -> Option<Response> {
        None
    }
    fn post(&self, _ctx: &PluginCtx, _out: &PluginOutcome) {}
}

/// Geordnete Plugin-Kette. `run_pre` läuft vorwärts (erster Halt gewinnt), `run_post`
/// rückwärts.
pub(super) struct PluginPipeline {
    pub(super) plugins: Vec<Box<dyn Plugin>>,
}

impl Default for PluginPipeline {
    fn default() -> Self {
        Self {
            plugins: vec![
                Box::new(BudgetPlugin),
                Box::new(CachePlugin),
                Box::new(LoggingPlugin),
            ],
        }
    }
}

impl PluginPipeline {
    pub(super) fn run_pre(&self, ctx: &PluginCtx) -> Option<Response> {
        for p in &self.plugins {
            if let Some(resp) = p.pre(ctx) {
                return Some(resp);
            }
        }
        None
    }

    pub(super) fn run_post(&self, ctx: &PluginCtx, out: &PluginOutcome) {
        for p in self.plugins.iter().rev() {
            p.post(ctx, out);
        }
    }
}

/// Budget: lehnt den Request ab (402), wenn die geschätzten Kosten den per-Request-Cap
/// (`x-llmux-max-cost`) übersteigen. Konsistent zur Routing-Schätzung mit Prefix-Rabatt.
struct BudgetPlugin;
impl Plugin for BudgetPlugin {
    fn pre(&self, ctx: &PluginCtx) -> Option<Response> {
        let mc = ctx.max_cost?;
        let billed = ctx.state.cfg.prompt_cache_billed_fraction(&ctx.entry.provider);
        let eff_input = cost::effective_input_tokens(ctx.input_tokens, ctx.cached_prefix_tokens, billed);
        let est = ctx.entry.est_cost(eff_input, ctx.expected_output);
        if est > mc {
            let msg = format!("Schätzkosten {est:.5} USD über max-cost {mc:.5}");
            log_failure(
                &ctx.state.store, ctx.tool, ctx.session, ctx.project, ctx.task_key,
                ctx.input_tokens, "max_cost", 402, &msg, ctx.forced,
            );
            return Some(error_response(StatusCode::PAYMENT_REQUIRED, &msg));
        }
        None
    }
}

/// Cache: Exact-Match-Lookup als `pre`-Kurzschluss; Ablage der frischen Antwort
/// (Exact-Cache und optional Semantic-Cache) in `post`. Der Semantic-Lookup selbst läuft
/// inline im Handler, da er einen async Embedding-Fetch erfordert und erst nach einem
/// Exact-Miss greifen soll.
struct CachePlugin;
impl Plugin for CachePlugin {
    fn pre(&self, ctx: &PluginCtx) -> Option<Response> {
        let key = ctx.cache_key?;
        ctx.state.store.cache_lookup(key).map(|cached| {
            if ctx.is_stream {
                cache_hit_stream_response(ctx, cached)
            } else {
                cache_hit_response(ctx, cached)
            }
        })
    }

    fn post(&self, ctx: &PluginCtx, out: &PluginOutcome) {
        if out.error.is_some() {
            return;
        }
        let Some(key) = ctx.cache_key else { return };
        let Some(body) = out.body.as_deref() else { return };
        let ttl = ctx.state.cfg.cache.ttl_seconds;
        ctx.state.store.cache_store(key, &ctx.entry.model, body, ttl);
        if let Some(sem) = ctx.semantic {
            ctx.state
                .store
                .semantic_cache_store(&sem.scope, &sem.embedding, body, ttl);
        }
    }
}

/// Logging: schreibt die RequestLog-Zeile aus invariantem Kontext + Terminal-Ergebnis.
struct LoggingPlugin;
impl Plugin for LoggingPlugin {
    fn post(&self, ctx: &PluginCtx, out: &PluginOutcome) {
        let _ = ctx.state.store.insert(&RequestLog {
            tool: ctx.tool.into(),
            session: ctx.session.clone(),
            task_type: ctx.task_key.into(),
            model: ctx.entry.model.clone(),
            provider: ctx.entry.provider.clone(),
            tier: ctx.tier,
            used_fallback: out.used_fallback,
            degraded: out.degraded,
            budget_pressure: ctx.pressure,
            estimated_tokens: out.estimated_tokens,
            prompt_tokens: out.prompt_tokens,
            completion_tokens: out.completion_tokens,
            estimated_cost_usd: out.estimated_cost_usd,
            real_cost_usd: out.real_cost_usd,
            latency_ms: ctx.started.elapsed().as_millis() as u64,
            status: out.status,
            attempts: out.attempts,
            attempt_trail: out.attempt_trail.clone(),
            stop_reason: out.stop_reason.clone(),
            error: out.error.clone(),
            forced: ctx.forced,
            project: ctx.project.clone(),
            skill: ctx.skill.clone(),
            tools_expected: ctx.tools_expected,
            tool_call_present: out.tool_call_present,
            ..Default::default()
        });
    }
}
