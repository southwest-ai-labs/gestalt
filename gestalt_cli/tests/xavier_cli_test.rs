use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use tokio::net::TcpListener;
use tokio::process::Command;

#[derive(Clone)]
struct MockXavierState {
    expected_token: String,
    fail_post_memories_status: Option<StatusCode>,
    total_memories: usize,
    stats_hits: Arc<AtomicUsize>,
    search_hits: Arc<AtomicUsize>,
    add_hits: Arc<AtomicUsize>,
    last_add_body: Arc<Mutex<Option<Value>>>,
}

fn check_auth(headers: &HeaderMap, expected: &str) -> bool {
    headers
        .get("x-xavier-token")
        .and_then(|v| v.to_str().ok())
        .map(|v| v == expected)
        .unwrap_or(false)
}

async fn handle_stats(
    State(state): State<MockXavierState>,
    headers: HeaderMap,
) -> (StatusCode, Json<Value>) {
    if !check_auth(&headers, &state.expected_token) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "missing or invalid token"})),
        );
    }
    state.stats_hits.fetch_add(1, Ordering::SeqCst);
    (
        StatusCode::OK,
        Json(json!({
            "status": "ok",
            "version": "0.2.30",
            "workspace_id": "default",
            "total_memories": state.total_memories,
            "storage_bytes": 4096
        })),
    )
}

async fn handle_search(
    State(state): State<MockXavierState>,
    headers: HeaderMap,
    Json(_payload): Json<Value>,
) -> (StatusCode, Json<Value>) {
    if !check_auth(&headers, &state.expected_token) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "missing or invalid token"})),
        );
    }
    state.search_hits.fetch_add(1, Ordering::SeqCst);
    // Intentionally omit `count` to match Xavier's mode="full" response shape.
    (
        StatusCode::OK,
        Json(json!({
            "results": [
                {
                    "id": "mem-101",
                    "memory": "Auth middleware protects v1 routes\nSecond line details",
                    "metadata": {"kind": "decision"}
                }
            ]
        })),
    )
}

async fn handle_add(
    State(state): State<MockXavierState>,
    headers: HeaderMap,
    Json(payload): Json<Value>,
) -> (StatusCode, Json<Value>) {
    if !check_auth(&headers, &state.expected_token) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "missing or invalid token"})),
        );
    }
    state.add_hits.fetch_add(1, Ordering::SeqCst);
    *state.last_add_body.lock().unwrap() = Some(payload);

    if let Some(status) = state.fail_post_memories_status {
        return (status, Json(json!({"error": "archive rejected"})));
    }

    (
        StatusCode::OK,
        Json(json!({
            "id": "mem-archived-42",
            "status": "ok"
        })),
    )
}

async fn spawn_mock_xavier(
    expected_token: &str,
    total_memories: usize,
    fail_post_memories_status: Option<StatusCode>,
) -> (String, MockXavierState, tokio::task::JoinHandle<()>) {
    let state = MockXavierState {
        expected_token: expected_token.to_string(),
        fail_post_memories_status,
        total_memories,
        stats_hits: Arc::new(AtomicUsize::new(0)),
        search_hits: Arc::new(AtomicUsize::new(0)),
        add_hits: Arc::new(AtomicUsize::new(0)),
        last_add_body: Arc::new(Mutex::new(None)),
    };

    let app = Router::new()
        .route("/v1/stats", get(handle_stats))
        .route("/v1/memories/search", post(handle_search))
        .route("/v1/memories", post(handle_add))
        .with_state(state.clone());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    (format!("http://{}", addr), state, handle)
}

async fn run_gestalt_xavier(url: &str, token: Option<&str>, args: &[&str]) -> std::process::Output {
    let bin = env!("CARGO_BIN_EXE_gestalt_cli");
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .env("XAVIER_URL", url)
        .env_remove("XAVIER_HOST")
        .env_remove("XAVIER_PORT")
        .env_remove("XAVIER_TOKEN");
    if let Some(tok) = token {
        cmd.env("XAVIER_TOKEN", tok);
    }
    cmd.output().await.expect("failed to execute gestalt_cli")
}

#[tokio::test]
async fn test_xavier_cli_search_add_stats_and_cycle_with_valid_token() {
    let token = "valid-test-token-123";
    let (url, state, handle) = spawn_mock_xavier(token, 47, None).await;

    // 1. Search (mode="full" response without `count`)
    let search_out = run_gestalt_xavier(
        &url,
        Some(token),
        &["xavier", "search", "auth", "--limit", "5"],
    )
    .await;
    assert!(
        search_out.status.success(),
        "xavier search failed: stderr={}",
        String::from_utf8_lossy(&search_out.stderr)
    );
    let search_stdout = String::from_utf8_lossy(&search_out.stdout);
    assert!(
        search_stdout.contains("Xavier Search (1 results):"),
        "unexpected search stdout: {search_stdout}"
    );
    assert!(
        search_stdout.contains("1. [decision] Auth middleware protects v1 routes"),
        "unexpected search stdout: {search_stdout}"
    );
    assert_eq!(state.search_hits.load(Ordering::SeqCst), 1);

    // 2. Add
    let add_out = run_gestalt_xavier(
        &url,
        Some(token),
        &[
            "xavier",
            "add",
            "remember this",
            "--path",
            "gestalt/test/1",
            "--kind",
            "decision",
        ],
    )
    .await;
    assert!(
        add_out.status.success(),
        "xavier add failed: stderr={}",
        String::from_utf8_lossy(&add_out.stderr)
    );
    let add_stdout = String::from_utf8_lossy(&add_out.stdout);
    assert!(
        add_stdout.contains("Archived: mem-archived-42"),
        "unexpected add stdout: {add_stdout}"
    );
    assert_eq!(state.add_hits.load(Ordering::SeqCst), 1);
    let captured_add = state.last_add_body.lock().unwrap().clone().unwrap();
    assert_eq!(captured_add["content"], "remember this");
    assert_eq!(captured_add["path"], "gestalt/test/1");
    assert!(captured_add.get("kind").is_none());
    assert_eq!(captured_add["metadata"]["kind"], "decision");
    assert_eq!(captured_add["metadata"]["gestalt_kind"], "decision");

    // 3. Stats (must hit GET /v1/stats, not /v1/memories/search)
    let stats_out = run_gestalt_xavier(&url, Some(token), &["xavier", "stats"]).await;
    assert!(
        stats_out.status.success(),
        "xavier stats failed: stderr={}",
        String::from_utf8_lossy(&stats_out.stderr)
    );
    let stats_stdout = String::from_utf8_lossy(&stats_out.stdout);
    assert!(
        stats_stdout.contains("Xavier: 47 memories found"),
        "unexpected stats stdout: {stats_stdout}"
    );
    assert_eq!(state.stats_hits.load(Ordering::SeqCst), 1);
    assert_eq!(state.search_hits.load(Ordering::SeqCst), 1);

    // 4. Cycle (PRE search + POST archive)
    let cycle_out =
        run_gestalt_xavier(&url, Some(token), &["xavier", "cycle", "verify cycle"]).await;
    assert!(
        cycle_out.status.success(),
        "xavier cycle failed: stderr={}",
        String::from_utf8_lossy(&cycle_out.stderr)
    );
    let cycle_stdout = String::from_utf8_lossy(&cycle_out.stdout);
    assert!(
        cycle_stdout.contains("PRE: 1 results from Xavier"),
        "unexpected cycle stdout: {cycle_stdout}"
    );
    assert!(
        cycle_stdout.contains("POST: archived (id=mem-archived-42)"),
        "unexpected cycle stdout: {cycle_stdout}"
    );
    assert_eq!(state.search_hits.load(Ordering::SeqCst), 2);
    assert_eq!(state.add_hits.load(Ordering::SeqCst), 2);

    handle.abort();
}

#[tokio::test]
async fn test_xavier_cli_subcommands_fail_loudly_on_401_without_token_leak() {
    let server_token = "expected-server-secret";
    let wrong_token = "wrong-client-secret-must-not-leak";
    let (url, _state, handle) = spawn_mock_xavier(server_token, 15, None).await;

    let cases: &[(&str, &[&str])] = &[
        ("search", &["xavier", "search", "auth"]),
        (
            "add",
            &["xavier", "add", "hello", "--path", "gestalt/test/unauth"],
        ),
        ("stats", &["xavier", "stats"]),
        ("cycle", &["xavier", "cycle", "unauth task"]),
    ];

    for (label, args) in cases {
        for token_opt in [None, Some(wrong_token)] {
            let out = run_gestalt_xavier(&url, token_opt, args).await;
            let stdout = String::from_utf8_lossy(&out.stdout);
            let stderr = String::from_utf8_lossy(&out.stderr);
            let combined = format!("{stdout}\n{stderr}");

            assert!(
                !out.status.success(),
                "{label} should exit non-zero on 401 (token={token_opt:?}); stdout={stdout}, stderr={stderr}"
            );
            assert!(
                combined.contains("AUTH_FAILED"),
                "{label} should report AUTH_FAILED; combined={combined}"
            );
            assert!(
                !combined.contains(wrong_token),
                "{label} leaked client token in output: {combined}"
            );
            assert!(
                !stdout.contains("Archived: ok"),
                "{label} printed fake archival success: {stdout}"
            );
            assert!(
                !stdout.contains("Xavier Search (0 results)"),
                "{label} printed fake empty search results: {stdout}"
            );
            assert!(
                !stdout.contains("Xavier: 0 memories found"),
                "{label} printed fake 0 memories count: {stdout}"
            );
        }
    }

    handle.abort();
}

#[tokio::test]
async fn test_xavier_cycle_post_archive_failure_logs_classified_error_non_fatally() {
    let token = "cycle-token-456";
    let (url, _state, handle) = spawn_mock_xavier(token, 10, Some(StatusCode::UNAUTHORIZED)).await;

    let out =
        run_gestalt_xavier(&url, Some(token), &["xavier", "cycle", "post failure task"]).await;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);

    // Cycle preserves non-fatal reporting when POST archive fails,
    // logging the classified error to stderr instead of printing `id=ok`.
    assert!(
        out.status.success(),
        "cycle should stay non-fatal on POST archive error; stderr={stderr}"
    );
    assert!(
        stderr.contains("POST archive failed:") && stderr.contains("AUTH_FAILED"),
        "expected classified AUTH_FAILED error on stderr, got: {stderr}"
    );
    assert!(
        !stdout.contains("POST: archived"),
        "should not print fake POST archived message on failure; stdout={stdout}"
    );
    assert!(
        !stderr.contains(token),
        "token should never leak in stderr: {stderr}"
    );

    handle.abort();
}
