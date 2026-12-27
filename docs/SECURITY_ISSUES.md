# Resolved Security Advisories

For reporting new security vulnerabilities or reviewing supported versions and credential-handling guidelines, see [SECURITY.md](../SECURITY.md).

This document summarizes historical security findings that have been remediated in `main`.

---

## 1. Command Execution Hardening (`ExecuteShellTool`)

- **Status:** Resolved (merged on `main` via PR #731 / commit `d065eae`, verified in F01)
- **Affected component:** `gestalt_core/src/application/agent/tools.rs`

### Summary of Resolution
- Removed shell interpreter invocation (`sh -c` / `powershell -Command`); commands are now parsed into argv tokens with `shlex` and launched directly via `Command::new(argv[0])`.
- Enforced a strict bare-name program allowlist (`cargo`, `git`, `ls`, `cat`, `rg`, `grep`, `head`, `tail`, `wc`, `echo`, `pwd`, `mkdir`, `cp`, `mv`, `touch`, `diff`, `sort`, `uniq`, and `date`), rejecting path-qualified executables, shell interpreters, inline-code interpreters, and program launchers.
- Added argument and environment sanitization for allowlisted tools (`git`, `cargo`, `rg`, `sort`, `date`) and symlink-aware workspace path containment checks.
- Covered by unit tests (`cargo test -p gestalt_core execute_shell`).

### Operational Scope
- `execute_shell` is intended strictly for trusted local developer workspaces. Do not expose it to untrusted callers or untrusted workspace contents without additional sandboxing.

---

## 2. OAuth Fallback Credentials Removal

- **Status:** Resolved (F01)
- **Affected components:** `gestalt_core/src/adapters/auth/google_oauth.rs`, `gestalt_core/src/adapters/auth/google_pkce.rs`

### Summary of Resolution
- Removed hardcoded placeholder client IDs/secrets and credential fallback warnings.
- `require_oauth_env` now returns an explicit error when `GOOGLE_OAUTH_CLIENT_ID` or `GOOGLE_OAUTH_CLIENT_SECRET` is missing, empty, or set to a placeholder value.
- `GoogleAuthFlow::new` propagates environment validation errors and is covered by unit tests.

---

## 3. Path Traversal Validation

- **Status:** Resolved (PR #731 / F01)
- **Affected component:** `gestalt_core/src/application/agent/tools.rs`

### Summary of Resolution
- Replaced naive `..` checks with lexical normalization and symlink-aware path canonicalization (`validate_path_candidate` / `validate_argument_path`) to enforce containment within the workspace root.
