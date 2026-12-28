# AGENTS.md — Gestalt Agent Design Non-Negotiables

> **SWAL goal:** `docs/SWAL/GOAL.md` (monorepo) · local: `.gitcore/docs/SWAL_GOAL.md`
> Pro = SWAL node · Xavier memory · edge-mesh namespaces · no Stripe Pro · GitCore 3.8
> Gestalt = **tool** pública del ecosistema (vitrina técnica): orquestador multi-agente,
> bus de eventos universal (trazabilidad quién/llm/proveedor/decisión → Xavier kind=execution),
> Thinking Loop (kind=insight), VFS/isolación, conflictos, merge. No es producto de negocio.

Welcome! This document outlines the absolute design non-negotiables (reglas inquebrantables de diseño) for developers creating, extending, or maintaining agents within the Gestalt framework.

## 🛑 Design Non-Negotiables

### 1. VFS Isolation & Sandboxing
- **Always Use OverlayFs:** Agents must never write directly to the local host filesystem outside of their designated, isolated VFS overlay. All reads and writes must go through the VFS port (`gestalt_core::ports::outbound::vfs`).
- **No Path Escaping:** Path traversal or escaping above the virtual root is strictly prohibited. Security and sandboxing are foundational design goals.

### 2. Deterministic State Management
- **Strict State Transitions:** Every agent execution run must map cleanly onto `AgentState` enum values (`Pending`, `Running`, `Success`, `Timeout`, `Crashed`, `NoChanges`, `Quarantined`).
- **Run Manifests:** Agent state changes must be updated deterministically inside the central `RunManifest`. State must never be kept solely in-memory or in local transient variables.

### 3. Isolated Code Integration
- **Feature Branch Integration:** Agents work in isolated feature/worktree branches. Integration to the target or `integration_branch` must go through the proper router merge flow (`gestalt-merge` or orchestration router).
- **No Direct Main Commits:** Direct unvalidated commits to production/main branches of primary workspaces are prohibited.

### 4. LLM Provider Resilience & Failover
- **Automatic Fallbacks:** Any LLM caller must utilize the resilience layer to gracefully fall back (e.g., from OpenAI to Anthropic/DeepSeek) on credential errors or API timeouts.
- **Fail Gracefully:** Never panic or crash due to rate-limiting or service-down events; always capture structured error logs and return a clean failure/timeout agent state.

### 5. Workspace Crate Exclusion
- **`gestalt_swarm` is already excluded** from the Cargo workspace (`Cargo.toml` `members`) — done in PR #457. Do not re-add it; the crate remains on disk as legacy-only and is not built by workspace/`cargo check --workspace`.
- Active workspace members (12 crates; workspace version `1.0.0`, MSRV `1.89`): `gestalt_core`, `gestalt_cli`, `gestalt_mcp`, `synapse-agentic`, `gestalt-router`, `gestalt-merge`, `gestalt-state`, `gestalt-ws`, `gestalt-search`, `gestalt-proto`, `gestalt-wasm`, `gestalt_acp`.

### 6. Source of Truth & Pull Request Standards
- **`main` Code Beats Stale Docs:** When documentation (`ARCHITECTURE.md` or other prose) conflicts with the codebase on `main`, **`main` code is the source of truth**. Verify behavior against source code before acting and update stale docs rather than following outdated prose.
- **Standardized PR Template & Raw Validation Output:** Every pull request must follow `.github/PULL_REQUEST_TEMPLATE.md`, including raw validation command invocations and outputs, 500-line diff cap check, open-PR deduplication check, `NEEDS-LABEL: full-ci` notice where applicable, `features.json` status immutability confirmation, failing-first test notes, and benchmark notes when `gestalt_core/**` changes.

---

## 🚀 Key Framework Packages

| Package | Purpose | Path |
|---------|---------|------|
| `gestalt_core` | Core domain, VFS, LLM adapters, registry | `gestalt_core/` |
| `gestalt_cli` | CLI binary (`gestalt_cli`): REPL, tasks, bus/server commands | `gestalt_cli/` |
| `gestalt_mcp` | Standalone MCP server (HTTP/SSE + stdio) exposing Gestalt tools | `gestalt_mcp/` |
| `synapse-agentic` | Primitive agent tools and provider clients | `synapse-agentic/` |
| `gestalt-router` | Orchestration specs, routing, run states | `gestalt-router/` |
| `gestalt-merge` | Isolated branch merging and conflict resolution | `gestalt-merge/` |
| `gestalt-state` | SQLite StateDB + DashMap MemState | `gestalt-state/` |
| `gestalt-ws` | WebSocket event broadcasting | `gestalt-ws/` |
| `gestalt-search` | Local Tantivy BM25 full-text search (offline) | `gestalt-search/` |
| `gestalt-proto` | Shared protocol types | `gestalt-proto/` |
| `gestalt-wasm` | WebAssembly interface/utilities (`wasm32-unknown-unknown`) | `gestalt-wasm/` |
| `gestalt_acp` | Agent Client Protocol (ACP) for IDE integration | `gestalt_acp/` |

## 🛠️ Essential Development Tasks

### Local Git Hooks
Install the local pre-commit, commit-msg, post-commit, and pre-push hooks on POSIX hosts:
```bash
./hooks/install.sh
```
The POSIX pre-commit hook (`hooks/pre-commit.sh`) works on both Nix and non-Nix hosts and runs workspace formatting, strict Clippy, workspace build, targeted unit tests, security checks, plus staged subproject checks when files under `gestalt_swarm/` or `swal-agent-runner/` are modified.

### Formatting & Linting
Enforce style guidelines across the workspace and standalone subprojects:
```bash
# Rust workspace (12 member crates)
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings

# Standalone gestalt_swarm crate (when modified)
cargo fmt --manifest-path gestalt_swarm/Cargo.toml --check
cargo clippy --manifest-path gestalt_swarm/Cargo.toml --all-targets -- -D warnings

# swal-agent-runner (when modified; requires `npm ci` in swal-agent-runner/)
(cd swal-agent-runner && npm run lint && npm test)
```

### Workspace, Doc-Test, Router, and `gestalt_swarm` Tests
Run the full Rust test suites matching CI (or target a single crate when iterating):
```bash
# Full workspace unit/integration tests and doc-tests
cargo test --workspace --all-targets
cargo test --workspace --doc

# Single-crate fast iteration (e.g., orchestration router)
cargo test -p gestalt-router

# Standalone legacy nested workspace
(cd gestalt_swarm && cargo test --all-targets)
```

### WASM & Release Binary Builds
Verify the WebAssembly target and release CLI binary:
```bash
cargo build -p gestalt-wasm --target wasm32-unknown-unknown
cargo build --release -p gestalt_cli
```

### Security Audit
Audit `Cargo.lock` against the RustSec advisory database (respecting `.cargo/audit_ignore.txt`):
```bash
./scripts/audit-cargo.sh
```

### Skill Lint Tests
Run the skill frontmatter and coverage lint scripts:
```bash
bash skills/gestalt-acp-ide/tests/skill_lint_test.sh
bash skills/gestalt-agent-mesh/tests/skill_lint_test.sh
```

### SWAL Agent Runner (Node.js)
When modifying `swal-agent-runner/**`, run the same TypeScript lint, Vitest suite, audit, and production build checks executed in CI:
```bash
cd swal-agent-runner
npm ci
npm audit --audit-level=high
npm run lint
npm test
npm run build
```

### Benchmarks
When modifying `gestalt_core/**` or root Cargo manifests:
```bash
cargo bench -p gestalt_core --bench core_bench
```

### Workflow Security Linting
Lint GitHub Actions workflows locally before opening a pull request:
```bash
uvx zizmor==1.33.1 --offline .github/workflows/
# or: pipx run zizmor==1.33.1 --offline .github/workflows/
```

<!-- SWAL-ROUTING-START -->
## SWAL Routing Minimalista (SDD Hibrido F1)
> Antes de crear `.gitcore/sdd/` aplica routing organico (gentle-ai v2.3.0).
> - **Direct inline**: 1-3 files trivial -> inline sin delegar, sin SDD
> - **Delegated direct**: 4+ files o 2+ non-trivial -> delegate_task con Xavier skill search, sin SDD
> - **Optional SDD**: ambiguedad alta -> proponer SDD opcional, si SI crear `.gitcore/sdd/specs/###-feat/onepage.md` (1 pagina spec P1 + plan HOW minimo + tasks [P])
> Ver skill `sdd-hibrido` (`~/.hermes/skills/sdd-hibrido/references/routing.md`). `rm -rf .gitcore/sdd` limpia sin tocar features.json.
<!-- SWAL-ROUTING-END -->

<!-- SWAL-REGISTRY-START -->
## Skill Registry + Xavier Indexer (F1b)
> Skills viven FUERA de `.gitcore` (global `~/.hermes/skills` + proyecto `.skills/`). GitCore solo referencia via `.atl/skill-registry.md` + cache `.skill-registry.cache.json` y opcional `.gitcore/skill-registry.json`.
> - Refresh: `~/.hermes/scripts/skill-registry-refresh.sh --cwd <proyecto>`
> - Index: `~/.hermes/scripts/xavier-index-skills.sh --cwd <proyecto>` (Xavier tags [skill])
> - Antes de delegar: `xavier_search(tags=[skill]) -> skill_view(paths)`
> Ver skills `skill-registry` y `xavier-skill-indexer`.
<!-- SWAL-REGISTRY-END -->

<!-- SWAL-SDD-START -->
## SDD One-Page + SRS Mapping
> Spec efimero `.gitcore/sdd/specs/###-feat/onepage.md` referencia `REQ-xxx` durable de `docs/SRS/REQUIREMENTS.md` (IEEE 830 reduced). Drift detector `srs-src-drift-detector` mantiene traceabilidad. Docs humanos estables en `docs/`, specs AI en `.gitcore/sdd/` aislado.
<!-- SWAL-SDD-END -->
