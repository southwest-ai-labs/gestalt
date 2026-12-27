#![allow(clippy::await_holding_lock)]

//! Integration tests for `/api/dashboard/runs`, `/api/dashboard/runs/{id}/diff`,
//! `/api/dashboard/runs/{id}/pr`, and CLI `diff` / `pr create` flows.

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
use gestalt_router::run::{AgentResult, ConflictInfo, RunReport};
use gestalt_router::run_state::AgentState;
use gestalt_state::StateDb;
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};
use tempfile::TempDir;
use tower::ServiceExt;
use uuid::Uuid;

static TEST_ENV_MUTEX: Mutex<()> = Mutex::new(());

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

fn app_with_db(db: Arc<StateDb>) -> Router {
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
            "expected JSON response (status {status}), got {}",
            String::from_utf8_lossy(&bytes)
        )
    });
    (status, value)
}

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Sets up a local git repo with a bare `origin` remote and a feature branch `feat/demo`
/// containing changes relative to `main`.
fn setup_git_repo_with_origin() -> (TempDir, std::path::PathBuf, String) {
    let tmp = TempDir::new().expect("tempdir");
    let origin_dir = tmp.path().join("origin.git");
    let repo_dir = tmp.path().join("repo");
    fs::create_dir_all(&origin_dir).unwrap();
    fs::create_dir_all(&repo_dir).unwrap();

    run_git(&origin_dir, &["init", "--bare", "-b", "main"]);
    run_git(&repo_dir, &["init", "-b", "main"]);
    run_git(&repo_dir, &["config", "user.name", "Gestalt Test"]);
    run_git(&repo_dir, &["config", "user.email", "test@gestalt.local"]);
    run_git(
        &repo_dir,
        &["remote", "add", "origin", origin_dir.to_str().unwrap()],
    );

    fs::write(
        repo_dir.join("main.rs"),
        "fn main() {\n    println!(\"hello\");\n}\n",
    )
    .unwrap();
    run_git(&repo_dir, &["add", "."]);
    run_git(&repo_dir, &["commit", "-m", "initial commit"]);
    run_git(&repo_dir, &["push", "-u", "origin", "main"]);

    run_git(&repo_dir, &["checkout", "-b", "feat/demo"]);
    fs::write(
        repo_dir.join("main.rs"),
        "fn main() {\n    println!(\"hello gestalt\");\n    println!(\"pr ready\");\n}\n",
    )
    .unwrap();
    fs::write(repo_dir.join("README.md"), "# Demo\n").unwrap();
    run_git(&repo_dir, &["add", "."]);
    run_git(&repo_dir, &["commit", "-m", "feat: update main and readme"]);
    let sha = run_git(&repo_dir, &["rev-parse", "HEAD"]);
    run_git(&repo_dir, &["checkout", "main"]);

    (tmp, repo_dir, sha)
}

fn seed_run(
    db: &StateDb,
    repo_dir: &Path,
    branch: Option<&str>,
    sha: Option<&str>,
    conflicts: Vec<ConflictInfo>,
) -> Uuid {
    let run_id = Uuid::new_v4();
    let report = RunReport {
        run_id,
        task: "Implement demo auth refactor".to_string(),
        agents: vec![AgentResult {
            agent_id: "agent-0".to_string(),
            state: AgentState::Success,
            output: Some("done".to_string()),
            error: None,
            branch: Some(format!("gestalt/{run_id}/agent-0")),
            changed_files: vec!["main.rs".to_string(), "README.md".to_string()],
            duration_ms: 1400,
            run_id: Some(run_id),
            worktree_path: None,
        }],
        duration_ms: 2100,
        merged_branches: vec![format!("gestalt/{run_id}/agent-0")],
        conflicts,
        events_path: String::new(),
        success: true,
        review_blocked_branches: Vec::new(),
    };
    let spec_json = json!({
        "base_ref": "main",
        "task": "Implement demo auth refactor",
        "agents": [],
        "max_parallel": 2,
        "timeout": 120,
        "push": false,
        "integration_branch": branch,
    })
    .to_string();

    let id_str = run_id.to_string();
    db.create_run(&id_str, &spec_json).expect("create_run");
    db.complete_run(&id_str, "completed").expect("complete_run");
    db.update_run_git_metadata(
        &id_str,
        Some("main"),
        branch,
        sha,
        Some(&serde_json::to_string(&report).unwrap()),
        Some(repo_dir.to_str().unwrap()),
    )
    .expect("update_run_git_metadata");
    run_id
}

#[tokio::test]
async fn dashboard_runs_routes_require_auth_when_token_is_configured() {
    let _lock = TEST_ENV_MUTEX.lock().unwrap();
    let _env_bus = EnvGuard::set("GESTALT_BUS_TOKEN", "test-dashboard-token-32-chars-minimum");
    let _env_api = EnvGuard::unset("GESTALT_API_TOKEN");

    let db = Arc::new(StateDb::open(":memory:").expect("open db"));

    let (s1, _) = send_json(
        app_with_db(Arc::clone(&db)),
        "GET",
        "/api/dashboard/runs",
        None,
        None,
    )
    .await;
    assert_eq!(s1, StatusCode::UNAUTHORIZED);

    let (s2, _) = send_json(
        app_with_db(Arc::clone(&db)),
        "GET",
        "/api/dashboard/runs/run-1/diff",
        None,
        None,
    )
    .await;
    assert_eq!(s2, StatusCode::UNAUTHORIZED);

    let (s3, _) = send_json(
        app_with_db(Arc::clone(&db)),
        "POST",
        "/api/dashboard/runs/run-1/pr",
        None,
        Some(json!({})),
    )
    .await;
    assert_eq!(s3, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn dashboard_runs_list_and_diff_endpoints_work_and_return_404_for_unknown() {
    let _lock = TEST_ENV_MUTEX.lock().unwrap();
    let token = "test-dashboard-token-32-chars-minimum";
    let _env_bus = EnvGuard::set("GESTALT_BUS_TOKEN", token);
    let _env_api = EnvGuard::unset("GESTALT_API_TOKEN");

    let (_tmp, repo_dir, sha) = setup_git_repo_with_origin();
    let db = Arc::new(StateDb::open(":memory:").expect("open db"));
    let run_id = seed_run(&db, &repo_dir, Some("feat/demo"), Some(&sha), Vec::new());

    // 1. List runs
    let (status, runs_body) = send_json(
        app_with_db(Arc::clone(&db)),
        "GET",
        "/api/dashboard/runs?limit=10",
        Some(token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let runs = runs_body["runs"].as_array().expect("runs array");
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["run_id"], run_id.to_string());
    assert_eq!(runs[0]["integration_branch"], "feat/demo");
    assert_eq!(runs[0]["changed_files_count"], 2);
    assert_eq!(runs[0]["conflict_count"], 0);

    // 2. Get diff for valid run
    let (diff_status, diff_body) = send_json(
        app_with_db(Arc::clone(&db)),
        "GET",
        &format!("/api/dashboard/runs/{run_id}/diff"),
        Some(token),
        None,
    )
    .await;
    assert_eq!(diff_status, StatusCode::OK);
    assert_eq!(diff_body["run_id"], run_id.to_string());
    assert_eq!(diff_body["total_files"], 2);
    let files = diff_body["files"].as_array().expect("files array");
    assert!(files.iter().any(|f| f["path"] == "main.rs"));
    let main_file = files.iter().find(|f| f["path"] == "main.rs").unwrap();
    assert!(!main_file["hunks"].as_array().unwrap().is_empty());

    // 3. Unknown run ID -> 404
    let (missing_status, missing_body) = send_json(
        app_with_db(Arc::clone(&db)),
        "GET",
        "/api/dashboard/runs/00000000-0000-0000-0000-000000000000/diff",
        Some(token),
        None,
    )
    .await;
    assert_eq!(missing_status, StatusCode::NOT_FOUND);
    assert_eq!(missing_body["error"], "Not Found");
}

#[tokio::test]
async fn dashboard_pr_endpoint_blocks_conflicts_and_default_branch_and_succeeds_on_clean_run() {
    let _lock = TEST_ENV_MUTEX.lock().unwrap();
    let token = "test-dashboard-token-32-chars-minimum";
    let _env_bus = EnvGuard::set("GESTALT_BUS_TOKEN", token);
    let _env_api = EnvGuard::unset("GESTALT_API_TOKEN");

    let (tmp, repo_dir, sha) = setup_git_repo_with_origin();
    let db = Arc::new(StateDb::open(":memory:").expect("open db"));

    // 1. Conflicted run -> 409 Conflict with conflicts & preserved branches
    let conflicted_id = seed_run(
        &db,
        &repo_dir,
        Some("feat/demo"),
        Some(&sha),
        vec![ConflictInfo {
            agent_id: "agent-0".to_string(),
            path: "main.rs".to_string(),
        }],
    );
    let (c_status, c_body) = send_json(
        app_with_db(Arc::clone(&db)),
        "POST",
        &format!("/api/dashboard/runs/{conflicted_id}/pr"),
        Some(token),
        Some(json!({ "title": "Should fail" })),
    )
    .await;
    assert_eq!(c_status, StatusCode::CONFLICT);
    assert_eq!(c_body["error"], "MergeConflicts");
    assert_eq!(c_body["conflicts"][0]["path"], "main.rs");
    assert!(!c_body["preserved_branches"].as_array().unwrap().is_empty());

    // 2. Protected branch (`main`) -> 409 Conflict
    let main_id = seed_run(&db, &repo_dir, Some("main"), Some(&sha), Vec::new());
    let (m_status, m_body) = send_json(
        app_with_db(Arc::clone(&db)),
        "POST",
        &format!("/api/dashboard/runs/{main_id}/pr"),
        Some(token),
        Some(json!({ "title": "Should not push main" })),
    )
    .await;
    assert_eq!(m_status, StatusCode::CONFLICT);
    assert_eq!(m_body["error"], "ProtectedBranch");

    // 3. Clean run with mock `gh` binary -> 200 OK with PR URL persisted in StateDb
    let mock_gh = tmp.path().join("mock-gh.sh");
    fs::write(
        &mock_gh,
        "#!/bin/sh\necho 'https://github.com/southwest-ai-labs/gestalt/pull/999'\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&mock_gh, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let _env_gh = EnvGuard::set("GESTALT_GH_BIN", mock_gh.to_str().unwrap());

    let clean_id = seed_run(&db, &repo_dir, Some("feat/demo"), Some(&sha), Vec::new());
    let (ok_status, ok_body) = send_json(
        app_with_db(Arc::clone(&db)),
        "POST",
        &format!("/api/dashboard/runs/{clean_id}/pr"),
        Some(token),
        Some(json!({
            "title": "Demo PR from Dashboard",
            "base_branch": "main",
            "draft": true
        })),
    )
    .await;
    assert_eq!(ok_status, StatusCode::OK, "body: {ok_body}");
    assert_eq!(
        ok_body["pr_url"],
        "https://github.com/southwest-ai-labs/gestalt/pull/999"
    );
    assert_eq!(ok_body["draft"], true);

    let persisted = db.get_run(&clean_id.to_string()).unwrap().unwrap();
    assert_eq!(
        persisted.pr_url.as_deref(),
        Some("https://github.com/southwest-ai-labs/gestalt/pull/999")
    );
}
