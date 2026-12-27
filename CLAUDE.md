# CLAUDE.md — Gestalt Development Guide

Gestalt is a multi-agent orchestration framework in Rust: VFS-isolated
agent execution, event broadcasting, persistent state, and MCP/ACP
protocol surfaces. Design non-negotiables live in `AGENTS.md` (read it
first); this file only maps the repo as it is today.

## Workspace (root `Cargo.toml`)

Edition 2021, `rust-version = "1.89"`, resolver 2, workspace version `1.0.0`.
12 members:

| Crate | Role |
|---|---|
| `gestalt_core` | Core domain: agents, tools, VFS, LLM adapters, registry |
| `gestalt_cli` | CLI binary (`gestalt_cli`): REPL, tasks, event-bus/server commands |
| `gestalt_mcp` | Standalone MCP server (HTTP/SSE + stdio) exposing Gestalt tools |
| `synapse-agentic` | Primitive agent tools and provider clients |
| `gestalt-router` | Orchestration specs, routing, run states |
| `gestalt-merge` | 3-way merge engine (Phase 2) for isolated branches |
| `gestalt-state` | SQLite StateDB + DashMap MemState |
| `gestalt-ws` | WebSocket server broadcasting timeline events |
| `gestalt-search` | Local Tantivy BM25 full-text search (offline) |
| `gestalt-proto` | Shared protocol types |
| `gestalt-wasm` | WebAssembly interface/utilities (`wasm32-unknown-unknown`) |
| `gestalt_acp` | Agent Client Protocol (ACP) for IDE integration |

`gestalt_swarm/` exists on disk but is a legacy standalone crate with its
own workspace — excluded from root `members`, never re-add it (see
`AGENTS.md` §5). CI tests it separately (`test-swarm` in `ci.yml`).

## Verification gate (must pass before claiming done)

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
./scripts/audit-cargo.sh
```

`cargo audit` is gating (no error suppression): `scripts/audit-cargo.sh`
honours time-limited ignores in `.cargo/audit_ignore.txt`; expired entries
and any new advisory fail the build. Warnings stay visible in the output.

## Build & run

```bash
cargo build --release -p gestalt_cli   # CLI binary -> target/release/gestalt_cli
cargo run --release -p gestalt_cli -- serve
cargo test -p gestalt-router           # single crate, when iterating
```

## Key dependencies (`[workspace.dependencies]`)

tokio, serde/serde_json, clap, axum/tower, git2, rusqlite (bundled SQLite),
dashmap, reqwest (rustls), anyhow/thiserror, tracing, mcp-protocol-sdk.

## Rules that bite (from `AGENTS.md`)

- All agent FS access goes through the VFS overlay port
  (`gestalt_core::ports::outbound::vfs`); no writes to the host FS outside
  the overlay, no path escaping above the virtual root.
- Run state is deterministic: `AgentState` transitions recorded in the
  central `RunManifest`, never only in memory.
- Work on isolated feature branches; integration goes through the router
  merge flow. No direct unvalidated commits to `main`.
- LLM calls use the resilience/failover layer and return structured
  failure/timeout states instead of panicking.

## CI

`.github/workflows/ci.yml` runs path-filtered jobs (`fmt`, `clippy`, workspace
tests, doc-tests, `gestalt_swarm` tests, WASM, release binary, security audit,
skill lint, workflow lint) gated by `ci-gate` on PRs and unconditionally on
push to `main`. `.github/workflows/benchmarks.yml` and
`.github/workflows/swal-agent-runner-ci.yml` are path-filtered to their
respective scopes.
