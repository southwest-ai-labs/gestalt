# F04 Handoff — Xavier Cognitive Loop + F03 follow-ups

- **Branch:** `feat/gestalt-F04-xavier-cognitive-loop`
- **BASE_SHA:** `8c2b46a` (F03)
- **NEW_SHA:** see `git log -1` (the commit that adds this file)
- **Verify:** `bash scripts/verify-f04.sh` → EXIT=0 in WSL Debian (122 test-result lines ok, `gestalt-router` full suite single-threaded: 70 passed); clippy `-D warnings` clean on router + cli.

## Delivered

| Item | Where | Behaviour |
|---|---|---|
| FEAT-GT-024 | `router.rs` step 3b, `xavier_cognitive::recall_context_via_cli` | If `auto_inject_context` (default true), runs `xavier recall <task> --limit N --json` (explicit argv, 5 s timeout, fail-open) and overrides `XAVIER_CONTEXT` with a bounded, embedding-free summary (`max_context_chars`, default 3200). Legacy BM25/Xavier-HTTP `SEARCH_CONTEXT` still injected first. |
| FEAT-GT-026 | `gestalt decide --title --decision [--rationale] [--run-id] [--remember]` | Builds `DecisionMemory`, posts bus event `decision` (metadata = full record incl. `dedup_key`); `--remember` also calls `xavier remember --kind decision <text>` (10 s, fail-open). |
| FEAT-GT-027 | `gestalt thinking --gated` | Uses `should_trigger_thinking(pending_execs, secs_since_last_insight, cognitive.toml, force)`. Produced insights are enqueued in `.gestalt/pending-insights.json`. |
| FEAT-GT-028 | `gestalt insights list [--json] [--all]`, `approve <id> [--note] [--bus-url]`, `reject <id> [--note]` | File-backed queue; approve posts `insight_approved` to the bus (fail-open, stays approved locally). |
| F03 #1 provider names | `quota_tracker.rs`, `cross_model_review.rs` | Quota keys go through `canonical_provider_key` (`open_ai`/`codex`/`gpt` → `openai`, etc.); `ModelFamily` accepts `family = "openai"` as alias. |
| F03 #2 quota in dispatch | `router.rs` step 3c + 6b | Before dispatch: `select_provider(provider_for_command(cmd), Medium)` → env `GESTALT_QUOTA_PROVIDER`; reroute emits bus `quota_reroute_advised`. After join: `record_usage(provider, estimate_tokens(output))`, saved to `.gestalt/quota-state.json` (fail-open). |
| F03 #3 reviewer timeout | `CrossModelReviewConfig.timeout_secs` (default 120) | `output_with_timeout` kills the reviewer on expiry → error → fail-closed Block. |
| F03 #4 RunReport | `RunReport.review_blocked_branches` (`#[serde(default)]`, in `to_json`) | Populated by the merge loop when the gate blocks. |

New tests: xavier_cognitive 8 (incl. timeout kill on unix, fail-open recall, Windows-path provider parsing), quota alias bucket, review openai-alias/timeout default, CLI `reject_persists_status_without_bus`.

## Smoke
- `gestalt insights list` → `no pending insights`
- `gestalt decide ... --bus-url http://127.0.0.1:9` → `decision decision-0aee… → bus unreachable (not stored)` (fail-open)
- `gestalt insights approve nope` → `Error: Insight not found: nope`

## Deferred / caveats
- **Quota routing is advisory:** an agent's `command` fixes the CLI, so a reroute is only surfaced (env + bus event); actually swapping binaries needs a provider→command map (F05/F06).
- Token usage is a ~4 chars/token estimate of agent stdout only (prompt tokens not counted).
- Task complexity is fixed at `Medium` in dispatch (no classifier yet).
- `decide` without a reachable bus stores nothing unless `--remember` succeeds; no local outbox.
- `xavier recall`/`remember` argv follows the playbook; not verified against a live Xavier CLI here (Xavier MCP/HTTP was down this session) — both paths are fail-open.
- `ModelFamily::from_label` still matches `o1`/`o3` substrings broadly (unchanged).
- Router writes `.gestalt/quota-state.json` relative to the process cwd (also under crate dirs during `cargo test`); ignored via `**/.gestalt/quota-state.json`.
- Bus is still unauthenticated → keep on localhost until F05.

## Checklist
`.gitcore/f04-checklist.json`: all items `done`.
