#!/usr/bin/env python3
"""Regression tests for the verify-pace CLI helper."""

from __future__ import annotations

import importlib.machinery
import importlib.util
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

VERIFY_PACE = Path(__file__).with_name("verify-pace")


def load_verify_pace_module():
    loader = importlib.machinery.SourceFileLoader("verify_pace_mod", str(VERIFY_PACE))
    spec = importlib.util.spec_from_loader("verify_pace_mod", loader)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class VerifyPaceCleanupTests(unittest.TestCase):
    def _write_run_state(self, run_dir: Path, evidence_dir: Path) -> None:
        run_dir.mkdir(parents=True, exist_ok=True)
        (run_dir / "state.json").write_text(
            json.dumps(
                {
                    "managed_by": "verify-pace",
                    "run_id": "test-run",
                    "evidence_dir": str(evidence_dir),
                    "gui_pid": None,
                    "gui_pgid": None,
                }
            ),
            encoding="utf-8",
        )

    def test_cleanup_succeeds_when_evidence_dir_exists(self) -> None:
        with tempfile.TemporaryDirectory(prefix="pace-vp-test-") as base:
            base_path = Path(base)
            run_dir = base_path / "run"
            ev_dir = base_path / "evidence"
            ev_dir.mkdir()
            artifact = ev_dir / "proof.txt"
            artifact.write_text("ok\n", encoding="utf-8")
            self._write_run_state(run_dir, ev_dir)

            res = subprocess.run(
                [sys.executable, str(VERIFY_PACE), "cleanup", "--run-dir", str(run_dir)],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res.returncode, 0, msg=res.stderr)
            payload = json.loads(res.stdout)
            self.assertTrue(payload["ok"])
            self.assertTrue(payload["evidence_preserved"])
            self.assertEqual(payload["evidence_files"], [str(artifact.resolve())])
            self.assertFalse(run_dir.exists())
            self.assertTrue(ev_dir.exists())

    def test_cleanup_fails_when_evidence_dir_missing(self) -> None:
        with tempfile.TemporaryDirectory(prefix="pace-vp-test-") as base:
            base_path = Path(base)
            run_dir = base_path / "run"
            ev_dir = base_path / "missing-evidence"
            self._write_run_state(run_dir, ev_dir)

            res = subprocess.run(
                [sys.executable, str(VERIFY_PACE), "cleanup", "--run-dir", str(run_dir)],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(res.returncode, 1)
            payload = json.loads(res.stdout)
            self.assertFalse(payload["ok"])
            self.assertFalse(payload["evidence_preserved"])
            self.assertEqual(payload["evidence_files"], [])
            self.assertIn("Evidence directory missing after cleanup", payload["error"])
            self.assertIn("Evidence directory missing after cleanup", res.stderr)
            self.assertFalse(run_dir.exists())


class VerifyPaceTuiExpectationTests(unittest.TestCase):
    def setUp(self) -> None:
        self.mod = load_verify_pace_module()
        self.frames = [
            {"step": "initial", "screen": "PACE\nClaude\nOpenCode Go"},
            {"step": "key:f", "screen": "PACE filter: Claude\nClaude"},
            {"step": "key:f", "screen": "PACE filter: Gemini\nGoogle AI"},
            {"step": "key:a", "screen": "PACE\nClaude\nGoogle AI\nOpenCode Go"},
        ]
        self.combined = "\n\n".join(f["screen"] for f in self.frames)

    def test_frame_expectations_pass_for_positive_and_negative_indices(self) -> None:
        failures = self.mod.evaluate_tui_expectations(
            self.frames,
            self.combined,
            ["PACE"],
            ["386d"],
            [
                "1:filter: Claude",
                "2:filter: Gemini",
                "3:OpenCode Go",
                "-1:OpenCode Go",
            ],
            ["1:OpenCode Go", "2:OpenCode Go", "3:filter:", "-1:filter:"],
        )
        self.assertEqual(failures, [])

    def test_frame_expectations_catch_wrong_frame_and_out_of_range(self) -> None:
        only_initial_has_opencode = [
            self.frames[0],
            self.frames[1],
            self.frames[2],
            {"step": "key:a", "screen": "PACE\nClaude\nGoogle AI"},
        ]
        combined = "\n\n".join(f["screen"] for f in only_initial_has_opencode)
        failures = self.mod.evaluate_tui_expectations(
            only_initial_has_opencode,
            combined,
            ["OpenCode Go"],
            [],
            ["3:OpenCode Go", "9:PACE"],
            ["0:OpenCode Go", "-10:PACE"],
        )
        self.assertEqual(len(failures), 4)
        self.assertIn("frame 3", failures[0])
        self.assertIn("out of range", failures[1])
        self.assertIn("frame 0", failures[2])
        self.assertIn("out of range", failures[3])

    def test_cli_rejects_malformed_frame_expectation_with_exit_2(self) -> None:
        with tempfile.TemporaryDirectory(prefix="pace-vp-test-") as base:
            base_path = Path(base)
            run_dir = base_path / "run"
            run_dir.mkdir()
            (run_dir / "state.json").write_text(
                json.dumps(
                    {
                        "managed_by": "verify-pace",
                        "run_id": "test-run",
                        "evidence_dir": str(base_path / "evidence"),
                        "pace_bin": "/bin/true",
                        "fixture_dir": str(base_path),
                        "isolated_home": str(base_path),
                        "now_unix": 1765000000,
                    }
                ),
                encoding="utf-8",
            )
            for bad in ["missing-colon", "abc:PACE", "1:", "-1:"]:
                res = subprocess.run(
                    [
                        sys.executable,
                        str(VERIFY_PACE),
                        "tui",
                        "--run-dir",
                        str(run_dir),
                        "--expect-frame-contains",
                        bad,
                    ],
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(res.returncode, 2, msg=bad)

    def test_parse_frame_expectation_rejects_empty_needle_and_accepts_equals_negative_flag(
        self,
    ) -> None:
        with self.assertRaises(ValueError):
            self.mod.parse_frame_expectation("1:")
        with self.assertRaises(ValueError):
            self.mod.parse_frame_expectation("-1:")
        args = self.mod.build_parser().parse_args(
            [
                "tui",
                "--run-dir",
                "run",
                "--expect-frame-contains=-1:OpenCode Go",
                "--expect-frame-absent=-1:filter:",
            ]
        )
        self.assertEqual(args.expect_frame_contains, ["-1:OpenCode Go"])
        self.assertEqual(args.expect_frame_absent, ["-1:filter:"])
        self.assertEqual(
            self.mod.evaluate_tui_expectations(
                self.frames,
                self.combined,
                [],
                [],
                args.expect_frame_contains,
                args.expect_frame_absent,
            ),
            [],
        )


class VerifyPaceBudgetFixtureArgsTests(unittest.TestCase):
    def setUp(self) -> None:
        self.mod = load_verify_pace_module()

    def test_budget_subcommand_omits_implicit_now_and_inserts_before_separator(self) -> None:
        self.assertEqual(
            self.mod.append_fixture_args(
                ["budget", "set", "opencode", "10/day"], "/tmp/fix", None, 1765000000
            ),
            ["budget", "set", "opencode", "10/day", "--fixture-dir", "/tmp/fix"],
        )
        self.assertEqual(
            self.mod.append_fixture_args(
                ["budget", "set", "opencode", "--", "-5/day"], "/tmp/fix", None, 1765000000
            ),
            ["budget", "set", "opencode", "--fixture-dir", "/tmp/fix", "--", "-5/day"],
        )
        self.assertEqual(
            self.mod.append_fixture_args(
                ["budget", "list"], "/tmp/fix", 1765000123, 1765000000
            ),
            ["budget", "list", "--fixture-dir", "/tmp/fix", "--now", "1765000123"],
        )
        self.assertEqual(
            self.mod.append_fixture_args(
                ["providers", "list", "--json"], "/tmp/fix", 1765000123, 1765000000
            ),
            ["providers", "list", "--json", "--fixture-dir", "/tmp/fix"],
        )
        self.assertEqual(
            self.mod.append_fixture_args(
                ["providers", "list", "--json"], "/tmp/fix", None, 1765000000
            ),
            ["providers", "list", "--json", "--fixture-dir", "/tmp/fix"],
        )
        self.assertEqual(
            self.mod.append_fixture_args(
                ["auth", "list", "--json"], "/tmp/fix", 1765000123, 1765000000
            ),
            ["auth", "list", "--json", "--fixture-dir", "/tmp/fix"],
        )
        self.assertEqual(
            self.mod.append_fixture_args(
                ["auth", "list", "--json"], "/tmp/fix", None, 1765000000
            ),
            ["auth", "list", "--json", "--fixture-dir", "/tmp/fix"],
        )
        self.assertEqual(
            self.mod.append_fixture_args(
                ["providers", "test", "my-proxy", "--json"],
                "/tmp/fix",
                None,
                1765000000,
            ),
            [
                "providers",
                "test",
                "my-proxy",
                "--json",
                "--fixture-dir",
                "/tmp/fix",
                "--now",
                "1765000000",
            ],
        )
        self.assertEqual(
            self.mod.append_fixture_args(
                ["status", "--format", "json"], "/tmp/fix", None, 1765000000
            ),
            [
                "status",
                "--format",
                "json",
                "--fixture-dir",
                "/tmp/fix",
                "--now",
                "1765000000",
            ],
        )


if __name__ == "__main__":
    unittest.main()
