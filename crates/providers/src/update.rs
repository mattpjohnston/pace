use crate::fs_adapter::{RealFileSystem, SystemClock};
use pace_core::{Clock, FileSystem};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::NamedTempFile;

/// Static GitHub Releases manifest URL carrying zero GitHub REST API rate limits.
pub const RELEASE_MANIFEST_LATEST_URL: &str =
    "https://github.com/mattpjohnston/pace/releases/latest/download/release-manifest.json";

/// Default 24-hour TTL between passive background update checks.
pub const UPDATE_CHECK_TTL_SECS: u64 = 86_400;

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
    pub latest_version: String,
    pub release_url: String,
}

/// Non-intrusive update availability status surfaced in Layer 2 UI, tray menu, and `pace doctor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateNotice {
    pub current_version: String,
    pub latest_version: String,
    pub release_url: String,
    pub channel_hint: String,
    pub restart_required: bool,
}

/// Pure input snapshot passed to [`classify_install_channel`].
#[derive(Debug, Clone)]
pub struct InstallProbeInput<'a> {
    pub exe_path: &'a Path,
    pub canonical_exe: &'a Path,
    pub target_os: &'a str,
    pub appimage_env: bool,
    pub sibling_desktop_exists: bool,
    pub caskroom_exists: bool,
    pub linux_pkg_manager: LinuxPkgManager,
}

/// Parses a `MAJOR.MINOR.PATCH` version string with an optional leading `v`.
#[must_use]
pub fn parse_semver(raw: &str) -> Option<SemVer> {
    let trimmed = raw.trim();
    let stripped = trimmed.strip_prefix(['v', 'V']).unwrap_or(trimmed);
    let mut parts = stripped.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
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
    path.to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase()
}

/// Classifies the authoritative update owner for the current binary from boundary inputs.
#[must_use]
pub fn classify_install_channel(input: &InstallProbeInput<'_>) -> InstallChannel {
    if input.target_os == "linux" && input.appimage_env {
        return InstallChannel::LinuxAppImage;
    }

    let exe_norm = normalized_lower(input.exe_path);
    let canon_norm = normalized_lower(input.canonical_exe);

    if exe_norm.contains("/.cargo/bin/") || canon_norm.contains("/.cargo/bin/") {
        return InstallChannel::CargoInstall;
    }

    if exe_norm.contains("/cellar/pace/")
        || canon_norm.contains("/cellar/pace/")
        || exe_norm.contains("/linuxbrew/")
        || canon_norm.contains("/linuxbrew/")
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

    if input.target_os == "windows" {
        if canon_norm.contains("program files") || exe_norm.contains("program files") {
            return InstallChannel::WindowsDesktopBundle { msi: true };
        }
        if input.sibling_desktop_exists {
            return InstallChannel::WindowsDesktopBundle { msi: false };
        }
    }

    if input.target_os == "linux"
        && (canon_norm.starts_with("/usr/bin/")
            || canon_norm.starts_with("/usr/lib/")
            || input.sibling_desktop_exists)
    {
        return InstallChannel::LinuxSystemPackage {
            manager: input.linux_pkg_manager,
        };
    }

    InstallChannel::StandaloneCli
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
    let digest = Sha256::digest(bytes);
    let mut actual = String::with_capacity(64);
    for byte in digest {
        let _ = write!(actual, "{byte:02x}");
    }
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

/// Resolves the `release-manifest.json` URL for latest or a pinned version/tag.
#[must_use]
pub fn manifest_url_for_version(version_override: Option<&str>) -> String {
    version_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(
            || RELEASE_MANIFEST_LATEST_URL.to_owned(),
            |raw| {
                let tag = if raw.starts_with(['v', 'V']) {
                    raw.to_owned()
                } else {
                    format!("v{raw}")
                };
                format!(
                    "https://github.com/mattpjohnston/pace/releases/download/{tag}/release-manifest.json"
                )
            },
        )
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
    let caskroom_exists = std::env::consts::OS == "macos"
        && (Path::new("/opt/homebrew/Caskroom/pace").exists()
            || Path::new("/usr/local/Caskroom/pace").exists());

    classify_install_channel(&InstallProbeInput {
        exe_path: &exe,
        canonical_exe: &canonical,
        target_os: std::env::consts::OS,
        appimage_env,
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

/// Downloads bytes from an `https://` URL using the OS `curl` binary.
///
/// # Errors
///
/// Returns an error for non-HTTPS URLs or failed `curl` invocations.
pub fn fetch_https_bytes(url: &str, timeout_secs: u64) -> Result<Vec<u8>, String> {
    if !url.starts_with("https://") {
        return Err(format!("refusing non-HTTPS update URL: {url}"));
    }
    let output = Command::new("curl")
        .args([
            "--proto",
            "=https",
            "--tlsv1.2",
            "-fsSL",
            "--connect-timeout",
            "5",
            "--max-time",
            &timeout_secs.max(1).to_string(),
            url,
        ])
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
    Ok(output.stdout)
}

/// Fetches and parses `release-manifest.json` for latest or a pinned version tag.
///
/// # Errors
///
/// Returns an error if the HTTP request fails or the JSON payload is invalid.
pub fn fetch_release_manifest(
    version_override: Option<&str>,
    timeout_secs: u64,
) -> Result<ReleaseManifest, String> {
    let url = manifest_url_for_version(version_override);
    let bytes = fetch_https_bytes(&url, timeout_secs)?;
    serde_json::from_slice(&bytes)
        .map_err(|err| format!("invalid release-manifest.json payload: {err}"))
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

/// Checks for a newer `pace` release using `<cache_dir>/pace/update-check.json` with a TTL.
///
/// Silently returns `None` when disabled (`PACE_NO_UPDATE_CHECK`), offline, or already current.
#[must_use]
pub fn check_latest_release_cached(
    current_version: &str,
    max_age_secs: u64,
    timeout_secs: u64,
) -> Option<UpdateNotice> {
    if is_update_check_disabled() {
        return None;
    }

    let now = SystemClock.now_unix_secs();
    let cache_path = update_cache_path();

    let (latest_version, release_url) = if let Some(cached) = cache_path
        .as_ref()
        .and_then(|p| fs::read_to_string(p).ok())
        .and_then(|raw| serde_json::from_str::<UpdateCheckCache>(&raw).ok())
        .filter(|entry| now.saturating_sub(entry.checked_at_unix_secs) < max_age_secs)
    {
        (cached.latest_version, cached.release_url)
    } else {
        let manifest = fetch_release_manifest(None, timeout_secs).ok()?;
        let entry = UpdateCheckCache {
            checked_at_unix_secs: now,
            latest_version: manifest.version.clone(),
            release_url: manifest.release_url.clone(),
        };
        if let Some(ref path) = cache_path {
            write_update_cache(path, &entry);
        }
        (manifest.version, manifest.release_url)
    };

    if !is_newer_version(current_version, &latest_version) {
        return None;
    }

    let channel = detect_current_install_channel();
    Some(UpdateNotice {
        current_version: current_version.to_owned(),
        latest_version,
        release_url: release_url.clone(),
        channel_hint: upgrade_guidance(&channel, &release_url),
        restart_required: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
            sibling_desktop_exists: true,
            caskroom_exists: false,
            linux_pkg_manager: LinuxPkgManager::Unknown,
        });
        assert_eq!(win_msi, InstallChannel::WindowsDesktopBundle { msi: true });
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

        assert_eq!(manifest_url_for_version(None), RELEASE_MANIFEST_LATEST_URL);
        assert_eq!(
            manifest_url_for_version(Some("1.2.0")),
            "https://github.com/mattpjohnston/pace/releases/download/v1.2.0/release-manifest.json"
        );
    }

    #[test]
    fn manifest_target_selection_and_guidance_match_channels() {
        let manifest = ReleaseManifest {
            schema_version: 1,
            version: "1.2.0".to_owned(),
            tag: "v1.2.0".to_owned(),
            release_url: "https://github.com/mattpjohnston/pace/releases/tag/v1.2.0".to_owned(),
            assets: vec![
                ReleaseAsset {
                    name: "pace-v1.2.0-x86_64-unknown-linux-gnu.tar.gz".to_owned(),
                    sha256: "a".repeat(64),
                    target: Some("x86_64-unknown-linux-gnu".to_owned()),
                },
                ReleaseAsset {
                    name: "pace_1.2.0_amd64.rpm".to_owned(),
                    sha256: "b".repeat(64),
                    target: None,
                },
            ],
        };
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
    }
}
