#!/usr/bin/env python3
"""Render GitHub Release `release-manifest.json` and Homebrew Formula/Cask files from SHA256SUMS.txt."""

from __future__ import annotations

import argparse
import base64
import binascii
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import re
from urllib.parse import quote

REPO_URL = "https://github.com/mattpjohnston/pace"
CLI_TRIPLES = (
    "x86_64-unknown-linux-gnu",
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "x86_64-pc-windows-msvc",
)
SHA256_RE = re.compile(r"\A[0-9a-fA-F]{64}\Z")
TAG_RE = re.compile(r"\Av(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\Z")
DEFAULT_UPDATER_PLATFORMS = ("linux-x86_64-appimage", "windows-x86_64-nsis")
CASK_BUNDLE_ID = "dev.mattpjohnston.pace"
# Keep LaunchAgents/pace.plist in zap trash instead of uninstall delete: Homebrew runs
# `uninstall` during `brew upgrade --cask`, so deleting the plist there would erase the
# user's Launch at login opt-in on every upgrade, whereas `uninstall quit:` stops the app.
CASK_ZAP_TRASH_PATHS = (
    "~/.cache/pace",
    f"~/Library/Application Support/{CASK_BUNDLE_ID}",
    f"~/Library/Caches/{CASK_BUNDLE_ID}",
    f"~/Library/HTTPStorages/{CASK_BUNDLE_ID}",
    "~/Library/LaunchAgents/pace.plist",
    f"~/Library/Preferences/{CASK_BUNDLE_ID}.plist",
    f"~/Library/Saved Application State/{CASK_BUNDLE_ID}.savedState",
    f"~/Library/WebKit/{CASK_BUNDLE_ID}",
)


def validate_version_tag(version: str, tag: str) -> str:
    if not TAG_RE.match(tag):
        raise ValueError(f"invalid release tag {tag!r} (expected vX.Y.Z)")
    clean = version[1:] if version[:1] in ("v", "V") else version
    if clean != tag[1:]:
        raise ValueError(f"version {version!r} does not match tag {tag!r}")
    return clean


def parse_checksums(path: Path) -> dict[str, str]:
    entries: dict[str, str] = {}
    for line_no, raw_line in enumerate(path.read_text(encoding="utf-8").splitlines(), start=1):
        line = raw_line.strip()
        if not line:
            continue
        parts = line.split(None, 1)
        if len(parts) != 2:
            raise ValueError(f"{path}:{line_no}: expected '<sha256> <filename>', got {raw_line!r}")
        digest, name = parts[0].lower(), parts[1].lstrip("*")
        if not SHA256_RE.match(digest):
            raise ValueError(f"{path}:{line_no}: invalid SHA-256 hex digest {digest!r}")
        if name in {"SHA256SUMS.txt", "release-manifest.json", "latest.json"}:
            continue
        if name in entries:
            raise ValueError(f"{path}:{line_no}: duplicate checksum entry for {name!r}")
        entries[name] = digest
    if not entries:
        raise ValueError(f"{path}: no checksum entries found")
    return entries


def infer_cli_target(filename: str) -> str | None:
    if not (filename.endswith(".tar.gz") or filename.lower().endswith(".zip")):
        return None
    for triple in CLI_TRIPLES:
        if triple in filename:
            return triple
    return None


def build_release_manifest(version: str, tag: str, checksums: dict[str, str]) -> dict[str, object]:
    clean_version = validate_version_tag(version, tag)
    assets = []
    for name in sorted(checksums):
        assets.append(
            {
                "name": name,
                "sha256": checksums[name],
                "target": infer_cli_target(name),
            }
        )
    return {
        "schema_version": 1,
        "version": clean_version,
        "tag": tag,
        "release_url": f"{REPO_URL}/releases/tag/{tag}",
        "assets": assets,
    }


def require_asset_sha(checksums: dict[str, str], name: str) -> str:
    if name not in checksums:
        available = ", ".join(sorted(checksums))
        raise KeyError(f"missing expected asset {name!r} in checksums (found: {available})")
    return checksums[name]


def render_formula_ruby(version: str, tag: str, checksums: dict[str, str]) -> str:
    validate_version_tag(version, tag)
    mac_arm = f"pace-{tag}-aarch64-apple-darwin.tar.gz"
    mac_intel = f"pace-{tag}-x86_64-apple-darwin.tar.gz"
    linux_x64 = f"pace-{tag}-x86_64-unknown-linux-gnu.tar.gz"

    sha_mac_arm = require_asset_sha(checksums, mac_arm)
    sha_mac_intel = require_asset_sha(checksums, mac_intel)
    sha_linux_x64 = require_asset_sha(checksums, linux_x64)

    return f'''class Pace < Formula
  desc "Lightweight AI quota pacing monitor CLI and TUI"
  homepage "{REPO_URL}"
  license "MIT"

  on_macos do
    on_arm do
      url "{REPO_URL}/releases/download/{tag}/{mac_arm}"
      sha256 "{sha_mac_arm}"
    end

    on_intel do
      url "{REPO_URL}/releases/download/{tag}/{mac_intel}"
      sha256 "{sha_mac_intel}"
    end
  end

  on_linux do
    depends_on arch: :x86_64

    on_intel do
      url "{REPO_URL}/releases/download/{tag}/{linux_x64}"
      sha256 "{sha_linux_x64}"
    end
  end

  def install
    bin.install "pace"
  end

  test do
    assert_match version.to_s, shell_output("#{{bin}}/pace --version")
  end
end
'''


def render_cask_ruby(version: str, tag: str, checksums: dict[str, str]) -> str:
    clean = validate_version_tag(version, tag)
    arm_dmg = f"pace_{clean}_aarch64.dmg"
    x64_dmg = f"pace_{clean}_x64.dmg"
    sha_arm = require_asset_sha(checksums, arm_dmg)
    sha_x64 = require_asset_sha(checksums, x64_dmg)
    zap_entries = "\n".join(f'    "{path}",' for path in CASK_ZAP_TRASH_PATHS)

    return f'''cask "pace" do
  arch arm: "aarch64", intel: "x64"

  version "{clean}"
  sha256 arm:   "{sha_arm}",
         intel: "{sha_x64}"

  url "{REPO_URL}/releases/download/v#{{version}}/pace_#{{version}}_#{{arch}}.dmg"
  name "pace"
  desc "Modern AI quota pacing monitor (tray app + CLI/TUI)"
  homepage "{REPO_URL}"

  livecheck do
    url :url
    strategy :github_latest
  end

  depends_on :macos

  app "pace.app"
  binary "#{{appdir}}/pace.app/Contents/MacOS/pace"

  uninstall quit: "{CASK_BUNDLE_ID}"

  zap trash: [
{zap_entries}
  ]

  caveats <<~EOS
    macOS builds are currently unsigned. Before the first launch, clear Gatekeeper quarantine:
      xattr -cr #{{appdir}}/pace.app
  EOS
end
'''


def validate_updater_pubkey(pubkey: str) -> str:
    clean = pubkey.strip()
    if not clean or any(ch.isspace() for ch in clean) or clean.startswith("REPLACE_"):
        raise ValueError("PACE_UPDATER_PUBKEY is empty or a placeholder")
    try:
        outer = base64.b64decode(clean.encode("ascii"), validate=True).decode("utf-8")
    except (UnicodeEncodeError, UnicodeDecodeError, binascii.Error) as exc:
        raise ValueError("PACE_UPDATER_PUBKEY is not valid base64 UTF-8") from exc

    lines = outer.splitlines()
    if len(lines) < 2 or not lines[0].startswith("untrusted comment: "):
        raise ValueError("PACE_UPDATER_PUBKEY must decode to a Minisign comment + key block")
    if any(extra.strip() for extra in lines[2:]):
        raise ValueError("PACE_UPDATER_PUBKEY contains unexpected trailing lines")

    try:
        raw_key = base64.b64decode(lines[1].strip().encode("ascii"), validate=True)
    except (UnicodeEncodeError, binascii.Error) as exc:
        raise ValueError("PACE_UPDATER_PUBKEY inner key line is not valid base64") from exc
    if len(raw_key) != 42 or not raw_key.startswith(b"Ed"):
        raise ValueError("PACE_UPDATER_PUBKEY inner key is not a valid Ed25519 Minisign public key")
    return clean


def build_tauri_updater_config_overlay(pubkey: str) -> dict[str, object]:
    clean = validate_updater_pubkey(pubkey)
    return {
        "bundle": {"createUpdaterArtifacts": True},
        "plugins": {"updater": {"pubkey": clean}},
    }


def infer_updater_platform(sig_name: str, *, include_macos: bool = False) -> str | None:
    lower = sig_name.lower()
    if lower.endswith(".appimage.sig"):
        if "aarch64" in lower or "arm64" in lower:
            return None
        return "linux-x86_64-appimage"
    if lower.endswith("-setup.exe.sig"):
        if "aarch64" in lower or "arm64" in lower:
            return None
        return "windows-x86_64-nsis"
    if include_macos and lower.endswith(".app.tar.gz.sig"):
        if "aarch64" in lower or "arm64" in lower:
            return "darwin-aarch64-app"
        if "x86_64" in lower or "x64" in lower:
            return "darwin-x86_64-app"
        raise ValueError(f"cannot determine macOS arch for updater artifact {sig_name!r}")
    return None


def build_tauri_updater_manifest(
    version: str,
    tag: str,
    assets_dir: Path,
    *,
    pub_date: str | None = None,
    include_macos: bool = False,
    required_platforms: tuple[str, ...] = (),
) -> dict[str, object] | None:
    clean_version = validate_version_tag(version, tag)
    if not assets_dir.is_dir():
        raise ValueError(f"updater assets directory does not exist: {assets_dir}")

    platforms: dict[str, dict[str, str]] = {}
    for sig_path in sorted(assets_dir.iterdir()):
        if not sig_path.is_file() or not sig_path.name.endswith(".sig"):
            continue
        platform = infer_updater_platform(sig_path.name, include_macos=include_macos)
        if platform is None:
            continue
        asset_name = sig_path.name[:-4]
        asset_path = assets_dir / asset_name
        if not asset_path.is_file():
            raise ValueError(f"missing updater asset {asset_name!r} for signature {sig_path.name!r}")
        signature = sig_path.read_text(encoding="utf-8").strip()
        if not signature:
            raise ValueError(f"empty updater signature file {sig_path.name!r}")
        if platform in platforms:
            raise ValueError(f"duplicate updater artifact for platform {platform!r}")
        platforms[platform] = {
            "signature": signature,
            "url": f"{REPO_URL}/releases/download/{tag}/{quote(asset_name, safe='-._~')}",
        }

    expected_platforms = (
        required_platforms
        if required_platforms
        else (DEFAULT_UPDATER_PLATFORMS if platforms and not include_macos else ())
    )
    missing_platforms = [p for p in expected_platforms if p not in platforms]
    if missing_platforms:
        raise ValueError(
            "missing signed updater artifacts for required platforms: "
            + ", ".join(missing_platforms)
        )

    if not platforms:
        return None

    resolved_pub_date = pub_date or datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    return {
        "version": clean_version,
        "notes": f"See GitHub Release notes for {tag}",
        "pub_date": resolved_pub_date,
        "platforms": platforms,
    }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--version", help="Release version (e.g. 1.1.0)")
    parser.add_argument("--tag", help="Release git tag (e.g. v1.1.0)")
    parser.add_argument("--checksums", type=Path, help="Path to SHA256SUMS.txt")
    parser.add_argument("--manifest-out", type=Path, help="Output path for release-manifest.json")
    parser.add_argument("--assets-dir", type=Path, help="Directory holding downloaded release assets and .sig files")
    parser.add_argument("--updater-manifest-out", type=Path, help="Output path for Tauri updater latest.json")
    parser.add_argument("--pub-date", help="Optional RFC 3339 pub_date override for latest.json")
    parser.add_argument(
        "--require-updater-platforms",
        help="Comma-separated required updater platforms for latest.json (e.g. linux-x86_64-appimage,windows-x86_64-nsis)",
    )
    parser.add_argument(
        "--emit-updater-config-out",
        type=Path,
        help="Output path for generated Tauri JSON overlay enabling createUpdaterArtifacts + pubkey",
    )
    parser.add_argument(
        "--updater-pubkey-env",
        default="PACE_UPDATER_PUBKEY",
        help="Environment variable containing the base64 Tauri updater public key",
    )
    parser.add_argument("--tap-out-dir", type=Path, help="Directory for Formula/pace.rb and Casks/pace.rb")
    args = parser.parse_args()

    if args.emit_updater_config_out is not None:
        raw_pubkey = os.environ.get(args.updater_pubkey_env, "")
        overlay = build_tauri_updater_config_overlay(raw_pubkey)
        args.emit_updater_config_out.parent.mkdir(parents=True, exist_ok=True)
        args.emit_updater_config_out.write_text(json.dumps(overlay, indent=2) + "\n", encoding="utf-8")

    needs_release_inputs = any(
        out is not None
        for out in (args.manifest_out, args.updater_manifest_out, args.tap_out_dir)
    )
    if not needs_release_inputs:
        return

    if not args.version or not args.tag or args.checksums is None:
        parser.error("--version, --tag, and --checksums are required when rendering manifests or taps")

    if args.updater_manifest_out is not None and args.assets_dir is None:
        parser.error("--updater-manifest-out requires --assets-dir")

    checksums = parse_checksums(args.checksums)

    if args.manifest_out is not None:
        manifest = build_release_manifest(args.version, args.tag, checksums)
        args.manifest_out.parent.mkdir(parents=True, exist_ok=True)
        args.manifest_out.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")

    if args.updater_manifest_out is not None:
        required_platforms = tuple(
            p.strip()
            for p in (args.require_updater_platforms or "").split(",")
            if p.strip()
        )
        updater_manifest = build_tauri_updater_manifest(
            args.version,
            args.tag,
            args.assets_dir,
            pub_date=args.pub_date,
            required_platforms=required_platforms,
        )
        if updater_manifest is not None:
            args.updater_manifest_out.parent.mkdir(parents=True, exist_ok=True)
            args.updater_manifest_out.write_text(json.dumps(updater_manifest, indent=2) + "\n", encoding="utf-8")

    if args.tap_out_dir is not None:
        formula_path = args.tap_out_dir / "Formula" / "pace.rb"
        cask_path = args.tap_out_dir / "Casks" / "pace.rb"
        formula_path.parent.mkdir(parents=True, exist_ok=True)
        cask_path.parent.mkdir(parents=True, exist_ok=True)
        formula_path.write_text(render_formula_ruby(args.version, args.tag, checksums), encoding="utf-8")
        cask_path.write_text(render_cask_ruby(args.version, args.tag, checksums), encoding="utf-8")


if __name__ == "__main__":
    main()
