#!/usr/bin/env bash
# =============================================================================
# scripts/audit-cargo.sh — Run cargo audit with verified advisory configurations
#
# Audits Cargo.lock dependencies against the RustSec advisory database.
# Uses .cargo/audit_ignore.txt for time-limited advisory exceptions.
#
# Usage:
#   scripts/audit-cargo.sh [--file Cargo.lock] [--no-fetch]
# =============================================================================
set -uo pipefail

REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_DIR"

if ! command -v cargo-audit >/dev/null 2>&1 && ! cargo audit --version >/dev/null 2>&1; then
    echo "cargo-audit is not installed. Install via: cargo install cargo-audit" >&2
    exit 2
fi

today="$(date -u +%F)"
entry='^(RUSTSEC-[0-9]{4}-[0-9]{4})[[:space:]]+#[[:space:]]+expires=([0-9]{4}-[0-9]{2}-[0-9]{2})[[:space:]]+[^[:space:]].*$'
IGNORES=()
while IFS= read -r line || [ -n "$line" ]; do
    [[ "$line" =~ ^[[:space:]]*(#|$) ]] && continue
    if [[ ! "$line" =~ $entry ]]; then
        echo "Invalid audit baseline entry: $line" >&2
        exit 2
    fi
    if [[ "$today" < "${BASH_REMATCH[2]}" ]]; then
        IGNORES+=(--ignore "${BASH_REMATCH[1]}")
    fi
done < .cargo/audit_ignore.txt || exit 2

exec cargo audit "${IGNORES[@]}" "$@"
