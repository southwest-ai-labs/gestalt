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
    body::Bytes,
    extract::{DefaultBodyLimit, Path, Query, Request, State},
    http::{HeaderMap, StatusCode},
    middleware::{self, Next},
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use gestalt_router::{
    event_bus::{extract_shadow_event_id, handle_event, handle_events_batch, BusEvent},
    health::{HealthCache, HealthReport, HealthStatus},
    xavier_sink::XavierEventSink,
};
use gestalt_state::{ShadowStore, StateDb};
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
    /// Durable shadow store backing idempotent batch receipts (F08-05).
    pub shadow_store: Option<ShadowStore>,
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
        .route(
            "/api/dashboard/thinking/{id}/approve",
            post(dashboard_thinking_approve_http),
        )
        .route(
            "/api/dashboard/thinking/{id}/reject",
            post(dashboard_thinking_reject_http),
        )
        .route("/api/dashboard/quota", get(dashboard_quota_http))
        .route("/api/dashboard/runs", get(dashboard_runs_http))
        .route(
            "/api/dashboard/runs/{id}/diff",
            get(dashboard_run_diff_http),
        )
        .route("/api/dashboard/runs/{id}/pr", post(dashboard_run_pr_http))
        .route("/api/health/providers", get(providers_health_http))
        .route(
            "/api/observe/status",
            get(crate::api_routes::observe_status::observe_status_http),
        )
        .route(
            "/api/observe/sessions",
            get(crate::api_routes::observe_status::observe_sessions_http),
        )
        .route(
            "/api/observe/delivery/{event_id}",
            get(crate::api_routes::observe_status::observe_delivery_http),
        )
        .layer(middleware::from_fn(auth_middleware))
        .layer(DefaultBodyLimit::max(2 * 1024 * 1024))
        .with_state(state)
}

/// `POST /api/event` — accept a BusEvent from any agent.
pub async fn handle_event_http(
    State(state): State<BusState>,
    Json(ev): Json<BusEvent>,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    let shadow_id = extract_shadow_event_id(&ev);
    // F08 events use verified delivery through `xavier_deliveries`; only legacy
    // events without a valid shadow id keep the blind legacy sink.
    let result = if shadow_id.is_some() {
        handle_event(&state.db, &ev, None).await
    } else {
        handle_event(&state.db, &ev, state.sink.as_deref()).await
    }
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

    if let (Some(_seq), Some(event_id), Some(store)) =
        (result, shadow_id.as_deref(), state.shadow_store.as_ref())
    {
        // F08 events are delivered only by the single background worker that
        // claims due rows from `xavier_deliveries`; never spawn per-request.
        let now = chrono::Utc::now();
        match store.enqueue_xavier_delivery(event_id, receipt_source(&ev), now, now) {
            Ok(true) => {
                info!(
                    event_id = %event_id,
                    "Xavier delivery enqueued for background worker"
                );
            },
            Ok(false) => {
                info!(
                    event_id = %event_id,
                    "Xavier delivery already enqueued; skipping duplicate enqueue"
                );
            },
            Err(e) => {
                warn!(
                    event_id = %event_id,
                    error = %e,
                    "failed to enqueue Xavier delivery (event preserved in StateDb)"
                );
            },
        }
    }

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

/// Serializes batch receipt bookkeeping inside this process so a receipt
/// check + timeline persist + receipt insert cannot interleave with another
/// batch request handled by the same bus instance.
static BATCH_RECEIPT_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Per-event outcome returned by `POST /api/events/batch`.
///
/// - Newly persisted event: `{"accepted":true,"duplicate":false,"seq":N}`.
/// - Idempotent replay / duplicate receipt: `{"accepted":false,"duplicate":true,"seq":N}`
///   with `seqs[i]` also set to the existing timeline sequence (documented
///   choice; no new timeline row is written and the event is not re-streamed).
/// - Legacy hash-deduped event without durable receipt: `{"accepted":false,"duplicate":true,"seq":null}`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
struct BatchEventReceipt {
    accepted: bool,
    duplicate: bool,
    seq: Option<i64>,
}

fn receipt_source(ev: &BusEvent) -> &str {
    ev.metadata
        .get("source")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let agent = ev.agent.trim();
            if agent.is_empty() {
                None
            } else {
                Some(agent)
            }
        })
        .unwrap_or("bus")
}

/// `POST /api/events/batch` — accept a batch of BusEvents and persist them in a single
/// SQLite `BEGIN IMMEDIATE` transaction (F07), with periodic passive WAL checkpoint + retention.
///
/// F08-05: when a durable [`ShadowStore`] is configured, events carrying a
/// valid shadow `event_id` in metadata get durable receipts. Replays with an
/// existing receipt never touch the timeline, even across restarts or after
/// the 300s hash-dedup window. Legacy events keep the previous behavior.
pub async fn handle_events_batch_http(
    State(state): State<BusState>,
    Json(events): Json<Vec<BusEvent>>,
) -> Result<Json<serde_json::Value>, (axum::http::StatusCode, String)> {
    let receipt_guard = BATCH_RECEIPT_LOCK.lock().await;

    let event_count = events.len();
    let event_ids: Vec<Option<String>> = events.iter().map(extract_shadow_event_id).collect();
    let mut seqs: Vec<Option<i64>> = vec![None; event_count];
    let mut receipts: Vec<Option<BatchEventReceipt>> = vec![None; event_count];
    let mut pending_indices: Vec<usize> = Vec::with_capacity(event_count);
    let mut first_seen_in_batch: std::collections::HashMap<&str, usize> =
        std::collections::HashMap::new();
    let mut intra_batch_dups: Vec<(usize, usize)> = Vec::new();

    // Pre-check durable receipts in one chunked query: already-accepted ids
    // skip timeline persistence.
    let existing_receipts = if let Some(store) = state.shadow_store.as_ref() {
        let shadow_ids: Vec<&str> = event_ids.iter().filter_map(|id| id.as_deref()).collect();
        if shadow_ids.is_empty() {
            std::collections::HashMap::new()
        } else {
            match store.get_receipts_batch(&shadow_ids) {
                Ok(map) => map,
                Err(e) => {
                    warn!(
                        error = %e,
                        "failed to read durable bus receipts batch; falling back to timeline dedup"
                    );
                    std::collections::HashMap::new()
                },
            }
        }
    } else {
        std::collections::HashMap::new()
    };

    for i in 0..event_count {
        if state.shadow_store.is_some() {
            if let Some(event_id) = event_ids[i].as_deref() {
                if let Some(existing) = existing_receipts.get(event_id) {
                    seqs[i] = Some(existing.timeline_seq);
                    receipts[i] = Some(BatchEventReceipt {
                        accepted: false,
                        duplicate: true,
                        seq: Some(existing.timeline_seq),
                    });
                    continue;
                }
                if let Some(&first_idx) = first_seen_in_batch.get(event_id) {
                    intra_batch_dups.push((i, first_idx));
                    continue;
                }
                first_seen_in_batch.insert(event_id, i);
            }
        }
        pending_indices.push(i);
    }

    let pending_events: Vec<BusEvent> =
        pending_indices.iter().map(|&i| events[i].clone()).collect();
    // Persist only; Xavier dispatch is decided per event below so F08 events
    // never go through the blind legacy sink and legacy events keep working.
    let persisted = handle_events_batch(&state.db, &pending_events, None)
        .await
        .map_err(|e| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, e))?;

    for (&i, seq) in pending_indices.iter().zip(persisted) {
        seqs[i] = seq;
    }

    // Record receipts and enqueue Xavier deliveries in a single transaction,
    // and derive per-position outcomes for pending events.
    if let Some(store) = state.shadow_store.as_ref() {
        let mut to_record_indices: Vec<usize> = Vec::new();
        let mut to_record_entries: Vec<gestalt_state::BatchReceiptEntry<'_>> = Vec::new();
        let mut deduped_shadow_indices: Vec<usize> = Vec::new();

        for &i in &pending_indices {
            if let Some(event_id) = event_ids[i].as_deref() {
                if let Some(seq) = seqs[i] {
                    to_record_indices.push(i);
                    to_record_entries.push(gestalt_state::BatchReceiptEntry {
                        event_id,
                        source: receipt_source(&events[i]),
                        timeline_seq: seq,
                    });
                } else {
                    deduped_shadow_indices.push(i);
                }
            } else {
                let seq = seqs[i];
                receipts[i] = Some(BatchEventReceipt {
                    accepted: seq.is_some(),
                    duplicate: seq.is_none(),
                    seq,
                });
            }
        }

        if !to_record_entries.is_empty() {
            let now = chrono::Utc::now();
            match store.record_receipts_and_enqueue_xavier_batch(&to_record_entries, now) {
                Ok(outcomes) => {
                    for (&i, outcome) in to_record_indices.iter().zip(outcomes) {
                        match outcome {
                            gestalt_state::BatchReceiptWriteOutcome::Inserted => {
                                receipts[i] = Some(BatchEventReceipt {
                                    accepted: true,
                                    duplicate: false,
                                    seq: seqs[i],
                                });
                            },
                            gestalt_state::BatchReceiptWriteOutcome::AlreadyExists(Some(
                                existing,
                            )) => {
                                // Receipt appeared concurrently; prefer the durable
                                // receipt's sequence and report a duplicate.
                                seqs[i] = Some(existing.timeline_seq);
                                receipts[i] = Some(BatchEventReceipt {
                                    accepted: false,
                                    duplicate: true,
                                    seq: Some(existing.timeline_seq),
                                });
                            },
                            gestalt_state::BatchReceiptWriteOutcome::AlreadyExists(None) => {
                                receipts[i] = Some(BatchEventReceipt {
                                    accepted: true,
                                    duplicate: false,
                                    seq: seqs[i],
                                });
                            },
                        }
                    }
                },
                Err(e) => {
                    warn!(
                        count = to_record_entries.len(),
                        error = %e,
                        "failed to persist durable bus receipts batch; events remain in timeline"
                    );
                    for &i in &to_record_indices {
                        receipts[i] = Some(BatchEventReceipt {
                            accepted: true,
                            duplicate: false,
                            seq: seqs[i],
                        });
                    }
                },
            }
        }

        if !deduped_shadow_indices.is_empty() {
            // Internal hash dedup yielded no seq; if a receipt exists after the
            // transaction, reuse its timeline sequence.
            let deduped_ids: Vec<&str> = deduped_shadow_indices
                .iter()
                .filter_map(|&i| event_ids[i].as_deref())
                .collect();
            let fallback_receipts = match store.get_receipts_batch(&deduped_ids) {
                Ok(map) => map,
                Err(e) => {
                    warn!(
                        error = %e,
                        "failed to check durable bus receipts after internal dedup"
                    );
                    std::collections::HashMap::new()
                },
            };
            for &i in &deduped_shadow_indices {
                let existing_seq = event_ids[i]
                    .as_deref()
                    .and_then(|id| fallback_receipts.get(id))
                    .map(|r| r.timeline_seq);
                if let Some(seq) = existing_seq {
                    seqs[i] = Some(seq);
                }
                receipts[i] = Some(BatchEventReceipt {
                    accepted: false,
                    duplicate: true,
                    seq: existing_seq,
                });
            }
        }
    } else {
        for &i in &pending_indices {
            let seq = seqs[i];
            receipts[i] = Some(BatchEventReceipt {
                accepted: seq.is_some(),
                duplicate: seq.is_none(),
                seq,
            });
        }
    }

    // Intra-batch duplicate shadow event_ids reuse the first occurrence's sequence.
    for (dup_idx, first_idx) in intra_batch_dups {
        let first_seq = seqs[first_idx];
        seqs[dup_idx] = first_seq;
        receipts[dup_idx] = Some(BatchEventReceipt {
            accepted: false,
            duplicate: true,
            seq: first_seq,
        });
    }

    // Database persistence is complete; release the lock before WebSocket
    // fan-out, legacy sink spawning, and periodic maintenance.
    drop(receipt_guard);

    let receipts: Vec<BatchEventReceipt> = receipts
        .into_iter()
        .map(|r| {
            r.unwrap_or(BatchEventReceipt {
                accepted: false,
                duplicate: true,
                seq: None,
            })
        })
        .collect();

    let mut accepted = 0usize;
    let mut deduped = 0usize;
    let mut legacy_sink_events: Vec<BusEvent> = Vec::new();
    for (i, receipt) in receipts.iter().enumerate() {
        if receipt.accepted {
            accepted += 1;
            let ev = &events[i];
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

            // F08 shadow events with a store were already enqueued in
            // `record_receipts_and_enqueue_xavier_batch`; F08 events without a
            // shadow store never fall back to the blind legacy sink.
            if event_ids[i].is_none() && state.sink.is_some() {
                legacy_sink_events.push(ev.clone());
            }
        } else {
            deduped += 1;
        }
    }

    if !legacy_sink_events.is_empty() {
        if let Some(sink) = state.sink.clone() {
            tokio::spawn(async move {
                for ev in legacy_sink_events {
                    if let Err(e) = sink.sink(&ev).await {
                        warn!(
                            agent = %ev.agent,
                            event_type = %ev.event_type,
                            error = %e,
                            "Xavier legacy sink failed for batch event (event preserved in StateDb)"
                        );
                    }
                }
            });
        }
    }

    if accepted > 0 {
        let prev =
            BATCH_PERSIST_COUNTER.fetch_add(accepted as u64, std::sync::atomic::Ordering::Relaxed);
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
        "receipts": receipts,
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

#[derive(Debug, Default, Deserialize)]
struct InsightDecisionRequest {
    note: Option<String>,
}

/// Serializes load + modify + save of the insight queue file inside this
/// process, so two simultaneous decisions cannot overwrite each other.
static INSIGHT_QUEUE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

type ThinkingActionError = (StatusCode, Json<serde_json::Value>);

fn thinking_action_error(status: StatusCode, error: &str, message: String) -> ThinkingActionError {
    (
        status,
        Json(serde_json::json!({
            "error": error,
            "message": message,
        })),
    )
}

fn parse_insight_decision_note(body: &Bytes) -> Result<Option<String>, ThinkingActionError> {
    if body.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(None);
    }
    let payload: InsightDecisionRequest = serde_json::from_slice(body).map_err(|e| {
        thinking_action_error(
            StatusCode::BAD_REQUEST,
            "Bad Request",
            format!("Invalid JSON payload: {e}"),
        )
    })?;
    Ok(payload.note.and_then(|n| {
        let trimmed = n.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    }))
}

/// Requires a JSON content type even when the body is empty. Browsers must then
/// send a CORS preflight, so another website cannot submit a decision to a
/// loopback bus that runs without a token.
fn require_json_content_type(headers: &HeaderMap) -> Result<(), ThinkingActionError> {
    let is_json = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"));
    if is_json {
        return Ok(());
    }
    Err(thinking_action_error(
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        "Unsupported Media Type",
        "Expected Content-Type: application/json".to_string(),
    ))
}

fn update_dashboard_thinking_status(
    id: &str,
    status: gestalt_router::xavier_cognitive::InsightStatus,
    headers: &HeaderMap,
    body: &Bytes,
) -> Result<
    (
        gestalt_router::xavier_cognitive::PendingInsight,
        gestalt_router::dashboard_api::DashboardThinkingResponse,
    ),
    ThinkingActionError,
> {
    require_json_content_type(headers)?;
    let note = parse_insight_decision_note(body)?;
    let _guard = INSIGHT_QUEUE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let path = repo_root().join(".gestalt").join("pending-insights.json");
    let mut queue = gestalt_router::xavier_cognitive::InsightApprovalQueue::load_or_default(&path)
        .map_err(|e| {
            thinking_action_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Internal Server Error",
                e,
            )
        })?;
    let item = queue
        .set_status(id, status, note)
        .map_err(|e| thinking_action_error(StatusCode::NOT_FOUND, "Not Found", e))?
        .clone();
    queue.save(&path).map_err(|e| {
        thinking_action_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal Server Error",
            e,
        )
    })?;
    Ok((
        item,
        gestalt_router::dashboard_api::build_thinking_dashboard(&queue),
    ))
}

/// `POST /api/dashboard/thinking/{id}/approve` — approve a pending insight and
/// promote it to the bus, like `gestalt insights approve`. Promotion is
/// fail-open: the approval stays saved if the event cannot be stored.
async fn dashboard_thinking_approve_http(
    State(state): State<BusState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<gestalt_router::dashboard_api::DashboardThinkingResponse>, ThinkingActionError> {
    let (item, dashboard) = update_dashboard_thinking_status(
        &id,
        gestalt_router::xavier_cognitive::InsightStatus::Approved,
        &headers,
        &body,
    )?;
    let ev = BusEvent::new("gestalt", "insight_approved", item.content.clone())
        .with_project(item.project_id.clone())
        .with_metadata(serde_json::to_value(&item).unwrap_or_default());
    if let Err((_, e)) = handle_event_http(State(state), Json(ev)).await {
        warn!(insight_id = %item.id, error = %e, "approved insight was not promoted to the bus");
    }
    Ok(Json(dashboard))
}

/// `POST /api/dashboard/thinking/{id}/reject` — reject a pending insight.
async fn dashboard_thinking_reject_http(
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<gestalt_router::dashboard_api::DashboardThinkingResponse>, ThinkingActionError> {
    update_dashboard_thinking_status(
        &id,
        gestalt_router::xavier_cognitive::InsightStatus::Rejected,
        &headers,
        &body,
    )
    .map(|(_, dashboard)| Json(dashboard))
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

#[derive(Debug, Default, Deserialize)]
struct RunsQuery {
    limit: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
struct RunDiffQuery {
    agent: Option<String>,
}

/// `GET /api/dashboard/runs?limit=20` — recent orchestration runs with diff/conflict metadata.
async fn dashboard_runs_http(
    State(state): State<BusState>,
    Query(q): Query<RunsQuery>,
) -> Result<
    Json<gestalt_router::dashboard_api::DashboardRunsResponse>,
    (StatusCode, Json<serde_json::Value>),
> {
    let limit = q.limit.unwrap_or(20).clamp(1, 100);
    let runs = state.db.list_runs(limit).map_err(|e| {
        thinking_action_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal Server Error",
            e.to_string(),
        )
    })?;
    let summaries = runs
        .iter()
        .map(gestalt_router::dashboard_api::run_record_to_summary)
        .collect();
    Ok(Json(gestalt_router::dashboard_api::DashboardRunsResponse {
        runs: summaries,
    }))
}

/// `GET /api/dashboard/runs/{id}/diff?agent=` — structured unified diff for a run.
async fn dashboard_run_diff_http(
    State(state): State<BusState>,
    Path(id): Path<String>,
    Query(q): Query<RunDiffQuery>,
) -> Result<Json<gestalt_router::dashboard_api::DashboardRunDiffResponse>, ThinkingActionError> {
    let run = state
        .db
        .resolve_run(&id)
        .map_err(|e| thinking_action_error(StatusCode::BAD_REQUEST, "Bad Request", e.to_string()))?
        .ok_or_else(|| {
            thinking_action_error(
                StatusCode::NOT_FOUND,
                "Not Found",
                format!("Run '{id}' not found"),
            )
        })?;

    let fallback_root = repo_root();
    let repo_dir = gestalt_router::git_review::effective_repo_dir(&run, &fallback_root);
    let agent = q.agent.clone();

    let diff = tokio::task::spawn_blocking(move || {
        gestalt_router::git_review::compute_dashboard_run_diff(
            &run,
            agent.as_deref(),
            &repo_dir,
            gestalt_router::git_review::DEFAULT_MAX_FILE_DIFF_BYTES,
            gestalt_router::git_review::DEFAULT_MAX_FILE_DIFF_LINES,
            gestalt_router::git_review::DEFAULT_MAX_TOTAL_DIFF_BYTES,
        )
    })
    .await
    .map_err(|e| {
        thinking_action_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal Server Error",
            format!("Diff worker failed: {e}"),
        )
    })?
    .map_err(review_error_to_http)?;

    Ok(Json(diff))
}

/// `POST /api/dashboard/runs/{id}/pr` — push integration branch and create a GitHub PR via `gh`.
async fn dashboard_run_pr_http(
    State(state): State<BusState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<gestalt_router::dashboard_api::CreatePrResponse>, ThinkingActionError> {
    require_json_content_type(&headers)?;

    let payload: gestalt_router::dashboard_api::CreatePrRequest =
        if body.iter().all(|b| b.is_ascii_whitespace()) {
            Default::default()
        } else {
            serde_json::from_slice(&body).map_err(|e| {
                thinking_action_error(
                    StatusCode::BAD_REQUEST,
                    "Bad Request",
                    format!("Invalid JSON payload: {e}"),
                )
            })?
        };

    let run = state
        .db
        .resolve_run(&id)
        .map_err(|e| thinking_action_error(StatusCode::BAD_REQUEST, "Bad Request", e.to_string()))?
        .ok_or_else(|| {
            thinking_action_error(
                StatusCode::NOT_FOUND,
                "Not Found",
                format!("Run '{id}' not found"),
            )
        })?;

    let fallback_root = repo_root();
    let repo_dir = gestalt_router::git_review::effective_repo_dir(&run, &fallback_root);
    let db = Arc::clone(&state.db);

    let response = tokio::task::spawn_blocking(move || {
        gestalt_router::git_review::push_and_create_pr(
            &db,
            &run,
            &repo_dir,
            payload.title.as_deref(),
            payload.base_branch.as_deref(),
            payload.draft,
        )
    })
    .await
    .map_err(|e| {
        thinking_action_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal Server Error",
            format!("PR worker failed: {e}"),
        )
    })?
    .map_err(review_error_to_http)?;

    Ok(Json(response))
}

fn review_error_to_http(err: gestalt_router::git_review::ReviewError) -> ThinkingActionError {
    use gestalt_router::git_review::ReviewError;
    match err {
        ReviewError::NotFound(msg) => {
            thinking_action_error(StatusCode::NOT_FOUND, "Not Found", msg)
        },
        ReviewError::MergeConflicts {
            conflicts,
            preserved_branches,
        } => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": "MergeConflicts",
                "message": format!(
                    "Run has {} unresolved merge conflict(s); resolve conflicts before pushing or opening a pull request.",
                    conflicts.len()
                ),
                "conflicts": conflicts,
                "preserved_branches": preserved_branches,
            })),
        ),
        ReviewError::ProtectedBranch(msg) => {
            thinking_action_error(StatusCode::CONFLICT, "ProtectedBranch", msg)
        },
        ReviewError::InvalidRef(msg) => {
            thinking_action_error(StatusCode::BAD_REQUEST, "InvalidRef", msg)
        },
        ReviewError::GhError {
            message,
            auth_required,
        } => (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({
                "error": if auth_required { "GhAuthRequired" } else { "GhError" },
                "message": message,
                "auth_required": auth_required,
            })),
        ),
        ReviewError::GitError(msg) => {
            thinking_action_error(StatusCode::INTERNAL_SERVER_ERROR, "GitError", msg)
        },
        ReviewError::StateError(msg) => {
            thinking_action_error(StatusCode::INTERNAL_SERVER_ERROR, "StateError", msg)
        },
    }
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

    // Durable shadow store for F08 batch receipts (additive tables, fail-open).
    let shadow_store = match ShadowStore::new((*db).clone()) {
        Ok(store) => Some(store),
        Err(e) => {
            warn!(
                error = %e,
                "failed to initialize shadow store; durable batch receipts disabled"
            );
            None
        },
    };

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

    let app = build_router(BusState {
        db,
        sink,
        shadow_store,
    });
    let addr = format!("{}:{}", host, port);

    info!("Gestalt Event Bus listening on http://{addr}");
    println!("📡 Gestalt Event Bus on http://{addr}");
    println!("   POST /api/event  — push a BusEvent");
    println!("   GET  /api/events — tail recent events");
    println!("   GET  /healthz    — liveness");
    println!("   GET  /dashboard  — observability dashboard (http://{addr}/dashboard)");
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
