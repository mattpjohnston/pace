#!/usr/bin/env python3
"""Behavior tests for packaging/homebrew/render-tap.py."""

from __future__ import annotations

import importlib.util
import json
import os
import re
import subprocess
import sys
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

    def test_build_tauri_updater_manifest_scopes_to_signed_nsis_and_appimage(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            assets = Path(tmp)
            for name in (
                "pace_1.2.0_amd64.AppImage",
                "pace_1.2.0_x64-setup.exe",
                "pace_1.2.0_x64_en-US.msi",
                "pace_1.2.0_amd64.deb",
                "pace-1.2.0-1.x86_64.rpm",
                "pace_1.2.0_aarch64.dmg",
                "pace_1.2.0_aarch64.app.tar.gz",
            ):
                (assets / name).write_bytes(b"payload")

            (assets / "pace_1.2.0_amd64.AppImage.sig").write_text("appimage-sig\n", encoding="utf-8")
            (assets / "pace_1.2.0_x64-setup.exe.sig").write_text("nsis-sig\n", encoding="utf-8")
            (assets / "pace_1.2.0_x64_en-US.msi.sig").write_text("msi-sig\n", encoding="utf-8")
            (assets / "pace_1.2.0_amd64.deb.sig").write_text("deb-sig\n", encoding="utf-8")
            (assets / "pace-1.2.0-1.x86_64.rpm.sig").write_text("rpm-sig\n", encoding="utf-8")
            (assets / "pace_1.2.0_aarch64.dmg.sig").write_text("dmg-sig\n", encoding="utf-8")
            (assets / "pace_1.2.0_aarch64.app.tar.gz.sig").write_text("macos-sig\n", encoding="utf-8")

            manifest = render_tap.build_tauri_updater_manifest(
                "1.2.0",
                "v1.2.0",
                assets,
                pub_date="2026-12-11T00:00:00Z",
            )
            self.assertIsNotNone(manifest)
            assert manifest is not None
            self.assertEqual(manifest["version"], "1.2.0")
            self.assertEqual(manifest["pub_date"], "2026-12-11T00:00:00Z")
            self.assertEqual(
                set(manifest["platforms"]),  # type: ignore[arg-type]
                {"linux-x86_64-appimage", "windows-x86_64-nsis"},
            )
            self.assertEqual(
                manifest["platforms"]["linux-x86_64-appimage"],  # type: ignore[index]
                {
                    "signature": "appimage-sig",
                    "url": "https://github.com/mattpjohnston/pace/releases/download/v1.2.0/pace_1.2.0_amd64.AppImage",
                },
            )
            self.assertEqual(
                manifest["platforms"]["windows-x86_64-nsis"],  # type: ignore[index]
                {
                    "signature": "nsis-sig",
                    "url": "https://github.com/mattpjohnston/pace/releases/download/v1.2.0/pace_1.2.0_x64-setup.exe",
                },
            )

            macos_manifest = render_tap.build_tauri_updater_manifest(
                "1.2.0",
                "v1.2.0",
                assets,
                pub_date="2026-12-11T00:00:00Z",
                include_macos=True,
            )
            assert macos_manifest is not None
            self.assertIn("darwin-aarch64-app", macos_manifest["platforms"])  # type: ignore[operator]

    def test_build_tauri_updater_manifest_rejects_empty_or_missing_and_skips_latest_json(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            assets = Path(tmp)
            checksums_file = assets / "SHA256SUMS.txt"
            checksums_file.write_text(
                f"{SAMPLE_CHECKSUMS}\n{'9' * 64}  latest.json\n",
                encoding="utf-8",
            )
            checksums = render_tap.parse_checksums(checksums_file)
            self.assertNotIn("latest.json", checksums)

            self.assertIsNone(render_tap.build_tauri_updater_manifest("1.2.0", "v1.2.0", assets))

            (assets / "pace_1.2.0_amd64.AppImage.sig").write_text("sig", encoding="utf-8")
            with self.assertRaises(ValueError):
                render_tap.build_tauri_updater_manifest("1.2.0", "v1.2.0", assets)

            (assets / "pace_1.2.0_amd64.AppImage").write_bytes(b"payload")
            (assets / "pace_1.2.0_amd64.AppImage.sig").write_text("   \n", encoding="utf-8")
            with self.assertRaises(ValueError):
                render_tap.build_tauri_updater_manifest("1.2.0", "v1.2.0", assets)

    def test_build_tauri_updater_manifest_enforces_required_platforms(self) -> None:
        required = ("linux-x86_64-appimage", "windows-x86_64-nsis")
        with tempfile.TemporaryDirectory() as tmp:
            assets = Path(tmp)
            with self.assertRaises(ValueError):
                render_tap.build_tauri_updater_manifest(
                    "1.2.0",
                    "v1.2.0",
                    assets,
                    required_platforms=required,
                )

            (assets / "pace_1.2.0_amd64.AppImage").write_bytes(b"payload")
            (assets / "pace_1.2.0_amd64.AppImage.sig").write_text("appimage-sig", encoding="utf-8")
            with self.assertRaises(ValueError):
                render_tap.build_tauri_updater_manifest("1.2.0", "v1.2.0", assets)
            with self.assertRaises(ValueError):
                render_tap.build_tauri_updater_manifest(
                    "1.2.0",
                    "v1.2.0",
                    assets,
                    required_platforms=required,
                )

    def test_updater_pubkey_validation_and_cli_config_overlay(self) -> None:
        valid_key = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDAxMjM0NTY3ODlBQkNERUYKUldRZjZMUkNHQTlpNTNtbFllY080SXpUNTFUR1Bwdld1Y05TQ2gxQ0JNMFFUYUxuNzNZN0dGTzMK"
        overlay = render_tap.build_tauri_updater_config_overlay(f"  {valid_key}\n")
        self.assertEqual(
            overlay,
            {
                "bundle": {"createUpdaterArtifacts": True},
                "plugins": {"updater": {"pubkey": valid_key}},
            },
        )

        for bad in (
            "",
            "   ",
            "REPLACE_WITH_KEY_1234567890",
            "RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3",
            "d3JvbmcgaGVhZGVyOiAxMjMKUldRZjZMUkNHQTlpNTNtbFllY080SXpUNTFUR1Bwdld1Y05TQ2gxQ0JNMFFUYUxuNzNZN0dGTzMK",
            "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDAxCg==",
        ):
            with self.assertRaises(ValueError):
                render_tap.validate_updater_pubkey(bad)

        with tempfile.TemporaryDirectory() as tmp:
            overlay_out = Path(tmp) / "updater.overlay.json"
            env = dict(os.environ)
            env["PACE_UPDATER_PUBKEY"] = f" {valid_key}\n"
            proc = subprocess.run(
                [
                    sys.executable,
                    "-B",
                    str(Path(__file__).resolve().with_name("render-tap.py")),
                    "--emit-updater-config-out",
                    str(overlay_out),
                ],
                env=env,
                check=True,
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 0)
            written = json.loads(overlay_out.read_text(encoding="utf-8"))
            self.assertEqual(written["plugins"]["updater"]["pubkey"], valid_key)
            self.assertTrue(written["bundle"]["createUpdaterArtifacts"])

    def test_cli_require_updater_platforms_rejects_partial_and_succeeds_complete(self) -> None:
        script = Path(__file__).resolve().with_name("render-tap.py")
        with tempfile.TemporaryDirectory() as tmp:
            assets = Path(tmp) / "assets"
            assets.mkdir()
            checksums_file = Path(tmp) / "SHA256SUMS.txt"
            checksums_file.write_text(SAMPLE_CHECKSUMS + "\n", encoding="utf-8")
            latest_out = Path(tmp) / "latest.json"
            base_cmd = [
                sys.executable,
                "-B",
                str(script),
                "--version",
                "1.2.0",
                "--tag",
                "v1.2.0",
                "--checksums",
                str(checksums_file),
                "--assets-dir",
                str(assets),
                "--updater-manifest-out",
                str(latest_out),
                "--pub-date",
                "2026-12-11T00:00:00Z",
                "--require-updater-platforms",
                "linux-x86_64-appimage,windows-x86_64-nsis",
            ]

            missing_both = subprocess.run(base_cmd, capture_output=True, text=True)
            self.assertNotEqual(missing_both.returncode, 0)
            self.assertFalse(latest_out.exists())

            (assets / "pace_1.2.0_amd64.AppImage").write_bytes(b"appimage")
            (assets / "pace_1.2.0_amd64.AppImage.sig").write_text("appimage-sig\n", encoding="utf-8")
            missing_windows = subprocess.run(base_cmd, capture_output=True, text=True)
            self.assertNotEqual(missing_windows.returncode, 0)
            self.assertFalse(latest_out.exists())

            (assets / "pace_1.2.0_x64-setup.exe").write_bytes(b"nsis")
            (assets / "pace_1.2.0_x64-setup.exe.sig").write_text("nsis-sig\n", encoding="utf-8")
            complete = subprocess.run(base_cmd, check=True, capture_output=True, text=True)
            self.assertEqual(complete.returncode, 0)
            manifest = json.loads(latest_out.read_text(encoding="utf-8"))
            self.assertEqual(
                set(manifest["platforms"]),
                {"linux-x86_64-appimage", "windows-x86_64-nsis"},
            )


if __name__ == "__main__":
    unittest.main()
