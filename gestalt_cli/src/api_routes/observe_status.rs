//! Server-side observe diagnostics (F08-08).
//!
//! Read-only endpoints mounted behind the bus auth middleware:
//! - `GET /api/observe/status`
//! - `GET /api/observe/sessions?active_within_secs=900`
//! - `GET /api/observe/delivery/{event_id}`

use crate::bus::BusState;
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    Json,
};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use gestalt_state::ShadowStore;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use tracing::warn;

type ApiError = (StatusCode, Json<Value>);
type ApiResult = Result<Json<Value>, ApiError>;

const DEFAULT_ACTIVE_WITHIN_SECS: u64 = 900;
const MIN_ACTIVE_WITHIN_SECS: u64 = 60;
const MAX_ACTIVE_WITHIN_SECS: u64 = 86_400;
const SESSION_TIMELINE_LIMIT: i64 = 5_000;
const SHADOW_EVENT_ID_MAX_LEN: usize = 128;

fn validate_shadow_event_id(value: &str) -> Option<&str> {
    if value.is_empty() || value.len() > SHADOW_EVENT_ID_MAX_LEN {
        return None;
    }
    if !value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
    {
        return None;
    }
    Some(value)
}

fn json_error(status: StatusCode, code: &str, message: &str) -> ApiError {
    (
        status,
        Json(json!({
            "error": code,
            "message": message,
        })),
    )
}

fn format_ts(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn zero_outbox() -> Value {
    json!({
        "pending": 0,
        "claimed": 0,
        "retry": 0,
        "acked": 0,
        "due": 0,
        "oldest_due_at": null,
    })
}

fn zero_xavier() -> Value {
    json!({
        "pending": 0,
        "claimed": 0,
        "retry": 0,
        "sent": 0,
        "verified": 0,
        "due": 0,
        "oldest_due_at": null,
    })
}

fn degraded_shadow() -> Value {
    json!({
        "available": false,
        "healthy": false,
        "health": "degraded",
        "receipts_count": 0,
        "outbox": zero_outbox(),
        "xavier": zero_xavier(),
        "sources": [],
        "cursor_count": 0,
    })
}

fn shadow_status(store: Option<&ShadowStore>, now: DateTime<Utc>) -> Value {
    let Some(store) = store else {
        return degraded_shadow();
    };

    let mut degraded = false;

    let receipts_count = match store.receipt_count() {
        Ok(count) => count,
        Err(e) => {
            warn!(error = %e, "observe status: failed to read shadow receipt count");
            degraded = true;
            0
        },
    };

    let outbox = match store.outbox_stats(now) {
        Ok(stats) => json!({
            "pending": stats.pending,
            "claimed": stats.claimed,
            "retry": stats.retry,
            "acked": stats.acked,
            "due": stats.due,
            "oldest_due_at": stats.oldest_due_at,
        }),
        Err(e) => {
            warn!(error = %e, "observe status: failed to read outbox stats");
            degraded = true;
            zero_outbox()
        },
    };

    let xavier = match store.xavier_delivery_stats(now) {
        Ok(stats) => json!({
            "pending": stats.pending,
            "claimed": stats.claimed,
            "retry": stats.retry,
            "sent": stats.sent,
            "verified": stats.verified,
            "due": stats.due,
            "oldest_due_at": stats.oldest_due_at,
        }),
        Err(e) => {
            warn!(error = %e, "observe status: failed to read Xavier delivery stats");
            degraded = true;
            zero_xavier()
        },
    };

    let mut sources = Vec::new();
    let mut cursor_count: i64 = 0;
    match store.list_sources() {
        Ok(list) => {
            for source in list {
                match store.list_cursors(&source.source) {
                    Ok(cursors) => {
                        cursor_count = cursor_count.saturating_add(cursors.len() as i64);
                    },
                    Err(e) => {
                        warn!(
                            source = %source.source,
                            error = %e,
                            "observe status: failed to list shadow cursors"
                        );
                        degraded = true;
                    },
                }
                sources.push(json!({
                    "source": source.source,
                    "adapter_version": source.adapter_version,
                    "generation": source.generation,
                    "status": source.status,
                    "last_probe_at": source.last_probe_at,
                    "last_poll_at": source.last_poll_at,
                    "updated_at": source.updated_at,
                }));
            }
        },
        Err(e) => {
            warn!(error = %e, "observe status: failed to list shadow sources");
            degraded = true;
        },
    }

    let healthy = !degraded;
    json!({
        "available": true,
        "healthy": healthy,
        "health": if healthy { "healthy" } else { "degraded" },
        "receipts_count": receipts_count,
        "outbox": outbox,
        "xavier": xavier,
        "sources": sources,
        "cursor_count": cursor_count,
    })
}

/// `GET /api/observe/status` — aggregate bus/shadow/Xavier health snapshot.
pub async fn observe_status_http(State(state): State<BusState>) -> ApiResult {
    let now = Utc::now();

    let timeline_count = state.db.event_count().map_err(|e| {
        warn!(error = %e, "observe status: failed to count timeline events");
        json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "failed to read timeline count",
        )
    })?;

    let last_event = match state.db.query_timeline(None, None, None, None, 1) {
        Ok(rows) => rows.last().map(|row| {
            json!({
                "seq": row.seq,
                "created_at": format_ts(row.created_at),
                "agent": row.agent_id,
                "event_type": row.event_type,
            })
        }),
        Err(e) => {
            warn!(error = %e, "observe status: failed to read latest timeline event");
            return Err(json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "failed to read latest timeline event",
            ));
        },
    };

    Ok(Json(json!({
        "status": "ok",
        "generated_at": format_ts(now),
        "shadow": shadow_status(state.shadow_store.as_ref(), now),
        "timeline_count": timeline_count,
        "last_event": last_event,
        "sink_configured": state.sink.is_some(),
    })))
}

#[derive(Debug, Deserialize)]
pub struct SessionsQuery {
    pub active_within_secs: Option<u64>,
}

#[derive(Debug, Default)]
struct XavierStateCounts {
    verified: u64,
    pending: u64,
    claimed: u64,
    retry: u64,
    sent: u64,
}

impl XavierStateCounts {
    fn record(&mut self, state: &str) {
        match state {
            "verified" => self.verified = self.verified.saturating_add(1),
            "pending" => self.pending = self.pending.saturating_add(1),
            "claimed" => self.claimed = self.claimed.saturating_add(1),
            "retry" => self.retry = self.retry.saturating_add(1),
            "sent" => self.sent = self.sent.saturating_add(1),
            _ => {},
        }
    }
}

#[derive(Debug)]
struct SessionAgg {
    session_alias: String,
    agent: Option<String>,
    project: Option<String>,
    model: Option<String>,
    last_event_type: String,
    last_seq: i64,
    last_seen_at: DateTime<Utc>,
    events: u64,
    xavier_states: XavierStateCounts,
}

fn parse_rfc3339(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

fn valid_alias(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

fn extract_session_alias(meta: &Map<String, Value>) -> Option<&str> {
    for key in ["session_alias", "thread_alias", "opencode_session_alias"] {
        if let Some(alias) = meta.get(key).and_then(Value::as_str) {
            let trimmed = alias.trim();
            if valid_alias(trimmed) {
                return Some(trimmed);
            }
        }
    }
    None
}

fn extract_event_id(meta: &Map<String, Value>) -> Option<String> {
    let candidate = meta.get("event_id").and_then(Value::as_str)?;
    validate_shadow_event_id(candidate).map(str::to_string)
}

fn meta_str(meta: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        meta.get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    })
}

/// `GET /api/observe/sessions?active_within_secs=900` — active sessions derived
/// from recent timeline events (sanitized aliases only, never raw IDs/content).
pub async fn observe_sessions_http(
    State(state): State<BusState>,
    Query(query): Query<SessionsQuery>,
) -> ApiResult {
    let now = Utc::now();
    let active_within_secs = query
        .active_within_secs
        .unwrap_or(DEFAULT_ACTIVE_WITHIN_SECS)
        .clamp(MIN_ACTIVE_WITHIN_SECS, MAX_ACTIVE_WITHIN_SECS);
    let cutoff = now - Duration::seconds(active_within_secs as i64);

    let rows = state
        .db
        .query_timeline(None, None, None, None, SESSION_TIMELINE_LIMIT)
        .map_err(|e| {
            warn!(error = %e, "observe sessions: failed to query timeline");
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "failed to query timeline",
            )
        })?;

    let mut sessions: HashMap<String, SessionAgg> = HashMap::new();
    let mut session_events: Vec<(String, String)> = Vec::new();
    let mut seen_event_ids: HashSet<String> = HashSet::new();
    let mut unique_event_ids: Vec<String> = Vec::new();

    for row in rows {
        let payload: Value = match serde_json::from_str(&row.payload) {
            Ok(value) => value,
            Err(_) => continue,
        };
        let Some(meta) = payload.get("metadata").and_then(Value::as_object) else {
            continue;
        };
        let Some(alias) = extract_session_alias(meta) else {
            continue;
        };
        let parsed_ts = payload
            .get("ts")
            .and_then(Value::as_str)
            .and_then(parse_rfc3339);
        let seen_at = parsed_ts.unwrap_or(row.created_at);
        // Unparseable timestamps are treated as recent by sequence (the query
        // already selected the recent tail).
        if let Some(ts) = parsed_ts {
            if ts < cutoff {
                continue;
            }
        }

        let agent = row.agent_id.clone().or_else(|| {
            payload
                .get("agent")
                .and_then(Value::as_str)
                .map(str::to_string)
        });
        let project = row.project.clone().or_else(|| {
            payload
                .get("project")
                .and_then(Value::as_str)
                .map(str::to_string)
        });
        let model = meta_str(meta, &["model", "llm"]);

        if let Some(event_id) = extract_event_id(meta) {
            if seen_event_ids.insert(event_id.clone()) {
                unique_event_ids.push(event_id.clone());
            }
            session_events.push((alias.to_string(), event_id));
        }

        let seq = row.seq.unwrap_or(0);
        let entry = sessions
            .entry(alias.to_string())
            .or_insert_with(|| SessionAgg {
                session_alias: alias.to_string(),
                agent: None,
                project: None,
                model: None,
                last_event_type: row.event_type.clone(),
                last_seq: seq,
                last_seen_at: seen_at,
                events: 0,
                xavier_states: XavierStateCounts::default(),
            });

        entry.events = entry.events.saturating_add(1);
        if seq >= entry.last_seq {
            entry.last_seq = seq;
            entry.last_event_type = row.event_type.clone();
            entry.last_seen_at = seen_at;
        }
        if agent.is_some() {
            entry.agent = agent;
        }
        if project.is_some() {
            entry.project = project;
        }
        if model.is_some() {
            entry.model = model;
        }
    }

    let delivery_states = match state.shadow_store.as_ref() {
        Some(store) if !unique_event_ids.is_empty() => {
            match store.get_xavier_delivery_states(&unique_event_ids) {
                Ok(states) => states,
                Err(e) => {
                    warn!(
                        event_count = unique_event_ids.len(),
                        error = %e,
                        "observe sessions: failed to batch-read Xavier delivery states"
                    );
                    HashMap::new()
                },
            }
        },
        _ => HashMap::new(),
    };

    for (session_alias, event_id) in session_events {
        if let Some(state_name) = delivery_states.get(&event_id) {
            if let Some(entry) = sessions.get_mut(&session_alias) {
                entry.xavier_states.record(state_name);
            }
        }
    }

    let mut sessions: Vec<SessionAgg> = sessions.into_values().collect();
    sessions.sort_by(|a, b| {
        b.last_seq
            .cmp(&a.last_seq)
            .then_with(|| a.session_alias.cmp(&b.session_alias))
    });

    let sessions_json: Vec<Value> = sessions
        .into_iter()
        .map(|session| {
            json!({
                "session_alias": session.session_alias,
                "agent": session.agent,
                "project": session.project,
                "model": session.model,
                "last_event_type": session.last_event_type,
                "last_seq": session.last_seq,
                "last_seen_at": format_ts(session.last_seen_at),
                "events": session.events,
                "xavier_states": {
                    "verified": session.xavier_states.verified,
                    "pending": session.xavier_states.pending,
                    "claimed": session.xavier_states.claimed,
                    "retry": session.xavier_states.retry,
                    "sent": session.xavier_states.sent,
                },
            })
        })
        .collect();

    Ok(Json(json!({
        "generated_at": format_ts(now),
        "active_within_secs": active_within_secs,
        "sessions": sessions_json,
    })))
}

/// `GET /api/observe/delivery/{event_id}` — durable receipt and Xavier delivery
/// state for one shadow event id.
pub async fn observe_delivery_http(
    State(state): State<BusState>,
    Path(event_id): Path<String>,
) -> ApiResult {
    if validate_shadow_event_id(&event_id).is_none() {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "invalid_event_id",
            "event_id must be 1-128 chars of [A-Za-z0-9._:-]",
        ));
    }

    let Some(store) = state.shadow_store.as_ref() else {
        return Err(json_error(
            StatusCode::NOT_FOUND,
            "not_found",
            "no receipt or Xavier delivery found for event_id",
        ));
    };

    let receipt = store.get_receipt(&event_id).map_err(|e| {
        warn!(event_id = %event_id, error = %e, "observe delivery: failed to read receipt");
        json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "failed to read receipt",
        )
    })?;

    let delivery = store.get_xavier_delivery(&event_id).map_err(|e| {
        warn!(event_id = %event_id, error = %e, "observe delivery: failed to read Xavier delivery");
        json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "failed to read Xavier delivery",
        )
    })?;

    if receipt.is_none() && delivery.is_none() {
        return Err(json_error(
            StatusCode::NOT_FOUND,
            "not_found",
            "no receipt or Xavier delivery found for event_id",
        ));
    }

    let receipt_json = receipt.map(|r| {
        json!({
            "event_id": r.event_id,
            "source": r.source,
            "timeline_seq": r.timeline_seq,
            "accepted_at": r.accepted_at,
        })
    });

    let delivery_json = delivery.map(|d| {
        json!({
            "event_id": d.event_id,
            "source": d.source,
            "state": d.state,
            "remote_id": d.remote_id,
            "remote_status": d.remote_status,
            "attempts": d.attempts,
            "next_attempt_at": d.next_attempt_at,
            "last_error": d.last_error,
            "created_at": d.created_at,
            "updated_at": d.updated_at,
            "verified_at": d.verified_at,
        })
    });

    Ok(Json(json!({
        "status": "ok",
        "event_id": event_id,
        "receipt": receipt_json,
        "xavier_delivery": delivery_json,
    })))
}
