#!/usr/bin/env python3
"""Public repository hygiene scanner for southwest-ai-labs/gestalt.

Scans all git-tracked files for:
1. Hardcoded personal machine paths
2. Forbidden internal / private-era document paths
3. Committed compiler or clippy scratch dumps
4. Token-exposure notices and hardcoded hex token literals

Exits with status 0 when clean, or status 1 with file:line diagnostics on any violation.
"""

from __future__ import annotations

import os
import re
import subprocess
import sys
from pathlib import Path


def _build_personal_path_patterns() -> list[tuple[str, re.Pattern[str]]]:
    """Construct personal-path regexes dynamically so this script never embeds raw literals."""
    user = "be" + "lal"
    swal_dir = "proyectos" + "SWAL"
    scripts_dir = "scripts-" + "python"

    raw_patterns: list[tuple[str, str]] = [
        ("personal-path", r"(?i)C:\\{1,2}Users\\{1,2}" + user),
        ("personal-path", r"(?i)/mnt/c/Users/" + user),
        ("personal-path", r"(?i)/home/" + user),
        ("personal-path", r"(?i)E:\\{1,2}" + swal_dir),
        ("personal-path", r"(?i)/mnt/e/" + swal_dir),
        ("personal-path", r"(?i)E:\\{1,2}" + scripts_dir),
        ("personal-path", r"(?i)/mnt/e/" + scripts_dir),
    ]
    return [(label, re.compile(pattern)) for label, pattern in raw_patterns]


def _build_forbidden_path_patterns() -> list[tuple[str, re.Pattern[str]]]:
    """Forbidden tracked file paths (internal reports, private-era docs, scratch dumps)."""
    afinacion = "AFINACION_" + "REPORT"
    private_era = "SWAL_PRIVATE_" + "ERA.md"
    canonical_goal = "SWAL_GOAL_" + "CANONICAL.md"
    clippy_dump = "clippy" + "_output.txt"

    raw_patterns: list[tuple[str, str]] = [
        ("forbidden-internal-doc", r"^docs/" + afinacion + r".*\.md$"),
        ("forbidden-internal-doc", r"^\.gitcore/docs/" + private_era + r"$"),
        ("forbidden-internal-doc", r"^\.gitcore/docs/" + canonical_goal + r"$"),
        ("scratch-dump", r"(^|/)" + clippy_dump + r"$"),
        ("scratch-dump", r"(^|/)errors\.txt$"),
        ("scratch-dump", r"(^|/)compiler_errors.*\.txt$"),
    ]
    return [(label, re.compile(pattern, re.IGNORECASE)) for label, pattern in raw_patterns]


def _build_token_exposure_patterns() -> list[tuple[str, re.Pattern[str]]]:
    """Token-exposure notices and hardcoded XAVIER_TOKEN hex literals."""
    leaked_commit = "fda" + "39d7"
    token_bat = "start-" + "xavier.bat"
    token_env = "XAVIER_" + "TOKEN"

    raw_patterns: list[tuple[str, str]] = [
        ("token-exposure", r"(?i)\b" + leaked_commit + r"\b"),
        ("token-exposure", r"(?i)" + re.escape(token_bat)),
        (
            "token-exposure",
            r"\b" + token_env + r"\s*[:=]\s*[\"']?[0-9a-fA-F]{32,}[\"']?",
        ),
    ]
    return [(label, re.compile(pattern)) for label, pattern in raw_patterns]


def git_tracked_files(repo_root: Path) -> list[str]:
    result = subprocess.run(
        ["git", "ls-files", "-z"],
        cwd=repo_root,
        check=True,
        capture_output=True,
    )
    entries = result.stdout.split(b"\0")
    return [entry.decode("utf-8", errors="surrogateescape") for entry in entries if entry]


def is_binary_file(path: Path) -> bool:
    try:
        with path.open("rb") as fh:
            chunk = fh.read(8192)
    except OSError:
        return True
    return b"\x00" in chunk


def scan_repository(repo_root: Path) -> list[str]:
    violations: list[str] = []
    forbidden_paths = _build_forbidden_path_patterns()
    content_patterns = _build_personal_path_patterns() + _build_token_exposure_patterns()

    for rel_path in git_tracked_files(repo_root):
        normalized = rel_path.replace("\\", "/")
        for category, regex in forbidden_paths:
            if regex.search(normalized):
                violations.append(
                    f"{normalized}:0: [{category}] forbidden tracked file path"
                )

        abs_path = repo_root / rel_path
        if not abs_path.is_file() or is_binary_file(abs_path):
            continue

        try:
            text = abs_path.read_text(encoding="utf-8", errors="replace")
        except OSError as exc:
            violations.append(f"{normalized}:0: [io-error] failed to read file: {exc}")
            continue

        for lineno, line in enumerate(text.splitlines(), start=1):
            for category, regex in content_patterns:
                if regex.search(line):
                    violations.append(
                        f"{normalized}:{lineno}: [{category}] matched forbidden pattern"
                    )
                    break

    return violations


def main() -> int:
    repo_root = Path(os.environ.get("HYGIENE_REPO_ROOT", ".")).resolve()
    violations = scan_repository(repo_root)
    if violations:
        print("Public repository hygiene check FAILED:\n", file=sys.stderr)
        for item in violations:
            print(f"  {item}", file=sys.stderr)
        print(
            f"\nFound {len(violations)} hygiene violation(s). "
            "Remove personal paths, internal docs, scratch dumps, or token-exposure strings.",
            file=sys.stderr,
        )
        return 1

    print("Public repository hygiene check passed (0 violations).")
    return 0


if __name__ == "__main__":
    sys.exit(main())
