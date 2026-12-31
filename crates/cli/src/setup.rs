pub use pace_providers::setup::{
    CLAUDE_STATUSLINE_COMMAND, ClaudeSetupOutcome, merge_claude_statusline_settings,
};
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

/// Fallback `pace-desktop` executable path emitted when no installed launcher is detected.
pub const DEFAULT_SYSTEMD_DESKTOP_BIN: &str = "/usr/bin/pace-desktop";

/// Resolved target for `pace gui`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopLaunchTarget {
    /// Direct path to the `pace-desktop` executable.
    Executable(PathBuf),
    /// macOS app bundle launch via `open -a <app_name>`.
    MacOsOpenApp { app_name: String },
}

/// Copy-paste Waybar `custom/pace` module JSONC snippet.
#[must_use]
pub const fn waybar_snippet() -> &'static str {
    r#""custom/pace": {
  "exec": "pace status --format waybar",
  "return-type": "json",
  "interval": 30,
  "tooltip": true,
  "on-click": "pace gui"
}"#
}

/// Copy-paste tmux status-right configuration snippet.
#[must_use]
pub const fn tmux_snippet() -> &'static str {
    "set -g status-interval 30\nset -g status-right '#(pace status --format tmux) | %H:%M'"
}

/// Copy-paste Starship custom prompt module snippet.
#[must_use]
pub const fn starship_snippet() -> &'static str {
    r#"[custom.pace]
command = "pace status --format starship"
when = "command -v pace >/dev/null 2>&1"
format = "[$output]($style) "
style = "dimmed white""#
}

/// Formats an executable path safely for `systemd.service(5)` / `systemd.syntax(7)` `ExecStart=`.
#[must_use]
pub fn format_systemd_exec_arg(arg: &str) -> String {
    if arg.trim().is_empty() {
        return DEFAULT_SYSTEMD_DESKTOP_BIN.to_owned();
    }

    let is_safe_unquoted = arg.starts_with('/')
        && arg.bytes().all(|b| {
            (0x21..=0x7e).contains(&b) && !matches!(b, b'"' | b'\'' | b'\\' | b';' | b'$' | b'%')
        });
    if is_safe_unquoted {
        return arg.to_owned();
    }

    let prefix = if arg.contains('$') { ":" } else { "" };
    let mut out = String::with_capacity(arg.len() + 3);
    out.push_str(prefix);
    out.push('"');
    for ch in arg.chars() {
        match ch {
            '\\' => out.push_str(r"\\"),
            '"' => out.push_str(r#"\""#),
            '%' => out.push_str("%%"),
            '\n' => out.push_str(r"\n"),
            '\r' => out.push_str(r"\r"),
            '\t' => out.push_str(r"\t"),
            ch if ch.is_ascii_control() => {
                let _ = write!(out, "\\x{:02x}", u32::from(ch));
            }
            ch => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// Copy-paste systemd user service unit for running `pace-desktop` in graphical sessions.
#[must_use]
pub fn systemd_service_unit(desktop_bin: &str) -> String {
    let exec = format_systemd_exec_arg(desktop_bin);
    format!(
        "[Unit]\n\
         Description=pace AI quota monitor tray app\n\
         PartOf=graphical-session.target\n\
         After=graphical-session.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={exec} --autostart\n\
         Restart=on-failure\n\
         RestartSec=5\n\
         \n\
         [Install]\n\
         WantedBy=graphical-session.target"
    )
}

/// Returns `true` when either `DISPLAY` or `WAYLAND_DISPLAY` is set to a non-empty value.
#[must_use]
pub fn has_linux_graphical_session(display: Option<&str>, wayland_display: Option<&str>) -> bool {
    let has_val = |v: Option<&str>| v.is_some_and(|s| !s.trim().is_empty());
    has_val(display) || has_val(wayland_display)
}

/// Resolves how `pace gui` should launch `pace-desktop`.
#[must_use]
pub fn resolve_desktop_launcher(
    env_override: Option<&str>,
    current_exe: Option<&Path>,
    path_var: Option<&OsStr>,
    home_dir: Option<&Path>,
    target_os: &str,
) -> Option<DesktopLaunchTarget> {
    if let Some(raw) = env_override.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(DesktopLaunchTarget::Executable(PathBuf::from(raw)));
    }

    let bin_name = if target_os == "windows" {
        "pace-desktop.exe"
    } else {
        "pace-desktop"
    };

    if let Some(exe) = current_exe {
        if let Some(sibling) = exe
            .parent()
            .map(|dir| dir.join(bin_name))
            .filter(|path| is_executable_file(path))
        {
            return Some(DesktopLaunchTarget::Executable(sibling));
        }
        if let Some(sibling) = std::fs::canonicalize(exe)
            .ok()
            .and_then(|canonical| canonical.parent().map(|dir| dir.join(bin_name)))
            .filter(|path| is_executable_file(path))
        {
            return Some(DesktopLaunchTarget::Executable(sibling));
        }
    }

    if target_os == "macos" {
        let system_app = Path::new("/Applications/pace.app").exists();
        let user_app = home_dir.is_some_and(|h| h.join("Applications/pace.app").exists());
        if system_app || user_app {
            return Some(DesktopLaunchTarget::MacOsOpenApp {
                app_name: "pace".to_owned(),
            });
        }
    }

    if let Some(paths) = path_var {
        for dir in std::env::split_paths(paths) {
            let candidate = dir.join(bin_name);
            if is_executable_file(&candidate) {
                return Some(DesktopLaunchTarget::Executable(candidate));
            }
        }
    }

    None
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;

    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && (meta.permissions().mode() & 0o111) != 0)
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

fn is_systemd_safe_executable_path(raw: &str) -> bool {
    let trimmed = raw.trim();
    !trimmed.is_empty()
        && is_absolute_launcher_path(trimmed)
        && !raw
            .chars()
            .any(|ch| ch.is_ascii_control() || matches!(ch, '"' | '\'' | '\\'))
}

fn is_pace_appimage_basename(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(OsStr::to_str) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    let Some(stem) = lower.strip_suffix(".appimage") else {
        return false;
    };
    if stem == "pace" {
        return true;
    }
    stem.strip_prefix("pace")
        .is_some_and(|rest| rest.starts_with(['_', '-', '.']))
}

fn resolve_systemd_candidate_path(path: PathBuf) -> Option<PathBuf> {
    let abs = if path.is_absolute() {
        path
    } else {
        std::fs::canonicalize(&path).ok()?
    };
    let text = abs.to_str()?;
    is_systemd_safe_executable_path(text).then_some(abs)
}

fn is_absolute_launcher_path(raw: &str) -> bool {
    raw.starts_with('/') || Path::new(raw).is_absolute()
}

fn resolve_pace_appimage(
    appimage_env: Option<&str>,
    appdir_env: Option<&Path>,
    current_exe: Option<&Path>,
) -> Option<PathBuf> {
    let raw = appimage_env?;
    if !is_systemd_safe_executable_path(raw) {
        return None;
    }
    let trimmed = raw.trim();

    if let Some(appdir) = appdir_env.filter(|dir| !dir.as_os_str().is_empty()) {
        let exe = current_exe?;
        let matches_appdir = exe.starts_with(appdir)
            || std::fs::canonicalize(exe).is_ok_and(|canonical_exe| {
                canonical_exe.starts_with(appdir)
                    || std::fs::canonicalize(appdir)
                        .is_ok_and(|canonical_dir| canonical_exe.starts_with(&canonical_dir))
            });
        return matches_appdir.then(|| PathBuf::from(trimmed));
    }

    is_pace_appimage_basename(Path::new(trimmed)).then(|| PathBuf::from(trimmed))
}

/// Resolves the `pace-desktop` launcher path for `pace setup --systemd`.
#[must_use]
pub fn resolve_systemd_desktop_launcher(
    env_override: Option<&str>,
    appimage_env: Option<&str>,
    appdir_env: Option<&Path>,
    current_exe: Option<&Path>,
    path_var: Option<&OsStr>,
) -> PathBuf {
    if let Some(raw) = env_override
        && is_systemd_safe_executable_path(raw)
    {
        return PathBuf::from(raw.trim());
    }

    if let Some(appimage) = resolve_pace_appimage(appimage_env, appdir_env, current_exe) {
        return appimage;
    }

    if let Some(exe) = current_exe {
        if let Some(sibling) = exe
            .parent()
            .map(|dir| dir.join("pace-desktop"))
            .filter(|path| is_executable_file(path))
            .and_then(resolve_systemd_candidate_path)
        {
            return sibling;
        }
        if let Some(sibling) = std::fs::canonicalize(exe)
            .ok()
            .and_then(|canonical| canonical.parent().map(|dir| dir.join("pace-desktop")))
            .filter(|path| is_executable_file(path))
            .and_then(resolve_systemd_candidate_path)
        {
            return sibling;
        }
    }

    if let Some(paths) = path_var {
        for dir in std::env::split_paths(paths) {
            let candidate = dir.join("pace-desktop");
            if is_executable_file(&candidate)
                && let Some(valid) = resolve_systemd_candidate_path(candidate)
            {
                return valid;
            }
        }
    }

    PathBuf::from(DEFAULT_SYSTEMD_DESKTOP_BIN)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn merge_claude_creates_new_settings_when_missing() -> Result<(), String> {
        let out = merge_claude_statusline_settings(None, CLAUDE_STATUSLINE_COMMAND, false)?;
        let ClaudeSetupOutcome::Updated { settings_json } = out else {
            return Err(format!("expected Updated, got {out:?}"));
        };
        let parsed: Value = serde_json::from_str(&settings_json).map_err(|e| e.to_string())?;
        assert_eq!(parsed["statusLine"]["type"], "command");
        assert_eq!(parsed["statusLine"]["command"], CLAUDE_STATUSLINE_COMMAND);
        Ok(())
    }

    #[test]
    fn merge_claude_preserves_keys_and_is_idempotent() -> Result<(), String> {
        let existing = r#"{"theme":"dark","permissions":{"allow":["Read"]}}"#;
        let out =
            merge_claude_statusline_settings(Some(existing), CLAUDE_STATUSLINE_COMMAND, false)?;
        let ClaudeSetupOutcome::Updated { settings_json } = out else {
            return Err(format!("expected Updated, got {out:?}"));
        };
        let parsed: Value = serde_json::from_str(&settings_json).map_err(|e| e.to_string())?;
        assert_eq!(parsed["theme"], "dark");
        assert_eq!(parsed["permissions"]["allow"][0], "Read");
        assert_eq!(parsed["statusLine"]["command"], CLAUDE_STATUSLINE_COMMAND);

        let second = merge_claude_statusline_settings(
            Some(&settings_json),
            CLAUDE_STATUSLINE_COMMAND,
            false,
        )?;
        assert_eq!(second, ClaudeSetupOutcome::AlreadyConfigured);
        Ok(())
    }

    #[test]
    fn merge_claude_detects_conflict_and_allows_force() -> Result<(), String> {
        let existing = r#"{"theme":"light","statusLine":{"type":"command","command":"my-bar"}}"#;
        let first =
            merge_claude_statusline_settings(Some(existing), CLAUDE_STATUSLINE_COMMAND, false)?;
        assert_eq!(
            first,
            ClaudeSetupOutcome::Conflict {
                existing_command: "my-bar".to_owned(),
            }
        );

        let forced =
            merge_claude_statusline_settings(Some(existing), CLAUDE_STATUSLINE_COMMAND, true)?;
        let ClaudeSetupOutcome::Updated { settings_json } = forced else {
            return Err(format!("expected Updated on force, got {forced:?}"));
        };
        let parsed: Value = serde_json::from_str(&settings_json).map_err(|e| e.to_string())?;
        assert_eq!(parsed["theme"], "light");
        assert_eq!(parsed["statusLine"]["command"], CLAUDE_STATUSLINE_COMMAND);
        Ok(())
    }

    #[test]
    fn merge_claude_rejects_invalid_or_non_object_json() {
        assert!(
            merge_claude_statusline_settings(Some("{not valid"), CLAUDE_STATUSLINE_COMMAND, false)
                .is_err()
        );
        assert!(
            merge_claude_statusline_settings(Some("[1, 2]"), CLAUDE_STATUSLINE_COMMAND, false)
                .is_err()
        );
    }

    fn write_test_exec(path: &Path) -> Result<(), std::io::Error> {
        fs::write(path, b"")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
        }
        Ok(())
    }

    #[test]
    fn resolve_desktop_launcher_prefers_override_then_sibling_then_path()
    -> Result<(), std::io::Error> {
        assert_eq!(
            resolve_desktop_launcher(Some(" /opt/pace/pace-desktop "), None, None, None, "linux"),
            Some(DesktopLaunchTarget::Executable(PathBuf::from(
                "/opt/pace/pace-desktop"
            )))
        );

        let tmp = TempDir::new()?;
        let bin_dir = tmp.path().join("bin");
        let path_dir = tmp.path().join("pathdir");
        fs::create_dir_all(&bin_dir)?;
        fs::create_dir_all(&path_dir)?;

        let cli_exe = bin_dir.join("pace");
        let sibling_desktop = bin_dir.join("pace-desktop");
        write_test_exec(&cli_exe)?;
        write_test_exec(&sibling_desktop)?;

        assert_eq!(
            resolve_desktop_launcher(None, Some(&cli_exe), None, None, "linux"),
            Some(DesktopLaunchTarget::Executable(sibling_desktop.clone()))
        );

        fs::remove_file(&sibling_desktop)?;
        let path_desktop = path_dir.join("pace-desktop");
        write_test_exec(&path_desktop)?;

        assert_eq!(
            resolve_desktop_launcher(
                None,
                Some(&cli_exe),
                Some(path_dir.as_os_str()),
                None,
                "linux"
            ),
            Some(DesktopLaunchTarget::Executable(path_desktop))
        );

        assert_eq!(
            resolve_desktop_launcher(None, Some(&cli_exe), None, None, "linux"),
            None
        );

        let mac_app_dir = tmp.path().join("Applications/pace.app");
        fs::create_dir_all(&mac_app_dir)?;
        assert_eq!(
            resolve_desktop_launcher(None, None, None, Some(tmp.path()), "macos"),
            Some(DesktopLaunchTarget::MacOsOpenApp {
                app_name: "pace".to_owned(),
            })
        );

        Ok(())
    }

    #[test]
    fn linux_graphical_session_checks_display_and_wayland() {
        assert!(!has_linux_graphical_session(None, None));
        assert!(!has_linux_graphical_session(Some(""), Some("   ")));
        assert!(has_linux_graphical_session(Some(":0"), None));
        assert!(has_linux_graphical_session(None, Some("wayland-0")));
    }

    #[test]
    fn snippets_contain_expected_commands() {
        assert!(waybar_snippet().contains("pace status --format waybar"));
        assert!(tmux_snippet().contains("pace status --format tmux"));
        assert!(starship_snippet().contains("pace status --format starship"));
        assert!(
            systemd_service_unit("/usr/bin/pace-desktop")
                .contains("ExecStart=/usr/bin/pace-desktop --autostart")
        );
    }

    #[test]
    fn resolve_systemd_desktop_launcher_precedence_and_symlink_sibling()
    -> Result<(), std::io::Error> {
        let tmp = TempDir::new()?;
        let opt_bin = tmp.path().join("opt/pace/bin");
        let path_dir = tmp.path().join("path-bin");
        fs::create_dir_all(&opt_bin)?;
        fs::create_dir_all(&path_dir)?;

        let real_cli = opt_bin.join("pace");
        let sibling_desktop = opt_bin.join("pace-desktop");
        let path_desktop = path_dir.join("pace-desktop");
        write_test_exec(&real_cli)?;
        write_test_exec(&sibling_desktop)?;
        write_test_exec(&path_desktop)?;

        assert_eq!(
            resolve_systemd_desktop_launcher(
                Some(" /custom/pace-desktop "),
                Some("/apps/Pace_1.6.0.AppImage"),
                None,
                Some(&real_cli),
                Some(path_dir.as_os_str()),
            ),
            PathBuf::from("/custom/pace-desktop")
        );
        assert_eq!(
            resolve_systemd_desktop_launcher(
                None,
                Some("/apps/Pace_1.6.0.AppImage"),
                None,
                Some(&real_cli),
                Some(path_dir.as_os_str()),
            ),
            PathBuf::from("/apps/Pace_1.6.0.AppImage")
        );
        assert_eq!(
            resolve_systemd_desktop_launcher(
                None,
                Some("/apps/custom-bundle.AppImage"),
                Some(&opt_bin),
                Some(&real_cli),
                Some(path_dir.as_os_str()),
            ),
            PathBuf::from("/apps/custom-bundle.AppImage")
        );
        assert_eq!(
            resolve_systemd_desktop_launcher(
                None,
                None,
                None,
                Some(&real_cli),
                Some(path_dir.as_os_str()),
            ),
            sibling_desktop
        );

        #[cfg(unix)]
        {
            let link_dir = tmp.path().join("usr-local-bin");
            fs::create_dir_all(&link_dir)?;
            let symlink_cli = link_dir.join("pace");
            std::os::unix::fs::symlink(&real_cli, &symlink_cli)?;
            let canonical_sibling = fs::canonicalize(&sibling_desktop)?;
            assert_eq!(
                resolve_systemd_desktop_launcher(
                    None,
                    None,
                    None,
                    Some(&symlink_cli),
                    Some(path_dir.as_os_str()),
                ),
                canonical_sibling
            );
        }

        fs::remove_file(&sibling_desktop)?;
        assert_eq!(
            resolve_systemd_desktop_launcher(
                None,
                None,
                None,
                Some(&real_cli),
                Some(path_dir.as_os_str()),
            ),
            path_desktop
        );
        assert_eq!(
            resolve_systemd_desktop_launcher(None, None, None, Some(&real_cli), None),
            PathBuf::from(DEFAULT_SYSTEMD_DESKTOP_BIN)
        );
        Ok(())
    }

    #[test]
    fn resolve_systemd_desktop_launcher_ignores_unrelated_appimage() -> Result<(), std::io::Error> {
        let tmp = TempDir::new()?;
        let path_dir = tmp.path().join("path-bin");
        let appdir = tmp.path().join("mount-pace");
        let other_appdir = tmp.path().join("mount-other");
        let bin_dir = tmp.path().join("usr-bin");
        fs::create_dir_all(&path_dir)?;
        fs::create_dir_all(&appdir)?;
        fs::create_dir_all(&other_appdir)?;
        fs::create_dir_all(&bin_dir)?;

        let standalone_cli = bin_dir.join("pace");
        let path_desktop = path_dir.join("pace-desktop");
        write_test_exec(&standalone_cli)?;
        write_test_exec(&path_desktop)?;

        for unrelated in [
            "/home/user/Terminal.AppImage",
            "/home/user/Workspace.AppImage",
            "/home/user/Space.AppImage",
            "/home/user/pace-apps/Terminal.AppImage",
            "/home/user/pace-apps/OtherApp.AppImage",
        ] {
            assert_eq!(
                resolve_systemd_desktop_launcher(
                    None,
                    Some(unrelated),
                    None,
                    Some(&standalone_cli),
                    Some(path_dir.as_os_str()),
                ),
                path_desktop,
                "expected unrelated APPIMAGE {unrelated:?} to fall through"
            );
        }
        assert_eq!(
            resolve_systemd_desktop_launcher(
                None,
                Some("/home/user/Terminal.AppImage"),
                Some(&other_appdir),
                Some(&standalone_cli),
                Some(path_dir.as_os_str()),
            ),
            path_desktop
        );
        assert_eq!(
            resolve_systemd_desktop_launcher(
                None,
                Some("/home/user/Pace_1.6.0.AppImage"),
                Some(&other_appdir),
                Some(&standalone_cli),
                None,
            ),
            PathBuf::from(DEFAULT_SYSTEMD_DESKTOP_BIN)
        );
        assert_eq!(
            resolve_systemd_desktop_launcher(
                None,
                Some("/home/user/Pace_1.6.0.AppImage"),
                Some(&appdir),
                None,
                None,
            ),
            PathBuf::from(DEFAULT_SYSTEMD_DESKTOP_BIN)
        );
        assert_eq!(
            resolve_systemd_desktop_launcher(
                None,
                Some("/home/user/pace.AppImage"),
                None,
                Some(&standalone_cli),
                Some(path_dir.as_os_str()),
            ),
            PathBuf::from("/home/user/pace.AppImage")
        );

        #[cfg(unix)]
        {
            let inner_cli = appdir.join("pace");
            let linked_cli = bin_dir.join("pace-link");
            fs::write(&inner_cli, b"")?;
            std::os::unix::fs::symlink(&inner_cli, &linked_cli)?;
            assert_eq!(
                resolve_systemd_desktop_launcher(
                    None,
                    Some("/home/user/App.AppImage"),
                    Some(&appdir),
                    Some(&linked_cli),
                    Some(path_dir.as_os_str()),
                ),
                PathBuf::from("/home/user/App.AppImage")
            );
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn resolve_systemd_desktop_launcher_skips_non_exec_and_unsafe_candidates()
    -> Result<(), std::io::Error> {
        let tmp = TempDir::new()?;
        let bin_dir = tmp.path().join("usr-bin");
        let non_exec_dir = tmp.path().join("non-exec-bin");
        let exec_dir = tmp.path().join("exec-bin");
        let unsafe_dir = tmp.path().join("jo's apps");
        fs::create_dir_all(&bin_dir)?;
        fs::create_dir_all(&non_exec_dir)?;
        fs::create_dir_all(&exec_dir)?;
        fs::create_dir_all(&unsafe_dir)?;

        let standalone_cli = bin_dir.join("pace");
        let non_exec_desktop = non_exec_dir.join("pace-desktop");
        let exec_desktop = exec_dir.join("pace-desktop");
        let unsafe_desktop = unsafe_dir.join("pace-desktop");
        write_test_exec(&standalone_cli)?;
        fs::write(&non_exec_desktop, b"")?;
        write_test_exec(&exec_desktop)?;
        write_test_exec(&unsafe_desktop)?;

        let combined_path =
            std::env::join_paths([&non_exec_dir, &exec_dir]).map_err(std::io::Error::other)?;
        assert_eq!(
            resolve_systemd_desktop_launcher(
                None,
                None,
                None,
                Some(&standalone_cli),
                Some(&combined_path),
            ),
            exec_desktop
        );

        let unsafe_then_safe =
            std::env::join_paths([&unsafe_dir, &exec_dir]).map_err(std::io::Error::other)?;
        assert_eq!(
            resolve_systemd_desktop_launcher(
                None,
                None,
                None,
                Some(&standalone_cli),
                Some(&unsafe_then_safe),
            ),
            exec_desktop
        );
        Ok(())
    }

    #[test]
    fn resolve_systemd_desktop_launcher_rejects_unsafe_env_overrides() -> Result<(), std::io::Error>
    {
        let tmp = TempDir::new()?;
        let path_dir = tmp.path().join("path-bin");
        let bin_dir = tmp.path().join("usr-bin");
        fs::create_dir_all(&path_dir)?;
        fs::create_dir_all(&bin_dir)?;

        let standalone_cli = bin_dir.join("pace");
        let path_desktop = path_dir.join("pace-desktop");
        write_test_exec(&standalone_cli)?;
        write_test_exec(&path_desktop)?;

        for bad in [
            "",
            "   \t  ",
            "./pace-desktop",
            "bin/pace-desktop",
            "pace.AppImage",
            "/opt/jo's apps/pace-desktop",
            "/opt/a\"b/pace-desktop",
            "/opt/a\\b/pace-desktop",
            "/opt/a\tb/pace-desktop",
            "/opt/a\x1bb/pace-desktop",
            "/opt/a\x7fb/pace-desktop",
            "/opt/pace\nExecStartPost=/tmp/pwn",
            "/opt/pace\n",
            "/opt/pace\r/bin",
            "/opt/pace\0/bin",
        ] {
            assert_eq!(
                resolve_systemd_desktop_launcher(
                    Some(bad),
                    None,
                    None,
                    Some(&standalone_cli),
                    Some(path_dir.as_os_str()),
                ),
                path_desktop,
                "expected unsafe PACE_DESKTOP_BIN {bad:?} to fall through"
            );
            assert_eq!(
                resolve_systemd_desktop_launcher(
                    None,
                    Some(bad),
                    None,
                    Some(&standalone_cli),
                    Some(path_dir.as_os_str()),
                ),
                path_desktop,
                "expected unsafe APPIMAGE {bad:?} to fall through"
            );
        }
        Ok(())
    }

    #[test]
    fn format_systemd_exec_arg_escapes_and_systemd_unit_blocks_injection() {
        assert_eq!(
            format_systemd_exec_arg("/usr/bin/pace-desktop"),
            "/usr/bin/pace-desktop"
        );
        assert_eq!(
            format_systemd_exec_arg("/opt/my pace/pace-desktop"),
            "\"/opt/my pace/pace-desktop\""
        );
        assert_eq!(
            format_systemd_exec_arg("/opt/a\"b\\c%u$HOME;d'e/pace-desktop"),
            r#":"/opt/a\"b\\c%%u$HOME;d'e/pace-desktop""#
        );
        assert_eq!(
            format_systemd_exec_arg("/opt/pace$1/pace-desktop"),
            r#":"/opt/pace$1/pace-desktop""#
        );

        for prefixed in [
            "-/usr/bin/pace-desktop",
            "+/usr/bin/pace-desktop",
            "@/usr/bin/pace-desktop",
            "!/usr/bin/pace-desktop",
            ":/usr/bin/pace-desktop",
            "pace-desktop",
        ] {
            assert_eq!(format_systemd_exec_arg(prefixed), format!("\"{prefixed}\""));
        }

        assert_eq!(
            format_systemd_exec_arg("/opt/a\rb\tc\0d\x1be\x7f"),
            r#""/opt/a\rb\tc\x00d\x1be\x7f""#
        );
        assert_eq!(
            format_systemd_exec_arg("/home/josé/アプリ/pace-desktop"),
            "\"/home/josé/アプリ/pace-desktop\""
        );
        assert_eq!(format_systemd_exec_arg(""), DEFAULT_SYSTEMD_DESKTOP_BIN);
        assert_eq!(
            format_systemd_exec_arg("  \t  "),
            DEFAULT_SYSTEMD_DESKTOP_BIN
        );

        let injected = systemd_service_unit("/opt/pace\nExecStartPost=/tmp/pwn");
        let exec_lines: Vec<&str> = injected
            .lines()
            .filter(|line| line.starts_with("ExecStart"))
            .collect();
        assert_eq!(
            exec_lines,
            vec![r#"ExecStart="/opt/pace\nExecStartPost=/tmp/pwn" --autostart"#]
        );
    }
}
