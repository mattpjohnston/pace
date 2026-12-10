use serde_json::Value;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Command installed into Claude Code's `statusLine` hook by `pace setup --claude`.
pub const CLAUDE_STATUSLINE_COMMAND: &str = "pace hook claude-statusline";

/// Outcome of merging `pace` into Claude Code's `~/.claude/settings.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaudeSetupOutcome {
    /// Settings file was created or updated with the `statusLine` hook.
    Updated { settings_json: String },
    /// Settings file already contains the `pace hook claude-statusline` hook.
    AlreadyConfigured,
    /// Settings file already configures a different `statusLine` command and `--force` was not passed.
    Conflict { existing_command: String },
}

/// Resolved target for `pace gui`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopLaunchTarget {
    /// Direct path to the `pace-desktop` executable.
    Executable(PathBuf),
    /// macOS app bundle launch via `open -a <app_name>`.
    MacOsOpenApp { app_name: String },
}

fn extract_existing_statusline_command(val: &Value) -> String {
    if let Some(cmd) = val.get("command").and_then(Value::as_str) {
        return cmd.to_owned();
    }
    if let Some(cmd) = val.as_str() {
        return cmd.to_owned();
    }
    val.to_string()
}

fn is_pace_statusline(val: &Value, pace_cmd: &str) -> bool {
    let kind_ok = val.get("type").and_then(Value::as_str) == Some("command");
    let cmd_ok = val
        .get("command")
        .and_then(Value::as_str)
        .is_some_and(|cmd| cmd.trim() == pace_cmd);
    kind_ok && cmd_ok
}

/// Safely merges `pace hook claude-statusline` into Claude Code's `settings.json` content.
///
/// Preserves all existing keys. Returns [`ClaudeSetupOutcome::Conflict`] if an existing
/// non-`pace` `statusLine` is configured and `force` is `false`.
///
/// # Errors
///
/// Returns an error string if `existing_json` is invalid JSON, not a JSON object,
/// or serialization fails.
pub fn merge_claude_statusline_settings(
    existing_json: Option<&str>,
    pace_cmd: &str,
    force: bool,
) -> Result<ClaudeSetupOutcome, String> {
    let mut root = match existing_json.map(str::trim).filter(|s| !s.is_empty()) {
        None => serde_json::Map::new(),
        Some(raw) => {
            let parsed: Value = serde_json::from_str(raw)
                .map_err(|err| format!("invalid Claude settings JSON: {err}"))?;
            match parsed {
                Value::Object(map) => map,
                _ => return Err("Claude settings JSON root must be a JSON object".to_owned()),
            }
        }
    };

    if let Some(existing_sl) = root.get("statusLine") {
        if is_pace_statusline(existing_sl, pace_cmd) {
            return Ok(ClaudeSetupOutcome::AlreadyConfigured);
        }
        if !force {
            return Ok(ClaudeSetupOutcome::Conflict {
                existing_command: extract_existing_statusline_command(existing_sl),
            });
        }
    }

    root.insert(
        "statusLine".to_owned(),
        serde_json::json!({
            "type": "command",
            "command": pace_cmd,
        }),
    );

    let mut encoded = serde_json::to_string_pretty(&Value::Object(root))
        .map_err(|err| format!("failed to serialize settings JSON: {err}"))?;
    encoded.push('\n');
    Ok(ClaudeSetupOutcome::Updated {
        settings_json: encoded,
    })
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

/// Copy-paste systemd user service unit for running `pace-desktop` in graphical sessions.
#[must_use]
pub fn systemd_service_unit(desktop_bin: &str) -> String {
    format!(
        "[Unit]\n\
         Description=pace AI quota monitor tray app\n\
         PartOf=graphical-session.target\n\
         After=graphical-session.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={desktop_bin}\n\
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

    if let Some(dir) = current_exe.and_then(Path::parent) {
        let sibling = dir.join(bin_name);
        if sibling.is_file() {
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
            if candidate.is_file() {
                return Some(DesktopLaunchTarget::Executable(candidate));
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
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
        fs::write(&cli_exe, b"")?;
        fs::write(&sibling_desktop, b"")?;

        assert_eq!(
            resolve_desktop_launcher(None, Some(&cli_exe), None, None, "linux"),
            Some(DesktopLaunchTarget::Executable(sibling_desktop.clone()))
        );

        fs::remove_file(&sibling_desktop)?;
        let path_desktop = path_dir.join("pace-desktop");
        fs::write(&path_desktop, b"")?;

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
        assert!(systemd_service_unit("/usr/bin/pace-desktop").contains("/usr/bin/pace-desktop"));
    }
}
