# GitHub Actions Workflows

CI and automation workflows are **active** in `.github/workflows/`. All 9 `.yml` workflow files in this directory run according to their configured triggers:

| Workflow | Purpose | Triggers |
|---|---|---|
| `agent-dispatcher.yml` | Routes opened issues to best-fit executor agents | `issues` (`opened`), `workflow_dispatch` |
| `benchmarks.yml` | Runs `gestalt_core` benchmarks when core or Cargo manifests change | `pull_request` (`main`, path-filtered) |
| `ci.yml` | Consolidated CI with change detection, sensitive-change `full-ci` label gate, `fmt`, `clippy`, workspace/doc/`gestalt_swarm` tests, WASM/binary builds, security audit, skill lints, workflow lint, and `ci-gate` | `pull_request` (`opened`, `synchronize`, `reopened`, `labeled`, `unlabeled`), `push` (`main`) |
| `guardian-agent.yml` | Evaluates PR CI/review readiness for auto-merge decisions | `pull_request`, `workflow_dispatch` |
| `jules-auto-merge.yml` | Monitors Jules pull request sessions for automated integration | `pull_request` (`main`) |
| `planner-agent.yml` | Generates atomic issues from architecture documentation | `workflow_dispatch`, weekly `schedule` |
| `pr-body-check.yml` | Report-only check verifying SWAL PR template headings and fenced validation output blocks | `pull_request` (`main`) |
| `release.yml` | Runs quality gates and builds release artifacts | `push` (tags `v*.*.*`), `workflow_dispatch` |
| `swal-agent-runner-ci.yml` | Builds and tests the Node.js `swal-agent-runner` package | `push` (`main`, path-filtered), `pull_request` (`main`, job-level change detection) |

## Sensitive-Change Gating (`full-ci` Label)

Pull requests touching authentication, mesh networking, secrets filtering, dependency manifests, consensus/crypto modules, CI workflows, or renamed test files are flagged by `scripts/check_sensitive_pr.py`.

- Without the `full-ci` label, `Full-CI Label Gate` (`label-gate`) and `CI Gate` (`ci-gate`) fail with `NEEDS-LABEL: full-ci` and list every matched path.
- Applying the `full-ci` label automatically triggers a fresh CI run, bypasses path-based job skips, and requires every workspace, doc-test, nested `gestalt_swarm`, WASM, CLI binary, security audit, skill lint, workflow lint, and hygiene job to pass.
- Repository label setup (one-time maintainer command):
  ```bash
  gh label create full-ci --color B60205 --description "Approve full CI verification for sensitive changes (auth, mesh, secrets, dependencies, consensus/crypto, CI, test renames)"
  ```

## Legacy Disabled Workflows

The sibling directory `.github/workflows.disabled/` holds legacy copies only and is **not** executed by GitHub Actions. It is retained on disk for compatibility with existing GitCore verification scripts (`.gitcore/scripts/implementation-score.ps1`).
