# F06 Handoff — Dashboards, real WASM build, v1.0.0-rc1 (final phase)

- **Branch:** `feat/gestalt-F06-dashboards-wasm-release`
- **BASE_SHA:** `bd9a876` (F05)
- **NEW_SHA:** the commit adding this file (`git log -1`)
- **Full chain:** `9e67c59` (main) → `d172976` F01 → `16cc500` F01 handoff → `d76ac26` F02-R1 → `8c2b46a` F03 → `381573e` F04 → `bd9a876` F05 → F06
- **Verify:** `bash scripts/verify-f06.sh` → EXIT=0 (WSL Debian; workspace check, clippy `-D warnings`, `gestalt-router` single-threaded suite) + `gestalt_cli` `bus_api_test` / `bus_auth_test` green.

## Delivered
| Item | Result |
|---|---|
| FEAT-GT-031/032 | Bus serves `GET /dashboard` (embedded `dashboard/index.html`, CSP header) and `GET /api/dashboard/{events,thinking,quota}`. API routes sit behind `auth_middleware` → `BusSecurityConfig::authorize`. Events come from StateDb via `dashboard_api::timeline_row_to_event` (new), project filter uses F05 `label_matches`. |
| Dashboard XSS fix | The provided page interpolated server data (agent transcript snippets, insight text) into `innerHTML` unescaped. Added `esc()` on every interpolated value, numeric coercion for quota bars. |
| FEAT-GT-045 | `wasm32-unknown-unknown` target installed in WSL (`rustup target add`); `bash scripts/build-wasm.sh` → `target/wasm32-unknown-unknown/release/gestalt_wasm.wasm` (491 KB). No `MockGestaltEngine` exists in code (only in plan docs), so nothing to retire. Marked **PARTIAL**: no `swal-agent-runner` hookup. |
| README / release | `BETA / WIP` removed → `v1.0.0-rc1` with Zero-MCP command map; `docs/RELEASE_NOTES_v1.0.0.md`. |
| Roadmap | 031/032 DONE, 045 PARTIAL; summary now DONE 40 / PARTIAL 2 / WAVE-9 2 / PENDING 4. |

## Smoke (live bus, `GESTALT_BUS_TOKEN=smoke-token-123`, port 18099)
- `/dashboard` → `200 text/html; charset=utf-8`
- `/api/dashboard/events` without token → `401`; with Bearer → `{"total_matched":0,"events":[]}`
- `/api/dashboard/quota` with `x-gestalt-token` → anthropic/google/openai rows
- `/api/dashboard/thinking` → zero counts

## Not done — needs owner decision
1. **`.gitcore/features.json` / `implementation-score.json` (F06-03 = `blocked_needs_owner`).** The playbook asks to hand-set `feat-unified-storage` to `superseded` and register F01–F06 capabilities. The workspace GitCore rule forbids changing feature `status` by hand ("a green pipeline run promotes it") and `scripts/verify-pipeline.sh` does not exist in this repo, so the ledger was left untouched.
2. **FEAT-GT-046** (GitHub showcase sync = force-push clean `main`) stays PENDING — requires your explicit approval.
3. **Merge to `main`:** nothing pushed or merged. Branches are stacked; merging `feat/gestalt-F06-dashboards-wasm-release` brings in F01→F06.

## Final checklist before merge
- [ ] Review `docs/handoffs/F01..F06-HANDOFF.md` deferred items (advisory quota routing, CLI-only scope filtering, telemetry only on success)
- [ ] Decide ledger handling for `feat-unified-storage`
- [ ] Run CI (`ci.yml`, `rust-ci.yml`) on a pushed branch / PR — `cargo audit` (`scripts/audit-cargo.sh`) was not run in this session
- [ ] Tag `v1.0.0` after merge
