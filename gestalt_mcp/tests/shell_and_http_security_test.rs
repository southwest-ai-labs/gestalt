#![allow(unsafe_code)]
#![allow(clippy::await_holding_lock)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use gestalt_mcp::http::{
    build_http_router, is_allowed_origin, is_loopback_bind, validate_bind_and_token, McpHttpConfig,
};
use gestalt_mcp::tools::{register_standard_tools, ShellExecuteHandler};
use mcp_protocol_sdk::core::tool::ToolHandler;
use mcp_protocol_sdk::protocol::types::{CallToolResult, ContentBlock};
use mcp_protocol_sdk::server::McpServer;
use serde_json::{json, Value};
use tokio::sync::Mutex as AsyncMutex;
use tower::ServiceExt;

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn result_text(result: &CallToolResult) -> String {
    match result.content.first() {
        Some(ContentBlock::Text { text, .. }) => text.clone(),
        _ => String::new(),
    }
}

async fn test_mcp_server() -> Arc<AsyncMutex<McpServer>> {
    let server = McpServer::new("test-gestalt-mcp".to_string(), "1.0.0".to_string());
    register_standard_tools(&server)
        .await
        .expect("standard tools should register");
    Arc::new(AsyncMutex::new(server))
}

fn shell_execute_rpc_body(command: &str) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "shell_execute",
            "arguments": {
                "command": command
            }
        }
    })
    .to_string()
}

// ============================================================================
// ShellExecuteHandler security tests
// ============================================================================

#[tokio::test]
async fn shell_execute_rejects_shell_metacharacters_and_creates_no_canary() {
    let _guard = ENV_LOCK.lock().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let canary = dir.path().join("canary.txt");

    // SAFETY: guarded by ENV_LOCK across tests in this integration binary.
    unsafe {
        std::env::set_var("GESTALT_ALLOWED_COMMANDS", "echo");
        std::env::set_var("GESTALT_WORKSPACE_ROOT", dir.path());
    }

    let handler = ShellExecuteHandler;
    let payloads = [
        "printf 'GESTALT_MARKER_CHECK\\n' > canary.txt && echo GESTALT_MARKER_CHECK",
        "echo hello > canary.txt",
        "echo hello; touch canary.txt",
        "echo hello | cat",
        "echo hello && echo world",
        "echo $(id)",
        "echo `id`",
        "echo hello\ntouch canary.txt",
        "echo hello\rtouch canary.txt",
        "cat < /etc/passwd",
    ];

    for payload in payloads {
        let mut args = HashMap::new();
        args.insert("command".to_string(), json!(payload));
        let res = handler.call(args).await.unwrap();
        assert!(
            res.is_error.unwrap_or(false),
            "Expected payload {:?} to be rejected",
            payload
        );
    }

    assert!(
        !canary.exists(),
        "Canary file must not be created by shell metacharacter payloads"
    );

    // SAFETY: still guarded by ENV_LOCK.
    unsafe {
        std::env::remove_var("GESTALT_ALLOWED_COMMANDS");
        std::env::remove_var("GESTALT_WORKSPACE_ROOT");
    }
}

#[tokio::test]
async fn shell_execute_rejects_disallowed_commands() {
    let _guard = ENV_LOCK.lock().unwrap();
    // SAFETY: guarded by ENV_LOCK.
    unsafe {
        std::env::set_var("GESTALT_ALLOWED_COMMANDS", "echo");
    }

    let handler = ShellExecuteHandler;
    for cmd in [
        "sh -c echo",
        "bash -c echo",
        "printf hello",
        "rm -rf /tmp/nonexistent",
        "curl https://example.com",
        "/bin/sh",
    ] {
        let mut args = HashMap::new();
        args.insert("command".to_string(), json!(cmd));
        let res = handler.call(args).await.unwrap();
        assert!(
            res.is_error.unwrap_or(false),
            "Expected non-allowlisted command {:?} to be rejected",
            cmd
        );
        let text = result_text(&res);
        assert!(
            text.contains("not in the allowed commands list"),
            "Unexpected error message for {:?}: {}",
            cmd,
            text
        );
    }

    // SAFETY: still guarded by ENV_LOCK.
    unsafe {
        std::env::remove_var("GESTALT_ALLOWED_COMMANDS");
    }
}

#[tokio::test]
async fn shell_execute_confines_cwd_to_workspace_root() {
    let _guard = ENV_LOCK.lock().unwrap();
    let dir = tempfile::tempdir().unwrap();
    // SAFETY: guarded by ENV_LOCK.
    unsafe {
        std::env::set_var("GESTALT_ALLOWED_COMMANDS", "echo");
        std::env::set_var("GESTALT_WORKSPACE_ROOT", dir.path());
    }

    let handler = ShellExecuteHandler;
    let mut args = HashMap::new();
    args.insert("command".to_string(), json!("echo hello"));
    args.insert("cwd".to_string(), json!("../../.."));
    let res = handler.call(args).await.unwrap();
    assert!(res.is_error.unwrap_or(false));
    let text = result_text(&res);
    assert!(
        text.contains("outside workspace root") || text.contains("Path traversal"),
        "Unexpected cwd traversal error: {}",
        text
    );

    // SAFETY: still guarded by ENV_LOCK.
    unsafe {
        std::env::remove_var("GESTALT_ALLOWED_COMMANDS");
        std::env::remove_var("GESTALT_WORKSPACE_ROOT");
    }
}

/// An allowlisted program must not become an execution or read channel through its flags.
#[tokio::test]
async fn shell_execute_rejects_unsafe_arguments_of_allowlisted_programs() {
    let _guard = ENV_LOCK.lock().unwrap();
    let dir = tempfile::tempdir().unwrap();
    // SAFETY: guarded by ENV_LOCK.
    unsafe {
        std::env::set_var("GESTALT_ALLOWED_COMMANDS", "git,cat");
        std::env::set_var("GESTALT_WORKSPACE_ROOT", dir.path());
    }

    let mut accepted = Vec::new();
    for cmd in [
        "git -c user.name=INERT_MARKER config --get user.name",
        "git config core.fsmonitor 'touch canary_fsmonitor_marker'",
        "git config -- core.pager 'echo marker'",
        "git rebase --exec 'touch pwn' HEAD",
        "git bisect run sh",
        "git difftool -x evil",
        "git submodule foreach 'touch pwn'",
        "cat ../outside.txt",
        "cat /etc/hostname",
    ] {
        let args = HashMap::from([("command".to_string(), json!(cmd))]);
        let res = ShellExecuteHandler.call(args).await.unwrap();
        let text = result_text(&res);
        // `cat` also fails on a missing file: only a validation message counts.
        if !res.is_error.unwrap_or(false)
            || (!text.contains("outside the workspace")
                && !text.contains("-c")
                && !text.contains("not allowed"))
        {
            accepted.push((cmd, text));
        }
    }

    // SAFETY: still guarded by ENV_LOCK.
    unsafe {
        std::env::remove_var("GESTALT_ALLOWED_COMMANDS");
        std::env::remove_var("GESTALT_WORKSPACE_ROOT");
    }
    assert!(accepted.is_empty(), "not rejected: {accepted:?}");
}

#[tokio::test]
async fn shell_execute_allows_safe_allowlisted_command() {
    let _guard = ENV_LOCK.lock().unwrap();
    let dir = tempfile::tempdir().unwrap();
    // SAFETY: guarded by ENV_LOCK.
    unsafe {
        std::env::set_var("GESTALT_ALLOWED_COMMANDS", "echo");
        std::env::set_var("GESTALT_WORKSPACE_ROOT", dir.path());
    }

    let handler = ShellExecuteHandler;
    let mut args = HashMap::new();
    args.insert("command".to_string(), json!("echo hello-safe-mcp"));
    let res = handler.call(args).await.unwrap();
    assert!(!res.is_error.unwrap_or(true));
    assert!(result_text(&res).contains("hello-safe-mcp"));

    // SAFETY: still guarded by ENV_LOCK.
    unsafe {
        std::env::remove_var("GESTALT_ALLOWED_COMMANDS");
        std::env::remove_var("GESTALT_WORKSPACE_ROOT");
    }
}

// ============================================================================
// Bind host, token, and Origin validation unit tests
// ============================================================================

#[test]
fn bind_host_and_token_validation_fails_closed_for_non_loopback() {
    assert!(is_loopback_bind("127.0.0.1:3000"));
    assert!(is_loopback_bind("[::1]:3000"));
    assert!(is_loopback_bind("localhost:3000"));
    assert!(!is_loopback_bind("0.0.0.0:8080"));
    assert!(!is_loopback_bind("[::]:8080"));
    assert!(!is_loopback_bind("192.168.1.10:8080"));

    // Loopback startup succeeds even without token (requests still require auth)
    assert!(validate_bind_and_token("127.0.0.1:3000", None).is_ok());

    // Non-loopback requires >= 32-character token
    assert!(validate_bind_and_token("0.0.0.0:8080", None).is_err());
    assert!(validate_bind_and_token("0.0.0.0:8080", Some("short-token")).is_err());
    assert!(
        validate_bind_and_token("0.0.0.0:8080", Some("0123456789abcdef0123456789abcdef")).is_ok()
    );
}

#[test]
fn origin_validation_blocks_untrusted_and_spoofed_origins() {
    // Default loopback origins
    assert!(is_allowed_origin("http://localhost", None));
    assert!(is_allowed_origin("http://localhost:3000", None));
    assert!(is_allowed_origin("https://127.0.0.1:8443", None));
    assert!(is_allowed_origin("http://[::1]:3000", None));

    // Untrusted / spoofed origins
    assert!(!is_allowed_origin("https://untrusted.example", None));
    assert!(!is_allowed_origin("null", None));
    assert!(!is_allowed_origin("*", None));
    assert!(!is_allowed_origin("http://localhost.evil.com", None));
    assert!(!is_allowed_origin("http://127.0.0.1@evil.com", None));
    assert!(!is_allowed_origin("http://localhost:3000/path", None));
    assert!(!is_allowed_origin("ftp://localhost:3000", None));

    // Explicit allowlist
    let custom = vec!["https://trusted.example".to_string()];
    assert!(is_allowed_origin("https://trusted.example", Some(&custom)));
    assert!(!is_allowed_origin("http://localhost:3000", Some(&custom)));
    assert!(!is_allowed_origin(
        "https://untrusted.example",
        Some(&custom)
    ));
}

// ============================================================================
// HTTP router auth + Origin integration tests
// ============================================================================

#[tokio::test]
async fn http_mcp_rejects_unauthenticated_requests_when_token_unset() {
    let server = test_mcp_server().await;
    let app = build_http_router(
        server,
        McpHttpConfig {
            auth_token: None,
            allowed_origins: None,
        },
    );

    let req = Request::builder()
        .method(Method::POST)
        .uri("/mcp")
        .header("content-type", "application/json")
        .body(Body::from(shell_execute_rpc_body("echo hello")))
        .unwrap();

    let resp = app.oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert!(resp.headers().get("access-control-allow-origin").is_none());
}

#[tokio::test]
async fn http_mcp_rejects_missing_or_wrong_bearer_token() {
    let server = test_mcp_server().await;
    let app = build_http_router(
        server,
        McpHttpConfig {
            auth_token: Some("super-secret-token-for-testing-123456".to_string()),
            allowed_origins: None,
        },
    );

    // Missing Authorization header
    let req_missing = Request::builder()
        .method(Method::POST)
        .uri("/mcp")
        .header("content-type", "application/json")
        .body(Body::from(shell_execute_rpc_body("echo hello")))
        .unwrap();
    let resp_missing = app.clone().oneshot(req_missing).await.unwrap();
    assert_eq!(resp_missing.status(), StatusCode::UNAUTHORIZED);

    // Wrong Bearer token
    let req_wrong = Request::builder()
        .method(Method::POST)
        .uri("/mcp")
        .header("content-type", "application/json")
        .header("authorization", "Bearer wrong-token")
        .body(Body::from(shell_execute_rpc_body("echo hello")))
        .unwrap();
    let resp_wrong = app.oneshot(req_wrong).await.unwrap();
    assert_eq!(resp_wrong.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn http_mcp_rejects_untrusted_cross_origin_requests() {
    let server = test_mcp_server().await;
    let token = "super-secret-token-for-testing-123456";
    let app = build_http_router(
        server,
        McpHttpConfig {
            auth_token: Some(token.to_string()),
            allowed_origins: None,
        },
    );

    // Untrusted Origin even with a valid Bearer token -> 403 Forbidden
    let req = Request::builder()
        .method(Method::POST)
        .uri("/mcp")
        .header("content-type", "application/json")
        .header("origin", "https://untrusted.example")
        .header("authorization", format!("Bearer {}", token))
        .body(Body::from(shell_execute_rpc_body(
            "printf 'GESTALT_MARKER_CHECK\\n' > canary.txt && echo GESTALT_MARKER_CHECK",
        )))
        .unwrap();

    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert!(resp.headers().get("access-control-allow-origin").is_none());

    // Preflight OPTIONS with untrusted Origin -> 403 Forbidden
    let preflight = Request::builder()
        .method(Method::OPTIONS)
        .uri("/mcp")
        .header("origin", "https://untrusted.example")
        .body(Body::empty())
        .unwrap();
    let preflight_resp = app.oneshot(preflight).await.unwrap();
    assert_eq!(preflight_resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn http_mcp_allows_authenticated_allowlisted_call_and_blocks_shell_injection() {
    let _guard = ENV_LOCK.lock().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let canary = dir.path().join("canary.txt");

    // SAFETY: guarded by ENV_LOCK.
    unsafe {
        std::env::set_var("GESTALT_ALLOWED_COMMANDS", "echo");
        std::env::set_var("GESTALT_WORKSPACE_ROOT", dir.path());
    }

    let server = test_mcp_server().await;
    let token = "super-secret-token-for-testing-123456";
    let app = build_http_router(
        server,
        McpHttpConfig {
            auth_token: Some(token.to_string()),
            allowed_origins: None,
        },
    );

    // 1. Authenticated allowlisted command succeeds
    let req_ok = Request::builder()
        .method(Method::POST)
        .uri("/mcp")
        .header("content-type", "application/json")
        .header("origin", "http://localhost:3000")
        .header("authorization", format!("Bearer {}", token))
        .body(Body::from(shell_execute_rpc_body("echo hello-http-mcp")))
        .unwrap();
    let resp_ok = app.clone().oneshot(req_ok).await.unwrap();
    assert_eq!(resp_ok.status(), StatusCode::OK);
    assert_eq!(
        resp_ok
            .headers()
            .get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("http://localhost:3000")
    );
    let body_bytes = axum::body::to_bytes(resp_ok.into_body(), usize::MAX)
        .await
        .unwrap();
    let json_resp: Value = serde_json::from_slice(&body_bytes).unwrap();
    assert_eq!(json_resp["result"]["isError"], json!(false));
    assert!(json_resp["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or("")
        .contains("hello-http-mcp"));

    // 2. Authenticated shell injection payload returns isError: true and creates no canary file
    let req_inject = Request::builder()
        .method(Method::POST)
        .uri("/mcp")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {}", token))
        .body(Body::from(shell_execute_rpc_body(
            "printf 'GESTALT_MARKER_CHECK\\n' > canary.txt && echo GESTALT_MARKER_CHECK",
        )))
        .unwrap();
    let resp_inject = app.clone().oneshot(req_inject).await.unwrap();
    assert_eq!(resp_inject.status(), StatusCode::OK);
    let inject_bytes = axum::body::to_bytes(resp_inject.into_body(), usize::MAX)
        .await
        .unwrap();
    let inject_json: Value = serde_json::from_slice(&inject_bytes).unwrap();
    assert_eq!(inject_json["result"]["isError"], json!(true));
    assert!(!canary.exists(), "Canary file must not be created");

    // 3. /health remains accessible without auth
    let req_health = Request::builder()
        .method(Method::GET)
        .uri("/health")
        .body(Body::empty())
        .unwrap();
    let resp_health = app.oneshot(req_health).await.unwrap();
    assert_eq!(resp_health.status(), StatusCode::OK);

    // SAFETY: still guarded by ENV_LOCK.
    unsafe {
        std::env::remove_var("GESTALT_ALLOWED_COMMANDS");
        std::env::remove_var("GESTALT_WORKSPACE_ROOT");
    }
}
