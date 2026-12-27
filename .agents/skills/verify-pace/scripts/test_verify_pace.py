#!/usr/bin/env python3
"""Regression tests for the verify-pace CLI helper."""

from __future__ import annotations

import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

VERIFY_PACE = Path(__file__).with_name("verify-pace")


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


if __name__ == "__main__":
    unittest.main()
