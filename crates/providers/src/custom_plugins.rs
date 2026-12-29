use crate::budgets::verify_real_subdirs_existing;
use crate::cache::{
    classify_cli_exit_failure, default_duration_for_kind, elapsed_from_reset, make_attempt_failure,
    make_degraded, redact_secrets, sanitize_cli_diagnostic, static_label, strip_ansi_and_controls,
};
use crate::fs_adapter::open_regular_file_nofollow;
use pace_core::{
    Clock, CommandError, CommandRunner, CustomProviderId, FileSystem, NonEmptyLabel, ProviderId,
    ProviderSnapshot, ProviderState, QuotaModel, Ratio, RefreshAttemptKind, SourceHealth,
    UsdAmount, WindowDuration, WindowKind, pacing::make_quota_window,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{ErrorKind, Read as _};
use std::path::{Path, PathBuf};

/// Filename for opt-in custom local command plugins under `<config_dir>/pace/`.
pub const PROVIDERS_CONFIG_FILE_NAME: &str = "providers.toml";

/// Supported schema version for `providers.toml`.
pub const CUSTOM_PROVIDER_SCHEMA_VERSION: u32 = 1;

/// Contract tag required on every custom plugin JSON payload.
pub const CUSTOM_PROVIDER_CONTRACT: &str = "pace_provider_v1";

/// Maximum byte size accepted when reading `providers.toml` (`64 KiB`).
pub const MAX_PROVIDERS_CONFIG_BYTES: usize = 64 * 1024;

/// Maximum number of enabled custom plugins executed during a sweep.
pub const MAX_ENABLED_CUSTOM_PLUGINS: usize = 16;

/// Maximum stdout bytes accepted from a single plugin invocation (`64 KiB`).
pub const MAX_PLUGIN_STDOUT_BYTES: usize = 64 * 1024;

/// Default timeout in milliseconds when `timeout_ms` is omitted.
pub const DEFAULT_PLUGIN_TIMEOUT_MS: u64 = 5_000;

/// Minimum allowed plugin timeout in milliseconds.
pub const MIN_PLUGIN_TIMEOUT_MS: u64 = 100;

/// Maximum allowed plugin timeout in milliseconds.
pub const MAX_PLUGIN_TIMEOUT_MS: u64 = 15_000;

/// Maximum number of quota windows allowed in an `active` plugin payload.
pub const MAX_PLUGIN_WINDOWS: usize = 8;

/// Maximum character length for plugin display names, short codes, window labels, plan, and account labels.
pub const MAX_PLUGIN_LABEL_CHARS: usize = 64;

/// Maximum character length for optional plugin `hint` strings.
pub const MAX_PLUGIN_HINT_CHARS: usize = 240;

const CONFIG_ERROR_SLUG: &str = "plugins";
const CONFIG_ERROR_DISPLAY_NAME: &str = "Custom plugins";
const CONFIG_ERROR_SHORT_CODE: &str = "Plugins";

#[cfg(unix)]
const WRITABLE_BY_GROUP_OR_OTHER: u32 = 0o022;

/// Validated custom plugin configuration parsed from `providers.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomProvidersConfig {
    /// Supported config schema version (`1`).
    pub schema_version: u32,
    /// Full path to the validated `providers.toml` file.
    pub config_path: PathBuf,
    /// Validated plugin definitions (both enabled and disabled).
    pub providers: Vec<CustomPluginEntry>,
}

/// Single validated custom plugin entry from `providers.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomPluginEntry {
    /// Validated `custom:<slug>` provider identifier.
    pub custom_id: CustomProviderId,
    /// Human-readable display name shown in lists and snapshots.
    pub display_name: NonEmptyLabel,
    /// Compact label used in statusbars (defaults to slug).
    pub short_code: NonEmptyLabel,
    /// Explicit opt-in flag (`false` by default).
    pub enabled: bool,
    /// Direct argv vector (`command[0]` is executable, remainder are args; no shell).
    pub command: Vec<String>,
    /// Execution deadline clamped to `100..=15_000` ms.
    pub timeout_ms: u64,
}

impl CustomPluginEntry {
    /// Returns the [`ProviderId`] corresponding to this entry.
    #[must_use]
    pub const fn provider_id(&self) -> ProviderId {
        ProviderId::Custom(self.custom_id)
    }

    /// Returns the configured executable (`command[0]`).
    #[must_use]
    pub fn program(&self) -> &str {
        self.command.first().map_or("", String::as_str)
    }
}

/// JSON summary row emitted by `pace providers list --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CustomProviderListRow {
    /// Canonical wire identifier (`custom:<slug>`).
    pub id: String,
    /// Validated slug without the `custom:` prefix.
    pub slug: String,
    /// Configured display name.
    pub display_name: String,
    /// Compact statusbar short code.
    pub short_code: String,
    /// Whether this entry executes during dashboard sweeps.
    pub enabled: bool,
    /// Executable path (`command[0]`); arguments are intentionally omitted from list output.
    pub command_program: String,
    /// Clamped timeout in milliseconds.
    pub timeout_ms: u64,
    /// Config validation status (`"ok"`).
    pub status: &'static str,
}

/// JSON envelope emitted by `pace providers list --json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CustomProvidersListReport {
    /// Schema version (`1`).
    pub schema_version: u32,
    /// Resolved `providers.toml` path.
    pub config_path: String,
    /// Configured custom provider rows.
    pub providers: Vec<CustomProviderListRow>,
}

/// Result of attempting to load `<config_dir>/pace/providers.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginsConfigLoad {
    /// No `providers.toml` file exists.
    Missing,
    /// Config passed symlink, permission, size, and schema validation.
    Loaded(CustomProvidersConfig),
    /// Config failed symlink, permission, size, UTF-8, TOML, or semantic validation.
    Error {
        /// Target path associated with the failure (when known).
        config_path: Option<PathBuf>,
        /// Sanitized human-readable diagnostic.
        reason: String,
    },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawProvidersConfig {
    schema_version: u32,
    #[serde(default)]
    providers: Vec<RawCustomProviderEntry>,
}

const fn default_timeout_ms() -> u64 {
    DEFAULT_PLUGIN_TIMEOUT_MS
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCustomProviderEntry {
    id: String,
    display_name: String,
    #[serde(default)]
    short_code: Option<String>,
    #[serde(default)]
    enabled: bool,
    command: Vec<String>,
    #[serde(default = "default_timeout_ms")]
    timeout_ms: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPluginPayload {
    contract: String,
    status: RawPluginStatus,
    #[serde(default)]
    plan_label: Option<String>,
    #[serde(default)]
    account_label: Option<String>,
    #[serde(default)]
    quota_model: Option<QuotaModel>,
    #[serde(default)]
    windows: Vec<RawPluginWindow>,
    #[serde(default)]
    hint: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RawPluginStatus {
    Active,
    DetectedNoApi,
    Degraded,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPluginWindow {
    label: String,
    kind: WindowKind,
    used_percent: f64,
    #[serde(default)]
    resets_at_unix_secs: Option<u64>,
    #[serde(default)]
    duration_secs: Option<u64>,
    #[serde(default)]
    cost_usd: Option<f64>,
    #[serde(default)]
    budget_usd: Option<f64>,
}

/// Returns the canonical config path `<config_root>/pace/providers.toml`.
#[must_use]
pub fn providers_config_path(config_root: &Path) -> PathBuf {
    config_root.join("pace").join(PROVIDERS_CONFIG_FILE_NAME)
}

/// Builds a sanitized `Degraded` snapshot carrying a `providers.toml` error diagnostic.
#[must_use]
pub fn make_config_error_snapshot(config_path: Option<&Path>, reason: &str) -> ProviderSnapshot {
    let custom_id = CustomProviderId::new(CONFIG_ERROR_SLUG);
    let id = custom_id.map_or(ProviderId::OpenRouter, ProviderId::Custom);
    let detected = config_path.map(|p| p.to_string_lossy().into_owned());
    let mut snap = make_degraded(id, detected, reason);
    snap.display_name = static_label(CONFIG_ERROR_DISPLAY_NAME);
    snap.short_code = static_label(CONFIG_ERROR_SHORT_CODE);
    snap
}

/// Builds a serializable list report for `pace providers list --json`.
#[must_use]
pub fn build_list_report(config: &CustomProvidersConfig) -> CustomProvidersListReport {
    let providers = config
        .providers
        .iter()
        .map(|entry| CustomProviderListRow {
            id: entry.custom_id.wire_id().to_owned(),
            slug: entry.custom_id.slug().to_owned(),
            display_name: entry.display_name.to_string(),
            short_code: entry.short_code.to_string(),
            enabled: entry.enabled,
            command_program: entry.program().to_owned(),
            timeout_ms: entry.timeout_ms,
            status: "ok",
        })
        .collect();
    CustomProvidersListReport {
        schema_version: config.schema_version,
        config_path: config.config_path.to_string_lossy().into_owned(),
        providers,
    }
}

/// Parses a user-supplied custom provider slug or `custom:<slug>` wire ID.
///
/// # Errors
///
/// Returns an error if the slug does not satisfy `[a-z0-9][a-z0-9_-]{1,31}`.
pub fn parse_custom_provider_arg(raw: &str) -> Result<CustomProviderId, String> {
    let slug = raw.strip_prefix("custom:").unwrap_or(raw);
    CustomProviderId::new(slug).map_err(|_| {
        format!(
            "invalid custom provider id `{}` (expected slug matching [a-z0-9][a-z0-9_-]{{1,31}} or custom:<slug>)",
            sanitize_cli_diagnostic(raw)
        )
    })
}

fn sanitize_bounded_plugin_text(
    raw: &str,
    max_chars: usize,
    field: &str,
) -> Result<NonEmptyLabel, String> {
    let stripped = strip_ansi_and_controls(raw);
    let collapsed = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return Err(format!("{field} must not be empty"));
    }
    let redacted = redact_secrets(&collapsed);
    if redacted.chars().count() > max_chars {
        return Err(format!("{field} exceeds {max_chars} character limit"));
    }
    NonEmptyLabel::new(redacted).map_err(|_| format!("{field} must not be empty"))
}

fn validate_command(command: &[String]) -> Result<Vec<String>, String> {
    if command.is_empty() {
        return Err("command array must not be empty".to_owned());
    }
    if command.iter().any(|arg| arg.contains('\0')) {
        return Err("command arguments must not contain NUL bytes".to_owned());
    }
    if command[0].trim().is_empty() {
        return Err("command[0] executable must not be empty".to_owned());
    }
    Ok(command.to_vec())
}

fn validate_providers_config(
    raw: RawProvidersConfig,
    config_path: PathBuf,
) -> Result<CustomProvidersConfig, String> {
    if raw.schema_version != CUSTOM_PROVIDER_SCHEMA_VERSION {
        return Err(format!(
            "unsupported {PROVIDERS_CONFIG_FILE_NAME} schema_version {}, expected {CUSTOM_PROVIDER_SCHEMA_VERSION}",
            raw.schema_version
        ));
    }

    let mut seen_ids = BTreeSet::new();
    let mut enabled_count = 0_usize;
    let mut providers = Vec::with_capacity(raw.providers.len());

    for entry in raw.providers {
        let custom_id = CustomProviderId::new(&entry.id).map_err(|_| {
            format!(
                "invalid custom provider id `{}` (expected [a-z0-9][a-z0-9_-]{{1,31}})",
                sanitize_cli_diagnostic(&entry.id)
            )
        })?;
        if !seen_ids.insert(custom_id) {
            return Err(format!(
                "duplicate custom provider id `{}` in {PROVIDERS_CONFIG_FILE_NAME}",
                custom_id.slug()
            ));
        }
        let display_name = sanitize_bounded_plugin_text(
            &entry.display_name,
            MAX_PLUGIN_LABEL_CHARS,
            "display_name",
        )?;
        let short_code = match entry.short_code {
            Some(ref sc) => sanitize_bounded_plugin_text(sc, MAX_PLUGIN_LABEL_CHARS, "short_code")?,
            None => static_label(custom_id.slug()),
        };
        let command = validate_command(&entry.command)?;
        let timeout_ms = entry
            .timeout_ms
            .clamp(MIN_PLUGIN_TIMEOUT_MS, MAX_PLUGIN_TIMEOUT_MS);
        if entry.enabled {
            enabled_count += 1;
            if enabled_count > MAX_ENABLED_CUSTOM_PLUGINS {
                return Err(format!(
                    "{PROVIDERS_CONFIG_FILE_NAME} enables more than {MAX_ENABLED_CUSTOM_PLUGINS} custom providers"
                ));
            }
        }
        providers.push(CustomPluginEntry {
            custom_id,
            display_name,
            short_code,
            enabled: entry.enabled,
            command,
            timeout_ms,
        });
    }

    Ok(CustomProvidersConfig {
        schema_version: raw.schema_version,
        config_path,
        providers,
    })
}

/// Parses and validates `providers.toml` content without touching the filesystem.
///
/// # Errors
///
/// Returns a sanitized error message if TOML syntax, schema version, fields, IDs, commands,
/// or enabled plugin count fail validation.
pub fn parse_providers_config_str(
    raw: &str,
    config_path: PathBuf,
) -> Result<CustomProvidersConfig, String> {
    let parsed: RawProvidersConfig = toml::from_str(raw).map_err(|err| {
        sanitize_cli_diagnostic(&format!("invalid {PROVIDERS_CONFIG_FILE_NAME}: {err}"))
    })?;
    validate_providers_config(parsed, config_path)
}

#[cfg(unix)]
fn check_unix_not_group_or_world_writable(
    meta: &std::fs::Metadata,
    label: &str,
) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt as _;

    let mode = meta.permissions().mode() & 0o777;
    if (mode & WRITABLE_BY_GROUP_OR_OTHER) != 0 {
        let fix = if meta.file_type().is_dir() {
            "chmod 700"
        } else {
            "chmod 600"
        };
        return Err(format!(
            "{label} is group- or world-writable (mode {mode:04o}); run {fix}"
        ));
    }
    Ok(())
}

fn open_verified_providers_file(pace_dir: &Path) -> Result<Option<(File, PathBuf)>, String> {
    let target = pace_dir.join(PROVIDERS_CONFIG_FILE_NAME);
    let file = match open_regular_file_nofollow(&target) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(sanitize_cli_diagnostic(&format!(
                "refusing to read {PROVIDERS_CONFIG_FILE_NAME}: {err}"
            )));
        }
    };
    #[cfg(unix)]
    {
        let dir_meta = std::fs::symlink_metadata(pace_dir)
            .map_err(|err| format!("failed to stat pace config dir: {err}"))?;
        if !dir_meta.file_type().is_dir() {
            return Err("pace config directory is not a regular directory".to_owned());
        }
        check_unix_not_group_or_world_writable(&dir_meta, "pace config directory")?;
        let file_meta = file
            .metadata()
            .map_err(|err| format!("failed to stat {PROVIDERS_CONFIG_FILE_NAME}: {err}"))?;
        check_unix_not_group_or_world_writable(&file_meta, PROVIDERS_CONFIG_FILE_NAME)?;
    }
    Ok(Some((file, target)))
}

fn read_bounded_utf8(file: File) -> Result<String, String> {
    let limit = u64::try_from(MAX_PROVIDERS_CONFIG_BYTES.saturating_add(1)).unwrap_or(u64::MAX);
    let mut bytes = Vec::new();
    file.take(limit)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("failed to read {PROVIDERS_CONFIG_FILE_NAME}: {err}"))?;
    if bytes.len() > MAX_PROVIDERS_CONFIG_BYTES {
        return Err(format!(
            "{PROVIDERS_CONFIG_FILE_NAME} exceeds {MAX_PROVIDERS_CONFIG_BYTES} byte limit"
        ));
    }
    String::from_utf8(bytes).map_err(|_| format!("{PROVIDERS_CONFIG_FILE_NAME} is not valid UTF-8"))
}

/// Loads and validates `<config_dir>/pace/providers.toml` with symlink, permission, and size checks.
#[must_use]
pub fn load_providers_config(fs: &dyn FileSystem) -> PluginsConfigLoad {
    let Some(config_dir) = fs.config_dir() else {
        return PluginsConfigLoad::Missing;
    };
    let config_root = Path::new(&config_dir);
    let default_path = providers_config_path(config_root);
    let pace_dir = match verify_real_subdirs_existing(config_root, &["pace"]) {
        Ok(Some(dir)) => dir,
        Ok(None) => return PluginsConfigLoad::Missing,
        Err(reason) => {
            return PluginsConfigLoad::Error {
                config_path: Some(default_path),
                reason: sanitize_cli_diagnostic(&reason),
            };
        }
    };
    let (file, target) = match open_verified_providers_file(&pace_dir) {
        Ok(Some(pair)) => pair,
        Ok(None) => return PluginsConfigLoad::Missing,
        Err(reason) => {
            return PluginsConfigLoad::Error {
                config_path: Some(default_path),
                reason,
            };
        }
    };
    let raw = match read_bounded_utf8(file) {
        Ok(raw) => raw,
        Err(reason) => {
            return PluginsConfigLoad::Error {
                config_path: Some(target),
                reason,
            };
        }
    };
    match parse_providers_config_str(&raw, target.clone()) {
        Ok(cfg) => PluginsConfigLoad::Loaded(cfg),
        Err(reason) => PluginsConfigLoad::Error {
            config_path: Some(target),
            reason,
        },
    }
}

fn digest_to_hex(hasher: Sha256) -> String {
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// Computes a SHA-256 fingerprint of `providers.toml` (including Unix directory/file mode bits),
/// returning `None` when absent so warm caches created without `providers.toml` remain valid.
#[must_use]
pub fn providers_config_state_fingerprint(fs: &dyn FileSystem) -> Option<String> {
    let config_dir = fs.config_dir()?;
    let config_root = Path::new(&config_dir);
    let mut hasher = Sha256::new();
    let pace_dir = match verify_real_subdirs_existing(config_root, &["pace"]) {
        Ok(Some(dir)) => dir,
        Ok(None) => return None,
        Err(_) => {
            hasher.update(b"bad-dir");
            return Some(digest_to_hex(hasher));
        }
    };
    let target = pace_dir.join(PROVIDERS_CONFIG_FILE_NAME);
    let file = match open_regular_file_nofollow(&target) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return None,
        Err(_) => {
            hasher.update(b"bad-file");
            return Some(digest_to_hex(hasher));
        }
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        let dir_mode =
            std::fs::symlink_metadata(&pace_dir).map_or(0_u32, |m| m.permissions().mode() & 0o777);
        let file_mode = file
            .metadata()
            .map_or(0_u32, |m| m.permissions().mode() & 0o777);
        hasher.update(dir_mode.to_be_bytes());
        hasher.update(file_mode.to_be_bytes());
    }
    let limit = u64::try_from(MAX_PROVIDERS_CONFIG_BYTES.saturating_add(1)).unwrap_or(u64::MAX);
    let mut bytes = Vec::new();
    if file.take(limit).read_to_end(&mut bytes).is_err() {
        hasher.update(b"read-err");
        return Some(digest_to_hex(hasher));
    }
    hasher.update(if bytes.len() > MAX_PROVIDERS_CONFIG_BYTES {
        b"trunc:".as_slice()
    } else {
        b"ok:".as_slice()
    });
    hasher.update(bytes.len().to_be_bytes());
    hasher.update(&bytes);
    Some(digest_to_hex(hasher))
}

fn plugin_degraded(
    entry: &CustomPluginEntry,
    config_path: Option<&Path>,
    now_secs: u64,
    kind: RefreshAttemptKind,
    reason: &str,
) -> ProviderSnapshot {
    let sanitized = sanitize_cli_diagnostic(reason);
    let detected = config_path.map(|p| p.to_string_lossy().into_owned());
    let mut snap = make_degraded(entry.provider_id(), detected, &sanitized)
        .with_last_attempt(Some(make_attempt_failure(kind, now_secs, &sanitized)));
    snap.display_name = entry.display_name.clone();
    snap.short_code = entry.short_code.clone();
    snap
}

fn build_plugin_window(
    raw: &RawPluginWindow,
    now_secs: u64,
) -> Result<pace_core::QuotaWindow, String> {
    let pool_label = sanitize_bounded_plugin_text(&raw.label, MAX_PLUGIN_LABEL_CHARS, "label")?;
    if !raw.used_percent.is_finite() || !(0.0..=100.0).contains(&raw.used_percent) {
        return Err("window used_percent must be finite and within 0.0..=100.0".to_owned());
    }
    let used = Ratio::new(raw.used_percent / 100.0)
        .map_err(|_| "window used_percent is out of range".to_owned())?;
    let duration = match raw.duration_secs {
        Some(secs) => WindowDuration::new(secs)
            .map_err(|_| "window duration_secs must be greater than zero".to_owned())?,
        None => default_duration_for_kind(raw.kind),
    };
    let cost_usd = raw
        .cost_usd
        .map(|v| UsdAmount::new(v).map_err(|_| "window cost_usd must be finite and non-negative"))
        .transpose()?;
    let budget_usd = raw
        .budget_usd
        .map(|v| UsdAmount::new(v).map_err(|_| "window budget_usd must be finite and non-negative"))
        .transpose()?;
    let (elapsed, anchored_reset) = match raw.resets_at_unix_secs {
        Some(ts) if ts <= now_secs => {
            return Err("window resets_at_unix_secs is in the past".to_owned());
        }
        Some(ts) => {
            let e = elapsed_from_reset(ts, duration, now_secs);
            (e, e.is_some().then_some(ts))
        }
        None => (None, None),
    };
    Ok(make_quota_window(
        raw.kind,
        Some(pool_label),
        used,
        elapsed,
        duration,
        Some(now_secs),
        cost_usd,
        budget_usd,
    )
    .with_resets_at(anchored_reset))
}

fn build_active_plugin_snapshot(
    entry: &CustomPluginEntry,
    payload: &RawPluginPayload,
    account_label: Option<NonEmptyLabel>,
    detected_path: Option<String>,
    now_secs: u64,
) -> Result<ProviderSnapshot, String> {
    if payload.windows.is_empty() || payload.windows.len() > MAX_PLUGIN_WINDOWS {
        return Err(format!(
            "`{}` active payload must include 1..={MAX_PLUGIN_WINDOWS} windows",
            entry.custom_id.wire_id()
        ));
    }
    let plan_label = match payload.plan_label.as_deref() {
        Some(raw) => sanitize_bounded_plugin_text(raw, MAX_PLUGIN_LABEL_CHARS, "plan_label")?,
        None => entry.display_name.clone(),
    };
    let mut windows = Vec::with_capacity(payload.windows.len());
    for raw_win in &payload.windows {
        windows.push(build_plugin_window(raw_win, now_secs)?);
    }
    let all_budgeted = windows.iter().all(|w| w.budget_usd.is_some());
    let quota_model = payload.quota_model.or_else(|| {
        Some(if all_budgeted {
            QuotaModel::CreditBalance
        } else {
            entry.provider_id().capabilities().quota_model
        })
    });
    Ok(ProviderSnapshot {
        id: entry.provider_id(),
        display_name: entry.display_name.clone(),
        short_code: entry.short_code.clone(),
        account_label,
        account_active: None,
        source_health: SourceHealth::LiveLocal,
        detected_path,
        state: ProviderState::Active {
            plan_label,
            windows,
            sparkline: Vec::new(),
            allowance_history: Vec::new(),
            top_attribution: None,
        },
        last_attempt: None,
        reset_tokens: None,
        quota_model,
    })
}

/// Parses and validates a `pace_provider_v1` JSON payload into a [`ProviderSnapshot`].
///
/// # Errors
///
/// Returns a sanitized error message if JSON syntax, contract tag, schema fields, labels,
/// window count, numeric bounds, or reset timestamps fail validation.
pub fn parse_plugin_payload(
    entry: &CustomPluginEntry,
    config_path: Option<&Path>,
    stdout: &str,
    now_secs: u64,
) -> Result<ProviderSnapshot, String> {
    if stdout.len() > MAX_PLUGIN_STDOUT_BYTES {
        return Err(format!(
            "`{}` stdout exceeded {MAX_PLUGIN_STDOUT_BYTES} byte limit",
            entry.custom_id.wire_id()
        ));
    }
    let payload: RawPluginPayload = serde_json::from_str(stdout).map_err(|err| {
        sanitize_cli_diagnostic(&format!(
            "`{}` emitted invalid {CUSTOM_PROVIDER_CONTRACT} JSON: {err}",
            entry.custom_id.wire_id()
        ))
    })?;
    if payload.contract != CUSTOM_PROVIDER_CONTRACT {
        return Err(format!(
            "`{}` returned unsupported contract `{}` (expected {CUSTOM_PROVIDER_CONTRACT})",
            entry.custom_id.wire_id(),
            sanitize_cli_diagnostic(&payload.contract)
        ));
    }
    let account_label = payload
        .account_label
        .as_deref()
        .map(|s| sanitize_bounded_plugin_text(s, MAX_PLUGIN_LABEL_CHARS, "account_label"))
        .transpose()?;
    let hint = payload
        .hint
        .as_deref()
        .map(|s| sanitize_bounded_plugin_text(s, MAX_PLUGIN_HINT_CHARS, "hint"))
        .transpose()?;
    let detected_path = config_path.map(|p| p.to_string_lossy().into_owned());

    match payload.status {
        RawPluginStatus::Active => {
            build_active_plugin_snapshot(entry, &payload, account_label, detected_path, now_secs)
        }
        RawPluginStatus::DetectedNoApi => {
            let hint_label = hint.unwrap_or_else(|| {
                static_label("Configured custom provider has no active quota reading.")
            });
            Ok(ProviderSnapshot {
                id: entry.provider_id(),
                display_name: entry.display_name.clone(),
                short_code: entry.short_code.clone(),
                account_label,
                account_active: None,
                source_health: SourceHealth::DetectedNoApi,
                detected_path,
                state: ProviderState::Unconfigured { hint: hint_label },
                last_attempt: None,
                reset_tokens: None,
                quota_model: payload.quota_model,
            })
        }
        RawPluginStatus::Degraded => {
            let reason = hint.map_or_else(
                || "Custom plugin reported degraded state".to_owned(),
                |h| h.to_string(),
            );
            let mut snap = plugin_degraded(
                entry,
                config_path,
                now_secs,
                RefreshAttemptKind::TransientError,
                &reason,
            );
            snap.account_label = account_label;
            snap.quota_model = payload.quota_model;
            Ok(snap)
        }
    }
}

/// Executes a single custom plugin directly via `cmd.run` (never through a shell) and validates output.
#[must_use]
pub fn execute_custom_plugin(
    entry: &CustomPluginEntry,
    config_path: Option<&Path>,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
) -> ProviderSnapshot {
    let now_secs = clock.now_unix_secs();
    let program = entry.program();
    let args: Vec<&str> = entry.command.iter().skip(1).map(String::as_str).collect();
    let output = match cmd.run(program, &args, entry.timeout_ms) {
        Ok(out) => out,
        Err(CommandError::NotFound(_)) => {
            return plugin_degraded(
                entry,
                config_path,
                now_secs,
                RefreshAttemptKind::TransientError,
                &format!("`{}` command not found", entry.custom_id.wire_id()),
            );
        }
        Err(CommandError::TimedOut { timeout_ms, .. }) => {
            return plugin_degraded(
                entry,
                config_path,
                now_secs,
                RefreshAttemptKind::TransientError,
                &format!(
                    "`{}` timed out after {timeout_ms}ms",
                    entry.custom_id.wire_id()
                ),
            );
        }
        Err(CommandError::ExecutionFailed { reason, .. }) => {
            return plugin_degraded(
                entry,
                config_path,
                now_secs,
                RefreshAttemptKind::TransientError,
                &format!(
                    "`{}` failed to execute: {reason}",
                    entry.custom_id.wire_id()
                ),
            );
        }
    };
    if output.exit_code != 0 {
        let (kind, msg) = classify_cli_exit_failure(
            entry.custom_id.wire_id(),
            output.exit_code,
            &output.stdout,
            &output.stderr,
        );
        return plugin_degraded(entry, config_path, now_secs, kind, &msg);
    }
    match parse_plugin_payload(entry, config_path, &output.stdout, now_secs) {
        Ok(snapshot) => snapshot,
        Err(reason) => plugin_degraded(
            entry,
            config_path,
            now_secs,
            RefreshAttemptKind::TransientError,
            &reason,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_adapter::RealFileSystem;
    use pace_core::{CommandOutput, PaceStatus, VirtualClock};
    use std::sync::Mutex;

    struct StubCmd {
        response: Mutex<Option<Result<CommandOutput, CommandError>>>,
        seen: Mutex<Option<(String, Vec<String>, u64)>>,
    }

    impl StubCmd {
        const fn ok(stdout: String) -> Self {
            Self {
                response: Mutex::new(Some(Ok(CommandOutput {
                    exit_code: 0,
                    stdout,
                    stderr: String::new(),
                }))),
                seen: Mutex::new(None),
            }
        }

        const fn err(err: CommandError) -> Self {
            Self {
                response: Mutex::new(Some(Err(err))),
                seen: Mutex::new(None),
            }
        }
    }

    impl CommandRunner for StubCmd {
        fn run(
            &self,
            program: &str,
            args: &[&str],
            timeout_ms: u64,
        ) -> Result<CommandOutput, CommandError> {
            if let Ok(mut seen) = self.seen.lock() {
                *seen = Some((
                    program.to_owned(),
                    args.iter().map(|s| (*s).to_owned()).collect(),
                    timeout_ms,
                ));
            }
            self.response
                .lock()
                .ok()
                .and_then(|mut guard| guard.take())
                .unwrap_or_else(|| Err(CommandError::NotFound(program.to_owned())))
        }
    }

    fn write_secure_config(root: &Path, body: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let dir = root.join(".config").join("pace");
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(PROVIDERS_CONFIG_FILE_NAME);
        std::fs::write(&path, body)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(path)
    }

    fn sample_entry(enabled: bool) -> Result<CustomPluginEntry, Box<dyn std::error::Error>> {
        let cfg = parse_providers_config_str(
            &format!(
                r#"
schema_version = 1

[[providers]]
id = "my-proxy"
display_name = "My Proxy"
enabled = {enabled}
command = ["/usr/bin/my-pace-plugin", "--json"]
timeout_ms = 2500
"#
            ),
            PathBuf::from("/tmp/providers.toml"),
        )?;
        cfg.providers
            .into_iter()
            .next()
            .ok_or_else(|| "missing entry".into())
    }

    #[test]
    fn toml_schema_validates_defaults_clamps_and_rejects_bad_configs()
    -> Result<(), Box<dyn std::error::Error>> {
        let valid = parse_providers_config_str(
            r#"
schema_version = 1

[[providers]]
id = "my-proxy"
display_name = "My Proxy"
command = ["/bin/echo", "hi"]
timeout_ms = 99999

[[providers]]
id = "low_timeout"
display_name = "Low"
short_code = "LT"
enabled = true
command = ["/bin/echo"]
timeout_ms = 10
"#,
            PathBuf::from("/cfg/providers.toml"),
        )?;
        assert!(!valid.providers[0].enabled);
        assert_eq!(valid.providers[0].short_code.as_str(), "my-proxy");
        assert_eq!(valid.providers[0].timeout_ms, MAX_PLUGIN_TIMEOUT_MS);
        assert!(valid.providers[1].enabled);
        assert_eq!(valid.providers[1].short_code.as_str(), "LT");
        assert_eq!(valid.providers[1].timeout_ms, MIN_PLUGIN_TIMEOUT_MS);

        let bad_cases = [
            "schema_version = 2\n",
            "schema_version = 1\nextra = true\n",
            "schema_version = 1\n[[providers]]\nid = \"my-proxy\"\ndisplay_name = \"A\"\ncommand = [\"x\"]\nunknown = 1\n",
            "schema_version = 1\n[[providers]]\nid = \"custom:my-proxy\"\ndisplay_name = \"A\"\ncommand = [\"x\"]\n",
            "schema_version = 1\n[[providers]]\nid = \"my-proxy\"\ndisplay_name = \"A\"\ncommand = []\n",
            "schema_version = 1\n[[providers]]\nid = \"my-proxy\"\ndisplay_name = \"A\"\ncommand = [\"\"]\n",
            "schema_version = 1\n[[providers]]\nid = \"my-proxy\"\ndisplay_name = \"A\"\ncommand = [\"/bin/x\", \"a\\u0000b\"]\n",
            "schema_version = 1\n[[providers]]\nid = \"dup-id\"\ndisplay_name = \"A\"\ncommand = [\"/bin/a\"]\n[[providers]]\nid = \"dup-id\"\ndisplay_name = \"B\"\ncommand = [\"/bin/b\"]\n",
        ];
        for case in bad_cases {
            assert!(
                parse_providers_config_str(case, PathBuf::from("/cfg/providers.toml")).is_err(),
                "expected error for config:\n{case}"
            );
        }

        let mut too_many = String::from("schema_version = 1\n");
        for idx in 0..=MAX_ENABLED_CUSTOM_PLUGINS {
            let _ = writeln!(
                too_many,
                "[[providers]]\nid = \"plug-{idx:02}\"\ndisplay_name = \"P{idx}\"\nenabled = true\ncommand = [\"/bin/true\"]"
            );
        }
        assert!(
            parse_providers_config_str(&too_many, PathBuf::from("/cfg/providers.toml")).is_err()
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn load_rejects_symlinks_and_group_or_world_writable_paths()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let tmp = tempfile::TempDir::new()?;
        let cfg_body = r#"
schema_version = 1

[[providers]]
id = "my-proxy"
display_name = "My Proxy"
enabled = true
command = ["/bin/true"]
"#;
        let path = write_secure_config(tmp.path(), cfg_body)?;
        let pace_dir = path.parent().ok_or("parent")?;
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        assert!(matches!(
            load_providers_config(&fs),
            PluginsConfigLoad::Loaded(_)
        ));
        let fp_secure = providers_config_state_fingerprint(&fs).ok_or("missing secure fp")?;

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666))?;
        let err_file = load_providers_config(&fs);
        assert!(matches!(
            err_file,
            PluginsConfigLoad::Error { ref reason, .. } if reason.contains("writable")
        ));
        let fp_insecure = providers_config_state_fingerprint(&fs).ok_or("missing insecure fp")?;
        assert_ne!(fp_secure, fp_insecure);

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        std::fs::set_permissions(pace_dir, std::fs::Permissions::from_mode(0o775))?;
        let err_dir = load_providers_config(&fs);
        assert!(matches!(
            err_dir,
            PluginsConfigLoad::Error { ref reason, .. } if reason.contains("directory")
        ));

        let sym_tmp = tempfile::TempDir::new()?;
        let real_cfg = sym_tmp.path().join("real.toml");
        std::fs::write(&real_cfg, cfg_body)?;
        let sym_dir = sym_tmp.path().join(".config").join("pace");
        std::fs::create_dir_all(&sym_dir)?;
        std::fs::set_permissions(&sym_dir, std::fs::Permissions::from_mode(0o700))?;
        symlink(&real_cfg, sym_dir.join(PROVIDERS_CONFIG_FILE_NAME))?;
        let sym_fs = RealFileSystem::with_home(sym_tmp.path().to_string_lossy().as_ref());
        assert!(matches!(
            load_providers_config(&sym_fs),
            PluginsConfigLoad::Error { .. }
        ));
        Ok(())
    }

    #[test]
    fn payload_validation_handles_all_statuses_unknown_exhausted_and_sanitization()
    -> Result<(), Box<dyn std::error::Error>> {
        let entry = sample_entry(true)?;
        let now = 1_765_000_000;

        let active_unknown = parse_plugin_payload(
            &entry,
            Some(Path::new("/cfg/providers.toml")),
            r#"{
                "contract": "pace_provider_v1",
                "status": "active",
                "plan_label": "Proxy\u0007 Plan",
                "account_label": "Team\nA",
                "quota_model": "credit_balance",
                "windows": [
                    { "label": "Monthly", "kind": "monthly", "used_percent": 42.5, "cost_usd": 4.25, "budget_usd": 10.0 },
                    { "label": "Daily", "kind": "daily_api", "used_percent": 100.0 }
                ]
            }"#,
            now,
        )?;
        assert_eq!(active_unknown.display_name.as_str(), "My Proxy");
        assert_eq!(active_unknown.short_code.as_str(), "my-proxy");
        assert_eq!(
            active_unknown
                .account_label
                .as_ref()
                .map(NonEmptyLabel::as_str),
            Some("Team A")
        );
        let ProviderState::Active {
            plan_label,
            windows,
            ..
        } = &active_unknown.state
        else {
            return Err("expected active state".into());
        };
        assert_eq!(plan_label.as_str(), "Proxy Plan");
        assert_eq!(windows[0].pace, PaceStatus::Unknown);
        assert_eq!(windows[1].pace, PaceStatus::Exhausted);

        let detected = parse_plugin_payload(
            &entry,
            None,
            r#"{"contract":"pace_provider_v1","status":"detected_no_api","hint":"Run\u001b[31m setup"}"#,
            now,
        )?;
        assert!(matches!(
            detected.state,
            ProviderState::Unconfigured { ref hint } if hint.as_str() == "Run setup"
        ));

        let degraded = parse_plugin_payload(
            &entry,
            None,
            r#"{"contract":"pace_provider_v1","status":"degraded","hint":"Upstream unavailable"}"#,
            now,
        )?;
        assert!(matches!(
            degraded.state,
            ProviderState::Degraded { ref reason } if reason.as_str() == "Upstream unavailable"
        ));

        let bad_payloads = [
            r#"{"contract":"wrong","status":"detected_no_api"}"#,
            r#"{"contract":"pace_provider_v1","status":"active","windows":[]}"#,
            r#"{"contract":"pace_provider_v1","status":"detected_no_api","extra":1}"#,
            r#"{"contract":"pace_provider_v1","status":"active","windows":[{"label":"M","kind":"monthly","used_percent":101.0}]}"#,
            r#"{"contract":"pace_provider_v1","status":"active","windows":[{"label":"M","kind":"monthly","used_percent":10.0,"resets_at_unix_secs":1000}]}"#,
        ];
        for bad in bad_payloads {
            assert!(
                parse_plugin_payload(&entry, None, bad, now).is_err(),
                "expected error for payload: {bad}"
            );
        }

        let big = "a".repeat(MAX_PLUGIN_STDOUT_BYTES + 1);
        assert!(parse_plugin_payload(&entry, None, &big, now).is_err());
        Ok(())
    }

    #[test]
    fn execute_passes_direct_argv_and_degrades_on_timeout_and_oversized_stdout()
    -> Result<(), Box<dyn std::error::Error>> {
        let entry = sample_entry(true)?;
        let clock = VirtualClock::new(1_765_000_000);
        let ok_cmd = StubCmd::ok(
            r#"{"contract":"pace_provider_v1","status":"active","windows":[{"label":"Credits","kind":"monthly","used_percent":25.0,"resets_at_unix_secs":1765500000}]}"#
                .to_owned(),
        );
        let snap = execute_custom_plugin(&entry, None, &ok_cmd, &clock);
        assert!(matches!(snap.state, ProviderState::Active { .. }));
        assert_eq!(
            ok_cmd
                .seen
                .lock()
                .map_err(|_| "seen lock poisoned")?
                .clone(),
            Some((
                "/usr/bin/my-pace-plugin".to_owned(),
                vec!["--json".to_owned()],
                2500
            ))
        );

        let timeout_cmd = StubCmd::err(CommandError::TimedOut {
            program: "/usr/bin/my-pace-plugin".to_owned(),
            timeout_ms: 2500,
        });
        let timed_out = execute_custom_plugin(&entry, None, &timeout_cmd, &clock);
        assert!(matches!(
            timed_out.state,
            ProviderState::Degraded { ref reason } if reason.as_str().contains("timed out")
        ));

        let big_stdout = "x".repeat(MAX_PLUGIN_STDOUT_BYTES + 10);
        let big_cmd = StubCmd::ok(big_stdout);
        let capped = execute_custom_plugin(&entry, None, &big_cmd, &clock);
        assert!(matches!(
            capped.state,
            ProviderState::Degraded { ref reason } if reason.as_str().contains("65536")
        ));

        let exit_cmd = StubCmd {
            response: Mutex::new(Some(Ok(CommandOutput {
                exit_code: 1,
                stdout: "RAW_STDOUT_SECRET_TOKEN".to_owned(),
                stderr: "RAW_STDERR_LEAK_LINE".to_owned(),
            }))),
            seen: Mutex::new(None),
        };
        let failed = execute_custom_plugin(&entry, None, &exit_cmd, &clock);
        let ProviderState::Degraded { reason } = failed.state else {
            return Err("expected degraded state".into());
        };
        assert!(!reason.as_str().contains("RAW_STDERR_LEAK_LINE"));
        assert!(!reason.as_str().contains("RAW_STDOUT_SECRET_TOKEN"));
        Ok(())
    }
}
