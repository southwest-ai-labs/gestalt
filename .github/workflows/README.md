# GitHub Actions Workflows

CI and automation workflows are **active** in `.github/workflows/`. All 9 `.yml` workflow files in this directory run according to their configured triggers:

| Workflow | Purpose | Triggers |
|---|---|---|
| `agent-dispatcher.yml` | Routes opened issues to best-fit executor agents | `issues` (`opened`), `workflow_dispatch` |
| `benchmarks.yml` | Runs `gestalt_core` benchmarks when core or Cargo manifests change | `pull_request` (`main`, path-filtered) |
| `ci.yml` | Consolidated CI with change detection, `fmt`, `clippy`, workspace/doc/`gestalt_swarm` tests, WASM/binary builds, security audit, skill lints, workflow lint, and `ci-gate` | `pull_request`, `push` (`main`) |
| `guardian-agent.yml` | Evaluates PR CI/review readiness for auto-merge decisions | `pull_request`, `workflow_dispatch` |
| `jules-auto-merge.yml` | Monitors Jules pull request sessions for automated integration | `pull_request` (`main`) |
| `planner-agent.yml` | Generates atomic issues from architecture documentation | `workflow_dispatch`, weekly `schedule` |
| `pr-body-check.yml` | Report-only check verifying SWAL PR template headings and fenced validation output blocks | `pull_request` (`main`) |
| `release.yml` | Runs quality gates and builds release artifacts | `push` (tags `v*.*.*`), `workflow_dispatch` |
| `swal-agent-runner-ci.yml` | Builds and tests the Node.js `swal-agent-runner` package | `push` (`main`, path-filtered), `pull_request` (`main`, job-level change detection) |

## Legacy Disabled Workflows

The sibling directory `.github/workflows.disabled/` holds legacy copies only and is **not** executed by GitHub Actions. It is retained on disk for compatibility with existing GitCore verification scripts (`.gitcore/scripts/implementation-score.ps1`).
