#!/usr/bin/env python3
"""Blocking pull request diff size gate with lockfile exclusion and override label."""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
from dataclasses import dataclass, field

EXCLUDED_LOCKFILES = frozenset({"Cargo.lock", "package-lock.json", "pnpm-lock.yaml", "yarn.lock"})
DEFAULT_MAX_LINES = 500
DEFAULT_EXEMPT_LABEL = "size-exempt"


@dataclass
class DiffStats:
    non_lockfile_additions: int = 0
    non_lockfile_deletions: int = 0
    non_lockfile_files: int = 0
    binary_files: int = 0
    lockfile_lines: int = 0
    lockfile_files: int = 0
    file_deltas: list[tuple[str, int]] = field(default_factory=list)

    @property
    def non_lockfile_lines(self) -> int:
        return self.non_lockfile_additions + self.non_lockfile_deletions


def is_lockfile_path(path: str) -> bool:
    return os.path.basename(path.replace("\\", "/")) in EXCLUDED_LOCKFILES


def parse_labels_json(raw: str | None) -> set[str]:
    if not raw or not raw.strip():
        return set()
    try:
        parsed = json.loads(raw)
    except json.JSONDecodeError as exc:
        raise ValueError(f"Invalid PR_LABELS_JSON: {exc}") from exc
    if parsed is None:
        return set()
    if not isinstance(parsed, list):
        raise ValueError("PR_LABELS_JSON must be a JSON array")
    labels: set[str] = set()
    for item in parsed:
        if isinstance(item, str) and item.strip():
            labels.add(item.strip().lower())
        elif isinstance(item, dict) and isinstance(item.get("name"), str) and item["name"].strip():
            labels.add(item["name"].strip().lower())
    return labels


def parse_numstat_z(raw_output: str) -> DiffStats:
    stats = DiffStats()
    if not raw_output:
        return stats
    tokens = raw_output.split("\0")
    idx, n = 0, len(tokens)
    while idx < n:
        token = tokens[idx]
        if not token:
            idx += 1
            continue
        parts = token.split("\t", 2)
        if len(parts) < 3:
            idx += 1
            continue
        added_str, deleted_str, path_field = parts
        if path_field == "":
            if idx + 2 >= n:
                break
            old_path, new_path = tokens[idx + 1], tokens[idx + 2]
            idx += 3
            excluded = is_lockfile_path(old_path) and is_lockfile_path(new_path)
            display_path = new_path
        else:
            idx += 1
            excluded = is_lockfile_path(path_field)
            display_path = path_field

        is_binary = added_str == "-" or deleted_str == "-"
        if excluded:
            stats.lockfile_files += 1
            if not is_binary:
                stats.lockfile_lines += int(added_str) + int(deleted_str)
            continue

        stats.non_lockfile_files += 1
        if is_binary:
            stats.binary_files += 1
            continue
        added, deleted = int(added_str), int(deleted_str)
        stats.non_lockfile_additions += added
        stats.non_lockfile_deletions += deleted
        stats.file_deltas.append((display_path, added + deleted))

    stats.file_deltas.sort(key=lambda item: (-item[1], item[0]))
    return stats


def _verify_commit(ref: str, repo_dir: str | None = None) -> None:
    res = subprocess.run(
        ["git", "rev-parse", "--verify", f"{ref}^{{commit}}"],
        cwd=repo_dir, capture_output=True, text=True,
    )
    if res.returncode != 0:
        raise RuntimeError(f"Unable to resolve git commit '{ref}': {res.stderr.strip()}")


def compute_git_diff_stats(base: str, head: str, repo_dir: str | None = None) -> DiffStats:
    _verify_commit(base, repo_dir=repo_dir)
    _verify_commit(head, repo_dir=repo_dir)
    mb = subprocess.run(["git", "merge-base", base, head], cwd=repo_dir, capture_output=True, text=True)
    diff_spec = f"{base}...{head}" if mb.returncode == 0 else f"{base}..{head}"
    diff_res = subprocess.run(
        ["git", "-c", "core.quotepath=false", "diff", "--numstat", "-z", "-M", diff_spec],
        cwd=repo_dir, capture_output=True, text=True, check=True,
    )
    return parse_numstat_z(diff_res.stdout)


def evaluate_pr_size(
    stats: DiffStats,
    labels: set[str],
    max_lines: int = DEFAULT_MAX_LINES,
    exempt_label: str = DEFAULT_EXEMPT_LABEL,
) -> tuple[int, list[str], list[str]]:
    stdout_lines = [
        f"PR size check: {stats.non_lockfile_lines} non-lockfile changed line(s) "
        f"(+{stats.non_lockfile_additions}/-{stats.non_lockfile_deletions} across "
        f"{stats.non_lockfile_files} file(s), {stats.binary_files} binary file(s); "
        f"excluded {stats.lockfile_lines} lockfile line(s) across "
        f"{stats.lockfile_files} lockfile(s); limit: {max_lines})."
    ]
    stderr_lines: list[str] = []
    if stats.non_lockfile_lines <= max_lines:
        return 0, stdout_lines, stderr_lines
    if exempt_label.strip().lower() in labels:
        stdout_lines.append(
            f"::notice title=PR Size Gate (Exempt)::PR changes {stats.non_lockfile_lines} "
            f"non-lockfile lines (limit: {max_lines}), allowed via '{exempt_label}' override label."
        )
        return 0, stdout_lines, stderr_lines
    stderr_lines.append(
        f"::error title=PR Size Gate Failed::PR changes {stats.non_lockfile_lines} "
        f"non-lockfile lines, exceeding the {max_lines}-line limit. Split this pull "
        f"request into smaller PRs or ask a maintainer to apply the '{exempt_label}' label."
    )
    if stats.file_deltas:
        stderr_lines.append("Largest non-lockfile diffs:")
        stderr_lines.extend(f"  - {path}: {delta} line(s)" for path, delta in stats.file_deltas[:10])
    return 1, stdout_lines, stderr_lines


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Enforce a blocking non-lockfile PR diff size limit.")
    parser.add_argument("--base", default=os.environ.get("BASE_SHA", ""))
    parser.add_argument("--head", default=os.environ.get("HEAD_SHA", ""))
    parser.add_argument("--max-lines", type=int, default=int(os.environ.get("PR_SIZE_MAX_LINES", str(DEFAULT_MAX_LINES))))
    parser.add_argument("--exempt-label", default=os.environ.get("PR_SIZE_EXEMPT_LABEL", DEFAULT_EXEMPT_LABEL))
    parser.add_argument("--labels-json", default=os.environ.get("PR_LABELS_JSON", "[]"))
    args = parser.parse_args(argv)

    if not args.base or not args.head:
        print("::error title=PR Size Gate Failed::Missing --base/BASE_SHA or --head/HEAD_SHA.", file=sys.stderr)
        return 2
    try:
        labels = parse_labels_json(args.labels_json)
        stats = compute_git_diff_stats(args.base, args.head)
    except (RuntimeError, ValueError, subprocess.CalledProcessError) as exc:
        print(f"::error title=PR Size Gate Failed::{exc}", file=sys.stderr)
        return 2

    code, out, err = evaluate_pr_size(stats, labels=labels, max_lines=args.max_lines, exempt_label=args.exempt_label)
    for line in out:
        print(line)
    for line in err:
        print(line, file=sys.stderr)
    return code


if __name__ == "__main__":
    sys.exit(main())
