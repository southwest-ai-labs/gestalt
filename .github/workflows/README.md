# GitHub Actions Workflows

CI and automation workflows are **active** in `.github/workflows/`. All 9 `.yml` workflow files in this directory run according to their configured triggers:

| Workflow | Purpose | Triggers |
|---|---|---|
| `agent-dispatcher.yml` | Routes opened issues to best-fit executor agents | `issues` (`opened`), `workflow_dispatch` |
| `benchmarks.yml` | Runs workspace benchmarks on pull requests to `main` | `pull_request` (`main`) |
| `ci.yml` | Full Rust CI: `fmt`, `clippy`, per-crate and workspace tests, doctests, WASM, binary build, security audit | `pull_request`, `push` (`main`) |
| `guardian-agent.yml` | Evaluates PR CI/review readiness for auto-merge decisions | `pull_request`, `workflow_dispatch` |
| `jules-auto-merge.yml` | Monitors Jules pull request sessions for automated integration | `pull_request` (`main`) |
| `planner-agent.yml` | Generates atomic issues from architecture documentation | `workflow_dispatch`, weekly `schedule` |
| `release.yml` | Runs quality gates and builds release artifacts | `push` (tags `v*.*.*`), `workflow_dispatch` |
| `rust-ci.yml` | Runs Rust formatting, clippy, workspace tests, security audit, and skill lints | `push` (`main`), `pull_request` (`main`) |
| `swal-agent-runner-ci.yml` | Builds and tests the Node.js `swal-agent-runner` package | `push` (`main`), `pull_request` (`main`) |

## Legacy Disabled Workflows

The sibling directory `.github/workflows.disabled/` holds legacy copies only and is **not** executed by GitHub Actions. It is retained on disk for compatibility with existing GitCore verification scripts (`.gitcore/scripts/implementation-score.ps1`).
