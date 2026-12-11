#!/usr/bin/env python3
"""Behavior tests for packaging/homebrew/render-tap.py."""

from __future__ import annotations

import importlib.util
import tempfile
import unittest
from pathlib import Path

MODULE_PATH = Path(__file__).with_name("render-tap.py")
SPEC = importlib.util.spec_from_file_location("render_tap", MODULE_PATH)
assert SPEC is not None and SPEC.loader is not None
render_tap = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(render_tap)


SAMPLE_CHECKSUMS = "\n".join(
    [
        f"{'1' * 64}  pace-v1.2.0-x86_64-unknown-linux-gnu.tar.gz",
        f"{'2' * 64} *pace-v1.2.0-aarch64-apple-darwin.tar.gz",
        f"{'3' * 64}  pace-v1.2.0-x86_64-apple-darwin.tar.gz",
        f"{'4' * 64}  pace-v1.2.0-x86_64-pc-windows-msvc.zip",
        f"{'A' * 64}  pace_1.2.0_aarch64.dmg",
        f"{'B' * 64}  pace_1.2.0_x64.dmg",
        f"{'c' * 64}  SHA256SUMS.txt",
        f"{'d' * 64}  release-manifest.json",
    ]
)


class RenderTapTests(unittest.TestCase):
    def test_parse_checksums_validates_normalizes_and_rejects_duplicates(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "SHA256SUMS.txt"
            path.write_text(SAMPLE_CHECKSUMS + "\n", encoding="utf-8")
            parsed = render_tap.parse_checksums(path)

            self.assertEqual(parsed["pace_1.2.0_aarch64.dmg"], "a" * 64)
            self.assertEqual(parsed["pace-v1.2.0-aarch64-apple-darwin.tar.gz"], "2" * 64)
            self.assertNotIn("SHA256SUMS.txt", parsed)
            self.assertNotIn("release-manifest.json", parsed)

            dup = Path(tmp) / "dup.txt"
            dup.write_text(
                f"{'1' * 64}  pace_1.2.0_x64.dmg\n{'2' * 64}  pace_1.2.0_x64.dmg\n",
                encoding="utf-8",
            )
            with self.assertRaises(ValueError):
                render_tap.parse_checksums(dup)

            bad_line = Path(tmp) / "bad_line.txt"
            bad_line.write_text("not-two-columns\n", encoding="utf-8")
            with self.assertRaises(ValueError):
                render_tap.parse_checksums(bad_line)

            bad_hex = Path(tmp) / "bad_hex.txt"
            bad_hex.write_text("zzzz pace_1.2.0_x64.dmg\n", encoding="utf-8")
            with self.assertRaises(ValueError):
                render_tap.parse_checksums(bad_hex)

            empty = Path(tmp) / "empty.txt"
            empty.write_text("\n", encoding="utf-8")
            with self.assertRaises(ValueError):
                render_tap.parse_checksums(empty)

    def test_build_release_manifest_checks_version_tag_and_infers_targets(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "SHA256SUMS.txt"
            path.write_text(SAMPLE_CHECKSUMS + "\n", encoding="utf-8")
            checksums = render_tap.parse_checksums(path)

        manifest = render_tap.build_release_manifest("1.2.0", "v1.2.0", checksums)
        self.assertEqual(manifest["schema_version"], 1)
        self.assertEqual(manifest["version"], "1.2.0")
        self.assertEqual(manifest["tag"], "v1.2.0")
        self.assertEqual(
            manifest["release_url"],
            "https://github.com/mattpjohnston/pace/releases/tag/v1.2.0",
        )
        assets = {entry["name"]: entry["target"] for entry in manifest["assets"]}  # type: ignore[index]
        self.assertEqual(
            assets["pace-v1.2.0-x86_64-unknown-linux-gnu.tar.gz"],
            "x86_64-unknown-linux-gnu",
        )
        self.assertEqual(
            assets["pace-v1.2.0-x86_64-pc-windows-msvc.zip"],
            "x86_64-pc-windows-msvc",
        )
        self.assertIsNone(assets["pace_1.2.0_aarch64.dmg"])

        with self.assertRaises(ValueError):
            render_tap.build_release_manifest("1.2.1", "v1.2.0", checksums)
        with self.assertRaises(ValueError):
            render_tap.build_release_manifest("vv1.2.0", "v1.2.0", checksums)
        with self.assertRaises(ValueError):
            render_tap.build_release_manifest("1.2.0\n", "v1.2.0\n", checksums)
        with self.assertRaises(ValueError):
            render_tap.build_release_manifest("01.2.0", "v01.2.0", checksums)
        with self.assertRaises(ValueError):
            render_tap.build_release_manifest("1.2.0", "1.2.0", checksums)

    def test_render_formula_and_cask_emit_strict_homebrew_dsl(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "SHA256SUMS.txt"
            path.write_text(SAMPLE_CHECKSUMS + "\n", encoding="utf-8")
            checksums = render_tap.parse_checksums(path)

        formula = render_tap.render_formula_ruby("1.2.0", "v1.2.0", checksums)
        self.assertIn("on_arm do", formula)
        self.assertIn("on_intel do", formula)
        self.assertIn("depends_on arch: :x86_64", formula)
        self.assertNotIn("Hardware::CPU", formula)
        self.assertIn(f'sha256 "{"2" * 64}"', formula)

        cask = render_tap.render_cask_ruby("1.2.0", "v1.2.0", checksums)
        self.assertIn(
            'url "https://github.com/mattpjohnston/pace/releases/download/v#{version}/pace_#{version}_#{arch}.dmg"',
            cask,
        )
        self.assertNotIn("releases/download/v1.2.0/pace_#{version}", cask)
        self.assertIn('conflicts_with formula: "pace"', cask)
        self.assertIn('"~/.cache/pace"', cask)
        self.assertNotIn("~/Library/Caches/pace", cask)

        missing = dict(checksums)
        del missing["pace_1.2.0_x64.dmg"]
        with self.assertRaises(KeyError):
            render_tap.render_cask_ruby("1.2.0", "v1.2.0", missing)


if __name__ == "__main__":
    unittest.main()
