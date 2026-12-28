#!/usr/bin/env python3
"""
ledger_status_guard.py — JSON-aware Feature Ledger Status Immutability Guard (stdlib-only).

Compares base and head versions of tracked `features.json` files keyed by feature `id`
and blocks unauthorized manual changes to feature `status` fields on pull requests:
  - Rejects any modification to an existing feature's `status`.
  - Rejects any newly added feature whose initial `status` is a promoted state
    (`stable`, `verified`, `done`, or `complete`).
  - Rejects removing an existing feature entry (or deleting a tracked ledger file).
  - Allows edits to non-status fields (`description`, `steps`, `notes`, `tests`,
    `panel_tests`, etc.) and newly added features with non-promoted statuses
    (`planned`, `pending`, `initial_draft`, etc.).
  - Authorizes automated promoter runs from `github-actions[bot]` on
    `ledger/promote-*` branches (same repository) and explicit maintainer override
    labels (`ledger-status-override`) on pull requests.
  - Fails closed on invalid JSON, malformed ledger schemas, duplicate feature IDs,
    or unresolvable base/head commits (never bypassable).

Usage:
  python3 scripts/ledger_status_guard.py \
    --repo-root . \
    --base "$PR_BASE" \
    --head HEAD \
    --ledger .gitcore/features.json \
    --ledger swal-agent-runner/features.json
"""

from __future__ import annotations

import argparse
import json
import os
import subprocess
import sys
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Any


PROMOTED_STATUSES: frozenset[str] = frozenset({"stable", "verified", "done", "complete"})
DEFAULT_PROMOTER_ACTOR = "github-actions[bot]"
DEFAULT_PROMOTER_BRANCH_PREFIX = "ledger/promote-"
DEFAULT_OVERRIDE_LABEL = "ledger-status-override"
DEFAULT_LEDGERS: tuple[str, ...] = (
    ".gitcore/features.json",
    "swal-agent-runner/features.json",
)


@dataclass(frozen=True)
class StatusViolation:
    ledger: str
    feature_id: str
    kind: str  # "modified_status" | "added_promoted_status" | "removed_feature"
    base_status: str | None
    head_status: str | None


@dataclass(frozen=True)
class GuardContext:
    event_name: str = ""
    actor: str = ""
    pr_author: str = ""
    head_ref: str = ""
    head_repo: str = ""
    repo: str = ""
    labels: tuple[str, ...] = ()
    promoter_actor: str = DEFAULT_PROMOTER_ACTOR
    promoter_branch_prefix: str = DEFAULT_PROMOTER_BRANCH_PREFIX
    override_label: str = DEFAULT_OVERRIDE_LABEL


def _run_git(repo_root: Path, args: list[str]) -> subprocess.CompletedProcess[bytes]:
    return subprocess.run(
        ["git", *args],
        cwd=repo_root,
        capture_output=True,
        check=False,
    )


def resolve_commit(repo_root: Path, ref: str, label: str) -> str:
    ref = (ref or "").strip()
    if not ref:
        raise ValueError(f"Missing {label} commit reference (fail closed).")
    proc = _run_git(repo_root, ["rev-parse", "--verify", f"{ref}^{{commit}}"])
    if proc.returncode != 0:
        stderr = proc.stderr.decode("utf-8", errors="replace").strip()
        raise ValueError(
            f"Unable to resolve {label} commit '{ref}' (fail closed): {stderr or 'unknown git error'}"
        )
    return proc.stdout.decode("utf-8", errors="replace").strip()


def read_git_blob(repo_root: Path, commit: str, rel_path: str) -> bytes | None:
    """Return raw bytes for `commit:rel_path`, or None if the path does not exist at `commit`."""
    posix_path = Path(rel_path).as_posix()
    exists = _run_git(repo_root, ["cat-file", "-e", f"{commit}:{posix_path}"])
    if exists.returncode != 0:
        return None
    blob = _run_git(repo_root, ["cat-file", "-p", f"{commit}:{posix_path}"])
    if blob.returncode != 0:
        stderr = blob.stderr.decode("utf-8", errors="replace").strip()
        raise ValueError(f"Failed to read '{posix_path}' at {commit}: {stderr}")
    return blob.stdout


def extract_feature_statuses(raw_bytes: bytes, ledger_path: str, ref_label: str) -> dict[str, str | None]:
    """Parse a features.json blob into a mapping of feature `id` -> `status`."""
    try:
        text = raw_bytes.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise ValueError(f"{ledger_path} ({ref_label}): invalid UTF-8: {exc}") from exc

    try:
        parsed = json.loads(text)
    except json.JSONDecodeError as exc:
        raise ValueError(
            f"{ledger_path} ({ref_label}): invalid JSON at line {exc.lineno}, col {exc.colno}: {exc.msg}"
        ) from exc

    entries: list[Any]
    if isinstance(parsed, list):
        entries = parsed
    elif isinstance(parsed, dict) and "features" in parsed:
        feat_container = parsed["features"]
        if isinstance(feat_container, list):
            entries = feat_container
        elif isinstance(feat_container, dict):
            entries = list(feat_container.values())
        else:
            raise ValueError(
                f"{ledger_path} ({ref_label}): 'features' must be a list or object, got {type(feat_container).__name__}"
            )
    else:
        raise ValueError(
            f"{ledger_path} ({ref_label}): unsupported features.json schema (expected list or object with 'features')"
        )

    statuses: dict[str, str | None] = {}
    for idx, entry in enumerate(entries):
        if not isinstance(entry, dict):
            raise ValueError(
                f"{ledger_path} ({ref_label}): feature at index {idx} must be an object, got {type(entry).__name__}"
            )
        fid = entry.get("id")
        if not isinstance(fid, str) or not fid.strip():
            raise ValueError(
                f"{ledger_path} ({ref_label}): feature at index {idx} is missing a non-empty string 'id'"
            )
        fid = fid.strip()
        if fid in statuses:
            raise ValueError(
                f"{ledger_path} ({ref_label}): duplicate feature id '{fid}'"
            )
        raw_status = entry.get("status")
        if raw_status is None:
            statuses[fid] = None
        elif isinstance(raw_status, str):
            statuses[fid] = raw_status
        else:
            raise ValueError(
                f"{ledger_path} ({ref_label}): feature '{fid}' has non-string status ({type(raw_status).__name__})"
            )

    return statuses


def diff_feature_statuses(
    ledger_path: str,
    base_statuses: dict[str, str | None],
    head_statuses: dict[str, str | None],
) -> list[StatusViolation]:
    violations: list[StatusViolation] = []
    all_ids = sorted(set(base_statuses) | set(head_statuses))
    for fid in all_ids:
        in_base = fid in base_statuses
        in_head = fid in head_statuses
        if in_base and not in_head:
            violations.append(
                StatusViolation(
                    ledger=ledger_path,
                    feature_id=fid,
                    kind="removed_feature",
                    base_status=base_statuses[fid],
                    head_status=None,
                )
            )
        elif not in_base and in_head:
            head_status = head_statuses[fid]
            normalized = head_status.strip().lower() if isinstance(head_status, str) else ""
            if normalized in PROMOTED_STATUSES:
                violations.append(
                    StatusViolation(
                        ledger=ledger_path,
                        feature_id=fid,
                        kind="added_promoted_status",
                        base_status=None,
                        head_status=head_status,
                    )
                )
        else:
            base_status = base_statuses[fid]
            head_status = head_statuses[fid]
            if base_status != head_status:
                violations.append(
                    StatusViolation(
                        ledger=ledger_path,
                        feature_id=fid,
                        kind="modified_status",
                        base_status=base_status,
                        head_status=head_status,
                    )
                )
    return violations


def parse_labels(raw: str | None) -> tuple[str, ...]:
    if not raw:
        return ()
    stripped = raw.strip()
    if not stripped or stripped == "null":
        return ()
    try:
        loaded = json.loads(stripped)
    except json.JSONDecodeError:
        return tuple(part.strip() for part in stripped.split(",") if part.strip())

    if loaded is None:
        return ()
    if isinstance(loaded, list):
        names: list[str] = []
        for item in loaded:
            if isinstance(item, str) and item.strip():
                names.append(item.strip())
            elif isinstance(item, dict) and isinstance(item.get("name"), str) and item["name"].strip():
                names.append(item["name"].strip())
        return tuple(names)
    if isinstance(loaded, str) and loaded.strip():
        return (loaded.strip(),)
    return ()


def check_authorization(ctx: GuardContext) -> tuple[bool, str | None]:
    """Return (authorized, reason) if the PR/run is allowed to change feature statuses."""
    branch_ok = bool(ctx.head_ref) and ctx.head_ref.startswith(ctx.promoter_branch_prefix)
    same_repo_ok = (not ctx.head_repo) or (not ctx.repo) or (ctx.head_repo == ctx.repo)

    if branch_ok and same_repo_ok:
        if ctx.event_name == "pull_request":
            if ctx.pr_author == ctx.promoter_actor:
                return (
                    True,
                    f"authorized automated promoter pull_request by '{ctx.pr_author}' on branch '{ctx.head_ref}'",
                )
        elif ctx.event_name == "workflow_dispatch":
            if ctx.actor == ctx.promoter_actor:
                return (
                    True,
                    f"authorized automated promoter workflow_dispatch by '{ctx.actor}' on branch '{ctx.head_ref}'",
                )
        else:
            effective_actor = ctx.pr_author or ctx.actor
            if effective_actor == ctx.promoter_actor:
                return (
                    True,
                    f"authorized automated promoter run by '{effective_actor}' on branch '{ctx.head_ref}'",
                )

    if ctx.override_label and ctx.override_label in ctx.labels:
        if not ctx.event_name or ctx.event_name == "pull_request":
            return (
                True,
                f"authorized by maintainer override label '{ctx.override_label}'",
            )

    return False, None


def evaluate_guard(
    repo_root: Path,
    base_ref: str,
    head_ref: str,
    ledgers: list[str],
    ctx: GuardContext,
) -> dict[str, Any]:
    if not ledgers:
        return {
            "passed": False,
            "exit_code": 2,
            "error": "No --ledger paths specified (fail closed).",
            "violations": [],
            "checked_ledgers": [],
            "modified_ledgers": [],
            "authorized_bypass": False,
            "authorization_reason": None,
        }

    try:
        base_sha = resolve_commit(repo_root, base_ref, "base")
        head_sha = resolve_commit(repo_root, head_ref, "head")
    except ValueError as exc:
        return {
            "passed": False,
            "exit_code": 2,
            "error": str(exc),
            "violations": [],
            "checked_ledgers": ledgers,
            "modified_ledgers": [],
            "authorized_bypass": False,
            "authorization_reason": None,
        }

    modified_ledgers: list[str] = []
    violations: list[StatusViolation] = []

    for ledger in ledgers:
        posix_ledger = Path(ledger).as_posix()
        try:
            base_bytes = read_git_blob(repo_root, base_sha, posix_ledger)
            head_bytes = read_git_blob(repo_root, head_sha, posix_ledger)
        except ValueError as exc:
            return {
                "passed": False,
                "exit_code": 2,
                "error": str(exc),
                "base_sha": base_sha,
                "head_sha": head_sha,
                "violations": [asdict(v) for v in violations],
                "checked_ledgers": ledgers,
                "modified_ledgers": modified_ledgers,
                "authorized_bypass": False,
                "authorization_reason": None,
            }

        if base_bytes == head_bytes:
            continue

        modified_ledgers.append(posix_ledger)
        try:
            base_statuses = (
                extract_feature_statuses(base_bytes, posix_ledger, f"base {base_sha[:12]}")
                if base_bytes is not None
                else {}
            )
            head_statuses = (
                extract_feature_statuses(head_bytes, posix_ledger, f"head {head_sha[:12]}")
                if head_bytes is not None
                else {}
            )
        except ValueError as exc:
            return {
                "passed": False,
                "exit_code": 2,
                "error": str(exc),
                "base_sha": base_sha,
                "head_sha": head_sha,
                "violations": [asdict(v) for v in violations],
                "checked_ledgers": ledgers,
                "modified_ledgers": modified_ledgers,
                "authorized_bypass": False,
                "authorization_reason": None,
            }

        violations.extend(diff_feature_statuses(posix_ledger, base_statuses, head_statuses))

    if not violations:
        return {
            "passed": True,
            "exit_code": 0,
            "error": None,
            "base_sha": base_sha,
            "head_sha": head_sha,
            "violations": [],
            "checked_ledgers": ledgers,
            "modified_ledgers": modified_ledgers,
            "authorized_bypass": False,
            "authorization_reason": None,
        }

    authorized, reason = check_authorization(ctx)
    return {
        "passed": authorized,
        "exit_code": 0 if authorized else 1,
        "error": None,
        "base_sha": base_sha,
        "head_sha": head_sha,
        "violations": [asdict(v) for v in violations],
        "checked_ledgers": ledgers,
        "modified_ledgers": modified_ledgers,
        "authorized_bypass": authorized,
        "authorization_reason": reason,
    }


def format_report(report: dict[str, Any], override_label: str = DEFAULT_OVERRIDE_LABEL) -> str:
    if report.get("error"):
        return (
            "Ledger status guard FAILED CLOSED due to an error:\n"
            f"  {report['error']}\n\n"
            "Remediation:\n"
            "  - Ensure the modified features.json file is valid JSON matching the tracked ledger schema.\n"
            "  - Ensure the base and head commits are fetched and resolvable in git.\n"
        )

    violations = report.get("violations", [])
    if not violations:
        modified = report.get("modified_ledgers", [])
        if modified:
            return (
                "Ledger status guard PASSED: modified ledger(s) "
                f"{', '.join(modified)} contain no unauthorized status changes."
            )
        return "Ledger status guard PASSED: no tracked feature ledgers were modified."

    lines: list[str] = []
    if report.get("authorized_bypass"):
        lines.append(
            f"Ledger status guard PASSED ({report.get('authorization_reason')})."
        )
        lines.append(f"Authorized status transitions ({len(violations)}):")
    else:
        lines.append(
            f"Ledger status guard FAILED: found {len(violations)} unauthorized feature status change(s)."
        )

    for v in violations:
        base_val = v["base_status"] if v["base_status"] is not None else "<absent>"
        head_val = v["head_status"] if v["head_status"] is not None else "<absent>"
        lines.append(
            f"  - [{v['kind']}] {v['ledger']} :: {v['feature_id']}: "
            f"base_status={base_val!r} -> head_status={head_val!r}"
        )

    if not report.get("authorized_bypass"):
        affected_files = sorted({v["ledger"] for v in violations})
        lines.extend(
            [
                "",
                "Remediation:",
                "  1. Revert manual `status` field changes in the affected ledger file(s):",
                f"     {', '.join(affected_files)}",
                "     Feature statuses must only be updated by an authorized automated promoter",
                "     on `ledger/promote-*` branches after verified runs on `main`.",
                "  2. If adding a new feature entry, set its initial `status` to a non-promoted state",
                "     such as `planned`, `pending`, or `initial_draft`.",
                "  3. Do not delete existing feature entries to bypass status checks.",
                f"  4. For emergency maintainer corrections, have a maintainer apply the `{override_label}` label",
                "     to the pull request and re-run this check.",
            ]
        )

    return "\n".join(lines)


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="JSON-aware Feature Ledger Status Immutability Guard"
    )
    parser.add_argument("--repo-root", type=Path, default=Path("."))
    parser.add_argument("--base", default=os.environ.get("PR_BASE", ""))
    parser.add_argument("--head", default="HEAD")
    parser.add_argument(
        "--ledger",
        action="append",
        dest="ledgers",
        help="Repository-relative path to a tracked features.json file (repeatable).",
    )
    parser.add_argument("--event-name", default=os.environ.get("GITHUB_EVENT_NAME", ""))
    parser.add_argument("--actor", default=os.environ.get("GITHUB_ACTOR", ""))
    parser.add_argument("--pr-author", default=os.environ.get("PR_AUTHOR", ""))
    parser.add_argument("--head-ref", default=os.environ.get("HEAD_REF", ""))
    parser.add_argument("--head-repo", default=os.environ.get("PR_HEAD_REPO", ""))
    parser.add_argument("--repo", default=os.environ.get("GITHUB_REPOSITORY", ""))
    parser.add_argument("--labels-json", default=os.environ.get("PR_LABELS_JSON", ""))
    parser.add_argument("--promoter-actor", default=DEFAULT_PROMOTER_ACTOR)
    parser.add_argument("--promoter-branch-prefix", default=DEFAULT_PROMOTER_BRANCH_PREFIX)
    parser.add_argument("--override-label", default=DEFAULT_OVERRIDE_LABEL)
    parser.add_argument("--json", action="store_true", dest="json_output")
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    ledgers = args.ledgers or list(DEFAULT_LEDGERS)

    ctx = GuardContext(
        event_name=args.event_name.strip(),
        actor=args.actor.strip(),
        pr_author=args.pr_author.strip(),
        head_ref=args.head_ref.strip(),
        head_repo=args.head_repo.strip(),
        repo=args.repo.strip(),
        labels=parse_labels(args.labels_json),
        promoter_actor=args.promoter_actor.strip(),
        promoter_branch_prefix=args.promoter_branch_prefix,
        override_label=args.override_label.strip(),
    )

    report = evaluate_guard(
        repo_root=args.repo_root,
        base_ref=args.base,
        head_ref=args.head,
        ledgers=ledgers,
        ctx=ctx,
    )

    if args.json_output:
        print(json.dumps(report, indent=2, ensure_ascii=False))
    else:
        stream = sys.stdout if report["passed"] else sys.stderr
        print(format_report(report, override_label=ctx.override_label), file=stream)

    return int(report["exit_code"])


if __name__ == "__main__":
    sys.exit(main())
