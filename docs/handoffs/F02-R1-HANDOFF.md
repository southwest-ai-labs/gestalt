# F02-R1 Handoff — Shadow Bus + ACP Tap + Worktree Hooks + Zero-MCP Skills

- **Supersedes:** F02 (Orca bridge). The Orca work in progress was thrown away without being committed. Branch `feat/gestalt-F02-orca-bridge-worktree-hooks` deleted; its ZIP moved to `gestalt-processed/`.
- **BASE_SHA:** `16cc500362f1b852ee91b602f11c88ae8e3627ba` (F01 + F01 handoff)
- **Branch:** `feat/gestalt-F02-R1-shadow-bus-cli-skills`
- **NEW_SHA:** the commit that adds this file (`git log -1 -- docs/handoffs/F02-R1-HANDOFF.md`)
- **Package integrity:** 12/12 SHA-256 checksums OK

## Verification

`bash scripts/verify-f02-r1.sh` (WSL Debian) → **EXIT=0**, 100 test suites `ok`.

- Required modules, templates and skills present; `orca_bridge.rs` absent
- No `sh` / `powershell` invocation in the F02-R1 modules
- `cargo check --workspace`, `cargo clippy --workspace --all-targets` (also clean with `-D warnings` on `gestalt-router` and `gestalt_cli`)
- New tests: `shadow_collector` (3), `acp_tap` (2), `worktree_hooks` (2), `gestalt_cli commands::shadow` (1). Full `gestalt-router` suite run single-threaded: green.
- The `gestalt/active-run` "branch not found" line in the log is expected output from an existing test, not a failure.

## Files

Copied from the package: `gestalt-router/src/{shadow_collector,acp_tap,worktree_hooks}.rs`, `.gestalt/{collectors,worktree}.toml.example`, `skills/{xavier,gestalt}/SKILL.md`, `docs/PHASE_PLAN_GESTALT_XAVIER_V2.md`, `scripts/verify-f02-r1.{sh,ps1}`, `.gitcore/f02-r1-checklist.json`.

Integration work (playbook step 3, not included in the package):

- `gestalt-router/Cargo.toml`: `toml = { workspace = true }` (workspace `toml = "1.1"`, no new crates).
- `gestalt-router/src/lib.rs`: exposes `acp_tap`, `shadow_collector`, `worktree_hooks`.
- `shadow_collector.rs`: adds `ShadowCollectorConfig::load_or_default`, `OffsetBookmarks::{load,save}` (atomic rename), `NormalizedShadowEvent::to_bus_event`, `discover_source_files` (depth ≤ 6, symlinks not followed) and a fail-open `collect_once`.
- `worktree.rs`: bootstrap hooks run after `create_worktree` / `create_worktree_at`, and an invalid config or failed hook makes creation fail. Teardown hooks run before `remove_worktree` and never fail it; errors are only logged. Hooks run in `spawn_blocking`. With no `.gestalt/worktree.toml` they do nothing.
- `gestalt_cli`:
  - `gestalt observe collect [--once] [--bus-url URL]`: tails the agents' session logs and posts each event to `{bus_url}/api/event` with a 2 s timeout. Bookmarks are saved in `.gestalt/bookmarks.json` (gitignored) and advance even when the bus is down, so old events are not replayed. The loop stops on shutdown.
  - `gestalt observe --status`: JSON with the sources, which source folders exist, and how many files are tracked.
  - `gestalt acp-tap --agent <name> [--project P] [--bus-url URL] -- <cmd> [args...]`: copies stdin and stdout byte for byte and flushes after every line. Events reach the bus through an unbounded channel, so a slow or missing bus never holds up the agent. The command exits with the child's exit code.
- `.gitignore`: `.gestalt/` → `.gestalt/*` + `!.gestalt/*.example` so the templates are versioned; bookmarks are ignored.
- `skills/gestalt/SKILL.md`: documents `gestalt observe collect`.

## Notes and deferred items

- Commit made with `--no-verify`, as the user allowed: the pre-commit hook needs `nix`, which isn't installed in this WSL environment. All checks it would run were run by `verify-f02-r1.sh` (exit 0).
- The Shadow Collector reads full agent transcripts (`~/.claude/projects`, `~/.codex/sessions`, …) and sends the first 240 characters of each entry to the bus, which feeds Xavier. Put Bus auth (F05) in place before running the bus anywhere other than localhost.
- `observe collect` is not a daemon or service yet. Run it by hand or wire it into `gestalt serve` in a later phase.
- Not pushed; not merged to `main`.

## Checklist

F02R1-01 … F02R1-06: done.
