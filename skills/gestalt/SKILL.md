---
name: gestalt-cli
description: Run parallel isolated agents, inspect timeline/insights, and orchestrate worktrees via Gestalt CLI + code execution (Zero-MCP).
---
# Gestalt CLI & Code Execution Skill

Use Gestalt **only via CLI or short local scripts** — do NOT install or load an MCP server.
Gestalt's Shadow Collector observes your session logs and ACP streams automatically in the background.

## Token-Efficient Pattern (Code Execution First)
Filter timelines, diffs, and bus events in code (`jq` / `python3`) before printing to stdout so only concise summaries enter context.

## Core Commands
- Discover subcommands on demand: `gestalt --help`
- Launch parallel isolated worktree run: `gestalt run --task <description> --agents <command>`
- Check recent synthesized insights (deterministic ThinkingLoop):
  `gestalt thinking --window 1440` (minutes; default `30`)
- Inspect bus status or shadow collector health:
  `gestalt observe --status`
- Forward native agent session logs to the Event Bus (read-only, bookmarked):
  `gestalt observe collect [--once]`
- Wrap any ACP-compatible agent passively without perturbing it:
  `gestalt acp-tap --agent <name> -- <agent_command> [args...]`
- Cross-model review of HEAD (exit 2 = blocked): `gestalt review --author <claude|codex|gemini> [--base main] [--dry-run]`
- Provider quota vs budgets: `gestalt quota status [--json]`
- Decision memory: `gestalt decide --title <t> --decision <d> [--rationale <r>] [--remember]`
- Insight approval queue: `gestalt insights list [--json] [--all]` · `gestalt insights approve|reject <id> [--note ...]`
- Scoped bus history: `gestalt bus events --project <app> [--instance <inst>] [--json]` · run telemetry: `gestalt run ... --telemetry-json [--telemetry-out <path>]`
