use pace_core::ProviderId;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::ffi::OsStr;
use std::fs;
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;
use ts_rs::TS;

/// Command installed into Claude Code's `statusLine` hook by `pace setup --claude` and desktop onboarding.
pub const CLAUDE_STATUSLINE_COMMAND: &str = "pace hook claude-statusline";

const CLAUDE_HOOK_SUFFIX: &str = " hook claude-statusline";

/// Status of Claude Code's `statusLine` hook inside `~/.claude/settings.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ClaudeHookStatus {
    /// `~/.claude/settings.json` invokes `pace hook claude-statusline`.
    Configured,
    /// `~/.claude/settings.json` is absent or defines no `statusLine` command.
    NotConfigured,
    /// `~/.claude/settings.json` defines another `statusLine` command.
    Conflict {
        /// Existing command configured in `statusLine`.
        existing_command: String,
    },
    /// `~/.claude/settings.json` could not be read or parsed as a JSON object.
    Error {
        /// Diagnostic failure message.
        reason: String,
    },
}

/// Availability of the `pace` CLI binary on `PATH` and macOS app bundle symlink target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CliLinkStatus {
    /// `pace` executable is already reachable on `PATH`.
    Installed {
        /// Resolved executable path found on `PATH`.
        path: String,
    },
    /// Running from a bundled macOS app whose CLI is not yet on `PATH`.
    Installable {
        /// Destination symlink path that 1-click CLI installation will target.
        target_path: String,
    },
    /// Either non-macOS or no separate bundled `pace` CLI sibling was found.
    NotApplicable,
}

/// Connection state for an isolated in-app `WebView` provider connector.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WebConnectorState {
    /// No isolated web session is connected.
    Disconnected,
    /// Interactive login `WebView` is open waiting for sign-in completion.
    SigningIn,
    /// Isolated web session is connected and capturing non-secret usage telemetry.
    Connected {
        /// UNIX timestamp of the most recent captured telemetry, if available.
        last_sync_unix: Option<u64>,
        /// Optional sanitized status note (for example when a web UI lacks numeric meters).
        note: Option<String>,
    },
    /// Session requires user sign-in or challenge completion.
    NeedsAttention {
        /// Sanitized diagnostic message shown to the user.
        reason: String,
        /// Typed attention classification so cleanup errors never prompt Reconnect.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[ts(optional)]
        attention_kind: Option<crate::web_telemetry::WebAttentionKind>,
    },
}

/// Status summary for one web-session provider connector surfaced in setup & onboarding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct WebConnectorStatus {
    /// Target Tier-1 provider identifier.
    pub provider: ProviderId,
    /// Human-readable provider label (e.g. `"Claude Pro"`).
    pub display_name: String,
    /// Target site origin shown in settings (e.g. `"claude.ai"`).
    pub site_label: String,
    /// Whether a hidden background sync is currently in flight.
    #[serde(default)]
    pub syncing: bool,
    /// Current connector state.
    pub state: WebConnectorState,
}

/// Aggregated desktop onboarding and local setup status returned to the GUI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SetupStatus {
    /// Whether `pace` is registered to launch at login via the OS autostart mechanism.
    pub launch_at_login: bool,
    /// Whether querying/toggling OS autostart succeeded in this desktop session.
    pub launch_at_login_supported: bool,
    /// Whether Claude Code artifacts (`~/.claude` or `claude` binary) were detected locally.
    pub claude_detected: bool,
    /// Status of `~/.claude/settings.json`'s `statusLine` hook.
    pub claude_hook: ClaudeHookStatus,
    /// Whether the bundled `pace` CLI is already on `PATH` or installable as a symlink.
    pub cli_link: CliLinkStatus,
    /// Isolated in-app `WebView` connector states for supported non-CLI web accounts.
    pub web_connectors: Vec<WebConnectorStatus>,
}

/// Result returned by desktop setup actions (`set_launch_at_login`, `connect_claude_code`, `install_macos_cli`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct SetupActionResult {
    /// `true` when the requested action succeeded or was already satisfied.
    pub ok: bool,
    /// Human-readable status summary for inline UI feedback.
    pub message: String,
    /// Updated [`SetupStatus`] snapshot after the action.
    pub status: SetupStatus,
}

/// Mode controlling how `pace` installs its `statusLine` hook into `~/.claude/settings.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaudeHookInstallMode {
    /// Fail with [`ClaudeSetupOutcome::Conflict`] if another `statusLine` command exists.
    Safe,
    /// Preserve an existing `statusLine` command by wrapping it with `pace hook claude-statusline --chain`.
    Chain,
    /// Replace any existing `statusLine` command with `pace hook claude-statusline`.
    Replace,
}

/// Pure outcome of merging `pace` into Claude Code's `settings.json` content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaudeSetupOutcome {
    /// Settings JSON was created or updated with the `statusLine` hook.
    Updated {
        /// Pretty-printed JSON content ready to persist atomically.
        settings_json: String,
    },
    /// Settings JSON already configures a `pace` `statusLine` command.
    AlreadyConfigured,
    /// Settings JSON configures a different `statusLine` command and `force` was `false`.
    Conflict {
        /// Existing `statusLine` command string.
        existing_command: String,
    },
}

/// Filesystem outcome of installing `pace`'s `statusLine` hook at `~/.claude/settings.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaudeHookInstallResult {
    /// Settings file was created or updated on disk.
    Updated {
        /// Path to the updated `settings.json`.
        path: PathBuf,
    },
    /// Settings file already contained `pace hook claude-statusline`.
    AlreadyConfigured {
        /// Path to the existing `settings.json`.
        path: PathBuf,
    },
    /// Settings file contained another `statusLine` command and `force` was `false`.
    Conflict {
        /// Path to the existing `settings.json`.
        path: PathBuf,
        /// Existing command configured in `statusLine`.
        existing_command: String,
    },
}

fn parse_unwrapped_pace_executable(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(inner) = trimmed
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
    {
        if inner.is_empty() || inner.contains(['\'', '\n', '\r']) {
            return None;
        }
        return Some(inner);
    }
    if let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        if inner.is_empty() || inner.contains(['"', '$', '`', '\\', '\n', '\r']) {
            return None;
        }
        return Some(inner);
    }
    if trimmed.chars().any(|c| {
        c.is_whitespace()
            || matches!(
                c,
                ';' | '&' | '|' | '$' | '`' | '(' | ')' | '<' | '>' | '\'' | '"'
            )
    }) {
        return None;
    }
    Some(trimmed)
}

/// Encodes a chained Claude `statusLine` command as lowercase hex (`[0-9a-f]`) so it passes
/// verbatim through Git Bash, PowerShell, and `cmd.exe` without outer-shell quoting conflicts.
#[must_use]
pub fn encode_chain_hex(raw: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(raw.len().saturating_mul(2));
    for byte in raw.as_bytes() {
        out.push(HEX[usize::from(byte >> 4)] as char);
        out.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    out
}

const fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Decodes and validates a `--chain-hex` payload produced by [`encode_chain_hex`].
///
/// # Errors
///
/// Returns an error if `hex` is empty, has odd length, contains non-hex characters,
/// is not valid UTF-8, trims to empty, or contains unsupported control characters.
pub fn decode_chain_hex(hex: &str) -> Result<String, String> {
    let bytes = hex.as_bytes();
    let (pairs, remainder) = bytes.as_chunks::<2>();
    if pairs.is_empty() || !remainder.is_empty() {
        return Err("invalid `--chain-hex` payload: expected non-empty even-length hex".to_owned());
    }
    let mut decoded = Vec::with_capacity(pairs.len());
    for pair in pairs {
        let (Some(hi), Some(lo)) = (hex_nibble(pair[0]), hex_nibble(pair[1])) else {
            return Err("invalid `--chain-hex` payload: non-hex byte".to_owned());
        };
        decoded.push((hi << 4) | lo);
    }
    let cmd = String::from_utf8(decoded)
        .map_err(|_| "invalid `--chain-hex` payload: not valid UTF-8".to_owned())?;
    if cmd.trim().is_empty() || cmd.contains(['\n', '\r', '\0']) {
        return Err(
            "invalid `--chain-hex` payload: empty or contains control characters".to_owned(),
        );
    }
    Ok(cmd)
}

fn parse_single_quoted_unix_arg(raw: &str) -> Option<String> {
    let mut rest = raw.strip_prefix('\'')?;
    let mut out = String::new();
    while let Some(pos) = rest.find('\'') {
        out.push_str(rest.get(..pos)?);
        let after = rest.get(pos + 1..).unwrap_or("");
        if after.is_empty() {
            return Some(out);
        }
        let next = after.strip_prefix(r"\''")?;
        out.push('\'');
        rest = next;
    }
    None
}

fn parse_double_quoted_arg(raw: &str) -> Option<String> {
    let inner = raw.strip_prefix('"')?.strip_suffix('"')?;
    let mut out = String::new();
    let mut escaped = false;
    for ch in inner.chars() {
        if escaped {
            out.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if matches!(ch, '"' | '$' | '`') {
            return None;
        }
        out.push(ch);
    }
    (!escaped).then_some(out)
}

fn is_valid_chain_arg(raw: &str, allow_leading_dash: bool) -> bool {
    if raw.is_empty() || raw.contains(['\n', '\r', '\0']) {
        return false;
    }
    let decoded = if raw.starts_with('\'') {
        let Some(val) = parse_single_quoted_unix_arg(raw) else {
            return false;
        };
        val
    } else if raw.starts_with('"') {
        let Some(val) = parse_double_quoted_arg(raw) else {
            return false;
        };
        val
    } else {
        if raw.starts_with('#')
            || raw.chars().any(|c| {
                c.is_whitespace()
                    || matches!(
                        c,
                        ';' | '&'
                            | '|'
                            | '$'
                            | '`'
                            | '('
                            | ')'
                            | '<'
                            | '>'
                            | '\''
                            | '"'
                            | '\\'
                            | '*'
                            | '?'
                            | '['
                            | ']'
                    )
            })
        {
            return false;
        }
        raw.to_owned()
    };
    !decoded.trim().is_empty() && (allow_leading_dash || !decoded.starts_with('-'))
}

/// Builds a shell-safe `pace hook claude-statusline --chain` command string.
///
/// On Windows, encodes the wrapped command via `--chain-hex` so it passes verbatim through
/// Git Bash, PowerShell, and `cmd.exe` without shell-specific quote corruption.
///
/// # Errors
///
/// Returns an error if `existing_cmd` is empty or contains control characters (`\n`, `\r`, `\0`).
pub fn build_chained_claude_statusline_command(
    pace_cmd: &str,
    existing_cmd: &str,
    target_os: &str,
) -> Result<String, String> {
    let existing = existing_cmd.trim();
    if existing.is_empty() {
        return Err("existing Claude statusLine command is empty".to_owned());
    }
    if existing.contains(['\n', '\r', '\0']) {
        return Err(
            "existing Claude statusLine command contains unsupported control characters".to_owned(),
        );
    }
    if target_os == "windows" {
        return Ok(format!(
            "{} --chain-hex {}",
            pace_cmd.trim(),
            encode_chain_hex(existing)
        ));
    }
    let quoted = format!("'{}'", existing.replace('\'', "'\\''"));
    if existing.starts_with('-') {
        Ok(format!("{} --chain={quoted}", pace_cmd.trim()))
    } else {
        Ok(format!("{} --chain {quoted}", pace_cmd.trim()))
    }
}

/// Returns `true` if `cmd` matches `expected_cmd` or invokes a `pace` binary with `hook claude-statusline` (optionally `--chain` / `--chain-hex`).
#[must_use]
pub fn is_pace_statusline_command(cmd: &str, expected_cmd: &str) -> bool {
    if cmd.contains(['\n', '\r', '\0']) {
        return false;
    }
    let trimmed = cmd.trim();
    if trimmed == expected_cmd.trim() {
        return true;
    }
    let Some((exe_part, tail)) = trimmed.split_once(CLAUDE_HOOK_SUFFIX) else {
        return false;
    };
    let Some(exe) = parse_unwrapped_pace_executable(exe_part) else {
        return false;
    };
    let is_pace_bin = Path::new(exe)
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(|name| {
            name.eq_ignore_ascii_case("pace") || name.eq_ignore_ascii_case("pace.exe")
        });
    if !is_pace_bin {
        return false;
    }
    if tail.is_empty() {
        return true;
    }
    if let Some(arg) = tail.strip_prefix(" --chain ") {
        return is_valid_chain_arg(arg.trim_start_matches([' ', '\t']), false);
    }
    if let Some(arg) = tail.strip_prefix(" --chain=") {
        return is_valid_chain_arg(arg, true);
    }
    if let Some(hex) = tail.strip_prefix(" --chain-hex ") {
        return decode_chain_hex(hex.trim_start_matches([' ', '\t'])).is_ok();
    }
    if let Some(hex) = tail.strip_prefix(" --chain-hex=") {
        return decode_chain_hex(hex).is_ok();
    }
    false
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
        .is_some_and(|cmd| is_pace_statusline_command(cmd, pace_cmd));
    kind_ok && cmd_ok
}

/// Inspects Claude Code's `settings.json` content to report `statusLine` configuration status.
#[must_use]
pub fn inspect_claude_statusline_settings(
    existing_json: Option<&str>,
    pace_cmd: &str,
) -> ClaudeHookStatus {
    let Some(raw) = existing_json.map(str::trim).filter(|s| !s.is_empty()) else {
        return ClaudeHookStatus::NotConfigured;
    };
    let parsed: Value = match serde_json::from_str(raw) {
        Ok(val) => val,
        Err(err) => {
            return ClaudeHookStatus::Error {
                reason: format!("invalid Claude settings JSON: {err}"),
            };
        }
    };
    let Value::Object(map) = parsed else {
        return ClaudeHookStatus::Error {
            reason: "Claude settings JSON root must be a JSON object".to_owned(),
        };
    };

    let Some(existing_sl) = map.get("statusLine") else {
        return ClaudeHookStatus::NotConfigured;
    };
    if is_pace_statusline(existing_sl, pace_cmd) {
        ClaudeHookStatus::Configured
    } else {
        ClaudeHookStatus::Conflict {
            existing_command: extract_existing_statusline_command(existing_sl),
        }
    }
}

/// Inspects `<home_dir>/.claude/settings.json` without modifying the filesystem.
#[must_use]
pub fn inspect_claude_statusline_at(home_dir: &Path) -> ClaudeHookStatus {
    let target = home_dir.join(".claude").join("settings.json");
    match fs::read_to_string(&target) {
        Ok(contents) => {
            inspect_claude_statusline_settings(Some(&contents), CLAUDE_STATUSLINE_COMMAND)
        }
        Err(err) if err.kind() == ErrorKind::NotFound => ClaudeHookStatus::NotConfigured,
        Err(err) => ClaudeHookStatus::Error {
            reason: format!("failed to read `{}`: {err}", target.display()),
        },
    }
}

/// Safely merges `pace` into Claude Code's `settings.json` content with explicit conflict handling.
///
/// Preserves all existing keys. In [`ClaudeHookInstallMode::Chain`] mode, preserves an existing
/// `statusLine` command (and extra fields like `refreshInterval`) by wrapping it with `--chain`.
///
/// # Errors
///
/// Returns an error string if `existing_json` is invalid JSON, not a JSON object,
/// cannot be safely chained, or serialization fails.
pub fn merge_claude_statusline_settings_with_mode(
    existing_json: Option<&str>,
    pace_cmd: &str,
    mode: ClaudeHookInstallMode,
    target_os: &str,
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

    let mut next_sl = serde_json::Map::new();
    let mut final_cmd = pace_cmd.to_owned();

    if let Some(existing_sl) = root.get("statusLine") {
        let exact_match = existing_sl.get("type").and_then(Value::as_str) == Some("command")
            && existing_sl
                .get("command")
                .and_then(Value::as_str)
                .is_some_and(|cmd| {
                    !cmd.contains(['\n', '\r', '\0']) && cmd.trim() == pace_cmd.trim()
                });
        if exact_match {
            return Ok(ClaudeSetupOutcome::AlreadyConfigured);
        }
        match mode {
            ClaudeHookInstallMode::Safe => {
                if is_pace_statusline(existing_sl, pace_cmd) {
                    return Ok(ClaudeSetupOutcome::AlreadyConfigured);
                }
                return Ok(ClaudeSetupOutcome::Conflict {
                    existing_command: extract_existing_statusline_command(existing_sl),
                });
            }
            ClaudeHookInstallMode::Chain => {
                if is_pace_statusline(existing_sl, pace_cmd) {
                    return Ok(ClaudeSetupOutcome::AlreadyConfigured);
                }
                let Some(existing_obj) = existing_sl.as_object() else {
                    return Err(
                        "existing statusLine entry is not a command object; use Replace to overwrite"
                            .to_owned(),
                    );
                };
                if existing_obj.get("type").and_then(Value::as_str) != Some("command") {
                    return Err(
                        "existing statusLine entry is not type `command`; use Replace to overwrite"
                            .to_owned(),
                    );
                }
                let Some(existing_cmd) = existing_obj.get("command").and_then(Value::as_str) else {
                    return Err(
                        "existing statusLine entry missing `command` string; use Replace to overwrite"
                            .to_owned(),
                    );
                };
                final_cmd =
                    build_chained_claude_statusline_command(pace_cmd, existing_cmd, target_os)?;
                next_sl.clone_from(existing_obj);
            }
            ClaudeHookInstallMode::Replace => {}
        }
    }

    next_sl.insert("type".to_owned(), Value::String("command".to_owned()));
    next_sl.insert("command".to_owned(), Value::String(final_cmd));
    root.insert("statusLine".to_owned(), Value::Object(next_sl));

    let mut encoded = serde_json::to_string_pretty(&Value::Object(root))
        .map_err(|err| format!("failed to serialize settings JSON: {err}"))?;
    encoded.push('\n');
    Ok(ClaudeSetupOutcome::Updated {
        settings_json: encoded,
    })
}

/// Safely merges `pace` into Claude Code's `settings.json` content.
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
    let mode = if force {
        ClaudeHookInstallMode::Replace
    } else {
        ClaudeHookInstallMode::Safe
    };
    merge_claude_statusline_settings_with_mode(existing_json, pace_cmd, mode, std::env::consts::OS)
}

/// Atomically installs `pace`'s `statusLine` hook into `<home_dir>/.claude/settings.json` with explicit conflict mode.
///
/// # Errors
///
/// Returns an error string if reading, parsing, creating `~/.claude`, or atomically persisting
/// `settings.json` fails.
pub fn configure_claude_statusline_with_mode(
    home_dir: &Path,
    pace_cmd: &str,
    mode: ClaudeHookInstallMode,
) -> Result<ClaudeHookInstallResult, String> {
    let claude_dir = home_dir.join(".claude");
    let target = claude_dir.join("settings.json");

    let existing = match fs::read_to_string(&target) {
        Ok(contents) => Some(contents),
        Err(err) if err.kind() == ErrorKind::NotFound => None,
        Err(err) => return Err(format!("failed to read `{}`: {err}", target.display())),
    };

    match merge_claude_statusline_settings_with_mode(
        existing.as_deref(),
        pace_cmd,
        mode,
        std::env::consts::OS,
    )? {
        ClaudeSetupOutcome::AlreadyConfigured => {
            Ok(ClaudeHookInstallResult::AlreadyConfigured { path: target })
        }
        ClaudeSetupOutcome::Conflict { existing_command } => {
            Ok(ClaudeHookInstallResult::Conflict {
                path: target,
                existing_command,
            })
        }
        ClaudeSetupOutcome::Updated { settings_json } => {
            let write_target = match fs::symlink_metadata(&target) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    fs::canonicalize(&target).unwrap_or_else(|_| target.clone())
                }
                _ => target.clone(),
            };
            let parent_dir = write_target.parent().unwrap_or(&claude_dir);
            fs::create_dir_all(parent_dir)
                .map_err(|err| format!("failed to create `{}`: {err}", parent_dir.display()))?;
            let existing_perms = fs::metadata(&write_target).ok().map(|m| m.permissions());
            let mut tmp = NamedTempFile::new_in(parent_dir).map_err(|err| err.to_string())?;
            tmp.write_all(settings_json.as_bytes())
                .map_err(|err| err.to_string())?;
            if let Some(perms) = existing_perms {
                tmp.as_file().set_permissions(perms).map_err(|err| {
                    format!(
                        "failed to preserve permissions on `{}`: {err}",
                        write_target.display()
                    )
                })?;
            }
            tmp.as_file()
                .sync_all()
                .map_err(|err| format!("failed to flush `{}`: {err}", write_target.display()))?;
            tmp.persist(&write_target)
                .map_err(|err| err.error.to_string())?;
            Ok(ClaudeHookInstallResult::Updated { path: target })
        }
    }
}

/// Atomically installs `pace`'s `statusLine` hook into `<home_dir>/.claude/settings.json`.
///
/// # Errors
///
/// Returns an error string if reading, parsing, creating `~/.claude`, or atomically persisting
/// `settings.json` fails.
pub fn configure_claude_statusline_at(
    home_dir: &Path,
    pace_cmd: &str,
    force: bool,
) -> Result<ClaudeHookInstallResult, String> {
    let mode = if force {
        ClaudeHookInstallMode::Replace
    } else {
        ClaudeHookInstallMode::Safe
    };
    configure_claude_statusline_with_mode(home_dir, pace_cmd, mode)
}

fn find_bin_in_path(bin_name: &str, path_var: Option<&OsStr>) -> Option<PathBuf> {
    let paths = path_var?;
    for dir in std::env::split_paths(paths) {
        let candidate = dir.join(bin_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn find_bin_in_dirs(bin_name: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    dirs.iter()
        .map(|dir| dir.join(bin_name))
        .find(|candidate| candidate.is_file())
}

fn is_dir_writable(dir: &Path) -> bool {
    dir.is_dir() && NamedTempFile::new_in(dir).is_ok()
}

/// Standard shell `bin` directories checked on macOS even when Finder launches with a minimal `PATH`.
#[must_use]
pub fn macos_standard_bin_dirs() -> [PathBuf; 2] {
    [
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
    ]
}

/// Returns `true` when Claude Code (`~/.claude` or `claude` in `PATH`/`extra_dirs`) is detected.
#[must_use]
pub fn detect_claude_installed_in_dirs(
    home_dir: Option<&Path>,
    path_var: Option<&OsStr>,
    extra_dirs: &[PathBuf],
) -> bool {
    home_dir.is_some_and(|h| h.join(".claude").exists())
        || find_bin_in_path("claude", path_var).is_some()
        || find_bin_in_path("claude.exe", path_var).is_some()
        || find_bin_in_dirs("claude", extra_dirs).is_some()
}

/// Returns `true` when Claude Code (`~/.claude` or `claude` executable on `PATH` / standard macOS dirs) is detected.
#[must_use]
pub fn detect_claude_installed(home_dir: Option<&Path>, path_var: Option<&OsStr>) -> bool {
    let extra_dirs = if cfg!(target_os = "macos") {
        macos_cli_candidate_dirs(home_dir)
    } else {
        Vec::new()
    };
    detect_claude_installed_in_dirs(home_dir, path_var, &extra_dirs)
}

/// Resolves the `pace` CLI binary on `PATH` for `target_os`.
#[must_use]
pub fn find_pace_in_path(path_var: Option<&OsStr>, target_os: &str) -> Option<PathBuf> {
    let bin_name = if target_os == "windows" {
        "pace.exe"
    } else {
        "pace"
    };
    find_bin_in_path(bin_name, path_var)
}

/// Resolves a bundled `pace` CLI executable sitting alongside `pace-desktop` inside a macOS app bundle.
#[must_use]
pub fn bundled_cli_sibling(current_exe: Option<&Path>, target_os: &str) -> Option<PathBuf> {
    if target_os != "macos" {
        return None;
    }
    let exe = current_exe?;
    let sibling = exe.parent()?.join("pace");
    if sibling.is_file() && sibling.as_path() != exe {
        Some(sibling)
    } else {
        None
    }
}

/// Picks the shell command to write into Claude Code's `statusLine`, checking `path_var` and `standard_dirs`.
#[must_use]
pub fn resolve_claude_statusline_command_with_dirs(
    current_exe: Option<&Path>,
    path_var: Option<&OsStr>,
    standard_dirs: &[PathBuf],
    target_os: &str,
) -> String {
    if find_pace_in_path(path_var, target_os).is_some()
        || (target_os == "macos" && find_bin_in_dirs("pace", standard_dirs).is_some())
    {
        return CLAUDE_STATUSLINE_COMMAND.to_owned();
    }
    if let Some(sibling) = bundled_cli_sibling(current_exe, target_os)
        && let Some(raw) = sibling.to_str()
        && !raw.is_empty()
        && !raw.contains('\'')
        && !raw.contains('\n')
        && !raw.contains('\r')
    {
        let needs_quoting = raw
            .bytes()
            .any(|b| !(b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-')));
        if needs_quoting {
            return format!("'{raw}' hook claude-statusline");
        }
        return format!("{raw} hook claude-statusline");
    }
    CLAUDE_STATUSLINE_COMMAND.to_owned()
}

/// Picks the shell command to write into Claude Code's `statusLine` when configuring from the GUI.
#[must_use]
pub fn resolve_claude_statusline_command(
    current_exe: Option<&Path>,
    path_var: Option<&OsStr>,
    target_os: &str,
) -> String {
    let std_dirs = macos_standard_bin_dirs();
    resolve_claude_statusline_command_with_dirs(current_exe, path_var, &std_dirs, target_os)
}

/// Ordered destination directories tried when creating a macOS CLI symlink.
#[must_use]
pub fn macos_cli_candidate_dirs(home_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs = macos_standard_bin_dirs().to_vec();
    if let Some(home) = home_dir {
        dirs.push(home.join(".local").join("bin"));
    }
    dirs
}

/// Reports whether `pace` is already available or can be symlinked from `candidate_dirs`.
#[must_use]
pub fn inspect_bundled_cli_status_in_dirs(
    current_exe: Option<&Path>,
    path_var: Option<&OsStr>,
    candidate_dirs: &[PathBuf],
    target_os: &str,
) -> CliLinkStatus {
    if let Some(found) = find_pace_in_path(path_var, target_os) {
        return CliLinkStatus::Installed {
            path: found.display().to_string(),
        };
    }

    if target_os == "macos"
        && let Some(found) = find_bin_in_dirs("pace", candidate_dirs)
    {
        return CliLinkStatus::Installed {
            path: found.display().to_string(),
        };
    }

    if bundled_cli_sibling(current_exe, target_os).is_none() {
        return CliLinkStatus::NotApplicable;
    }

    let chosen_dir = candidate_dirs
        .iter()
        .find(|dir| is_dir_writable(dir))
        .or_else(|| candidate_dirs.last())
        .cloned()
        .unwrap_or_else(|| PathBuf::from("/usr/local/bin"));

    CliLinkStatus::Installable {
        target_path: chosen_dir.join("pace").display().to_string(),
    }
}

/// Reports whether `pace` is already installed or can be symlinked from a macOS `.app` bundle.
#[must_use]
pub fn inspect_bundled_cli_status(
    current_exe: Option<&Path>,
    path_var: Option<&OsStr>,
    home_dir: Option<&Path>,
    target_os: &str,
) -> CliLinkStatus {
    let candidates = macos_cli_candidate_dirs(home_dir);
    inspect_bundled_cli_status_in_dirs(current_exe, path_var, &candidates, target_os)
}

/// Returns `true` when `dir` matches an entry in `path_var`.
#[must_use]
pub fn is_dir_in_path(dir: &Path, path_var: Option<&OsStr>) -> bool {
    let Some(paths) = path_var else {
        return false;
    };
    let canonical_dir = fs::canonicalize(dir).ok();
    std::env::split_paths(paths).any(|entry| {
        entry == dir
            || canonical_dir
                .as_ref()
                .is_some_and(|c| fs::canonicalize(&entry).ok().as_ref() == Some(c))
    })
}

/// Returns `true` when `dir` is on `path_var` or is a standard shell `bin` directory for `target_os`.
#[must_use]
pub fn is_standard_shell_bin_dir(dir: &Path, path_var: Option<&OsStr>, target_os: &str) -> bool {
    is_dir_in_path(dir, path_var)
        || (target_os == "macos"
            && macos_standard_bin_dirs()
                .iter()
                .any(|std_dir| std_dir == dir))
}

/// Creates a `pace` symlink pointing to `source_cli` in the first writable directory in `candidate_dirs`.
///
/// # Errors
///
/// Returns an error string if `source_cli` is missing, an existing non-`pace` file would be
/// overwritten, symlink creation fails, or the current platform is not Unix.
#[cfg(unix)]
pub fn install_bundled_cli_symlink_in_dirs(
    source_cli: &Path,
    candidate_dirs: &[PathBuf],
) -> Result<PathBuf, String> {
    if !source_cli.is_file() {
        return Err(format!(
            "bundled pace CLI not found at `{}`",
            source_cli.display()
        ));
    }

    for (idx, dir) in candidate_dirs.iter().enumerate() {
        let is_last = idx + 1 == candidate_dirs.len();
        if !dir.is_dir() {
            if !is_last {
                continue;
            }
            if let Err(err) = fs::create_dir_all(dir) {
                return Err(format!("failed to create `{}`: {err}", dir.display()));
            }
        }

        let target = dir.join("pace");
        match fs::symlink_metadata(&target) {
            Ok(meta) if meta.file_type().is_symlink() => {
                if let (Ok(canon_target), Ok(canon_src)) =
                    (fs::canonicalize(&target), fs::canonicalize(source_cli))
                    && canon_target == canon_src
                {
                    return Ok(target);
                }
                let points_to_pace = fs::read_link(&target)
                    .is_ok_and(|dest| dest.file_name().and_then(OsStr::to_str) == Some("pace"));
                if !points_to_pace {
                    return Err(format!(
                        "refusing to overwrite non-pace symlink at `{}`",
                        target.display()
                    ));
                }
                if let Err(err) = fs::remove_file(&target) {
                    if err.kind() == ErrorKind::PermissionDenied && !is_last {
                        continue;
                    }
                    return Err(format!(
                        "failed to update symlink at `{}`: {err}",
                        target.display()
                    ));
                }
            }
            Ok(_) => {
                return Err(format!(
                    "refusing to overwrite existing file at `{}`",
                    target.display()
                ));
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => {
                if err.kind() == ErrorKind::PermissionDenied && !is_last {
                    continue;
                }
                return Err(format!("failed to inspect `{}`: {err}", target.display()));
            }
        }

        match std::os::unix::fs::symlink(source_cli, &target) {
            Ok(()) => return Ok(target),
            Err(err) if err.kind() == ErrorKind::PermissionDenied && !is_last => {}
            Err(err) => {
                return Err(format!(
                    "failed to create symlink at `{}`: {err}",
                    target.display()
                ));
            }
        }
    }

    Err("no writable directory available for pace CLI symlink".to_owned())
}

/// Non-Unix fallback for [`install_bundled_cli_symlink_in_dirs`].
///
/// # Errors
///
/// Always returns an error explaining that symlink installation is only supported on macOS.
#[cfg(not(unix))]
pub fn install_bundled_cli_symlink_in_dirs(
    _source_cli: &Path,
    _candidate_dirs: &[PathBuf],
) -> Result<PathBuf, String> {
    Err("CLI symlink installation is only supported on macOS".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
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
    fn merge_claude_preserves_keys_and_recognizes_quoted_or_bundled_commands() -> Result<(), String>
    {
        let existing = r#"{"theme":"dark","permissions":{"allow":["Read"]}}"#;
        let out = merge_claude_statusline_settings(
            Some(existing),
            "'/Applications/My pace.app/Contents/MacOS/pace' hook claude-statusline",
            false,
        )?;
        let ClaudeSetupOutcome::Updated { settings_json } = out else {
            return Err(format!("expected Updated, got {out:?}"));
        };
        let parsed: Value = serde_json::from_str(&settings_json).map_err(|e| e.to_string())?;
        assert_eq!(parsed["theme"], "dark");
        assert_eq!(parsed["permissions"]["allow"][0], "Read");

        assert_eq!(
            inspect_claude_statusline_settings(Some(&settings_json), CLAUDE_STATUSLINE_COMMAND),
            ClaudeHookStatus::Configured
        );
        assert_eq!(
            merge_claude_statusline_settings(
                Some(&settings_json),
                CLAUDE_STATUSLINE_COMMAND,
                false,
            )?,
            ClaudeSetupOutcome::AlreadyConfigured
        );
        Ok(())
    }

    #[test]
    fn merge_claude_detects_conflict_and_allows_force() -> Result<(), String> {
        let existing = r#"{"theme":"light","statusLine":{"type":"command","command":"my-bar"}}"#;
        assert_eq!(
            inspect_claude_statusline_settings(Some(existing), CLAUDE_STATUSLINE_COMMAND),
            ClaudeHookStatus::Conflict {
                existing_command: "my-bar".to_owned(),
            }
        );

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
        assert!(matches!(
            inspect_claude_statusline_settings(Some("{not valid"), CLAUDE_STATUSLINE_COMMAND),
            ClaudeHookStatus::Error { .. }
        ));
    }

    #[test]
    fn configure_claude_statusline_at_writes_atomically_and_inspects()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        assert_eq!(
            inspect_claude_statusline_at(tmp.path()),
            ClaudeHookStatus::NotConfigured
        );
        assert!(!detect_claude_installed_in_dirs(
            Some(tmp.path()),
            None,
            &[]
        ));

        let res = configure_claude_statusline_at(tmp.path(), CLAUDE_STATUSLINE_COMMAND, false)?;
        assert!(matches!(res, ClaudeHookInstallResult::Updated { .. }));
        assert_eq!(
            inspect_claude_statusline_at(tmp.path()),
            ClaudeHookStatus::Configured
        );
        assert!(detect_claude_installed_in_dirs(Some(tmp.path()), None, &[]));

        let second = configure_claude_statusline_at(tmp.path(), CLAUDE_STATUSLINE_COMMAND, false)?;
        assert!(matches!(
            second,
            ClaudeHookInstallResult::AlreadyConfigured { .. }
        ));
        Ok(())
    }

    #[test]
    fn resolve_claude_command_falls_back_to_bundled_sibling_when_unlinked()
    -> Result<(), std::io::Error> {
        let tmp = TempDir::new()?;
        let app_dir = tmp.path().join("pace.app").join("Contents").join("MacOS");
        fs::create_dir_all(&app_dir)?;
        let desktop_exe = app_dir.join("pace-desktop");
        let bundled_cli = app_dir.join("pace");
        fs::write(&desktop_exe, b"")?;
        fs::write(&bundled_cli, b"")?;

        let unlinked =
            resolve_claude_statusline_command_with_dirs(Some(&desktop_exe), None, &[], "macos");
        assert!(unlinked.ends_with("hook claude-statusline"));
        assert!(unlinked.contains(&bundled_cli.display().to_string()));
        assert!(is_pace_statusline_command(
            &unlinked,
            CLAUDE_STATUSLINE_COMMAND
        ));

        let linked_dir = tmp.path().join("bin");
        fs::create_dir_all(&linked_dir)?;
        fs::write(linked_dir.join("pace"), b"")?;
        let linked = resolve_claude_statusline_command_with_dirs(
            Some(&desktop_exe),
            Some(linked_dir.as_os_str()),
            &[],
            "macos",
        );
        assert_eq!(linked, CLAUDE_STATUSLINE_COMMAND);

        // Minimal Finder PATH misses linked_dir, but standard_dirs catches it.
        let empty_finder_bin = tmp.path().join("empty_finder_bin");
        fs::create_dir_all(&empty_finder_bin)?;
        let via_std_dir = resolve_claude_statusline_command_with_dirs(
            Some(&desktop_exe),
            Some(empty_finder_bin.as_os_str()),
            &[linked_dir],
            "macos",
        );
        assert_eq!(via_std_dir, CLAUDE_STATUSLINE_COMMAND);
        Ok(())
    }

    #[test]
    fn strict_command_matching_rejects_compounds_and_allows_force_updating_stale_path()
    -> Result<(), String> {
        assert!(!is_pace_statusline_command(
            "pace.sh hook claude-statusline",
            CLAUDE_STATUSLINE_COMMAND
        ));
        assert!(!is_pace_statusline_command(
            "other-bar && /opt/homebrew/bin/pace hook claude-statusline",
            CLAUDE_STATUSLINE_COMMAND
        ));
        assert!(!is_pace_statusline_command(
            "'foo' && 'pace' hook claude-statusline",
            CLAUDE_STATUSLINE_COMMAND
        ));

        let stale = r#"{"statusLine":{"type":"command","command":"/Volumes/pace/pace.app/Contents/MacOS/pace hook claude-statusline"}}"#;
        let keep = merge_claude_statusline_settings(Some(stale), CLAUDE_STATUSLINE_COMMAND, false)?;
        assert_eq!(keep, ClaudeSetupOutcome::AlreadyConfigured);

        let updated =
            merge_claude_statusline_settings(Some(stale), CLAUDE_STATUSLINE_COMMAND, true)?;
        let ClaudeSetupOutcome::Updated { settings_json } = updated else {
            return Err(format!("expected Updated on force, got {updated:?}"));
        };
        let parsed: Value = serde_json::from_str(&settings_json).map_err(|e| e.to_string())?;
        assert_eq!(parsed["statusLine"]["command"], CLAUDE_STATUSLINE_COMMAND);
        Ok(())
    }

    #[test]
    fn macos_minimal_path_detection_works() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let app_dir = tmp.path().join("pace.app").join("Contents").join("MacOS");
        fs::create_dir_all(&app_dir)?;
        let desktop_exe = app_dir.join("pace-desktop");
        let bundled_cli = app_dir.join("pace");
        fs::write(&desktop_exe, b"")?;
        fs::write(&bundled_cli, b"")?;

        let empty_sys_bin = tmp.path().join("empty_sys_bin");
        fs::create_dir_all(&empty_sys_bin)?;
        let minimal_path = empty_sys_bin.as_os_str();
        let homebrew_dir = tmp.path().join("opt_homebrew_bin");
        let usr_local_dir = tmp.path().join("usr_local_bin");
        let local_bin_dir = tmp.path().join("local_bin");
        fs::create_dir_all(&homebrew_dir)?;
        fs::create_dir_all(&usr_local_dir)?;

        let claude_only_homebrew = tmp.path().join("only_hb");
        fs::create_dir_all(&claude_only_homebrew)?;
        assert!(!detect_claude_installed_in_dirs(
            Some(tmp.path()),
            Some(minimal_path),
            std::slice::from_ref(&claude_only_homebrew)
        ));
        fs::write(claude_only_homebrew.join("claude"), b"")?;
        assert!(detect_claude_installed_in_dirs(
            Some(tmp.path()),
            Some(minimal_path),
            std::slice::from_ref(&claude_only_homebrew)
        ));

        // After linking into candidate dir, minimal PATH still resolves Installed.
        fs::write(homebrew_dir.join("pace"), b"")?;
        assert_eq!(
            inspect_bundled_cli_status_in_dirs(
                Some(&desktop_exe),
                Some(minimal_path),
                &[homebrew_dir.clone(), usr_local_dir, local_bin_dir.clone()],
                "macos",
            ),
            CliLinkStatus::Installed {
                path: homebrew_dir.join("pace").display().to_string(),
            }
        );

        assert!(is_standard_shell_bin_dir(
            Path::new("/opt/homebrew/bin"),
            Some(minimal_path),
            "macos"
        ));
        assert!(!is_standard_shell_bin_dir(
            &local_bin_dir,
            Some(minimal_path),
            "macos"
        ));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn readonly_fallback_and_dotfile_symlink_preservation_work()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = TempDir::new()?;
        let app_dir = tmp.path().join("pace.app").join("Contents").join("MacOS");
        fs::create_dir_all(&app_dir)?;
        let desktop_exe = app_dir.join("pace-desktop");
        let bundled_cli = app_dir.join("pace");
        fs::write(&desktop_exe, b"")?;
        fs::write(&bundled_cli, b"")?;

        let empty_sys_bin = tmp.path().join("empty_sys_bin");
        fs::create_dir_all(&empty_sys_bin)?;
        let minimal_path = empty_sys_bin.as_os_str();
        let ro_dir = tmp.path().join("ro_usr_local_bin");
        let writable_fallback = tmp.path().join("fallback_local_bin");
        fs::create_dir_all(&ro_dir)?;
        fs::create_dir_all(&writable_fallback)?;
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555))?;
        let is_readonly_enforced = NamedTempFile::new_in(&ro_dir).is_err();
        if is_readonly_enforced {
            assert_eq!(
                inspect_bundled_cli_status_in_dirs(
                    Some(&desktop_exe),
                    Some(minimal_path),
                    &[ro_dir.clone(), writable_fallback.clone()],
                    "macos",
                ),
                CliLinkStatus::Installable {
                    target_path: writable_fallback.join("pace").display().to_string(),
                }
            );
            let linked = install_bundled_cli_symlink_in_dirs(
                &bundled_cli,
                &[ro_dir.clone(), writable_fallback.clone()],
            )?;
            assert_eq!(linked, writable_fallback.join("pace"));
        }

        // Read-only dir containing already-correct symlink succeeds without falling through.
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o755))?;
        let existing_ro_link = ro_dir.join("pace");
        std::os::unix::fs::symlink(&bundled_cli, &existing_ro_link)?;
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555))?;
        let reused = install_bundled_cli_symlink_in_dirs(
            &bundled_cli,
            &[ro_dir.clone(), writable_fallback],
        )?;
        assert_eq!(reused, existing_ro_link);
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o755))?;

        // Dotfile symlink & mode preservation in configure_claude_statusline_at.
        let stow_dir = tmp.path().join("dotfiles").join("claude");
        fs::create_dir_all(&stow_dir)?;
        let real_settings = stow_dir.join("settings.json");
        fs::write(&real_settings, b"{\"theme\":\"dark\"}\n")?;
        fs::set_permissions(&real_settings, fs::Permissions::from_mode(0o644))?;

        let home = tmp.path().join("home_dotfile");
        fs::create_dir_all(home.join(".claude"))?;
        let home_settings = home.join(".claude").join("settings.json");
        std::os::unix::fs::symlink(&real_settings, &home_settings)?;

        configure_claude_statusline_at(&home, CLAUDE_STATUSLINE_COMMAND, false)?;
        assert!(
            fs::symlink_metadata(&home_settings)?
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_link(&home_settings)?, real_settings);
        let mode = fs::metadata(&real_settings)?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
        let written: Value = serde_json::from_str(&fs::read_to_string(&real_settings)?)?;
        assert_eq!(written["statusLine"]["command"], CLAUDE_STATUSLINE_COMMAND);
        Ok(())
    }

    #[test]
    fn bundled_cli_status_and_symlink_install_behave_safely()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let app_dir = tmp.path().join("pace.app").join("Contents").join("MacOS");
        fs::create_dir_all(&app_dir)?;
        let desktop_exe = app_dir.join("pace-desktop");
        let bundled_cli = app_dir.join("pace");
        fs::write(&desktop_exe, b"")?;
        fs::write(&bundled_cli, b"")?;

        let candidate_dir = tmp.path().join("candidate_bin");
        fs::create_dir_all(&candidate_dir)?;
        assert_eq!(
            inspect_bundled_cli_status_in_dirs(
                Some(&desktop_exe),
                None,
                std::slice::from_ref(&candidate_dir),
                "linux"
            ),
            CliLinkStatus::NotApplicable
        );
        assert_eq!(
            inspect_bundled_cli_status_in_dirs(
                Some(&desktop_exe),
                None,
                std::slice::from_ref(&candidate_dir),
                "macos"
            ),
            CliLinkStatus::Installable {
                target_path: candidate_dir.join("pace").display().to_string(),
            }
        );

        let path_dir = tmp.path().join("existing-bin");
        fs::create_dir_all(&path_dir)?;
        let existing_pace = path_dir.join("pace");
        fs::write(&existing_pace, b"")?;
        assert_eq!(
            inspect_bundled_cli_status_in_dirs(
                Some(&desktop_exe),
                Some(path_dir.as_os_str()),
                std::slice::from_ref(&candidate_dir),
                "macos",
            ),
            CliLinkStatus::Installed {
                path: existing_pace.display().to_string(),
            }
        );

        #[cfg(unix)]
        {
            let target_dir = tmp.path().join("local/bin");
            let installed = install_bundled_cli_symlink_in_dirs(
                &bundled_cli,
                std::slice::from_ref(&target_dir),
            )?;
            assert_eq!(installed, target_dir.join("pace"));
            assert_eq!(fs::read_link(&installed)?, bundled_cli);

            // Stale `pace` symlink is replaced cleanly.
            let stale_target = tmp.path().join("old/pace");
            fs::remove_file(&installed)?;
            std::os::unix::fs::symlink(&stale_target, &installed)?;
            let replaced = install_bundled_cli_symlink_in_dirs(
                &bundled_cli,
                std::slice::from_ref(&target_dir),
            )?;
            assert_eq!(fs::read_link(&replaced)?, bundled_cli);

            // Non-`pace` binary or foreign symlink is never overwritten.
            let foreign_dir = tmp.path().join("foreign/bin");
            fs::create_dir_all(&foreign_dir)?;
            fs::write(foreign_dir.join("pace"), b"other tool")?;
            assert!(install_bundled_cli_symlink_in_dirs(&bundled_cli, &[foreign_dir]).is_err());

            let foreign_link_dir = tmp.path().join("foreign-link/bin");
            fs::create_dir_all(&foreign_link_dir)?;
            std::os::unix::fs::symlink(
                tmp.path().join("something-else"),
                foreign_link_dir.join("pace"),
            )?;
            assert!(
                install_bundled_cli_symlink_in_dirs(&bundled_cli, &[foreign_link_dir]).is_err()
            );

            assert!(is_dir_in_path(&path_dir, Some(path_dir.as_os_str())));
            assert!(!is_dir_in_path(&target_dir, Some(path_dir.as_os_str())));
        }

        Ok(())
    }

    #[test]
    fn chain_mode_wraps_existing_statusline_preserves_extra_fields_and_is_idempotent()
    -> Result<(), Box<dyn std::error::Error>> {
        let existing = r#"{
  "theme": "dark",
  "statusLine": {
    "type": "command",
    "command": "~/.claude/statusline.py",
    "refreshInterval": 60
  }
}"#;
        let outcome = merge_claude_statusline_settings_with_mode(
            Some(existing),
            CLAUDE_STATUSLINE_COMMAND,
            ClaudeHookInstallMode::Chain,
            "macos",
        )?;
        let ClaudeSetupOutcome::Updated { settings_json } = outcome else {
            return Err("expected Updated outcome for chain mode".into());
        };
        let parsed: serde_json::Value = serde_json::from_str(&settings_json)?;
        assert_eq!(parsed["theme"], "dark");
        assert_eq!(parsed["statusLine"]["refreshInterval"], 60);
        assert_eq!(
            parsed["statusLine"]["command"],
            "pace hook claude-statusline --chain '~/.claude/statusline.py'"
        );
        assert_eq!(
            inspect_claude_statusline_settings(Some(&settings_json), CLAUDE_STATUSLINE_COMMAND),
            ClaudeHookStatus::Configured
        );
        assert_eq!(
            merge_claude_statusline_settings_with_mode(
                Some(&settings_json),
                CLAUDE_STATUSLINE_COMMAND,
                ClaudeHookInstallMode::Chain,
                "macos",
            )?,
            ClaudeSetupOutcome::AlreadyConfigured
        );
        Ok(())
    }

    #[test]
    fn statusline_hook_validation_rejects_shell_edge_cases_and_allows_crlf_replace()
    -> Result<(), Box<dyn std::error::Error>> {
        // Compound shell injection, globs, comments, and invalid CLI args must be rejected.
        for bad in [
            "pace hook claude-statusline --chain '~/.claude/statusline.py' && evil",
            "pace hook claude-statusline --chain --verbose",
            "pace hook claude-statusline --chain #comment",
            "pace hook claude-statusline --chain 'cat' #comment",
            "pace hook claude-statusline --chain \\",
            "pace hook claude-statusline --chain \ntrue",
            "pace hook claude-statusline --chain-hex \n636174",
            "pace hook claude-statusline --chain Cargo.*",
            "pace hook claude-statusline --chain file?.sh",
            "pace hook claude-statusline --chain [ab]",
            "pace hook claude-statusline --chain ''",
            "pace hook claude-statusline --chain '   '",
            "pace hook claude-statusline --chain-hex zzzz",
        ] {
            assert!(
                !is_pace_statusline_command(bad, CLAUDE_STATUSLINE_COMMAND),
                "expected rejection for `{bad}`"
            );
        }

        // A command with trailing CRLF is detected as Conflict and cleanly fixed by Replace.
        let crlf_settings =
            r#"{"statusLine":{"type":"command","command":"pace hook claude-statusline\r\n"}}"#;
        assert!(matches!(
            inspect_claude_statusline_settings(Some(crlf_settings), CLAUDE_STATUSLINE_COMMAND),
            ClaudeHookStatus::Conflict { .. }
        ));
        let fixed = merge_claude_statusline_settings_with_mode(
            Some(crlf_settings),
            CLAUDE_STATUSLINE_COMMAND,
            ClaudeHookInstallMode::Replace,
            "macos",
        )?;
        assert!(matches!(fixed, ClaudeSetupOutcome::Updated { .. }));

        // Working `--chain=<arg>` and Windows `--chain-hex` forms must be recognized idempotently.
        assert!(is_pace_statusline_command(
            "pace hook claude-statusline --chain=cat",
            CLAUDE_STATUSLINE_COMMAND
        ));
        assert!(is_pace_statusline_command(
            "pace hook claude-statusline --chain='other --flag'",
            CLAUDE_STATUSLINE_COMMAND
        ));
        let win_cmd = r#"powershell -NoProfile -ExecutionPolicy Bypass -File "C:\Users\Matt Smith\.claude\statusline.ps1" && echo "$env:USERPROFILE""#;
        let win_wrapped =
            build_chained_claude_statusline_command(CLAUDE_STATUSLINE_COMMAND, win_cmd, "windows")?;
        assert!(win_wrapped.starts_with("pace hook claude-statusline --chain-hex "));
        assert!(is_pace_statusline_command(
            &win_wrapped,
            CLAUDE_STATUSLINE_COMMAND
        ));
        let hex_part = win_wrapped
            .strip_prefix("pace hook claude-statusline --chain-hex ")
            .ok_or("missing --chain-hex prefix")?;
        assert_eq!(decode_chain_hex(hex_part)?, win_cmd);
        Ok(())
    }
}
