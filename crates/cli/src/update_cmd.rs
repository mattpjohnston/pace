use pace_providers::update::{
    InstallChannel, REPO_RELEASES_URL, ReleaseManifest, current_cli_target_triple,
    detect_current_install_channel, fetch_https_bytes, fetch_release_manifest, is_newer_version,
    normalize_release_tag, target_cli_asset, upgrade_guidance, validate_safe_asset_name,
    verify_sha256_hex,
};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

fn strip_windows_verbatim_prefix(raw: &str) -> String {
    if let Some(stripped) = raw.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{stripped}");
    }
    if let Some(stripped) = raw.strip_prefix(r"\\?\") {
        return stripped.to_owned();
    }
    raw.to_owned()
}

fn display_clean_path(path: &Path) -> String {
    let raw = path.display().to_string();
    if cfg!(windows) {
        strip_windows_verbatim_prefix(&raw)
    } else {
        raw
    }
}

#[cfg(windows)]
fn cleanup_stale_windows_backups(parent: &Path) {
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with(".pace.exe.old.") {
            let _ = fs::remove_file(entry.path());
        }
    }
}

#[cfg(windows)]
fn write_staged_binary(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut file = fs::File::create(path).map_err(|err| err.to_string())?;
    if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(err.to_string());
    }
    Ok(())
}

/// Atomically swaps `exe_path` with `new_binary_bytes` preserving executable permissions.
///
/// # Errors
///
/// Returns an error if temp-file creation, permission assignment, or persistence fails.
pub fn replace_executable_atomically(
    exe_path: &Path,
    new_binary_bytes: &[u8],
) -> Result<(), String> {
    let parent = exe_path.parent().ok_or_else(|| {
        format!(
            "executable path has no parent directory: {}",
            exe_path.display()
        )
    })?;
    if new_binary_bytes.is_empty() {
        return Err("refusing to write empty executable binary".to_owned());
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        use tempfile::NamedTempFile;

        let mut tmp = NamedTempFile::new_in(parent).map_err(|err| err.to_string())?;
        tmp.write_all(new_binary_bytes)
            .map_err(|err| err.to_string())?;
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o755))
            .map_err(|err| err.to_string())?;
        tmp.as_file().sync_all().map_err(|err| err.to_string())?;
        tmp.persist(exe_path)
            .map_err(|err| format!("failed to replace {}: {}", exe_path.display(), err.error))?;
    }

    #[cfg(windows)]
    {
        let pid = std::process::id();
        let new_path = parent.join(format!(".pace.exe.new.{pid}"));
        let old_path = parent.join(format!(".pace.exe.old.{pid}"));
        cleanup_stale_windows_backups(parent);
        let _ = fs::remove_file(&old_path);
        write_staged_binary(&new_path, new_binary_bytes)?;
        if exe_path.exists() {
            fs::rename(exe_path, &old_path).map_err(|err| {
                let _ = fs::remove_file(&new_path);
                format!("failed to stage old executable: {err}")
            })?;
        }
        if let Err(err) = fs::rename(&new_path, exe_path) {
            let _ = fs::rename(&old_path, exe_path);
            let _ = fs::remove_file(&new_path);
            return Err(format!("failed to install updated executable: {err}"));
        }
        let _ = fs::remove_file(&old_path);
    }

    Ok(())
}

fn run_extract_command(
    archive_name: &str,
    archive_path: &Path,
    dest: &Path,
) -> Result<std::process::Output, String> {
    let is_tar_gz = archive_name.to_ascii_lowercase().ends_with(".tar.gz");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let sys_tar = std::env::var_os("SystemRoot")
            .map(|root| Path::new(&root).join("System32").join("tar.exe"))
            .filter(|path| path.is_file());

        if is_tar_gz {
            let mut cmd = sys_tar.map_or_else(|| Command::new("tar"), Command::new);
            cmd.arg("-xzf")
                .arg(archive_path)
                .arg("-C")
                .arg(dest)
                .creation_flags(CREATE_NO_WINDOW);
            cmd.output()
                .map_err(|err| format!("failed to extract archive: {err}"))
        } else if let Some(tar_bin) = sys_tar {
            let mut cmd = Command::new(tar_bin);
            cmd.arg("-xf")
                .arg(archive_path)
                .arg("-C")
                .arg(dest)
                .creation_flags(CREATE_NO_WINDOW);
            cmd.output()
                .map_err(|err| format!("failed to extract archive: {err}"))
        } else {
            let mut ps = Command::new("powershell.exe");
            ps.args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "Expand-Archive -LiteralPath $env:PACE_ARCHIVE -DestinationPath $env:PACE_DEST -Force",
            ])
            .env("PACE_ARCHIVE", archive_path)
            .env("PACE_DEST", dest)
            .creation_flags(CREATE_NO_WINDOW);
            ps.output()
                .map_err(|err| format!("failed to extract archive: {err}"))
        }
    }

    #[cfg(not(windows))]
    {
        let flag = if is_tar_gz { "-xzf" } else { "-xf" };
        Command::new("tar")
            .arg(flag)
            .arg(archive_path)
            .arg("-C")
            .arg(dest)
            .output()
            .map_err(|err| format!("failed to extract archive: {err}"))
    }
}

fn extract_pace_binary(archive_name: &str, archive_bytes: &[u8]) -> Result<Vec<u8>, String> {
    validate_safe_asset_name(archive_name)?;
    let tmp = TempDir::new().map_err(|err| err.to_string())?;
    let archive_path = tmp.path().join(archive_name);
    fs::write(&archive_path, archive_bytes).map_err(|err| err.to_string())?;

    let output = run_extract_command(archive_name, &archive_path, tmp.path())?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("archive extraction failed: {}", stderr.trim()));
    }

    let bin_name = if cfg!(windows) { "pace.exe" } else { "pace" };
    let bin_path = tmp.path().join(bin_name);
    let meta = fs::symlink_metadata(&bin_path)
        .map_err(|err| format!("extracted archive missing `{bin_name}`: {err}"))?;
    if !meta.file_type().is_file() {
        return Err(format!(
            "extracted archive entry `{bin_name}` is not a regular file"
        ));
    }
    fs::read(&bin_path).map_err(|err| format!("failed to read `{bin_name}`: {err}"))
}

trait UpdateOps {
    fn fetch_manifest(
        &mut self,
        version_override: Option<&str>,
        timeout_secs: u64,
    ) -> Result<ReleaseManifest, String>;
    fn fetch_bytes(&mut self, url: &str, timeout_secs: u64) -> Result<Vec<u8>, String>;
    fn install_binary(&mut self, bin_bytes: &[u8]) -> Result<PathBuf, String>;
}

struct LiveUpdateOps;

impl UpdateOps for LiveUpdateOps {
    fn fetch_manifest(
        &mut self,
        version_override: Option<&str>,
        timeout_secs: u64,
    ) -> Result<ReleaseManifest, String> {
        fetch_release_manifest(version_override, timeout_secs)
    }

    fn fetch_bytes(&mut self, url: &str, timeout_secs: u64) -> Result<Vec<u8>, String> {
        fetch_https_bytes(url, timeout_secs)
    }

    fn install_binary(&mut self, bin_bytes: &[u8]) -> Result<PathBuf, String> {
        let exe_path = std::env::current_exe()
            .map_err(|err| format!("failed to locate current executable: {err}"))?;
        let target_path = fs::canonicalize(&exe_path).unwrap_or(exe_path);
        replace_executable_atomically(&target_path, bin_bytes)?;
        Ok(target_path)
    }
}

fn run_update_with(
    check_only: bool,
    version_override: Option<&str>,
    channel: &InstallChannel,
    current_version: &str,
    target_triple: Option<&str>,
    ops: &mut impl UpdateOps,
) -> Result<String, String> {
    let normalized_override = version_override.map(str::trim).filter(|s| !s.is_empty());
    if let Some(raw) = normalized_override {
        let _ = normalize_release_tag(raw)?;
    }

    if !check_only && *channel != InstallChannel::StandaloneCli {
        let release_url = if channel.guidance_uses_release_url() {
            ops.fetch_manifest(normalized_override, 5)
                .map_or_else(|_| REPO_RELEASES_URL.to_owned(), |m| m.release_url)
        } else {
            REPO_RELEASES_URL.to_owned()
        };
        let guidance = upgrade_guidance(channel, &release_url);
        return Err(format!(
            "cannot self-update ({}); {guidance}",
            channel.display_name()
        ));
    }

    let manifest = ops.fetch_manifest(normalized_override, 15)?;
    let target_is_newer = is_newer_version(current_version, &manifest.version);
    if !target_is_newer && (check_only || normalized_override.is_none()) {
        if check_only && normalized_override.is_some() {
            return Ok(format!(
                "pace v{current_version} is already at or ahead of v{} (run `pace update --version {}` to switch).",
                manifest.version, manifest.version
            ));
        }
        return Ok(format!(
            "pace v{current_version} is already up to date (latest: v{}).",
            manifest.version
        ));
    }

    let guidance = upgrade_guidance(channel, &manifest.release_url);
    if check_only {
        return Ok(format!(
            "Update available: v{current_version} -> v{} ({})\n  channel: {}\n  next: {guidance}",
            manifest.version,
            manifest.release_url,
            channel.display_name()
        ));
    }

    let triple = target_triple.ok_or_else(|| {
        format!(
            "no prebuilt CLI archive for {}/{}; {}",
            std::env::consts::OS,
            std::env::consts::ARCH,
            manifest.release_url
        )
    })?;
    let asset = target_cli_asset(&manifest, triple).ok_or_else(|| {
        format!(
            "release {} missing CLI archive for target `{triple}`",
            manifest.tag
        )
    })?;

    let safe_tag = normalize_release_tag(&manifest.tag)?;
    validate_safe_asset_name(&asset.name)?;
    let download_url = format!(
        "https://github.com/mattpjohnston/pace/releases/download/{safe_tag}/{}",
        asset.name
    );
    let archive_bytes = ops.fetch_bytes(&download_url, 60)?;
    verify_sha256_hex(&archive_bytes, &asset.sha256)?;
    let bin_bytes = extract_pace_binary(&asset.name, &archive_bytes)?;
    let target_path = ops.install_binary(&bin_bytes)?;

    Ok(format!(
        "Updated pace v{current_version} -> v{} at {}",
        manifest.version,
        display_clean_path(&target_path)
    ))
}

/// Checks for or applies an update cleanly according to the active [`InstallChannel`].
///
/// Refuses to mutate desktop-bundled or package-manager-owned installations.
///
/// # Errors
///
/// Returns an error if version validation fails, manifest retrieval fails, checksum verification fails,
/// archive extraction fails, or the current install channel forbids self-update.
pub fn run_update(check_only: bool, version_override: Option<&str>) -> Result<String, String> {
    let channel = detect_current_install_channel();
    let triple = current_cli_target_triple(std::env::consts::OS, std::env::consts::ARCH);
    let mut ops = LiveUpdateOps;
    run_update_with(
        check_only,
        version_override,
        &channel,
        env!("CARGO_PKG_VERSION"),
        triple,
        &mut ops,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use pace_providers::update::{LinuxPkgManager, ReleaseAsset, sha256_hex};

    struct MockUpdateOps {
        manifest: Result<ReleaseManifest, String>,
        archive_bytes: Result<Vec<u8>, String>,
        target_path: PathBuf,
        manifest_calls: u32,
        byte_calls: u32,
        last_byte_url: Option<String>,
    }

    impl UpdateOps for MockUpdateOps {
        fn fetch_manifest(
            &mut self,
            _version_override: Option<&str>,
            _timeout_secs: u64,
        ) -> Result<ReleaseManifest, String> {
            self.manifest_calls += 1;
            self.manifest.clone()
        }

        fn fetch_bytes(&mut self, url: &str, _timeout_secs: u64) -> Result<Vec<u8>, String> {
            self.byte_calls += 1;
            self.last_byte_url = Some(url.to_owned());
            self.archive_bytes.clone()
        }

        fn install_binary(&mut self, bin_bytes: &[u8]) -> Result<PathBuf, String> {
            replace_executable_atomically(&self.target_path, bin_bytes)?;
            Ok(self.target_path.clone())
        }
    }

    fn make_tar_gz(entries: &[(&str, &[u8])]) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
        let src = TempDir::new()?;
        let mut names = Vec::with_capacity(entries.len());
        for (name, data) in entries {
            fs::write(src.path().join(name), data)?;
            names.push(*name);
        }
        let archive_dir = TempDir::new()?;
        let archive_path = archive_dir.path().join("test.tar.gz");
        let output = {
            #[cfg(windows)]
            {
                let sys_tar = std::env::var_os("SystemRoot")
                    .map(|root| Path::new(&root).join("System32").join("tar.exe"))
                    .filter(|path| path.is_file());
                let mut cmd = sys_tar.map_or_else(|| Command::new("tar"), Command::new);
                cmd.arg("-czf")
                    .arg(&archive_path)
                    .arg("-C")
                    .arg(src.path())
                    .args(&names);
                cmd.output()?
            }
            #[cfg(not(windows))]
            {
                Command::new("tar")
                    .arg("-czf")
                    .arg(&archive_path)
                    .arg("-C")
                    .arg(src.path())
                    .args(&names)
                    .output()?
            }
        };
        if !output.status.success() {
            return Err(format!(
                "tar -czf failed: {}",
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        Ok(fs::read(archive_path)?)
    }

    #[test]
    fn replace_executable_atomically_swaps_binary_with_exec_mode()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::new()?;
        let bin_path = dir.path().join("pace");
        fs::write(&bin_path, b"old-binary")?;

        replace_executable_atomically(&bin_path, b"new-binary-v2")?;
        assert_eq!(fs::read(&bin_path)?, b"new-binary-v2");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&bin_path)?.permissions().mode();
            assert_eq!(mode & 0o777, 0o755);
        }

        // Empty replacement must be rejected without clobbering the existing executable.
        assert!(replace_executable_atomically(&bin_path, b"").is_err());
        assert_eq!(fs::read(&bin_path)?, b"new-binary-v2");
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\C:\Users\u\pace.exe"),
            r"C:\Users\u\pace.exe"
        );
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\UNC\server\share\pace.exe"),
            r"\\server\share\pace.exe"
        );
        Ok(())
    }

    #[test]
    fn extract_pace_binary_validates_archives_and_rejects_symlinks()
    -> Result<(), Box<dyn std::error::Error>> {
        let archive_name = "pace-v1.2.0-x86_64-unknown-linux-gnu.tar.gz";
        let bin_name = if cfg!(windows) { "pace.exe" } else { "pace" };
        let valid_tar = make_tar_gz(&[(bin_name, b"elf-payload-v2"), ("README.md", b"hi")])?;
        let extracted = extract_pace_binary(archive_name, &valid_tar)?;
        assert_eq!(extracted, b"elf-payload-v2");

        let missing_bin_tar = make_tar_gz(&[("README.md", b"no-bin")])?;
        assert!(extract_pace_binary(archive_name, &missing_bin_tar).is_err());
        assert!(extract_pace_binary("../evil.tar.gz", &valid_tar).is_err());

        #[cfg(unix)]
        {
            let stage = TempDir::new()?;
            fs::write(stage.path().join("decoy.txt"), b"secret")?;
            std::os::unix::fs::symlink("decoy.txt", stage.path().join(bin_name))?;
            let out_dir = TempDir::new()?;
            let symlink_tar = out_dir.path().join("symlink.tar.gz");
            let status = Command::new("tar")
                .arg("-czf")
                .arg(&symlink_tar)
                .arg("-C")
                .arg(stage.path())
                .args(["decoy.txt", bin_name])
                .status()?;
            assert!(status.success());
            let symlink_bytes = fs::read(symlink_tar)?;
            let err = extract_pace_binary(archive_name, &symlink_bytes)
                .err()
                .unwrap_or_default();
            assert!(
                err.contains("not a regular file"),
                "expected regular-file rejection, got: {err}"
            );
        }

        Ok(())
    }

    #[test]
    fn run_update_handles_channel_refusals_check_only_and_version_validation()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::new()?;
        let target_path = dir.path().join("pace");

        let mut ops = MockUpdateOps {
            manifest: Ok(ReleaseManifest {
                schema_version: 1,
                version: "1.2.0".to_owned(),
                tag: "v1.2.0".to_owned(),
                release_url: "https://github.com/mattpjohnston/pace/releases/tag/v1.2.0".to_owned(),
                assets: vec![],
            }),
            archive_bytes: Err("unused".to_owned()),
            target_path: target_path.clone(),
            manifest_calls: 0,
            byte_calls: 0,
            last_byte_url: None,
        };

        let cargo_err = run_update_with(
            false,
            None,
            &InstallChannel::CargoInstall,
            "1.1.0",
            Some("x86_64-unknown-linux-gnu"),
            &mut ops,
        )
        .err()
        .unwrap_or_default();
        assert!(cargo_err.contains("Cargo install"));
        assert!(!cargo_err.contains("CargoInstall"));
        assert_eq!(ops.manifest_calls, 0);

        let check_msg = run_update_with(
            true,
            None,
            &InstallChannel::HomebrewFormula,
            "1.1.0",
            Some("aarch64-apple-darwin"),
            &mut ops,
        )?;
        assert!(check_msg.contains("v1.1.0 -> v1.2.0"));
        assert!(check_msg.contains("channel: Homebrew formula"));
        assert_eq!(ops.byte_calls, 0);

        let bad_ver = run_update_with(
            true,
            Some("v1/../../evil"),
            &InstallChannel::StandaloneCli,
            "1.1.0",
            Some("x86_64-unknown-linux-gnu"),
            &mut ops,
        );
        assert!(bad_ver.is_err());

        // Offline Linux system package refusal falls back cleanly to REPO_RELEASES_URL.
        let mut offline_ops = MockUpdateOps {
            manifest: Err("offline".to_owned()),
            archive_bytes: Err("unused".to_owned()),
            target_path,
            manifest_calls: 0,
            byte_calls: 0,
            last_byte_url: None,
        };
        let rpm_err = run_update_with(
            false,
            None,
            &InstallChannel::LinuxSystemPackage {
                manager: LinuxPkgManager::Rpm,
            },
            "1.1.0",
            Some("x86_64-unknown-linux-gnu"),
            &mut offline_ops,
        )
        .err()
        .unwrap_or_default();
        assert!(rpm_err.contains("RPM package"));
        assert!(rpm_err.contains(REPO_RELEASES_URL));

        // Blank --version whitespace behaves like latest (up to date when current == latest).
        let up_to_date = run_update_with(
            false,
            Some("   "),
            &InstallChannel::StandaloneCli,
            "1.2.0",
            Some("x86_64-unknown-linux-gnu"),
            &mut ops,
        )?;
        assert!(up_to_date.contains("already up to date"));
        assert_eq!(ops.byte_calls, 0);

        // --check --version for the same/older version reports current status cleanly.
        let check_pinned_same = run_update_with(
            true,
            Some("1.2.0"),
            &InstallChannel::StandaloneCli,
            "1.2.0",
            Some("x86_64-unknown-linux-gnu"),
            &mut ops,
        )?;
        assert!(check_pinned_same.contains("already at or ahead of v1.2.0"));
        assert!(!check_pinned_same.contains("Update available"));

        Ok(())
    }

    #[test]
    fn run_update_installs_standalone_tarball_after_sha256_verification()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::new()?;
        let target_path = dir.path().join("pace");
        fs::write(&target_path, b"old-pace-binary")?;

        let bin_name = if cfg!(windows) { "pace.exe" } else { "pace" };
        let archive_name = "pace-v1.2.0-x86_64-unknown-linux-gnu.tar.gz";
        let archive_bytes = make_tar_gz(&[(bin_name, b"new-pace-v1.2.0")])?;
        let digest = sha256_hex(&archive_bytes);

        let mut ops = MockUpdateOps {
            manifest: Ok(ReleaseManifest {
                schema_version: 1,
                version: "1.2.0".to_owned(),
                tag: "v1.2.0".to_owned(),
                release_url: "https://github.com/mattpjohnston/pace/releases/tag/v1.2.0".to_owned(),
                assets: vec![ReleaseAsset {
                    name: archive_name.to_owned(),
                    sha256: digest,
                    target: Some("x86_64-unknown-linux-gnu".to_owned()),
                }],
            }),
            archive_bytes: Ok(archive_bytes),
            target_path: target_path.clone(),
            manifest_calls: 0,
            byte_calls: 0,
            last_byte_url: None,
        };

        let summary = run_update_with(
            false,
            None,
            &InstallChannel::StandaloneCli,
            "1.1.0",
            Some("x86_64-unknown-linux-gnu"),
            &mut ops,
        )?;
        assert!(summary.contains("Updated pace v1.1.0 -> v1.2.0"));
        assert_eq!(fs::read(&target_path)?, b"new-pace-v1.2.0");
        assert_eq!(
            ops.last_byte_url.as_deref(),
            Some(
                "https://github.com/mattpjohnston/pace/releases/download/v1.2.0/pace-v1.2.0-x86_64-unknown-linux-gnu.tar.gz"
            )
        );
        Ok(())
    }

    #[test]
    fn run_update_sha256_mismatch_preserves_existing_binary()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDir::new()?;
        let target_path = dir.path().join("pace");
        fs::write(&target_path, b"original-pace-binary")?;

        let archive_name = "pace-v1.2.0-x86_64-unknown-linux-gnu.tar.gz";
        let archive_bytes = make_tar_gz(&[("pace", b"tampered-payload")])?;

        let mut ops = MockUpdateOps {
            manifest: Ok(ReleaseManifest {
                schema_version: 1,
                version: "1.2.0".to_owned(),
                tag: "v1.2.0".to_owned(),
                release_url: "https://github.com/mattpjohnston/pace/releases/tag/v1.2.0".to_owned(),
                assets: vec![ReleaseAsset {
                    name: archive_name.to_owned(),
                    sha256: "f".repeat(64),
                    target: Some("x86_64-unknown-linux-gnu".to_owned()),
                }],
            }),
            archive_bytes: Ok(archive_bytes),
            target_path: target_path.clone(),
            manifest_calls: 0,
            byte_calls: 0,
            last_byte_url: None,
        };

        let err = run_update_with(
            false,
            None,
            &InstallChannel::StandaloneCli,
            "1.1.0",
            Some("x86_64-unknown-linux-gnu"),
            &mut ops,
        )
        .err()
        .unwrap_or_default();
        assert!(err.contains("SHA-256 mismatch"), "unexpected err: {err}");
        assert_eq!(fs::read(&target_path)?, b"original-pace-binary");
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn extract_pace_binary_supports_windows_zip_archive() -> Result<(), Box<dyn std::error::Error>>
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let src = TempDir::new()?;
        fs::write(src.path().join("pace.exe"), b"win-exe-payload-v2")?;
        let out_dir = TempDir::new()?;
        let zip_path = out_dir
            .path()
            .join("pace-v1.2.0-x86_64-pc-windows-msvc.zip");

        let mut ps = Command::new("powershell.exe");
        ps.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Compress-Archive -LiteralPath $env:PACE_SRC -DestinationPath $env:PACE_ZIP -Force",
        ])
        .env("PACE_SRC", src.path().join("pace.exe"))
        .env("PACE_ZIP", &zip_path)
        .creation_flags(CREATE_NO_WINDOW);
        let status = ps.status()?;
        assert!(status.success());

        let zip_bytes = fs::read(&zip_path)?;
        let extracted = extract_pace_binary("pace-v1.2.0-x86_64-pc-windows-msvc.zip", &zip_bytes)?;
        assert_eq!(extracted, b"win-exe-payload-v2");
        Ok(())
    }
}
