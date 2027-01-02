use crate::cache::{
    default_duration_for_kind, join_path, make_degraded, make_stale_attempt, make_unconfigured,
    parse_rfc3339_unix, resolve_window_with_anchor, static_label,
};
use pace_core::{
    Clock, FileSystem, FsError, NonEmptyLabel, ProviderId, ProviderSnapshot, ProviderState,
    QuotaWindow, Ratio, RefreshAttempt, RefreshAttemptKind, ResetTokensSummary, SourceHealth,
    UsdAmount, WindowDuration, WindowKind, pacing::make_quota_window,
};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;
use ts_rs::TS;

/// Schema version for normalized web-session and browser-extension telemetry files.
pub const WEB_TELEMETRY_SCHEMA_VERSION: u32 = 1;

/// Tier-1 providers that support non-CLI web-session / extension telemetry connectors.
pub const WEB_CONNECTOR_PROVIDERS: [ProviderId; 5] = [
    ProviderId::ClaudePro,
    ProviderId::ChatGptPlus,
    ProviderId::GrokUltra,
    ProviderId::GoogleUltra,
    ProviderId::OpenCodeGo,
];

/// Maximum number of quota windows accepted per provider web-telemetry file.
pub const MAX_WEB_TELEMETRY_WINDOWS: usize = 16;
/// Maximum byte length read from `<cache_dir>/pace/web-telemetry/<provider>.json`.
pub const MAX_WEB_TELEMETRY_FILE_BYTES: usize = 32_768;
/// Maximum age before a cached web-telemetry file degrades instead of staying active (`24h`).
pub const WEB_TELEMETRY_MAX_AGE_SECS: u64 = 86_400;
/// Age threshold after which web telemetry is treated as stale (`10m`).
pub const WEB_TELEMETRY_STALE_WARN_SECS: u64 = pace_core::STALE_OBSERVATION_SECS;

const MAX_PLAN_LABEL_CHARS: usize = 64;
const MAX_POOL_LABEL_CHARS: usize = 32;
const MAX_ISO_CHARS: usize = 64;
const MAX_ERROR_NOTE_CHARS: usize = 180;

/// Returns `true` when `id` has a web-session connector and telemetry sink.
#[must_use]
pub const fn supports_web_connector(id: ProviderId) -> bool {
    matches!(
        id,
        ProviderId::ClaudePro
            | ProviderId::ChatGptPlus
            | ProviderId::GrokUltra
            | ProviderId::GoogleUltra
            | ProviderId::OpenCodeGo
    )
}

/// Origin that produced a normalized `web-telemetry/<provider>.json` record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum WebTelemetrySource {
    /// Captured from `pace`'s isolated in-app `WebView` session.
    Webview,
    /// Captured from the optional companion browser extension.
    Extension,
}

/// Single normalized quota window stored inside `web-telemetry/<provider>.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebTelemetryWindow {
    /// Window cadence (`rolling_5h`, `weekly_7d`, `monthly`, `daily_api`).
    pub kind: WindowKind,
    /// Optional sub-pool label (e.g. `"Sonnet"`, `"Gemini"`).
    #[serde(default)]
    pub pool_label: Option<String>,
    /// Normalized consumed fraction (`0.0..=1.0`).
    pub used_ratio: f64,
    /// Optional explicit elapsed fraction (`0.0..=1.0`).
    #[serde(default)]
    pub elapsed_ratio: Option<f64>,
    /// Optional window duration override in seconds.
    #[serde(default)]
    pub window_secs: Option<u64>,
    /// Optional reset timestamp in UNIX seconds.
    #[serde(default)]
    pub resets_at_unix: Option<u64>,
    /// Optional RFC3339 reset timestamp.
    #[serde(default)]
    pub resets_at_iso: Option<String>,
    /// Optional USD cost consumed in this window.
    #[serde(default)]
    pub cost_usd: Option<f64>,
    /// Optional USD budget cap.
    #[serde(default)]
    pub budget_usd: Option<f64>,
}

/// Sanitized non-secret reset-token availability stored inside `web-telemetry/<provider>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebTelemetryResetTokens {
    /// Count of active non-expired reset tokens (`>= 1`).
    pub available_count: u16,
    /// Whether at least one token can be redeemed immediately.
    pub usable_now: bool,
    /// Whether available tokens require reaching a limit before redemption.
    #[serde(default)]
    pub requires_limit: bool,
    /// Optional earliest expiration timestamp in UNIX seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub earliest_expires_at_unix_secs: Option<u64>,
    /// Optional concise scope label (e.g. `"5h & 7d"`, `"Codex limits"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_label: Option<String>,
    /// Optional secret-free redemption instruction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redeem_hint: Option<String>,
}

/// Shared non-secret telemetry record written at `<cache_dir>/pace/web-telemetry/<provider>.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebTelemetryFile {
    /// Contract version (`WEB_TELEMETRY_SCHEMA_VERSION`).
    pub schema_version: u32,
    /// Closed Tier-1 provider identifier.
    pub provider: ProviderId,
    /// Telemetry producer (`webview` or `extension`).
    pub source: WebTelemetrySource,
    /// Display tier/plan label (e.g. `"Claude Pro"`, `"ChatGPT Plus"`).
    pub plan_label: String,
    /// Optional non-secret account or workspace scope label (e.g. `"Personal"`, `"Work"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_label: Option<String>,
    /// Capture timestamp in UNIX seconds.
    pub captured_at_unix_secs: u64,
    /// Ordered list of normalized quota windows.
    #[serde(default)]
    pub windows: Vec<WebTelemetryWindow>,
    /// Optional sanitized status note when windows are degraded/unavailable due to format errors.
    #[serde(default)]
    pub error_note: Option<String>,
    /// Optional sanitized informational note when a signed-in web app exposes no numeric quota meters.
    #[serde(default)]
    pub unsupported_note: Option<String>,
    /// Optional sanitized summary of redeemable quota-reset tokens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_tokens: Option<WebTelemetryResetTokens>,
}

/// Result of reading `<cache_dir>/pace/web-telemetry/<provider>.json`.
#[derive(Debug, Clone, PartialEq)]
pub enum WebTelemetryLoad {
    /// No telemetry file exists for this provider.
    Missing,
    /// Validated schema JSON was loaded cleanly.
    Loaded(Box<WebTelemetryFile>),
    /// File existed on disk but could not be read or violated schema rules.
    Corrupt(String),
}

/// Strips control characters, collapses whitespace, and bounds text length.
#[must_use]
pub fn sanitize_telemetry_text(raw: &str, max_chars: usize) -> Option<String> {
    if max_chars == 0 {
        return None;
    }
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let bounded: String = collapsed.chars().take(max_chars).collect();
    let trimmed = bounded.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Sanitizes an account scope label without silently truncating oversized identifiers,
/// treating labels exceeding [`MAX_PLAN_LABEL_CHARS`] as unverified (`None`).
#[must_use]
pub(crate) fn sanitize_account_label(raw: &str) -> Option<NonEmptyLabel> {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() || collapsed.chars().count() > MAX_PLAN_LABEL_CHARS {
        None
    } else {
        NonEmptyLabel::new(collapsed).ok()
    }
}

/// Returns the canonical path `<cache_root>/pace/web-telemetry/<provider>.json`.
#[must_use]
pub fn web_telemetry_path(cache_root: &Path, id: ProviderId) -> PathBuf {
    cache_root
        .join("pace")
        .join("web-telemetry")
        .join(format!("{}.json", id.cli_slug()))
}

fn web_telemetry_dir_specs(fs: &dyn FileSystem) -> Vec<(String, Vec<&'static str>)> {
    let mut specs = Vec::new();
    if let Some(cache) = fs.cache_dir() {
        specs.push((cache, vec!["pace", "web-telemetry"]));
    }
    if let Some(home) = fs.home_dir() {
        let home_cache = join_path(home, &[".cache"]);
        if !specs.iter().any(|(base, _)| base == &home_cache) {
            specs.push((home.to_owned(), vec![".cache", "pace", "web-telemetry"]));
        }
    }
    specs
}

/// Loads `web-telemetry/<provider>.json` for `id` if web connectors support that provider.
#[must_use]
pub fn load_web_telemetry(fs: &dyn FileSystem, id: ProviderId) -> WebTelemetryLoad {
    if !supports_web_connector(id) {
        return WebTelemetryLoad::Missing;
    }

    let filename = format!("{}.json", id.cli_slug());
    for (base, subdirs) in web_telemetry_dir_specs(fs) {
        let dir = match crate::cache::check_real_parent_dir(fs, &base, &subdirs) {
            Ok(Some(dir)) => dir,
            Ok(None) => continue,
            Err(err) => return WebTelemetryLoad::Corrupt(err.to_string()),
        };
        let path = join_path(&dir, &[&filename]);
        match fs.read_regular_bytes_bounded(&path, MAX_WEB_TELEMETRY_FILE_BYTES) {
            Ok((bytes, truncated)) => {
                if truncated || bytes.len() > MAX_WEB_TELEMETRY_FILE_BYTES {
                    return WebTelemetryLoad::Corrupt(format!(
                        "web telemetry file exceeds {MAX_WEB_TELEMETRY_FILE_BYTES} byte limit"
                    ));
                }
                let Ok(raw) = std::str::from_utf8(&bytes) else {
                    return WebTelemetryLoad::Corrupt(
                        "web telemetry file is not valid UTF-8".to_owned(),
                    );
                };
                return match serde_json::from_str::<WebTelemetryFile>(raw) {
                    Ok(parsed) => WebTelemetryLoad::Loaded(Box::new(parsed)),
                    Err(err) => {
                        WebTelemetryLoad::Corrupt(format!("invalid web telemetry JSON: {err}"))
                    }
                };
            }
            Err(FsError::NotFound(_)) => {}
            Err(err) => return WebTelemetryLoad::Corrupt(err.to_string()),
        }
    }

    WebTelemetryLoad::Missing
}

fn normalize_web_reset_tokens(
    raw: Option<&WebTelemetryResetTokens>,
) -> Option<WebTelemetryResetTokens> {
    let rt = raw?;
    if rt.available_count == 0 {
        return None;
    }
    Some(WebTelemetryResetTokens {
        available_count: rt.available_count,
        usable_now: rt.usable_now,
        requires_limit: rt.requires_limit,
        earliest_expires_at_unix_secs: rt.earliest_expires_at_unix_secs.filter(|&ts| ts > 0),
        scope_label: rt
            .scope_label
            .as_deref()
            .and_then(|s| sanitize_telemetry_text(s, crate::cache::MAX_RESET_SCOPE_LABEL_CHARS)),
        redeem_hint: rt
            .redeem_hint
            .as_deref()
            .and_then(|s| sanitize_telemetry_text(s, crate::cache::MAX_RESET_REDEEM_HINT_CHARS)),
    })
}

fn web_reset_tokens_to_summary(
    raw: Option<&WebTelemetryResetTokens>,
    now: u64,
) -> Option<ResetTokensSummary> {
    let norm = normalize_web_reset_tokens(raw)?;
    let summary = ResetTokensSummary {
        available_count: norm.available_count,
        usable_now: norm.usable_now,
        requires_limit: norm.requires_limit,
        earliest_expires_at_unix_secs: norm.earliest_expires_at_unix_secs,
        scope_label: norm.scope_label.and_then(|s| NonEmptyLabel::new(s).ok()),
        redeem_hint: norm.redeem_hint.and_then(|s| NonEmptyLabel::new(s).ok()),
    };
    summary.is_active_at(now).then_some(summary)
}

fn validate_and_normalize_file(file: &WebTelemetryFile) -> Result<WebTelemetryFile, String> {
    if file.schema_version != WEB_TELEMETRY_SCHEMA_VERSION {
        return Err(format!(
            "unsupported web telemetry schema_version {}",
            file.schema_version
        ));
    }
    if !supports_web_connector(file.provider) {
        return Err(format!(
            "provider `{}` does not support web telemetry",
            file.provider.cli_slug()
        ));
    }
    if file.captured_at_unix_secs == 0 {
        return Err("web telemetry captured_at_unix_secs must be non-zero".to_owned());
    }

    let plan_label = sanitize_telemetry_text(&file.plan_label, MAX_PLAN_LABEL_CHARS)
        .unwrap_or_else(|| file.provider.display_name().to_owned());
    let account_label = file
        .account_label
        .as_deref()
        .and_then(sanitize_account_label)
        .map(|label| label.as_str().to_owned());
    let error_note = file
        .error_note
        .as_deref()
        .and_then(|note| sanitize_telemetry_text(note, MAX_ERROR_NOTE_CHARS));
    let unsupported_note = file
        .unsupported_note
        .as_deref()
        .and_then(|note| sanitize_telemetry_text(note, MAX_ERROR_NOTE_CHARS));

    if file.windows.len() > MAX_WEB_TELEMETRY_WINDOWS {
        return Err(format!(
            "web telemetry exceeds max window count ({MAX_WEB_TELEMETRY_WINDOWS})"
        ));
    }

    if file.windows.is_empty() && error_note.is_none() && unsupported_note.is_none() {
        return Err(
            "web telemetry must contain at least one window or an error_note/unsupported_note"
                .to_owned(),
        );
    }

    let mut normalized_windows = Vec::with_capacity(file.windows.len());
    for w in &file.windows {
        let used = Ratio::clamped(w.used_ratio)
            .map_err(|err| format!("invalid web telemetry used_ratio: {err}"))?;
        let elapsed = match w.elapsed_ratio {
            Some(r) => Some(
                Ratio::clamped(r)
                    .map_err(|err| format!("invalid web telemetry elapsed_ratio: {err}"))?,
            ),
            None => None,
        };
        if let Some(secs) = w.window_secs {
            WindowDuration::new(secs)
                .map_err(|err| format!("invalid web telemetry window_secs: {err}"))?;
        }
        if let Some(cost) = w.cost_usd {
            UsdAmount::new(cost).map_err(|err| format!("invalid web telemetry cost_usd: {err}"))?;
        }
        if let Some(budget) = w.budget_usd {
            UsdAmount::new(budget)
                .map_err(|err| format!("invalid web telemetry budget_usd: {err}"))?;
        }
        let pool_label = w
            .pool_label
            .as_deref()
            .and_then(|s| sanitize_telemetry_text(s, MAX_POOL_LABEL_CHARS));
        let resets_at_iso = w
            .resets_at_iso
            .as_deref()
            .and_then(|s| sanitize_telemetry_text(s, MAX_ISO_CHARS));

        normalized_windows.push(WebTelemetryWindow {
            kind: w.kind,
            pool_label,
            used_ratio: used.get(),
            elapsed_ratio: elapsed.map(Ratio::get),
            window_secs: w.window_secs,
            resets_at_unix: w.resets_at_unix,
            resets_at_iso,
            cost_usd: w.cost_usd,
            budget_usd: w.budget_usd,
        });
    }

    let reset_tokens = normalize_web_reset_tokens(file.reset_tokens.as_ref());

    Ok(WebTelemetryFile {
        schema_version: WEB_TELEMETRY_SCHEMA_VERSION,
        provider: file.provider,
        source: file.source,
        plan_label,
        account_label,
        captured_at_unix_secs: file.captured_at_unix_secs,
        windows: normalized_windows,
        error_note,
        unsupported_note,
        reset_tokens,
    })
}

#[cfg(unix)]
fn set_unix_dir_owner_only(dir: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;

    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
        .map_err(|err| format!("failed to set permissions on {}: {err}", dir.display()))
}

#[cfg(not(unix))]
#[allow(
    clippy::unnecessary_wraps,
    reason = "2026-12-14: signature matches Unix helper without conditional callsites"
)]
const fn set_unix_dir_owner_only(_dir: &Path) -> Result<(), String> {
    Ok(())
}

#[cfg(unix)]
fn set_unix_file_owner_only(file: &fs::File) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;

    file.set_permissions(fs::Permissions::from_mode(0o600))
        .map_err(|err| format!("failed to set file permissions: {err}"))
}

#[cfg(not(unix))]
#[allow(
    clippy::unnecessary_wraps,
    reason = "2026-12-14: signature matches Unix helper without conditional callsites"
)]
const fn set_unix_file_owner_only(_file: &fs::File) -> Result<(), String> {
    Ok(())
}

/// Validates, sanitizes, and atomically writes `<cache_root>/pace/web-telemetry/<provider>.json`,
/// invalidating any cached `last-snapshot.json`.
///
/// # Errors
///
/// Returns an error if validation fails or writing/persisting the file fails.
pub fn write_web_telemetry_atomic(
    cache_root: &Path,
    file: &WebTelemetryFile,
) -> Result<PathBuf, String> {
    let normalized = validate_and_normalize_file(file)?;
    let target = web_telemetry_path(cache_root, normalized.provider);
    let Some(parent) = target.parent() else {
        return Err("unable to resolve parent directory for web telemetry".to_owned());
    };
    fs::create_dir_all(parent)
        .map_err(|err| format!("failed to create {}: {err}", parent.display()))?;
    set_unix_dir_owner_only(parent)?;

    let encoded = serde_json::to_string_pretty(&normalized)
        .map_err(|err| format!("failed to serialize web telemetry: {err}"))?;
    let mut tmp = NamedTempFile::new_in(parent)
        .map_err(|err| format!("failed to create temp file in {}: {err}", parent.display()))?;
    set_unix_file_owner_only(tmp.as_file())?;
    tmp.write_all(encoded.as_bytes())
        .map_err(|err| format!("failed to write web telemetry: {err}"))?;
    tmp.flush()
        .map_err(|err| format!("failed to flush web telemetry: {err}"))?;
    tmp.as_file()
        .sync_all()
        .map_err(|err| format!("failed to sync web telemetry: {err}"))?;
    tmp.persist(&target)
        .map_err(|err| format!("failed to persist {}: {}", target.display(), err.error))?;

    let _ = fs::remove_file(cache_root.join("pace").join("last-snapshot.json"));
    Ok(target)
}

/// Removes `<cache_root>/pace/web-telemetry/<provider>.json` and persisted web allowance history
/// for `id` if present, and invalidates `last-snapshot.json`.
///
/// # Errors
///
/// Returns an error if deleting the existing telemetry file or clearing persisted web history fails
/// (other than `NotFound`).
pub fn remove_web_telemetry(cache_root: &Path, id: ProviderId) -> Result<bool, String> {
    let target = web_telemetry_path(cache_root, id);
    let removed_telemetry = match fs::remove_file(&target) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(format!("failed to remove {}: {err}", target.display())),
    };
    let _ = fs::remove_file(cache_root.join("pace").join("last-snapshot.json"));
    let removed_history = crate::history::remove_web_allowance_history(cache_root, id);
    match (removed_telemetry, removed_history) {
        (Ok(t), Ok(h)) => Ok(t || h),
        (Err(e1), Err(e2)) => Err(format!("{e1}; {e2}")),
        (Err(e), Ok(_)) | (Ok(_), Err(e)) => Err(e),
    }
}

/// Typed reason a web connector needs user attention.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum WebAttentionKind {
    /// Web session expired or hit a verification challenge; prompt Reconnect.
    #[default]
    SessionExpired,
    /// Disconnecting the web session did not finish cleanup; route to Disconnect / Settings.
    DisconnectIncomplete,
}

/// Non-secret connector attention state mirrored per provider so CLI and TUI see stopped web syncs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebConnectorAttention {
    /// Typed attention classification so cleanup errors never prompt Reconnect.
    #[serde(default)]
    pub kind: WebAttentionKind,
    /// Sanitized human-readable reason the web connector stopped syncing.
    pub reason: String,
    /// UNIX timestamp when attention state was recorded.
    pub updated_at_unix_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WebConnectorAttentionFile {
    schema_version: u32,
    provider: ProviderId,
    #[serde(default)]
    kind: WebAttentionKind,
    reason: String,
    updated_at_unix_secs: u64,
}

/// Returns the canonical path `<cache_root>/pace/web-telemetry/<provider>.attention.json`.
#[must_use]
pub fn web_connector_attention_path(cache_root: &Path, id: ProviderId) -> PathBuf {
    cache_root
        .join("pace")
        .join("web-telemetry")
        .join(format!("{}.attention.json", id.cli_slug()))
}

/// Loads mirrored non-secret web-connector attention state for `id`, if present and valid.
#[must_use]
pub fn load_web_connector_attention(
    fs: &dyn FileSystem,
    id: ProviderId,
) -> Option<WebConnectorAttention> {
    if !supports_web_connector(id) {
        return None;
    }
    let filename = format!("{}.attention.json", id.cli_slug());
    for (base, subdirs) in web_telemetry_dir_specs(fs) {
        let dir = match crate::cache::check_real_parent_dir(fs, &base, &subdirs) {
            Ok(Some(dir)) => dir,
            Ok(None) => continue,
            Err(_) => return None,
        };
        let path = join_path(&dir, &[&filename]);
        match fs.read_regular_bytes_bounded(&path, MAX_WEB_TELEMETRY_FILE_BYTES) {
            Ok((bytes, false)) => {
                let raw = std::str::from_utf8(&bytes).ok()?;
                let parsed = serde_json::from_str::<WebConnectorAttentionFile>(raw).ok()?;
                if parsed.schema_version != WEB_TELEMETRY_SCHEMA_VERSION || parsed.provider != id {
                    return None;
                }
                return Some(WebConnectorAttention {
                    kind: parsed.kind,
                    reason: parsed.reason,
                    updated_at_unix_secs: parsed.updated_at_unix_secs,
                });
            }
            Ok((_, true)) | Err(FsError::NotFound(_)) => {}
            Err(_) => return None,
        }
    }
    None
}

/// Atomically updates or removes `<cache_root>/pace/web-telemetry/<provider>.attention.json`.
///
/// Only invalidates `last-snapshot.json` when the stored attention file actually changes.
///
/// # Errors
///
/// Returns an error if validation or file persistence fails.
pub fn write_web_connector_attention_atomic(
    cache_root: &Path,
    id: ProviderId,
    attention: Option<&WebConnectorAttention>,
) -> Result<(), String> {
    if !supports_web_connector(id) {
        return Err(format!(
            "provider `{}` does not support web telemetry",
            id.cli_slug()
        ));
    }
    let target = web_connector_attention_path(cache_root, id);
    let Some(attn) = attention else {
        let removed = match fs::remove_file(&target) {
            Ok(()) => true,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
            Err(err) => return Err(format!("failed to remove {}: {err}", target.display())),
        };
        if removed {
            let _ = fs::remove_file(cache_root.join("pace").join("last-snapshot.json"));
        }
        return Ok(());
    };

    let next = WebConnectorAttentionFile {
        schema_version: WEB_TELEMETRY_SCHEMA_VERSION,
        provider: id,
        kind: attn.kind,
        reason: sanitize_telemetry_text(&attn.reason, MAX_ERROR_NOTE_CHARS)
            .unwrap_or_else(|| "Web session needs sign-in".to_owned()),
        updated_at_unix_secs: attn.updated_at_unix_secs,
    };
    if let Ok(bytes) = fs::read(&target)
        && bytes.len() <= MAX_WEB_TELEMETRY_FILE_BYTES
        && let Ok(existing) = serde_json::from_slice::<WebConnectorAttentionFile>(&bytes)
        && existing == next
    {
        return Ok(());
    }

    let Some(parent) = target.parent() else {
        return Err("unable to resolve parent directory for connector attention".to_owned());
    };
    fs::create_dir_all(parent)
        .map_err(|err| format!("failed to create {}: {err}", parent.display()))?;
    set_unix_dir_owner_only(parent)?;
    let encoded = serde_json::to_string_pretty(&next)
        .map_err(|err| format!("failed to serialize connector attention: {err}"))?;
    let mut tmp = NamedTempFile::new_in(parent)
        .map_err(|err| format!("failed to create temp file in {}: {err}", parent.display()))?;
    set_unix_file_owner_only(tmp.as_file())?;
    tmp.write_all(encoded.as_bytes())
        .map_err(|err| format!("failed to write connector attention: {err}"))?;
    tmp.flush()
        .map_err(|err| format!("failed to flush connector attention: {err}"))?;
    tmp.as_file()
        .sync_all()
        .map_err(|err| format!("failed to sync connector attention: {err}"))?;
    tmp.persist(&target)
        .map_err(|err| format!("failed to persist {}: {}", target.display(), err.error))?;
    let _ = fs::remove_file(cache_root.join("pace").join("last-snapshot.json"));
    Ok(())
}

fn hash_candidate_file(
    hasher: &mut sha2::Sha256,
    fs: &dyn FileSystem,
    base: &str,
    subdirs: &[&str],
    filename: &str,
) {
    use sha2::Digest as _;

    let logical = join_path(&join_path(base, subdirs), &[filename]);
    hasher.update(logical.as_bytes());
    hasher.update(b"=");
    match crate::cache::check_real_parent_dir(fs, base, subdirs) {
        Ok(Some(dir)) => {
            let path = join_path(&dir, &[filename]);
            match fs.read_regular_bytes_bounded(&path, MAX_WEB_TELEMETRY_FILE_BYTES) {
                Ok((bytes, false)) => {
                    hasher.update(b"ok:");
                    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
                    hasher.update(len.to_le_bytes());
                    hasher.update(b":");
                    hasher.update(&bytes);
                }
                Ok((_, true)) => hasher.update(b"oversize"),
                Err(FsError::NotFound(_)) => hasher.update(b"missing"),
                Err(_) => hasher.update(b"err"),
            }
        }
        Ok(None) => hasher.update(b"missing"),
        Err(_) => hasher.update(b"err"),
    }
    hasher.update(b";");
}

fn provider_web_state_fingerprint(fs: &dyn FileSystem, id: ProviderId) -> String {
    use sha2::{Digest as _, Sha256};
    use std::fmt::Write as _;

    let specs = web_telemetry_dir_specs(fs);
    let tel_name = format!("{}.json", id.cli_slug());
    let attn_name = format!("{}.attention.json", id.cli_slug());
    let mut hasher = Sha256::new();
    hasher.update(id.cli_slug().as_bytes());
    hasher.update(b":tel:");
    for (base, subdirs) in &specs {
        hash_candidate_file(&mut hasher, fs, base, subdirs, &tel_name);
    }
    hasher.update(b":attn:");
    for (base, subdirs) in &specs {
        hash_candidate_file(&mut hasher, fs, base, subdirs, &attn_name);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

pub(crate) fn web_telemetry_provider_fingerprints(
    fs: &dyn FileSystem,
) -> std::collections::BTreeMap<ProviderId, String> {
    WEB_CONNECTOR_PROVIDERS
        .iter()
        .copied()
        .map(|id| (id, provider_web_state_fingerprint(fs, id)))
        .collect()
}

pub(crate) fn aggregate_web_state_fingerprint(
    by_provider: &std::collections::BTreeMap<ProviderId, String>,
) -> String {
    use sha2::{Digest as _, Sha256};
    use std::fmt::Write as _;

    let mut hasher = Sha256::new();
    for id in WEB_CONNECTOR_PROVIDERS {
        hasher.update(id.cli_slug().as_bytes());
        hasher.update(b"=");
        if let Some(fp) = by_provider.get(&id) {
            hasher.update(fp.as_bytes());
        }
        hasher.update(b"\n");
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

pub(crate) fn web_telemetry_state_fingerprint(fs: &dyn FileSystem) -> String {
    aggregate_web_state_fingerprint(&web_telemetry_provider_fingerprints(fs))
}

fn attention_to_attempt(attn: &WebConnectorAttention) -> RefreshAttempt {
    let kind = match attn.kind {
        WebAttentionKind::SessionExpired => RefreshAttemptKind::NeedsAttention,
        WebAttentionKind::DisconnectIncomplete => RefreshAttemptKind::DisconnectIncomplete,
    };
    RefreshAttempt {
        kind,
        attempted_at_unix_secs: attn.updated_at_unix_secs,
        detail: sanitize_telemetry_text(&attn.reason, MAX_ERROR_NOTE_CHARS)
            .and_then(|s| NonEmptyLabel::new(s).ok()),
        retry_after_unix_secs: None,
    }
}

fn build_web_quota_window(
    w: &WebTelemetryWindow,
    captured_at: u64,
    now: u64,
) -> Result<Option<QuotaWindow>, &'static str> {
    let used = Ratio::clamped(w.used_ratio).map_err(|_| "Invalid used_ratio in web telemetry")?;
    let duration = match w.window_secs {
        Some(secs) => WindowDuration::new(secs).map_err(|_| "Zero window_secs in web telemetry")?,
        None => default_duration_for_kind(w.kind),
    };
    let cost_usd = match w.cost_usd {
        Some(v) => Some(UsdAmount::new(v).map_err(|_| "Invalid cost_usd in web telemetry")?),
        None => None,
    };
    let budget_usd = match w.budget_usd {
        Some(v) => Some(UsdAmount::new(v).map_err(|_| "Invalid budget_usd in web telemetry")?),
        None => None,
    };
    let pool_label = w
        .pool_label
        .as_deref()
        .and_then(|s| sanitize_telemetry_text(s, MAX_POOL_LABEL_CHARS))
        .and_then(|s| NonEmptyLabel::new(s).ok());
    let reset_ts = w.resets_at_unix.or_else(|| {
        w.resets_at_iso
            .as_deref()
            .and_then(|iso| sanitize_telemetry_text(iso, MAX_ISO_CHARS))
            .and_then(|iso| parse_rfc3339_unix(&iso))
    });
    let explicit_elapsed = match w.elapsed_ratio {
        Some(r) => Some(Ratio::clamped(r).map_err(|_| "Invalid elapsed_ratio in web telemetry")?),
        None => None,
    };
    if w.kind == WindowKind::Balance {
        let Some((eff_used, anchored_reset)) =
            crate::cache::resolve_balance_window_anchor(used, reset_ts, now)
        else {
            return Ok(None);
        };
        return Ok(Some(
            make_quota_window(
                WindowKind::Balance,
                pool_label,
                eff_used,
                None,
                duration,
                Some(captured_at),
                cost_usd,
                budget_usd,
            )
            .with_resets_at(anchored_reset),
        ));
    }
    let resolved = resolve_window_with_anchor(
        used,
        reset_ts,
        explicit_elapsed,
        duration,
        Some(captured_at),
        now,
    );
    if resolved.unobserved_since_reset {
        return Ok(None);
    }
    let effective_cost = if resolved.expired { None } else { cost_usd };

    Ok(Some(
        make_quota_window(
            w.kind,
            pool_label,
            resolved.used,
            resolved.elapsed,
            duration,
            Some(captured_at),
            effective_cost,
            budget_usd,
        )
        .with_resets_at(resolved.anchored_reset),
    ))
}

pub(crate) const fn is_web_telemetry_stale_or_future(captured_at: u64, now: u64) -> bool {
    captured_at > now.saturating_add(300)
        || now.saturating_sub(captured_at) > WEB_TELEMETRY_MAX_AGE_SECS
}

fn empty_windows_web_snapshot(
    expected_id: ProviderId,
    file: &WebTelemetryFile,
    detected_path: Option<String>,
) -> ProviderSnapshot {
    if let Some(unsupported_note) = file
        .unsupported_note
        .as_deref()
        .and_then(|s| sanitize_telemetry_text(s, MAX_ERROR_NOTE_CHARS))
    {
        return make_unconfigured(
            expected_id,
            SourceHealth::DetectedNoApi,
            detected_path,
            &unsupported_note,
        );
    }
    let note = file
        .error_note
        .as_deref()
        .and_then(|s| sanitize_telemetry_text(s, MAX_ERROR_NOTE_CHARS))
        .unwrap_or_else(|| "Web telemetry contains zero quota windows".to_owned());
    make_degraded(expected_id, detected_path, &note)
}

/// Converts a [`WebTelemetryFile`] into a validated [`ProviderSnapshot`].
#[must_use]
pub fn snapshot_from_web_telemetry(
    expected_id: ProviderId,
    file: &WebTelemetryFile,
    detected_path: Option<String>,
    clock: &dyn Clock,
) -> ProviderSnapshot {
    if file.schema_version != WEB_TELEMETRY_SCHEMA_VERSION {
        return make_degraded(
            expected_id,
            detected_path,
            "Unsupported web telemetry schema_version",
        );
    }
    if file.provider != expected_id {
        return make_degraded(
            expected_id,
            detected_path,
            "Mismatched provider identifier in web telemetry file",
        );
    }

    let now = clock.now_unix_secs();
    if file.captured_at_unix_secs == 0
        || is_web_telemetry_stale_or_future(file.captured_at_unix_secs, now)
    {
        let msg = "Web telemetry is stale (>24h) or ahead of clock — sync or sign in again";
        return make_degraded(expected_id, detected_path, msg)
            .with_last_attempt(Some(make_stale_attempt(now, msg)));
    }

    if file.windows.len() > MAX_WEB_TELEMETRY_WINDOWS {
        return make_degraded(
            expected_id,
            detected_path,
            "Web telemetry exceeds max window count",
        );
    }

    if file.windows.is_empty() {
        return empty_windows_web_snapshot(expected_id, file, detected_path);
    }

    let mut windows = Vec::with_capacity(file.windows.len());
    let mut dropped_expired = 0usize;
    for w in &file.windows {
        match build_web_quota_window(w, file.captured_at_unix_secs, now) {
            Ok(Some(win)) => windows.push(win),
            Ok(None) => dropped_expired += 1,
            Err(reason) => return make_degraded(expected_id, detected_path, reason),
        }
    }

    if windows.is_empty() && dropped_expired > 0 {
        let msg = "Quota windows reset since last web sync — sync or sign in again";
        return make_degraded(expected_id, detected_path, msg)
            .with_last_attempt(Some(make_stale_attempt(now, msg)));
    }

    let plan_label = sanitize_telemetry_text(&file.plan_label, MAX_PLAN_LABEL_CHARS)
        .and_then(|s| NonEmptyLabel::new(s).ok())
        .unwrap_or_else(|| static_label(expected_id.display_name()));
    let account_label = file
        .account_label
        .as_deref()
        .and_then(sanitize_account_label);

    let source_health = match file.source {
        WebTelemetrySource::Webview => SourceHealth::WebSession,
        WebTelemetrySource::Extension => SourceHealth::BrowserExtension,
    };
    let last_attempt = (dropped_expired > 0).then(|| {
        make_stale_attempt(
            now,
            "Shorter window reset since last web sync — refresh for live data",
        )
    });

    let reset_tokens = web_reset_tokens_to_summary(file.reset_tokens.as_ref(), now);

    ProviderSnapshot {
        id: expected_id,
        display_name: static_label(expected_id.display_name()),
        short_code: static_label(expected_id.short_code()),
        account_label,
        account_active: None,
        source_health,
        detected_path,
        state: ProviderState::Active {
            plan_label,
            windows,
            sparkline: Vec::new(),
            allowance_history: Vec::new(),
            top_attribution: None,
        },
        last_attempt,
        reset_tokens,
        quota_model: None,
        credit_balances: Vec::new(),
    }
}

fn max_observed_secs(windows: &[QuotaWindow]) -> u64 {
    windows
        .iter()
        .filter_map(|w| w.observed_at_unix_secs)
        .max()
        .unwrap_or(0)
}

fn accounts_match(local: Option<&NonEmptyLabel>, web: Option<&NonEmptyLabel>) -> bool {
    match (local, web) {
        (Some(a), Some(b)) => a.as_str().trim() == b.as_str().trim(),
        _ => false,
    }
}

fn enrich_web_snapshot_with_local(
    web: &mut ProviderSnapshot,
    local_account: Option<&NonEmptyLabel>,
    local_sparkline: Vec<u8>,
    local_attribution: Option<pace_core::AttributionSummary>,
) {
    if !accounts_match(local_account, web.account_label.as_ref()) {
        // Keep unlabelled web accounts unknown and never carry local activity across unverified accounts.
        return;
    }
    if let ProviderState::Active {
        sparkline,
        top_attribution,
        ..
    } = &mut web.state
    {
        if local_sparkline.len() > 1 {
            *sparkline = local_sparkline;
        }
        *top_attribution = local_attribution;
    }
}

fn resolve_merged_web_attempt(
    attention: Option<&WebConnectorAttention>,
    captured_at: u64,
    web_is_incomplete_or_stale: bool,
    local_attempt: Option<&RefreshAttempt>,
    web_attempt: Option<RefreshAttempt>,
) -> Option<RefreshAttempt> {
    if let Some(attn) = attention
        && (attn.kind == WebAttentionKind::DisconnectIncomplete
            || attn.updated_at_unix_secs >= captured_at)
    {
        return Some(attention_to_attempt(attn));
    }
    if web_is_incomplete_or_stale
        && let Some(local_att) = local_attempt
        && local_att.is_failure()
    {
        let prefer_local = web_attempt.is_none()
            || matches!(
                local_att.kind,
                RefreshAttemptKind::AuthExpired
                    | RefreshAttemptKind::KeychainDenied
                    | RefreshAttemptKind::RateLimited
            );
        if prefer_local {
            return Some(local_att.clone());
        }
    }
    web_attempt
}

fn apply_disconnect_incomplete_attention(
    mut snap: ProviderSnapshot,
    attention: Option<&WebConnectorAttention>,
) -> ProviderSnapshot {
    if let Some(attn) = attention
        && attn.kind == WebAttentionKind::DisconnectIncomplete
    {
        snap.last_attempt = Some(attention_to_attempt(attn));
    }
    snap
}

/// Merges a probed `local` snapshot with `<cache_dir>/pace/web-telemetry/<provider>.json`.
///
/// The fresher non-stale source wins while preserving local `detected_path`, attribution, and
/// multi-point sparkline history when web telemetry replaces an older local sample.
#[must_use]
pub fn merge_with_web_telemetry(
    fs: &dyn FileSystem,
    clock: &dyn Clock,
    local: ProviderSnapshot,
) -> ProviderSnapshot {
    if !supports_web_connector(local.id) {
        return local;
    }

    let attention = load_web_connector_attention(fs, local.id);
    let now = clock.now_unix_secs();

    match load_web_telemetry(fs, local.id) {
        WebTelemetryLoad::Missing => {
            if let Some(attn) = &attention
                && (attn.kind == WebAttentionKind::DisconnectIncomplete
                    || (matches!(local.state, ProviderState::Unconfigured { .. })
                        && local.last_attempt.is_none()))
            {
                return local.with_last_attempt(Some(attention_to_attempt(attn)));
            }
            local
        }
        WebTelemetryLoad::Corrupt(err) => {
            if matches!(local.state, ProviderState::Unconfigured { .. }) {
                let mut degraded = make_degraded(local.id, local.detected_path, &err);
                degraded.last_attempt = attention
                    .as_ref()
                    .map(attention_to_attempt)
                    .or(local.last_attempt);
                degraded
            } else {
                apply_disconnect_incomplete_attention(local, attention.as_ref())
            }
        }
        WebTelemetryLoad::Loaded(file) => {
            let mut web =
                snapshot_from_web_telemetry(local.id, &file, local.detected_path.clone(), clock);
            let web_is_incomplete_or_stale = !matches!(web.state, ProviderState::Active { .. })
                || web
                    .last_attempt
                    .as_ref()
                    .is_some_and(RefreshAttempt::is_failure)
                || now.saturating_sub(file.captured_at_unix_secs) >= WEB_TELEMETRY_STALE_WARN_SECS;
            let resolve_web_attempt = |web_attempt: Option<RefreshAttempt>| {
                resolve_merged_web_attempt(
                    attention.as_ref(),
                    file.captured_at_unix_secs,
                    web_is_incomplete_or_stale,
                    local.last_attempt.as_ref(),
                    web_attempt,
                )
            };
            match (&local.state, &web.state) {
                (
                    ProviderState::Active {
                        windows: local_windows,
                        sparkline: local_sparkline,
                        top_attribution: local_attr,
                        ..
                    },
                    ProviderState::Active {
                        windows: web_windows,
                        ..
                    },
                ) => {
                    if max_observed_secs(web_windows) > max_observed_secs(local_windows) {
                        enrich_web_snapshot_with_local(
                            &mut web,
                            local.account_label.as_ref(),
                            local_sparkline.clone(),
                            local_attr.clone(),
                        );
                        web.last_attempt = resolve_web_attempt(web.last_attempt);
                        web
                    } else {
                        apply_disconnect_incomplete_attention(local, attention.as_ref())
                    }
                }
                (
                    ProviderState::Unconfigured { .. } | ProviderState::Degraded { .. },
                    ProviderState::Active { .. },
                )
                | (ProviderState::Unconfigured { .. }, ProviderState::Degraded { .. }) => {
                    web.last_attempt = resolve_web_attempt(web.last_attempt);
                    web
                }
                (ProviderState::Unconfigured { .. }, ProviderState::Unconfigured { .. })
                    if web.source_health == SourceHealth::DetectedNoApi =>
                {
                    web.last_attempt = resolve_web_attempt(web.last_attempt);
                    web
                }
                _ => apply_disconnect_incomplete_attention(local, attention.as_ref()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_WEB_TELEMETRY_FILE_BYTES, MAX_WEB_TELEMETRY_WINDOWS, WEB_TELEMETRY_SCHEMA_VERSION,
        WebTelemetryFile, WebTelemetryLoad, WebTelemetrySource, WebTelemetryWindow,
        load_web_telemetry, merge_with_web_telemetry, remove_web_telemetry,
        snapshot_from_web_telemetry, web_telemetry_path, write_web_telemetry_atomic,
    };
    use crate::RealFileSystem;
    use pace_core::{
        AttributionSummary, NonEmptyLabel, ProviderId, ProviderSnapshot, ProviderState, Ratio,
        RefreshAttempt, RefreshAttemptKind, SourceHealth, VirtualClock, WindowDuration, WindowKind,
        pacing::make_quota_window,
    };
    use std::fs;
    use tempfile::TempDir;

    fn sample_web_file(now: u64, source: WebTelemetrySource) -> WebTelemetryFile {
        WebTelemetryFile {
            schema_version: WEB_TELEMETRY_SCHEMA_VERSION,
            provider: ProviderId::ClaudePro,
            source,
            plan_label: "Claude Max\n\t".to_owned(),
            account_label: None,
            captured_at_unix_secs: now,
            windows: vec![WebTelemetryWindow {
                kind: WindowKind::Rolling5h,
                pool_label: None,
                used_ratio: 0.44,
                elapsed_ratio: None,
                window_secs: None,
                resets_at_unix: Some(now + 9_000),
                resets_at_iso: None,
                cost_usd: None,
                budget_usd: None,
            }],
            error_note: None,
            unsupported_note: None,
            reset_tokens: None,
        }
    }

    #[test]
    fn write_load_and_remove_web_telemetry_atomically_and_rejects_unknown_fields()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let last_snapshot = cache_root.join("pace").join("last-snapshot.json");
        fs::create_dir_all(last_snapshot.parent().ok_or("parent")?)?;
        fs::write(&last_snapshot, b"{}")?;

        let now = 1_765_000_000;
        let file = sample_web_file(now, WebTelemetrySource::Webview);
        let written = write_web_telemetry_atomic(&cache_root, &file)?;
        assert_eq!(
            written,
            web_telemetry_path(&cache_root, ProviderId::ClaudePro)
        );
        assert!(!last_snapshot.exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let dir_mode = fs::metadata(written.parent().ok_or("parent")?)?
                .permissions()
                .mode()
                & 0o777;
            let file_mode = fs::metadata(&written)?.permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
            assert_eq!(file_mode, 0o600);
        }

        let rfs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let WebTelemetryLoad::Loaded(loaded) = load_web_telemetry(&rfs, ProviderId::ClaudePro)
        else {
            return Err("expected Loaded web telemetry".into());
        };
        assert_eq!(loaded.plan_label, "Claude Max");

        // Unknown / secret-like keys are strictly rejected on deserialize.
        fs::write(
            &written,
            r#"{"schema_version":1,"provider":"claude_pro","source":"webview","plan_label":"Claude","captured_at_unix_secs":1765000000,"windows":[],"error_note":"ok","session_cookie":"secret"}"#,
        )?;
        assert!(matches!(
            load_web_telemetry(&rfs, ProviderId::ClaudePro),
            WebTelemetryLoad::Corrupt(_)
        ));

        fs::write(&last_snapshot, b"{}")?;
        assert!(remove_web_telemetry(&cache_root, ProviderId::ClaudePro)?);
        assert!(!written.exists());
        assert!(!last_snapshot.exists());
        assert!(!remove_web_telemetry(&cache_root, ProviderId::ClaudePro)?);
        Ok(())
    }

    #[test]
    fn snapshot_resets_expired_windows_and_rejects_stale_or_future()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000;
        let clock = VirtualClock::new(now);

        // Pre-reset capture whose reset passed must degrade instead of fabricating 0% idle.
        let mut pre_reset_expired = sample_web_file(now - 60, WebTelemetrySource::Extension);
        pre_reset_expired.windows[0].resets_at_unix = Some(now - 10);
        let pre_snap =
            snapshot_from_web_telemetry(ProviderId::ClaudePro, &pre_reset_expired, None, &clock);
        assert!(matches!(pre_snap.state, ProviderState::Degraded { .. }));
        assert_eq!(
            pre_snap.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::Stale)
        );

        // Post-reset capture (`captured_at >= resets_at`) resolves to 0% with no elapsed marker.
        let mut post_reset = sample_web_file(now - 10, WebTelemetrySource::Extension);
        post_reset.windows[0].resets_at_unix = Some(now - 60);
        let snap = snapshot_from_web_telemetry(ProviderId::ClaudePro, &post_reset, None, &clock);
        assert_eq!(snap.source_health, SourceHealth::BrowserExtension);
        let ProviderState::Active { windows, .. } = &snap.state else {
            return Err("expected Active state".into());
        };
        assert_eq!(windows[0].used, Ratio::ZERO);
        assert_eq!(windows[0].elapsed, None);

        // Web telemetry older than 24h must degrade with a Stale attempt.
        let mut stale_24h = post_reset.clone();
        stale_24h.captured_at_unix_secs = now - super::WEB_TELEMETRY_MAX_AGE_SECS - 1;
        let stale_snap =
            snapshot_from_web_telemetry(ProviderId::ClaudePro, &stale_24h, None, &clock);
        assert!(matches!(stale_snap.state, ProviderState::Degraded { .. }));
        assert_eq!(
            stale_snap.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::Stale)
        );

        let mut future = post_reset;
        future.captured_at_unix_secs = now + 600;
        assert!(matches!(
            snapshot_from_web_telemetry(ProviderId::ClaudePro, &future, None, &clock).state,
            ProviderState::Degraded { .. }
        ));
        Ok(())
    }

    #[test]
    fn merge_prefers_fresher_source_and_preserves_local_attribution_and_sparkline()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let now = 1_765_000_000;
        let clock = VirtualClock::new(now);
        let rfs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());

        // Web capture is fresher than local sample (now - 100 > now - 300).
        write_web_telemetry_atomic(
            &cache_root,
            &sample_web_file(now - 100, WebTelemetrySource::Webview),
        )?;

        let older_win = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::new(0.25)?,
            Some(Ratio::new(0.40)?),
            WindowDuration::ROLLING_5H,
            Some(now - 300),
            None,
            None,
        );
        let local_older = ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: NonEmptyLabel::new("Claude Pro")?,
            short_code: NonEmptyLabel::new("Claude")?,
            account_label: None,
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: Some("~/.claude".to_owned()),
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("Claude Pro")?,
                windows: vec![older_win],
                sparkline: vec![10, 15, 20, 25],
                allowance_history: Vec::new(),
                top_attribution: Some(AttributionSummary {
                    top_project: NonEmptyLabel::new("pace")?,
                    top_model: NonEmptyLabel::new("claude-sonnet-4-6")?,
                    cache_hit_ratio: Some(Ratio::new(0.8)?),
                }),
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };

        let merged = merge_with_web_telemetry(&rfs, &clock, local_older);
        assert_eq!(merged.source_health, SourceHealth::WebSession);
        assert_eq!(merged.detected_path.as_deref(), Some("~/.claude"));
        let ProviderState::Active {
            sparkline,
            top_attribution,
            windows,
            ..
        } = &merged.state
        else {
            return Err("expected Active merged snapshot".into());
        };
        assert_eq!(windows[0].used.percent_rounded(), 44);
        assert_eq!(*sparkline, Vec::<u8>::new());
        assert!(top_attribution.is_none());

        // When local is even fresher (now - 10 > now - 100), local wins.
        let newer_win = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::new(0.55)?,
            Some(Ratio::new(0.50)?),
            WindowDuration::ROLLING_5H,
            Some(now - 10),
            None,
            None,
        );
        let local_newer = ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: NonEmptyLabel::new("Claude Pro")?,
            short_code: NonEmptyLabel::new("Claude")?,
            account_label: None,
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: Some("~/.claude".to_owned()),
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("Claude Pro")?,
                windows: vec![newer_win],
                sparkline: vec![55],
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };
        let kept_local = merge_with_web_telemetry(&rfs, &clock, local_newer);
        assert_eq!(kept_local.source_health, SourceHealth::LiveLocal);
        Ok(())
    }

    #[test]
    fn merge_carries_local_attribution_for_matching_verified_accounts()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let now = 1_765_000_000;
        let clock = VirtualClock::new(now);
        let rfs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());

        let mut verified_web_file = sample_web_file(now - 50, WebTelemetrySource::Webview);
        verified_web_file.account_label = Some("Personal".to_owned());
        write_web_telemetry_atomic(&cache_root, &verified_web_file)?;

        let older_win = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::new(0.25)?,
            Some(Ratio::new(0.40)?),
            WindowDuration::ROLLING_5H,
            Some(now - 300),
            None,
            None,
        );
        let verified_local = ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: NonEmptyLabel::new("Claude Pro")?,
            short_code: NonEmptyLabel::new("Claude")?,
            account_label: Some(NonEmptyLabel::new("Personal")?),
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: Some("~/.claude".to_owned()),
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("Claude Pro")?,
                windows: vec![older_win],
                sparkline: vec![10, 15, 20, 25],
                allowance_history: Vec::new(),
                top_attribution: Some(AttributionSummary {
                    top_project: NonEmptyLabel::new("pace")?,
                    top_model: NonEmptyLabel::new("claude-sonnet-4-6")?,
                    cache_hit_ratio: Some(Ratio::new(0.8)?),
                }),
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };
        let verified_merged = merge_with_web_telemetry(&rfs, &clock, verified_local);
        assert_eq!(verified_merged.source_health, SourceHealth::WebSession);
        let ProviderState::Active {
            sparkline,
            top_attribution,
            ..
        } = &verified_merged.state
        else {
            return Err("expected Active verified merged snapshot".into());
        };
        assert_eq!(sparkline, &vec![10, 15, 20, 25]);
        assert!(top_attribution.is_some());
        Ok(())
    }

    #[test]
    fn enforces_window_and_file_size_caps_and_keeps_unsupported_non_degraded()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let now = 1_765_000_000;
        let clock = VirtualClock::new(now);
        let rfs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());

        let mut too_many = sample_web_file(now, WebTelemetrySource::Webview);
        too_many.windows = vec![too_many.windows[0].clone(); MAX_WEB_TELEMETRY_WINDOWS + 1];
        assert!(write_web_telemetry_atomic(&cache_root, &too_many).is_err());
        assert!(matches!(
            snapshot_from_web_telemetry(ProviderId::ClaudePro, &too_many, None, &clock).state,
            ProviderState::Degraded { .. }
        ));

        let mut bad_elapsed = sample_web_file(now, WebTelemetrySource::Webview);
        bad_elapsed.windows[0].elapsed_ratio = Some(f64::NAN);
        assert!(matches!(
            snapshot_from_web_telemetry(ProviderId::ClaudePro, &bad_elapsed, None, &clock).state,
            ProviderState::Degraded { .. }
        ));

        // Oversized file is reported Corrupt instead of read unboundedly.
        let gemini_path = web_telemetry_path(&cache_root, ProviderId::GoogleUltra);
        fs::create_dir_all(gemini_path.parent().ok_or("parent")?)?;
        let padded = format!(
            "{{\"schema_version\":1,\"provider\":\"google_ultra\",\"source\":\"webview\",\"plan_label\":\"{}\",\"captured_at_unix_secs\":{now},\"windows\":[]}}",
            "x".repeat(MAX_WEB_TELEMETRY_FILE_BYTES + 64)
        );
        fs::write(&gemini_path, padded)?;
        assert!(matches!(
            load_web_telemetry(&rfs, ProviderId::GoogleUltra),
            WebTelemetryLoad::Corrupt(_)
        ));

        // Signed-in unsupported provider maps to Unconfigured(DetectedNoApi) rather than Degraded.
        let unsupported_file = WebTelemetryFile {
            schema_version: WEB_TELEMETRY_SCHEMA_VERSION,
            provider: ProviderId::GoogleUltra,
            source: WebTelemetrySource::Webview,
            plan_label: "Google AI Ultra".to_owned(),
            account_label: None,
            captured_at_unix_secs: now,
            windows: Vec::new(),
            error_note: None,
            unsupported_note: Some("Gemini web lacks numeric quota meters".to_owned()),
            reset_tokens: None,
        };
        write_web_telemetry_atomic(&cache_root, &unsupported_file)?;
        let local_missing = ProviderSnapshot {
            id: ProviderId::GoogleUltra,
            display_name: NonEmptyLabel::new("Google Ultra")?,
            short_code: NonEmptyLabel::new("Gemini")?,
            account_label: None,
            account_active: None,
            source_health: SourceHealth::Missing,
            detected_path: None,
            state: ProviderState::Unconfigured {
                hint: NonEmptyLabel::new("missing")?,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };
        let merged = merge_with_web_telemetry(&rfs, &clock, local_missing);
        assert_eq!(merged.source_health, SourceHealth::DetectedNoApi);
        assert!(matches!(merged.state, ProviderState::Unconfigured { .. }));
        Ok(())
    }

    #[test]
    fn enforces_multiline_and_trailing_byte_size_caps() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let now = 1_765_000_000;
        let rfs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());

        // 1. Pretty-printed multi-line JSON exceeding 32 KiB must be rejected as Corrupt.
        let gemini_path = web_telemetry_path(&cache_root, ProviderId::GoogleUltra);
        fs::create_dir_all(gemini_path.parent().ok_or("parent")?)?;
        let multiline_oversized = format!(
            "{{\n  \"schema_version\": 1,\n  \"provider\": \"google_ultra\",\n  \"source\": \"webview\",\n  \"plan_label\": \"{}\",\n  \"captured_at_unix_secs\": {now},\n  \"windows\": []\n}}\n",
            "x".repeat(MAX_WEB_TELEMETRY_FILE_BYTES + 64)
        );
        fs::write(&gemini_path, multiline_oversized)?;
        assert!(matches!(
            load_web_telemetry(&rfs, ProviderId::GoogleUltra),
            WebTelemetryLoad::Corrupt(_)
        ));

        // 2. Valid JSON followed by `\n` and huge trailing bytes must also be rejected as Corrupt.
        let valid_prefix =
            serde_json::to_string(&sample_web_file(now, WebTelemetrySource::Webview))?;
        let claude_path = web_telemetry_path(&cache_root, ProviderId::ClaudePro);
        let trailing_junk = format!(
            "{valid_prefix}\n{}\n",
            "z".repeat(MAX_WEB_TELEMETRY_FILE_BYTES + 256)
        );
        fs::write(&claude_path, trailing_junk)?;
        assert!(matches!(
            load_web_telemetry(&rfs, ProviderId::ClaudePro),
            WebTelemetryLoad::Corrupt(_)
        ));
        Ok(())
    }

    #[test]
    fn merge_rescues_degraded_local_and_ignores_corrupt_web_over_active_local()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let now = 1_765_000_000;
        let clock = VirtualClock::new(now);
        let rfs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());

        // (Degraded local, Active web) rescues the provider using fresh web telemetry.
        let web_file = sample_web_file(now, WebTelemetrySource::Webview);
        write_web_telemetry_atomic(&cache_root, &web_file)?;
        let degraded_local = ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: NonEmptyLabel::new("Claude Pro")?,
            short_code: NonEmptyLabel::new("Claude")?,
            account_label: None,
            account_active: None,
            source_health: SourceHealth::ParseError,
            detected_path: Some("~/.claude".to_owned()),
            state: ProviderState::Degraded {
                reason: NonEmptyLabel::new("local CLI timeout")?,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };
        let rescued = merge_with_web_telemetry(&rfs, &clock, degraded_local);
        assert_eq!(rescued.source_health, SourceHealth::WebSession);
        assert!(matches!(rescued.state, ProviderState::Active { .. }));

        // (Active local, Corrupt web) must preserve active local state without downgrading.
        let chatgpt_path = web_telemetry_path(&cache_root, ProviderId::ChatGptPlus);
        fs::create_dir_all(chatgpt_path.parent().ok_or("parent")?)?;
        fs::write(&chatgpt_path, "{corrupt json")?;
        let local_win = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::new(0.25)?,
            Some(Ratio::new(0.50)?),
            WindowDuration::ROLLING_5H,
            Some(now + 3_600),
            None,
            None,
        );
        let active_local = ProviderSnapshot {
            id: ProviderId::ChatGptPlus,
            display_name: NonEmptyLabel::new("ChatGPT Plus")?,
            short_code: NonEmptyLabel::new("ChatGPT")?,
            account_label: None,
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: Some("~/.codex".to_owned()),
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("ChatGPT Plus")?,
                windows: vec![local_win],
                sparkline: vec![25],
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };
        let preserved = merge_with_web_telemetry(&rfs, &clock, active_local);
        assert_eq!(preserved.source_health, SourceHealth::LiveLocal);
        assert!(matches!(preserved.state, ProviderState::Active { .. }));
        Ok(())
    }

    #[test]
    fn merge_does_not_carry_local_attribution_across_mismatched_accounts()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let now = 1_765_000_000;
        let clock = VirtualClock::new(now);
        let rfs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());

        let mut web_file = sample_web_file(now - 50, WebTelemetrySource::Webview);
        web_file.account_label = Some("Work".to_owned());
        write_web_telemetry_atomic(&cache_root, &web_file)?;

        let older_win = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::new(0.20)?,
            Some(Ratio::new(0.40)?),
            WindowDuration::ROLLING_5H,
            Some(now - 300),
            None,
            None,
        );
        let local_personal = ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: NonEmptyLabel::new("Claude Pro")?,
            short_code: NonEmptyLabel::new("Claude")?,
            account_label: Some(NonEmptyLabel::new("Personal")?),
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: Some("~/.claude".to_owned()),
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("Claude Pro")?,
                windows: vec![older_win],
                sparkline: vec![10, 20, 30],
                allowance_history: Vec::new(),
                top_attribution: Some(AttributionSummary {
                    top_project: NonEmptyLabel::new("private-repo")?,
                    top_model: NonEmptyLabel::new("claude-sonnet-4-6")?,
                    cache_hit_ratio: Some(Ratio::new(0.8)?),
                }),
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };

        let merged = merge_with_web_telemetry(&rfs, &clock, local_personal);
        assert_eq!(merged.source_health, SourceHealth::WebSession);
        assert_eq!(
            merged.account_label.as_ref().map(NonEmptyLabel::as_str),
            Some("Work")
        );
        let ProviderState::Active {
            sparkline,
            top_attribution,
            ..
        } = merged.state
        else {
            return Err("expected Active merged snapshot".into());
        };
        assert_eq!(sparkline, Vec::<u8>::new());
        assert!(top_attribution.is_none());
        Ok(())
    }

    #[test]
    fn unlabelled_web_reading_does_not_inherit_local_account_label()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let now = 1_765_000_000;
        let clock = VirtualClock::new(now);
        let rfs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());

        // Web file has account_label: None (unverified identity).
        let web_file = sample_web_file(now - 50, WebTelemetrySource::Webview);
        write_web_telemetry_atomic(&cache_root, &web_file)?;

        let older_win = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::new(0.20)?,
            Some(Ratio::new(0.40)?),
            WindowDuration::ROLLING_5H,
            Some(now - 300),
            None,
            None,
        );
        let local_personal = ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: NonEmptyLabel::new("Claude Pro")?,
            short_code: NonEmptyLabel::new("Claude")?,
            account_label: Some(NonEmptyLabel::new("Personal")?),
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: Some("~/.claude".to_owned()),
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("Claude Pro")?,
                windows: vec![older_win],
                sparkline: vec![10, 20, 30],
                allowance_history: Vec::new(),
                top_attribution: Some(AttributionSummary {
                    top_project: NonEmptyLabel::new("private-repo")?,
                    top_model: NonEmptyLabel::new("claude-sonnet-4-6")?,
                    cache_hit_ratio: Some(Ratio::new(0.8)?),
                }),
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };

        let merged = merge_with_web_telemetry(&rfs, &clock, local_personal);
        assert_eq!(merged.source_health, SourceHealth::WebSession);
        assert!(merged.account_label.is_none());
        let ProviderState::Active {
            sparkline,
            top_attribution,
            ..
        } = merged.state
        else {
            return Err("expected Active merged snapshot".into());
        };
        assert_eq!(sparkline, Vec::<u8>::new());
        assert!(top_attribution.is_none());
        Ok(())
    }

    #[test]
    fn monthly_web_telemetry_keeps_resets_at_and_observation_id_across_refresh()
    -> Result<(), Box<dyn std::error::Error>> {
        use pace_core::build_dashboard;

        let now = 1_765_000_000;
        let reset_at = now + 1_296_000;
        let web_file = WebTelemetryFile {
            schema_version: WEB_TELEMETRY_SCHEMA_VERSION,
            provider: ProviderId::OpenCodeGo,
            plan_label: "OpenCode Go".to_owned(),
            account_label: Some("Personal".to_owned()),
            captured_at_unix_secs: now,
            source: WebTelemetrySource::Webview,
            windows: vec![WebTelemetryWindow {
                kind: WindowKind::Monthly,
                pool_label: None,
                used_ratio: 0.65,
                elapsed_ratio: None,
                window_secs: Some(WindowDuration::MONTHLY_30D.as_secs()),
                resets_at_unix: Some(reset_at),
                resets_at_iso: None,
                cost_usd: None,
                budget_usd: None,
            }],
            error_note: None,
            unsupported_note: None,
            reset_tokens: None,
        };

        let snap_1 = build_dashboard(
            now,
            vec![snapshot_from_web_telemetry(
                ProviderId::OpenCodeGo,
                &web_file,
                None,
                &VirtualClock::new(now),
            )],
        );
        let snap_2 = build_dashboard(
            now + 4,
            vec![snapshot_from_web_telemetry(
                ProviderId::OpenCodeGo,
                &web_file,
                None,
                &VirtualClock::new(now + 4),
            )],
        );
        let b1 = snap_1.bottleneck.as_ref().ok_or("missing b1")?;
        let b2 = snap_2.bottleneck.as_ref().ok_or("missing b2")?;
        assert_eq!(b1.resets_at_unix_secs, Some(reset_at));
        assert_eq!(b2.resets_at_unix_secs, Some(reset_at));
        assert_eq!(b1.observation_id, b2.observation_id);
        Ok(())
    }

    #[test]
    fn oversized_account_labels_sharing_prefix_stay_isolated()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let now = 1_765_000_000;
        let clock = VirtualClock::new(now);
        let rfs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());

        let shared_prefix = "workspace-".repeat(6) + "abcd"; // 64 chars
        let web_label = format!("{shared_prefix}-web-tenant");
        let local_label = format!("{shared_prefix}-local-tenant");

        let mut web_file = sample_web_file(now - 50, WebTelemetrySource::Webview);
        web_file.account_label = Some(web_label);
        write_web_telemetry_atomic(&cache_root, &web_file)?;

        let older_win = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::new(0.20)?,
            Some(Ratio::new(0.40)?),
            WindowDuration::ROLLING_5H,
            Some(now - 300),
            None,
            None,
        );
        let local = ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: NonEmptyLabel::new("Claude Pro")?,
            short_code: NonEmptyLabel::new("Claude")?,
            account_label: Some(NonEmptyLabel::new(local_label)?),
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: Some("~/.claude".to_owned()),
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("Claude Pro")?,
                windows: vec![older_win],
                sparkline: vec![10, 20, 30],
                allowance_history: Vec::new(),
                top_attribution: Some(AttributionSummary {
                    top_project: NonEmptyLabel::new("private-repo")?,
                    top_model: NonEmptyLabel::new("claude-sonnet-4-6")?,
                    cache_hit_ratio: Some(Ratio::new(0.8)?),
                }),
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };

        let merged = merge_with_web_telemetry(&rfs, &clock, local);
        assert_eq!(merged.source_health, SourceHealth::WebSession);
        assert!(merged.account_label.is_none());
        let ProviderState::Active {
            sparkline,
            top_attribution,
            ..
        } = merged.state
        else {
            return Err("expected Active merged snapshot".into());
        };
        assert_eq!(sparkline, Vec::<u8>::new());
        assert!(top_attribution.is_none());
        Ok(())
    }

    #[test]
    fn merge_does_not_carry_local_attribution_across_case_distinct_accounts()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let now = 1_765_000_000;
        let clock = VirtualClock::new(now);
        let rfs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());

        let mut web_file = sample_web_file(now - 50, WebTelemetrySource::Webview);
        web_file.account_label = Some("teama".to_owned());
        write_web_telemetry_atomic(&cache_root, &web_file)?;

        let older_win = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::new(0.20)?,
            Some(Ratio::new(0.40)?),
            WindowDuration::ROLLING_5H,
            Some(now - 300),
            None,
            None,
        );
        let local = ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: NonEmptyLabel::new("Claude Pro")?,
            short_code: NonEmptyLabel::new("Claude")?,
            account_label: Some(NonEmptyLabel::new("TeamA")?),
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: Some("~/.claude".to_owned()),
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("Claude Pro")?,
                windows: vec![older_win],
                sparkline: vec![10, 20, 30],
                allowance_history: Vec::new(),
                top_attribution: Some(AttributionSummary {
                    top_project: NonEmptyLabel::new("team-a-repo")?,
                    top_model: NonEmptyLabel::new("claude-sonnet-4-6")?,
                    cache_hit_ratio: Some(Ratio::new(0.8)?),
                }),
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };

        let merged = merge_with_web_telemetry(&rfs, &clock, local);
        assert_eq!(merged.source_health, SourceHealth::WebSession);
        assert_eq!(
            merged.account_label.as_ref().map(NonEmptyLabel::as_str),
            Some("teama")
        );
        let ProviderState::Active {
            sparkline,
            top_attribution,
            ..
        } = merged.state
        else {
            return Err("expected Active merged snapshot".into());
        };
        assert_eq!(sparkline, Vec::<u8>::new());
        assert!(top_attribution.is_none());
        Ok(())
    }

    #[test]
    fn snapshot_from_web_telemetry_clears_expired_spend() -> Result<(), Box<dyn std::error::Error>>
    {
        let now = 1_765_000_000;
        // Pre-reset capture whose reset passed degrades instead of showing 0% spend/usage.
        let pre_reset_file = WebTelemetryFile {
            schema_version: WEB_TELEMETRY_SCHEMA_VERSION,
            provider: ProviderId::OpenCodeGo,
            plan_label: "OpenCode Go".to_owned(),
            account_label: None,
            captured_at_unix_secs: now - 86_000,
            source: WebTelemetrySource::Webview,
            windows: vec![WebTelemetryWindow {
                kind: WindowKind::Monthly,
                pool_label: None,
                used_ratio: 0.90,
                elapsed_ratio: Some(0.99),
                window_secs: Some(WindowDuration::MONTHLY_30D.as_secs()),
                resets_at_unix: None,
                resets_at_iso: None,
                cost_usd: Some(9.0),
                budget_usd: Some(10.0),
            }],
            error_note: None,
            unsupported_note: None,
            reset_tokens: None,
        };
        let pre_snap = snapshot_from_web_telemetry(
            ProviderId::OpenCodeGo,
            &pre_reset_file,
            None,
            &VirtualClock::new(now),
        );
        assert!(matches!(pre_snap.state, ProviderState::Degraded { .. }));
        assert_eq!(
            pre_snap.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::Stale)
        );

        // Post-reset capture (`captured_at >= resets_at`) clears stale spend while keeping budget.
        let post_reset_file = WebTelemetryFile {
            captured_at_unix_secs: now - 60,
            windows: vec![WebTelemetryWindow {
                kind: WindowKind::Monthly,
                pool_label: None,
                used_ratio: 0.90,
                elapsed_ratio: None,
                window_secs: Some(WindowDuration::MONTHLY_30D.as_secs()),
                resets_at_unix: Some(now - 120),
                resets_at_iso: None,
                cost_usd: Some(9.0),
                budget_usd: Some(10.0),
            }],
            ..pre_reset_file
        };
        let snap = snapshot_from_web_telemetry(
            ProviderId::OpenCodeGo,
            &post_reset_file,
            None,
            &VirtualClock::new(now),
        );
        let ProviderState::Active { windows, .. } = snap.state else {
            return Err("expected Active snapshot".into());
        };
        assert_eq!(windows[0].used, Ratio::ZERO);
        assert!(windows[0].elapsed.is_none());
        assert!(windows[0].cost_usd.is_none());
        assert!(windows[0].budget_usd.is_some());
        Ok(())
    }

    fn sample_stale_web_with_5h_and_7d(now: u64) -> WebTelemetryFile {
        WebTelemetryFile {
            schema_version: WEB_TELEMETRY_SCHEMA_VERSION,
            provider: ProviderId::ClaudePro,
            plan_label: "Claude Pro".to_owned(),
            account_label: None,
            captured_at_unix_secs: now - 7_200,
            source: WebTelemetrySource::Webview,
            windows: vec![
                WebTelemetryWindow {
                    kind: WindowKind::Rolling5h,
                    pool_label: None,
                    used_ratio: 0.59,
                    elapsed_ratio: None,
                    window_secs: Some(WindowDuration::ROLLING_5H.as_secs()),
                    resets_at_unix: Some(now - 3_600),
                    resets_at_iso: None,
                    cost_usd: None,
                    budget_usd: None,
                },
                WebTelemetryWindow {
                    kind: WindowKind::Weekly7d,
                    pool_label: None,
                    used_ratio: 0.12,
                    elapsed_ratio: None,
                    window_secs: Some(WindowDuration::WEEKLY_7D.as_secs()),
                    resets_at_unix: Some(now + 90_000),
                    resets_at_iso: None,
                    cost_usd: None,
                    budget_usd: None,
                },
            ],
            error_note: None,
            unsupported_note: None,
            reset_tokens: None,
        }
    }

    fn sample_unconfigured_claude(
        now: u64,
    ) -> Result<ProviderSnapshot, Box<dyn std::error::Error>> {
        Ok(ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: NonEmptyLabel::new("Claude Pro")?,
            short_code: NonEmptyLabel::new("Claude")?,
            account_label: None,
            account_active: None,
            source_health: SourceHealth::DetectedNoApi,
            detected_path: Some("/h/.claude".to_owned()),
            state: ProviderState::Unconfigured {
                hint: NonEmptyLabel::new("token expired")?,
            },
            last_attempt: Some(RefreshAttempt {
                kind: RefreshAttemptKind::AuthExpired,
                attempted_at_unix_secs: now - 60,
                detail: Some(NonEmptyLabel::new("OAuth token expired")?),
                retry_after_unix_secs: None,
            }),
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        })
    }

    #[test]
    fn merge_overlays_attention_on_stale_web_and_drops_expired_window()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let now = 1_765_000_000;
        let clock = VirtualClock::new(now);
        let rfs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());

        write_web_telemetry_atomic(&cache_root, &sample_stale_web_with_5h_and_7d(now))?;
        super::write_web_connector_attention_atomic(
            &cache_root,
            ProviderId::ClaudePro,
            Some(&super::WebConnectorAttention {
                kind: super::WebAttentionKind::SessionExpired,
                reason: "Session expired — sign in again".to_owned(),
                updated_at_unix_secs: now - 120,
            }),
        )?;

        let merged = merge_with_web_telemetry(&rfs, &clock, sample_unconfigured_claude(now)?);
        let ProviderState::Active { windows, .. } = &merged.state else {
            return Err("expected Active merged web snapshot with surviving 7d window".into());
        };
        // Expired 5h window was dropped instead of fabricated as 0% idle.
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].kind, WindowKind::Weekly7d);
        assert_eq!(
            merged.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::NeedsAttention)
        );
        Ok(())
    }

    #[test]
    fn merge_ignores_attention_older_than_web_capture() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let now = 1_765_000_000;
        let clock = VirtualClock::new(now);
        let rfs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());

        write_web_telemetry_atomic(&cache_root, &sample_stale_web_with_5h_and_7d(now))?;
        // Attention predates the web capture (now - 7_200), so it must not override it.
        super::write_web_connector_attention_atomic(
            &cache_root,
            ProviderId::ClaudePro,
            Some(&super::WebConnectorAttention {
                kind: super::WebAttentionKind::SessionExpired,
                reason: "Old session expired".to_owned(),
                updated_at_unix_secs: now - 10_000,
            }),
        )?;

        let merged = merge_with_web_telemetry(&rfs, &clock, sample_unconfigured_claude(now)?);
        assert_eq!(
            merged.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::AuthExpired)
        );
        Ok(())
    }

    #[test]
    fn merge_ignores_stale_web_attention_for_live_local() -> Result<(), Box<dyn std::error::Error>>
    {
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let now = 1_765_000_000;
        let clock = VirtualClock::new(now);
        let rfs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());

        write_web_telemetry_atomic(&cache_root, &sample_stale_web_with_5h_and_7d(now))?;
        super::write_web_connector_attention_atomic(
            &cache_root,
            ProviderId::ClaudePro,
            Some(&super::WebConnectorAttention {
                kind: super::WebAttentionKind::SessionExpired,
                reason: "Session expired — sign in again".to_owned(),
                updated_at_unix_secs: now - 120,
            }),
        )?;

        let local_live = ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: NonEmptyLabel::new("Claude Pro")?,
            short_code: NonEmptyLabel::new("Claude")?,
            account_label: None,
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: Some("/h/.claude".to_owned()),
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("Claude Pro")?,
                windows: vec![make_quota_window(
                    WindowKind::Rolling5h,
                    None,
                    Ratio::new(0.60)?,
                    Some(Ratio::new(0.75)?),
                    WindowDuration::ROLLING_5H,
                    Some(now),
                    None,
                    None,
                )],
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };
        let live_merged = merge_with_web_telemetry(&rfs, &clock, local_live);
        assert_eq!(live_merged.source_health, SourceHealth::LiveLocal);
        assert!(live_merged.last_attempt.is_none());
        Ok(())
    }

    #[test]
    fn fresh_unsupported_and_partial_expired_web_preserve_local_auth_expired()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let now = 1_765_000_000;
        let clock = VirtualClock::new(now);
        let rfs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());

        // Fresh unsupported web capture (no windows) must not erase local AuthExpired.
        let unsupported = WebTelemetryFile {
            schema_version: WEB_TELEMETRY_SCHEMA_VERSION,
            provider: ProviderId::ClaudePro,
            plan_label: "Claude Pro".to_owned(),
            account_label: None,
            captured_at_unix_secs: now - 30,
            source: WebTelemetrySource::Extension,
            windows: Vec::new(),
            error_note: None,
            unsupported_note: Some("Plan does not expose web meters".to_owned()),
            reset_tokens: None,
        };
        write_web_telemetry_atomic(&cache_root, &unsupported)?;
        let merged_unsup = merge_with_web_telemetry(&rfs, &clock, sample_unconfigured_claude(now)?);
        assert_eq!(
            merged_unsup.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::AuthExpired)
        );

        // Fresh (< 5m) partially expired web capture (5h dropped, 7d live) keeps local AuthExpired.
        let mut partial = sample_stale_web_with_5h_and_7d(now);
        partial.captured_at_unix_secs = now - 60;
        partial.windows[0].resets_at_unix = Some(now - 10);
        write_web_telemetry_atomic(&cache_root, &partial)?;
        let merged_part = merge_with_web_telemetry(&rfs, &clock, sample_unconfigured_claude(now)?);
        assert_eq!(
            merged_part.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::AuthExpired)
        );
        Ok(())
    }

    #[test]
    fn disconnect_incomplete_survives_newer_web_capture_and_local_failure()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let now = 1_765_000_000;
        let clock = VirtualClock::new(now);
        let rfs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());

        super::write_web_connector_attention_atomic(
            &cache_root,
            ProviderId::ClaudePro,
            Some(&super::WebConnectorAttention {
                kind: super::WebAttentionKind::DisconnectIncomplete,
                reason: "Session cleanup incomplete — click Disconnect to retry".to_owned(),
                updated_at_unix_secs: now - 300,
            }),
        )?;

        // Missing web telemetry still overrides an existing local AuthExpired failure.
        let missing_merged =
            merge_with_web_telemetry(&rfs, &clock, sample_unconfigured_claude(now)?);
        assert_eq!(
            missing_merged.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::DisconnectIncomplete)
        );

        // Newer extension telemetry capture must not erase DisconnectIncomplete.
        let mut newer = sample_stale_web_with_5h_and_7d(now);
        newer.captured_at_unix_secs = now - 10;
        newer.windows[0].resets_at_unix = Some(now + 9_000);
        write_web_telemetry_atomic(&cache_root, &newer)?;
        let merged = merge_with_web_telemetry(&rfs, &clock, sample_unconfigured_claude(now)?);
        assert_eq!(
            merged.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::DisconnectIncomplete)
        );
        Ok(())
    }

    #[test]
    fn reset_tokens_roundtrip_expire_and_stay_account_isolated()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let now = 1_765_000_000_u64;
        let rfs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());

        let mut file = sample_web_file(now, WebTelemetrySource::Webview);
        file.account_label = Some("Work".to_owned());
        file.reset_tokens = Some(super::WebTelemetryResetTokens {
            available_count: 2,
            usable_now: true,
            requires_limit: false,
            earliest_expires_at_unix_secs: Some(now + 3_600),
            scope_label: Some("5h\n&\t7d".to_owned()),
            redeem_hint: Some("Redeem\tin Settings".to_owned()),
        });
        write_web_telemetry_atomic(&cache_root, &file)?;

        let mut local_other = sample_unconfigured_claude(now)?;
        local_other.account_label = Some(NonEmptyLabel::new("Personal")?);
        local_other.reset_tokens = Some(pace_core::ResetTokensSummary {
            available_count: 9,
            usable_now: true,
            requires_limit: false,
            earliest_expires_at_unix_secs: None,
            scope_label: None,
            redeem_hint: None,
        });
        let merged = merge_with_web_telemetry(&rfs, &VirtualClock::new(now), local_other);
        let rt = merged.reset_tokens.ok_or("expected web reset_tokens")?;
        assert_eq!(rt.available_count, 2);
        assert_eq!(
            rt.scope_label.as_ref().map(NonEmptyLabel::as_str),
            Some("5h & 7d")
        );
        assert_eq!(
            rt.redeem_hint.as_ref().map(NonEmptyLabel::as_str),
            Some("Redeem in Settings")
        );

        let expired = snapshot_from_web_telemetry(
            ProviderId::ClaudePro,
            &file,
            None,
            &VirtualClock::new(now + 3_600),
        );
        assert!(expired.reset_tokens.is_none());
        Ok(())
    }
}
