#!/usr/bin/env python3
"""Unit and git-integration tests for scripts/check_sensitive_pr.py."""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import check_sensitive_pr as detector


class TestSensitivePRDetector(unittest.TestCase):
    def test_non_sensitive_paths_do_not_trigger(self) -> None:
        entries = [
            detector.DiffEntry(status="M", path="README.md"),
            detector.DiffEntry(status="M", path="docs/ARCHITECTURE.md"),
            detector.DiffEntry(status="M", path="gestalt-search/src/lib.rs"),
            detector.DiffEntry(status="A", path="gestalt-proto/src/new_msg.rs"),
        ]
        self.assertEqual(detector.detect_sensitive_changes(entries), [])

    def test_auth_dependencies_consensus_secrets_mesh_workflows_trigger(self) -> None:
        cases = [
            ("gestalt-ws/src/auth.rs", "auth"),
            ("Cargo.toml", "dependencies"),
            ("gestalt_core/Cargo.toml", "dependencies"),
            ("gestalt_core/src/adapters/auth/google_oauth.rs", "auth"),
            ("gestalt-router/src/consensus/quorum.rs", "consensus-crypto"),
            ("gestalt-router/src/shadow/privacy.rs", "secrets"),
            ("gestalt-router/src/event_bus.rs", "mesh"),
            ("gestalt_swarm/src/pool.rs", "mesh"),
            (".github/workflows/ci.yml", "ci-workflows"),
        ]
        for path, expected_category in cases:
            with self.subTest(path=path):
                matches = detector.detect_sensitive_changes([detector.DiffEntry(status="M", path=path)])
                self.assertTrue(matches, f"Expected {path} to be flagged as sensitive")
                self.assertIn(expected_category, matches[0])
                self.assertIn(path, matches[0])

    def test_has_full_ci_label(self) -> None:
        self.assertFalse(detector.has_full_ci_label("[]"))
        self.assertFalse(detector.has_full_ci_label(json.dumps([{"name": "bug"}, {"name": "ci"}])))
        self.assertTrue(detector.has_full_ci_label(json.dumps([{"name": "full-ci"}])))
        self.assertTrue(detector.has_full_ci_label(json.dumps(["enhancement", "full-ci"])))

    def test_format_gate_failure_contains_diagnostic_and_paths(self) -> None:
        msg = detector.format_gate_failure(["[auth] gestalt-ws/src/auth.rs", "[dependencies] Cargo.toml"])
        self.assertIn("NEEDS-LABEL: full-ci", msg)
        self.assertIn("gestalt-ws/src/auth.rs", msg)
        self.assertIn("Cargo.toml", msg)

    def test_git_rename_detection_catches_renamed_test_file(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            repo = Path(tmpdir)
            self._git(repo, "init")
            self._git(repo, "config", "user.email", "test@example.com")
            self._git(repo, "config", "user.name", "Test User")

            test_file = repo / "gestalt-search" / "tests" / "query_test.rs"
            test_file.parent.mkdir(parents=True)
            test_file.write_text("#[test]\nfn it_works() { assert_eq!(2 + 2, 4); }\n", encoding="utf-8")
            self._git(repo, "add", ".")
            self._git(repo, "commit", "-m", "initial")
            base_sha = self._git(repo, "rev-parse", "HEAD")

            # Rename the test file to a non-test-looking path to verify git rename detection.
            renamed = repo / "gestalt-search" / "src" / "query_helper.rs"
            renamed.parent.mkdir(parents=True, exist_ok=True)
            self._git(repo, "mv", str(test_file.relative_to(repo)), str(renamed.relative_to(repo)))
            self._git(repo, "commit", "-m", "rename test file")
            head_sha = self._git(repo, "rev-parse", "HEAD")

            entries = detector.get_diff_entries(base_sha, head_sha, repo)
            matches = detector.detect_sensitive_changes(entries)
            self.assertTrue(
                any("[renamed-test-file]" in m and "query_test.rs -> gestalt-search/src/query_helper.rs" in m for m in matches),
                f"Expected renamed-test-file match, got: {matches}",
            )

    def test_enforce_cli_fails_without_label_and_passes_with_label(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            repo = Path(tmpdir)
            self._git(repo, "init")
            self._git(repo, "config", "user.email", "test@example.com")
            self._git(repo, "config", "user.name", "Test User")

            auth_file = repo / "gestalt-ws" / "src" / "auth.rs"
            auth_file.parent.mkdir(parents=True)
            auth_file.write_text("pub fn check() -> bool { true }\n", encoding="utf-8")
            self._git(repo, "add", ".")
            self._git(repo, "commit", "-m", "initial")
            base_sha = self._git(repo, "rev-parse", "HEAD")

            auth_file.write_text("pub fn check() -> bool { false }\n", encoding="utf-8")
            self._git(repo, "add", ".")
            self._git(repo, "commit", "-m", "edit auth")
            head_sha = self._git(repo, "rev-parse", "HEAD")

            gh_out = repo / "github_output.txt"
            env = {
                **os.environ,
                "BASE_SHA": base_sha,
                "HEAD_SHA": head_sha,
                "PR_LABELS_JSON": "[]",
            }
            fail_run = subprocess.run(
                [
                    sys.executable,
                    str(Path(__file__).resolve().parent / "check_sensitive_pr.py"),
                    "--repo-root",
                    str(repo),
                    "--github-output",
                    str(gh_out),
                    "--enforce",
                ],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(fail_run.returncode, 1)
            self.assertIn("NEEDS-LABEL: full-ci", fail_run.stderr)
            self.assertIn("gestalt-ws/src/auth.rs", fail_run.stderr)
            out_text = gh_out.read_text(encoding="utf-8")
            self.assertIn("full_ci=false", out_text)
            self.assertIn("sensitive=true", out_text)

            env["PR_LABELS_JSON"] = json.dumps([{"name": "full-ci"}])
            pass_run = subprocess.run(
                [
                    sys.executable,
                    str(Path(__file__).resolve().parent / "check_sensitive_pr.py"),
                    "--repo-root",
                    str(repo),
                    "--enforce",
                ],
                env=env,
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(pass_run.returncode, 0)

    @staticmethod
    def _git(repo: Path, *args: str) -> str:
        res = subprocess.run(
            ["git", *args],
            cwd=repo,
            capture_output=True,
            text=True,
            check=True,
        )
        return res.stdout.strip()


if __name__ == "__main__":
    unittest.main()
