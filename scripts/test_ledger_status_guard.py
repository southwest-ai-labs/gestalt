#!/usr/bin/env python3
"""Unit tests for scripts/ledger_status_guard.py across both Gestalt ledger schemas."""

from __future__ import annotations

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import ledger_status_guard as guard  # noqa: E402


def _git(repo: Path, *args: str) -> str:
    proc = subprocess.run(
        ["git", *args],
        cwd=repo,
        capture_output=True,
        text=True,
        check=True,
    )
    return proc.stdout.strip()


def _init_repo(tmp: Path) -> Path:
    _git(tmp, "init", "-b", "main")
    _git(tmp, "config", "user.name", "Test User")
    _git(tmp, "config", "user.email", "test@example.com")
    return tmp


def _commit_files(repo: Path, files: dict[str, str], message: str) -> str:
    for rel_path, content in files.items():
        target = repo / rel_path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(content, encoding="utf-8")
        _git(repo, "add", rel_path)
    _git(repo, "commit", "-m", message)
    return _git(repo, "rev-parse", "HEAD")


class TestGestaltLedgerStatusGuard(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.repo = _init_repo(Path(self._tmp.name))

        self.gitcore_ledger = {
            "metadata": {"project": "Gestalt-Rust", "total_features": 2},
            "features": [
                {
                    "id": "feat-swarm-bridge",
                    "description": "Gestalt Swarm parallel exec bridge",
                    "steps": ["step 1"],
                    "notes": "Verified",
                    "status": "stable",
                    "tests": "python3 scripts/test_swarm_bridge.py",
                },
                {
                    "id": "feat-unified-storage",
                    "description": "Unified storage",
                    "steps": ["step 1"],
                    "notes": "Deferred",
                    "status": "deferred",
                    "tests": "",
                },
            ],
        }
        self.runner_ledger = {
            "milestones": [{"id": "ms-1", "name": "WASM Integration"}],
            "features": [
                {
                    "id": "feat-ar-001",
                    "name": "Gestalt WASM Integration",
                    "status": "initial_draft",
                    "description": "WASM bindings",
                    "steps": ["Create interfaces"],
                    "tests": "npm run test",
                },
                {
                    "id": "feat-ar-002",
                    "name": "WebContainer Sandbox",
                    "status": "pending",
                    "description": "WebContainer",
                    "steps": ["Bootstrapping"],
                    "tests": "npm run test",
                },
            ],
        }
        self.base_sha = _commit_files(
            self.repo,
            {
                ".gitcore/features.json": json.dumps(self.gitcore_ledger, indent=2) + "\n",
                "swal-agent-runner/features.json": json.dumps(self.runner_ledger, indent=2) + "\n",
            },
            "base gestalt ledgers",
        )

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def _run_guard(
        self,
        head_ref: str = "HEAD",
        base_ref: str | None = None,
        ctx: guard.GuardContext | None = None,
    ):
        return guard.evaluate_guard(
            repo_root=self.repo,
            base_ref=self.base_sha if base_ref is None else base_ref,
            head_ref=head_ref,
            ledgers=[".gitcore/features.json", "swal-agent-runner/features.json"],
            ctx=ctx
            or guard.GuardContext(
                event_name="pull_request",
                actor="contributor",
                pr_author="contributor",
                head_ref="feat/update-docs",
                head_repo="southwest-ai-labs/gestalt",
                repo="southwest-ai-labs/gestalt",
            ),
        )

    def test_unchanged_ledgers_pass(self) -> None:
        head_sha = _commit_files(self.repo, {"README.md": "hello\n"}, "unrelated change")
        report = self._run_guard(head_ref=head_sha)
        self.assertTrue(report["passed"])
        self.assertEqual(report["exit_code"], 0)
        self.assertEqual(report["modified_ledgers"], [])

    def test_non_status_edits_in_both_ledgers_pass(self) -> None:
        gc = json.loads(json.dumps(self.gitcore_ledger))
        gc["features"][0]["notes"] = "Updated verification notes"
        gc["features"][0]["tests"] = "python3 scripts/test_swarm_bridge.py && cargo test"
        ar = json.loads(json.dumps(self.runner_ledger))
        ar["features"][0]["description"] = "Updated WASM description"
        ar["features"][0]["steps"].append("Add smoke test")
        head_sha = _commit_files(
            self.repo,
            {
                ".gitcore/features.json": json.dumps(gc, indent=2) + "\n",
                "swal-agent-runner/features.json": json.dumps(ar, indent=2) + "\n",
            },
            "non-status metadata edits",
        )
        report = self._run_guard(head_ref=head_sha)
        self.assertTrue(report["passed"])
        self.assertEqual(report["exit_code"], 0)
        self.assertEqual(
            report["modified_ledgers"],
            [".gitcore/features.json", "swal-agent-runner/features.json"],
        )

    def test_new_non_promoted_features_pass_in_both_ledgers(self) -> None:
        gc = json.loads(json.dumps(self.gitcore_ledger))
        gc["features"].append({"id": "feat-new-planned", "status": "planned", "description": "Planned"})
        ar = json.loads(json.dumps(self.runner_ledger))
        ar["features"].append({"id": "feat-ar-099", "status": "pending", "description": "Pending"})
        ar["features"].append({"id": "feat-ar-100", "status": "initial_draft", "description": "Draft"})
        head_sha = _commit_files(
            self.repo,
            {
                ".gitcore/features.json": json.dumps(gc, indent=2) + "\n",
                "swal-agent-runner/features.json": json.dumps(ar, indent=2) + "\n",
            },
            "add planned/pending/initial_draft features",
        )
        report = self._run_guard(head_ref=head_sha)
        self.assertTrue(report["passed"])
        self.assertEqual(report["exit_code"], 0)

    def test_modified_status_in_gitcore_ledger_rejected(self) -> None:
        gc = json.loads(json.dumps(self.gitcore_ledger))
        gc["features"][1]["status"] = "stable"
        head_sha = _commit_files(
            self.repo,
            {".gitcore/features.json": json.dumps(gc, indent=2) + "\n"},
            "manual promotion in .gitcore/features.json",
        )
        report = self._run_guard(head_ref=head_sha)
        self.assertFalse(report["passed"])
        self.assertEqual(report["exit_code"], 1)
        self.assertEqual(len(report["violations"]), 1)
        v = report["violations"][0]
        self.assertEqual(v["ledger"], ".gitcore/features.json")
        self.assertEqual(v["feature_id"], "feat-unified-storage")
        self.assertEqual(v["base_status"], "deferred")
        self.assertEqual(v["head_status"], "stable")

    def test_modified_status_in_agent_runner_ledger_rejected(self) -> None:
        ar = json.loads(json.dumps(self.runner_ledger))
        ar["features"][1]["status"] = "stable"
        head_sha = _commit_files(
            self.repo,
            {"swal-agent-runner/features.json": json.dumps(ar, indent=2) + "\n"},
            "manual promotion in swal-agent-runner/features.json",
        )
        report = self._run_guard(head_ref=head_sha)
        self.assertFalse(report["passed"])
        self.assertEqual(report["exit_code"], 1)
        self.assertEqual(len(report["violations"]), 1)
        v = report["violations"][0]
        self.assertEqual(v["ledger"], "swal-agent-runner/features.json")
        self.assertEqual(v["feature_id"], "feat-ar-002")
        self.assertEqual(v["base_status"], "pending")
        self.assertEqual(v["head_status"], "stable")

        text = guard.format_report(report)
        self.assertIn("swal-agent-runner/features.json", text)
        self.assertIn("feat-ar-002", text)
        self.assertIn("'pending'", text)
        self.assertIn("'stable'", text)
        self.assertIn("Remediation:", text)

    def test_added_promoted_status_and_deleted_entry_rejected(self) -> None:
        ar = json.loads(json.dumps(self.runner_ledger))
        ar["features"].pop(0)  # delete feat-ar-001
        ar["features"].append({"id": "feat-ar-999", "status": "verified", "description": "Sneaky"})
        head_sha = _commit_files(
            self.repo,
            {"swal-agent-runner/features.json": json.dumps(ar, indent=2) + "\n"},
            "delete entry and add verified entry",
        )
        report = self._run_guard(head_ref=head_sha)
        self.assertFalse(report["passed"])
        self.assertEqual(report["exit_code"], 1)
        kinds = {v["feature_id"]: v["kind"] for v in report["violations"]}
        self.assertEqual(kinds, {"feat-ar-001": "removed_feature", "feat-ar-999": "added_promoted_status"})

    def test_invalid_json_and_unresolvable_base_fail_closed(self) -> None:
        head_sha = _commit_files(
            self.repo,
            {"swal-agent-runner/features.json": "{ not valid json"},
            "break runner json",
        )
        report = self._run_guard(head_ref=head_sha)
        self.assertFalse(report["passed"])
        self.assertEqual(report["exit_code"], 2)
        self.assertIn("invalid JSON", report["error"])

        bad_base = self._run_guard(head_ref=self.base_sha, base_ref="0000000000000000000000000000000000000000")
        self.assertFalse(bad_base["passed"])
        self.assertEqual(bad_base["exit_code"], 2)
        self.assertIn("Unable to resolve base commit", bad_base["error"])

    def test_future_promoter_and_override_label_authorized(self) -> None:
        ar = json.loads(json.dumps(self.runner_ledger))
        ar["features"][1]["status"] = "stable"
        head_sha = _commit_files(
            self.repo,
            {"swal-agent-runner/features.json": json.dumps(ar, indent=2) + "\n"},
            "automated promotion",
        )

        promoter_ctx = guard.GuardContext(
            event_name="pull_request",
            actor="github-actions[bot]",
            pr_author="github-actions[bot]",
            head_ref="ledger/promote-20261227",
            head_repo="southwest-ai-labs/gestalt",
            repo="southwest-ai-labs/gestalt",
        )
        promoter_report = self._run_guard(head_ref=head_sha, ctx=promoter_ctx)
        self.assertTrue(promoter_report["passed"])
        self.assertTrue(promoter_report["authorized_bypass"])

        override_ctx = guard.GuardContext(
            event_name="pull_request",
            actor="maintainer",
            pr_author="maintainer",
            head_ref="fix/emergency-status",
            head_repo="southwest-ai-labs/gestalt",
            repo="southwest-ai-labs/gestalt",
            labels=("ledger-status-override",),
        )
        override_report = self._run_guard(head_ref=head_sha, ctx=override_ctx)
        self.assertTrue(override_report["passed"])
        self.assertTrue(override_report["authorized_bypass"])


if __name__ == "__main__":
    unittest.main()
