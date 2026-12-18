// Integration tests for the durable Xavier delivery recovery worker (F08-06).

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
use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, TimeZone, Utc};
use gestalt_core::application::agent::xavier::XavierClient;
use gestalt_router::{
    event_bus::{persist_event, BusEvent},
    xavier_delivery::retry_backoff,
    xavier_sink::XavierEventSink,
};
use gestalt_state::{ShadowStore, StateDb};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use xavier_delivery_worker::{
    process_due_deliveries, run_xavier_delivery_worker, DeliveryBatchReport,
};

struct TempDb {
    path: PathBuf,
}

impl TempDb {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "gestalt_xavier_worker_{tag}_{}_{}.db",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        Self { path }
    }

    fn open_state(&self) -> StateDb {
        StateDb::open(&self.path).expect("open state db")
    }

    fn open_store(&self, db: &StateDb) -> ShadowStore {
        ShadowStore::new(db.clone()).expect("open shadow store")
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{}", self.path.display(), suffix));
        }
    }
}

fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 8, 5, 10, 0, 0)
        .single()
        .expect("valid timestamp")
}

fn f08_event(summary: &str, event_id: &str) -> BusEvent {
    BusEvent::new("shadow-opencode", "activity", summary)
        .with_run_id("run-f08-worker")
        .with_project("gestalt")
        .with_ts("2026-08-05T10:00:00Z")
        .with_metadata(json!({
            "event_id": event_id,
            "source": "opencode",
            "session_alias": "oc_testworker0001",
        }))
}

fn sink_for(endpoint: &str) -> XavierEventSink {
    let client = XavierClient::new(endpoint.to_string(), "test-token".to_string())
        .expect("build xavier client");
    XavierEventSink::new(client)
}

fn seed_event_and_pending(
    db: &StateDb,
    store: &ShadowStore,
    event: &BusEvent,
    event_id: &str,
    now: DateTime<Utc>,
) -> i64 {
    let seq = persist_event(db, event).expect("persist event");
    assert!(store
        .insert_receipt(event_id, "opencode", seq, now)
        .expect("insert receipt"));
    assert!(store
        .enqueue_xavier_delivery(event_id, "opencode", now, now)
        .expect("enqueue delivery"));
    seq
}

#[derive(Debug, Clone)]
struct CapturedRequest {
    method: String,
    path: String,
    body: String,
}

struct MockXavier {
    url: String,
    captured: Arc<Mutex<Vec<CapturedRequest>>>,
    add_status: Arc<AtomicU16>,
    get_status: Arc<AtomicU16>,
    handle: JoinHandle<()>,
}

impl MockXavier {
    fn set_add_status(&self, status: u16) {
        self.add_status.store(status, Ordering::SeqCst);
    }

    fn set_get_status(&self, status: u16) {
        self.get_status.store(status, Ordering::SeqCst);
    }

    fn request_count(&self) -> usize {
        self.captured.lock().expect("captured lock").len()
    }

    fn post_count(&self) -> usize {
        self.captured
            .lock()
            .expect("captured lock")
            .iter()
            .filter(|r| r.method == "POST")
            .count()
    }

    fn shutdown(&self) {
        self.handle.abort();
    }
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

async fn spawn_mock_xavier() -> MockXavier {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock xavier");
    let addr = listener.local_addr().expect("mock addr");
    let captured = Arc::new(Mutex::new(Vec::new()));
    let contents: Arc<Mutex<HashMap<String, String>>> = Arc::new(Mutex::new(HashMap::new()));
    let counter = Arc::new(AtomicUsize::new(1));
    let add_status = Arc::new(AtomicU16::new(200));
    let get_status = Arc::new(AtomicU16::new(200));

    let captured_for_task = captured.clone();
    let add_for_task = add_status.clone();
    let get_for_task = get_status.clone();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let captured = captured_for_task.clone();
            let contents = contents.clone();
            let counter = counter.clone();
            let add_status = add_for_task.clone();
            let get_status = get_for_task.clone();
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
                    let status = add_status.load(Ordering::SeqCst);
                    if status == 200 {
                        let id = format!("mem-{}", counter.fetch_add(1, Ordering::SeqCst));
                        if let Some(content) = posted_content {
                            contents
                                .lock()
                                .expect("contents lock")
                                .insert(id.clone(), content);
                        }
                        (200, json!({"id": id, "status": "ok"}).to_string())
                    } else {
                        (
                            status,
                            json!({"status": "error", "message": "add failed"}).to_string(),
                        )
                    }
                } else {
                    let status = get_status.load(Ordering::SeqCst);
                    if status == 200 {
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
                            status,
                            json!({"status": "error", "message": "Memory not found"}).to_string(),
                        )
                    }
                };
                let reason = match status {
                    200 => "OK",
                    404 => "Not Found",
                    500 => "Internal Server Error",
                    _ => "Unknown",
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
    });

    MockXavier {
        url: format!("http://{addr}"),
        captured,
        add_status,
        get_status,
        handle,
    }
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

fn format_ts(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[tokio::test]
async fn recovers_pending_delivery_after_restart_without_duplicate_requests() {
    let temp = TempDb::new("restart");
    let now = fixed_now();
    let event = f08_event("recovered after restart", "evt-restart-1");

    {
        let db = temp.open_state();
        let store = temp.open_store(&db);
        seed_event_and_pending(&db, &store, &event, "evt-restart-1", now);
        let row = store
            .get_xavier_delivery("evt-restart-1")
            .expect("read delivery")
            .expect("delivery row");
        assert_eq!(row.state, "pending");
    }

    // Simulated bus restart: reopen StateDb and create a fresh ShadowStore.
    let db = temp.open_state();
    let store = temp.open_store(&db);
    let mock = spawn_mock_xavier().await;
    let sink = sink_for(&mock.url);

    let report = process_due_deliveries(&store, &sink, &db, now + ChronoDuration::seconds(1), 16)
        .await
        .expect("process due deliveries");
    assert_eq!(report.processed, 1);
    assert_eq!(report.verified, 1);

    let row = store
        .get_xavier_delivery("evt-restart-1")
        .expect("read delivery")
        .expect("delivery row");
    assert_eq!(row.state, "verified");
    assert_eq!(row.remote_id.as_deref(), Some("mem-1"));
    assert!(row.verified_at.is_some());
    assert_eq!(row.attempts, 0);
    assert_eq!(row.last_error, None);
    assert_eq!(mock.request_count(), 2, "one POST add + one GET verify");

    let again = process_due_deliveries(&store, &sink, &db, now + ChronoDuration::seconds(5), 16)
        .await
        .expect("reprocess");
    assert_eq!(again, DeliveryBatchReport::default());
    assert_eq!(
        mock.request_count(),
        2,
        "verified delivery must not be resent"
    );

    mock.shutdown();
}

#[tokio::test]
async fn worker_loop_processes_pending_at_startup_and_stops_on_cancel() {
    let temp = TempDb::new("loop");
    let event = f08_event("startup recovery", "evt-loop-1");
    let db = Arc::new(temp.open_state());
    let store = temp.open_store(&db);
    let now = Utc::now();
    seed_event_and_pending(&db, &store, &event, "evt-loop-1", now);

    let mock = spawn_mock_xavier().await;
    let sink = Arc::new(sink_for(&mock.url));
    let cancel = CancellationToken::new();
    let handle = tokio::spawn(run_xavier_delivery_worker(
        store.clone(),
        sink,
        db.clone(),
        cancel.clone(),
    ));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(Some(row)) = store.get_xavier_delivery("evt-loop-1") {
            if row.state == "verified" {
                break;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "worker did not recover pending delivery at startup"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("worker should stop promptly on cancel")
        .expect("worker join");
    assert_eq!(mock.request_count(), 2);
    mock.shutdown();
}

#[tokio::test]
async fn failed_delivery_schedules_retry_then_verifies_after_backoff() {
    let temp = TempDb::new("retry");
    let now = fixed_now();
    let event = f08_event("retry then verify", "evt-retry-worker-1");
    let db = temp.open_state();
    let store = temp.open_store(&db);
    seed_event_and_pending(&db, &store, &event, "evt-retry-worker-1", now);

    let mock = spawn_mock_xavier().await;
    mock.set_add_status(500);
    let sink = sink_for(&mock.url);

    let report = process_due_deliveries(&store, &sink, &db, now, 16)
        .await
        .expect("first pass");
    assert_eq!(report.processed, 1);
    assert_eq!(report.failed, 1);
    assert_eq!(report.verified, 0);

    let row = store
        .get_xavier_delivery("evt-retry-worker-1")
        .expect("read delivery")
        .expect("delivery row");
    assert_eq!(row.state, "retry");
    assert_eq!(row.attempts, 1);
    assert_eq!(row.verified_at, None);
    assert_eq!(row.next_attempt_at, format_ts(now + retry_backoff(0)));
    assert!(row.last_error.unwrap_or_default().starts_with("failed:"));
    assert_eq!(mock.request_count(), 1);
    assert_eq!(mock.post_count(), 1, "no GET after failed add");

    let not_due = process_due_deliveries(&store, &sink, &db, now + ChronoDuration::seconds(1), 16)
        .await
        .expect("before due");
    assert_eq!(not_due.processed, 0);
    assert_eq!(mock.request_count(), 1);

    mock.set_add_status(200);
    let second = process_due_deliveries(&store, &sink, &db, now + retry_backoff(0), 16)
        .await
        .expect("second pass after backoff");
    assert_eq!(second.processed, 1);
    assert_eq!(second.verified, 1);

    let row = store
        .get_xavier_delivery("evt-retry-worker-1")
        .expect("read delivery")
        .expect("delivery row");
    assert_eq!(row.state, "verified");
    assert_eq!(row.attempts, 1);
    assert!(row.verified_at.is_some());
    assert_eq!(mock.request_count(), 3, "failed POST, then POST + GET");

    mock.shutdown();
}

#[tokio::test]
async fn add_success_with_unconfirmed_get_stays_retry_not_verified() {
    let temp = TempDb::new("unconfirmed");
    let now = fixed_now();
    let event = f08_event("get does not confirm", "evt-unconfirmed-1");
    let db = temp.open_state();
    let store = temp.open_store(&db);
    seed_event_and_pending(&db, &store, &event, "evt-unconfirmed-1", now);

    let mock = spawn_mock_xavier().await;
    mock.set_get_status(404);
    let sink = sink_for(&mock.url);

    let report = process_due_deliveries(&store, &sink, &db, now, 16)
        .await
        .expect("pass");
    assert_eq!(report.processed, 1);
    assert_eq!(report.verified, 0);
    assert_eq!(report.unverified, 1);

    let row = store
        .get_xavier_delivery("evt-unconfirmed-1")
        .expect("read delivery")
        .expect("delivery row");
    assert_eq!(row.state, "retry");
    assert_eq!(row.attempts, 1);
    assert_eq!(row.verified_at, None);
    assert!(row
        .last_error
        .unwrap_or_default()
        .starts_with("unverified:"));
    assert_eq!(mock.request_count(), 2);
    mock.shutdown();
}

#[tokio::test]
async fn missing_receipt_and_corrupt_timeline_schedule_retry_without_panic() {
    let temp = TempDb::new("corrupt");
    let now = fixed_now();
    let db = temp.open_state();
    let store = temp.open_store(&db);

    assert!(store
        .enqueue_xavier_delivery("evt-missing-receipt", "opencode", now, now)
        .expect("enqueue missing receipt"));

    let corrupt_seq = db
        .push_event("bus", Some("shadow-opencode"), "activity", "{not-json")
        .expect("push corrupt timeline")
        .seq
        .expect("seq");
    assert!(store
        .insert_receipt("evt-corrupt-timeline", "opencode", corrupt_seq, now)
        .expect("insert corrupt receipt"));
    assert!(store
        .enqueue_xavier_delivery("evt-corrupt-timeline", "opencode", now, now)
        .expect("enqueue corrupt timeline"));

    assert!(store
        .insert_receipt("evt-missing-timeline", "opencode", 999_999, now)
        .expect("insert missing timeline receipt"));
    assert!(store
        .enqueue_xavier_delivery("evt-missing-timeline", "opencode", now, now)
        .expect("enqueue missing timeline"));

    let mock = spawn_mock_xavier().await;
    let sink = sink_for(&mock.url);
    let report = process_due_deliveries(&store, &sink, &db, now, 16)
        .await
        .expect("pass must not fail or panic");
    assert_eq!(report.processed, 3);
    assert_eq!(report.retried, 3);
    assert_eq!(report.verified, 0);
    assert_eq!(mock.request_count(), 0);

    for (event_id, needle) in [
        ("evt-missing-receipt", "missing receipt"),
        ("evt-corrupt-timeline", "corrupt timeline payload"),
        ("evt-missing-timeline", "missing timeline event"),
    ] {
        let row = store
            .get_xavier_delivery(event_id)
            .expect("read delivery")
            .expect("delivery row");
        assert_eq!(row.state, "retry", "{event_id}");
        assert_eq!(row.attempts, 1, "{event_id}");
        assert_eq!(row.verified_at, None, "{event_id}");
        assert_eq!(
            row.next_attempt_at,
            format_ts(now + retry_backoff(0)),
            "{event_id}"
        );
        let error = row.last_error.unwrap_or_default();
        assert!(
            error.contains(needle),
            "{event_id}: expected {needle:?} in {error:?}"
        );
    }

    mock.shutdown();
}

#[tokio::test]
async fn batch_handler_and_worker_deliver_f08_event_exactly_once() {
    let temp = TempDb::new("no_double");
    let db = Arc::new(temp.open_state());
    let store = temp.open_store(&db);
    let mock = spawn_mock_xavier().await;
    let sink = Arc::new(sink_for(&mock.url));
    let app = build_router(BusState {
        db: db.clone(),
        sink: Some(sink.clone()),
        shadow_store: Some(store.clone()),
    });

    let event = f08_event("batch exactly once", "evt-no-double-batch");
    let (status, body) = post_batch(app, &[event]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["accepted"], 1);
    assert_eq!(body["receipts"][0]["accepted"], true);

    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        mock.request_count(),
        0,
        "batch handler must not spawn F08 delivery"
    );
    let row = store
        .get_xavier_delivery("evt-no-double-batch")
        .expect("read delivery")
        .expect("delivery row");
    assert_eq!(row.state, "pending");

    let report = process_due_deliveries(
        &store,
        &sink,
        &db,
        Utc::now() + ChronoDuration::seconds(1),
        16,
    )
    .await
    .expect("worker pass");
    assert_eq!(report.processed, 1);
    assert_eq!(report.verified, 1);
    assert_eq!(mock.request_count(), 2);
    assert_eq!(mock.post_count(), 1, "F08 delivered exactly once");

    let again = process_due_deliveries(
        &store,
        &sink,
        &db,
        Utc::now() + ChronoDuration::seconds(5),
        16,
    )
    .await
    .expect("reprocess");
    assert_eq!(again.processed, 0);
    assert_eq!(mock.request_count(), 2);

    let row = store
        .get_xavier_delivery("evt-no-double-batch")
        .expect("read delivery")
        .expect("delivery row");
    assert_eq!(row.state, "verified");
    assert_eq!(row.attempts, 0);
    assert_eq!(store.receipt_count().expect("receipt count"), 1);

    mock.shutdown();
}
