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
            for bad in ["missing-colon", "abc:PACE"]:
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


if __name__ == "__main__":
    unittest.main()
