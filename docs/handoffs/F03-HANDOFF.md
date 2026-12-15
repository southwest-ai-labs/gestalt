# F03 Handoff — Cross-Model Review Gate + Quota-Aware Router

- **BASE_SHA:** `d76ac262b27a8a732e987fe139600c5aca0961b6` (F02-R1)
- **Branch:** `feat/gestalt-F03-cross-model-review-quota`
- **NEW_SHA:** the commit that adds this file (`git log -1 -- docs/handoffs/F03-HANDOFF.md`)
- **Package integrity:** 7/7 SHA-256 checksums OK

## Verification

`bash scripts/verify-f03.sh` (WSL Debian) → **EXIT=0**, 75 test suites `ok`.

- `cargo check` and `clippy` across the workspace; also clean with `-D warnings` on `gestalt-router` and `gestalt_cli`.
- Tests: `cross_model_review` (5: 3 from the package plus 2 added here, the inactive-without-config and fail-closed cases), `quota_tracker` (1), full `gestalt-router` suite run single-threaded.
- Smoke tests: `gestalt quota status` prints the budget table; `gestalt review --author codex --base 16cc500 --dry-run` picks the `claude` reviewer (anthropic) and builds a 13,345-character prompt; `gestalt acp-tap --help` OK.

## Files

Copied from the package: `gestalt-router/src/{cross_model_review,quota_tracker}.rs`, `.gestalt/{review,quota}.toml.example`, `scripts/verify-f03.{sh,ps1}`, `.gitcore/f03-checklist.json`.

Integration work (playbook step 3):

- `cross_model_review.rs`:
  - `load_active_gate`: the gate is active only when `.gestalt/review.toml` exists and has `enabled = true`.
  - `run_cli_review`: calls the reviewer CLI with explicit arguments, the prompt being the last one.
  - `review_branch`: fails closed, so any error becomes a `Block` decision.
  - `git_diff_for_review`.
- `router.rs`: before each `SerialMergeQueue::enqueue_and_merge` call, the active gate reviews the agent's branch. The agent's `command` (for example `claude` or `codex`) determines the author's model family. Each decision goes to the bus as `review_approved` or `review_blocked`, with the `ReviewDecision` as metadata. A blocked branch is skipped. An invalid `review.toml` aborts the run (`InvalidSpec`) and cleans up its worktrees.
- `gestalt_cli`: `gestalt quota status [--json]` and `gestalt review --author <x> [--base main] [--dry-run]`, which exits with code 2 when the review blocks. Code is in `commands/review_quota.rs`.
- `skills/gestalt/SKILL.md`: two compact lines for `review` and `quota`.

## Deferred items and notes

- Nothing calls `QuotaState::record_usage` yet, and `select_provider` is not wired into agent dispatch. Hook it into the run pipeline in F04 or F05 using the agents' token telemetry.
- A branch blocked by the review is skipped but doesn't appear in `RunReport`; the only record is the `review_blocked` bus event. Consider a `review_blocked` field in the report.
- The reviewer call has no timeout of its own (CLI `output()`).
- Provider names differ: the review config uses `open_ai` (serde snake_case of `OpenAi`), the quota config uses `openai`.
- In `ModelFamily::from_label`, matching on "o1"/"o3" is broad and could misclassify labels that happen to contain those characters.
- Commit made with `--no-verify`, as the user allowed, because the pre-commit hook needs `nix`. All the checks were run by `verify-f03.sh` (exit 0).
- Not pushed; not merged to `main`.

## Checklist

F03-01 … F03-05: done.
