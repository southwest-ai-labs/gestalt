#![allow(unsafe_code)]
#![allow(clippy::await_holding_lock)]

//! Integration tests verifying canonical workspace confinement across all eleven
//! path-accepting MCP tool handlers in `gestalt_mcp`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use gestalt_mcp::app_context::GestaltAppContext;
use gestalt_mcp::gestalt_tools;
use gestalt_mcp::tools;
use mcp_protocol_sdk::protocol::types::{CallToolResult, ContentBlock};
use mcp_protocol_sdk::server::McpServer;
use serde_json::{json, Value};
use tempfile::tempdir;

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvRestoreGuard {
    key: &'static str,
    previous: Option<String>,
}

impl EnvRestoreGuard {
    fn set(key: &'static str, value: &str) -> Self {
        let previous = std::env::var(key).ok();
        // SAFETY: callers hold ENV_LOCK before mutating process environment variables.
        unsafe {
            std::env::set_var(key, value);
        }
        Self { key, previous }
    }
}

impl Drop for EnvRestoreGuard {
    fn drop(&mut self) {
        // SAFETY: callers still hold ENV_LOCK while restoring process environment variables.
        unsafe {
            match &self.previous {
                Some(val) => std::env::set_var(self.key, val),
                None => std::env::remove_var(self.key),
            }
        }
    }
}

async fn test_server() -> McpServer {
    let ctx = Arc::new(GestaltAppContext::new());
    let server = McpServer::new("test-confinement-server".into(), "1.0.0".into());
    tools::register_standard_tools(&server)
        .await
        .expect("standard tools should register");
    gestalt_tools::register_gestalt_tools(&server, ctx)
        .await
        .expect("gestalt tools should register");
    server
}

fn result_text(result: &CallToolResult) -> String {
    match result.content.first() {
        Some(ContentBlock::Text { text, .. }) => text.clone(),
        _ => String::new(),
    }
}

fn args_map(entries: Vec<(&str, Value)>) -> Option<HashMap<String, Value>> {
    Some(
        entries
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    )
}

#[tokio::test]
async fn all_eleven_handlers_reject_outside_absolute_traversal_tilde_and_symlink_paths() {
    let _guard = ENV_LOCK.lock().unwrap();
    let server = test_server().await;

    let root = tempdir().expect("tempdir");
    let workspace = root.path().join("workspace");
    let outside = root.path().join("outside");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&outside).unwrap();

    let canary_file = outside.join("canary.txt");
    std::fs::write(&canary_file, "SECRET_OUTSIDE_CANARY_VALUE").unwrap();

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, workspace.join("outside_dir_link")).unwrap();
        std::os::unix::fs::symlink(&canary_file, workspace.join("outside_file_link")).unwrap();
        std::os::unix::fs::symlink(
            outside.join("nonexistent_target"),
            workspace.join("broken_outside_link"),
        )
        .unwrap();
    }

    let _ws_env = EnvRestoreGuard::set("GESTALT_WORKSPACE_ROOT", workspace.to_str().unwrap());

    let outside_dir_abs = outside.to_string_lossy().to_string();
    let outside_file_abs = canary_file.to_string_lossy().to_string();

    let mut escape_paths = vec![
        outside_dir_abs.clone(),
        outside_file_abs.clone(),
        "../outside".to_string(),
        "../outside/canary.txt".to_string(),
        "~".to_string(),
        "~/secret.txt".to_string(),
        "~root/.profile".to_string(),
    ];

    #[cfg(unix)]
    {
        escape_paths.push("outside_dir_link".to_string());
        escape_paths.push("outside_dir_link/canary.txt".to_string());
        escape_paths.push("outside_file_link".to_string());
        escape_paths.push("broken_outside_link".to_string());
    }

    for bad_path in &escape_paths {
        // 1. analyze_project
        let res = server
            .call_tool("analyze_project", args_map(vec![("path", json!(bad_path))]))
            .await
            .unwrap();
        assert!(
            res.is_error.unwrap_or(false),
            "analyze_project must reject '{}', got: {}",
            bad_path,
            result_text(&res)
        );

        // 2. gestalt_project_analyze
        let res = server
            .call_tool(
                "gestalt_project_analyze",
                args_map(vec![("path", json!(bad_path))]),
            )
            .await
            .unwrap();
        assert!(
            res.is_error.unwrap_or(false),
            "gestalt_project_analyze must reject '{}', got: {}",
            bad_path,
            result_text(&res)
        );

        // 3. search_code
        let res = server
            .call_tool(
                "search_code",
                args_map(vec![
                    ("pattern", json!("SECRET_OUTSIDE_CANARY_VALUE")),
                    ("path", json!(bad_path)),
                ]),
            )
            .await
            .unwrap();
        assert!(
            res.is_error.unwrap_or(false),
            "search_code must reject '{}', got: {}",
            bad_path,
            result_text(&res)
        );

        // 4. git_status
        let res = server
            .call_tool("git_status", args_map(vec![("path", json!(bad_path))]))
            .await
            .unwrap();
        assert!(
            res.is_error.unwrap_or(false),
            "git_status must reject '{}', got: {}",
            bad_path,
            result_text(&res)
        );

        // 5. git_log
        let res = server
            .call_tool("git_log", args_map(vec![("path", json!(bad_path))]))
            .await
            .unwrap();
        assert!(
            res.is_error.unwrap_or(false),
            "git_log must reject '{}', got: {}",
            bad_path,
            result_text(&res)
        );

        // 6. file_read
        let res = server
            .call_tool("file_read", args_map(vec![("path", json!(bad_path))]))
            .await
            .unwrap();
        assert!(
            res.is_error.unwrap_or(false),
            "file_read must reject '{}', got: {}",
            bad_path,
            result_text(&res)
        );
        assert!(
            !result_text(&res).contains("SECRET_OUTSIDE_CANARY_VALUE"),
            "file_read must not leak canary content for '{}'",
            bad_path
        );

        // 7. file_tree
        let res = server
            .call_tool(
                "file_tree",
                args_map(vec![("path", json!(bad_path)), ("depth", json!(2))]),
            )
            .await
            .unwrap();
        assert!(
            res.is_error.unwrap_or(false),
            "file_tree must reject '{}', got: {}",
            bad_path,
            result_text(&res)
        );
        let tree_err = result_text(&res);
        assert!(
            tree_err.contains("outside the workspace"),
            "file_tree error should indicate outside the workspace for '{}', got: {}",
            bad_path,
            tree_err
        );
        if !bad_path.contains("canary.txt") {
            assert!(
                !tree_err.contains("canary.txt"),
                "file_tree must not leak outside directory listing for '{}'",
                bad_path
            );
        }

        // 8. bm25_search
        let res = server
            .call_tool(
                "bm25_search",
                args_map(vec![
                    ("index_path", json!(bad_path)),
                    ("query", json!("canary")),
                ]),
            )
            .await
            .unwrap();
        assert!(
            res.is_error.unwrap_or(false),
            "bm25_search must reject '{}', got: {}",
            bad_path,
            result_text(&res)
        );

        // 9. search_index
        let res = server
            .call_tool(
                "search_index",
                args_map(vec![
                    ("index_path", json!(bad_path)),
                    ("doc_id", json!("doc-1")),
                    ("doc_path", json!("canary.txt")),
                    ("content", json!("inert")),
                    ("kind", json!("test")),
                ]),
            )
            .await
            .unwrap();
        assert!(
            res.is_error.unwrap_or(false),
            "search_index must reject '{}', got: {}",
            bad_path,
            result_text(&res)
        );

        // 10. search_stats
        let res = server
            .call_tool(
                "search_stats",
                args_map(vec![("index_path", json!(bad_path))]),
            )
            .await
            .unwrap();
        assert!(
            res.is_error.unwrap_or(false),
            "search_stats must reject '{}', got: {}",
            bad_path,
            result_text(&res)
        );

        // 11. gestalt_timeline_query
        let res = server
            .call_tool(
                "gestalt_timeline_query",
                args_map(vec![("db_path", json!(bad_path))]),
            )
            .await
            .unwrap();
        assert!(
            res.is_error.unwrap_or(false),
            "gestalt_timeline_query must reject '{}', got: {}",
            bad_path,
            result_text(&res)
        );
    }
}

#[tokio::test]
async fn nonexistent_index_and_db_paths_outside_workspace_do_not_create_files_or_dirs() {
    let _guard = ENV_LOCK.lock().unwrap();
    let server = test_server().await;

    let root = tempdir().expect("tempdir");
    let workspace = root.path().join("workspace");
    let outside = root.path().join("outside");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&outside).unwrap();

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&outside, workspace.join("out_link")).unwrap();
    }

    let _ws_env = EnvRestoreGuard::set("GESTALT_WORKSPACE_ROOT", workspace.to_str().unwrap());

    let tantivy_abs = outside.join("tantivy_abs_idx");
    let tantivy_rel = outside.join("tantivy_rel_idx");
    let tantivy_stats = outside.join("tantivy_stats_idx");
    let tantivy_bm25 = outside.join("tantivy_bm25_idx");
    let sqlite_abs = outside.join("escape.db");
    let sqlite_rel = outside.join("escape_rel.db");

    // search_index (absolute)
    let res = server
        .call_tool(
            "search_index",
            args_map(vec![
                ("index_path", json!(tantivy_abs.to_str().unwrap())),
                ("doc_id", json!("c1")),
                ("doc_path", json!("c.txt")),
                ("content", json!("hello")),
                ("kind", json!("test")),
            ]),
        )
        .await
        .unwrap();
    assert!(res.is_error.unwrap_or(false));
    assert!(
        !tantivy_abs.exists(),
        "search_index must not create outside dir"
    );

    // search_index (relative ../)
    let res = server
        .call_tool(
            "search_index",
            args_map(vec![
                ("index_path", json!("../outside/tantivy_rel_idx")),
                ("doc_id", json!("c1")),
                ("doc_path", json!("c.txt")),
                ("content", json!("hello")),
                ("kind", json!("test")),
            ]),
        )
        .await
        .unwrap();
    assert!(res.is_error.unwrap_or(false));
    assert!(
        !tantivy_rel.exists(),
        "search_index must not create outside dir via ../"
    );

    // search_stats (non-existent outside)
    let res = server
        .call_tool(
            "search_stats",
            args_map(vec![("index_path", json!(tantivy_stats.to_str().unwrap()))]),
        )
        .await
        .unwrap();
    assert!(res.is_error.unwrap_or(false));
    assert!(
        !tantivy_stats.exists(),
        "search_stats must not create outside dir"
    );

    // bm25_search (non-existent outside)
    let res = server
        .call_tool(
            "bm25_search",
            args_map(vec![
                ("index_path", json!(tantivy_bm25.to_str().unwrap())),
                ("query", json!("hello")),
            ]),
        )
        .await
        .unwrap();
    assert!(res.is_error.unwrap_or(false));
    assert!(
        !tantivy_bm25.exists(),
        "bm25_search must not create outside dir"
    );

    // gestalt_timeline_query (absolute & relative non-existent outside db)
    let res = server
        .call_tool(
            "gestalt_timeline_query",
            args_map(vec![("db_path", json!(sqlite_abs.to_str().unwrap()))]),
        )
        .await
        .unwrap();
    assert!(res.is_error.unwrap_or(false));
    assert!(
        !sqlite_abs.exists(),
        "gestalt_timeline_query must not create outside db"
    );

    let res = server
        .call_tool(
            "gestalt_timeline_query",
            args_map(vec![("db_path", json!("../outside/escape_rel.db"))]),
        )
        .await
        .unwrap();
    assert!(res.is_error.unwrap_or(false));
    assert!(
        !sqlite_rel.exists(),
        "gestalt_timeline_query must not create outside db via ../"
    );

    // Symlink-based creation outside workspace
    #[cfg(unix)]
    {
        let tantivy_link = outside.join("via_symlink_idx");
        let res = server
            .call_tool(
                "search_index",
                args_map(vec![
                    ("index_path", json!("out_link/via_symlink_idx")),
                    ("doc_id", json!("c1")),
                    ("doc_path", json!("c.txt")),
                    ("content", json!("hello")),
                    ("kind", json!("test")),
                ]),
            )
            .await
            .unwrap();
        assert!(res.is_error.unwrap_or(false));
        assert!(
            !tantivy_link.exists(),
            "search_index must not create outside dir through symlink"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn directory_walkers_do_not_follow_symlinks_outside_workspace() {
    let _guard = ENV_LOCK.lock().unwrap();
    let server = test_server().await;

    let root = tempdir().expect("tempdir");
    let workspace = root.path().join("workspace");
    let outside = root.path().join("outside");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&outside).unwrap();

    std::fs::write(workspace.join("inside.rs"), "fn main() {}").unwrap();
    std::fs::write(outside.join("secret_outside.py"), "print('secret')").unwrap();
    std::os::unix::fs::symlink(&outside, workspace.join("escape_dir")).unwrap();

    let _ws_env = EnvRestoreGuard::set("GESTALT_WORKSPACE_ROOT", workspace.to_str().unwrap());

    // file_tree on workspace root must not descend into escape_dir
    let tree_res = server
        .call_tool(
            "file_tree",
            args_map(vec![("path", json!(".")), ("depth", json!(3))]),
        )
        .await
        .unwrap();
    assert!(!tree_res.is_error.unwrap_or(true));
    let tree_txt = result_text(&tree_res);
    assert!(tree_txt.contains("inside.rs"));
    assert!(
        !tree_txt.contains("secret_outside.py"),
        "file_tree followed symlink outside workspace: {}",
        tree_txt
    );

    // analyze_project must not count files through symlink
    let analyze_res = server
        .call_tool("analyze_project", args_map(vec![("path", json!("."))]))
        .await
        .unwrap();
    assert!(!analyze_res.is_error.unwrap_or(true));
    let analyze_json: Value = serde_json::from_str(&result_text(&analyze_res)).unwrap();
    assert_eq!(analyze_json["total_files"].as_u64(), Some(1));
    assert!(analyze_json["languages"].get("Python").is_none());

    // gestalt_project_analyze must not count files through symlink
    let g_analyze_res = server
        .call_tool(
            "gestalt_project_analyze",
            args_map(vec![("path", json!("."))]),
        )
        .await
        .unwrap();
    assert!(!g_analyze_res.is_error.unwrap_or(true));
    let g_analyze_json: Value = serde_json::from_str(&result_text(&g_analyze_res)).unwrap();
    assert_eq!(g_analyze_json["total_files"].as_u64(), Some(1));
    assert!(g_analyze_json["languages"].get("Python").is_none());
}

#[tokio::test]
async fn valid_in_workspace_relative_and_absolute_calls_succeed() {
    let _guard = ENV_LOCK.lock().unwrap();
    let server = test_server().await;

    let root = tempdir().expect("tempdir");
    let workspace = root.path().join("workspace");
    std::fs::create_dir_all(workspace.join("src")).unwrap();
    let file_path = workspace.join("src/hello.rs");
    std::fs::write(
        &file_path,
        "pub fn greet() { println!(\"hello_workspace\"); }\n",
    )
    .unwrap();

    // Initialize a minimal git repo inside workspace for git_status / git_log
    let git_init = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&workspace)
        .status();
    let has_git = git_init.is_ok_and(|s| s.success());
    if has_git {
        let _ = std::process::Command::new("git")
            .args(["config", "user.email", "test@example.com"])
            .current_dir(&workspace)
            .status();
        let _ = std::process::Command::new("git")
            .args(["config", "user.name", "Test User"])
            .current_dir(&workspace)
            .status();
        let _ = std::process::Command::new("git")
            .args(["add", "."])
            .current_dir(&workspace)
            .status();
        let _ = std::process::Command::new("git")
            .args(["commit", "-q", "-m", "init"])
            .current_dir(&workspace)
            .status();
    }

    let _ws_env = EnvRestoreGuard::set("GESTALT_WORKSPACE_ROOT", workspace.to_str().unwrap());

    // file_read (relative + absolute)
    for p in ["src/hello.rs", file_path.to_str().unwrap()] {
        let res = server
            .call_tool("file_read", args_map(vec![("path", json!(p))]))
            .await
            .unwrap();
        assert!(!res.is_error.unwrap_or(true), "file_read failed for {}", p);
        assert!(result_text(&res).contains("hello_workspace"));
    }

    // file_tree (relative + absolute)
    for p in [".", workspace.to_str().unwrap()] {
        let res = server
            .call_tool(
                "file_tree",
                args_map(vec![("path", json!(p)), ("depth", json!(2))]),
            )
            .await
            .unwrap();
        assert!(!res.is_error.unwrap_or(true), "file_tree failed for {}", p);
        assert!(result_text(&res).contains("hello.rs"));
    }

    // analyze_project & gestalt_project_analyze
    for tool in ["analyze_project", "gestalt_project_analyze"] {
        let res = server
            .call_tool(tool, args_map(vec![("path", json!("."))]))
            .await
            .unwrap();
        assert!(!res.is_error.unwrap_or(true), "{} failed", tool);
    }

    // git_status & git_log
    if has_git {
        let res = server
            .call_tool("git_status", args_map(vec![("path", json!("."))]))
            .await
            .unwrap();
        assert!(!res.is_error.unwrap_or(true), "git_status failed");

        let res = server
            .call_tool("git_log", args_map(vec![("path", json!("."))]))
            .await
            .unwrap();
        assert!(!res.is_error.unwrap_or(true), "git_log failed");
        assert!(result_text(&res).contains("init"));
    }

    // search_index, search_stats, bm25_search inside workspace
    let res = server
        .call_tool(
            "search_index",
            args_map(vec![
                ("index_path", json!("idx")),
                ("doc_id", json!("doc-1")),
                ("doc_path", json!("src/hello.rs")),
                ("content", json!("hello_workspace rust function")),
                ("kind", json!("code")),
            ]),
        )
        .await
        .unwrap();
    assert!(!res.is_error.unwrap_or(true), "search_index failed");

    let res = server
        .call_tool("search_stats", args_map(vec![("index_path", json!("idx"))]))
        .await
        .unwrap();
    assert!(!res.is_error.unwrap_or(true), "search_stats failed");

    let res = server
        .call_tool(
            "bm25_search",
            args_map(vec![
                ("index_path", json!("idx")),
                ("query", json!("hello_workspace")),
            ]),
        )
        .await
        .unwrap();
    assert!(!res.is_error.unwrap_or(true), "bm25_search failed");
    assert!(result_text(&res).contains("doc-1"));

    // gestalt_timeline_query with :memory: and with in-workspace db file
    let res = server
        .call_tool(
            "gestalt_timeline_query",
            args_map(vec![("db_path", json!(":memory:"))]),
        )
        .await
        .unwrap();
    assert!(
        !res.is_error.unwrap_or(true),
        "gestalt_timeline_query :memory: failed"
    );

    let res = server
        .call_tool(
            "gestalt_timeline_query",
            args_map(vec![("db_path", json!("timeline.db"))]),
        )
        .await
        .unwrap();
    assert!(
        !res.is_error.unwrap_or(true),
        "gestalt_timeline_query in-workspace db failed"
    );
    assert!(workspace.join("timeline.db").exists());
}
