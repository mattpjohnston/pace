#!/usr/bin/env python3
"""Behavior tests for packaging/homebrew/render-tap.py."""

from __future__ import annotations

import importlib.util
import re
import tempfile
import unittest
from pathlib import Path

try:
    import tomllib
except ModuleNotFoundError:  # Python < 3.11
    tomllib = None  # type: ignore[assignment]


def read_workspace_version_regex(text: str) -> str:
    section_match = re.search(
        r"(?ms)^\[workspace\.package\]\s*(.*?)(?=^\[|\Z)",
        text,
    )
    if section_match is None:
        raise ValueError("missing [workspace.package] section")
    version_match = re.search(
        r'(?m)^\s*version\s*=\s*"([^"]+)"\s*(?:#.*)?$',
        section_match.group(1),
    )
    if version_match is None:
        raise ValueError("missing version in [workspace.package]")
    return version_match.group(1)


def read_workspace_version(cargo_toml_path: Path) -> str:
    text = cargo_toml_path.read_text(encoding="utf-8")
    if tomllib is not None:
        cargo_toml = tomllib.loads(text)
        version = cargo_toml["workspace"]["package"]["version"]
        if not isinstance(version, str) or not version:
            raise ValueError("invalid [workspace.package].version")
        return version
    return read_workspace_version_regex(text)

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
        self.assertNotIn('version "1.2.0"', formula)
        self.assertIn(f'sha256 "{"2" * 64}"', formula)

        cask = render_tap.render_cask_ruby("1.2.0", "v1.2.0", checksums)
        self.assertIn(
            'url "https://github.com/mattpjohnston/pace/releases/download/v#{version}/pace_#{version}_#{arch}.dmg"',
            cask,
        )
        self.assertNotIn("releases/download/v1.2.0/pace_#{version}", cask)
        self.assertNotIn("conflicts_with formula:", cask)
        self.assertIn("depends_on :macos", cask)
        self.assertIn('uninstall quit: "dev.mattpjohnston.pace"', cask)

        zap_match = re.search(r"  zap trash: \[\n(.*?)\n  \]", cask, re.DOTALL)
        self.assertIsNotNone(zap_match)
        assert zap_match is not None
        zap_paths = re.findall(r'"([^"]+)"', zap_match.group(1))
        self.assertEqual(zap_paths, list(render_tap.CASK_ZAP_TRASH_PATHS))
        self.assertEqual(zap_paths, sorted(zap_paths, key=str.lower))
        self.assertEqual(
            zap_paths,
            [
                "~/.cache/pace",
                "~/Library/Application Support/dev.mattpjohnston.pace",
                "~/Library/Caches/dev.mattpjohnston.pace",
                "~/Library/HTTPStorages/dev.mattpjohnston.pace",
                "~/Library/LaunchAgents/pace.plist",
                "~/Library/Preferences/dev.mattpjohnston.pace.plist",
                "~/Library/Saved Application State/dev.mattpjohnston.pace.savedState",
                "~/Library/WebKit/dev.mattpjohnston.pace",
            ],
        )
        self.assertLess(cask.index("zap trash:"), cask.index("caveats <<~EOS"))
        self.assertNotIn("~/.config/pace", cask)
        self.assertNotIn("~/Library/Caches/pace", cask)
        self.assertNotIn("~/Library/Logs/dev.mattpjohnston.pace", cask)

        missing = dict(checksums)
        del missing["pace_1.2.0_x64.dmg"]
        with self.assertRaises(KeyError):
            render_tap.render_cask_ruby("1.2.0", "v1.2.0", missing)

    def test_checked_in_cask_stays_in_sync_with_render_cask_ruby(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "SHA256SUMS.txt"
            path.write_text(SAMPLE_CHECKSUMS + "\n", encoding="utf-8")
            checksums = render_tap.parse_checksums(path)

        rendered = render_tap.render_cask_ruby("1.2.0", "v1.2.0", checksums)
        checked_in = Path(__file__).with_name("pace.rb").read_text(encoding="utf-8")

        self.assertNotIn("conflicts_with formula:", checked_in)
        self.assertIn("depends_on :macos", checked_in)
        self.assertIn('uninstall quit: "dev.mattpjohnston.pace"', checked_in)
        self.assertLess(checked_in.index("zap trash:"), checked_in.index("caveats <<~EOS"))

        zap_pattern = re.compile(r"  zap trash: \[\n(.*?)\n  \]", re.DOTALL)
        rendered_zap = zap_pattern.search(rendered)
        checked_in_zap = zap_pattern.search(checked_in)
        self.assertIsNotNone(rendered_zap)
        self.assertIsNotNone(checked_in_zap)
        assert rendered_zap is not None and checked_in_zap is not None
        self.assertEqual(checked_in_zap.group(0), rendered_zap.group(0))

        # Everything outside the version/sha256 header block must stay identical.
        header_re = re.compile(r'(?ms)^  version ".*?\n\n(?=  url )')
        self.assertEqual(
            header_re.sub("  <VERSION_AND_SHA256>\n\n", checked_in),
            header_re.sub("  <VERSION_AND_SHA256>\n\n", rendered),
        )

    def test_checked_in_cask_version_matches_workspace_cargo_toml(self) -> None:
        repo_root = Path(__file__).resolve().parents[2]
        workspace_version = read_workspace_version(repo_root / "Cargo.toml")
        self.assertIsInstance(workspace_version, str)
        self.assertTrue(workspace_version)

        checked_in = Path(__file__).with_name("pace.rb").read_text(encoding="utf-8")
        version_matches = re.findall(r'(?m)^  version "([^"]+)"$', checked_in)
        self.assertEqual(
            version_matches,
            [workspace_version],
            "packaging/homebrew/pace.rb version drifted from Cargo.toml [workspace.package].version",
        )

    def test_checked_in_formula_version_matches_workspace_cargo_toml(self) -> None:
        repo_root = Path(__file__).resolve().parents[2]
        workspace_version = read_workspace_version(repo_root / "Cargo.toml")
        checked_in = (Path(__file__).with_name("Formula") / "pace.rb").read_text(encoding="utf-8")
        version_matches = re.findall(r'(?m)^  version "([^"]+)"$', checked_in)
        self.assertEqual(
            version_matches,
            [workspace_version],
            "packaging/homebrew/Formula/pace.rb version drifted from Cargo.toml [workspace.package].version",
        )

    def test_read_workspace_version_regex_fallback_scopes_to_workspace_package(self) -> None:
        fixture = (
            "[package]\n"
            'version = "0.0.1"\n'
            "\n"
            "[dependencies]\n"
            'serde = { version = "1.0" }\n'
            "\n"
            "[workspace.package]\n"
            'edition = "2024"\n'
            'version = "1.6.0" # current release\n'
            "\n"
            "[workspace.dependencies]\n"
            'foo = { version = "9.9.9" }\n'
        )
        self.assertEqual(read_workspace_version_regex(fixture), "1.6.0")
        with self.assertRaises(ValueError):
            read_workspace_version_regex('[package]\nversion = "0.0.1"\n')


if __name__ == "__main__":
    unittest.main()
