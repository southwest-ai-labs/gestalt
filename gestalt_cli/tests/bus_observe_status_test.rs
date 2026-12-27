#![allow(clippy::await_holding_lock)]

// Integration tests for F08-08 observe endpoints (status, sessions, delivery).

#[path = "../src/api_routes/mod.rs"]
pub mod api_routes;
#[path = "../src/bus.rs"]
pub mod bus;

use axum::{
    body::Body,
    http::{Request, StatusCode},
    Router,
};
use bus::{build_router, BusState};
use chrono::{Duration, SecondsFormat, Utc};
use gestalt_core::application::agent::xavier::XavierClient;
use gestalt_router::event_bus::BusEvent;
use gestalt_router::xavier_sink::XavierEventSink;
use gestalt_state::{ShadowStore, StateDb};
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;

fn app_with(
    db: &Arc<StateDb>,
    store: Option<ShadowStore>,
    sink: Option<Arc<XavierEventSink>>,
) -> Router {
    build_router(BusState {
        db: db.clone(),
        sink,
        shadow_store: store,
    })
}

fn dummy_sink() -> Arc<XavierEventSink> {
    let client = XavierClient::new("http://127.0.0.1:1".to_string(), "test-token".to_string())
        .expect("build xavier client");
    Arc::new(XavierEventSink::new(client))
}

async fn get_json(app: Router, uri: &str) -> (StatusCode, Value) {
    let mut builder = Request::builder().method("GET").uri(uri);
    if let Some(token) = bus::configured_bus_token() {
        builder = builder.header("Authorization", format!("Bearer {token}"));
    }
    let req = builder.body(Body::empty()).expect("build request");
    let res = app.oneshot(req).await.expect("oneshot");
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .expect("read body");
    let value: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
        panic!(
            "expected JSON response, got {}",
            String::from_utf8_lossy(&bytes)
        )
    });
    (status, value)
}

fn persist(db: &StateDb, event: &BusEvent) -> i64 {
    gestalt_router::event_bus::persist_event(db, event).expect("persist event")
}

#[tokio::test]
async fn observe_status_without_shadow_store_is_ok_with_zeros() {
    let db = Arc::new(StateDb::open(":memory:").expect("db"));
    let app = app_with(&db, None, None);

    let (status, body) = get_json(app, "/api/observe/status").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "ok");
    assert!(chrono::DateTime::parse_from_rfc3339(
        body["generated_at"].as_str().expect("generated_at")
    )
    .is_ok());
    assert_eq!(body["shadow"]["available"], false);
    assert_eq!(body["shadow"]["healthy"], false);
    assert_eq!(body["shadow"]["health"], "degraded");
    assert_eq!(body["shadow"]["receipts_count"], 0);
    assert_eq!(body["shadow"]["outbox"]["pending"], 0);
    assert_eq!(body["shadow"]["xavier"]["verified"], 0);
    assert_eq!(body["shadow"]["sources"], json!([]));
    assert_eq!(body["shadow"]["cursor_count"], 0);
    assert_eq!(body["timeline_count"], 0);
    assert_eq!(body["last_event"], Value::Null);
    assert_eq!(body["sink_configured"], false);
}

#[tokio::test]
async fn observe_status_reports_shadow_stats_sources_and_last_event() {
    let db = Arc::new(StateDb::open(":memory:").expect("db"));
    let store = ShadowStore::new((*db).clone()).expect("shadow store");
    let now = Utc::now();

    store
        .insert_receipt("evt-receipt", "opencode", 7, now)
        .expect("insert receipt");
    store
        .enqueue_xavier_delivery("evt-pending", "opencode", now, now)
        .expect("enqueue pending");
    store
        .enqueue_xavier_delivery("evt-verified", "opencode", now, now)
        .expect("enqueue verified");
    store
        .mark_xavier_sent("evt-verified", "mem-1", Some("ok"), now)
        .expect("mark sent");
    store
        .mark_xavier_verified("evt-verified", now)
        .expect("mark verified");
    store
        .upsert_source("opencode", "v1", Some("active"), Some(now), Some(now), None)
        .expect("upsert source");
    store
        .upsert_cursor("opencode", "session", "default", "{}", now)
        .expect("upsert cursor");

    let first = BusEvent::new("shadow-opencode", "session_started", "one")
        .with_project("gestalt")
        .with_ts(now.to_rfc3339());
    let second = BusEvent::new("shadow-opencode", "run_finished", "two")
        .with_project("gestalt")
        .with_ts(now.to_rfc3339());
    let _ = persist(&db, &first);
    let seq2 = persist(&db, &second);

    let app = app_with(&db, Some(store), Some(dummy_sink()));
    let (status, body) = get_json(app, "/api/observe/status").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "ok");
    assert_eq!(body["shadow"]["available"], true);
    assert_eq!(body["shadow"]["healthy"], true);
    assert_eq!(body["shadow"]["health"], "healthy");
    assert_eq!(body["shadow"]["receipts_count"], 1);
    assert_eq!(body["shadow"]["outbox"]["pending"], 0);
    assert_eq!(body["shadow"]["xavier"]["pending"], 1);
    assert_eq!(body["shadow"]["xavier"]["verified"], 1);
    assert_eq!(body["shadow"]["cursor_count"], 1);
    let sources = body["shadow"]["sources"].as_array().expect("sources array");
    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0]["source"], "opencode");
    assert_eq!(sources[0]["adapter_version"], "v1");
    assert_eq!(body["timeline_count"], 2);
    assert_eq!(body["last_event"]["seq"], seq2);
    assert_eq!(body["last_event"]["agent"], "shadow-opencode");
    assert_eq!(body["last_event"]["event_type"], "run_finished");
    assert!(body["last_event"]["created_at"].as_str().is_some());
    assert_eq!(body["sink_configured"], true);
}

#[tokio::test]
async fn observe_sessions_dedupes_filters_window_and_reports_xavier_states() {
    let db = Arc::new(StateDb::open(":memory:").expect("db"));
    let store = ShadowStore::new((*db).clone()).expect("shadow store");
    let now = Utc::now();
    let recent_ts = now.to_rfc3339_opts(SecondsFormat::Millis, true);
    let old_ts = (now - Duration::seconds(7_200)).to_rfc3339_opts(SecondsFormat::Millis, true);

    // Session A (opencode): two recent events, one verified delivery, one pending.
    let a1 = BusEvent::new("shadow-opencode", "session_started", "a1")
        .with_project("gestalt")
        .with_ts(recent_ts.clone())
        .with_metadata(json!({
            "event_id": "evt-sess-1",
            "session_alias": "oc_aaaa",
            "session_id": "raw-session-id-secret",
            "model": "deepseek-v4",
        }));
    let seq_a1 = persist(&db, &a1);
    store
        .insert_receipt("evt-sess-1", "opencode", seq_a1, now)
        .expect("receipt a1");
    store
        .enqueue_xavier_delivery("evt-sess-1", "opencode", now, now)
        .expect("enqueue a1");
    store
        .mark_xavier_sent("evt-sess-1", "mem-a1", Some("ok"), now)
        .expect("sent a1");
    store
        .mark_xavier_verified("evt-sess-1", now)
        .expect("verified a1");

    let a2 = BusEvent::new("shadow-opencode", "activity", "a2")
        .with_project("gestalt")
        .with_ts(recent_ts.clone())
        .with_metadata(json!({
            "event_id": "evt-sess-2",
            "session_alias": "oc_aaaa",
            "model": "deepseek-v4",
        }));
    let seq_a2 = persist(&db, &a2);
    store
        .enqueue_xavier_delivery("evt-sess-2", "opencode", now, now)
        .expect("enqueue a2");

    // Session B (t3): thread_alias, recent.
    let b1 = BusEvent::new("shadow-t3", "session_started", "b1")
        .with_project("gestalt")
        .with_ts(recent_ts.clone())
        .with_metadata(json!({
            "event_id": "evt-t3-1",
            "thread_alias": "oc_bbbb",
            "model": "claude-sonnet-4-5",
        }));
    let _ = persist(&db, &b1);

    // Old session outside the default 900s window.
    let old = BusEvent::new("shadow-opencode", "activity", "old")
        .with_project("gestalt")
        .with_ts(old_ts)
        .with_metadata(json!({
            "event_id": "evt-old",
            "session_alias": "oc_old",
            "model": "deepseek-v4",
        }));
    let _ = persist(&db, &old);

    // Unparseable ts is included by recent sequence.
    let bad_ts = BusEvent::new("shadow-opencode", "activity", "bad ts")
        .with_project("gestalt")
        .with_ts("not-a-timestamp")
        .with_metadata(json!({
            "event_id": "evt-badts",
            "session_alias": "oc_badts",
            "model": "deepseek-v4",
        }));
    let _ = persist(&db, &bad_ts);

    // Raw session_id without an alias must never be exposed as a session.
    let no_alias = BusEvent::new("shadow-opencode", "activity", "no alias")
        .with_project("gestalt")
        .with_ts(recent_ts)
        .with_metadata(json!({
            "event_id": "evt-noalias",
            "session_id": "raw-only-session-id",
        }));
    let _ = persist(&db, &no_alias);

    let app = app_with(&db, Some(store), None);
    let (status, body) = get_json(app.clone(), "/api/observe/sessions").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["active_within_secs"], 900);
    assert!(body["generated_at"].as_str().is_some());
    let sessions = body["sessions"].as_array().expect("sessions array");
    assert_eq!(sessions.len(), 3, "deduped active sessions: {sessions:?}");

    let serialized = body.to_string();
    assert!(!serialized.contains("raw-session-id-secret"));
    assert!(!serialized.contains("raw-only-session-id"));

    let session_a = sessions
        .iter()
        .find(|s| s["session_alias"] == "oc_aaaa")
        .expect("session A present");
    assert_eq!(session_a["agent"], "shadow-opencode");
    assert_eq!(session_a["project"], "gestalt");
    assert_eq!(session_a["model"], "deepseek-v4");
    assert_eq!(session_a["last_event_type"], "activity");
    assert_eq!(session_a["last_seq"], seq_a2);
    assert_eq!(session_a["events"], 2);
    assert_eq!(session_a["xavier_states"]["verified"], 1);
    assert_eq!(session_a["xavier_states"]["pending"], 1);
    assert!(session_a["last_seen_at"].as_str().is_some());

    let session_b = sessions
        .iter()
        .find(|s| s["session_alias"] == "oc_bbbb")
        .expect("session B present");
    assert_eq!(session_b["agent"], "shadow-t3");
    assert_eq!(session_b["model"], "claude-sonnet-4-5");
    assert_eq!(session_b["events"], 1);

    assert!(sessions.iter().any(|s| s["session_alias"] == "oc_badts"));
    assert!(sessions.iter().all(|s| s["session_alias"] != "oc_old"));

    // Clamp lower bound to 60s.
    let (status, clamped_low) =
        get_json(app.clone(), "/api/observe/sessions?active_within_secs=1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(clamped_low["active_within_secs"], 60);

    // Explicit 600s window still excludes the 2h-old session.
    let (status, mid) = get_json(app.clone(), "/api/observe/sessions?active_within_secs=600").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(mid["active_within_secs"], 600);
    assert!(mid["sessions"]
        .as_array()
        .expect("mid sessions")
        .iter()
        .all(|s| s["session_alias"] != "oc_old"));

    // Clamp upper bound to 86400s and include the 2h-old session.
    let (status, clamped_high) =
        get_json(app, "/api/observe/sessions?active_within_secs=999999").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(clamped_high["active_within_secs"], 86_400);
    let high_sessions = clamped_high["sessions"].as_array().expect("high sessions");
    assert!(high_sessions.iter().any(|s| s["session_alias"] == "oc_old"));
}

#[tokio::test]
async fn observe_delivery_returns_receipt_and_delivery_or_404() {
    let db = Arc::new(StateDb::open(":memory:").expect("db"));
    let store = ShadowStore::new((*db).clone()).expect("shadow store");
    let now = Utc::now();
    store
        .insert_receipt("evt-ok", "opencode", 12, now)
        .expect("receipt");
    store
        .enqueue_xavier_delivery("evt-ok", "opencode", now, now)
        .expect("enqueue");
    store
        .mark_xavier_sent("evt-ok", "mem-ok", Some("ok"), now)
        .expect("sent");
    store.mark_xavier_verified("evt-ok", now).expect("verified");
    store
        .enqueue_xavier_delivery("evt-only-delivery", "opencode", now, now)
        .expect("enqueue only delivery");

    let app = app_with(&db, Some(store), None);
    let (status, body) = get_json(app.clone(), "/api/observe/delivery/evt-ok").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "ok");
    assert_eq!(body["event_id"], "evt-ok");
    assert_eq!(body["receipt"]["timeline_seq"], 12);
    assert_eq!(body["receipt"]["source"], "opencode");
    assert_eq!(body["xavier_delivery"]["state"], "verified");
    assert_eq!(body["xavier_delivery"]["remote_id"], "mem-ok");
    assert!(body["xavier_delivery"]["verified_at"].as_str().is_some());

    let (status, body) = get_json(app.clone(), "/api/observe/delivery/evt-only-delivery").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["receipt"], Value::Null);
    assert_eq!(body["xavier_delivery"]["state"], "pending");

    let (status, body) = get_json(app.clone(), "/api/observe/delivery/evt-missing").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"], "not_found");

    let (status, body) = get_json(app, "/api/observe/delivery/bad!id").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "invalid_event_id");

    let no_store_app = app_with(&db, None, None);
    let (status, body) = get_json(no_store_app, "/api/observe/delivery/evt-ok").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"], "not_found");
}

static AUTH_ENV_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[tokio::test]
async fn observe_endpoints_require_auth_when_token_configured() {
    let _guard = AUTH_ENV_MUTEX.lock().expect("env lock");
    let old_bus = std::env::var("GESTALT_BUS_TOKEN").ok();
    let old_api = std::env::var("GESTALT_API_TOKEN").ok();
    let token = "gestalt-observe-test-token-32-chars!!";
    std::env::set_var("GESTALT_BUS_TOKEN", token);
    std::env::remove_var("GESTALT_API_TOKEN");

    let db = Arc::new(StateDb::open(":memory:").expect("db"));
    let app = app_with(&db, None, None);
    let req = Request::builder()
        .method("GET")
        .uri("/api/observe/status")
        .body(Body::empty())
        .expect("request");
    let unauth = app.clone().oneshot(req).await.expect("oneshot");
    let unauth_status = unauth.status();

    let req = Request::builder()
        .method("GET")
        .uri("/api/observe/status")
        .header("Authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .expect("request");
    let auth = app.oneshot(req).await.expect("oneshot");
    let auth_status = auth.status();

    match old_bus {
        Some(value) => std::env::set_var("GESTALT_BUS_TOKEN", value),
        None => std::env::remove_var("GESTALT_BUS_TOKEN"),
    }
    match old_api {
        Some(value) => std::env::set_var("GESTALT_API_TOKEN", value),
        None => std::env::remove_var("GESTALT_API_TOKEN"),
    }

    assert_eq!(unauth_status, StatusCode::UNAUTHORIZED);
    assert_eq!(auth_status, StatusCode::OK);
}

#[tokio::test]
async fn observe_sessions_preserves_duplicate_event_id_counts_and_handles_missing_shadow_store() {
    let db = Arc::new(StateDb::open(":memory:").expect("db"));
    let store = ShadowStore::new((*db).clone()).expect("shadow store");
    let now = Utc::now();
    let recent_ts = now.to_rfc3339_opts(SecondsFormat::Millis, true);

    // Two timeline rows in the same session sharing one event_id must both be counted.
    for i in 0..2 {
        let ev = BusEvent::new("shadow-opencode", "activity", format!("dup-{i}"))
            .with_project("gestalt")
            .with_ts(recent_ts.clone())
            .with_metadata(json!({
                "event_id": "evt-shared",
                "session_alias": "oc_dup",
                "model": "deepseek-v4",
            }));
        let _ = persist(&db, &ev);
    }
    store
        .enqueue_xavier_delivery("evt-shared", "opencode", now, now)
        .expect("enqueue shared");
    store
        .mark_xavier_sent("evt-shared", "rem-shared", Some("ok"), now)
        .expect("sent shared");
    store
        .mark_xavier_verified("evt-shared", now)
        .expect("verified shared");

    let app = app_with(&db, Some(store), None);
    let (status, body) = get_json(app, "/api/observe/sessions").await;
    assert_eq!(status, StatusCode::OK);
    let sessions = body["sessions"].as_array().expect("sessions array");
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["session_alias"], "oc_dup");
    assert_eq!(sessions[0]["events"], 2);
    assert_eq!(sessions[0]["xavier_states"]["verified"], 2);
    assert_eq!(sessions[0]["xavier_states"]["pending"], 0);

    // With shadow_store = None, active sessions are still returned with zeroed xavier_states.
    let app_no_store = app_with(&db, None, None);
    let (status, body_no_store) = get_json(app_no_store, "/api/observe/sessions").await;
    assert_eq!(status, StatusCode::OK);
    let sessions_no_store = body_no_store["sessions"]
        .as_array()
        .expect("sessions array");
    assert_eq!(sessions_no_store.len(), 1);
    assert_eq!(sessions_no_store[0]["session_alias"], "oc_dup");
    assert_eq!(sessions_no_store[0]["events"], 2);
    assert_eq!(sessions_no_store[0]["xavier_states"]["verified"], 0);
    assert_eq!(sessions_no_store[0]["xavier_states"]["pending"], 0);
    assert_eq!(sessions_no_store[0]["xavier_states"]["claimed"], 0);
    assert_eq!(sessions_no_store[0]["xavier_states"]["retry"], 0);
    assert_eq!(sessions_no_store[0]["xavier_states"]["sent"], 0);
}

#[tokio::test]
async fn observe_sessions_batches_xavier_delivery_lookups_for_large_dataset() {
    use std::collections::HashMap;
    use std::sync::atomic::Ordering;
    use std::time::Instant;

    let db = Arc::new(StateDb::open(":memory:").expect("db"));
    let store = ShadowStore::new((*db).clone()).expect("shadow store");
    let now = Utc::now();
    let recent_ts = now.to_rfc3339_opts(SecondsFormat::Millis, true);

    let total_rows = 1_200usize;
    let session_count = 6usize;
    let mut event_ids = Vec::with_capacity(total_rows);
    let mut expected_counts: HashMap<String, [u64; 5]> = HashMap::new();

    for i in 0..total_rows {
        let alias = format!("oc_sess_{}", i % session_count);
        let event_id = format!("evt-perf-{i:04}");
        let ev = BusEvent::new("shadow-opencode", "activity", format!("msg-{i}"))
            .with_project("gestalt")
            .with_ts(recent_ts.clone())
            .with_metadata(json!({
                "event_id": event_id,
                "session_alias": alias,
                "model": "deepseek-v4",
            }));
        let _ = persist(&db, &ev);

        // Distribute rows across verified, sent, retry, pending, and missing delivery states.
        let counts = expected_counts.entry(alias).or_insert([0; 5]);
        match i % 5 {
            0 => {
                store
                    .enqueue_xavier_delivery(&event_id, "opencode", now, now)
                    .expect("enqueue verified");
                store
                    .mark_xavier_sent(&event_id, &format!("rem-{i}"), Some("ok"), now)
                    .expect("mark sent");
                store
                    .mark_xavier_verified(&event_id, now)
                    .expect("mark verified");
                counts[0] += 1; // verified
            },
            1 => {
                store
                    .enqueue_xavier_delivery(&event_id, "opencode", now, now)
                    .expect("enqueue pending");
                counts[1] += 1; // pending
            },
            2 => {
                store
                    .enqueue_xavier_delivery(&event_id, "opencode", now, now)
                    .expect("enqueue retry");
                store
                    .mark_xavier_retry(&event_id, now + Duration::seconds(60), "timeout", now)
                    .expect("mark retry");
                counts[3] += 1; // retry
            },
            3 => {
                store
                    .enqueue_xavier_delivery(&event_id, "opencode", now, now)
                    .expect("enqueue sent");
                store
                    .mark_xavier_sent(&event_id, &format!("rem-{i}"), Some("ok"), now)
                    .expect("mark sent");
                counts[4] += 1; // sent
            },
            _ => {
                // Intentionally no xavier_deliveries row.
            },
        }
        event_ids.push(event_id);
    }

    // Measure baseline: per-row get_xavier_delivery (previous behavior).
    let locks_before_baseline = db.metrics().conn_lock_count.load(Ordering::Relaxed);
    let baseline_start = Instant::now();
    let mut baseline_found = 0usize;
    for event_id in &event_ids {
        if store
            .get_xavier_delivery(event_id)
            .expect("baseline lookup")
            .is_some()
        {
            baseline_found += 1;
        }
    }
    let baseline_elapsed = baseline_start.elapsed();
    let baseline_queries =
        db.metrics().conn_lock_count.load(Ordering::Relaxed) - locks_before_baseline;
    assert_eq!(baseline_queries, total_rows as u64);
    assert_eq!(baseline_found, (total_rows * 4) / 5);

    // Measure batched GET /api/observe/sessions endpoint.
    let app = app_with(&db, Some(store), None);
    let locks_before_batched = db.metrics().conn_lock_count.load(Ordering::Relaxed);
    let batched_start = Instant::now();
    let (status, body) = get_json(app, "/api/observe/sessions").await;
    let batched_elapsed = batched_start.elapsed();
    let batched_queries =
        db.metrics().conn_lock_count.load(Ordering::Relaxed) - locks_before_batched;

    assert_eq!(status, StatusCode::OK);
    let expected_chunks = (total_rows as u64).div_ceil(500);
    assert_eq!(
        batched_queries, expected_chunks,
        "expected {expected_chunks} chunked Xavier queries for {total_rows} unique event_ids (baseline was {baseline_queries} queries in {baseline_elapsed:?}, batched took {batched_elapsed:?})"
    );

    let sessions = body["sessions"].as_array().expect("sessions array");
    assert_eq!(sessions.len(), session_count);
    for session in sessions {
        let alias = session["session_alias"].as_str().expect("alias");
        let counts = expected_counts.get(alias).expect("expected counts");
        assert_eq!(session["events"], (total_rows / session_count) as u64);
        assert_eq!(session["xavier_states"]["verified"], counts[0]);
        assert_eq!(session["xavier_states"]["pending"], counts[1]);
        assert_eq!(session["xavier_states"]["claimed"], counts[2]);
        assert_eq!(session["xavier_states"]["retry"], counts[3]);
        assert_eq!(session["xavier_states"]["sent"], counts[4]);
    }
}
