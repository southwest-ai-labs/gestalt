## Security Vulnerability Report - Gestalt Swarm System

### Status: MERGED in F01 (integrated on `main` via PR #731 / commit `d065eae`; verified on `feat/gestalt-F01-security-baseline`)
### Severity: HIGH (revised; originally reported CRITICAL; allowlist fix merged, residual workspace-code risk remains)

### Summary
`ExecuteShellTool` in `gestalt_core/src/application/agent/tools.rs` executed the supplied command via `sh -c` / `powershell -Command`. A later denylist of shell metacharacters (`;`, `|`, `$`, `>`, ...) was bypassable without any metacharacter: `cat ~/.ssh/id_rsa` passed validation verbatim (no `~`/outside-workspace path check) and read files outside the project. A subsequent iteration removed the shell but still ran arbitrary *programs* (any argv[0] except a short shell denylist), so `python3 -c ...`, `find -exec ...`, `git -c core.sshCommand=...`, `cargo install ...` and symlink escapes remained reachable. The current fix replaces the denylist with an allowlist (see Resolution below). The fix is merged on `main` (PR #731, commit `d065eae`) and verified by F01; residual risk remains because the allowlisted `cargo`/`git` can still execute code that lives inside the workspace (see Residual risk).

### Resolution (implemented in `fix/execute-shell-no-sh`, merged in F01 via PR #731 / `d065eae`)
- The command is parsed into argv with `shlex` and launched directly with `Command::new(argv[0]).args(&argv[1..])` in the project working directory — no `sh -c`, no `powershell -Command`.
- **Program allowlist (bare names only):** `cargo`, `git`, `ls`, `cat`, `rg`, `grep`, `head`, `tail`, `wc`, `echo`, `pwd`, `mkdir`, `cp`, `mv`, `touch`, `diff`, `sort`, `uniq`, plus `date`. Any argv[0] containing `/` or `\` is rejected (no `./tool`, no `/usr/bin/cat`). `date` is the one addition to the mandated list, justified because `proactive.rs` instructs the model to obtain the current time via `execute_shell` (the `date` command); `date -s`/`--set` (setting the system clock) is rejected.
- **Explicitly rejected, with tests:** inline-code interpreters (`python`/`python3 -c`, `perl -e`, `node -e`, `ruby -e`, `deno eval`), `find` (its `-exec`/`-execdir`/`-ok` run arbitrary programs; `find` itself is not allowlisted), and the program launchers `xargs`, `env`, `nohup`, `timeout`, `sudo`. Shell interpreters (`sh`, `bash`, `zsh`, `dash`, `fish`, `cmd`, `powershell`, `pwsh`, ...) stay rejected.
- **git:** rejected anywhere before `--`: `-c` (including attached forms and clone's `-c`/`--config`), `--config-env`, `--exec-path`, `--upload-pack`/`--receive-pack`, `--template`, and the `ext::` transport; `-C <dir>` (separate or attached) must resolve inside the workspace; subcommands starting with `!` (shell aliases) are rejected; `git config` mentioning `core.sshCommand`, `core.pager`, `alias.*`, `core.hooksPath` or `credential.helper` (case-insensitive) is rejected. The child environment never inherits `GIT_SSH_COMMAND`, `GIT_EXTERNAL_DIFF` or `GIT_PAGER` (`env_remove`, along with `PAGER`, `GIT_SSH`, askpass/editor variables, `GIT_DIR`/`GIT_WORK_TREE`/index variables and `RIPGREP_CONFIG_PATH`).
- **cargo:** `--config` (separate or `=`) and `-Z` (including attached forms) are rejected, and `cargo install` is detected as the subcommand (including after `+toolchain` or `--color <value>`) and rejected.
- **Other program-execution flags:** `rg --pre`/`--hostname-bin`, `sort --compress-program` and `date -s`/`--set` are rejected.
- **Paths:** every argument is resolved like a path — lexically normalized, then canonicalized at the longest existing prefix (the parent chain for not-yet-existing paths), following symlinks including a broken symlink as the deepest component — and rejected if the result is outside the workspace. `--flag=<path>` values and attached short-flag values (`-f<path>`, `-C<path>`) are checked as paths too, and `~` home references are rejected.
- Shell syntax is no longer interpreted: pipes, redirections, chaining and expansions become literal arguments (`echo $(whoami)` prints `$(whoami)`). Callers relying on pipes/redirections must use dedicated tools instead; no in-repo caller constructed piped/redirected commands (the planner in `gestalt_agent.rs` only names the tool, and `proactive.rs` prompts suggest plain commands such as `date`).
- Unit tests (`cargo test -p gestalt_core execute_shell`, 13 tests) cover: `cat ~/.ssh/id_rsa` rejected, `sh -c ls` rejected, inline interpreters and launchers rejected, each git/cargo/rg/sort/date rejection above, an in-workspace symlink pointing outside rejected (directly and through a symlinked parent, for writes too), `ls src` accepted, `echo $(whoami)` passed literally.
- Residual risk after the fix: allowed `cargo` subcommands (`build`/`run`/`test`) execute code defined inside the workspace (build scripts, tests, binaries), and git operations execute hooks stored in the workspace repository; the file-mutating allowlisted tools (`cp`, `mv`, `mkdir`, `touch`, git) can modify or delete files inside the workspace by design. Path detection for exotic attached short-flag clusters (e.g. `-rf<path>`) remains heuristic. The tool is therefore safe against arbitrary *program* invocation from the command string, but only as safe as the workspace contents themselves.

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

#### MEDIUM: Hardcoded OAuth Fallback Secrets — FIXED in F01
**Files:** `gestalt_core/src/adapters/auth/google_oauth.rs`, `gestalt_core/src/adapters/auth/google_pkce.rs`

The pre-fix code defaulted to placeholder strings when OAuth credentials were not set and logged a warning that revealed default credentials were in use:
```rust
fn get_oauth_client_id() -> String {
    std::env::var("GOOGLE_OAUTH_CLIENT_ID").unwrap_or_else(|_| {
        tracing::warn!("GOOGLE_OAUTH_CLIENT_ID not set, using default");  // Leaks to logs!
        "YOUR_CLIENT_ID_HERE".to_string()
    })
}
```

**Resolution (F01):** `google_oauth.rs` no longer bundles placeholder client IDs/secrets or logs credential fallback warnings. `require_oauth_env` returns an explicit `Err` when `GOOGLE_OAUTH_CLIENT_ID` / `GOOGLE_OAUTH_CLIENT_SECRET` are missing, empty, or still placeholders; `refresh_access_token` propagates that error. `google_pkce.rs` (`GoogleAuthFlow::new`) now returns `anyhow::Result<Self>` and reuses the same env validation instead of its own hardcoded fallback. Unit tests cover missing, empty/placeholder, mock and explicit env values.

#### MEDIUM: Incomplete Path Traversal Validation
**File:** `gestalt_core/src/application/agent/tools.rs`

Git path validation checks for `..` but doesn't handle all edge cases. Resolved by the F01/PR #731 path canonicalization in `validate_path_candidate` / `validate_argument_path` (symlink-aware containment inside the workspace).

---

### Files Affected
- `gestalt_core/src/application/agent/tools.rs` - ExecuteShellTool command injection
- `gestalt_core/src/adapters/auth/google_oauth.rs` - OAuth fallback secrets
- `gestalt_core/src/adapters/auth/google_pkce.rs` - OAuth fallback secrets

### Recommendation
The `fix/execute-shell-no-sh` allowlist is now merged on `main` (PR #731 / `d065eae`) and verified in F01, and the OAuth placeholder fallback has been removed. Re-audit the residual risk (workspace-resident code executed by `cargo`/`git` hooks, and file mutation inside the workspace by design) before ever exposing `execute_shell` to untrusted callers.

---

*Found during automated security audit*
