#![allow(unsafe_code)]

use std::process::Command;

#[test]
fn test_help_command() {
    let bin_path = env!("CARGO_BIN_EXE_gestalt_cli");
    let output = Command::new(bin_path)
        .arg("--help")
        .output()
        .expect("Failed to execute command");

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Gestalt Zero-MCP CLI"));
    assert!(!stdout.contains("OpenClaw ↔ Gestalt Bridge CLI"));

    // Active v1.0 commands remain visible with clear thinking vs insights distinction
    for cmd in ["run", "bus", "thinking", "insights", "doctor", "decide"] {
        assert!(
            stdout.contains(&format!("  {cmd}")),
            "expected '{cmd}' in help output:\n{stdout}"
        );
    }
    assert!(stdout.contains("Xavier memory"));
    assert!(stdout.contains(".gestalt/pending-insights.json"));

    // Legacy bridge and file utility commands are hidden from top-level help
    for hidden in [
        "  serve ",
        "  tools ",
        "  exec ",
        "  task-create ",
        "  task-list ",
        "  task-status ",
        "  analyze ",
        "  search ",
        "  git ",
        "  read ",
        "  tree ",
        "  sys-info",
        "  repl",
    ] {
        assert!(
            !stdout.contains(hidden),
            "expected legacy command '{hidden}' to be hidden from top-level help:\n{stdout}"
        );
    }
}

#[test]
fn test_run_help_uses_agents_and_documents_json_flag() {
    let bin_path = env!("CARGO_BIN_EXE_gestalt_cli");
    let output = Command::new(bin_path)
        .args(["run", "--help"])
        .output()
        .expect("Failed to execute command");

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("--agents \"python agent.py\""));
    assert!(!stdout.contains("--agent \"python agent.py\""));
    assert!(stdout.contains("--json"));
}

#[test]
fn test_hidden_legacy_command_remains_callable_with_deprecation_warning() {
    let bin_path = env!("CARGO_BIN_EXE_gestalt_cli");
    let tmp = tempfile::tempdir().unwrap();
    let db_path = tmp.path().join("legacy_tasks.json");

    let output = Command::new(bin_path)
        .args(["task-list", "--db", db_path.to_str().unwrap()])
        .output()
        .expect("Failed to execute hidden legacy command");

    assert!(
        output.status.success(),
        "hidden legacy command should remain callable; stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stdout.contains("Tasks (0):"));
    assert!(stderr.contains("Deprecated: 'gestalt task-list'"));
}

#[test]
fn test_status_offline() {
    let output = Command::new("cargo")
        .args([
            "run",
            "-p",
            "gestalt_cli",
            "--",
            "status",
            "--url",
            "http://127.0.0.1:65535",
        ])
        .output()
        .expect("Failed to execute command");

    // Should fail because nothing is listening on that port
    assert!(!output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{}{}", stdout, stderr);

    // Check for some indicators of failure.
    // Since we're using tracing, it might look different than a simple println.
    // But we know it should return an error.
    assert!(!combined.is_empty());
}

#[test]
fn test_version_flag() {
    let bin_path = env!("CARGO_BIN_EXE_gestalt_cli");
    let output = Command::new(bin_path)
        .arg("--version")
        .output()
        .expect("Failed to execute command");

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let expected = format!("gestalt {}", env!("CARGO_PKG_VERSION"));
    assert!(stdout.contains(&expected));
}

#[test]
fn test_doctor_command() {
    let bin_path = env!("CARGO_BIN_EXE_gestalt_cli");
    let output = Command::new(bin_path)
        .env("GESTALT_BUS_URL", "http://127.0.0.1:19876")
        .env("XAVIER_URL", "http://127.0.0.1:19877")
        .arg("doctor")
        .output()
        .expect("Failed to execute command");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{}{}", stdout, stderr);

    assert!(combined.contains("Running Gestalt Doctor Environment Check"));
    assert!(combined.contains("Xavier reachability"));
    assert!(combined.contains("StateDb open"));
    assert!(combined.contains("Agent registry parse"));
    assert!(combined.contains("Bus serve reachability"));
    assert!(combined.contains("http://127.0.0.1:19876"));
    assert!(combined.contains("Hint:"));
    assert!(combined.contains("Verdict:"));
}

#[tokio::test]
async fn test_decide_and_insights_approve_handle_401_and_bearer_token() {
    use axum::{
        http::{HeaderMap, StatusCode},
        routing::post,
        Router,
    };

    let token = "gestalt-cli-integration-test-token-32-chars";
    let app = Router::new().route(
        "/api/event",
        post(move |headers: HeaderMap| async move {
            let auth = headers
                .get(axum::http::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok());
            if auth == Some(&format!("Bearer {token}")) {
                StatusCode::OK
            } else {
                StatusCode::UNAUTHORIZED
            }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let cli_bin = env!("CARGO_BIN_EXE_gestalt_cli");
    let bus_url = format!("http://{addr}");
    let tmp = tempfile::tempdir().unwrap();

    // 1. `gestalt decide` without token -> fail-open, auth-specific hint (NOT unreachable)
    let decide_unauth = tokio::process::Command::new(cli_bin)
        .current_dir(tmp.path())
        .env_remove("GESTALT_BUS_TOKEN")
        .env_remove("GESTALT_API_TOKEN")
        .args([
            "decide",
            "--title",
            "Use bearer auth",
            "--decision",
            "Send token header",
            "--bus-url",
            &bus_url,
        ])
        .output()
        .await
        .expect("Failed to execute decide");
    assert!(decide_unauth.status.success());
    let stdout = String::from_utf8_lossy(&decide_unauth.stdout);
    assert!(stdout.contains("authentication failed"));
    assert!(stdout.contains("HTTP 401"));
    assert!(stdout.contains("GESTALT_BUS_TOKEN"));
    assert!(!stdout.contains("unreachable"));

    // 2. `gestalt decide` with valid GESTALT_BUS_TOKEN -> ok
    let decide_auth = tokio::process::Command::new(cli_bin)
        .current_dir(tmp.path())
        .env("GESTALT_BUS_TOKEN", token)
        .env_remove("GESTALT_API_TOKEN")
        .args([
            "decide",
            "--title",
            "Use bearer auth",
            "--decision",
            "Send token header",
            "--bus-url",
            &bus_url,
        ])
        .output()
        .await
        .expect("Failed to execute decide with token");
    assert!(decide_auth.status.success());
    let stdout = String::from_utf8_lossy(&decide_auth.stdout);
    assert!(stdout.contains("→ bus ok"), "stdout was: {stdout}");

    // 3. `gestalt insights approve` without token -> fail-open, keeps approved locally, auth hint
    let mut q = gestalt_router::xavier_cognitive::InsightApprovalQueue::default();
    let id1 = q.enqueue("proj", "pattern", "insight one");
    let id2 = q.enqueue("proj", "pattern", "insight two");
    let insights_file = tmp.path().join(".gestalt").join("pending-insights.json");
    q.save(&insights_file).unwrap();

    let approve_unauth = tokio::process::Command::new(cli_bin)
        .current_dir(tmp.path())
        .env_remove("GESTALT_BUS_TOKEN")
        .env_remove("GESTALT_API_TOKEN")
        .args(["insights", "approve", &id1, "--bus-url", &bus_url])
        .output()
        .await
        .expect("Failed to execute insights approve");
    assert!(approve_unauth.status.success());
    let stdout = String::from_utf8_lossy(&approve_unauth.stdout);
    assert!(stdout.contains("authentication failed"));
    assert!(stdout.contains("HTTP 401"));
    assert!(stdout.contains("kept approved locally"));
    assert!(!stdout.contains("unreachable"));
    assert!(!stdout.contains(token));

    // 4. `gestalt insights approve` with valid token -> promoted to bus: ok
    let approve_auth = tokio::process::Command::new(cli_bin)
        .current_dir(tmp.path())
        .env("GESTALT_BUS_TOKEN", token)
        .env_remove("GESTALT_API_TOKEN")
        .args(["insights", "approve", &id2, "--bus-url", &bus_url])
        .output()
        .await
        .expect("Failed to execute insights approve with token");
    assert!(approve_auth.status.success());
    let stdout = String::from_utf8_lossy(&approve_auth.stdout);
    assert!(
        stdout.contains("promoted to bus: ok"),
        "stdout was: {stdout}"
    );
}

#[tokio::test]
async fn test_thinking_list_and_approve_with_stub_xavier() {
    use axum::{
        routing::{get, post},
        Json, Router,
    };

    let app = Router::new()
        .route(
            "/health",
            get(|| async { Json(serde_json::json!({"status": "ok"})) }),
        )
        .route(
            "/v1/memories/search",
            post(|Json(_body): Json<serde_json::Value>| async move {
                Json(serde_json::json!({
                    "count": 1,
                    "results": [
                        {
                            "id": "insight-123",
                            "path": "gestalt/thinking/2026-08-05",
                            "content": "This is a synthesized pattern of 5 execution runs.",
                            "snippet": "This is a synthesized pattern",
                            "score": 0.95,
                            "metadata": {
                                "kind": "insight"
                            }
                        }
                    ]
                }))
            }),
        )
        .route(
            "/v1/memories",
            post(|Json(_body): Json<serde_json::Value>| async move {
                Json(serde_json::json!({
                    "id": "decision-456",
                    "status": "ok"
                }))
            }),
        );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let cli_bin = env!("CARGO_BIN_EXE_gestalt_cli");

    // 1. Test 'thinking list'
    let output_list = tokio::process::Command::new(cli_bin)
        .envs([
            ("XAVIER_URL", format!("http://{}", addr)),
            ("XAVIER_TOKEN", "test-token".to_string()),
        ])
        .args(["thinking", "list", "--recent", "--limit", "3"])
        .output()
        .await
        .expect("Failed to execute command");

    let stdout_list = String::from_utf8_lossy(&output_list.stdout);
    let stderr_list = String::from_utf8_lossy(&output_list.stderr);
    assert!(
        output_list.status.success(),
        "Command failed with status: {:?}\nstdout: {}\nstderr: {}",
        output_list.status,
        stdout_list,
        stderr_list
    );
    assert!(stdout_list.contains("insight-123"));
    assert!(stdout_list.contains("2026-08-05"));
    assert!(stdout_list.contains("This is a synthesized pattern"));

    // 2. Test 'thinking approve --dry-run'
    let output_approve_dry = tokio::process::Command::new(cli_bin)
        .envs([
            ("XAVIER_URL", format!("http://{}", addr)),
            ("XAVIER_TOKEN", "test-token".to_string()),
        ])
        .args(["thinking", "approve", "--id", "insight-123", "--dry-run"])
        .output()
        .await
        .expect("Failed to execute command");

    assert!(output_approve_dry.status.success());
    let stdout_approve_dry = String::from_utf8_lossy(&output_approve_dry.stdout);
    assert!(stdout_approve_dry.contains("[dry-run]"));
    assert!(stdout_approve_dry.contains("insight-123"));
    assert!(stdout_approve_dry.contains("gestalt/decisions/2026-08-05"));

    // 3. Test 'thinking approve' real run
    let output_approve_real = tokio::process::Command::new(cli_bin)
        .envs([
            ("XAVIER_URL", format!("http://{}", addr)),
            ("XAVIER_TOKEN", "test-token".to_string()),
        ])
        .args(["thinking", "approve", "--id", "insight-123"])
        .output()
        .await
        .expect("Failed to execute command");

    assert!(output_approve_real.status.success());
    let stdout_approve_real = String::from_utf8_lossy(&output_approve_real.stdout);
    assert!(stdout_approve_real.contains("Decision promoted successfully!"));
    assert!(stdout_approve_real.contains("decision-456"));
}

/// Spawn the long-running `observe` daemon, send `signal`, and return the
/// captured output once the process exits.
///
/// A timeout guards against a hung drain: if graceful shutdown never
/// completes, the test fails instead of blocking the whole suite.
#[cfg(unix)]
async fn run_observe_until_signal(signal: libc::c_int) -> std::process::Output {
    let bin_path = env!("CARGO_BIN_EXE_gestalt_cli");
    let child = tokio::process::Command::new(bin_path)
        .arg("observe")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("Failed to spawn process");

    // Wait a brief moment to ensure the process has started and registered the signal handler.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    let pid = child.id().expect("Failed to get child PID");
    // SAFETY: `pid` is the spawned child's PID from `child.id()` and `signal` is the test's valid signal number; `kill` only signals that child.
    let kill_result = unsafe { libc::kill(pid as i32, signal) };
    assert_eq!(
        kill_result, 0,
        "Failed to send signal {signal} to child process"
    );

    tokio::time::timeout(std::time::Duration::from_secs(20), child.wait_with_output())
        .await
        .expect("process did not exit after the signal: graceful shutdown hung")
        .expect("Failed to wait on child")
}

#[cfg(unix)]
#[tokio::test]
async fn test_ctrl_c_handler() {
    // SIGINT must drain and report, then exit with 130 (128 + SIGINT).
    let output = run_observe_until_signal(libc::SIGINT).await;

    assert_eq!(
        output.status.code(),
        Some(130),
        "Ctrl+C must exit with 130, got {:?}",
        output.status
    );

    // Assert stderr contains the expected shutdown message
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Shutting down gracefully..."),
        "stderr did not contain expected message. stderr: {}",
        stderr
    );

    // The drain report (drained/cancelled counts) is printed before exiting.
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Shutdown complete"),
        "stdout did not contain the shutdown report. stdout: {}",
        stdout
    );
    assert!(
        stdout.contains("Tasks cancelled:"),
        "shutdown report must include the cancelled-task count. stdout: {}",
        stdout
    );
}

#[cfg(unix)]
#[tokio::test]
async fn test_sigterm_graceful_shutdown() {
    // SIGTERM is the "service manager stopped us" path: exit code 0.
    let output = run_observe_until_signal(libc::SIGTERM).await;

    assert_eq!(
        output.status.code(),
        Some(0),
        "SIGTERM must exit gracefully with 0, got {:?}",
        output.status
    );

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("SIGTERM"),
        "stderr should name the signal that stopped us. stderr: {}",
        stderr
    );
}

#[test]
fn test_mcp_serve_and_legacy_serve_launch_companion_without_cargo() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let args_file = dir.path().join("mcp_args.txt");
    #[cfg(unix)]
    let fake = {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.path().join("fake_mcp.sh");
        let body = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"",
            args_file.display()
        );
        writeln!(std::fs::File::create(&p).unwrap(), "{body}").unwrap();
        let mut perms = std::fs::metadata(&p).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&p, perms).unwrap();
        p
    };
    #[cfg(windows)]
    let fake = {
        let p = dir.path().join("fake_mcp.cmd");
        writeln!(
            std::fs::File::create(&p).unwrap(),
            "@echo off\r\necho %* > \"{}\"",
            args_file.display()
        )
        .unwrap();
        p
    };

    let cases: [(&[&str], &str, &str); 2] = [
        (
            &["mcp", "serve", "--port", "4123", "--transport", "stdio"],
            "stdio",
            "127.0.0.1:4123",
        ),
        (&["serve", "--port", "4124"], "http", "127.0.0.1:4124"),
    ];
    for (args, tr, bind) in cases {
        let out = Command::new(env!("CARGO_BIN_EXE_gestalt_cli"))
            .current_dir(dir.path())
            .env("PATH", "")
            .env("GESTALT_MCP_BIN", &fake)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let cap = std::fs::read_to_string(&args_file).unwrap();
        assert!(
            cap.contains("--transport")
                && cap.contains(tr)
                && cap.contains("--bind")
                && cap.contains(bind)
        );
    }

    let iso = tempfile::tempdir().unwrap();
    let copy = iso.path().join(if cfg!(windows) {
        "gestalt.exe"
    } else {
        "gestalt"
    });
    std::fs::copy(env!("CARGO_BIN_EXE_gestalt_cli"), &copy).unwrap();
    let out = Command::new(&copy)
        .current_dir(iso.path())
        .env("PATH", "")
        .env_remove("GESTALT_MCP_BIN")
        .args(["mcp", "serve"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let msg = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(msg.contains("Failed to resolve") && msg.contains("GESTALT_MCP_BIN"));
    assert!(msg.contains("deploy-local") && !msg.contains("Building gestalt_mcp"));
}

#[test]
fn test_run_rejects_unmatched_quote_in_agents_flag() {
    let bin_path = env!("CARGO_BIN_EXE_gestalt_cli");
    let output = Command::new(bin_path)
        .args([
            "run",
            "--task",
            "test task",
            "--agents",
            r#"my-agent --prompt "unclosed quote"#,
        ])
        .output()
        .expect("Failed to execute gestalt_cli run");

    assert!(
        !output.status.success(),
        "expected non-zero exit for unmatched quote in --agents"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unclosed quote"),
        "expected clear unmatched-quote error on stderr, got:\n{stderr}"
    );
}
