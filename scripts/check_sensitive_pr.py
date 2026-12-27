#!/usr/bin/env python3
"""Sensitive PR change detector and full-ci label gate helper for gestalt.

Inspects pull request diffs using `git diff --name-status -M -z` (with rename
detection) to flag modifications to:
  - authentication & bus security modules
  - mesh networking & WebSocket/bus transport modules
  - secrets filtering & public hygiene controls
  - dependency manifests & cargo audit baselines
  - consensus & cryptographic modules
  - CI workflows & workflow security configs
  - renamed test files (via git rename detection)

Outputs `full_ci`, `sensitive`, and `sensitive_matches_json` for GitHub Actions,
and optionally enforces the `full-ci` label gate with a `NEEDS-LABEL: full-ci`
diagnostic.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path
from typing import Iterable, Sequence

FULL_CI_LABEL = "full-ci"


@dataclass(frozen=True)
class DiffEntry:
    status: str
    path: str
    old_path: str | None = None

    @property
    def is_rename(self) -> bool:
        return self.status.startswith("R")


# Ordered category rules: (category_name, compiled_regex)
SENSITIVE_PATH_RULES: tuple[tuple[str, re.Pattern[str]], ...] = (
    (
        "auth",
        re.compile(
            r"(?i)"
            r"(^gestalt-ws/src/auth\.rs$"
            r"|^gestalt-ws/tests/auth_test\.rs$"
            r"|^gestalt_core/src/adapters/auth/"
            r"|^gestalt-router/src/bus_security\.rs$"
            r"|^\.gestalt/bus-security\.toml"
            r"|^gestalt_cli/tests/bus_auth_test\.rs$"
            r"|(^|/)[^/]*(auth|token|security)[^/]*$)"
        ),
    ),
    (
        "mesh",
        re.compile(
            r"(?i)"
            r"(^gestalt-ws/"
            r"|^gestalt-router/src/(event_bus|ws)\.rs$"
            r"|^gestalt_core/src/bus/"
            r"|^gestalt_cli/src/bus\.rs$"
            r"|^gestalt_cli/src/commands/bus_[^/]+\.rs$"
            r"|^gestalt_swarm/"
            r"|^skills/gestalt-agent-mesh/"
            r"|(^|/)[^/]*mesh[^/]*)"
        ),
    ),
    (
        "secrets",
        re.compile(
            r"(?i)"
            r"(^gestalt-router/src/shadow/privacy\.rs$"
            r"|^gestalt-router/tests/secret_filter_test\.rs$"
            r"|^scripts/check-public-hygiene\.py$"
            r"|(^|/)[^/]*(secret|redact)[^/]*)"
        ),
    ),
    (
        "dependencies",
        re.compile(
            r"(?i)"
            r"((^|/)Cargo\.(toml|lock)$"
            r"|(^|/)package(-lock)?\.json$"
            r"|^\.cargo/"
            r"|^scripts/audit-cargo\.sh$"
            r"|^shell\.nix$)"
        ),
    ),
    (
        "consensus-crypto",
        re.compile(
            r"(?i)"
            r"(^gestalt-router/src/consensus/"
            r"|(^|/)[^/]*(consensus|crypto|signer)[^/]*)"
        ),
    ),
    (
        "ci-workflows",
        re.compile(
            r"(?i)"
            r"(^\.github/workflows/"
            r"|^\.github/zizmor\.yml$"
            r"|^\.github/dependabot\.yml$"
            r"|^scripts/check_sensitive_pr\.py$)"
        ),
    ),
)

TEST_FILE_PATTERN = re.compile(
    r"(?i)"
    r"((^|/)tests?/"
    r"|(^|/)[^/]*_test\.[^/]+$"
    r"|(^|/)[^/]*\.test\.[^/]+$"
    r"|(^|/)test_[^/]+\.[^/]+$"
    r"|(^|/)[^/]*_spec\.[^/]+$"
    r"|(^|/)[^/]*\.spec\.[^/]+$)"
)


def is_test_file(path: str) -> bool:
    normalized = path.replace("\\", "/")
    return bool(TEST_FILE_PATTERN.search(normalized))


def classify_path(path: str) -> list[str]:
    normalized = path.replace("\\", "/")
    categories: list[str] = []
    for category, pattern in SENSITIVE_PATH_RULES:
        if pattern.search(normalized):
            categories.append(category)
    return categories


def parse_git_diff_z(raw: bytes) -> list[DiffEntry]:
    """Parse `git diff --name-status -M -z` output into DiffEntry objects."""
    tokens = [tok.decode("utf-8", errors="surrogateescape") for tok in raw.split(b"\0")]
    entries: list[DiffEntry] = []
    idx = 0
    total = len(tokens)
    while idx < total:
        status = tokens[idx]
        if not status:
            idx += 1
            continue
        if status.startswith(("R", "C")):
            if idx + 2 >= total:
                raise ValueError(f"Malformed git diff -z rename entry at index {idx}: {status!r}")
            old_path = tokens[idx + 1]
            new_path = tokens[idx + 2]
            entries.append(DiffEntry(status=status, path=new_path, old_path=old_path))
            idx += 3
        else:
            if idx + 1 >= total:
                raise ValueError(f"Malformed git diff -z entry at index {idx}: {status!r}")
            path = tokens[idx + 1]
            entries.append(DiffEntry(status=status, path=path))
            idx += 2
    return entries


def get_diff_entries(base_sha: str, head_sha: str, repo_root: Path) -> list[DiffEntry]:
    """Run git diff with rename detection between base_sha and head_sha."""
    three_dot = subprocess.run(
        ["git", "diff", "--name-status", "-M", "-z", f"{base_sha}...{head_sha}"],
        cwd=repo_root,
        capture_output=True,
        check=False,
    )
    if three_dot.returncode == 0:
        return parse_git_diff_z(three_dot.stdout)

    two_dot = subprocess.run(
        ["git", "diff", "--name-status", "-M", "-z", base_sha, head_sha],
        cwd=repo_root,
        capture_output=True,
        check=True,
    )
    return parse_git_diff_z(two_dot.stdout)


def detect_sensitive_changes(entries: Iterable[DiffEntry]) -> list[str]:
    """Return formatted list of sensitive change diagnostics."""
    matches: list[str] = []
    seen: set[str] = set()

    for entry in entries:
        if entry.is_rename and entry.old_path is not None:
            if is_test_file(entry.old_path) or is_test_file(entry.path):
                record = f"[renamed-test-file] {entry.old_path} -> {entry.path}"
                if record not in seen:
                    seen.add(record)
                    matches.append(record)

            categories = sorted(set(classify_path(entry.old_path) + classify_path(entry.path)))
            if categories:
                record = f"[{', '.join(categories)}] {entry.old_path} -> {entry.path}"
                if record not in seen:
                    seen.add(record)
                    matches.append(record)
        else:
            categories = classify_path(entry.path)
            if categories:
                record = f"[{', '.join(categories)}] {entry.path}"
                if record not in seen:
                    seen.add(record)
                    matches.append(record)

    return matches


def has_full_ci_label(labels_json: str) -> bool:
    """Return True if the PR labels JSON contains the `full-ci` label."""
    if not labels_json.strip():
        return False
    parsed = json.loads(labels_json)
    if not isinstance(parsed, list):
        return False
    for item in parsed:
        if isinstance(item, dict) and str(item.get("name", "")).strip() == FULL_CI_LABEL:
            return True
        if isinstance(item, str) and item.strip() == FULL_CI_LABEL:
            return True
    return False


def format_gate_failure(matches: Sequence[str]) -> str:
    lines = [
        "NEEDS-LABEL: full-ci",
        "",
        "Sensitive changes detected in this pull request require the `full-ci` label before merging:",
    ]
    for item in matches:
        lines.append(f"  - {item}")
    lines.extend(
        [
            "",
            "How to unblock:",
            "  1. A maintainer reviews the sensitive changes above.",
            "  2. Apply the `full-ci` label to this pull request.",
            "  3. Applying `full-ci` automatically triggers a fresh CI run with full test expansion.",
        ]
    )
    return "\n".join(lines)


def write_github_output(output_path: Path, full_ci: bool, sensitive: bool, matches: Sequence[str]) -> None:
    with output_path.open("a", encoding="utf-8") as fh:
        fh.write(f"full_ci={'true' if full_ci else 'false'}\n")
        fh.write(f"sensitive={'true' if sensitive else 'false'}\n")
        fh.write(f"sensitive_matches_json={json.dumps(list(matches))}\n")


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base-sha", default=os.environ.get("BASE_SHA", ""))
    parser.add_argument("--head-sha", default=os.environ.get("HEAD_SHA", ""))
    parser.add_argument("--repo-root", default=".")
    parser.add_argument("--github-output", default=os.environ.get("GITHUB_OUTPUT", ""))
    parser.add_argument(
        "--enforce",
        action="store_true",
        help="Exit non-zero with NEEDS-LABEL: full-ci when sensitive changes lack full-ci.",
    )
    args = parser.parse_args(argv)

    labels_json = os.environ.get("PR_LABELS_JSON", "[]")
    full_ci = has_full_ci_label(labels_json)

    if not args.base_sha or not args.head_sha:
        print("Error: BASE_SHA and HEAD_SHA are required.", file=sys.stderr)
        return 2

    entries = get_diff_entries(args.base_sha, args.head_sha, Path(args.repo_root).resolve())
    matches = detect_sensitive_changes(entries)
    sensitive = bool(matches)

    if args.github_output:
        write_github_output(Path(args.github_output), full_ci=full_ci, sensitive=sensitive, matches=matches)

    print(f"full-ci label present: {str(full_ci).lower()}")
    print(f"sensitive changes detected: {str(sensitive).lower()} ({len(matches)} match(es))")
    for item in matches:
        print(f"  - {item}")

    if args.enforce and sensitive and not full_ci:
        print("\n" + format_gate_failure(matches), file=sys.stderr)
        return 1

    return 0


if __name__ == "__main__":
    sys.exit(main())
