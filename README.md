# Gestalt Timeline Orchestrator

> High-performance Rust CLI meta-agent orchestrator and universal bus for multi-agent coordination.

[![CI](https://github.com/southwest-ai-labs/gestalt/actions/workflows/ci.yml/badge.svg)](https://github.com/southwest-ai-labs/gestalt/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.89%2B%20(2021)-orange.svg)](https://www.rust-lang.org)

Gestalt solves the coordination overhead, file collision risk, and traceability loss inherent when running multiple autonomous AI coding agents against a shared codebase. By orchestrating external AI agents in isolated git worktrees, Gestalt executes tasks concurrently, tracks real-time execution events, and automatically integrates resultant code changes. It serves as a unified control plane that bridges autonomous developer tools into a single, cohesive workflow.

## Features

- **Multi-Agent Event Bus**: Real-time event ingress and state persistence (`state.db`) capturing `run_started`, `checkpoint`, and `run_finished` lifecycle telemetry across heterogeneous agents.
- **Git Worktree & VFS Sandboxing**: Isolated execution environments for each agent utilizing local git worktrees and overlay file systems to prevent destructive file stomping.
- **Parallel Task Waves & Integration**: Concurrent agent execution bounded by configurable concurrency limits, followed by automated branch overlap analysis and sequential `git merge-tree` integration.
- **Deterministic Protocols & MCP Bridge**: Built-in Model Context Protocol (MCP) server endpoints alongside deterministic memory and thinking loops to power context retrieval and decision archiving.
- **Agent Lifecycle Observer & Injector**: Background daemon that automatically discovers local AI agent CLIs, injects telemetry hooks, and tracks execution transcripts.

## Quickstart

### Installation

Clone the repository and compile the workspace binaries using Cargo:

```bash
git clone https://github.com/southwest-ai-labs/gestalt.git
cd gestalt
cargo build --release --workspace
```

The compiled `gestalt_cli` binary will be available at `./target/release/gestalt_cli`.

### Prerequisites / Building on NixOS

- Rust **1.89+** (Edition 2021, workspace version `1.0.0`)

```bash
nix-shell --run "cargo check --workspace"
```

### Configuration

Configure optional LLM provider credentials and logging via environment variables:

```bash
export GESTALT_LLM__PROVIDER="openai"              # or anthropic
export GESTALT_LLM__OPENAI__API_KEY="sk-..."
export GESTALT_LLM__ANTHROPIC__API_KEY="sk-ant-..."
export GESTALT_LOG_LEVEL="info"
```

See [gestalt_core/src/application/CONFIG.md](gestalt_core/src/application/CONFIG.md) for the full configuration reference.

### Interactive REPL

Launch the interactive CLI REPL:

```bash
./target/release/gestalt_cli repl
# Or via Cargo:
cargo run --release -p gestalt_cli --bin gestalt_cli -- repl
```

See [gestalt_cli/src/REPL.md](gestalt_cli/src/REPL.md) for REPL commands and shortcuts.

### System Health Verification

Verify environment readiness, database paths, and agent connectivity before running orchestrated workflows:

```bash
./target/release/gestalt_cli doctor
```

### Multi-Agent Orchestration

Discover which built-in coding agent presets (`claude`, `codex`, `gemini`, `opencode`) are installed and have API keys configured on your machine:

```bash
./target/release/gestalt_cli agent list
```

Orchestrate one or more coding agents concurrently on a specific engineering task:

```bash
./target/release/gestalt_cli run \
  --task "Audit Cargo.toml dependencies and optimize build targets" \
  --agents claude \
  --base-ref main \
  --max-parallel 4 \
  --timeout 300
```

You can also pass multiple presets (`--agents claude --agents codex`), override presets in `agent-registry.toml` via `command`, `args`, and `env_pass`, or pass a shell-quoted custom command (`--agents 'my-agent --prompt "fix auth"'`).

### Event Bus Service

Launch the central event bus HTTP server to receive events from connected agents:

```bash
./target/release/gestalt_cli bus serve --host 127.0.0.1 --port 8081
```

Push a manual telemetry event to the bus:

```bash
./target/release/gestalt_cli bus push \
  --agent hermes \
  --event-type run_started \
  --project gestalt \
  --state Running \
  "Started dependency analysis task"
```

### Model Context Protocol (MCP) Server

Serve the MCP tool registry over HTTP or stdio:

```bash
./target/release/gestalt_cli mcp serve --host 127.0.0.1 --port 3000 --transport http
```

### Thin Agent Launcher with Context Tracing

Execute a single external agent wrapped with automatic Xavier context lookup and bus event emission:

```bash
./target/release/gestalt_cli agent exec \
  --agent "cargo check" \
  --task "Verify workspace compilation" \
  --project gestalt \
  --timeout 120
```

### Built-In Agent Tools

Gestalt registers built-in agent tools across workspace inspection, file editing, shell execution, Git operations, and LLM queries:
- **Workspace & Search**: `scan_workspace`, `search_code`
- **File & Shell**: `read_file`, `write_file`, `execute_shell`
- **Git & Repositories**: `git_status`, `git_log`, `git_branch`, `git_add`, `git_commit`, `git_push`, `clone_repo`, `list_repos`
- **AI**: `ask_ai`

## Usage Example

The following annotated transcript demonstrates inspecting system health and executing a multi-agent orchestration run using the `gestalt` CLI:

```text
$ gestalt doctor
🔍 Running Gestalt Doctor Environment Check...
=============================================
✅ Xavier reachability: Healthy (endpoint: http://127.0.0.1:8006)
✅ StateDb open: Success (path: ~/.gestalt/state.db)
✅ Agent registry parse: Success (9 agents loaded)
✅ Bus serve reachability: Reachable (port 8081)
=============================================
Verdict: Healthy! All environment components are fully operational.

$ gestalt agent list
Built-in coding agent presets:
  ✅ claude     binary: found (/usr/local/bin/claude) | api key: set (ANTHROPIC_API_KEY)
  ⚠️ codex      binary: missing (`codex` not on PATH) | api key: unset (set OPENAI_API_KEY)
  ⚠️ gemini     binary: missing (`gemini` not on PATH) | api key: unset (set GEMINI_API_KEY or GOOGLE_API_KEY)
  ⚠️ opencode   binary: missing (`opencode` not on PATH) | api key: unset (set ANTHROPIC_API_KEY or OPENAI_API_KEY or GEMINI_API_KEY or GOOGLE_API_KEY or OPENROUTER_API_KEY)

$ gestalt run --task "Refactor error handling in router" --agents claude --base-ref main --max-parallel 2 --timeout 180
🚀 Gestalt Router Run
   Task: Refactor error handling in router
   Agents: 1
   Base ref: main
   Max parallel: 2
   Timeout: 180s

⚙️  Executing run...

📊 Run Report:
   Run ID: 01JEX8Q4P8Z9M2K3N5R7V1W8X9
   Success: true
   Agents: 1
   Merged branches: 1
   Conflicts: 0
   Events log: ~/.gestalt/events/01JEX8Q4P8Z9M2K3N5R7V1W8X9.jsonl

   ✅ [agent-0] Success
      Changed files: 2
      Duration: 1420ms

📦 AgentWrapper block-level editing:
   ✅ 1 AgentWrapper(s) configured
```

## Architecture

Gestalt is structured as a modular Rust workspace consisting of domain crates, orchestration engines, protocol adapters, and a unified CLI front-end:

```
                                  ┌────────────────────────┐
                                  │      gestalt_cli       │
                                  │   (CLI / Control)      │
                                  └───────────┬────────────┘
                                              │
                    ┌─────────────────────────┼─────────────────────────┐
                    ▼                         ▼                         ▼
        ┌──────────────────────┐  ┌──────────────────────┐  ┌──────────────────────┐
        │    gestalt-router    │  │     gestalt_core     │  │     gestalt_mcp      │
        │ (Orchestration Engine│  │(Domain / VFS / LLM)  │  │ (MCP Tool Server)    │
        └───────────┬──────────┘  └───────────┬──────────┘  └──────────────────────┘
                    │                         │
                    ▼                         ▼
        ┌──────────────────────┐  ┌──────────────────────┐
        │    gestalt-state     │  │    gestalt-search    │
        │ (SQLite StateDb/Bus) │  │(BM25/Tantivy Engine) │
        └──────────────────────┘  └──────────────────────┘
```

Workspace version `1.0.0` (MSRV `1.89`, Edition 2021) consists of **12 active workspace crates**:

- **`gestalt_core`**: Core domain logic, virtual file system (VFS) implementations, belief graphs, and LLM resilience wrappers.
- **`gestalt_cli`**: Primary CLI binary (`gestalt_cli`) exposing subcommands for `run`, `repl`, `bus`, `mcp`, `agent`, `doctor`, `chain`, and `thinking`.
- **`gestalt_mcp`**: Standalone Model Context Protocol (MCP) server (HTTP/SSE + stdio) providing standard AI tool interfaces.
- **`synapse-agentic`**: Primitive agent tools and LLM provider clients.
- **`gestalt-router`**: Multi-agent orchestration engine providing git worktree lifecycle management, process runners, branch integration (`merge-tree`), and event bus handlers.
- **`gestalt-merge`**: 3-way merge engine (Phase 2) for isolated branch integration and conflict resolution.
- **`gestalt-state`**: SQLite-backed state persistence layer (`StateDb`) and `MemState` managing execution timelines, agent states, and event deduplication.
- **`gestalt-ws`**: WebSocket server broadcasting real-time timeline events to connected clients.
- **`gestalt-search`**: Fast local search engine providing offline BM25 lexical indexing via Tantivy.
- **`gestalt-proto`**: Shared protocol data types across Gestalt services.
- **`gestalt-wasm`**: WebAssembly interface and utilities (`wasm32-unknown-unknown`).
- **`gestalt_acp`**: Agent Client Protocol (ACP) integration for IDE tooling.

> Note: `gestalt_swarm/` remains on disk as a legacy standalone crate excluded from root workspace `members`.

## Tech Stack

Rust 2021 edition (MSRV `1.89`), Tokio async runtime, SQLite (`rusqlite`), Git `merge-tree`, Clap CLI parser, Tantivy search, Serde JSON, and Tracing.

## Status

**v1.0.0** — first major release, integrating the F01→F06 chain (see `docs/RELEASE_NOTES_v1.0.0.md`). Final architecture is **Zero-MCP / CLI-first**:

- `gestalt observe collect [--once]` — read-only Shadow Bus collectors for native agent logs (secrets redacted before the bus/Xavier)
- `gestalt acp-tap --agent <name> -- <cmd>` — transparent ACP stdio tap
- `gestalt review --author <family>` — cross-model pre-merge review gate (fail-closed, timeout)
- `gestalt quota status` — per-provider token budgets, recorded on every run
- `gestalt decide` / `gestalt insights list|approve|reject` — Xavier cognitive loop
- `gestalt bus events --project <app>` and `GET /dashboard` — scoped observability (token-gated bus + WS via `GESTALT_BUS_TOKEN`)
- `skills/gestalt/SKILL.md` — agent-facing command reference

Not in 1.0: SurrealDB unified storage (superseded in practice by SQLite + Xavier; ledger status pending pipeline), `swal-agent-runner` WASM hookup, GitHub showcase sync.


## Security

For information about supported versions and how to report vulnerabilities, please see our [Security Policy](SECURITY.md).

## License

Gestalt is distributed under the terms of the MIT License. See [LICENSE](LICENSE) for details.

## Documentation

- [Architecture Overview](ARCHITECTURE.md)
- [Gestalt Run Guide](docs/gestalt-run-guide.md)
- [Interactive REPL Guide](gestalt_cli/src/REPL.md)
- [Configuration Reference](gestalt_core/src/application/CONFIG.md)
- [Gestalt Standalone & Plugin Integration Specification](docs/protocol/GESTALT_PLUGIN_STANDALONE_SPEC.md)
