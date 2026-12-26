#![allow(unsafe_code)]
#![allow(clippy::await_holding_lock)]

use gestalt_mcp::tools;
use mcp_protocol_sdk::protocol::types::ContentBlock;
use mcp_protocol_sdk::server::McpServer;
use serde_json::json;
use std::sync::Mutex;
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
    let server = McpServer::new("test-search-server".into(), "1.0.0".into());
    tools::register_standard_tools(&server)
        .await
        .expect("standard tools should register");
    server
}

#[tokio::test]
async fn test_search_index_and_stats() {
    let _guard = ENV_LOCK.lock().unwrap();
    let server = test_server().await;
    let dir = tempdir().expect("failed to create temp dir");
    let _ws_env = EnvRestoreGuard::set("GESTALT_WORKSPACE_ROOT", dir.path().to_str().unwrap());
    let index_path = dir.path().to_string_lossy().to_string();

    // 1. Get stats initially (should be 0)
    let stats_args = Some(
        [("index_path".to_string(), json!(index_path))]
            .into_iter()
            .collect(),
    );
    let stats_result = server
        .call_tool("search_stats", stats_args.clone())
        .await
        .expect("search_stats should succeed");

    assert!(!stats_result.is_error.unwrap_or(false));
    if let ContentBlock::Text { text, .. } = &stats_result.content[0] {
        let stats: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(
            stats.get("document_count").and_then(|v| v.as_u64()),
            Some(0)
        );
    } else {
        panic!("Expected text block");
    }

    // 2. Index a document
    let index_args = Some(
        [
            ("index_path".to_string(), json!(index_path)),
            ("doc_id".to_string(), json!("doc_abc")),
            ("doc_path".to_string(), json!("src/main.rs")),
            (
                "content".to_string(),
                json!("The quick brown fox jumps over the lazy dog"),
            ),
            ("kind".to_string(), json!("code")),
        ]
        .into_iter()
        .collect(),
    );

    let index_result = server
        .call_tool("search_index", index_args)
        .await
        .expect("search_index should succeed");

    assert!(!index_result.is_error.unwrap_or(false));
    if let ContentBlock::Text { text, .. } = &index_result.content[0] {
        assert!(text.contains("indexed successfully"));
    } else {
        panic!("Expected text block");
    }

    // 3. Verify stats updated to 1
    let stats_result2 = server
        .call_tool("search_stats", stats_args)
        .await
        .expect("search_stats should succeed");

    assert!(!stats_result2.is_error.unwrap_or(false));
    if let ContentBlock::Text { text, .. } = &stats_result2.content[0] {
        let stats: serde_json::Value = serde_json::from_str(text).unwrap();
        assert_eq!(
            stats.get("document_count").and_then(|v| v.as_u64()),
            Some(1)
        );
    } else {
        panic!("Expected text block");
    }
}

#[tokio::test]
async fn test_bm25_search_tool() {
    let _guard = ENV_LOCK.lock().unwrap();
    let server = test_server().await;
    let dir = tempdir().expect("failed to create temp dir");
    let _ws_env = EnvRestoreGuard::set("GESTALT_WORKSPACE_ROOT", dir.path().to_str().unwrap());
    let index_path = dir.path().to_string_lossy().to_string();

    // Index a document
    let index_args = Some(
        [
            ("index_path".to_string(), json!(index_path)),
            ("doc_id".to_string(), json!("doc_rust")),
            ("doc_path".to_string(), json!("lib.rs")),
            (
                "content".to_string(),
                json!("Rust is a beautiful multi-paradigm systems programming language."),
            ),
            ("kind".to_string(), json!("code")),
        ]
        .into_iter()
        .collect(),
    );

    let index_result = server
        .call_tool("search_index", index_args)
        .await
        .expect("search_index should succeed");
    assert!(!index_result.is_error.unwrap_or(false));

    // Perform BM25 search
    let search_args = Some(
        [
            ("index_path".to_string(), json!(index_path)),
            ("query".to_string(), json!("Rust programming")),
            ("limit".to_string(), json!(5)),
        ]
        .into_iter()
        .collect(),
    );

    let search_result = server
        .call_tool("bm25_search", search_args)
        .await
        .expect("bm25_search should succeed");

    assert!(!search_result.is_error.unwrap_or(false));
    if let ContentBlock::Text { text, .. } = &search_result.content[0] {
        let results: serde_json::Value = serde_json::from_str(text).unwrap();
        let arr = results.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0].get("id").and_then(|v| v.as_str()), Some("doc_rust"));
        assert_eq!(arr[0].get("path").and_then(|v| v.as_str()), Some("lib.rs"));
        assert!(arr[0].get("score").and_then(|v| v.as_f64()).unwrap() > 0.0);
    } else {
        panic!("Expected text block");
    }
}

#[tokio::test]
async fn test_search_code_leading_dash_pattern_and_path_not_interpreted_as_flags() {
    if std::process::Command::new("rg")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("Skipping live ripgrep integration assertions: `rg` is not installed in PATH");
        return;
    }

    let _guard = ENV_LOCK.lock().unwrap();
    let server = test_server().await;
    let workspace = tempdir().expect("failed to create workspace dir");
    std::fs::write(
        workspace.path().join("sample.txt"),
        "inert_rg_marker_value\nnormal_line\n",
    )
    .unwrap();

    let _ws_env =
        EnvRestoreGuard::set("GESTALT_WORKSPACE_ROOT", workspace.path().to_str().unwrap());

    // 1. Leading-dash pattern `-i` with uppercase path must NOT be parsed as `rg -i INERT_RG_MARKER_VALUE`
    let args = Some(
        [
            ("pattern".to_string(), json!("-i")),
            ("path".to_string(), json!("INERT_RG_MARKER_VALUE")),
        ]
        .into_iter()
        .collect(),
    );
    let result = server
        .call_tool("search_code", args)
        .await
        .expect("search_code call should return tool result");

    if !result.is_error.unwrap_or(false) {
        if let ContentBlock::Text { text, .. } = &result.content[0] {
            let parsed: serde_json::Value = serde_json::from_str(text).unwrap();
            let arr = parsed.as_array().unwrap();
            assert!(
                arr.is_empty(),
                "Expected no match on lowercase file when pattern is '-i', got: {}",
                text
            );
        } else {
            panic!("Expected text block");
        }
    }

    // 2. Leading-dash path must not be parsed as an rg flag
    let args = Some(
        [
            ("pattern".to_string(), json!("normal_line")),
            ("path".to_string(), json!("--files")),
        ]
        .into_iter()
        .collect(),
    );
    let result = server
        .call_tool("search_code", args)
        .await
        .expect("search_code call should return tool result");

    if !result.is_error.unwrap_or(false) {
        if let ContentBlock::Text { text, .. } = &result.content[0] {
            let parsed: serde_json::Value = serde_json::from_str(text).unwrap();
            let arr = parsed.as_array().unwrap();
            assert!(
                arr.is_empty(),
                "Expected empty results for nonexistent '--files' path, got: {}",
                text
            );
        } else {
            panic!("Expected text block");
        }
    }

    // 3. Legitimate workspace-scoped search still finds matches (including with valid alphanumeric extensions)
    let args = Some(
        [
            ("pattern".to_string(), json!("normal_line")),
            ("path".to_string(), json!(".")),
            ("extensions".to_string(), json!("txt")),
        ]
        .into_iter()
        .collect(),
    );
    let result = server
        .call_tool("search_code", args)
        .await
        .expect("search_code call should succeed");
    assert!(!result.is_error.unwrap_or(true));
    if let ContentBlock::Text { text, .. } = &result.content[0] {
        let parsed: serde_json::Value = serde_json::from_str(text).unwrap();
        let arr = parsed.as_array().unwrap();
        assert_eq!(arr.len(), 1, "Expected 1 match, got: {}", text);
    } else {
        panic!("Expected text block");
    }
}

#[tokio::test]
async fn test_search_code_workspace_confinement_and_extension_validation() {
    let _guard = ENV_LOCK.lock().unwrap();
    let server = test_server().await;
    let workspace = tempdir().expect("failed to create workspace dir");
    let outside = tempdir().expect("failed to create outside dir");
    let canary_file = outside.path().join("canary.txt");
    std::fs::write(&canary_file, "OUTSIDE_SEARCH_CANARY").unwrap();

    let _ws_env =
        EnvRestoreGuard::set("GESTALT_WORKSPACE_ROOT", workspace.path().to_str().unwrap());

    // 1. Absolute path outside workspace rejected
    let args = Some(
        [
            ("pattern".to_string(), json!("OUTSIDE_SEARCH_CANARY")),
            (
                "path".to_string(),
                json!(outside.path().to_string_lossy().to_string()),
            ),
        ]
        .into_iter()
        .collect(),
    );
    let result = server.call_tool("search_code", args).await.unwrap();
    assert!(
        result.is_error.unwrap_or(false),
        "Expected outside absolute path to be rejected"
    );

    // 2. Relative traversal outside workspace rejected
    let args = Some(
        [
            ("pattern".to_string(), json!("root")),
            ("path".to_string(), json!("../../etc")),
        ]
        .into_iter()
        .collect(),
    );
    let result = server.call_tool("search_code", args).await.unwrap();
    assert!(
        result.is_error.unwrap_or(false),
        "Expected relative traversal path to be rejected"
    );

    // 3. Symlink escaping workspace rejected
    #[cfg(unix)]
    {
        let link_path = workspace.path().join("outside_link");
        std::os::unix::fs::symlink(outside.path(), &link_path).unwrap();

        let args = Some(
            [
                ("pattern".to_string(), json!("OUTSIDE_SEARCH_CANARY")),
                ("path".to_string(), json!("outside_link")),
            ]
            .into_iter()
            .collect(),
        );
        let result = server.call_tool("search_code", args).await.unwrap();
        assert!(
            result.is_error.unwrap_or(false),
            "Expected symlink escaping workspace to be rejected"
        );
    }

    // 4. Non-alphanumeric extensions rejected
    for bad_ext in &["rs;sh", "*.rs", "--pre=sh", "rs/txt", "rs:*.py"] {
        let args = Some(
            [
                ("pattern".to_string(), json!("test")),
                ("path".to_string(), json!(".")),
                ("extensions".to_string(), json!(bad_ext)),
            ]
            .into_iter()
            .collect(),
        );
        let result = server.call_tool("search_code", args).await.unwrap();
        assert!(
            result.is_error.unwrap_or(false),
            "Expected invalid extension '{}' to be rejected",
            bad_ext
        );
    }
}
