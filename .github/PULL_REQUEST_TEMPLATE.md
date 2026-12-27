## Summary

Describe the changes in this pull request and why they are needed.

- Related issue:

## Validation Output

Paste raw validation command invocations and outputs (at least the final 20 lines of each command run, e.g. `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace --all-targets`, or `uvx zizmor==1.33.1 --offline .github/workflows/`).

```text
<!-- paste raw validation commands and outputs here -->
```

## SWAL Governance Checklist

- [ ] **500-line diff cap**: Diff is <= 500 lines (or explain why an exception is required below).
- [ ] **Open-PR deduplication**: Checked open PRs and confirmed no existing PR duplicates or overlaps this scope.
- [ ] **`NEEDS-LABEL: full-ci` notice**: Added `NEEDS-LABEL: full-ci` below if this PR touches CI-gated/high-risk paths or requires the full CI lane (otherwise N/A).
- [ ] **`features.json` status immutability**: Confirmed `.gitcore/features.json` feature `status` was not hand-promoted (or N/A if untouched).
- [ ] **Failing-first test notes**: Documented failing-first or regression test behavior below (or N/A for docs-only/governance changes).
- [ ] **Benchmark notes**: Documented `cargo bench -p gestalt_core --bench core_bench` results below if `gestalt_core/**` or performance-sensitive paths changed (or N/A).

### Additional Notes (Diff Cap / `NEEDS-LABEL: full-ci` / Failing-First Tests / Benchmarks)

- Diff cap exception (if > 500 lines): N/A
- `NEEDS-LABEL: full-ci`: N/A
- Failing-first test notes: N/A
- Benchmark notes: N/A
