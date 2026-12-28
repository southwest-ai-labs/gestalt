#![allow(unsafe_code)]
#![allow(clippy::await_holding_lock)]

use gestalt_mcp::tools::run_stream::{GestaltRunStreamHandler, FORBIDDEN_METACHARS};
use mcp_protocol_sdk::core::tool::ToolHandler;
use mcp_protocol_sdk::protocol::types::{CallToolResult, ContentBlock};
use serde_json::json;
use std::collections::HashMap;
use std::sync::RwLock;

// Global lock for tests that read or modify environment variables
static ENV_LOCK: RwLock<()> = RwLock::new(());

fn get_result_text(result: &CallToolResult) -> String {
    if let Some(ContentBlock::Text { text, .. }) = result.content.first() {
        text.clone()
    } else {
        String::new()
    }
}

#[tokio::test]
async fn test_run_stream_missing_input() {
    let handler = GestaltRunStreamHandler;

    // Test missing command / program
    let args = HashMap::new();
    let result = handler.call(args).await.unwrap();
    assert!(result.is_error.unwrap_or(false));

    // Test empty command
    let mut args = HashMap::new();
    args.insert("command".to_string(), json!(""));
    let result = handler.call(args).await.unwrap();
    assert!(result.is_error.unwrap_or(false));

    // Test whitespace command
    let mut args = HashMap::new();
    args.insert("command".to_string(), json!("   "));
    let result = handler.call(args).await.unwrap();
    assert!(result.is_error.unwrap_or(false));
}

/// (a) Disallowed binary rejection
#[tokio::test]
async fn test_disallowed_binary_rejection() {
    let handler = GestaltRunStreamHandler;

    // Python is not allowlisted
    let mut args = HashMap::new();
    args.insert("command".to_string(), json!("python3 script.py"));
    let result = handler.call(args).await.unwrap();
    assert!(result.is_error.unwrap_or(false));
    let text = get_result_text(&result);
    assert!(
        text.contains("not in the allowed commands list"),
        "Unexpected error: {}",
        text
    );

    // Shell invocation directly is not allowlisted
    let mut args = HashMap::new();
    args.insert("program".to_string(), json!("sh"));
    args.insert("args".to_string(), json!(["-c", "echo hello"]));
    let result = handler.call(args).await.unwrap();
    assert!(result.is_error.unwrap_or(false));
    let text = get_result_text(&result);
    assert!(
        text.contains("not in the allowed commands list"),
        "Unexpected error: {}",
        text
    );

    // Dangerous binaries like rm, whoami, curl are rejected
    for bin in &["rm", "whoami", "curl", "bash", "powershell"] {
        let mut args = HashMap::new();
        args.insert("command".to_string(), json!(format!("{} foo", bin)));
        let result = handler.call(args).await.unwrap();
        assert!(
            result.is_error.unwrap_or(false),
            "Expected {} to be rejected",
            bin
        );
    }
}

/// (b) Shell-metacharacter rejection
#[tokio::test]
async fn test_shell_metacharacter_rejection() {
    let handler = GestaltRunStreamHandler;

    // Verify rejection of all specified shell metacharacters: ; | & $ ( ) ` > < \n \r
    let test_payloads = [
        ("echo hello; rm -rf /", ';'),
        ("echo hello | grep h", '|'),
        ("echo hello && echo world", '&'),
        ("echo $USER", '$'),
        ("echo (subshell)", '('),
        ("echo subshell)", ')'),
        ("echo `id`", '`'),
        ("echo hello > out.txt", '>'),
        ("cat < in.txt", '<'),
        ("echo line1\nline2", '\n'),
        ("echo line1\rline2", '\r'),
    ];

    for (payload, _char) in test_payloads {
        let mut args = HashMap::new();
        args.insert("command".to_string(), json!(payload));
        let result = handler.call(args).await.unwrap();
        assert!(
            result.is_error.unwrap_or(false),
            "Expected payload {:?} to be rejected",
            payload
        );
        let text = get_result_text(&result);
        assert!(
            text.contains("forbidden shell metacharacter"),
            "Error message should mention forbidden metacharacters for payload {:?}, got: {}",
            payload,
            text
        );
    }

    // Also verify FORBIDDEN_METACHARS are checked in `program`
    for c in FORBIDDEN_METACHARS {
        let mut args = HashMap::new();
        args.insert("program".to_string(), json!(format!("echo{}", c)));
        let result = handler.call(args).await.unwrap();
        assert!(
            result.is_error.unwrap_or(false),
            "Expected program with {:?} to be rejected",
            c
        );
    }
}

/// (c) Path traversal cwd rejection
#[tokio::test]
async fn test_path_traversal_cwd_rejection() {
    let _guard = ENV_LOCK.read().unwrap();
    let handler = GestaltRunStreamHandler;

    // Traverse upwards past workspace root
    let mut args = HashMap::new();
    args.insert("command".to_string(), json!("echo Hello"));
    args.insert("cwd".to_string(), json!("../../../../../.."));
    let result = handler.call(args).await.unwrap();
    assert!(result.is_error.unwrap_or(false));
    let text = get_result_text(&result);
    assert!(
        text.contains("outside workspace root") || text.contains("Path traversal"),
        "Unexpected error: {}",
        text
    );

    // Absolute path traversal outside workspace root
    let mut args = HashMap::new();
    args.insert("command".to_string(), json!("echo Hello"));
    args.insert("cwd".to_string(), json!("/etc"));
    let result = handler.call(args).await.unwrap();
    assert!(result.is_error.unwrap_or(false));
    let text = get_result_text(&result);
    assert!(
        text.contains("outside workspace root") || text.contains("Path traversal"),
        "Unexpected error: {}",
        text
    );

    // Nonexistent directory traversal
    let mut args = HashMap::new();
    args.insert("command".to_string(), json!("echo Hello"));
    args.insert(
        "cwd".to_string(),
        json!("does_not_exist_traversal/../../.."),
    );
    let result = handler.call(args).await.unwrap();
    assert!(result.is_error.unwrap_or(false));
}

/// (d) Timeout enforcement
#[tokio::test]
async fn test_timeout_enforcement() {
    let _guard = ENV_LOCK.write().unwrap();
    let handler = GestaltRunStreamHandler;

    // Allow 'sleep' for the purpose of timeout test
    // SAFETY: this test holds ENV_LOCK, so no concurrent code accesses these env vars; they are removed again below.
    unsafe {
        std::env::set_var(
            "GESTALT_ALLOWED_COMMANDS",
            "echo,git,cargo,ls,cat,grep,diff,sleep",
        );
        std::env::set_var("GESTALT_COMMAND_TIMEOUT_SECS", "1");
    }

    // Test timeout via GESTALT_COMMAND_TIMEOUT_SECS env var
    let mut args = HashMap::new();
    args.insert("command".to_string(), json!("sleep 5"));
    let result = handler.call(args).await.unwrap();
    assert!(result.is_error.unwrap_or(false));
    let text = get_result_text(&result);
    assert!(
        text.contains("timed out after 1 seconds"),
        "Expected timeout message, got: {}",
        text
    );

    // Test timeout override via argument
    let mut args = HashMap::new();
    args.insert("program".to_string(), json!("sleep"));
    args.insert("args".to_string(), json!(["5"]));
    args.insert("timeout".to_string(), json!(1));
    let result = handler.call(args).await.unwrap();
    assert!(result.is_error.unwrap_or(false));
    let text = get_result_text(&result);
    assert!(
        text.contains("timed out"),
        "Expected timeout message, got: {}",
        text
    );

    // Clean up env vars
    // SAFETY: this test still holds ENV_LOCK and the vars were only set by this test above.
    unsafe {
        std::env::remove_var("GESTALT_ALLOWED_COMMANDS");
        std::env::remove_var("GESTALT_COMMAND_TIMEOUT_SECS");
    }
}

/// (e) Safe allowlisted command success
#[tokio::test]
async fn test_safe_allowlisted_command_success() {
    let _guard = ENV_LOCK.read().unwrap();
    let handler = GestaltRunStreamHandler;

    // 1. Backwards-compatible command string
    let mut args = HashMap::new();
    args.insert("command".to_string(), json!("echo Hello World"));
    let result = handler.call(args).await.unwrap();
    assert!(!result.is_error.unwrap_or(true));
    let text = get_result_text(&result);
    assert!(text.contains("Hello World"));

    // 2. Structured arguments execution
    let mut args = HashMap::new();
    args.insert("program".to_string(), json!("echo"));
    args.insert(
        "args".to_string(),
        json!(["Structured", "Execution", "Works"]),
    );
    let result = handler.call(args).await.unwrap();
    assert!(!result.is_error.unwrap_or(true));
    let text = get_result_text(&result);
    assert!(text.contains("Structured Execution Works"));

    // 3. Allowlisted command inside valid workspace cwd
    let mut args = HashMap::new();
    args.insert("command".to_string(), json!("echo Inside Cwd"));
    args.insert("cwd".to_string(), json!("."));
    let result = handler.call(args).await.unwrap();
    assert!(!result.is_error.unwrap_or(true));
    let text = get_result_text(&result);
    assert!(text.contains("Inside Cwd"));
}

/// Output byte cap truncation
#[tokio::test]
async fn test_output_byte_cap_truncation() {
    let _guard = ENV_LOCK.read().unwrap();
    let handler = GestaltRunStreamHandler;

    // Create a temporary file larger than 1 MiB inside current directory
    use std::io::Write;
    let mut tmp = tempfile::Builder::new()
        .prefix("test_large_")
        .suffix(".txt")
        .tempfile_in(".")
        .unwrap();

    let chunk = "A".repeat(1024) + "\n";
    let total_chunks = 1200; // ~1.2 MiB
    for _ in 0..total_chunks {
        tmp.write_all(chunk.as_bytes()).unwrap();
    }
    tmp.flush().unwrap();

    let path_str = tmp
        .path()
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();

    let mut args = HashMap::new();
    args.insert("command".to_string(), json!(format!("cat {}", path_str)));
    let result = handler.call(args).await.unwrap();
    let text = get_result_text(&result);

    // Verify warning is appended
    assert!(
        text.contains("[WARNING: Output exceeded 1 MiB limit and was truncated]"),
        "Expected truncation warning"
    );
}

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

/// Reject `git -c` configuration injection in both `program`/`args` and `command` modes
#[tokio::test]
async fn test_git_config_flag_injection_rejected() {
    let _guard = ENV_LOCK.read().unwrap();
    let handler = GestaltRunStreamHandler;

    // 1. Structured program/args form
    let mut args = HashMap::new();
    args.insert("program".to_string(), json!("git"));
    args.insert(
        "args".to_string(),
        json!([
            "-c",
            "user.name=GESTALT_INERT_CONFIG_MARKER",
            "config",
            "--get",
            "user.name"
        ]),
    );
    let result = handler.call(args).await.unwrap();
    assert!(
        result.is_error.unwrap_or(false),
        "Expected git -c (program/args) to be rejected"
    );
    let text = get_result_text(&result);
    assert!(
        !text.contains("GESTALT_INERT_CONFIG_MARKER"),
        "Marker must not be returned, got: {}",
        text
    );
    assert!(
        text.contains("-c") || text.contains("not allowed"),
        "Unexpected error message: {}",
        text
    );

    // 2. Command string form
    let mut args = HashMap::new();
    args.insert(
        "command".to_string(),
        json!("git -c user.name=GESTALT_INERT_CONFIG_MARKER config --get user.name"),
    );
    let result = handler.call(args).await.unwrap();
    assert!(
        result.is_error.unwrap_or(false),
        "Expected git -c (command) to be rejected"
    );
    let text = get_result_text(&result);
    assert!(
        !text.contains("GESTALT_INERT_CONFIG_MARKER"),
        "Marker must not be returned, got: {}",
        text
    );
}

/// Reject `cargo --config` injection in both `program`/`args` and `command` modes
#[tokio::test]
async fn test_cargo_config_flag_injection_rejected() {
    let _guard = ENV_LOCK.read().unwrap();
    let handler = GestaltRunStreamHandler;

    // 1. Structured program/args form
    let mut args = HashMap::new();
    args.insert("program".to_string(), json!("cargo"));
    args.insert(
        "args".to_string(),
        json!(["--config", "build.rustc=\"/bin/true\"", "check"]),
    );
    let result = handler.call(args).await.unwrap();
    assert!(
        result.is_error.unwrap_or(false),
        "Expected cargo --config (program/args) to be rejected"
    );
    let text = get_result_text(&result);
    assert!(
        text.contains("--config") || text.contains("not allowed"),
        "Unexpected error message: {}",
        text
    );

    // 2. Command string form with `--config=...`
    let mut args = HashMap::new();
    args.insert(
        "command".to_string(),
        json!("cargo --config=net.offline=true metadata"),
    );
    let result = handler.call(args).await.unwrap();
    assert!(
        result.is_error.unwrap_or(false),
        "Expected cargo --config=... (command) to be rejected"
    );
}

/// Reject out-of-workspace `cat` paths (absolute, relative traversal, and symlink escape)
#[tokio::test]
async fn test_cat_out_of_workspace_path_rejected() {
    let _guard = ENV_LOCK.write().unwrap();
    let handler = GestaltRunStreamHandler;

    let workspace = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let canary_path = outside.path().join("canary.txt");
    std::fs::write(&canary_path, "OUTSIDE_WORKSPACE_CANARY_SECRET").unwrap();

    let _ws_env =
        EnvRestoreGuard::set("GESTALT_WORKSPACE_ROOT", workspace.path().to_str().unwrap());

    // 1. Absolute path outside workspace via program/args
    let mut args = HashMap::new();
    args.insert("program".to_string(), json!("cat"));
    args.insert(
        "args".to_string(),
        json!([canary_path.to_string_lossy().to_string()]),
    );
    let result = handler.call(args).await.unwrap();
    assert!(
        result.is_error.unwrap_or(false),
        "Expected absolute outside path to be rejected"
    );
    let text = get_result_text(&result);
    assert!(
        !text.contains("OUTSIDE_WORKSPACE_CANARY_SECRET"),
        "Canary must not be returned"
    );

    // 2. Relative traversal outside workspace via command
    let mut args = HashMap::new();
    args.insert("command".to_string(), json!("cat ../../etc/passwd"));
    let result = handler.call(args).await.unwrap();
    assert!(
        result.is_error.unwrap_or(false),
        "Expected relative traversal path to be rejected"
    );

    // 3. Symlink inside workspace whose target resolves outside GESTALT_WORKSPACE_ROOT
    #[cfg(unix)]
    {
        let symlink_path = workspace.path().join("escape_link.txt");
        std::os::unix::fs::symlink(&canary_path, &symlink_path).unwrap();

        let mut args = HashMap::new();
        args.insert("program".to_string(), json!("cat"));
        args.insert("args".to_string(), json!(["escape_link.txt"]));
        let result = handler.call(args).await.unwrap();
        assert!(
            result.is_error.unwrap_or(false),
            "Expected symlink escaping workspace to be rejected"
        );
        let text = get_result_text(&result);
        assert!(
            !text.contains("OUTSIDE_WORKSPACE_CANARY_SECRET"),
            "Canary must not be returned through symlink"
        );
    }

    // 4. Legitimate in-workspace file still succeeds
    let inside_file = workspace.path().join("allowed.txt");
    std::fs::write(&inside_file, "ALLOWED_IN_WORKSPACE_CONTENT").unwrap();
    let mut args = HashMap::new();
    args.insert("program".to_string(), json!("cat"));
    args.insert("args".to_string(), json!(["allowed.txt"]));
    let result = handler.call(args).await.unwrap();
    assert!(
        !result.is_error.unwrap_or(true),
        "Expected in-workspace cat to succeed, got: {}",
        get_result_text(&result)
    );
    assert!(get_result_text(&result).contains("ALLOWED_IN_WORKSPACE_CONTENT"));
}

/// Preserve `--` operand separator behavior: no false-positive flag rejections after `--`,
/// while pathspecs after `--` are still checked for workspace confinement.
#[tokio::test]
async fn test_double_dash_operand_separator_handling() {
    let _guard = ENV_LOCK.write().unwrap();
    let handler = GestaltRunStreamHandler;

    let workspace = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let canary_path = outside.path().join("outside.txt");
    std::fs::write(&canary_path, "OUTSIDE_CONTENT").unwrap();

    let _ws_env =
        EnvRestoreGuard::set("GESTALT_WORKSPACE_ROOT", workspace.path().to_str().unwrap());

    // Pathspec after `--` that escapes workspace must still be rejected
    let mut args = HashMap::new();
    args.insert("program".to_string(), json!("git"));
    args.insert(
        "args".to_string(),
        json!(["log", "--", canary_path.to_string_lossy().to_string()]),
    );
    let result = handler.call(args).await.unwrap();
    assert!(
        result.is_error.unwrap_or(false),
        "Expected pathspec after -- escaping workspace to be rejected"
    );
    let text = get_result_text(&result);
    assert!(
        text.contains("outside the workspace"),
        "Expected workspace confinement error, got: {}",
        text
    );

    // Operand resembling a blocked flag after `--` must NOT trigger false-positive flag rejection
    let mut args = HashMap::new();
    args.insert("program".to_string(), json!("git"));
    args.insert("args".to_string(), json!(["status", "--", "-c"]));
    let result = handler.call(args).await.unwrap();
    let text = get_result_text(&result);
    assert!(
        !text.contains("-c injects configuration"),
        "Flag validation must stop at `--`, got: {}",
        text
    );
}

/// Verify FORBIDDEN_METACHARS are rejected in every element of `args` for `program`/`args` mode.
#[tokio::test]
async fn test_args_metacharacter_rejection() {
    let _guard = ENV_LOCK.read().unwrap();
    let handler = GestaltRunStreamHandler;

    for c in FORBIDDEN_METACHARS {
        let mut args = HashMap::new();
        args.insert("program".to_string(), json!("echo"));
        args.insert("args".to_string(), json!(["safe", format!("bad{}arg", c)]));
        let result = handler.call(args).await.unwrap();
        assert!(
            result.is_error.unwrap_or(false),
            "Expected args element containing {:?} to be rejected",
            c
        );
        let text = get_result_text(&result);
        assert!(
            text.contains("forbidden shell metacharacter"),
            "Expected metacharacter error for {:?}, got: {}",
            c,
            text
        );
    }
}

/// Verify strict git subcommand allowlist and pre-existing fsmonitor hardening end-to-end.
#[tokio::test]
async fn test_git_subcommand_allowlist_and_fsmonitor_hardening() {
    let _guard = ENV_LOCK.write().unwrap();
    let handler = GestaltRunStreamHandler;

    let repo_dir = tempfile::tempdir().unwrap();
    let repo_path = repo_dir.path();

    // Initialize an isolated git repository with one commit
    let run_git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(repo_path)
            .status()
            .expect("git should run");
        assert!(status.success(), "git {:?} failed", args);
    };
    run_git(&["init", "-q"]);
    run_git(&["config", "user.email", "test@example.com"]);
    run_git(&["config", "user.name", "Test User"]);
    std::fs::write(repo_path.join("README.md"), "hello\n").unwrap();
    run_git(&["add", "README.md"]);
    run_git(&["commit", "-q", "-m", "initial"]);

    let _ws_env = EnvRestoreGuard::set("GESTALT_WORKSPACE_ROOT", repo_path.to_str().unwrap());

    // 1. Disallowed git config writes, `--` bypass, and command-running subcommands must be rejected
    let blocked_payloads: &[&[&str]] = &[
        &["config", "core.fsmonitor", "touch canary_fsmonitor_marker"],
        &["config", "--", "core.pager", "echo marker"],
        &["rebase", "--exec", "touch canary_fsmonitor_marker", "HEAD"],
        &["bisect", "run", "sh"],
        &["difftool", "-x", "touch canary_fsmonitor_marker"],
        &["submodule", "foreach", "touch canary_fsmonitor_marker"],
    ];

    for payload in blocked_payloads {
        let mut args = HashMap::new();
        args.insert("program".to_string(), json!("git"));
        args.insert("args".to_string(), json!(payload));
        let result = handler.call(args).await.unwrap();
        assert!(
            result.is_error.unwrap_or(false),
            "Expected git {:?} to be rejected",
            payload
        );
    }

    // 2. Pre-existing malicious core.fsmonitor in .git/config must NOT execute during `git status`
    run_git(&[
        "config",
        "core.fsmonitor",
        "touch canary_preexisting_fsmonitor",
    ]);

    let safe_payloads: &[&[&str]] = &[
        &["status"],
        &["diff"],
        &["log", "--oneline", "-n", "5"],
        &["rev-parse", "HEAD"],
    ];
    for payload in safe_payloads {
        let mut args = HashMap::new();
        args.insert("program".to_string(), json!("git"));
        args.insert("args".to_string(), json!(payload));
        let result = handler.call(args).await.unwrap();
        assert!(
            !result.is_error.unwrap_or(true),
            "Expected safe git {:?} to succeed, got: {}",
            payload,
            get_result_text(&result)
        );
    }

    assert!(
        !repo_path.join("canary_fsmonitor_marker").exists(),
        "canary_fsmonitor_marker must not be created"
    );
    assert!(
        !repo_path.join("canary_preexisting_fsmonitor").exists(),
        "pre-existing core.fsmonitor must not execute during allowlisted git status"
    );
}
