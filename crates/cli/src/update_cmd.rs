use pace_providers::update::{
    InstallChannel, current_cli_target_triple, detect_current_install_channel, fetch_https_bytes,
    fetch_release_manifest, is_newer_version, target_cli_asset, upgrade_guidance,
    verify_sha256_hex,
};
use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::process::Command;
use tempfile::TempDir;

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
        tmp.persist(exe_path)
            .map_err(|err| format!("failed to replace {}: {}", exe_path.display(), err.error))?;
    }

    #[cfg(windows)]
    {
        let new_path = parent.join(".pace.exe.new");
        let old_path = parent.join(".pace.exe.old");
        let _ = fs::remove_file(&old_path);
        {
            let mut file = fs::File::create(&new_path).map_err(|err| err.to_string())?;
            file.write_all(new_binary_bytes)
                .map_err(|err| err.to_string())?;
            file.sync_all().map_err(|err| err.to_string())?;
        }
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

fn validate_safe_asset_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return Err(format!(
            "unsafe archive filename in release manifest: `{name}`"
        ));
    }
    Ok(())
}

fn extract_pace_binary(archive_name: &str, archive_bytes: &[u8]) -> Result<Vec<u8>, String> {
    validate_safe_asset_name(archive_name)?;
    let tmp = TempDir::new().map_err(|err| err.to_string())?;
    let archive_path = tmp.path().join(archive_name);
    fs::write(&archive_path, archive_bytes).map_err(|err| err.to_string())?;

    let extract_flag = if archive_name.to_ascii_lowercase().ends_with(".tar.gz") {
        "-xzf"
    } else {
        "-xf"
    };
    let output = Command::new("tar")
        .arg(extract_flag)
        .arg(&archive_path)
        .arg("-C")
        .arg(tmp.path())
        .output()
        .map_err(|err| format!("failed to extract archive: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("archive extraction failed: {}", stderr.trim()));
    }

    let bin_name = if cfg!(windows) { "pace.exe" } else { "pace" };
    let bin_path = tmp.path().join(bin_name);
    fs::read(&bin_path).map_err(|err| format!("extracted archive missing `{bin_name}`: {err}"))
}

/// Checks for or applies an update cleanly according to the active [`InstallChannel`].
///
/// Refuses to mutate desktop-bundled or package-manager-owned installations.
///
/// # Errors
///
/// Returns an error if manifest retrieval fails, checksum verification fails,
/// archive extraction fails, or the current install channel forbids self-update.
pub fn run_update(check_only: bool, version_override: Option<&str>) -> Result<String, String> {
    let channel = detect_current_install_channel();
    if !check_only && channel != InstallChannel::StandaloneCli {
        let release_url = fetch_release_manifest(version_override, 5).map_or_else(
            |_| "https://github.com/mattpjohnston/pace/releases".to_owned(),
            |m| m.release_url,
        );
        let guidance = upgrade_guidance(&channel, &release_url);
        return Err(format!(
            "cannot self-update this install ({channel:?}); {guidance}"
        ));
    }

    let current = env!("CARGO_PKG_VERSION");
    let manifest = fetch_release_manifest(version_override, 15)?;

    let needs_update = version_override.is_some() || is_newer_version(current, &manifest.version);
    if !needs_update {
        return Ok(format!(
            "pace v{current} is already up to date (latest: v{}).",
            manifest.version
        ));
    }

    let guidance = upgrade_guidance(&channel, &manifest.release_url);
    if check_only {
        return Ok(format!(
            "Update available: v{current} -> v{} ({})\n  channel: {:?}\n  next: {guidance}",
            manifest.version, manifest.release_url, channel
        ));
    }

    let triple = current_cli_target_triple(std::env::consts::OS, std::env::consts::ARCH)
        .ok_or_else(|| {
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

    let download_url = format!(
        "https://github.com/mattpjohnston/pace/releases/download/{}/{}",
        manifest.tag, asset.name
    );
    let archive_bytes = fetch_https_bytes(&download_url, 60)?;
    verify_sha256_hex(&archive_bytes, &asset.sha256)?;
    let bin_bytes = extract_pace_binary(&asset.name, &archive_bytes)?;

    let exe_path = std::env::current_exe()
        .map_err(|err| format!("failed to locate current executable: {err}"))?;
    let target_path = fs::canonicalize(&exe_path).unwrap_or(exe_path);
    replace_executable_atomically(&target_path, &bin_bytes)?;

    Ok(format!(
        "Updated pace v{current} -> v{} at {}",
        manifest.version,
        target_path.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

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
        Ok(())
    }

    #[test]
    fn validate_safe_asset_name_rejects_path_traversal() {
        assert!(validate_safe_asset_name("pace-v1.2.0-x86_64-unknown-linux-gnu.tar.gz").is_ok());
        assert!(validate_safe_asset_name("../pace.tar.gz").is_err());
        assert!(validate_safe_asset_name("dir/pace.tar.gz").is_err());
        assert!(validate_safe_asset_name("").is_err());
    }
}
