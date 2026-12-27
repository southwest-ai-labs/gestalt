#![allow(clippy::await_holding_lock)]

//! Integration tests for dashboard insight triage endpoints and embedded HTML guardrails.

#[path = "../src/api_routes/mod.rs"]
pub mod api_routes;
#[path = "../src/bus.rs"]
pub mod bus;

use axum::{
    body::Body,
    http::{header, Request, StatusCode},
    Router,
};
use bus::{build_router, BusState};
use gestalt_router::xavier_cognitive::{InsightApprovalQueue, InsightStatus};
use gestalt_state::StateDb;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;
use tower::ServiceExt;

static TEST_ENV_MUTEX: Mutex<()> = Mutex::new(());

struct CwdGuard {
    prev: PathBuf,
}

impl CwdGuard {
    fn enter(dir: &std::path::Path) -> Self {
        let prev = std::env::current_dir().expect("read cwd");
        std::env::set_current_dir(dir).expect("set cwd");
        Self { prev }
    }
}

impl Drop for CwdGuard {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.prev);
    }
}

struct EnvGuard {
    key: &'static str,
    prev: Option<String>,
}

impl EnvGuard {
    fn set(key: &'static str, value: &str) -> Self {
        let prev = std::env::var(key).ok();
        std::env::set_var(key, value);
        Self { key, prev }
    }

    fn unset(key: &'static str) -> Self {
        let prev = std::env::var(key).ok();
        std::env::remove_var(key);
        Self { key, prev }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        match &self.prev {
            Some(v) => std::env::set_var(self.key, v),
            None => std::env::remove_var(self.key),
        }
    }
}

fn test_app() -> Router {
    test_app_with(Arc::new(
        StateDb::open(":memory:").expect("open in-memory db"),
    ))
}

fn test_app_with(db: Arc<StateDb>) -> Router {
    build_router(BusState {
        db,
        sink: None,
        shadow_store: None,
    })
}

async fn send_json(
    app: Router,
    method: &str,
    uri: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(t) = token {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let req_body = match body {
        Some(v) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(serde_json::to_vec(&v).expect("serialize body"))
        },
        None => Body::empty(),
    };
    let req = builder.body(req_body).expect("build request");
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

#[tokio::test]
async fn approve_and_reject_require_auth_when_token_is_configured() {
    let _lock = TEST_ENV_MUTEX.lock().unwrap();
    let _env_bus = EnvGuard::set("GESTALT_BUS_TOKEN", "test-dashboard-token-32-chars-minimum");
    let _env_api = EnvGuard::unset("GESTALT_API_TOKEN");

    let (approve_status, approve_body) = send_json(
        test_app(),
        "POST",
        "/api/dashboard/thinking/ins-123/approve",
        None,
        Some(json!({})),
    )
    .await;
    assert_eq!(approve_status, StatusCode::UNAUTHORIZED);
    assert_eq!(approve_body["error"], "Unauthorized");
    assert!(approve_body["message"].as_str().is_some());

    let (reject_status, reject_body) = send_json(
        test_app(),
        "POST",
        "/api/dashboard/thinking/ins-123/reject",
        None,
        None,
    )
    .await;
    assert_eq!(reject_status, StatusCode::UNAUTHORIZED);
    assert_eq!(reject_body["error"], "Unauthorized");
}

#[tokio::test]
async fn approve_and_reject_update_queue_file_and_return_dashboard_response() {
    let _lock = TEST_ENV_MUTEX.lock().unwrap();
    let token = "test-dashboard-token-32-chars-minimum";
    let _env_bus = EnvGuard::set("GESTALT_BUS_TOKEN", token);
    let _env_api = EnvGuard::unset("GESTALT_API_TOKEN");

    let tmp = TempDir::new().expect("tempdir");
    let _cwd = CwdGuard::enter(tmp.path());

    let queue_path = tmp.path().join(".gestalt").join("pending-insights.json");
    let mut queue = InsightApprovalQueue::default();
    let id1 = queue.enqueue("gestalt", "routing", "Switch routine searches to Sonnet");
    let id2 = queue.enqueue("xavier", "memory", "Prune stale session embeddings");
    queue.save(&queue_path).expect("save seed queue");

    // Approve first insight with an optional reviewer note.
    let (status, body) = send_json(
        test_app(),
        "POST",
        &format!("/api/dashboard/thinking/{id1}/approve"),
        Some(token),
        Some(json!({ "note": "Verified latency improvement" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["pending_count"], 1);
    assert_eq!(body["approved_count"], 1);
    assert_eq!(body["rejected_count"], 0);

    let persisted = InsightApprovalQueue::load_or_default(&queue_path).expect("reload queue");
    let first = persisted
        .insights
        .iter()
        .find(|i| i.id == id1)
        .expect("first insight");
    assert_eq!(first.status, InsightStatus::Approved);
    assert_eq!(
        first.reviewer_note.as_deref(),
        Some("Verified latency improvement")
    );

    // Reject second insight without a reviewer note.
    let (status, body) = send_json(
        test_app(),
        "POST",
        &format!("/api/dashboard/thinking/{id2}/reject"),
        Some(token),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["pending_count"], 0);
    assert_eq!(body["approved_count"], 1);
    assert_eq!(body["rejected_count"], 1);

    let persisted = InsightApprovalQueue::load_or_default(&queue_path).expect("reload queue");
    let second = persisted
        .insights
        .iter()
        .find(|i| i.id == id2)
        .expect("second insight");
    assert_eq!(second.status, InsightStatus::Rejected);
    assert_eq!(second.reviewer_note, None);
}

#[tokio::test]
async fn approving_promotes_the_insight_to_the_bus_and_rejecting_does_not() {
    let _lock = TEST_ENV_MUTEX.lock().unwrap();
    let token = "test-dashboard-token-32-chars-minimum";
    let _env_bus = EnvGuard::set("GESTALT_BUS_TOKEN", token);
    let _env_api = EnvGuard::unset("GESTALT_API_TOKEN");
    let tmp = TempDir::new().expect("tempdir");
    let _cwd = CwdGuard::enter(tmp.path());
    let queue_path = tmp.path().join(".gestalt").join("pending-insights.json");
    let mut queue = InsightApprovalQueue::default();
    let approved = queue.enqueue("gestalt", "routing", "Use the small model for lookups");
    let rejected = queue.enqueue("gestalt", "routing", "Never run the tests");
    queue.save(&queue_path).expect("save seed queue");

    let db = Arc::new(StateDb::open(":memory:").expect("open in-memory db"));
    for (id, action) in [(&rejected, "reject"), (&approved, "approve")] {
        let (status, _) = send_json(
            test_app_with(Arc::clone(&db)),
            "POST",
            &format!("/api/dashboard/thinking/{id}/{action}"),
            Some(token),
            Some(json!({})),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    let (status, body) = send_json(
        test_app_with(db),
        "GET",
        "/api/events?limit=10",
        Some(token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let text = body.to_string();
    assert_eq!(body["count"], 1, "{text}");
    assert_eq!(body["events"][0]["event_type"], "insight_approved");
    assert!(text.contains("Use the small model for lookups"));
    assert!(!text.contains("Never run the tests"));
}

#[tokio::test]
async fn decisions_without_a_json_content_type_are_refused() {
    let _lock = TEST_ENV_MUTEX.lock().unwrap();
    let token = "test-dashboard-token-32-chars-minimum";
    let _env_bus = EnvGuard::set("GESTALT_BUS_TOKEN", token);
    let _env_api = EnvGuard::unset("GESTALT_API_TOKEN");
    let tmp = TempDir::new().expect("tempdir");
    let _cwd = CwdGuard::enter(tmp.path());
    let queue_path = tmp.path().join(".gestalt").join("pending-insights.json");
    let mut queue = InsightApprovalQueue::default();
    let id = queue.enqueue("gestalt", "routing", "Pending insight");
    queue.save(&queue_path).expect("save seed queue");

    for action in ["approve", "reject"] {
        let (status, _) = send_json(
            test_app(),
            "POST",
            &format!("/api/dashboard/thinking/{id}/{action}"),
            Some(token),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    }
    let queue = InsightApprovalQueue::load_or_default(&queue_path).expect("reload queue");
    assert_eq!(queue.pending().len(), 1);
}

#[tokio::test]
async fn approve_unknown_insight_returns_404_structured_json() {
    let _lock = TEST_ENV_MUTEX.lock().unwrap();
    let token = "test-dashboard-token-32-chars-minimum";
    let _env_bus = EnvGuard::set("GESTALT_BUS_TOKEN", token);
    let _env_api = EnvGuard::unset("GESTALT_API_TOKEN");

    let tmp = TempDir::new().expect("tempdir");
    let _cwd = CwdGuard::enter(tmp.path());

    let (status, body) = send_json(
        test_app(),
        "POST",
        "/api/dashboard/thinking/does-not-exist/approve",
        Some(token),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"], "Not Found");
    assert!(body["message"]
        .as_str()
        .unwrap_or("")
        .contains("does-not-exist"));
}

#[tokio::test]
async fn dashboard_html_serves_english_csp_page_without_legacy_jargon() {
    let _lock = TEST_ENV_MUTEX.lock().unwrap();
    let _env_bus = EnvGuard::unset("GESTALT_BUS_TOKEN");
    let _env_api = EnvGuard::unset("GESTALT_API_TOKEN");

    let req = Request::builder()
        .method("GET")
        .uri("/dashboard")
        .body(Body::empty())
        .expect("build request");
    let res = test_app().oneshot(req).await.expect("oneshot");

    assert_eq!(res.status(), StatusCode::OK);
    let csp = res
        .headers()
        .get(header::CONTENT_SECURITY_POLICY)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(csp.contains("default-src 'self'"));

    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .expect("read body");
    let html = String::from_utf8(bytes.to_vec()).expect("utf8 html");
    assert!(html.contains("<html lang=\"en\">"));
    assert!(!html.contains("Observabilidad F08"));
    assert!(!html.contains("GESTALT_BUS_TOKEN"));
    assert!(!html.contains("Cargando"));
    assert!(html.contains("sessionStorage"));
    assert!(!html.contains("localStorage"));
}
