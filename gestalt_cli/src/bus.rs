//! Gestalt Universal Event Bus — HTTP ingress + serve.
//!
//! Design: `docs/design/xavier-thinking-bus.md` (P0, section 4.1 + 4.2).
//!
//! Exposes:
//! - `POST /api/event`  — any agent pushes a [`BusEvent`] (fire-and-forget)
//! - `GET  /api/events` — filtered + paginated tail of recent bus events from StateDb (dashboard)
//!   Query params:
//!   - `agent`      (optional) filter by agent ID
//!   - `event_type` (optional, alias `type`) filter by event kind
//!   - `project`    (optional) filter by project name
//!   - `after_seq`  (optional) cursor sequence number for pagination
//!   - `limit`      (optional) maximum number of events to return (default 50, max 500)
//! - `GET  /healthz`    — liveness probe for supervisors
//! - `GET  /api/health/providers` — readiness of every agent provider CLI
//!   (binary presence, version response, API reachability; 30s cached,
//!   `?force=true` bypasses the cache)
//!
//! Events are persisted durably in StateDb and streamed to Xavier in real time
//! as `kind=execution` via the [`XavierEventSink`], giving full traceability
//! (agent, llm, provider, decision, requested_by) across all agents.

use axum::{
    extract::{DefaultBodyLimit, Query, Request, State},
    http::StatusCode,
    middleware::{self, Next},
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use gestalt_router::{
    event_bus::{handle_event, handle_events_batch, BusEvent},
    health::{HealthCache, HealthReport, HealthStatus},
    xavier_sink::XavierEventSink,
};
use gestalt_state::StateDb;
use serde::Deserialize;
use std::sync::{Arc, OnceLock};
use subtle::ConstantTimeEq;
use tracing::{info, warn};

/// Check if a host is loopback (e.g. 127.0.0.1, ::1, localhost)
pub fn is_loopback_host(host: &str) -> bool {
    let host = host.trim();
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return ip.is_loopback();
    }
    false
}

/// Validate that non-loopback host bindings have a secure GESTALT_API_TOKEN (>= 32 chars).
pub fn validate_bind_host_and_token(host: &str) -> Result<(), Box<dyn std::error::Error>> {
    if !is_loopback_host(host) {
        let token = configured_bus_token().unwrap_or_default();
        if token.trim().len() < 32 {
            return Err(format!(
                "Refusing to bind to non-loopback host '{host}' without secure GESTALT_API_TOKEN (must be at least 32 characters, got {})",
                token.trim().len()
            )
            .into());
        }
    }
    Ok(())
}

/// `.gestalt/bus-security.toml` (cwd), loaded once; defaults when absent/invalid.
pub fn bus_security() -> &'static gestalt_router::bus_security::BusSecurityConfig {
    static CFG: OnceLock<gestalt_router::bus_security::BusSecurityConfig> = OnceLock::new();
    CFG.get_or_init(|| {
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        gestalt_router::bus_security::BusSecurityConfig::load_from_repo(&cwd).unwrap_or_else(|e| {
            warn!("bus-security.toml ignored, using defaults: {e}");
            Default::default()
        })
    })
}

/// Bus token: `197608token_env_var>` (default `GESTALT_BUS_TOKEN`), falling back to
/// the legacy `GESTALT_API_TOKEN`.
pub fn configured_bus_token() -> Option<String> {
    [bus_security().token_env_var.as_str(), "GESTALT_API_TOKEN"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .map(|t| t.trim().to_string())
        .find(|t| !t.is_empty())
}

/// Constant-time string equality check.
pub fn constant_time_eq_str(a: &str, b: &str) -> bool {
    let a_bytes = a.as_bytes();
    let b_bytes = b.as_bytes();
    if a_bytes.len() != b_bytes.len() {
        return false;
    }
    a_bytes.ct_eq(b_bytes).into()
}

#[derive(Clone, Copy)]
pub struct Authenticated;

/// Bearer-token authentication middleware for protected routes (/api/*, /v1/*).
/// Unauthenticated requests receive 401 Unauthorized if GESTALT_API_TOKEN is set.
/// /healthz is left unauthenticated.
pub async fn auth_middleware(mut req: Request, next: Next) -> axum::response::Response {
    if req.extensions().get::<Authenticated>().is_some() {
        return next.run(req).await;
    }

    let path = req.uri().path().to_string();
    let is_protected =
        (path.starts_with("/api/") || path == "/api" || path.starts_with("/v1/") || path == "/v1")
            && path != "/healthz";

    if is_protected {
        use gestalt_router::bus_security::{extract_bearer_token, AuthOutcome};
        let headers = req.headers();
        let presented = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(extract_bearer_token)
            .or_else(|| {
                headers
                    .get("x-gestalt-token")
                    .and_then(|v| v.to_str().ok())
                    .map(str::trim)
            })
            .map(str::to_string);
        let expected = configured_bus_token();
        match bus_security().authorize(expected.as_deref(), presented.as_deref()) {
            AuthOutcome::Allowed => {
                req.extensions_mut().insert(Authenticated);
            },
            outcome => {
                let message = if outcome == AuthOutcome::MisconfiguredMissingToken {
                    "Bus token required but not configured"
                } else {
                    "Invalid or missing Bearer token"
                };
                return (
                    StatusCode::UNAUTHORIZED,
                    Json(serde_json::json!({"error": "Unauthorized", "message": message})),
                )
                    .into_response();
            },
        }
    }

    next.run(req).await
}

/// Process-wide provider health cache (30s TTL, shared by every request).
fn provider_health_cache() -> &'static Arc<HealthCache> {
    static CACHE: OnceLock<Arc<HealthCache>> = OnceLock::new();
    CACHE.get_or_init(|| Arc::new(HealthCache::new()))
}

/// Shared application state for the bus HTTP server.
#[derive(Clone)]
pub struct BusState {
    pub db: Arc<StateDb>,
    pub sink: Option<Arc<XavierEventSink>>,
}

/// Build the axum router for the event bus.
pub fn build_router(state: BusState) -> Router {
    Router::new()
        .route("/api/event", post(handle_event_http))
        .route("/api/events/batch", post(handle_events_batch_http))
        .route(
            "/api/events",
            get(crate::api_routes::event_query::list_events_http),
        )
        .route("/healthz", get(healthz))
        .route("/dashboard", get(dashboard_html))
        .route("/api/dashboard/events", get(dashboard_events_http))
        .route("/api/dashboard/thinking", get(dashboard_thinking_http))
        .route("/api/dashboard/quota", get(dashboard_quota_http))
        .route("/api/health/providers", get(providers_health_http))
        .layer(middleware::from_fn(auth_middleware))
        .layer(DefaultBodyLimit::max(2 * 1024 * 1024))
        .with_state(state)
}

/// `POST /api/event` — accept a BusEvent from any agent.
pub async fn handle_event_http(
    State(state): State<BusState>,
    Json(ev): Json<BusEvent>,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    let result = handle_event(&state.db, &ev, state.sink.as_deref())
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e))?;

    // WS publish hook: publish the BusEvent to the WS stream
    let ev_ws = gestalt_router::ws::gestalt_ws::BusEvent {
        agent: ev.agent.clone(),
        event_type: ev.event_type.clone(),
        run_id: ev.run_id.clone(),
        project: ev.project.clone(),
        state: ev.state.clone(),
        summary: ev.summary.clone(),
        metadata: ev.metadata.clone(),
        ts: ev.ts.clone(),
    };
    gestalt_router::ws::gestalt_ws::publish_to_all_adapters(&ev_ws);

    match result {
        Some(seq) => Ok(Json(serde_json::json!({
            "status": "ok",
            "seq": seq,
            "deduped": false,
            "ts": ev.ts,
        }))),
        None => {
            info!(
                agent = %ev.agent,
                event_type = %ev.event_type,
                "bus event deduplicated (skipped)"
            );
            Ok(Json(serde_json::json!({
                "status": "ok",
                "seq": null,
                "deduped": true,
                "ts": ev.ts,
            })))
        },
    }
}

static BATCH_PERSIST_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
const MAINTENANCE_EVERY_N_EVENTS: u64 = 1000;
const DEFAULT_MAX_TIMELINE_ROWS: usize = 50_000;

/// `POST /api/events/batch` — accept a batch of BusEvents and persist them in a single
/// SQLite `BEGIN IMMEDIATE` transaction (F07), with periodic passive WAL checkpoint + retention.
pub async fn handle_events_batch_http(
    State(state): State<BusState>,
    Json(events): Json<Vec<BusEvent>>,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    let seqs = handle_events_batch(&state.db, &events, state.sink.as_deref())
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e))?;

    let mut accepted = 0usize;
    let mut deduped = 0usize;
    for (ev, seq) in events.iter().zip(seqs.iter()) {
        if seq.is_some() {
            accepted += 1;
            let ev_ws = gestalt_router::ws::gestalt_ws::BusEvent {
                agent: ev.agent.clone(),
                event_type: ev.event_type.clone(),
                run_id: ev.run_id.clone(),
                project: ev.project.clone(),
                state: ev.state.clone(),
                summary: ev.summary.clone(),
                metadata: ev.metadata.clone(),
                ts: ev.ts.clone(),
            };
            gestalt_router::ws::gestalt_ws::publish_to_all_adapters(&ev_ws);
        } else {
            deduped += 1;
        }
    }

    if accepted > 0 {
        let prev = BATCH_PERSIST_COUNTER
            .fetch_add(accepted as u64, std::sync::atomic::Ordering::Relaxed);
        if (prev + accepted as u64) / MAINTENANCE_EVERY_N_EVENTS > prev / MAINTENANCE_EVERY_N_EVENTS
        {
            let _ = state
                .db
                .maintenance_checkpoint_and_prune(DEFAULT_MAX_TIMELINE_ROWS);
        }
    }

    Ok(Json(serde_json::json!({
        "status": "ok",
        "accepted": accepted,
        "deduped": deduped,
        "seqs": seqs,
    })))
}

// ── F06 dashboards (FEAT-GT-031/032). `/api/dashboard/*` sits behind
// `auth_middleware` (BusSecurityConfig::authorize); `/dashboard` is static HTML
// that sends the token the user types in the page.

const DASHBOARD_HTML: &str = include_str!("../../dashboard/index.html");

/// `GET /dashboard` — self-contained observability page (no Node build).
async fn dashboard_html() -> impl IntoResponse {
    (
        [
            (axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (
                axum::http::header::CONTENT_SECURITY_POLICY,
                "default-src 'self'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'",
            ),
        ],
        DASHBOARD_HTML,
    )
}

/// `GET /api/dashboard/events?project=&source=&event_type=&limit=`
async fn dashboard_events_http(
    State(state): State<BusState>,
    Query(q): Query<gestalt_router::dashboard_api::EventsQuery>,
) -> Result<Json<gestalt_router::dashboard_api::DashboardEventsResponse>, (StatusCode, String)> {
    use gestalt_router::dashboard_api::{
        filter_dashboard_events, timeline_row_to_event, EventsQuery,
    };
    let limit = q.limit.unwrap_or(100).clamp(1, 500);
    let fetch = if q.project.is_some() {
        5_000
    } else {
        limit as i64 * 4
    };
    let mut rows = state
        .db
        .query_timeline(
            q.source.as_deref(),
            q.event_type.as_deref(),
            None,
            None,
            fetch,
        )
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    rows.reverse(); // StateDb returns newest-first; the filter expects chronological.
    let events: Vec<_> = rows
        .iter()
        .filter(|r| {
            gestalt_router::project_scope::label_matches(
                r.project.as_deref(),
                q.project.as_deref(),
                None,
            )
        })
        .map(|r| {
            timeline_row_to_event(
                r.agent_id.as_deref(),
                &r.event_type,
                r.project.as_deref(),
                &r.payload,
                r.dedup_hash.as_deref(),
            )
        })
        .collect();
    // Project already matched via scope labels (namespaced + legacy).
    let rest = EventsQuery { project: None, ..q };
    Ok(Json(filter_dashboard_events(&events, &rest)))
}

fn repo_root() -> std::path::PathBuf {
    std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
}

/// `GET /api/dashboard/thinking` — `.gestalt/pending-insights.json` summary.
async fn dashboard_thinking_http(
) -> Result<Json<gestalt_router::dashboard_api::DashboardThinkingResponse>, (StatusCode, String)> {
    let path = repo_root().join(".gestalt").join("pending-insights.json");
    let q = gestalt_router::xavier_cognitive::InsightApprovalQueue::load_or_default(&path)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(
        gestalt_router::dashboard_api::build_thinking_dashboard(&q),
    ))
}

/// `GET /api/dashboard/quota` — today's usage vs `.gestalt/quota.toml` budgets.
async fn dashboard_quota_http(
) -> Result<Json<gestalt_router::dashboard_api::DashboardQuotaResponse>, (StatusCode, String)> {
    use gestalt_router::quota_tracker::{QuotaConfig, QuotaState};
    let root = repo_root();
    let cfg =
        QuotaConfig::load_from_repo(&root).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    let window = chrono::Utc::now().format("%Y-%m-%d").to_string();
    let state = QuotaState::load_or_new(&root.join(".gestalt").join("quota-state.json"), &window)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e))?;
    Ok(Json(gestalt_router::dashboard_api::build_quota_dashboard(
        &state, &cfg,
    )))
}

/// `GET /healthz` — liveness probe.
async fn healthz() -> Json<serde_json::Value> {
    Json(serde_json::json!({"status": "ok", "service": "gestalt-bus"}))
}

/// Query params for `GET /api/health/providers`.
#[derive(Debug, Deserialize)]
struct ProviderHealthQuery {
    /// Bypass the 30s cache and re-probe every provider.
    #[serde(default)]
    force: bool,
}

/// `GET /api/health/providers` — readiness of every agent provider CLI.
///
/// Returns 200 when all providers are healthy/degraded and 503 when at least
/// one is unusable, so supervisors can gate dispatch on this endpoint.
async fn providers_health_http(Query(params): Query<ProviderHealthQuery>) -> impl IntoResponse {
    let report: HealthReport = provider_health_cache().report(params.force).await;
    let status = if report.status == HealthStatus::Unhealthy {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::OK
    };
    (status, Json(report))
}

/// Run the bus HTTP server on `host:port` (default 127.0.0.1:8081).
///
/// Creates (or opens) the durable StateDb and an optional Xavier sink
/// (enabled when `XAVIER_TOKEN` is set), then serves until cancelled.
#[allow(dead_code)]
pub async fn serve(
    host: &str,
    port: u16,
    db_path: Option<&str>,
) -> Result<(), Box<dyn std::error::Error>> {
    validate_bind_host_and_token(host)?;

    let state_db_path = db_path.map(std::path::PathBuf::from).unwrap_or_else(|| {
        home::home_dir()
            .unwrap_or_else(|| std::path::PathBuf::from("."))
            .join(".gestalt")
            .join("state.db")
    });

    let db = Arc::new(StateDb::open(&state_db_path)?);

    // Xavier sink only when a token is configured (never panic).
    let sink = std::env::var("XAVIER_TOKEN")
        .ok()
        .filter(|t| !t.is_empty())
        .map(|_| Arc::new(XavierEventSink::from_env()));

    if let Some(ref s) = sink {
        if s.is_available().await {
            info!("Bus → Xavier sink connected (Xavier :8006)");
        } else {
            warn!("Xavier not reachable — events will queue in StateDb (replay later)");
        }
    } else {
        warn!("XAVIER_TOKEN not set — bus running WITHOUT Xavier streaming");
    }

    let app = build_router(BusState { db, sink });
    let addr = format!("{}:{}", host, port);

    info!("Gestalt Event Bus listening on http://{addr}");
    println!("📡 Gestalt Event Bus on http://{addr}");
    println!("   POST /api/event  — push a BusEvent");
    println!("   GET  /api/events — tail recent events");
    println!("   GET  /healthz    — liveness");
    println!("   GET  /api/health/providers — provider CLI health (?force=true)");

    let listener = tokio::net::TcpListener::bind(&addr).await?;
    axum::serve(listener, app).await?;

    Ok(())
}

// ── Thinking loop: deterministic structural synthesizer (no external LLM) ──

/// Deterministic insight synthesizer — derives PATTERNS/BLOCKERS/DECISIONS/NEXT
/// from the event corpus without any external LLM call. Zero dependencies:
/// no Ollama, no API keys, no network. This is the default and only
/// synthesizer for the thinking loop (decision 2026-08-05: no Ollama).
pub struct StructuralSynthesizer;

#[async_trait::async_trait]
impl gestalt_router::thinking::InsightSynthesizer for StructuralSynthesizer {
    async fn synthesize(&self, executions: &[String]) -> Result<String, String> {
        Ok(structural_insight(executions))
    }
}

/// Deterministic structural insight — patterns/blockers/decisions/next derived
/// from event content without any LLM call.
fn structural_insight(executions: &[String]) -> String {
    let mut states = std::collections::HashMap::<String, usize>::new();
    let mut agents = std::collections::HashMap::<String, usize>::new();
    let mut bus_events = 0usize;
    for exec in executions {
        // Bus events have the canonical "[event_type] agent run_id — summary"
        // shape (written by xavier_sink). Non-bus memories (session transcripts,
        // documents) are skipped so the insight reflects real bus activity.
        let trimmed = exec.trim();
        if !trimmed.starts_with('[') {
            continue;
        }
        bus_events += 1;
        let mut parts = trimmed.split_whitespace();
        let head = parts.next().unwrap_or("unknown").trim_matches(['[', ']']);
        *states.entry(head.to_string()).or_insert(0) += 1;
        if let Some(agent) = parts.next() {
            *agents.entry(agent.to_string()).or_insert(0) += 1;
        }
    }
    if bus_events == 0 {
        return format!(
            "PATTERNS: 0 bus events in window ({} memories retrieved, none from the bus)\nBLOCKERS: no bus traffic — is `gestalt bus serve` running and are agents pushing?\nDECISIONS: n/a\nNEXT: push events via event.py or gestalt run",
            executions.len()
        );
    }
    let mut state_parts: Vec<String> = states
        .iter()
        .map(|(k, v)| format!("{}: {}", k, v))
        .collect();
    state_parts.sort();
    let mut agent_parts: Vec<String> = agents
        .iter()
        .map(|(k, v)| format!("{}: {}", k, v))
        .collect();
    agent_parts.sort();
    format!(
        "PATTERNS: {} bus executions — by state [{}]; by agent [{}]\nBLOCKERS: none detected (deterministic analysis)\nDECISIONS: n/a\nNEXT: review recent executions for manual triage",
        bus_events,
        state_parts.join(", "),
        agent_parts.join(", ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_loopback_host() {
        assert!(is_loopback_host("127.0.0.1"));
        assert!(is_loopback_host("localhost"));
        assert!(is_loopback_host("::1"));
        assert!(!is_loopback_host("0.0.0.0"));
        assert!(!is_loopback_host("192.168.1.1"));
        assert!(!is_loopback_host("example.com"));
    }

    #[test]
    fn test_constant_time_eq_str() {
        assert!(constant_time_eq_str("secret-token", "secret-token"));
        assert!(!constant_time_eq_str("secret-token", "wrong-token!"));
        assert!(!constant_time_eq_str("secret-token", "secret-toke"));
        assert!(!constant_time_eq_str("secret-token", ""));
    }
}
