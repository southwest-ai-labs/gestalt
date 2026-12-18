// Integration tests for F08-05 durable shadow event receipts on
// POST /api/events/batch.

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
use gestalt_router::event_bus::BusEvent;
use gestalt_state::{ShadowStore, StateDb};
use serde_json::{json, Value};
use std::sync::Arc;
use tower::ServiceExt;

fn shadow_event(agent: &str, summary: &str, event_id: &str) -> BusEvent {
    BusEvent::new(agent, "run_finished", summary)
        .with_run_id("run-f08")
        .with_ts("2026-08-05T10:00:00Z")
        .with_metadata(json!({
            "event_id": event_id,
            "session_id": "sess-test",
            "dedup_key": "fallback-key-ignored",
        }))
}

fn app_with_store(db: &Arc<StateDb>, store: ShadowStore) -> Router {
    build_router(BusState {
        db: db.clone(),
        sink: None,
        shadow_store: Some(store),
    })
}

async fn post_batch(app: Router, events: &[BusEvent]) -> (StatusCode, Value) {
    let body = serde_json::to_vec(events).unwrap();
    let mut builder = Request::builder()
        .method("POST")
        .uri("/api/events/batch")
        .header("Content-Type", "application/json");
    if let Some(token) = bus::configured_bus_token() {
        builder = builder.header("Authorization", format!("Bearer {token}"));
    }
    let req = builder.body(Body::from(body)).unwrap();
    let res = app.oneshot(req).await.unwrap();
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    (status, value)
}

#[tokio::test]
async fn batch_with_distinct_shadow_event_ids_persists_both_same_summary() {
    let db = Arc::new(StateDb::open(":memory:").unwrap());
    let store = ShadowStore::new((*db).clone()).unwrap();
    let app = app_with_store(&db, store.clone());

    let events = vec![
        shadow_event("claude-code", "identical summary", "evt-1"),
        shadow_event("claude-code", "identical summary", "evt-2"),
    ];
    let (status, body) = post_batch(app, &events).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "ok");
    assert_eq!(body["accepted"], 2);
    assert_eq!(body["deduped"], 0);

    let seqs = body["seqs"].as_array().unwrap();
    assert_eq!(seqs.len(), 2);
    let seq0 = seqs[0].as_i64().unwrap();
    let seq1 = seqs[1].as_i64().unwrap();
    assert_ne!(seq0, seq1);

    let receipts = body["receipts"].as_array().unwrap();
    assert_eq!(receipts.len(), 2);
    for (i, seq) in [seq0, seq1].iter().enumerate() {
        assert_eq!(receipts[i]["accepted"], true);
        assert_eq!(receipts[i]["duplicate"], false);
        assert_eq!(receipts[i]["seq"].as_i64(), Some(*seq));
    }

    assert_eq!(db.event_count().unwrap(), 2);
    assert_eq!(store.receipt_count().unwrap(), 2);
    let r1 = store.get_receipt("evt-1").unwrap().unwrap();
    assert_eq!(r1.timeline_seq, seq0);
    assert_eq!(r1.source, "claude-code");
    let r2 = store.get_receipt("evt-2").unwrap().unwrap();
    assert_eq!(r2.timeline_seq, seq1);
}

#[tokio::test]
async fn shadow_event_replay_is_idempotent_immediately_and_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.db");
    let events = vec![shadow_event(
        "claude-code",
        "replayed summary",
        "evt-replay",
    )];

    let db1 = Arc::new(StateDb::open(&path).unwrap());
    let store1 = ShadowStore::new((*db1).clone()).unwrap();
    let app1 = app_with_store(&db1, store1.clone());
    let (status, first) = post_batch(app1, &events).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first["accepted"], 1);
    assert_eq!(first["deduped"], 0);
    let seq = first["seqs"][0].as_i64().unwrap();
    assert_eq!(first["receipts"][0]["seq"].as_i64(), Some(seq));
    assert_eq!(db1.event_count().unwrap(), 1);
    assert_eq!(store1.receipt_count().unwrap(), 1);

    // Immediate replay in the same process.
    let app1_replay = app_with_store(&db1, store1.clone());
    let (_, second) = post_batch(app1_replay, &events).await;
    assert_eq!(second["accepted"], 0);
    assert_eq!(second["deduped"], 1);
    assert_eq!(second["seqs"][0].as_i64(), Some(seq));
    assert_eq!(second["receipts"][0]["accepted"], false);
    assert_eq!(second["receipts"][0]["duplicate"], true);
    assert_eq!(second["receipts"][0]["seq"].as_i64(), Some(seq));
    assert_eq!(db1.event_count().unwrap(), 1);
    assert_eq!(store1.receipt_count().unwrap(), 1);

    drop(store1);
    drop(db1);

    // Simulated restart: new StateDb/ShadowStore/state over the same file.
    let db2 = Arc::new(StateDb::open(&path).unwrap());
    let store2 = ShadowStore::new((*db2).clone()).unwrap();
    let app2 = app_with_store(&db2, store2.clone());
    let (_, third) = post_batch(app2, &events).await;
    assert_eq!(third["accepted"], 0);
    assert_eq!(third["deduped"], 1);
    assert_eq!(third["seqs"][0].as_i64(), Some(seq));
    assert_eq!(third["receipts"][0]["accepted"], false);
    assert_eq!(third["receipts"][0]["duplicate"], true);
    assert_eq!(third["receipts"][0]["seq"].as_i64(), Some(seq));
    assert_eq!(db2.event_count().unwrap(), 1);
    assert_eq!(store2.receipt_count().unwrap(), 1);
}

#[tokio::test]
async fn preexisting_receipt_blocks_new_timeline_row() {
    let db = Arc::new(StateDb::open(":memory:").unwrap());
    let store = ShadowStore::new((*db).clone()).unwrap();

    let seed = shadow_event("claude-code", "seed", "evt-seed");
    let seed_seq = gestalt_router::event_bus::persist_event(&db, &seed).unwrap();
    assert!(store
        .insert_receipt(
            "evt-preexisting",
            "claude-code",
            seed_seq,
            chrono::Utc::now()
        )
        .unwrap());

    let app = app_with_store(&db, store.clone());
    let events = vec![shadow_event(
        "claude-code",
        "different summary",
        "evt-preexisting",
    )];
    let (_, body) = post_batch(app, &events).await;
    assert_eq!(body["accepted"], 0);
    assert_eq!(body["deduped"], 1);
    assert_eq!(body["seqs"][0].as_i64(), Some(seed_seq));
    assert_eq!(body["receipts"][0]["accepted"], false);
    assert_eq!(body["receipts"][0]["duplicate"], true);
    assert_eq!(body["receipts"][0]["seq"].as_i64(), Some(seed_seq));
    assert_eq!(db.event_count().unwrap(), 1);
    assert_eq!(store.receipt_count().unwrap(), 1);
}

#[tokio::test]
async fn legacy_batch_without_event_id_preserves_response_and_dedup() {
    let db = Arc::new(StateDb::open(":memory:").unwrap());
    let store = ShadowStore::new((*db).clone()).unwrap();
    let app = app_with_store(&db, store.clone());

    let e1 = BusEvent::new("hermes", "run_finished", "legacy one").with_ts("2026-08-05T10:00:00Z");
    let e2 = BusEvent::new("hermes", "run_finished", "legacy two").with_ts("2026-08-05T10:00:00Z");
    let (status, body) = post_batch(app.clone(), &[e1.clone(), e2]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "ok");
    assert_eq!(body["accepted"], 2);
    assert_eq!(body["deduped"], 0);
    let seqs = body["seqs"].as_array().unwrap();
    assert_eq!(seqs.len(), 2);
    assert!(seqs.iter().all(|s| s.as_i64().is_some()));
    let receipts = body["receipts"].as_array().unwrap();
    assert_eq!(receipts.len(), 2);
    for i in 0..2 {
        assert_eq!(receipts[i]["accepted"], true);
        assert_eq!(receipts[i]["duplicate"], false);
        assert_eq!(receipts[i]["seq"], body["seqs"][i]);
    }
    assert_eq!(db.event_count().unwrap(), 2);
    assert_eq!(store.receipt_count().unwrap(), 0);

    // Same legacy event again: semantic-hash dedup, no durable receipt.
    let (_, replay) = post_batch(app, &[e1]).await;
    assert_eq!(replay["accepted"], 0);
    assert_eq!(replay["deduped"], 1);
    assert_eq!(replay["seqs"][0], Value::Null);
    assert_eq!(
        replay["receipts"][0],
        json!({"accepted": false, "duplicate": true, "seq": null})
    );
    assert_eq!(db.event_count().unwrap(), 2);
}

#[tokio::test]
async fn distinct_sessions_same_summary_do_not_collide_and_invalid_event_id_is_safe() {
    let db = Arc::new(StateDb::open(":memory:").unwrap());
    let store = ShadowStore::new((*db).clone()).unwrap();
    let app = app_with_store(&db, store.clone());

    let a = BusEvent::new("claude-code", "run_finished", "same summary")
        .with_ts("2026-08-05T10:00:00Z")
        .with_metadata(json!({"event_id": "sessA:evt-1", "session_id": "sessA"}));
    let b = BusEvent::new("claude-code", "run_finished", "same summary")
        .with_ts("2026-08-05T10:00:00Z")
        .with_metadata(json!({"event_id": "sessB:evt-1", "session_id": "sessB"}));
    let (_, body) = post_batch(app.clone(), &[a, b]).await;
    assert_eq!(body["accepted"], 2);
    assert_eq!(body["deduped"], 0);
    assert_eq!(db.event_count().unwrap(), 2);

    // Invalid event_id is ignored -> legacy dedup path, no panic.
    let invalid = BusEvent::new("claude-code", "run_finished", "invalid id summary")
        .with_ts("2026-08-05T10:00:00Z")
        .with_metadata(json!({"event_id": "bad id with spaces"}));
    let (status, first) = post_batch(app.clone(), std::slice::from_ref(&invalid)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first["accepted"], 1);
    assert_eq!(first["receipts"][0]["accepted"], true);
    assert_eq!(first["receipts"][0]["duplicate"], false);

    let (status, second) = post_batch(app, &[invalid]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(second["accepted"], 0);
    assert_eq!(second["deduped"], 1);
    assert_eq!(second["seqs"][0], Value::Null);
    assert_eq!(
        second["receipts"][0],
        json!({"accepted": false, "duplicate": true, "seq": null})
    );
    assert_eq!(db.event_count().unwrap(), 3);
    assert_eq!(store.receipt_count().unwrap(), 2);
}

#[tokio::test]
async fn dedup_key_metadata_does_not_trigger_shadow_receipts() {
    let db = Arc::new(StateDb::open(":memory:").unwrap());
    let store = ShadowStore::new((*db).clone()).unwrap();
    let app = app_with_store(&db, store.clone());

    // Legacy collectors put metadata.dedup_key on events. It must NOT be
    // treated as an F08 event_id: no durable receipts, legacy hash dedup only.
    let e1 = BusEvent::new("claude-code", "run_finished", "same summary")
        .with_ts("2026-08-05T10:00:00Z")
        .with_metadata(json!({"dedup_key": "shadow-fallback-1"}));
    let e2 = BusEvent::new("claude-code", "run_finished", "same summary")
        .with_ts("2026-08-05T10:00:00Z")
        .with_metadata(json!({"dedup_key": "shadow-fallback-2"}));
    let (_, body) = post_batch(app.clone(), &[e1, e2]).await;
    assert_eq!(body["accepted"], 1);
    assert_eq!(body["deduped"], 1);
    assert_eq!(store.receipt_count().unwrap(), 0);
    assert!(store.get_receipt("shadow-fallback-1").unwrap().is_none());
    assert!(store.get_receipt("shadow-fallback-2").unwrap().is_none());
    assert_eq!(body["receipts"][0]["accepted"], true);
    assert_eq!(body["receipts"][1]["duplicate"], true);
    assert_eq!(body["receipts"][1]["seq"], Value::Null);

    let replay = BusEvent::new("claude-code", "run_finished", "same summary")
        .with_ts("2026-08-05T10:00:00Z")
        .with_metadata(json!({"dedup_key": "shadow-fallback-1"}));
    let (_, dup) = post_batch(app, &[replay]).await;
    assert_eq!(dup["accepted"], 0);
    assert_eq!(dup["deduped"], 1);
    assert_eq!(dup["receipts"][0]["duplicate"], true);
    assert_eq!(dup["receipts"][0]["seq"], Value::Null);
    assert_eq!(db.event_count().unwrap(), 1);
    assert_eq!(store.receipt_count().unwrap(), 0);
}

#[tokio::test]
async fn duplicate_event_id_within_same_batch_reuses_sequence() {
    let db = Arc::new(StateDb::open(":memory:").unwrap());
    let store = ShadowStore::new((*db).clone()).unwrap();
    let app = app_with_store(&db, store.clone());

    let events = vec![
        shadow_event("claude-code", "same batch dup", "evt-dup"),
        shadow_event("claude-code", "same batch dup", "evt-dup"),
    ];
    let (_, body) = post_batch(app, &events).await;
    assert_eq!(body["accepted"], 1);
    assert_eq!(body["deduped"], 1);
    let seq0 = body["seqs"][0].as_i64().unwrap();
    assert_eq!(body["seqs"][1].as_i64(), Some(seq0));
    assert_eq!(body["receipts"][0]["accepted"], true);
    assert_eq!(body["receipts"][0]["duplicate"], false);
    assert_eq!(body["receipts"][1]["accepted"], false);
    assert_eq!(body["receipts"][1]["duplicate"], true);
    assert_eq!(body["receipts"][1]["seq"].as_i64(), Some(seq0));
    assert_eq!(db.event_count().unwrap(), 1);
    assert_eq!(store.receipt_count().unwrap(), 1);
}

#[tokio::test]
async fn empty_batch_still_works() {
    let db = Arc::new(StateDb::open(":memory:").unwrap());
    let store = ShadowStore::new((*db).clone()).unwrap();
    let app = app_with_store(&db, store);

    let (status, body) = post_batch(app, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        json!({
            "status": "ok",
            "accepted": 0,
            "deduped": 0,
            "seqs": [],
            "receipts": []
        })
    );
}

#[tokio::test]
async fn batch_without_shadow_store_keeps_legacy_shape_and_no_blocking_sink() {
    let db = Arc::new(StateDb::open(":memory:").unwrap());
    let app = build_router(BusState {
        db: db.clone(),
        sink: None,
        shadow_store: None,
    });

    let events = vec![
        shadow_event("claude-code", "no store", "evt-nostore-1"),
        BusEvent::new("hermes", "run_finished", "legacy no store").with_ts("2026-08-05T10:00:00Z"),
    ];
    let (status, body) = post_batch(app.clone(), &events).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["accepted"], 2);
    assert_eq!(body["deduped"], 0);
    let receipts = body["receipts"].as_array().unwrap();
    assert_eq!(receipts.len(), 2);
    assert_eq!(receipts[0]["accepted"], true);
    assert_eq!(receipts[0]["duplicate"], false);
    assert_eq!(receipts[0]["seq"], body["seqs"][0]);
    assert_eq!(db.event_count().unwrap(), 2);

    // Replay without durable store falls back to in-window hash dedup.
    let (_, replay) = post_batch(app, &events[..1]).await;
    assert_eq!(replay["accepted"], 0);
    assert_eq!(replay["deduped"], 1);
    assert_eq!(replay["seqs"][0], Value::Null);
    assert_eq!(
        replay["receipts"][0],
        json!({"accepted": false, "duplicate": true, "seq": null})
    );
}
