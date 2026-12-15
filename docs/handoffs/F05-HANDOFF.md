# F05 Handoff — Bus/WS auth, redaction, multi-project scope, telemetry, conflict hardening

- **Branch:** `feat/gestalt-F05-bus-auth-multiproject-telemetry`
- **BASE_SHA:** `381573e` (F04)
- **NEW_SHA:** the commit adding this file (`git log -1`)
- **Verify:** `bash scripts/verify-f05.sh` → EXIT=0 (WSL Debian, 128 test-result lines ok); plus `gestalt_cli --test bus_auth_test`, `gestalt_cli telemetry`, `gestalt-ws` all green; clippy `-D warnings` clean (router, cli, ws).

## Delivered

| Item | Where | Behaviour |
|---|---|---|
| FEAT-GT-020 HTTP bus auth | `gestalt_cli/src/bus.rs` (`auth_middleware`, `bus_security()`, `configured_bus_token()`) | Loads `.gestalt/bus-security.toml` once (cwd). Token = `$token_env_var` (default `GESTALT_BUS_TOKEN`) or legacy `GESTALT_API_TOKEN`. `/api/*` and `/v1/*` need `Authorization: Bearer` or `x-gestalt-token` when a token is set; `allow_localhost_unauthenticated=false` with no token → 401. Non-loopback bind still refuses to start without a ≥32-char token. |
| FEAT-GT-035 WS auth | `gestalt-ws/src/lib.rs` handshake (`accept_hdr_async`), `auth::ws_upgrade_authorized` | When `GESTALT_BUS_TOKEN` is set, upgrades need `?token=`, Bearer or `x-gestalt-token` (constant-time), else HTTP 401. (gestalt-ws cannot depend on gestalt-router, so it reads the env var directly and doesn't consult `token_env_var`.) |
| Snippet redaction | `gestalt_cli/src/commands/shadow.rs::post_event` | Both `observe collect` and `acp-tap` summaries go through `redact_sensitive_snippet` when `redact_shadow_snippets` (default true; an invalid config also redacts). Fixed the provided redactor: `Authorization: Bearer X` previously leaked X. |
| FEAT-GT-019 scope | `project_scope::{current_project_label, label_matches}`; router run events + `decide` + thinking queue | Label = `GESTALT_PROJECT` or `app/<cwd-dir>/instance/local`. New `gestalt bus events --project <app> [--instance] [--agent] [--event-type] [--limit] [--json] [--db]` reads StateDb directly; matches namespaced and legacy labels. |
| PR #646 telemetry | `gestalt run --telemetry-json [--telemetry-out <path>]`, `commands/telemetry.rs` | Emits a compact `TelemetryRunRecord` (`atlas-adr003-v1`) on success; tokens use the same ~4 chars/token estimate as F04. |
| FEAT-GT-008 conflicts | `overlap::hardened_shared_paths` used by `find_overlaps_in_repo` | Normalises `\`/`/`/`./` and reports directory-prefix containment as well as exact overlaps. |

New tests: bus_security 3, project_scope 2 + label matching, telemetry_contract 2, overlap hardened paths, ws upgrade auth, CLI telemetry record/file.

## Smoke
- `gestalt bus events --project gestalt --limit 3` → `0 event(s)` (fresh WSL StateDb)
- `gestalt run --help` lists `--telemetry-json` / `--telemetry-out`

## Deferred / caveats
- Existing events in StateDb keep their old `default`/free-form labels; only legacy labels that equal the app id match `--project`.
- The project label changed from `"default"` to the cwd namespace when `GESTALT_PROJECT` is unset — dashboards that filtered on `default` must update.
- `GET /api/events?project=` is still an exact match server-side; scope matching is CLI-only (F06 dashboard should reuse `label_matches`).
- Telemetry is only emitted on a successful run (not on error/cancel).
- `bus-security.toml` is read from the process cwd, like the other `.gestalt/*` configs.
- `gestalt-ws/src/server.rs` is a dead duplicate (not a module); not modified.
