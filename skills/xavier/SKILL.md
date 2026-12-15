---
name: xavier-cli
description: Query Xavier cognitive memory and AST Code Graph via CLI + local code execution (Zero-MCP, minimal tokens).
---
# Xavier CLI & Code Execution Skill

Use Xavier **only via CLI or short local scripts** — do NOT install or load an MCP server.
Shadow observability is automatic via Gestalt Bus; **do not waste tokens manually logging routine steps**.

## Token-Efficient Pattern (Code Execution First)
Never dump large raw JSON outputs into context. Always filter locally with `--limit`, `jq`, or a 3-line Python script so only the exact lines you need enter context.

## Core Commands
- Discover flags on demand: `xavier --help` / `xavier <subcommand> --help`
- Semantic + BM25 memory recall (compact):
  `xavier recall "<query>" --limit 5 --json | python3 -c "import sys,json; [print(x.get('id'), x.get('summary') or x.get('content','')[:160]) for x in json.load(sys.stdin)]"`
- AST Code Graph symbol lookup (instead of grepping whole repo):
  `xavier graph query "<symbol_or_file>" --limit 10 --json`
- Save an explicit architectural decision (only for major decisions, not routine logs):
  `xavier remember --kind decision "<concise decision + rationale>"`
