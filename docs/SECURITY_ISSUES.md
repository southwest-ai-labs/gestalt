## Security Vulnerability Report - Gestalt Swarm System

### Status: FIXED on branch `fix/execute-shell-no-sh` (pending review/merge — not yet on `main`)
### Severity: HIGH (revised; originally reported CRITICAL)

### Summary
`ExecuteShellTool` in `gestalt_core/src/application/agent/tools.rs` executed the supplied command via `sh -c` / `powershell -Command`. A later denylist of shell metacharacters (`;`, `|`, `$`, `>`, ...) was bypassable without any metacharacter: `cat ~/.ssh/id_rsa` passed validation verbatim (no `~`/outside-workspace path check) and read files outside the project. The fix removes the shell entirely (see Resolution below); the tool still executes arbitrary *programs*, so the residual risk of the tool itself remains by design — hence HIGH rather than CRITICAL after the fix.

### Resolution (implemented in `fix/execute-shell-no-sh`)
- The command is parsed into argv with `shlex` and launched directly with `Command::new(argv[0]).args(&argv[1..])` in the project working directory — no `sh -c`, no `powershell -Command`.
- Rejected with a clear error: empty commands; shell interpreters as argv[0] (`sh`, `bash`, `zsh`, `dash`, `fish`, `env`, plus `cmd`/`powershell`/`pwsh`); an argv[0] containing `/` that resolves outside the workspace; argument paths that escape the workspace (absolute paths outside it, `~` home references, `..` traversal that escapes it, including `--flag=<path>` values).
- Shell syntax is no longer interpreted: pipes, redirections, chaining and expansions become literal arguments (`echo $(whoami)` prints `$(whoami)`). Callers relying on pipes/redirections must use dedicated tools instead; no in-repo caller constructed piped/redirected commands (the planner in `gestalt_agent.rs` only names the tool, and `proactive.rs` prompts suggest plain commands such as `date`).
- Unit tests cover: `cat ~/.ssh/id_rsa` rejected, `sh -c ls` rejected, `ls src` accepted, `echo $(whoami)` passed literally.

---

### Vulnerable Code (historical — pre-fix)

**File:** `gestalt_core/src/application/agent/tools.rs` (lines ~155-170)

```rust
async fn call(&self, _ctx: &dyn ToolContext, args: Value) -> anyhow::Result<Value> {
    let command = args
        .get("command")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("Missing 'command' parameter"))?;

    #[cfg(target_os = "windows")]
    let mut cmd = tokio::process::Command::new("powershell");
    #[cfg(target_os = "windows")]
    cmd.arg("-Command").arg(command);  // <-- INJECTION POINT

    #[cfg(not(target_os = "windows"))]
    let mut cmd = tokio::process::Command::new("sh");
    #[cfg(not(target_os = "windows"))]
    cmd.arg("-c").arg(command);  // <-- INJECTION POINT
```

### Attack Vector
An attacker can pass a malicious `command` parameter with shell metacharacters (semicolon, pipe, &&, ||, etc) to execute arbitrary commands.

### Impact
- **Remote Code Execution** on the host system
- **Full system compromise** if running with elevated privileges
- **Data exfiltration** via arbitrary command execution

---

### Recommended Fix

1. **Allowlist approach** - Create a limited set of permitted commands
2. **Input validation** - Strict regex validation for allowed characters
3. **Shell execution disabled** - Use `Command::new("program")` with `.arg()` for each token instead of shell execution
4. **Timeout** - Add execution timeout to prevent resource exhaustion

Example fix pattern:
```rust
// Only allow alphanumeric, spaces, hyphens, underscores, and limited special chars
fn validate_command(cmd: &str) -> anyhow::Result<()> {
    if cmd.len() > 500 {
        anyhow::bail!("command too long");
    }
    if !cmd.chars().all(|c| c.is_alphanumeric() || c.is_ascii_whitespace() || "_-./".contains(c)) {
        anyhow::bail!("invalid characters in command");
    }
    Ok(())
}
```

---

### Additional Findings

#### MEDIUM: Hardcoded OAuth Fallback Secrets
**File:** `gestalt_core/src/adapters/auth/google_oauth.rs`

The code defaults to placeholder strings when OAuth credentials are not set:
```rust
fn get_oauth_client_id() -> String {
    std::env::var("GOOGLE_OAUTH_CLIENT_ID").unwrap_or_else(|_| {
        tracing::warn!("GOOGLE_OAUTH_CLIENT_ID not set, using default");  // Leaks to logs!
        "YOUR_CLIENT_ID_HERE".to_string()
    })
}
```

**Issue:** Warning message leaks the fact that default credentials are in use.

#### MEDIUM: Incomplete Path Traversal Validation
**File:** `gestalt_core/src/application/agent/tools.rs`

Git path validation checks for `..` but doesn't handle all edge cases.

---

### Files Affected
- `gestalt_core/src/application/agent/tools.rs` - ExecuteShellTool command injection
- `gestalt_core/src/adapters/auth/google_oauth.rs` - OAuth fallback secrets

### Recommendation
**Do not deploy** `main` until `fix/execute-shell-no-sh` is merged. The denylist on `main` does not stop outside-workspace file reads (`cat ~/.ssh/id_rsa`) or interpreter invocation. After the fix lands, re-audit: arbitrary program execution inside the workspace (e.g. `rm`, `git`) remains possible by design and should be allowlisted separately if the tool is ever exposed to untrusted callers.

---

*Found during automated security audit*
