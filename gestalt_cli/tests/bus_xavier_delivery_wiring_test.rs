// Integration tests for F08-06 verified Xavier delivery wiring on the bus.

#[path = "../src/api_routes/mod.rs"]
pub mod api_routes;
#[path = "../src/bus.rs"]
pub mod bus;
#[path = "../src/xavier_delivery_worker.rs"]
pub mod xavier_delivery_worker;

use axum::{
    body::Body,
    http::{Request, StatusCode},
    Router,
};
use bus::{build_router, BusState};
use gestalt_core::application::agent::xavier::XavierClient;
use gestalt_router::{event_bus::BusEvent, xavier_sink::XavierEventSink};
use gestalt_state::{ShadowStore, StateDb, XavierDelivery};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tower::ServiceExt;
use xavier_delivery_worker::process_due_deliveries;

#[derive(Debug, Clone)]
struct CapturedRequest {
    method: String,
    path: String,
    body: String,
}

fn f08_event(agent: &str, summary: &str, event_id: &str) -> BusEvent {
    BusEvent::new(agent, "activity", summary)
        .with_run_id("run-f08-wire")
        .with_project("gestalt")
        .with_ts("2026-08-05T10:00:00Z")
        .with_metadata(json!({
            "event_id": event_id,
            "session_alias": "oc_testalias0001",
            "source": "opencode",
        }))
}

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

fn sink_for(endpoint: &str) -> Arc<XavierEventSink> {
    let client = XavierClient::new(endpoint.to_string(), "test-token".to_string())
        .expect("build xavier client");
    Arc::new(XavierEventSink::new(client))
}

async fn post_batch(app: Router, events: &[BusEvent]) -> (StatusCode, Value) {
    let body = serde_json::to_vec(events).expect("serialize batch");
    let mut builder = Request::builder()
        .method("POST")
        .uri("/api/events/batch")
        .header("Content-Type", "application/json");
    if let Some(token) = bus::configured_bus_token() {
        builder = builder.header("Authorization", format!("Bearer {token}"));
    }
    let req = builder.body(Body::from(body)).expect("build request");
    let res = app.oneshot(req).await.expect("oneshot");
    let status = res.status();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .expect("read body");
    let value: Value = serde_json::from_slice(&bytes).expect("json body");
    (status, value)
}

async fn read_http_request(socket: &mut TcpStream) -> Option<(String, String, String)> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        let n = socket.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
    };
    let header_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = header_str.split("\r\n");
    let request_line = lines.next()?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((key, value)) = line.split_once(':') {
            if key.trim().eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < content_length {
        let n = socket.read(&mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_length);
    Some((method, path, String::from_utf8_lossy(&body).to_string()))
}

async fn bind_mock() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock xavier");
    let addr = listener.local_addr().expect("mock addr");
    (listener, format!("http://{addr}"))
}

fn spawn_mock(
    listener: TcpListener,
    captured: Arc<Mutex<Vec<CapturedRequest>>>,
    get_status: u16,
) -> JoinHandle<()> {
    let contents: Arc<Mutex<HashMap<String, String>>> = Arc::new(Mutex::new(HashMap::new()));
    let counter = Arc::new(AtomicUsize::new(1));
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let captured = captured.clone();
            let contents = contents.clone();
            let counter = counter.clone();
            tokio::spawn(async move {
                let Some((method, path, body)) = read_http_request(&mut socket).await else {
                    return;
                };
                let posted_content = if method == "POST" && path == "/v1/memories" {
                    serde_json::from_str::<Value>(&body)
                        .ok()
                        .and_then(|v| v.get("content").and_then(Value::as_str).map(str::to_string))
                } else {
                    None
                };
                captured
                    .lock()
                    .expect("captured lock")
                    .push(CapturedRequest {
                        method: method.clone(),
                        path: path.clone(),
                        body,
                    });

                let (status, response_body) = if method == "POST" && path == "/v1/memories" {
                    let id = format!("mem-{}", counter.fetch_add(1, Ordering::SeqCst));
                    if let Some(content) = posted_content {
                        contents
                            .lock()
                            .expect("contents lock")
                            .insert(id.clone(), content);
                    }
                    (200, json!({"id": id, "status": "ok"}).to_string())
                } else if get_status == 200 {
                    let id = path.strip_prefix("/v1/memories/").unwrap_or("");
                    let content = contents
                        .lock()
                        .expect("contents lock")
                        .get(id)
                        .cloned()
                        .unwrap_or_default();
                    (
                        200,
                        json!({
                            "status": "ok",
                            "memory": {
                                "id": id,
                                "memory": content,
                                "embedding_status": "indexed",
                                "metadata": {}
                            }
                        })
                        .to_string(),
                    )
                } else {
                    (
                        get_status,
                        json!({"status": "error", "message": "Memory not found"}).to_string(),
                    )
                };
                let reason = match status {
                    200 => "OK",
                    404 => "Not Found",
                    _ => "Internal Server Error",
                };
                let wire = format!(
                    "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    status,
                    reason,
                    response_body.len(),
                    response_body
                );
                let _ = socket.write_all(wire.as_bytes()).await;
                let _ = socket.flush().await;
            });
        }
    })
}

async fn wait_for_delivery_state(
    store: &ShadowStore,
    event_id: &str,
    wanted: &str,
) -> XavierDelivery {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(Some(row)) = store.get_xavier_delivery(event_id) {
            if row.state == wanted {
                return row;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for delivery {event_id} to reach state {wanted}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn captured_count(captured: &Arc<Mutex<Vec<CapturedRequest>>>) -> usize {
    captured.lock().expect("captured lock").len()
}

#[tokio::test]
async fn f08_batch_without_sink_leaves_pending_delivery_row() {
    let db = Arc::new(StateDb::open(":memory:").expect("db"));
    let store = ShadowStore::new((*db).clone()).expect("shadow store");
    let app = app_with(&db, Some(store.clone()), None);

    let event = f08_event("shadow-opencode", "pending delivery", "evt-pending-1");
    let (status, body) = post_batch(app, &[event]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["accepted"], 1);
    assert_eq!(body["deduped"], 0);
    assert_eq!(store.receipt_count().expect("receipt count"), 1);

    let row = store
        .get_xavier_delivery("evt-pending-1")
        .expect("read delivery")
        .expect("delivery row must be enqueued");
    assert_eq!(row.state, "pending");
    assert_eq!(row.source, "opencode");
    assert_eq!(row.attempts, 0);
    assert_eq!(row.verified_at, None);
}

#[tokio::test]
async fn f08_batch_verified_delivery_marks_verified_with_mock_xavier() {
    let db = Arc::new(StateDb::open(":memory:").expect("db"));
    let store = ShadowStore::new((*db).clone()).expect("shadow store");
    let (listener, url) = bind_mock().await;
    let captured = Arc::new(Mutex::new(Vec::new()));
    let handle = spawn_mock(listener, captured.clone(), 200);
    let sink = sink_for(&url);
    let app = app_with(&db, Some(store.clone()), Some(sink.clone()));

    let event = f08_event("shadow-opencode", "verified delivery", "evt-verified-1");
    let (status, body) = post_batch(app, &[event]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["accepted"], 1);
    assert_eq!(body["receipts"][0]["accepted"], true);

    let pending = store
        .get_xavier_delivery("evt-verified-1")
        .expect("read delivery")
        .expect("delivery row");
    assert_eq!(pending.state, "pending");
    assert_eq!(captured_count(&captured), 0, "handler must not send F08");

    let report = process_due_deliveries(
        &store,
        &sink,
        &db,
        chrono::Utc::now() + chrono::Duration::seconds(1),
        16,
    )
    .await
    .expect("process due deliveries");
    assert_eq!(report.processed, 1);
    assert_eq!(report.verified, 1);

    let row = store
        .get_xavier_delivery("evt-verified-1")
        .expect("read delivery")
        .expect("delivery row");
    assert_eq!(row.remote_id.as_deref(), Some("mem-1"));
    assert!(row.verified_at.is_some());
    assert_eq!(row.last_error, None);
    assert_eq!(row.attempts, 0);

    let requests = captured.lock().expect("captured lock").clone();
    assert_eq!(requests.len(), 2, "one POST add + one GET verification");
    assert_eq!(requests[0].method, "POST");
    assert_eq!(requests[0].path, "/v1/memories");
    assert_eq!(requests[1].method, "GET");
    assert_eq!(requests[1].path, "/v1/memories/mem-1");

    handle.abort();
}

#[tokio::test]
async fn f08_batch_get_404_leaves_retry_not_verified() {
    let db = Arc::new(StateDb::open(":memory:").expect("db"));
    let store = ShadowStore::new((*db).clone()).expect("shadow store");
    let (listener, url) = bind_mock().await;
    let captured = Arc::new(Mutex::new(Vec::new()));
    let handle = spawn_mock(listener, captured.clone(), 404);
    let sink = sink_for(&url);
    let app = app_with(&db, Some(store.clone()), Some(sink.clone()));

    let event = f08_event("shadow-opencode", "quota suspected", "evt-retry-1");
    let (status, body) = post_batch(app, &[event]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["accepted"], 1);

    let report = process_due_deliveries(
        &store,
        &sink,
        &db,
        chrono::Utc::now() + chrono::Duration::seconds(1),
        16,
    )
    .await
    .expect("process due deliveries");
    assert_eq!(report.processed, 1);
    assert_eq!(report.unverified, 1);

    let row = store
        .get_xavier_delivery("evt-retry-1")
        .expect("read delivery")
        .expect("delivery row");
    assert_eq!(row.state, "retry");
    assert_eq!(row.verified_at, None);
    assert_eq!(row.attempts, 1);
    assert!(row
        .last_error
        .unwrap_or_default()
        .starts_with("unverified:"));
    assert_eq!(captured_count(&captured), 2);

    handle.abort();
}

#[tokio::test]
async fn legacy_event_without_shadow_id_uses_legacy_sink_and_no_delivery_row() {
    let db = Arc::new(StateDb::open(":memory:").expect("db"));
    let store = ShadowStore::new((*db).clone()).expect("shadow store");
    let (listener, url) = bind_mock().await;
    let captured = Arc::new(Mutex::new(Vec::new()));
    let handle = spawn_mock(listener, captured.clone(), 200);
    let app = app_with(&db, Some(store.clone()), Some(sink_for(&url)));

    let legacy = BusEvent::new("hermes", "run_finished", "legacy batch event")
        .with_run_id("legacy-1")
        .with_ts("2026-08-05T10:00:00Z");
    let (status, body) = post_batch(app, &[legacy]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["accepted"], 1);
    assert_eq!(body["receipts"][0]["accepted"], true);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while captured_count(&captured) == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "legacy sink was never called"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;

    let requests = captured.lock().expect("captured lock").clone();
    assert_eq!(requests.len(), 1, "legacy sink only does POST add");
    assert_eq!(requests[0].method, "POST");

    let stats = store
        .xavier_delivery_stats(chrono::Utc::now())
        .expect("stats");
    assert_eq!(stats.pending, 0);
    assert_eq!(stats.claimed, 0);
    assert_eq!(stats.retry, 0);
    assert_eq!(stats.sent, 0);
    assert_eq!(stats.verified, 0);
    assert_eq!(store.receipt_count().expect("receipt count"), 0);

    handle.abort();
}

#[tokio::test]
async fn mixed_batch_sends_f08_once_and_legacy_once() {
    let db = Arc::new(StateDb::open(":memory:").expect("db"));
    let store = ShadowStore::new((*db).clone()).expect("shadow store");
    let (listener, url) = bind_mock().await;
    let captured = Arc::new(Mutex::new(Vec::new()));
    let handle = spawn_mock(listener, captured.clone(), 200);
    let sink = sink_for(&url);
    let app = app_with(&db, Some(store.clone()), Some(sink.clone()));

    let events = vec![
        f08_event("shadow-opencode", "mixed f08", "evt-mixed-f08"),
        BusEvent::new("hermes", "run_finished", "mixed legacy")
            .with_run_id("legacy-mixed")
            .with_ts("2026-08-05T10:00:00Z"),
    ];
    let (status, body) = post_batch(app, &events).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["accepted"], 2);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while captured_count(&captured) < 1 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "legacy sink was never called"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        captured_count(&captured),
        1,
        "F08 batch event must wait for the recovery worker"
    );
    let report = process_due_deliveries(
        &store,
        &sink,
        &db,
        chrono::Utc::now() + chrono::Duration::seconds(1),
        16,
    )
    .await
    .expect("process due deliveries");
    assert_eq!(report.processed, 1);
    assert_eq!(report.verified, 1);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while captured_count(&captured) < 3 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "expected 2 POST + 1 GET requests (F08 add+verify, legacy add)"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let requests = captured.lock().expect("captured lock").clone();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests.iter().filter(|r| r.method == "POST").count(),
        2,
        "F08 must not also hit the legacy blind sink"
    );
    assert_eq!(requests.iter().filter(|r| r.method == "GET").count(), 1);

    handle.abort();
}

#[tokio::test]
async fn replay_f08_does_not_resend_or_reenqueue_delivery() {
    let db = Arc::new(StateDb::open(":memory:").expect("db"));
    let store = ShadowStore::new((*db).clone()).expect("shadow store");
    let (listener, url) = bind_mock().await;
    let captured = Arc::new(Mutex::new(Vec::new()));
    let handle = spawn_mock(listener, captured.clone(), 200);
    let event = f08_event("shadow-opencode", "replay me", "evt-replay-1");
    let sink = sink_for(&url);

    let app = app_with(&db, Some(store.clone()), Some(sink.clone()));
    let (status, first) = post_batch(app, std::slice::from_ref(&event)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first["accepted"], 1);
    let report = process_due_deliveries(
        &store,
        &sink,
        &db,
        chrono::Utc::now() + chrono::Duration::seconds(1),
        16,
    )
    .await
    .expect("process due deliveries");
    assert_eq!(report.processed, 1);
    assert_eq!(report.verified, 1);
    let baseline = captured_count(&captured);
    assert_eq!(baseline, 2);

    let app_replay = app_with(&db, Some(store.clone()), Some(sink.clone()));
    let (status, second) = post_batch(app_replay, &[event]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(second["accepted"], 0);
    assert_eq!(second["deduped"], 1);
    assert_eq!(second["receipts"][0]["duplicate"], true);
    assert_eq!(second["receipts"][0]["accepted"], false);

    let replay_report = process_due_deliveries(
        &store,
        &sink,
        &db,
        chrono::Utc::now() + chrono::Duration::seconds(2),
        16,
    )
    .await
    .expect("process due deliveries after replay");
    assert_eq!(replay_report.processed, 0);

    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        captured_count(&captured),
        baseline,
        "replay must not send any additional Xavier requests"
    );
    let row = store
        .get_xavier_delivery("evt-replay-1")
        .expect("read delivery")
        .expect("delivery row");
    assert_eq!(row.state, "verified");
    assert_eq!(row.attempts, 0);
    assert_eq!(store.receipt_count().expect("receipt count"), 1);

    handle.abort();
}
