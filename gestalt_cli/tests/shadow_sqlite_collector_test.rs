// Integration tests for F08-07: Windows-native SQLite shadow collector profile.

#[path = "../src/bus_auth.rs"]
mod bus_auth;
#[path = "../src/commands/shadow_sqlite.rs"]
pub mod shadow_sqlite;

use chrono::Utc;
use gestalt_router::shadow::OpenCodeCursor;
use gestalt_state::ShadowStore;
use serde_json::{json, Value};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const OPENCODE_SCHEMA: &str = "
    CREATE TABLE session_v2 (
        id TEXT PRIMARY KEY,
        project_id TEXT NOT NULL DEFAULT 'proj',
        parent_id TEXT,
        directory TEXT,
        title TEXT,
        model TEXT,
        agent TEXT,
        time_created INTEGER NOT NULL,
        time_updated INTEGER NOT NULL,
        time_busy INTEGER,
        time_idle INTEGER,
        time_archived INTEGER,
        idle_outcome TEXT
    );
    CREATE TABLE session_message (
        id TEXT PRIMARY KEY,
        session_id TEXT NOT NULL,
        type TEXT NOT NULL,
        seq INTEGER NOT NULL DEFAULT 0,
        time_created INTEGER NOT NULL,
        time_updated INTEGER NOT NULL,
        data TEXT NOT NULL
    );
    CREATE TABLE session_part (
        message_id TEXT NOT NULL,
        session_id TEXT NOT NULL,
        ordinal INTEGER NOT NULL,
        type TEXT NOT NULL,
        call_id TEXT,
        time_created INTEGER NOT NULL,
        time_updated INTEGER NOT NULL,
        data TEXT NOT NULL,
        PRIMARY KEY (message_id, ordinal)
    );
";

fn opencode_db(path: &Path, insert_active_session: bool) {
    let conn = rusqlite::Connection::open(path).expect("open opencode fixture");
    conn.execute_batch(OPENCODE_SCHEMA)
        .expect("create opencode schema");
    if insert_active_session {
        let now_ms = Utc::now().timestamp_millis();
        conn.execute(
            "INSERT INTO session_v2 \
             (id, model, time_created, time_updated, time_busy, time_idle, time_archived, idle_outcome) \
             VALUES (?1, ?2, ?3, ?4, ?5, NULL, NULL, NULL)",
            rusqlite::params![
                "ses_integration_1",
                "gpt-test",
                now_ms,
                now_ms,
                now_ms
            ],
        )
        .expect("insert active session");
    }
}

fn toml_path(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
}

fn write_repo_config(repo: &Path, opencode_path: &Path) {
    let dir = repo.join(".gestalt");
    std::fs::create_dir_all(&dir).unwrap();
    let toml = format!(
        r#"
bus_url = "http://127.0.0.1:1"
project_id = "proj-test"
poll_interval_ms = 500

[sqlite]
enabled = true
profile = "windows-sqlite"
bootstrap = "active_only"
active_within_secs = 900
overlap_secs = 120
max_rows_per_poll = 500
busy_timeout_ms = 150

[sqlite.delivery]
batch_size = 32
activity_window_secs = 60

[[sqlite.sources]]
name = "opencode"
adapter = "opencode_v2"
path = "{}"
enabled = true
"#,
        toml_path(opencode_path)
    );
    std::fs::write(dir.join("collectors.toml"), toml).unwrap();
}

#[derive(Debug, Clone)]
struct CapturedRequest {
    head: String,
    body: Vec<u8>,
}

struct MockBus {
    url: String,
    requests: Arc<Mutex<Vec<CapturedRequest>>>,
    handle: tokio::task::JoinHandle<()>,
}

impl MockBus {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock bus");
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let reqs = requests.clone();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let reqs = reqs.clone();
                tokio::spawn(async move {
                    let Some(req) = read_http_request(&mut stream).await else {
                        return;
                    };
                    let body_json: Value =
                        serde_json::from_slice(&req.body).unwrap_or_else(|_| json!([]));
                    let count = body_json.as_array().map(|items| items.len()).unwrap_or(0);
                    let receipts: Vec<Value> = (0..count)
                        .map(|idx| {
                            json!({
                                "accepted": true,
                                "duplicate": false,
                                "seq": idx as i64 + 1,
                            })
                        })
                        .collect();
                    let resp_body = json!({
                        "status": "ok",
                        "accepted": count,
                        "deduped": 0,
                        "seqs": [],
                        "receipts": receipts,
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    reqs.lock().unwrap().push(req);
                    let _ = stream.write_all(resp.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        Self {
            url: format!("http://{addr}"),
            requests,
            handle,
        }
    }
}

impl Drop for MockBus {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

async fn read_http_request(stream: &mut tokio::net::TcpStream) -> Option<CapturedRequest> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_subsequence(&buf, b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let content_length = head
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            if key.eq_ignore_ascii_case("content-length") {
                value.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_length {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let end = (header_end + content_length).min(buf.len());
    Some(CapturedRequest {
        head,
        body: buf[header_end..end].to_vec(),
    })
}

#[tokio::test]
async fn run_sqlite_collect_once_bootstraps_enqueues_delivers_and_persists_cursor() {
    let repo = tempfile::tempdir().unwrap();
    let opencode = repo.path().join("opencode.db");
    opencode_db(&opencode, true);
    write_repo_config(repo.path(), &opencode);
    let state_db = repo.path().join("state").join("shadow-collector.db");
    let bus = MockBus::start().await;

    shadow_sqlite::run_sqlite_collect(
        repo.path().to_path_buf(),
        true,
        Some(bus.url.clone()),
        Some(state_db.clone()),
        std::future::pending::<()>(),
    )
    .await
    .expect("collector once pass succeeds");

    let store = ShadowStore::open(&state_db).expect("open collector state db");
    let now = Utc::now();
    let stats = store.outbox_stats(now).unwrap();
    assert!(stats.acked >= 1, "expected at least one delivered event");
    assert_eq!(stats.pending + stats.claimed + stats.retry, 0);

    let acked = store.list_outbox(Some("acked"), 10).unwrap();
    assert!(!acked.is_empty());
    for item in &acked {
        let payload: Value = serde_json::from_str(&item.payload_json).expect("valid payload");
        assert_eq!(
            payload["metadata"]["event_id"].as_str(),
            Some(item.event_id.as_str())
        );
        assert_eq!(payload["project"].as_str(), Some("proj-test"));
    }

    let cursor = store
        .get_cursor("opencode", "opencode", "v1")
        .unwrap()
        .expect("cursor persisted");
    let parsed = OpenCodeCursor::from_json(&cursor.cursor_json).expect("valid opencode cursor");
    assert!(parsed.initialized);
    assert_eq!(
        parsed.to_json().unwrap(),
        cursor.cursor_json,
        "cursor must round-trip deterministically"
    );

    let requests = bus.requests.lock().unwrap().clone();
    assert_eq!(requests.len(), 1, "one batch expected");
    assert!(requests[0].head.starts_with("POST /api/events/batch"));
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    let events = body.as_array().expect("batch array");
    assert_eq!(events.len(), stats.acked as usize);
    assert!(events
        .iter()
        .all(|event| event["metadata"]["event_id"].as_str().is_some()));

    // Second pass: cursor is persisted, no re-emission / duplicate delivery.
    shadow_sqlite::run_sqlite_collect(
        repo.path().to_path_buf(),
        true,
        Some(bus.url.clone()),
        Some(state_db.clone()),
        std::future::pending::<()>(),
    )
    .await
    .expect("second once pass succeeds");
    let stats_after = store.outbox_stats(Utc::now()).unwrap();
    assert_eq!(stats_after.acked, stats.acked);
    assert_eq!(
        store.list_outbox(None, 100).unwrap().len(),
        acked.len(),
        "no duplicate outbox rows after cursor resume"
    );
    assert_eq!(
        bus.requests.lock().unwrap().len(),
        1,
        "no extra batch when there is nothing new"
    );
}

#[tokio::test]
async fn bus_failure_keeps_event_in_outbox_then_retry_delivers() {
    let repo = tempfile::tempdir().unwrap();
    let opencode = repo.path().join("opencode.db");
    opencode_db(&opencode, true);
    write_repo_config(repo.path(), &opencode);
    let state_db = repo.path().join("state.db");

    // Reserve and immediately close a port so the POST fails fast.
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let closed_url = format!("http://{}", closed.local_addr().unwrap());
    drop(closed);

    shadow_sqlite::run_sqlite_collect(
        repo.path().to_path_buf(),
        true,
        Some(closed_url),
        Some(state_db.clone()),
        std::future::pending::<()>(),
    )
    .await
    .expect("fail-open when bus is unreachable");

    {
        let store = ShadowStore::open(&state_db).unwrap();
        let pending = store.list_outbox(None, 10).unwrap();
        assert_eq!(pending.len(), 1);
        let item = &pending[0];
        assert_eq!(item.state, "retry");
        assert_eq!(item.attempts, 1);
        assert!(item.last_error.is_some());
        let next: chrono::DateTime<Utc> =
            chrono::DateTime::parse_from_rfc3339(&item.next_attempt_at)
                .unwrap()
                .with_timezone(&Utc);
        assert!(
            next > Utc::now() + chrono::Duration::seconds(240),
            "retry must be scheduled with at least 5min backoff, got {}",
            item.next_attempt_at
        );

        // Make the retry due immediately to verify the retry path end-to-end.
        let conn = rusqlite::Connection::open(&state_db).unwrap();
        conn.execute(
            "UPDATE shadow_outbox SET next_attempt_at = '1970-01-01T00:00:00.000Z'",
            [],
        )
        .unwrap();
    }

    let bus = MockBus::start().await;
    shadow_sqlite::run_sqlite_collect(
        repo.path().to_path_buf(),
        true,
        Some(bus.url.clone()),
        Some(state_db.clone()),
        std::future::pending::<()>(),
    )
    .await
    .expect("retry cycle succeeds");

    let store = ShadowStore::open(&state_db).unwrap();
    let items = store.list_outbox(None, 10).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].state, "acked");
    let requests = bus.requests.lock().unwrap().clone();
    assert_eq!(
        requests.len(),
        1,
        "retry must deliver the queued event once"
    );
    let body: Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert_eq!(body[0]["metadata"]["event_id"], items[0].event_id);
}

#[test]
fn cli_collect_once_with_windows_sqlite_profile() {
    let repo = tempfile::tempdir().unwrap();
    let opencode = repo.path().join("opencode.db");
    opencode_db(&opencode, false);
    write_repo_config(repo.path(), &opencode);
    let state_db = repo.path().join("cli-state.db");

    let bin = env!("CARGO_BIN_EXE_gestalt_cli");
    let output = Command::new(bin)
        .args([
            "observe",
            "collect",
            "--profile",
            "windows-sqlite",
            "--once",
            "--state-db",
            state_db.to_str().unwrap(),
            "--bus-url",
            "http://127.0.0.1:1",
        ])
        .current_dir(repo.path())
        .output()
        .expect("run gestalt_cli");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "collect --once must exit 0; stdout={stdout} stderr={stderr}"
    );
    assert!(
        stdout.contains("[shadow-sqlite] sources=1 events=0 enqueued=0 delivered=0 pending=0"),
        "summary line missing; stdout={stdout}"
    );
    assert!(state_db.exists(), "state DB must be created");

    // Unknown profile is a clear CLI error.
    let bad = Command::new(bin)
        .args(["observe", "collect", "--profile", "bogus", "--once"])
        .current_dir(repo.path())
        .output()
        .expect("run gestalt_cli with bad profile");
    assert!(!bad.status.success());
    let bad_stderr = String::from_utf8_lossy(&bad.stderr);
    assert!(
        bad_stderr.contains("unsupported --profile"),
        "expected clear profile error; stderr={bad_stderr}"
    );
}

#[test]
fn cli_status_extends_json_without_creating_missing_state_db() {
    let repo = tempfile::tempdir().unwrap();
    let opencode = repo.path().join("opencode.db");
    opencode_db(&opencode, false);
    write_repo_config(repo.path(), &opencode);
    let missing_state = repo.path().join("does-not-exist.db");

    let bin = env!("CARGO_BIN_EXE_gestalt_cli");
    let output = Command::new(bin)
        .args(["observe", "--status"])
        .env("GESTALT_SHADOW_STATE_DB", &missing_state)
        .current_dir(repo.path())
        .output()
        .expect("run gestalt_cli status");
    assert!(
        output.status.success(),
        "status must succeed; stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let value: Value = serde_json::from_str(stdout.trim()).expect("status JSON");
    assert!(value.get("bus_url").is_some());
    assert!(value.get("tracked_files").is_some());
    let sqlite = &value["sqlite"];
    assert_eq!(sqlite["enabled"], json!(true));
    assert_eq!(sqlite["profile"], json!("windows-sqlite"));
    assert_eq!(sqlite["state_db_exists"], json!(false));
    assert_eq!(sqlite["tracked"], json!(0));
    assert_eq!(sqlite["sources"][0]["kind"], json!("opencode"));
    assert_eq!(sqlite["sources"][0]["present"], json!(true));
    assert_eq!(sqlite["cursors"].as_array().unwrap().len(), 0);
    assert!(
        !missing_state.exists(),
        "status must not create the state DB"
    );
}

#[test]
fn delivered_event_metadata_carries_event_id_for_bus_idempotency() {
    // Sanity check on the router type used by the collector.
    let event = gestalt_router::shadow::ShadowEvent {
        event_id: "evt_probe".to_string(),
        agent: "shadow-opencode".to_string(),
        event_type: "session_started".to_string(),
        project: "default".to_string(),
        state: "Running".to_string(),
        summary: "session started".to_string(),
        metadata: json!({"schema_version": 2}),
        ts: "2026-01-01T00:00:00.000Z".to_string(),
    };
    let bus = event.to_bus_event();
    assert_eq!(bus.metadata["event_id"], json!("evt_probe"));
}
