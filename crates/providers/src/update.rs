use crate::fs_adapter::{RealFileSystem, SystemClock};
use pace_core::{Clock, FileSystem};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use tempfile::NamedTempFile;
use ts_rs::TS;

/// Canonical GitHub Releases landing page URL for `pace`.
pub const REPO_RELEASES_URL: &str = "https://github.com/mattpjohnston/pace/releases";

/// Static GitHub Releases manifest URL carrying zero GitHub REST API rate limits.
pub const RELEASE_MANIFEST_LATEST_URL: &str =
    "https://github.com/mattpjohnston/pace/releases/latest/download/release-manifest.json";

/// Default 24-hour TTL between passive background update checks.
pub const UPDATE_CHECK_TTL_SECS: u64 = 86_400;

/// Retry backoff TTL (30 minutes) cached after transient network or 404 errors.
pub const UPDATE_ERROR_BACKOFF_SECS: u64 = 1_800;

const MAX_MANIFEST_BYTES: u64 = 256 * 1024;
const MAX_ARCHIVE_BYTES: u64 = 64 * 1024 * 1024;

/// Detected Linux system package manager owning `/usr/bin/pace*`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinuxPkgManager {
    Rpm,
    Deb,
    Unknown,
}

/// Authoritative install channel owning binary upgrades for the current process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InstallChannel {
    StandaloneCli,
    CargoInstall,
    HomebrewFormula,
    MacOsAppBundle { homebrew_cask: bool },
    LinuxSystemPackage { manager: LinuxPkgManager },
    LinuxAppImage,
    WindowsDesktopBundle { msi: bool },
}

impl InstallChannel {
    /// Human-readable install source label for CLI messages.
    #[must_use]
    pub const fn display_name(&self) -> &'static str {
        match self {
            Self::StandaloneCli => "standalone CLI",
            Self::CargoInstall => "Cargo install",
            Self::HomebrewFormula => "Homebrew formula",
            Self::MacOsAppBundle {
                homebrew_cask: true,
            } => "Homebrew Cask",
            Self::MacOsAppBundle {
                homebrew_cask: false,
            } => "macOS app bundle",
            Self::LinuxSystemPackage {
                manager: LinuxPkgManager::Rpm,
            } => "RPM package",
            Self::LinuxSystemPackage {
                manager: LinuxPkgManager::Deb,
            } => "Debian package",
            Self::LinuxSystemPackage {
                manager: LinuxPkgManager::Unknown,
            } => "Linux package",
            Self::LinuxAppImage => "Linux AppImage",
            Self::WindowsDesktopBundle { msi: true } => "Windows MSI bundle",
            Self::WindowsDesktopBundle { msi: false } => "Windows NSIS bundle",
        }
    }

    /// Returns `true` when [`upgrade_guidance`] embeds the release URL for this channel.
    #[must_use]
    pub const fn guidance_uses_release_url(&self) -> bool {
        !matches!(
            self,
            Self::StandaloneCli
                | Self::CargoInstall
                | Self::HomebrewFormula
                | Self::MacOsAppBundle {
                    homebrew_cask: true
                }
        )
    }
}

/// Strict `MAJOR.MINOR.PATCH` semantic version used for release comparisons.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

/// Single asset entry in `release-manifest.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseAsset {
    pub name: String,
    pub sha256: String,
    #[serde(default)]
    pub target: Option<String>,
}

/// Static release manifest attached to GitHub Releases (`release-manifest.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseManifest {
    pub schema_version: u32,
    pub version: String,
    pub tag: String,
    pub release_url: String,
    pub assets: Vec<ReleaseAsset>,
}

/// Locally cached update metadata stored in `<cache_dir>/pace/update-check.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateCheckCache {
    pub checked_at_unix_secs: u64,
    #[serde(default)]
    pub latest_version: Option<String>,
    #[serde(default)]
    pub release_url: Option<String>,
}

/// Separate failure backoff timestamp stored alongside `update-check.json` so failed checks
/// never read-modify-write or overwrite a valid release cache written by another process.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct UpdateBackoffCache {
    failed_at_unix_secs: u64,
}

/// Non-intrusive update availability status surfaced in Layer 2 UI, tray menu, and `pace doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct UpdateNotice {
    pub current_version: String,
    pub latest_version: String,
    pub release_url: String,
    pub channel_hint: String,
    pub restart_required: bool,
    #[serde(default)]
    pub in_app_update_ready: bool,
}

/// Pure input snapshot governing whether desktop in-app updates may run.
#[derive(Debug, Clone)]
pub struct InAppUpdaterPolicyInput<'a> {
    pub channel: &'a InstallChannel,
    pub exe_path: &'a Path,
    pub writable_target: bool,
    pub pubkey_configured: bool,
    pub macos_signed_updater_enabled: bool,
}

/// Outcome classification for a cached/remote release check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateCheckStatus {
    /// A live lookup or valid cache hit completed.
    Checked,
    /// Update checks are disabled via `PACE_NO_UPDATE_CHECK`.
    Disabled,
    /// Lookup failed (offline, HTTP/timeout error, or invalid manifest).
    Failed,
}

/// Result of a cached update check including its lookup outcome status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateCheckOutcome {
    pub notice: Option<UpdateNotice>,
    pub status: UpdateCheckStatus,
}

impl UpdateCheckOutcome {
    /// Returns `true` when the check completed or was intentionally disabled (no error backoff).
    #[must_use]
    pub const fn checked_ok(&self) -> bool {
        matches!(
            self.status,
            UpdateCheckStatus::Checked | UpdateCheckStatus::Disabled
        )
    }
}

/// Pure input snapshot passed to [`classify_install_channel`].
#[derive(Debug, Clone)]
pub struct InstallProbeInput<'a> {
    pub exe_path: &'a Path,
    pub canonical_exe: &'a Path,
    pub target_os: &'a str,
    pub appimage_env: bool,
    pub appdir_env: Option<&'a Path>,
    pub cargo_home: Option<&'a Path>,
    pub sibling_desktop_exists: bool,
    pub caskroom_exists: bool,
    pub linux_pkg_manager: LinuxPkgManager,
}

fn parse_canonical_u64(part: &str) -> Option<u64> {
    if part.is_empty()
        || !part.bytes().all(|b| b.is_ascii_digit())
        || (part.len() > 1 && part.starts_with('0'))
    {
        return None;
    }
    part.parse::<u64>().ok()
}

fn is_canonical_semver(raw: &str) -> bool {
    parse_semver(raw).is_some_and(|sv| raw == format!("{}.{}.{}", sv.major, sv.minor, sv.patch))
}

/// Parses a `MAJOR.MINOR.PATCH` version string with an optional leading `v`.
#[must_use]
pub fn parse_semver(raw: &str) -> Option<SemVer> {
    let trimmed = raw.trim();
    let stripped = trimmed.strip_prefix(['v', 'V']).unwrap_or(trimmed);
    let mut parts = stripped.split('.');
    let major = parse_canonical_u64(parts.next()?)?;
    let minor = parse_canonical_u64(parts.next()?)?;
    let patch = parse_canonical_u64(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some(SemVer {
        major,
        minor,
        patch,
    })
}

/// Returns `true` when both versions parse cleanly and `latest > current`.
#[must_use]
pub fn is_newer_version(current: &str, latest: &str) -> bool {
    match (parse_semver(current), parse_semver(latest)) {
        (Some(cur), Some(lat)) => lat > cur,
        _ => false,
    }
}

fn normalized_lower(path: &Path) -> String {
    let raw = path
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    if let Some(unc) = raw.strip_prefix("//?/unc/") {
        return format!("//{unc}");
    }
    if let Some(stripped) = raw.strip_prefix("//?/") {
        return stripped.to_owned();
    }
    raw
}

fn normalized_dir_prefix(dir: &Path) -> Option<String> {
    let mut norm = normalized_lower(dir);
    if norm.trim_matches('/').is_empty() {
        return None;
    }
    if !norm.ends_with('/') {
        norm.push('/');
    }
    Some(norm)
}

fn path_in_prefix(exe_norm: &str, canon_norm: &str, prefix: &str) -> bool {
    let dir_exact = prefix.trim_end_matches('/');
    exe_norm == dir_exact
        || canon_norm == dir_exact
        || exe_norm.starts_with(prefix)
        || canon_norm.starts_with(prefix)
}

/// Classifies the authoritative update owner for the current binary from boundary inputs.
#[must_use]
pub fn classify_install_channel(input: &InstallProbeInput<'_>) -> InstallChannel {
    let exe_norm = normalized_lower(input.exe_path);
    let canon_norm = normalized_lower(input.canonical_exe);

    if input.target_os == "linux" && input.appimage_env {
        let in_appdir = input
            .appdir_env
            .and_then(normalized_dir_prefix)
            .is_some_and(|prefix| path_in_prefix(&exe_norm, &canon_norm, &prefix));
        let in_mount =
            exe_norm.starts_with("/tmp/.mount_") || canon_norm.starts_with("/tmp/.mount_");
        if in_appdir || in_mount {
            return InstallChannel::LinuxAppImage;
        }
    }

    let in_custom_cargo_bin = input
        .cargo_home
        .and_then(|home| normalized_dir_prefix(&home.join("bin")))
        .is_some_and(|prefix| path_in_prefix(&exe_norm, &canon_norm, &prefix));
    if exe_norm.contains("/.cargo/bin/")
        || canon_norm.contains("/.cargo/bin/")
        || in_custom_cargo_bin
    {
        return InstallChannel::CargoInstall;
    }

    if exe_norm.contains("/cellar/pace/")
        || canon_norm.contains("/cellar/pace/")
        || exe_norm.contains("/.linuxbrew/")
        || canon_norm.contains("/.linuxbrew/")
    {
        return InstallChannel::HomebrewFormula;
    }

    if input.target_os == "macos"
        && (canon_norm.contains(".app/contents/macos/") || input.sibling_desktop_exists)
    {
        return InstallChannel::MacOsAppBundle {
            homebrew_cask: input.caskroom_exists,
        };
    }

    if input.target_os == "windows" && input.sibling_desktop_exists {
        let in_program_files = canon_norm.contains("/program files/")
            || canon_norm.contains("/program files (x86)/")
            || exe_norm.contains("/program files/")
            || exe_norm.contains("/program files (x86)/");
        return InstallChannel::WindowsDesktopBundle {
            msi: in_program_files,
        };
    }

    if input.target_os == "linux"
        && (canon_norm.starts_with("/usr/bin/")
            || canon_norm.starts_with("/usr/lib/")
            || canon_norm.starts_with("/opt/"))
    {
        return InstallChannel::LinuxSystemPackage {
            manager: input.linux_pkg_manager,
        };
    }

    InstallChannel::StandaloneCli
}

/// Returns `true` when `path` appears to run under macOS Gatekeeper App Translocation.
#[must_use]
pub fn is_macos_app_translocated(path: &Path) -> bool {
    normalized_lower(path).contains("/apptranslocation/")
}

const fn base64_sextet(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn decode_standard_base64(input: &str) -> Option<Vec<u8>> {
    let bytes = input.as_bytes();
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return None;
    }
    let total_chunks = bytes.len() / 4;
    let mut out = Vec::with_capacity(total_chunks * 3);
    for (idx, &[c0, c1, c2, c3]) in bytes.as_chunks::<4>().0.iter().enumerate() {
        let is_last = idx + 1 == total_chunks;
        let v0 = base64_sextet(c0)?;
        let v1 = base64_sextet(c1)?;
        match (c2, c3) {
            (b'=', b'=') if is_last && v1.trailing_zeros() >= 4 => {
                out.push((v0 << 2) | (v1 >> 4));
            }
            (c2_byte, b'=') if is_last => {
                let v2 = base64_sextet(c2_byte)?;
                if v2.trailing_zeros() < 2 {
                    return None;
                }
                out.push((v0 << 2) | (v1 >> 4));
                out.push((v1 << 4) | (v2 >> 2));
            }
            (c2_byte, c3_byte) => {
                let v2 = base64_sextet(c2_byte)?;
                let v3 = base64_sextet(c3_byte)?;
                out.push((v0 << 2) | (v1 >> 4));
                out.push((v1 << 4) | (v2 >> 2));
                out.push((v2 << 6) | v3);
            }
        }
    }
    Some(out)
}

/// Returns `true` when a valid Tauri base64-encoded Minisign public key box is configured.
#[must_use]
pub fn has_configured_updater_pubkey(pubkey: &str) -> bool {
    let trimmed = pubkey.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(char::is_whitespace)
        || trimmed.starts_with("REPLACE_")
    {
        return false;
    }
    let Some(decoded_bytes) = decode_standard_base64(trimmed) else {
        return false;
    };
    let Ok(decoded) = std::str::from_utf8(&decoded_bytes) else {
        return false;
    };
    let mut lines = decoded.lines();
    let Some(comment) = lines.next() else {
        return false;
    };
    let Some(key_line) = lines.next() else {
        return false;
    };
    if !comment.starts_with("untrusted comment: ") {
        return false;
    }
    if lines.any(|extra| !extra.trim().is_empty()) {
        return false;
    }
    decode_standard_base64(key_line.trim())
        .is_some_and(|raw| raw.len() == 42 && raw.starts_with(b"Ed"))
}

/// Returns `true` strictly when the active install owns itself in-app and has valid signing config.
#[must_use]
pub fn can_self_update_in_app(input: &InAppUpdaterPolicyInput<'_>) -> bool {
    if !input.pubkey_configured || !input.writable_target {
        return false;
    }
    match input.channel {
        InstallChannel::WindowsDesktopBundle { msi: false } | InstallChannel::LinuxAppImage => true,
        InstallChannel::MacOsAppBundle {
            homebrew_cask: false,
        } => input.macos_signed_updater_enabled && !is_macos_app_translocated(input.exe_path),
        InstallChannel::StandaloneCli
        | InstallChannel::CargoInstall
        | InstallChannel::HomebrewFormula
        | InstallChannel::MacOsAppBundle {
            homebrew_cask: true,
        }
        | InstallChannel::LinuxSystemPackage { .. }
        | InstallChannel::WindowsDesktopBundle { msi: true } => false,
    }
}

/// Probes whether explicit channel target paths are user-writable for in-app updates.
#[must_use]
pub fn is_path_in_app_target_writable(
    channel: &InstallChannel,
    exe_path: Option<&Path>,
    appimage_path: Option<&Path>,
) -> bool {
    match channel {
        InstallChannel::LinuxAppImage => appimage_path.is_some_and(|path| {
            path.is_file()
                && path
                    .parent()
                    .is_some_and(|dir| NamedTempFile::new_in(dir).is_ok())
        }),
        InstallChannel::WindowsDesktopBundle { msi: false }
        | InstallChannel::MacOsAppBundle {
            homebrew_cask: false,
        } => exe_path.is_some_and(|path| {
            path.parent()
                .is_some_and(|dir| NamedTempFile::new_in(dir).is_ok())
        }),
        InstallChannel::StandaloneCli
        | InstallChannel::CargoInstall
        | InstallChannel::HomebrewFormula
        | InstallChannel::MacOsAppBundle {
            homebrew_cask: true,
        }
        | InstallChannel::LinuxSystemPackage { .. }
        | InstallChannel::WindowsDesktopBundle { msi: true } => false,
    }
}

/// Probes whether the current channel's target binary location is user-writable for in-app updates.
#[must_use]
pub fn is_current_in_app_target_writable(channel: &InstallChannel) -> bool {
    let exe_path = std::env::current_exe().ok();
    let appimage_path = std::env::var_os("APPIMAGE").map(PathBuf::from);
    is_path_in_app_target_writable(channel, exe_path.as_deref(), appimage_path.as_deref())
}

/// Returns human-readable upgrade instructions for the detected [`InstallChannel`].
#[must_use]
pub fn upgrade_guidance(channel: &InstallChannel, release_url: &str) -> String {
    match channel {
        InstallChannel::StandaloneCli => "Run `pace update`".to_owned(),
        InstallChannel::CargoInstall => {
            "Run `cargo install --git https://github.com/mattpjohnston/pace pace-cli --locked --force`"
                .to_owned()
        }
        InstallChannel::HomebrewFormula => "Run `brew upgrade pace`".to_owned(),
        InstallChannel::MacOsAppBundle {
            homebrew_cask: true,
        } => "Run `brew upgrade --cask pace`".to_owned(),
        InstallChannel::MacOsAppBundle {
            homebrew_cask: false,
        } => format!("Download the latest .dmg from {release_url}"),
        InstallChannel::LinuxSystemPackage {
            manager: LinuxPkgManager::Rpm,
        } => format!("Download the latest .rpm from {release_url} and run `sudo dnf install`"),
        InstallChannel::LinuxSystemPackage {
            manager: LinuxPkgManager::Deb,
        } => format!("Download the latest .deb from {release_url} and run `sudo apt install`"),
        InstallChannel::LinuxSystemPackage {
            manager: LinuxPkgManager::Unknown,
        } => format!("Download the latest Linux package from {release_url}"),
        InstallChannel::LinuxAppImage => {
            format!("Download the latest .AppImage from {release_url}")
        }
        InstallChannel::WindowsDesktopBundle { msi: true } => {
            format!("Download the latest .msi from {release_url}")
        }
        InstallChannel::WindowsDesktopBundle { msi: false } => {
            format!("Download the latest NSIS installer from {release_url}")
        }
    }
}

/// Computes the lowercase 64-character hex SHA-256 digest of `bytes`.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// Verifies `bytes` against an expected lowercase/uppercase 64-char SHA-256 hex digest.
///
/// # Errors
///
/// Returns an error if `expected_hex` is malformed or the computed digest does not match.
pub fn verify_sha256_hex(bytes: &[u8], expected_hex: &str) -> Result<(), String> {
    let trimmed = expected_hex.trim();
    if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("invalid expected SHA-256 digest: `{trimmed}`"));
    }
    let actual = sha256_hex(bytes);
    if !actual.eq_ignore_ascii_case(trimmed) {
        return Err(format!(
            "SHA-256 mismatch (expected {trimmed}, got {actual})"
        ));
    }
    Ok(())
}

/// Returns `true` if a Linux `/proc/self/exe` symlink target indicates replacement on disk.
#[must_use]
pub fn linux_exe_is_deleted(proc_exe_target: Option<&Path>) -> bool {
    proc_exe_target.is_some_and(|p| p.to_string_lossy().ends_with(" (deleted)"))
}

/// Returns `true` when an environment variable value represents an enabled boolean toggle.
#[must_use]
pub fn is_truthy_env(val: Option<&str>) -> bool {
    val.is_some_and(|raw| {
        matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Selects the matching standalone CLI archive asset from a [`ReleaseManifest`].
#[must_use]
pub fn target_cli_asset<'a>(
    manifest: &'a ReleaseManifest,
    target_triple: &str,
) -> Option<&'a ReleaseAsset> {
    manifest.assets.iter().find(|asset| {
        let lower = asset.name.to_ascii_lowercase();
        asset.target.as_deref() == Some(target_triple)
            || (asset.name.contains(target_triple)
                && (lower.ends_with(".tar.gz")
                    || Path::new(&asset.name)
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))))
    })
}

/// Maps host OS/arch constants to the Rust target triple used in GitHub Release asset filenames.
#[must_use]
pub fn current_cli_target_triple(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("linux", "x86_64") => Some("x86_64-unknown-linux-gnu"),
        ("macos", "aarch64") => Some("aarch64-apple-darwin"),
        ("macos", "x86_64") => Some("x86_64-apple-darwin"),
        ("windows", "x86_64") => Some("x86_64-pc-windows-msvc"),
        _ => None,
    }
}

/// Normalizes a release tag or version string (`1.2.0` / `v1.2.0` / `V1.2.0`) to `vX.Y.Z`.
///
/// # Errors
///
/// Returns an error if the input is not a strict three-part numeric version.
pub fn normalize_release_tag(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    let Some(sv) = parse_semver(trimmed) else {
        return Err(format!(
            "invalid release version `{trimmed}` (expected X.Y.Z or vX.Y.Z)"
        ));
    };
    Ok(format!("v{}.{}.{}", sv.major, sv.minor, sv.patch))
}

/// Validates that a URL points strictly to this repository's GitHub Releases page or a canonical `vX.Y.Z` tag.
#[must_use]
pub fn is_allowed_release_url(url: &str) -> bool {
    if url == REPO_RELEASES_URL {
        return true;
    }
    let Some(tag) = url.strip_prefix("https://github.com/mattpjohnston/pace/releases/tag/") else {
        return false;
    };
    if !tag.starts_with('v') {
        return false;
    }
    parse_semver(tag).is_some_and(|sv| tag == format!("v{}.{}.{}", sv.major, sv.minor, sv.patch))
}

/// Rejects empty, traversal, path-separator, or shell-unsafe filenames in release manifests.
///
/// # Errors
///
/// Returns an error if `name` contains disallowed characters or path segments.
pub fn validate_safe_asset_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name == "."
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(format!(
            "unsafe archive filename in release manifest: `{name}`"
        ));
    }
    Ok(())
}

/// Validates untrusted `release-manifest.json` fields before use or caching.
///
/// # Errors
///
/// Returns an error if the schema version, semver/tag pair, release URL, or any asset entry is invalid.
pub fn validate_release_manifest(manifest: &ReleaseManifest) -> Result<(), String> {
    if manifest.schema_version != 1 {
        return Err(format!(
            "unsupported release-manifest schema_version: {}",
            manifest.schema_version
        ));
    }
    let Some(sv) = parse_semver(&manifest.version) else {
        return Err(format!(
            "invalid version `{}` in release-manifest.json",
            manifest.version
        ));
    };
    let canonical_version = format!("{}.{}.{}", sv.major, sv.minor, sv.patch);
    if manifest.version != canonical_version {
        return Err(format!(
            "non-canonical version `{}` in release-manifest.json (expected `{canonical_version}`)",
            manifest.version
        ));
    }
    let expected_tag = format!("v{canonical_version}");
    if manifest.tag != expected_tag {
        return Err(format!(
            "release-manifest tag `{}` does not match version `{}`",
            manifest.tag, manifest.version
        ));
    }
    if !is_allowed_release_url(&manifest.release_url) {
        return Err(format!(
            "disallowed release_url `{}` in release-manifest.json",
            manifest.release_url
        ));
    }
    for asset in &manifest.assets {
        validate_safe_asset_name(&asset.name)?;
        if asset.sha256.len() != 64 || !asset.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!(
                "invalid asset SHA-256 digest for `{}` in release-manifest.json",
                asset.name
            ));
        }
    }
    Ok(())
}

/// Resolves the `release-manifest.json` URL for latest or a validated pinned version/tag.
///
/// # Errors
///
/// Returns an error if `version_override` is non-empty and not a valid `X.Y.Z` / `vX.Y.Z` version.
pub fn manifest_url_for_version(version_override: Option<&str>) -> Result<String, String> {
    let Some(raw) = version_override.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(RELEASE_MANIFEST_LATEST_URL.to_owned());
    };
    let tag = normalize_release_tag(raw)?;
    Ok(format!(
        "https://github.com/mattpjohnston/pace/releases/download/{tag}/release-manifest.json"
    ))
}

/// Returns `true` when `PACE_NO_UPDATE_CHECK` disables update checks.
#[must_use]
pub fn is_update_check_disabled() -> bool {
    is_truthy_env(std::env::var("PACE_NO_UPDATE_CHECK").ok().as_deref())
}

fn detect_linux_pkg_manager() -> LinuxPkgManager {
    let has_rpm = Path::new("/usr/bin/rpm").exists() || Path::new("/bin/rpm").exists();
    let has_dpkg = Path::new("/usr/bin/dpkg").exists() || Path::new("/bin/dpkg").exists();
    match (has_rpm, has_dpkg) {
        (true, false) => LinuxPkgManager::Rpm,
        (false, true) => LinuxPkgManager::Deb,
        (true, true) => {
            if Path::new("/etc/fedora-release").exists()
                || Path::new("/etc/redhat-release").exists()
            {
                LinuxPkgManager::Rpm
            } else {
                LinuxPkgManager::Deb
            }
        }
        (false, false) => LinuxPkgManager::Unknown,
    }
}

/// Detects the active [`InstallChannel`] for the running process.
#[must_use]
pub fn detect_current_install_channel() -> InstallChannel {
    let Ok(exe) = std::env::current_exe() else {
        return InstallChannel::StandaloneCli;
    };
    let canonical = fs::canonicalize(&exe).unwrap_or_else(|_| exe.clone());
    let sibling_name = if std::env::consts::OS == "windows" {
        "pace-desktop.exe"
    } else {
        "pace-desktop"
    };
    let sibling_desktop_exists = exe
        .parent()
        .is_some_and(|dir| dir.join(sibling_name).is_file())
        || canonical
            .parent()
            .is_some_and(|dir| dir.join(sibling_name).is_file());
    let appimage_env = std::env::var_os("APPIMAGE").is_some_and(|v| !v.is_empty());
    let appdir_env = std::env::var_os("APPDIR")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty());
    let cargo_home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty());
    let caskroom_exists = std::env::consts::OS == "macos"
        && (Path::new("/opt/homebrew/Caskroom/pace").exists()
            || Path::new("/usr/local/Caskroom/pace").exists());

    classify_install_channel(&InstallProbeInput {
        exe_path: &exe,
        canonical_exe: &canonical,
        target_os: std::env::consts::OS,
        appimage_env,
        appdir_env: appdir_env.as_deref(),
        cargo_home: cargo_home.as_deref(),
        sibling_desktop_exists,
        caskroom_exists,
        linux_pkg_manager: detect_linux_pkg_manager(),
    })
}

/// Checks `/proc/self/exe` on Linux for post-upgrade deletion (` (deleted)`).
#[must_use]
pub fn current_linux_exe_deleted() -> bool {
    if cfg!(target_os = "linux") {
        let link = fs::read_link("/proc/self/exe").ok();
        return linux_exe_is_deleted(link.as_deref());
    }
    false
}

fn fetch_https_bytes_capped(
    url: &str,
    timeout_secs: u64,
    max_bytes: u64,
) -> Result<Vec<u8>, String> {
    if !url.starts_with("https://") {
        return Err(format!("refusing non-HTTPS update URL: {url}"));
    }
    let connect_timeout = timeout_secs.clamp(1, 5).to_string();
    let max_time = timeout_secs.max(1).to_string();
    let max_filesize = max_bytes.to_string();

    let mut cmd = Command::new("curl");
    cmd.args([
        "--proto",
        "=https",
        "--tlsv1.2",
        "--globoff",
        "-fsSL",
        "--connect-timeout",
        &connect_timeout,
        "--max-time",
        &max_time,
        "--max-filesize",
        &max_filesize,
        "--",
        url,
    ]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let output = cmd
        .output()
        .map_err(|err| format!("failed to run curl: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        return Err(if detail.is_empty() {
            format!("curl exited with {}", output.status)
        } else {
            detail.to_owned()
        });
    }
    if u64::try_from(output.stdout.len()).unwrap_or(u64::MAX) > max_bytes {
        return Err(format!(
            "remote payload exceeded {max_bytes}-byte size cap for {url}"
        ));
    }
    Ok(output.stdout)
}

/// Downloads bytes from an `https://` URL using the OS `curl` binary with size caps.
///
/// # Errors
///
/// Returns an error for non-HTTPS URLs, oversized payloads, or failed `curl` invocations.
pub fn fetch_https_bytes(url: &str, timeout_secs: u64) -> Result<Vec<u8>, String> {
    fetch_https_bytes_capped(url, timeout_secs, MAX_ARCHIVE_BYTES)
}

/// Verifies that a fetched manifest matches any requested `version_override` tag.
///
/// # Errors
///
/// Returns an error if `version_override` is invalid or `manifest.tag` differs from the requested tag.
pub fn validate_pinned_manifest_tag(
    manifest: &ReleaseManifest,
    version_override: Option<&str>,
) -> Result<(), String> {
    let Some(raw) = version_override.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    let expected = normalize_release_tag(raw)?;
    if manifest.tag != expected {
        return Err(format!(
            "requested tag `{expected}` does not match manifest tag `{}`",
            manifest.tag
        ));
    }
    Ok(())
}

/// Fetches, parses, and validates `release-manifest.json` for latest or a pinned version tag.
///
/// # Errors
///
/// Returns an error if the version override is invalid, HTTP fails, JSON is malformed,
/// or manifest fields fail validation.
pub fn fetch_release_manifest(
    version_override: Option<&str>,
    timeout_secs: u64,
) -> Result<ReleaseManifest, String> {
    let url = manifest_url_for_version(version_override)?;
    let bytes = fetch_https_bytes_capped(&url, timeout_secs, MAX_MANIFEST_BYTES)?;
    let manifest: ReleaseManifest = serde_json::from_slice(&bytes)
        .map_err(|err| format!("invalid release-manifest.json payload: {err}"))?;
    validate_release_manifest(&manifest)?;
    validate_pinned_manifest_tag(&manifest, version_override)?;
    Ok(manifest)
}

fn update_cache_path() -> Option<PathBuf> {
    RealFileSystem::from_env()
        .cache_dir()
        .map(|root| PathBuf::from(root).join("pace/update-check.json"))
}

fn write_update_cache(path: &Path, entry: &UpdateCheckCache) {
    let Some(parent) = path.parent() else {
        return;
    };
    if fs::create_dir_all(parent).is_err() {
        return;
    }
    let Ok(encoded) = serde_json::to_string(entry) else {
        return;
    };
    let Ok(mut tmp) = NamedTempFile::new_in(parent) else {
        return;
    };
    if tmp.write_all(encoded.as_bytes()).is_ok() {
        let _ = tmp.persist(path);
    }
}

fn make_update_notice(
    current_version: &str,
    latest_version: &str,
    release_url: &str,
    channel: &InstallChannel,
) -> Option<UpdateNotice> {
    if !is_newer_version(current_version, latest_version) {
        return None;
    }
    Some(UpdateNotice {
        current_version: current_version.to_owned(),
        latest_version: latest_version.to_owned(),
        release_url: release_url.to_owned(),
        channel_hint: upgrade_guidance(channel, release_url),
        restart_required: false,
        in_app_update_ready: false,
    })
}

static UPDATE_CACHE_LOCK: Mutex<()> = Mutex::new(());

fn read_update_cache(path: &Path) -> Option<UpdateCheckCache> {
    fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<UpdateCheckCache>(&raw).ok())
}

fn cache_has_valid_release(entry: &UpdateCheckCache, now_unix_secs: u64) -> Option<(&str, &str)> {
    if entry.checked_at_unix_secs > now_unix_secs {
        return None;
    }
    match (&entry.latest_version, &entry.release_url) {
        (Some(ver), Some(url)) if is_canonical_semver(ver) && is_allowed_release_url(url) => {
            Some((ver.as_str(), url.as_str()))
        }
        _ => None,
    }
}

fn backoff_cache_path(cache_path: &Path) -> PathBuf {
    cache_path.with_file_name("update-check-backoff.json")
}

fn read_backoff_ts(cache_path: &Path) -> Option<u64> {
    fs::read_to_string(backoff_cache_path(cache_path))
        .ok()
        .and_then(|raw| serde_json::from_str::<UpdateBackoffCache>(&raw).ok())
        .map(|entry| entry.failed_at_unix_secs)
}

fn write_backoff_ts(cache_path: &Path, failed_at_unix_secs: u64) {
    let path = backoff_cache_path(cache_path);
    let Some(parent) = path.parent() else {
        return;
    };
    if fs::create_dir_all(parent).is_err() {
        return;
    }
    let Ok(encoded) = serde_json::to_string(&UpdateBackoffCache {
        failed_at_unix_secs,
    }) else {
        return;
    };
    let Ok(mut tmp) = NamedTempFile::new_in(parent) else {
        return;
    };
    if tmp.write_all(encoded.as_bytes()).is_ok() {
        let _ = tmp.persist(&path);
    }
}

fn check_latest_release_cached_with<F>(
    current_version: &str,
    max_age_secs: u64,
    now_unix_secs: u64,
    disabled: bool,
    cache_path: Option<&Path>,
    channel: &InstallChannel,
    fetcher: F,
) -> UpdateCheckOutcome
where
    F: FnOnce() -> Result<ReleaseManifest, String>,
{
    if disabled {
        return UpdateCheckOutcome {
            notice: None,
            status: UpdateCheckStatus::Disabled,
        };
    }

    let cached = cache_path.and_then(read_update_cache);
    if let Some(entry) = cached.as_ref()
        && let Some((ver, url)) = cache_has_valid_release(entry, now_unix_secs)
    {
        let age = now_unix_secs - entry.checked_at_unix_secs;
        if age < max_age_secs {
            return UpdateCheckOutcome {
                notice: make_update_notice(current_version, ver, url, channel),
                status: UpdateCheckStatus::Checked,
            };
        }
    }

    let backoff_window = max_age_secs.min(UPDATE_ERROR_BACKOFF_SECS);
    let legacy_failed_at = cached.as_ref().and_then(|entry| {
        (entry.latest_version.is_none() && entry.release_url.is_none())
            .then_some(entry.checked_at_unix_secs)
    });
    let failed_at = cache_path.and_then(read_backoff_ts).or(legacy_failed_at);
    if let Some(ts) = failed_at
        && ts <= now_unix_secs
        && now_unix_secs - ts < backoff_window
    {
        return UpdateCheckOutcome {
            notice: None,
            status: UpdateCheckStatus::Failed,
        };
    }

    let manifest = match fetcher() {
        Ok(manifest) if validate_release_manifest(&manifest).is_ok() => manifest,
        _ => {
            if let Some(path) = cache_path {
                // Record failure backoff in a sibling file so a failed check can never
                // overwrite `update-check.json` written by another process.
                write_backoff_ts(path, now_unix_secs);
            }
            return UpdateCheckOutcome {
                notice: None,
                status: UpdateCheckStatus::Failed,
            };
        }
    };

    if let Some(path) = cache_path {
        write_update_cache(
            path,
            &UpdateCheckCache {
                checked_at_unix_secs: now_unix_secs,
                latest_version: Some(manifest.version.clone()),
                release_url: Some(manifest.release_url.clone()),
            },
        );
        let _ = fs::remove_file(backoff_cache_path(path));
    }

    UpdateCheckOutcome {
        notice: make_update_notice(
            current_version,
            &manifest.version,
            &manifest.release_url,
            channel,
        ),
        status: UpdateCheckStatus::Checked,
    }
}

/// Checks for a newer `pace` release using `<cache_dir>/pace/update-check.json` and reports
/// both any available notice and whether a remote lookup/valid cache succeeded.
#[must_use]
pub fn check_latest_release_cached_status(
    current_version: &str,
    max_age_secs: u64,
    timeout_secs: u64,
) -> UpdateCheckOutcome {
    if is_update_check_disabled() {
        return UpdateCheckOutcome {
            notice: None,
            status: UpdateCheckStatus::Disabled,
        };
    }

    let _cache_guard = UPDATE_CACHE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let now = SystemClock.now_unix_secs();
    let cache_path = update_cache_path();
    let channel = detect_current_install_channel();
    check_latest_release_cached_with(
        current_version,
        max_age_secs,
        now,
        false,
        cache_path.as_deref(),
        &channel,
        || fetch_release_manifest(None, timeout_secs),
    )
}

/// Checks for a newer `pace` release using `<cache_dir>/pace/update-check.json` with a TTL.
///
/// Silently returns `None` when disabled (`PACE_NO_UPDATE_CHECK`), offline, or already current.
#[must_use]
pub fn check_latest_release_cached(
    current_version: &str,
    max_age_secs: u64,
    timeout_secs: u64,
) -> Option<UpdateNotice> {
    check_latest_release_cached_status(current_version, max_age_secs, timeout_secs).notice
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use tempfile::TempDir;

    fn sample_manifest(version: &str) -> ReleaseManifest {
        ReleaseManifest {
            schema_version: 1,
            version: version.to_owned(),
            tag: format!("v{version}"),
            release_url: format!("https://github.com/mattpjohnston/pace/releases/tag/v{version}"),
            assets: vec![
                ReleaseAsset {
                    name: format!("pace-v{version}-x86_64-unknown-linux-gnu.tar.gz"),
                    sha256: "a".repeat(64),
                    target: Some("x86_64-unknown-linux-gnu".to_owned()),
                },
                ReleaseAsset {
                    name: format!("pace_{version}_amd64.rpm"),
                    sha256: "b".repeat(64),
                    target: None,
                },
            ],
        }
    }

    #[test]
    fn semver_parsing_and_comparison_work() {
        assert_eq!(
            parse_semver("v1.2.3"),
            Some(SemVer {
                major: 1,
                minor: 2,
                patch: 3
            })
        );
        assert_eq!(
            parse_semver(" 1.1.0 "),
            Some(SemVer {
                major: 1,
                minor: 1,
                patch: 0
            })
        );
        assert!(parse_semver("1.2").is_none());
        assert!(parse_semver("1.2.3-beta.1").is_none());

        assert!(is_newer_version("1.1.0", "1.2.0"));
        assert!(is_newer_version("1.1.0", "v2.0.0"));
        assert!(!is_newer_version("1.1.0", "1.1.0"));
        assert!(!is_newer_version("1.2.0", "1.1.0"));
    }

    #[test]
    fn classify_install_channel_covers_cli_and_macos_variants() {
        let standalone = classify_install_channel(&InstallProbeInput {
            exe_path: Path::new("/home/u/.local/bin/pace"),
            canonical_exe: Path::new("/home/u/.local/bin/pace"),
            target_os: "linux",
            appimage_env: false,
            appdir_env: None,
            cargo_home: None,
            sibling_desktop_exists: false,
            caskroom_exists: false,
            linux_pkg_manager: LinuxPkgManager::Rpm,
        });
        assert_eq!(standalone, InstallChannel::StandaloneCli);

        let cargo = classify_install_channel(&InstallProbeInput {
            exe_path: Path::new("/home/u/.cargo/bin/pace"),
            canonical_exe: Path::new("/home/u/.cargo/bin/pace"),
            target_os: "linux",
            appimage_env: false,
            appdir_env: None,
            cargo_home: None,
            sibling_desktop_exists: false,
            caskroom_exists: false,
            linux_pkg_manager: LinuxPkgManager::Rpm,
        });
        assert_eq!(cargo, InstallChannel::CargoInstall);

        let brew_formula = classify_install_channel(&InstallProbeInput {
            exe_path: Path::new("/opt/homebrew/bin/pace"),
            canonical_exe: Path::new("/opt/homebrew/Cellar/pace/1.1.0/bin/pace"),
            target_os: "macos",
            appimage_env: false,
            appdir_env: None,
            cargo_home: None,
            sibling_desktop_exists: false,
            caskroom_exists: false,
            linux_pkg_manager: LinuxPkgManager::Unknown,
        });
        assert_eq!(brew_formula, InstallChannel::HomebrewFormula);

        let mac_dmg = classify_install_channel(&InstallProbeInput {
            exe_path: Path::new("/usr/local/bin/pace"),
            canonical_exe: Path::new("/Applications/pace.app/Contents/MacOS/pace"),
            target_os: "macos",
            appimage_env: false,
            appdir_env: None,
            cargo_home: None,
            sibling_desktop_exists: true,
            caskroom_exists: false,
            linux_pkg_manager: LinuxPkgManager::Unknown,
        });
        assert_eq!(
            mac_dmg,
            InstallChannel::MacOsAppBundle {
                homebrew_cask: false
            }
        );

        let mac_cask = classify_install_channel(&InstallProbeInput {
            exe_path: Path::new("/opt/homebrew/bin/pace"),
            canonical_exe: Path::new("/Applications/pace.app/Contents/MacOS/pace"),
            target_os: "macos",
            appimage_env: false,
            appdir_env: None,
            cargo_home: None,
            sibling_desktop_exists: true,
            caskroom_exists: true,
            linux_pkg_manager: LinuxPkgManager::Unknown,
        });
        assert_eq!(
            mac_cask,
            InstallChannel::MacOsAppBundle {
                homebrew_cask: true
            }
        );
    }

    #[test]
    fn classify_install_channel_covers_linux_and_windows_variants() {
        let linux_rpm = classify_install_channel(&InstallProbeInput {
            exe_path: Path::new("/usr/bin/pace"),
            canonical_exe: Path::new("/usr/bin/pace"),
            target_os: "linux",
            appimage_env: false,
            appdir_env: None,
            cargo_home: None,
            sibling_desktop_exists: true,
            caskroom_exists: false,
            linux_pkg_manager: LinuxPkgManager::Rpm,
        });
        assert_eq!(
            linux_rpm,
            InstallChannel::LinuxSystemPackage {
                manager: LinuxPkgManager::Rpm
            }
        );

        let linux_deb = classify_install_channel(&InstallProbeInput {
            exe_path: Path::new("/usr/bin/pace"),
            canonical_exe: Path::new("/usr/bin/pace"),
            target_os: "linux",
            appimage_env: false,
            appdir_env: None,
            cargo_home: None,
            sibling_desktop_exists: true,
            caskroom_exists: false,
            linux_pkg_manager: LinuxPkgManager::Deb,
        });
        assert_eq!(
            linux_deb,
            InstallChannel::LinuxSystemPackage {
                manager: LinuxPkgManager::Deb
            }
        );

        let appimage = classify_install_channel(&InstallProbeInput {
            exe_path: Path::new("/tmp/.mount_pace/usr/bin/pace-desktop"),
            canonical_exe: Path::new("/tmp/.mount_pace/usr/bin/pace-desktop"),
            target_os: "linux",
            appimage_env: true,
            appdir_env: Some(Path::new("/tmp/.mount_pace")),
            cargo_home: None,
            sibling_desktop_exists: true,
            caskroom_exists: false,
            linux_pkg_manager: LinuxPkgManager::Deb,
        });
        assert_eq!(appimage, InstallChannel::LinuxAppImage);

        let win_nsis = classify_install_channel(&InstallProbeInput {
            exe_path: Path::new(r"C:\Users\u\AppData\Local\pace\pace.exe"),
            canonical_exe: Path::new(r"C:\Users\u\AppData\Local\pace\pace.exe"),
            target_os: "windows",
            appimage_env: false,
            appdir_env: None,
            cargo_home: None,
            sibling_desktop_exists: true,
            caskroom_exists: false,
            linux_pkg_manager: LinuxPkgManager::Unknown,
        });
        assert_eq!(
            win_nsis,
            InstallChannel::WindowsDesktopBundle { msi: false }
        );

        let win_msi = classify_install_channel(&InstallProbeInput {
            exe_path: Path::new(r"C:\Program Files\pace\pace.exe"),
            canonical_exe: Path::new(r"C:\Program Files\pace\pace.exe"),
            target_os: "windows",
            appimage_env: false,
            appdir_env: None,
            cargo_home: None,
            sibling_desktop_exists: true,
            caskroom_exists: false,
            linux_pkg_manager: LinuxPkgManager::Unknown,
        });
        assert_eq!(win_msi, InstallChannel::WindowsDesktopBundle { msi: true });
    }

    #[test]
    fn classify_install_channel_rejects_linux_false_positives() {
        let local_in_appimage_terminal = classify_install_channel(&InstallProbeInput {
            exe_path: Path::new("/home/u/.local/bin/pace"),
            canonical_exe: Path::new("/home/u/.local/bin/pace"),
            target_os: "linux",
            appimage_env: true,
            appdir_env: Some(Path::new("/tmp/.mount_Cursor123")),
            cargo_home: None,
            sibling_desktop_exists: true,
            caskroom_exists: false,
            linux_pkg_manager: LinuxPkgManager::Rpm,
        });
        assert_eq!(local_in_appimage_terminal, InstallChannel::StandaloneCli);

        let custom_appdir_match = classify_install_channel(&InstallProbeInput {
            exe_path: Path::new("/run/user/1000/appimage/usr/bin/pace"),
            canonical_exe: Path::new("/run/user/1000/appimage/usr/bin/pace"),
            target_os: "linux",
            appimage_env: true,
            appdir_env: Some(Path::new("/run/user/1000/appimage")),
            cargo_home: None,
            sibling_desktop_exists: true,
            caskroom_exists: false,
            linux_pkg_manager: LinuxPkgManager::Deb,
        });
        assert_eq!(custom_appdir_match, InstallChannel::LinuxAppImage);

        let local_dev_sibling = classify_install_channel(&InstallProbeInput {
            exe_path: Path::new("/home/u/repos/pace/target/release/pace"),
            canonical_exe: Path::new("/home/u/repos/pace/target/release/pace"),
            target_os: "linux",
            appimage_env: false,
            appdir_env: None,
            cargo_home: None,
            sibling_desktop_exists: true,
            caskroom_exists: false,
            linux_pkg_manager: LinuxPkgManager::Rpm,
        });
        assert_eq!(local_dev_sibling, InstallChannel::StandaloneCli);

        let linux_opt = classify_install_channel(&InstallProbeInput {
            exe_path: Path::new("/opt/pace/pace"),
            canonical_exe: Path::new("/opt/pace/pace"),
            target_os: "linux",
            appimage_env: false,
            appdir_env: None,
            cargo_home: None,
            sibling_desktop_exists: true,
            caskroom_exists: false,
            linux_pkg_manager: LinuxPkgManager::Rpm,
        });
        assert_eq!(
            linux_opt,
            InstallChannel::LinuxSystemPackage {
                manager: LinuxPkgManager::Rpm
            }
        );

        let linuxbrew_username_cli = classify_install_channel(&InstallProbeInput {
            exe_path: Path::new("/home/linuxbrew/.local/bin/pace"),
            canonical_exe: Path::new("/home/linuxbrew/.local/bin/pace"),
            target_os: "linux",
            appimage_env: false,
            appdir_env: None,
            cargo_home: None,
            sibling_desktop_exists: false,
            caskroom_exists: false,
            linux_pkg_manager: LinuxPkgManager::Deb,
        });
        assert_eq!(linuxbrew_username_cli, InstallChannel::StandaloneCli);

        let real_linuxbrew = classify_install_channel(&InstallProbeInput {
            exe_path: Path::new("/home/linuxbrew/.linuxbrew/bin/pace"),
            canonical_exe: Path::new("/home/linuxbrew/.linuxbrew/bin/pace"),
            target_os: "linux",
            appimage_env: false,
            appdir_env: None,
            cargo_home: None,
            sibling_desktop_exists: false,
            caskroom_exists: false,
            linux_pkg_manager: LinuxPkgManager::Deb,
        });
        assert_eq!(real_linuxbrew, InstallChannel::HomebrewFormula);
    }

    #[test]
    fn classify_install_channel_handles_cargo_home_and_windows_paths() {
        let win_cargo_backslash = classify_install_channel(&InstallProbeInput {
            exe_path: Path::new(r"C:\Users\u\.cargo\bin\pace.exe"),
            canonical_exe: Path::new(r"C:\Users\u\.cargo\bin\pace.exe"),
            target_os: "windows",
            appimage_env: false,
            appdir_env: None,
            cargo_home: None,
            sibling_desktop_exists: false,
            caskroom_exists: false,
            linux_pkg_manager: LinuxPkgManager::Unknown,
        });
        assert_eq!(win_cargo_backslash, InstallChannel::CargoInstall);

        let custom_cargo_home = classify_install_channel(&InstallProbeInput {
            exe_path: Path::new(r"D:\rust\cargo\bin\pace.exe"),
            canonical_exe: Path::new(r"D:\rust\cargo\bin\pace.exe"),
            target_os: "windows",
            appimage_env: false,
            appdir_env: None,
            cargo_home: Some(Path::new(r"D:\rust\cargo")),
            sibling_desktop_exists: false,
            caskroom_exists: false,
            linux_pkg_manager: LinuxPkgManager::Unknown,
        });
        assert_eq!(custom_cargo_home, InstallChannel::CargoInstall);

        let win_program_files_standalone = classify_install_channel(&InstallProbeInput {
            exe_path: Path::new(r"C:\Program Files\pace-cli\pace.exe"),
            canonical_exe: Path::new(r"C:\Program Files\pace-cli\pace.exe"),
            target_os: "windows",
            appimage_env: false,
            appdir_env: None,
            cargo_home: None,
            sibling_desktop_exists: false,
            caskroom_exists: false,
            linux_pkg_manager: LinuxPkgManager::Unknown,
        });
        assert_eq!(win_program_files_standalone, InstallChannel::StandaloneCli);

        let win_program_files_x86 = classify_install_channel(&InstallProbeInput {
            exe_path: Path::new(r"C:\Program Files (x86)\pace\pace.exe"),
            canonical_exe: Path::new(r"C:\Program Files (x86)\pace\pace.exe"),
            target_os: "windows",
            appimage_env: false,
            appdir_env: None,
            cargo_home: None,
            sibling_desktop_exists: true,
            caskroom_exists: false,
            linux_pkg_manager: LinuxPkgManager::Unknown,
        });
        assert_eq!(
            win_program_files_x86,
            InstallChannel::WindowsDesktopBundle { msi: true }
        );
    }

    #[test]
    fn sha256_verification_and_helpers_work() {
        let hello_sha = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
        assert!(verify_sha256_hex(b"hello", hello_sha).is_ok());
        assert!(verify_sha256_hex(b"hello", &hello_sha.to_ascii_uppercase()).is_ok());
        assert!(verify_sha256_hex(b"world", hello_sha).is_err());
        assert!(verify_sha256_hex(b"hello", "not-a-hex-digest").is_err());

        assert!(linux_exe_is_deleted(Some(Path::new(
            "/usr/bin/pace-desktop (deleted)"
        ))));
        assert!(!linux_exe_is_deleted(Some(Path::new(
            "/usr/bin/pace-desktop"
        ))));
        assert!(!linux_exe_is_deleted(None));

        assert!(is_truthy_env(Some("1")));
        assert!(is_truthy_env(Some("TRUE")));
        assert!(!is_truthy_env(Some("0")));
        assert!(!is_truthy_env(None));

        assert!(fetch_https_bytes("http://example.com/a", 1).is_err());
        assert!(fetch_https_bytes("file:///etc/passwd", 1).is_err());

        assert_eq!(
            manifest_url_for_version(None),
            Ok(RELEASE_MANIFEST_LATEST_URL.to_owned())
        );
        assert_eq!(
            manifest_url_for_version(Some("   ")),
            Ok(RELEASE_MANIFEST_LATEST_URL.to_owned())
        );
        assert_eq!(
            manifest_url_for_version(Some("1.2.0")),
            Ok(
                "https://github.com/mattpjohnston/pace/releases/download/v1.2.0/release-manifest.json"
                    .to_owned()
            )
        );
        assert_eq!(
            manifest_url_for_version(Some("V1.2.0")),
            Ok(
                "https://github.com/mattpjohnston/pace/releases/download/v1.2.0/release-manifest.json"
                    .to_owned()
            )
        );
        assert!(manifest_url_for_version(Some("v1/../../../../../attacker/repo")).is_err());
        assert!(manifest_url_for_version(Some("not-a-version")).is_err());
    }

    #[test]
    fn release_url_and_manifest_validation_enforce_allowlist() {
        assert!(is_allowed_release_url(
            "https://github.com/mattpjohnston/pace/releases"
        ));
        assert!(is_allowed_release_url(
            "https://github.com/mattpjohnston/pace/releases/tag/v1.2.0"
        ));
        for bad in [
            "https://github.com/mattpjohnston/pace/releases&calc.exe",
            "https://github.com/mattpjohnston/pace/releases/tag/v1.2.0&calc.exe",
            "https://github.com/mattpjohnston/pace/releases/tag/v1.2.0|id",
            "https://github.com/mattpjohnston/pace/releases/tag/v1.2.0^",
            "https://github.com/mattpjohnston/pace/releases/tag/v1.2.0%PATH%",
            "https://github.com/mattpjohnston/pace/releases/tag/v1.2.0\"",
            "https://github.com/mattpjohnston/pace/releases/tag/v1.2.0/../v1.0.0",
            "https://github.com/mattpjohnston/pace/releases/tag/v1.2.0?x=1",
            "https://github.com/mattpjohnston/pace/releases/tag/v1.2.0#frag",
            "https://github.com/mattpjohnston/pace/releases/tag/V1.2.0",
            "http://github.com/mattpjohnston/pace/releases/tag/v1.2.0",
            "https://evil.example/mattpjohnston/pace/releases/tag/v1.2.0",
        ] {
            assert!(!is_allowed_release_url(bad), "expected rejection for {bad}");
        }

        assert!(validate_safe_asset_name("pace-v1.2.0-x86_64-unknown-linux-gnu.tar.gz").is_ok());
        for bad_asset in [
            "",
            ".",
            "../evil.tar.gz",
            "a/b.tar.gz",
            "a\\b.zip",
            "a{1}.tar.gz",
        ] {
            assert!(
                validate_safe_asset_name(bad_asset).is_err(),
                "expected rejection for `{bad_asset}`"
            );
        }

        let valid = sample_manifest("1.2.0");
        assert!(validate_release_manifest(&valid).is_ok());

        let mut bad_schema = valid.clone();
        bad_schema.schema_version = 2;
        assert!(validate_release_manifest(&bad_schema).is_err());

        let mut mismatched_tag = valid.clone();
        mismatched_tag.tag = "v1.2.1".to_owned();
        assert!(validate_release_manifest(&mismatched_tag).is_err());

        let mut bad_url = valid.clone();
        bad_url.release_url = "https://github.com/mattpjohnston/pace/releases&calc.exe".to_owned();
        assert!(validate_release_manifest(&bad_url).is_err());

        let mut bad_sha = valid;
        bad_sha.assets[0].sha256 = "short".to_owned();
        assert!(validate_release_manifest(&bad_sha).is_err());
    }

    #[test]
    fn manifest_target_selection_and_guidance_match_channels() {
        let manifest = sample_manifest("1.2.0");
        assert_eq!(
            target_cli_asset(&manifest, "x86_64-unknown-linux-gnu").map(|a| a.name.as_str()),
            Some("pace-v1.2.0-x86_64-unknown-linux-gnu.tar.gz")
        );
        assert!(target_cli_asset(&manifest, "aarch64-apple-darwin").is_none());

        let hint = upgrade_guidance(
            &InstallChannel::MacOsAppBundle {
                homebrew_cask: true,
            },
            &manifest.release_url,
        );
        assert!(hint.contains("brew upgrade --cask pace"));
        assert!(!InstallChannel::CargoInstall.guidance_uses_release_url());
        assert!(
            InstallChannel::MacOsAppBundle {
                homebrew_cask: false
            }
            .guidance_uses_release_url()
        );
        assert_eq!(InstallChannel::CargoInstall.display_name(), "Cargo install");
    }

    #[test]
    fn cached_release_check_handles_ttl_and_disabled() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cache_file = tmp.path().join("pace/update-check.json");
        let channel = InstallChannel::StandaloneCli;

        let calls = Cell::new(0_u32);
        let first = check_latest_release_cached_with(
            "1.1.0",
            UPDATE_CHECK_TTL_SECS,
            1_765_000_000,
            false,
            Some(&cache_file),
            &channel,
            || {
                calls.set(calls.get() + 1);
                Ok(sample_manifest("1.2.0"))
            },
        );
        assert_eq!(first.status, UpdateCheckStatus::Checked);
        assert!(first.checked_ok());
        assert_eq!(calls.get(), 1);
        assert_eq!(
            first.notice.as_ref().map(|n| n.latest_version.as_str()),
            Some("1.2.0")
        );

        let hit = check_latest_release_cached_with(
            "1.1.0",
            UPDATE_CHECK_TTL_SECS,
            1_765_000_100,
            false,
            Some(&cache_file),
            &channel,
            || {
                calls.set(calls.get() + 1);
                Err("should not fetch on fresh hit".to_owned())
            },
        );
        assert_eq!(hit.status, UpdateCheckStatus::Checked);
        assert!(hit.checked_ok());
        assert_eq!(calls.get(), 1);
        assert!(hit.notice.is_some());

        let disabled = check_latest_release_cached_with(
            "1.1.0",
            UPDATE_CHECK_TTL_SECS,
            1_765_500_000,
            true,
            Some(&cache_file),
            &channel,
            || {
                calls.set(calls.get() + 1);
                Ok(sample_manifest("1.3.0"))
            },
        );
        assert_eq!(disabled.status, UpdateCheckStatus::Disabled);
        assert!(disabled.checked_ok());
        assert!(disabled.notice.is_none());
        assert_eq!(calls.get(), 1);
        Ok(())
    }

    #[test]
    fn failed_manual_check_writes_separate_backoff_and_never_clobbers_release_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cache_file = tmp.path().join("pace/update-check.json");
        let channel = InstallChannel::StandaloneCli;
        let calls = Cell::new(0_u32);

        let initial = check_latest_release_cached_with(
            "1.1.0",
            UPDATE_CHECK_TTL_SECS,
            1_765_000_000,
            false,
            Some(&cache_file),
            &channel,
            || {
                calls.set(calls.get() + 1);
                Ok(sample_manifest("1.2.0"))
            },
        );
        assert_eq!(initial.status, UpdateCheckStatus::Checked);

        // Failed forced manual check (`max_age_secs = 0`) writes only the sibling backoff file
        // and never touches `update-check.json`, even if another process concurrently updated it.
        let failed_manual = check_latest_release_cached_with(
            "1.1.0",
            0,
            1_765_000_200,
            false,
            Some(&cache_file),
            &channel,
            || {
                calls.set(calls.get() + 1);
                write_update_cache(
                    &cache_file,
                    &UpdateCheckCache {
                        checked_at_unix_secs: 1_765_000_205,
                        latest_version: Some("1.3.0".to_owned()),
                        release_url: Some(
                            "https://github.com/mattpjohnston/pace/releases/tag/v1.3.0".to_owned(),
                        ),
                    },
                );
                Err("offline".to_owned())
            },
        );
        assert_eq!(failed_manual.status, UpdateCheckStatus::Failed);
        assert!(failed_manual.notice.is_none());
        assert_eq!(calls.get(), 2);

        // Subsequent cached read sees the concurrent process's v1.3.0 completely intact!
        let still_cached = check_latest_release_cached_with(
            "1.1.0",
            UPDATE_CHECK_TTL_SECS,
            1_765_000_250,
            false,
            Some(&cache_file),
            &channel,
            || {
                calls.set(calls.get() + 1);
                Err("should not refetch while preserved cache is fresh".to_owned())
            },
        );
        assert_eq!(still_cached.status, UpdateCheckStatus::Checked);
        assert_eq!(
            still_cached
                .notice
                .as_ref()
                .map(|n| n.latest_version.as_str()),
            Some("1.3.0")
        );
        assert_eq!(calls.get(), 2);
        Ok(())
    }

    #[test]
    fn cached_release_check_handles_backoff_corrupt_future_and_tampered_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cache_file = tmp.path().join("pace/update-check.json");
        fs::create_dir_all(tmp.path().join("pace"))?;
        let channel = InstallChannel::StandaloneCli;
        let calls = Cell::new(0_u32);

        fs::write(&cache_file, "{not valid json")?;
        let offline = check_latest_release_cached_with(
            "1.1.0",
            UPDATE_CHECK_TTL_SECS,
            1_765_001_000,
            false,
            Some(&cache_file),
            &channel,
            || {
                calls.set(calls.get() + 1);
                Err("404 Not Found".to_owned())
            },
        );
        assert_eq!(offline.status, UpdateCheckStatus::Failed);
        assert!(offline.notice.is_none());
        assert_eq!(calls.get(), 1);

        let backoff_hit = check_latest_release_cached_with(
            "1.1.0",
            UPDATE_CHECK_TTL_SECS,
            1_765_001_500,
            false,
            Some(&cache_file),
            &channel,
            || {
                calls.set(calls.get() + 1);
                Ok(sample_manifest("1.3.0"))
            },
        );
        assert_eq!(backoff_hit.status, UpdateCheckStatus::Failed);
        assert_eq!(calls.get(), 1);

        let after_backoff = check_latest_release_cached_with(
            "1.1.0",
            UPDATE_CHECK_TTL_SECS,
            1_765_001_000 + UPDATE_ERROR_BACKOFF_SECS,
            false,
            Some(&cache_file),
            &channel,
            || {
                calls.set(calls.get() + 1);
                Ok(sample_manifest("1.3.0"))
            },
        );
        assert_eq!(after_backoff.status, UpdateCheckStatus::Checked);
        assert_eq!(calls.get(), 2);

        let make_entry = |ts, ver: &str, url: &str| UpdateCheckCache {
            checked_at_unix_secs: ts,
            latest_version: Some(ver.to_owned()),
            release_url: Some(url.to_owned()),
        };
        write_update_cache(
            &cache_file,
            &make_entry(9_999_999_999, "1.1.0", REPO_RELEASES_URL),
        );
        let future_busted = check_latest_release_cached_with(
            "1.1.0",
            UPDATE_CHECK_TTL_SECS,
            1_765_010_000,
            false,
            Some(&cache_file),
            &channel,
            || {
                calls.set(calls.get() + 1);
                Ok(sample_manifest("1.4.0"))
            },
        );
        assert_eq!(future_busted.status, UpdateCheckStatus::Checked);
        assert_eq!(calls.get(), 3);

        write_update_cache(
            &cache_file,
            &make_entry(
                1_765_010_050,
                "1.4.0",
                "https://github.com/mattpjohnston/pace/releases&calc.exe",
            ),
        );
        let recovered = check_latest_release_cached_with(
            "1.1.0",
            UPDATE_CHECK_TTL_SECS,
            1_765_010_100,
            false,
            Some(&cache_file),
            &channel,
            || {
                calls.set(calls.get() + 1);
                Ok(sample_manifest("1.4.0"))
            },
        );
        assert_eq!(recovered.status, UpdateCheckStatus::Checked);
        assert_eq!(calls.get(), 4);
        assert_eq!(
            recovered.notice.as_ref().map(|n| n.release_url.as_str()),
            Some("https://github.com/mattpjohnston/pace/releases/tag/v1.4.0")
        );
        Ok(())
    }

    #[test]
    fn render_tap_manifest_output_round_trips_into_validated_rust_manifest()
    -> Result<(), Box<dyn std::error::Error>> {
        let script =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packaging/homebrew/render-tap.py");
        let python_bin = ["python3", "python"].into_iter().find(|bin| {
            Command::new(bin)
                .arg("--version")
                .output()
                .is_ok_and(|out| out.status.success())
        });
        let Some(python) = python_bin else {
            return Ok(());
        };

        let tmp = TempDir::new()?;
        let sums = tmp.path().join("SHA256SUMS.txt");
        let out_manifest = tmp.path().join("release-manifest.json");
        let sha_lines = [
            format!(
                "{}  pace-v1.2.0-x86_64-unknown-linux-gnu.tar.gz",
                "1".repeat(64)
            ),
            format!(
                "{}  pace-v1.2.0-aarch64-apple-darwin.tar.gz",
                "2".repeat(64)
            ),
            format!("{}  pace-v1.2.0-x86_64-apple-darwin.tar.gz", "3".repeat(64)),
            format!("{}  pace-v1.2.0-x86_64-pc-windows-msvc.zip", "4".repeat(64)),
            format!("{}  pace_1.2.0_amd64.rpm", "5".repeat(64)),
        ]
        .join("\n");
        fs::write(&sums, format!("{sha_lines}\n"))?;

        let status = Command::new(python)
            .arg(&script)
            .args(["--version", "1.2.0", "--tag", "v1.2.0", "--checksums"])
            .arg(&sums)
            .arg("--manifest-out")
            .arg(&out_manifest)
            .status()?;
        assert!(status.success(), "render-tap.py exited with {status}");

        let raw = fs::read_to_string(&out_manifest)?;
        let manifest: ReleaseManifest = serde_json::from_str(&raw)?;
        validate_release_manifest(&manifest)?;
        for triple in [
            "x86_64-unknown-linux-gnu",
            "aarch64-apple-darwin",
            "x86_64-apple-darwin",
            "x86_64-pc-windows-msvc",
        ] {
            assert!(
                target_cli_asset(&manifest, triple).is_some(),
                "missing manifest asset for {triple}"
            );
        }
        Ok(())
    }

    #[test]
    fn semver_and_cache_reject_non_canonical_formats_and_tag_mismatch()
    -> Result<(), Box<dyn std::error::Error>> {
        for bad in [
            "+1.2.3", "v+1.2.3", "1.+2.3", "1.2.+3", "01.2.3", "1.02.3", "1.2.03", "v01.2.3",
            "vv1.2.3",
        ] {
            assert!(
                parse_semver(bad).is_none(),
                "expected rejection for `{bad}`"
            );
        }
        assert_eq!(
            parse_semver("0.0.0"),
            Some(SemVer {
                major: 0,
                minor: 0,
                patch: 0
            })
        );

        let manifest = sample_manifest("1.2.0");
        assert!(validate_pinned_manifest_tag(&manifest, None).is_ok());
        assert!(validate_pinned_manifest_tag(&manifest, Some("1.2.0")).is_ok());
        assert!(validate_pinned_manifest_tag(&manifest, Some("V1.2.0")).is_ok());
        assert!(validate_pinned_manifest_tag(&manifest, Some("v1.3.0")).is_err());

        // Symlinked Windows canonical_exe with \\?\ prefix still resolves custom CARGO_HOME.
        let win_symlink_cargo = classify_install_channel(&InstallProbeInput {
            exe_path: Path::new(r"C:\bin\pace.exe"),
            canonical_exe: Path::new(r"\\?\D:\rust\cargo\bin\pace.exe"),
            target_os: "windows",
            appimage_env: false,
            appdir_env: None,
            cargo_home: Some(Path::new(r"D:\rust\cargo")),
            sibling_desktop_exists: false,
            caskroom_exists: false,
            linux_pkg_manager: LinuxPkgManager::Unknown,
        });
        assert_eq!(win_symlink_cargo, InstallChannel::CargoInstall);

        // Cached non-canonical version `"v1.2.0"` is ignored and refetched cleanly.
        let tmp = TempDir::new()?;
        let cache_file = tmp.path().join("pace/update-check.json");
        write_update_cache(
            &cache_file,
            &UpdateCheckCache {
                checked_at_unix_secs: 1_765_000_000,
                latest_version: Some("v1.2.0".to_owned()),
                release_url: Some(
                    "https://github.com/mattpjohnston/pace/releases/tag/v1.2.0".to_owned(),
                ),
            },
        );
        let calls = Cell::new(0_u32);
        let refreshed = check_latest_release_cached_with(
            "1.1.0",
            UPDATE_CHECK_TTL_SECS,
            1_765_000_050,
            false,
            Some(&cache_file),
            &InstallChannel::StandaloneCli,
            || {
                calls.set(calls.get() + 1);
                Ok(sample_manifest("1.2.0"))
            },
        );
        assert_eq!(calls.get(), 1);
        assert_eq!(refreshed.status, UpdateCheckStatus::Checked);
        assert!(refreshed.checked_ok());
        assert_eq!(
            refreshed.notice.as_ref().map(|n| n.latest_version.as_str()),
            Some("1.2.0")
        );
        Ok(())
    }

    #[test]
    fn in_app_updater_policy_gates_channels_keys_writability_and_translocation() {
        let valid_key = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDAxMjM0NTY3ODlBQkNERUYKUldRZjZMUkNHQTlpNTNtbFllY080SXpUNTFUR1Bwdld1Y05TQ2gxQ0JNMFFUYUxuNzNZN0dGTzMK";
        assert!(has_configured_updater_pubkey(valid_key));
        assert!(has_configured_updater_pubkey(&format!("  {valid_key}\n")));
        assert!(!has_configured_updater_pubkey(""));
        assert!(!has_configured_updater_pubkey("   "));
        assert!(!has_configured_updater_pubkey("short"));
        assert!(!has_configured_updater_pubkey(
            "REPLACE_WITH_PUBKEY_STRING_123456"
        ));
        assert!(!has_configured_updater_pubkey(
            "RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3"
        ));
        assert!(!has_configured_updater_pubkey(&format!(
            "{} {}",
            &valid_key[..40],
            &valid_key[40..]
        )));
        assert!(!has_configured_updater_pubkey(
            // Bad header (not starting with "untrusted comment: ")
            "d3JvbmcgaGVhZGVyOiAxMjMKUldRZjZMUkNHQTlpNTNtbFllY080SXpUNTFUR1Bwdld1Y05TQ2gxQ0JNMFFUYUxuNzNZN0dGTzMK"
        ));
        assert!(!has_configured_updater_pubkey(
            // Truncated base64 box
            "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDAxCg=="
        ));
        assert!(!has_configured_updater_pubkey(
            // Valid comment line, wrong inner prefix ("XX" instead of "Ed")
            "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDAxMjM0NTY3ODlBQkNERUYKWFhRZjZMUkNHQTlpNTNtbFllY080SXpUNTFUR1Bwdld1Y05TQ2gxQ0JNMFFUYUxuNzNZN0dGTzMK"
        ));

        assert!(is_macos_app_translocated(Path::new(
            "/private/var/folders/xx/yy/T/AppTranslocation/UUID/d/pace.app/Contents/MacOS/pace-desktop"
        )));
        assert!(!is_macos_app_translocated(Path::new(
            "/Applications/pace.app/Contents/MacOS/pace-desktop"
        )));

        let normal_exe = Path::new("/Users/u/AppData/Local/pace/pace-desktop.exe");
        assert!(can_self_update_in_app(&InAppUpdaterPolicyInput {
            channel: &InstallChannel::WindowsDesktopBundle { msi: false },
            exe_path: normal_exe,
            writable_target: true,
            pubkey_configured: true,
            macos_signed_updater_enabled: false,
        }));
        assert!(!can_self_update_in_app(&InAppUpdaterPolicyInput {
            channel: &InstallChannel::WindowsDesktopBundle { msi: false },
            exe_path: normal_exe,
            writable_target: true,
            pubkey_configured: false,
            macos_signed_updater_enabled: false,
        }));
        assert!(!can_self_update_in_app(&InAppUpdaterPolicyInput {
            channel: &InstallChannel::WindowsDesktopBundle { msi: false },
            exe_path: normal_exe,
            writable_target: false,
            pubkey_configured: true,
            macos_signed_updater_enabled: false,
        }));

        assert!(can_self_update_in_app(&InAppUpdaterPolicyInput {
            channel: &InstallChannel::LinuxAppImage,
            exe_path: Path::new("/tmp/.mount_pace/usr/bin/pace-desktop"),
            writable_target: true,
            pubkey_configured: true,
            macos_signed_updater_enabled: false,
        }));
        assert!(!can_self_update_in_app(&InAppUpdaterPolicyInput {
            channel: &InstallChannel::LinuxAppImage,
            exe_path: Path::new("/tmp/.mount_pace/usr/bin/pace-desktop"),
            writable_target: false,
            pubkey_configured: true,
            macos_signed_updater_enabled: false,
        }));
    }

    #[test]
    fn in_app_updater_policy_blocks_managed_and_translocated_channels() {
        let normal_exe = Path::new("/Users/u/AppData/Local/pace/pace-desktop.exe");
        for blocked in [
            InstallChannel::WindowsDesktopBundle { msi: true },
            InstallChannel::LinuxSystemPackage {
                manager: LinuxPkgManager::Rpm,
            },
            InstallChannel::LinuxSystemPackage {
                manager: LinuxPkgManager::Deb,
            },
            InstallChannel::MacOsAppBundle {
                homebrew_cask: true,
            },
            InstallChannel::StandaloneCli,
            InstallChannel::CargoInstall,
            InstallChannel::HomebrewFormula,
        ] {
            assert!(
                !can_self_update_in_app(&InAppUpdaterPolicyInput {
                    channel: &blocked,
                    exe_path: normal_exe,
                    writable_target: true,
                    pubkey_configured: true,
                    macos_signed_updater_enabled: true,
                }),
                "expected channel {blocked:?} to never self-update in-app"
            );
        }

        // Direct macOS bundle stays off until Issue #1 signing is enabled, and rejects translocation.
        assert!(!can_self_update_in_app(&InAppUpdaterPolicyInput {
            channel: &InstallChannel::MacOsAppBundle {
                homebrew_cask: false,
            },
            exe_path: Path::new("/Applications/pace.app/Contents/MacOS/pace-desktop"),
            writable_target: true,
            pubkey_configured: true,
            macos_signed_updater_enabled: false,
        }));
        assert!(can_self_update_in_app(&InAppUpdaterPolicyInput {
            channel: &InstallChannel::MacOsAppBundle {
                homebrew_cask: false,
            },
            exe_path: Path::new("/Applications/pace.app/Contents/MacOS/pace-desktop"),
            writable_target: true,
            pubkey_configured: true,
            macos_signed_updater_enabled: true,
        }));
        assert!(!can_self_update_in_app(&InAppUpdaterPolicyInput {
            channel: &InstallChannel::MacOsAppBundle {
                homebrew_cask: false,
            },
            exe_path: Path::new(
                "/private/var/folders/x/T/AppTranslocation/ABC/d/pace.app/Contents/MacOS/pace-desktop"
            ),
            writable_target: true,
            pubkey_configured: true,
            macos_signed_updater_enabled: true,
        }));
    }

    #[test]
    fn in_app_target_writability_checks_real_directories_and_appimage_files()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let appimage_file = tmp.path().join("pace.AppImage");
        std::fs::write(&appimage_file, b"appimage")?;
        let exe_file = tmp.path().join("pace-desktop.exe");
        std::fs::write(&exe_file, b"exe")?;
        let missing_file = tmp.path().join("missing.AppImage");
        let subdir = tmp.path().join("subdir");
        std::fs::create_dir_all(&subdir)?;

        assert!(is_path_in_app_target_writable(
            &InstallChannel::LinuxAppImage,
            None,
            Some(&appimage_file),
        ));
        assert!(!is_path_in_app_target_writable(
            &InstallChannel::LinuxAppImage,
            None,
            None,
        ));
        assert!(!is_path_in_app_target_writable(
            &InstallChannel::LinuxAppImage,
            None,
            Some(&missing_file),
        ));
        assert!(!is_path_in_app_target_writable(
            &InstallChannel::LinuxAppImage,
            None,
            Some(&subdir),
        ));

        assert!(is_path_in_app_target_writable(
            &InstallChannel::WindowsDesktopBundle { msi: false },
            Some(&exe_file),
            None,
        ));
        assert!(is_path_in_app_target_writable(
            &InstallChannel::MacOsAppBundle {
                homebrew_cask: false,
            },
            Some(&exe_file),
            None,
        ));

        for blocked in [
            InstallChannel::WindowsDesktopBundle { msi: true },
            InstallChannel::MacOsAppBundle {
                homebrew_cask: true,
            },
            InstallChannel::LinuxSystemPackage {
                manager: LinuxPkgManager::Deb,
            },
            InstallChannel::HomebrewFormula,
            InstallChannel::StandaloneCli,
            InstallChannel::CargoInstall,
        ] {
            assert!(!is_path_in_app_target_writable(
                &blocked,
                Some(&exe_file),
                Some(&appimage_file),
            ));
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            if std::env::var_os("USER").is_none_or(|user| user != "root") {
                std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o555))?;
                let appimage_ro = !is_path_in_app_target_writable(
                    &InstallChannel::LinuxAppImage,
                    None,
                    Some(&appimage_file),
                );
                let win_ro = !is_path_in_app_target_writable(
                    &InstallChannel::WindowsDesktopBundle { msi: false },
                    Some(&exe_file),
                    None,
                );
                std::fs::set_permissions(tmp.path(), std::fs::Permissions::from_mode(0o755))?;
                assert!(appimage_ro);
                assert!(win_ro);
            }
        }

        Ok(())
    }
}
