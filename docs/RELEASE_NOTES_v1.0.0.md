# Gestalt v1.0.0 — Release Notes (rc1)

Integration chain (branches stacked, none merged to `main` yet):

| Phase | Commit | Branch | Scope |
|---|---|---|---|
| F01 | `d172976` (+ `16cc500` handoff) | `feat/gestalt-F01-*` | Security hardening, deprecate swarm stub, sync baseline |
| F02-R1 | `d76ac26` | `feat/gestalt-F02-R1-shadow-bus-cli-skills` | Shadow log collectors, ACP passive tap, worktree hooks, Zero-MCP CLI skills |
| F03 | `8c2b46a` | `feat/gestalt-F03-cross-model-review-quota` | Cross-model review gate (fail-closed), QuotaTracker |
| F04 | `381573e` | `feat/gestalt-F04-xavier-cognitive-loop` | Xavier cognitive loop (FEAT-GT-024/026/027/028); quota wired into dispatch; reviewer timeout; `review_blocked_branches` |
| F05 | `bd9a876` | `feat/gestalt-F05-bus-auth-multiproject-telemetry` | Bus + WS token auth, snippet redaction, `app/<id>/instance/<inst>` scoping, ADR-003 `--telemetry-json`, hardened overlaps |
| F06 | this release commit | `feat/gestalt-F06-dashboards-wasm-release` | `/dashboard` + `/api/dashboard/{events,thinking,quota}`, real `gestalt-wasm` build, v1.0.0-rc1 docs |

## Highlights
- **Zero-MCP:** every capability is a CLI command (`observe`, `acp-tap`, `review`, `quota`, `decide`, `insights`, `bus events`) documented in `skills/gestalt/SKILL.md`.
- **Safety:** review gate is fail-closed; bus/WS require `GESTALT_BUS_TOKEN` when set (and always off-loopback); transcript snippets are redacted; dashboard escapes all server data and ships with a CSP.
- **Observability:** single-file dashboard served by the bus (no Node), project-scoped event history, ADR-003 telemetry per run.

## Known gaps (not in 1.0)
- `.gitcore/features.json`: `feat-unified-storage` (SurrealDB) is still `deferred`; reclassifying it as superseded requires a pipeline promotion (GitCore rule), not a hand edit.
- FEAT-GT-045 partial: WASM compiles to `wasm32-unknown-unknown`; no `swal-agent-runner` hookup yet.
- FEAT-GT-046 (GitHub showcase sync / force-push clean `main`) needs explicit owner approval.
- Quota rerouting is advisory; token counts are estimates.

Per-phase detail: `docs/handoffs/F0*-HANDOFF.md`.
