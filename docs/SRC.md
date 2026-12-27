# SRC.md — Gestalt Rust

> AI Agent Orchestration Platform — CLI-first, Rust-powered.
> Multi-Agent Codebase Router with git worktree isolation.

## Project

- **Name:** gestalt
- **Version:** `1.0.0` (MSRV: Rust `1.89`, Edition 2021)
- **Type:** Rust workspace (12 crates active, 1 excluded)
- **Description:** Orchestrate AI coding agents in parallel via isolated git worktrees, detect file overlaps, and integrate branches automatically.
- **Tech Stack:** Rust 2021 (MSRV 1.89), tokio, serde, clap, git2, rusqlite, axum, tantivy

## Directory Structure

```
gestalt/
├── Cargo.toml                      # Workspace root
├── gestalt_core/                   # Core: VFS, LLM adapters, auth, MCP client, tools
├── gestalt_cli/                    # CLI binary (`gestalt_cli`): run, repl, serve, exec, bus, mcp
├── gestalt_mcp/                    # Standalone MCP server (HTTP/SSE + stdio)
├── synapse-agentic/                # Tool registry + primitive agent tools and provider clients
├── gestalt-router/                 # Multi-agent orchestration engine
│   └── src/
│       ├── lib.rs                  # Module declarations
│       ├── run.rs                  # RunSpec, AgentSpec, RunReport, AgentResult, RouterError, ConflictInfo
│       ├── run_state.rs            # RunManifest, AgentState
│       ├── router.rs               # Router::execute() — main pipeline orchestrator
│       ├── agent.rs                # AgentRunner trait, SubprocessRunner impl
│       ├── worktree.rs             # WorktreeManager (create, list, remove, prune)
│       ├── checkpoint.rs           # Per-agent git commit with symlink-escape detection
│       ├── integrate.rs            # integrate_branches() — sequential merge-tree
│       ├── overlap.rs              # OverlapDetector — file intersection analysis
│       ├── timeline.rs             # StateDbEventLog / timeline events
│       ├── doctor.rs               # Orphaned run cleanup and recovery
│       └── process.rs              # ProcessManager with CancellationToken
├── gestalt-merge/                  # 3-way merge engine (Phase 2) for isolated branches
├── gestalt-state/                  # SQLite StateDB + DashMap MemState
├── gestalt-ws/                     # WebSocket server broadcasting timeline events
├── gestalt-search/                 # Local Tantivy BM25 full-text search (offline)
├── gestalt-proto/                  # Shared protocol types
├── gestalt-wasm/                   # WebAssembly interface/utilities (wasm32-unknown-unknown)
├── gestalt_acp/                    # Agent Client Protocol (ACP) for IDE integration
├── gestalt_swarm/                  # **EXCLUDED** Legacy swarm coordinator (not in workspace)
├── docs/                           # SRS, guides, architecture
│   └── SRS/                        # Requirements, architecture map
└── .gitcore/                       # GitCore protocol: features.json, planning
```

## Crate Map (12 Active Workspace Crates + 1 Excluded)

| Crate | Type | Role | Status |
|-------|------|------|--------|
| `gestalt_core` | lib | Core domain, VFS, LLM adapters, auth, MCP client, tools | Active |
| `gestalt_cli` | bin | CLI binary (`gestalt_cli`): `run`, `repl`, `bus`, `mcp`, `doctor` | Active |
| `gestalt_mcp` | lib+bin | Standalone MCP server (HTTP/SSE + stdio) | Active |
| `synapse-agentic` | lib | Primitive agent tools and provider clients | Active |
| `gestalt-router` | lib | Orchestration specs, routing, worktrees, merge, telemetry | Active |
| `gestalt-merge` | lib | 3-way merge engine (Phase 2) for isolated branches | Active |
| `gestalt-state` | lib | SQLite `StateDb` + DashMap `MemState` | Active |
| `gestalt-ws` | lib | WebSocket server broadcasting timeline events | Active |
| `gestalt-search` | lib | Local Tantivy BM25 full-text search (offline) | Active |
| `gestalt-proto` | lib | Shared protocol types | Active |
| `gestalt-wasm` | lib | WebAssembly interface/utilities (`wasm32-unknown-unknown`) | Active |
| `gestalt_acp` | lib | Agent Client Protocol (ACP) for IDE integration | Active |
| `gestalt_swarm` | bin | Legacy standalone swarm coordinator (not in workspace) | Excluded |

## Test Coverage

| Crate | Test files | Tests count | Compiles? | Real % passing |
|-------|-----------|-------------|-----------|---------------|
| gestalt_core | — | — | ✅ | Unknown |
| gestalt_cli | — | — | ✅ | N/A (binary) |
| gestalt-router | 7 test files | 119 tests | ✅ | **100%** (119/119 pass) |
| synapse-agentic | — | — | ✅ | Unknown |

All 119 tests in `gestalt-router` pass. Test categories:
- agent_tests: 15/15 — AgentSpec, AgentResult, SubprocessRunner construction
- checkpoint_tests: 16/16 — git checkpoint creation, symlink detection, binary files
- doctor_tests: 12/12 — orphaned run detection, pruning, manifest handling
- integration_test: 16/16 — full pipeline integration, event log, overlap info
- overlap_tests: 13/13 — overlap detection, mergeability, 50+ branch performance
- router_tests: 46/46 — comprehensive integration tests across all modules
- worktree unit: 1/1 — worktree lifecycle

> **Note:** `test_doctor_pruning_and_orphans` sets `GESTALT_HOME` env var; run with `--test-threads=1` to avoid parallel-test env interference.

## Known Issues (Fixed)

### ~~find_overlaps hardcoded `"."` path~~ ✅ FIXED
`router.rs:282` previously passed `Path::new(".")` to `find_overlaps()` instead of the actual repository path. The Router now resolves `std::env::current_dir()` properly, matching the pattern used by `WorktreeManager`.

### ~~Test compilation errors~~ ✅ FIXED
`router_tests.rs` imported `find_overlaps_in_repo` but the test functions called `find_overlaps` (the wrapper function). Import changed to `find_overlaps`.

### ~~integrate_branches tree vs commit SHA mismatch~~ ✅ FIXED
`integrate.rs` step 3 passed `current_commit` (a commit SHA) as the tree argument to `git commit-tree`. Now resolves the tree SHA from the intermediate commit via `git rev-parse <commit>:`.

## Build / Run

```bash
# Check compilation
PKG_CONFIG_PATH=<openssl-pkgconfig> cargo check --workspace

# Run all tests (sequential to avoid env interference)
PKG_CONFIG_PATH=<openssl-pkgconfig> cargo test -p gestalt-router -- --test-threads=1

# Run multi-agent orchestration
cargo run -p gestalt_cli -- run --task "..." --agents "cmd1,cmd2" --base-ref main

# Run REPL
cargo run -p gestalt_cli -- repl
```

## Status

✅ Project active — iberi22/gestalt — SouthWest AI Labs
✅ Wave 1 complete (Router Foundation) — 119 tests passing
📅 Last verified: 2026-07-29
