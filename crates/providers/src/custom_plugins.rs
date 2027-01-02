use crate::budgets::verify_real_subdirs_existing;
use crate::cache::{
    classify_cli_exit_failure, default_duration_for_kind, elapsed_from_reset, make_attempt_failure,
    make_degraded, redact_secrets, sanitize_cli_diagnostic, static_label, strip_ansi_and_controls,
};
use crate::fs_adapter::{is_windows_batch_path, open_regular_file_nofollow};
use crate::history::history_window_duration_key;
use pace_core::{
    Clock, CommandError, CommandRunner, CustomProviderId, FileSystem, NonEmptyLabel, ProviderId,
    ProviderSnapshot, ProviderState, QuotaModel, Ratio, RefreshAttemptKind, SourceHealth,
    UsdAmount, WindowDuration, WindowKind, pacing::make_quota_window,
};
use serde::de::{self, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeSet;
use std::fmt::{self, Write as _};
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
///
/// Validated on all statuses (rejecting malformed or oversized text) and surfaced only on
/// `detected_no_api` and `degraded` payloads; ignored on `active`.
pub const MAX_PLUGIN_HINT_CHARS: usize = 240;

/// Maximum character length for `hint` on `degraded` payloads (matching `sanitize_cli_diagnostic`).
pub const MAX_PLUGIN_DEGRADED_HINT_CHARS: usize = 160;

const CONFIG_ERROR_SLUG: &str = "plugins";
const RESERVED_DIAGNOSTIC_SLUGS: &[&str] = &[CONFIG_ERROR_SLUG, "budgets"];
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RawPluginStatus {
    Active,
    DetectedNoApi,
    Degraded,
}

#[derive(Debug, Clone)]
struct RawPluginPayload {
    contract: String,
    status: RawPluginStatus,
    plan_label: Option<String>,
    account_label: Option<String>,
    quota_model: Option<QuotaModel>,
    windows: Vec<RawPluginWindow>,
    hint: Option<String>,
}

#[derive(Debug, Clone)]
struct RawPluginWindow {
    label: String,
    kind: WindowKind,
    used_percent: f64,
    resets_at_unix_secs: Option<u64>,
    duration_secs: Option<u64>,
    cost_usd: Option<f64>,
    budget_usd: Option<f64>,
}

fn deserialize_strict_status<'de, D: Deserializer<'de>>(d: D) -> Result<RawPluginStatus, D::Error> {
    let s = String::deserialize(d)?;
    match s.as_str() {
        "active" => Ok(RawPluginStatus::Active),
        "detected_no_api" => Ok(RawPluginStatus::DetectedNoApi),
        "degraded" => Ok(RawPluginStatus::Degraded),
        _ => Err(de::Error::custom("invalid plugin status")),
    }
}

fn deserialize_strict_window_kind<'de, D: Deserializer<'de>>(d: D) -> Result<WindowKind, D::Error> {
    let s = String::deserialize(d)?;
    match s.as_str() {
        "rolling_5h" => Ok(WindowKind::Rolling5h),
        "weekly_7d" => Ok(WindowKind::Weekly7d),
        "monthly" => Ok(WindowKind::Monthly),
        "daily_api" => Ok(WindowKind::DailyApi),
        _ => Err(de::Error::custom("invalid window kind")),
    }
}

fn deserialize_strict_quota_model<'de, D: Deserializer<'de>>(d: D) -> Result<QuotaModel, D::Error> {
    let s = String::deserialize(d)?;
    match s.as_str() {
        "subscription_window" => Ok(QuotaModel::SubscriptionWindow),
        "credit_balance" => Ok(QuotaModel::CreditBalance),
        "local_session_only" => Ok(QuotaModel::LocalSessionOnly),
        _ => Err(de::Error::custom("invalid quota_model")),
    }
}

struct StrictStatus(RawPluginStatus);
impl<'de> Deserialize<'de> for StrictStatus {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        deserialize_strict_status(d).map(Self)
    }
}

struct StrictWindowKind(WindowKind);
impl<'de> Deserialize<'de> for StrictWindowKind {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        deserialize_strict_window_kind(d).map(Self)
    }
}

struct StrictQuotaModel(QuotaModel);
impl<'de> Deserialize<'de> for StrictQuotaModel {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        deserialize_strict_quota_model(d).map(Self)
    }
}

fn assign_unique_field<T, E: de::Error>(
    slot: &mut Option<T>,
    value: T,
    field: &str,
) -> Result<(), E> {
    if slot.is_some() {
        return Err(E::custom(format!("duplicate field `{field}`")));
    }
    *slot = Some(value);
    Ok(())
}

impl<'de> Deserialize<'de> for RawPluginWindow {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct WindowVisitor;
        impl<'de> Visitor<'de> for WindowVisitor {
            type Value = RawPluginWindow;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object for plugin window")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut label = None;
                let mut kind = None;
                let mut used_percent = None;
                let mut resets_at_unix_secs = None;
                let mut duration_secs = None;
                let mut cost_usd = None;
                let mut budget_usd = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "label" => assign_unique_field(&mut label, map.next_value()?, "label")?,
                        "kind" => assign_unique_field(
                            &mut kind,
                            map.next_value::<StrictWindowKind>()?.0,
                            "kind",
                        )?,
                        "used_percent" => {
                            assign_unique_field(
                                &mut used_percent,
                                map.next_value()?,
                                "used_percent",
                            )?;
                        }
                        "resets_at_unix_secs" => assign_unique_field(
                            &mut resets_at_unix_secs,
                            map.next_value::<Option<u64>>()?,
                            "resets_at_unix_secs",
                        )?,
                        "duration_secs" => assign_unique_field(
                            &mut duration_secs,
                            map.next_value::<Option<u64>>()?,
                            "duration_secs",
                        )?,
                        "cost_usd" => assign_unique_field(
                            &mut cost_usd,
                            map.next_value::<Option<f64>>()?,
                            "cost_usd",
                        )?,
                        "budget_usd" => assign_unique_field(
                            &mut budget_usd,
                            map.next_value::<Option<f64>>()?,
                            "budget_usd",
                        )?,
                        _ => return Err(de::Error::custom("unknown window field")),
                    }
                }
                Ok(RawPluginWindow {
                    label: label.ok_or_else(|| de::Error::missing_field("label"))?,
                    kind: kind.ok_or_else(|| de::Error::missing_field("kind"))?,
                    used_percent: used_percent
                        .ok_or_else(|| de::Error::missing_field("used_percent"))?,
                    resets_at_unix_secs: resets_at_unix_secs.flatten(),
                    duration_secs: duration_secs.flatten(),
                    cost_usd: cost_usd.flatten(),
                    budget_usd: budget_usd.flatten(),
                })
            }
        }
        // Strict object-only deserialization rejects positional JSON arrays and duplicate keys.
        deserializer.deserialize_map(WindowVisitor)
    }
}

impl<'de> Deserialize<'de> for RawPluginPayload {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct PayloadVisitor;
        impl<'de> Visitor<'de> for PayloadVisitor {
            type Value = RawPluginPayload;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object for pace_provider_v1 payload")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut contract = None;
                let mut status = None;
                let mut plan_label = None;
                let mut account_label = None;
                let mut quota_model = None;
                let mut windows = None;
                let mut hint = None;
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "contract" => {
                            assign_unique_field(&mut contract, map.next_value()?, "contract")?;
                        }
                        "status" => assign_unique_field(
                            &mut status,
                            map.next_value::<StrictStatus>()?.0,
                            "status",
                        )?,
                        "plan_label" => assign_unique_field(
                            &mut plan_label,
                            map.next_value::<Option<String>>()?,
                            "plan_label",
                        )?,
                        "account_label" => assign_unique_field(
                            &mut account_label,
                            map.next_value::<Option<String>>()?,
                            "account_label",
                        )?,
                        "quota_model" => assign_unique_field(
                            &mut quota_model,
                            map.next_value::<StrictQuotaModel>()?.0,
                            "quota_model",
                        )?,
                        "windows" => {
                            assign_unique_field(&mut windows, map.next_value()?, "windows")?;
                        }
                        "hint" => assign_unique_field(
                            &mut hint,
                            map.next_value::<Option<String>>()?,
                            "hint",
                        )?,
                        _ => return Err(de::Error::custom("unknown payload field")),
                    }
                }
                Ok(RawPluginPayload {
                    contract: contract.ok_or_else(|| de::Error::missing_field("contract"))?,
                    status: status.ok_or_else(|| de::Error::missing_field("status"))?,
                    plan_label: plan_label.flatten(),
                    account_label: account_label.flatten(),
                    quota_model,
                    windows: windows.unwrap_or_default(),
                    hint: hint.flatten(),
                })
            }
        }
        deserializer.deserialize_map(PayloadVisitor)
    }
}

/// Returns the canonical config path `<config_root>/pace/providers.toml`.
#[must_use]
pub fn providers_config_path(config_root: &Path) -> PathBuf {
    config_root.join("pace").join(PROVIDERS_CONFIG_FILE_NAME)
}

/// Builds a sanitized `Degraded` snapshot carrying a `providers.toml` error diagnostic.
#[must_use]
pub fn make_config_error_snapshot(config_path: Option<&Path>, reason: &str) -> ProviderSnapshot {
    let detected = config_path.map(|p| p.to_string_lossy().into_owned());
    let mut snap = make_degraded(
        ProviderId::Custom(CustomProviderId::PLUGINS_CONFIG_ERROR),
        detected,
        reason,
    );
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
    if cfg!(windows) && is_windows_batch_path(&command[0]) {
        return Err("batch scripts (.bat/.cmd) are not allowed in command[0]".to_owned());
    }
    Ok(command.to_vec())
}

fn validate_providers_config(
    raw: RawProvidersConfig,
    config_path: PathBuf,
) -> Result<CustomProvidersConfig, String> {
    if raw.schema_version != CUSTOM_PROVIDER_SCHEMA_VERSION {
        return Err(format!(
            "{PROVIDERS_CONFIG_FILE_NAME} has an unsupported schema_version (expected {CUSTOM_PROVIDER_SCHEMA_VERSION})"
        ));
    }

    let mut seen_ids = BTreeSet::new();
    let mut enabled_count = 0_usize;
    let mut providers = Vec::with_capacity(raw.providers.len());

    for entry in raw.providers {
        let custom_id = CustomProviderId::new(&entry.id)
            .map_err(|_| format!("{PROVIDERS_CONFIG_FILE_NAME} contains an invalid plugin id"))?;
        if RESERVED_DIAGNOSTIC_SLUGS.contains(&custom_id.slug()) {
            return Err(format!(
                "custom provider id `{}` is reserved for configuration diagnostics",
                custom_id.slug()
            ));
        }
        if !seen_ids.insert(custom_id) {
            return Err(format!(
                "{PROVIDERS_CONFIG_FILE_NAME} contains a duplicate plugin id"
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

fn byte_offset_to_line_col(raw: &str, offset: usize) -> (usize, usize) {
    let clamped = offset.min(raw.len());
    let mut line = 1_usize;
    let mut col = 1_usize;
    for (idx, ch) in raw.char_indices() {
        if idx >= clamped {
            break;
        }
        if ch == '\n' {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
    }
    (line, col)
}

fn format_toml_parse_error(raw: &str, err: &toml::de::Error) -> String {
    err.span().map_or_else(
        || format!("invalid {PROVIDERS_CONFIG_FILE_NAME}: syntax or schema error"),
        |span| {
            let (line, col) = byte_offset_to_line_col(raw, span.start);
            format!("invalid {PROVIDERS_CONFIG_FILE_NAME}: syntax or schema error at line {line}, column {col}")
        },
    )
}

fn format_json_parse_error(wire_id: &str, err: &serde_json::Error) -> String {
    let category = match err.classify() {
        serde_json::error::Category::Io => "io error",
        serde_json::error::Category::Syntax => "syntax error",
        serde_json::error::Category::Data => "schema error",
        serde_json::error::Category::Eof => "unexpected EOF",
    };
    format!(
        "`{wire_id}` emitted invalid {CUSTOM_PROVIDER_CONTRACT} JSON ({category} at line {}, column {})",
        err.line(),
        err.column()
    )
}

/// Parses and validates `providers.toml` content without touching the filesystem.
///
/// # Errors
///
/// Returns an allowlisted error message if TOML syntax, schema version, fields, IDs, commands,
/// or enabled plugin count fail validation (never echoing raw TOML source values).
pub fn parse_providers_config_str(
    raw: &str,
    config_path: PathBuf,
) -> Result<CustomProvidersConfig, String> {
    let parsed: RawProvidersConfig =
        toml::from_str(raw).map_err(|err| format_toml_parse_error(raw, &err))?;
    validate_providers_config(parsed, config_path)
}

const PLUGINS_FP_VERSION_PREFIX: &str = "v2:";
const PLUGINS_FP_DOMAIN_TAG: &[u8] = b"plugins-fp-v2\0";

fn digest_to_hex(hasher: Sha256) -> String {
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(PLUGINS_FP_VERSION_PREFIX.len() + 64);
    hex.push_str(PLUGINS_FP_VERSION_PREFIX);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn hash_bytes_with_modes(dir_mode: u32, file_mode: u32, bytes: &[u8], truncated: bool) -> String {
    let mut hasher = Sha256::new();
    hasher.update(PLUGINS_FP_DOMAIN_TAG);
    hasher.update(dir_mode.to_be_bytes());
    hasher.update(file_mode.to_be_bytes());
    hasher.update(if truncated {
        b"trunc:".as_slice()
    } else {
        b"ok:".as_slice()
    });
    hasher.update(bytes.len().to_be_bytes());
    hasher.update(bytes);
    digest_to_hex(hasher)
}

fn tag_fingerprint(tag: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(PLUGINS_FP_DOMAIN_TAG);
    hasher.update(tag);
    digest_to_hex(hasher)
}

fn inspect_providers_file(pace_dir: &Path) -> Result<Option<(File, PathBuf, u32, u32)>, String> {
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
    let (dir_mode, file_mode) = {
        use std::os::unix::fs::PermissionsExt as _;

        let dir_meta = std::fs::symlink_metadata(pace_dir)
            .map_err(|err| format!("failed to stat pace config dir: {err}"))?;
        if !dir_meta.file_type().is_dir() {
            return Err("pace config directory is not a regular directory".to_owned());
        }
        let file_meta = file
            .metadata()
            .map_err(|err| format!("failed to stat {PROVIDERS_CONFIG_FILE_NAME}: {err}"))?;
        (
            dir_meta.permissions().mode() & 0o777,
            file_meta.permissions().mode() & 0o777,
        )
    };
    #[cfg(not(unix))]
    let (dir_mode, file_mode) = (0_u32, 0_u32);
    Ok(Some((file, target, dir_mode, file_mode)))
}

fn read_bounded_bytes(file: File) -> Result<(Vec<u8>, bool), String> {
    let limit = u64::try_from(MAX_PROVIDERS_CONFIG_BYTES.saturating_add(1)).unwrap_or(u64::MAX);
    let mut bytes = Vec::new();
    file.take(limit)
        .read_to_end(&mut bytes)
        .map_err(|err| format!("failed to read {PROVIDERS_CONFIG_FILE_NAME}: {err}"))?;
    let truncated = bytes.len() > MAX_PROVIDERS_CONFIG_BYTES;
    if truncated {
        bytes.truncate(MAX_PROVIDERS_CONFIG_BYTES);
    }
    Ok((bytes, truncated))
}

fn providers_file_reachable(path: &Path) -> bool {
    !matches!(
        std::fs::symlink_metadata(path),
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            )
    )
}

#[cfg(unix)]
fn check_unix_providers_modes(dir_mode: u32, file_mode: u32) -> Option<String> {
    if (dir_mode & WRITABLE_BY_GROUP_OR_OTHER) != 0 {
        return Some(format!(
            "pace config directory is group- or world-writable (mode {dir_mode:04o}); run chmod 700"
        ));
    }
    if (file_mode & WRITABLE_BY_GROUP_OR_OTHER) != 0 {
        return Some(format!(
            "{PROVIDERS_CONFIG_FILE_NAME} is group- or world-writable (mode {file_mode:04o}); run chmod 600"
        ));
    }
    None
}

/// Loads and validates `<config_dir>/pace/providers.toml` and returns its SHA-256 fingerprint
/// derived from the exact same bounded read (including Unix directory/file mode bits).
#[must_use]
pub fn load_providers_config_with_fingerprint(
    fs: &dyn FileSystem,
) -> (PluginsConfigLoad, Option<String>) {
    let Some(config_dir) = fs.config_dir() else {
        return (PluginsConfigLoad::Missing, None);
    };
    let config_root = Path::new(&config_dir);
    let default_path = providers_config_path(config_root);
    let pace_dir = match verify_real_subdirs_existing(config_root, &["pace"]) {
        Ok(Some(dir)) => dir,
        Ok(None) => return (PluginsConfigLoad::Missing, None),
        Err(_) if !providers_file_reachable(&default_path) => {
            return (PluginsConfigLoad::Missing, None);
        }
        Err(reason) => {
            return (
                PluginsConfigLoad::Error {
                    config_path: Some(default_path),
                    reason: sanitize_cli_diagnostic(&reason),
                },
                Some(tag_fingerprint(b"bad-dir")),
            );
        }
    };
    let (file, target, dir_mode, file_mode) = match inspect_providers_file(&pace_dir) {
        Ok(Some(tuple)) => tuple,
        Ok(None) => return (PluginsConfigLoad::Missing, None),
        Err(reason) => {
            return (
                PluginsConfigLoad::Error {
                    config_path: Some(default_path),
                    reason,
                },
                Some(tag_fingerprint(b"bad-file")),
            );
        }
    };
    let (bytes, truncated) = match read_bounded_bytes(file) {
        Ok(res) => res,
        Err(reason) => {
            return (
                PluginsConfigLoad::Error {
                    config_path: Some(target),
                    reason,
                },
                Some(tag_fingerprint(b"read-err")),
            );
        }
    };
    let fp = Some(hash_bytes_with_modes(
        dir_mode, file_mode, &bytes, truncated,
    ));
    #[cfg(unix)]
    if let Some(reason) = check_unix_providers_modes(dir_mode, file_mode) {
        return (
            PluginsConfigLoad::Error {
                config_path: Some(target),
                reason,
            },
            fp,
        );
    }
    if truncated {
        return (
            PluginsConfigLoad::Error {
                config_path: Some(target),
                reason: format!(
                    "{PROVIDERS_CONFIG_FILE_NAME} exceeds {MAX_PROVIDERS_CONFIG_BYTES} byte limit"
                ),
            },
            fp,
        );
    }
    let Ok(raw) = std::str::from_utf8(&bytes) else {
        return (
            PluginsConfigLoad::Error {
                config_path: Some(target),
                reason: format!("{PROVIDERS_CONFIG_FILE_NAME} is not valid UTF-8"),
            },
            fp,
        );
    };
    let load = match parse_providers_config_str(raw, target.clone()) {
        Ok(cfg) => PluginsConfigLoad::Loaded(cfg),
        Err(reason) => PluginsConfigLoad::Error {
            config_path: Some(target),
            reason,
        },
    };
    (load, fp)
}

/// Loads and validates `<config_dir>/pace/providers.toml` with symlink, permission, and size checks.
#[must_use]
pub fn load_providers_config(fs: &dyn FileSystem) -> PluginsConfigLoad {
    load_providers_config_with_fingerprint(fs).0
}

/// Computes a SHA-256 fingerprint of `providers.toml` (including Unix directory/file mode bits),
/// returning `None` when absent so warm caches created without `providers.toml` remain valid.
#[must_use]
pub fn providers_config_state_fingerprint(fs: &dyn FileSystem) -> Option<String> {
    load_providers_config_with_fingerprint(fs).1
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

fn resolve_plugin_window_timing(
    resets_at_unix_secs: Option<u64>,
    duration: WindowDuration,
    now_secs: u64,
) -> Result<(Option<Ratio>, Option<u64>), String> {
    let Some(ts) = resets_at_unix_secs else {
        return Ok((None, None));
    };
    if ts <= now_secs {
        return Err("window resets_at_unix_secs is in the past".to_owned());
    }
    let total = duration.as_secs();
    let remaining = ts - now_secs;
    let elapsed = match remaining.cmp(&total) {
        std::cmp::Ordering::Equal => Some(Ratio::ZERO),
        // Keep the future reset anchor without fabricating elapsed progress for longer cycles.
        std::cmp::Ordering::Greater => None,
        std::cmp::Ordering::Less => elapsed_from_reset(ts, duration, now_secs),
    };
    Ok((elapsed, Some(ts)))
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
    let (elapsed, anchored_reset) =
        resolve_plugin_window_timing(raw.resets_at_unix_secs, duration, now_secs)?;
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
    let mut seen_identities = BTreeSet::new();
    for raw_win in &payload.windows {
        let win = build_plugin_window(raw_win, now_secs)?;
        let identity = (
            win.kind,
            history_window_duration_key(win.kind, win.window_secs.as_secs()),
            win.pool_label
                .as_ref()
                .map_or_default(|l| l.as_str().to_owned()),
            win.budget_usd.map(UsdAmount::to_tenth_cents),
        );
        if !seen_identities.insert(identity) {
            return Err(format!(
                "`{}` active payload contains duplicate normalized window identity",
                entry.custom_id.wire_id()
            ));
        }
        windows.push(win);
    }
    let quota_model = payload
        .quota_model
        .unwrap_or_else(|| entry.provider_id().capabilities().quota_model);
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
        quota_model: Some(quota_model),
        credit_balances: Vec::new(),
    })
}

/// Parses and validates a `pace_provider_v1` JSON payload into a [`ProviderSnapshot`].
///
/// # Errors
///
/// Returns an allowlisted error message if JSON syntax, contract tag, schema fields, labels,
/// window count/uniqueness, numeric bounds, or reset timestamps fail validation.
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
    let payload: RawPluginPayload = serde_json::from_str(stdout)
        .map_err(|err| format_json_parse_error(entry.custom_id.wire_id(), &err))?;
    if payload.contract != CUSTOM_PROVIDER_CONTRACT {
        return Err(format!(
            "`{}` returned unsupported contract (expected {CUSTOM_PROVIDER_CONTRACT})",
            entry.custom_id.wire_id()
        ));
    }
    let account_label = payload
        .account_label
        .as_deref()
        .map(|s| sanitize_bounded_plugin_text(s, MAX_PLUGIN_LABEL_CHARS, "account_label"))
        .transpose()?;
    let hint_max = if payload.status == RawPluginStatus::Degraded {
        MAX_PLUGIN_DEGRADED_HINT_CHARS
    } else {
        MAX_PLUGIN_HINT_CHARS
    };
    // Validate `hint` across all statuses so malformed/oversized text fails fast; only
    // `detected_no_api` and `degraded` surface it, while `active` intentionally ignores it.
    let hint = payload
        .hint
        .as_deref()
        .map(|s| sanitize_bounded_plugin_text(s, hint_max, "hint"))
        .transpose()?;
    let detected_path = config_path.map(|p| p.to_string_lossy().into_owned());

    match payload.status {
        RawPluginStatus::Active => {
            build_active_plugin_snapshot(entry, &payload, account_label, detected_path, now_secs)
        }
        RawPluginStatus::DetectedNoApi | RawPluginStatus::Degraded => {
            if !payload.windows.is_empty() {
                return Err(format!(
                    "`{}` must omit windows when status is not active",
                    entry.custom_id.wire_id()
                ));
            }
            if payload.plan_label.is_some() {
                return Err(format!(
                    "`{}` must omit plan_label when status is not active",
                    entry.custom_id.wire_id()
                ));
            }
            if payload.status == RawPluginStatus::DetectedNoApi {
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
                    credit_balances: Vec::new(),
                })
            } else {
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
}

/// Executes a single custom plugin directly via `cmd.run_bounded` (never through a shell),
/// returning `(snapshot, execution_timed_out)`.
#[must_use]
pub fn execute_custom_plugin_with_timeout_flag(
    entry: &CustomPluginEntry,
    config_path: Option<&Path>,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
) -> (ProviderSnapshot, bool) {
    let program = entry.program();
    if cfg!(windows) && is_windows_batch_path(program) {
        let now_secs = clock.now_unix_secs();
        return (
            plugin_degraded(
                entry,
                config_path,
                now_secs,
                RefreshAttemptKind::TransientError,
                &format!(
                    "`{}` batch scripts (.bat/.cmd) are not allowed",
                    entry.custom_id.wire_id()
                ),
            ),
            false,
        );
    }
    let args: Vec<&str> = entry.command.iter().skip(1).map(String::as_str).collect();
    let run_res = cmd.run_bounded(program, &args, entry.timeout_ms, MAX_PLUGIN_STDOUT_BYTES);
    // Sample clock after execution finishes so resets and observed_at reflect completion time.
    let now_secs = clock.now_unix_secs();
    let output = match run_res {
        Ok(out) => out,
        Err(CommandError::NotFound(_)) => {
            return (
                plugin_degraded(
                    entry,
                    config_path,
                    now_secs,
                    RefreshAttemptKind::TransientError,
                    &format!("`{}` command not found", entry.custom_id.wire_id()),
                ),
                false,
            );
        }
        Err(CommandError::TimedOut { timeout_ms, .. }) => {
            return (
                plugin_degraded(
                    entry,
                    config_path,
                    now_secs,
                    RefreshAttemptKind::TransientError,
                    &format!(
                        "`{}` timed out after {timeout_ms}ms",
                        entry.custom_id.wire_id()
                    ),
                ),
                true,
            );
        }
        Err(CommandError::ExecutionFailed { reason, .. }) => {
            return (
                plugin_degraded(
                    entry,
                    config_path,
                    now_secs,
                    RefreshAttemptKind::TransientError,
                    &format!(
                        "`{}` failed to execute: {reason}",
                        entry.custom_id.wire_id()
                    ),
                ),
                false,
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
        return (
            plugin_degraded(entry, config_path, now_secs, kind, &msg),
            false,
        );
    }
    match parse_plugin_payload(entry, config_path, &output.stdout, now_secs) {
        Ok(snapshot) => (snapshot, false),
        Err(reason) => (
            plugin_degraded(
                entry,
                config_path,
                now_secs,
                RefreshAttemptKind::TransientError,
                &reason,
            ),
            false,
        ),
    }
}

/// Executes a single custom plugin directly via `cmd.run_bounded` (never through a shell).
#[must_use]
pub fn execute_custom_plugin(
    entry: &CustomPluginEntry,
    config_path: Option<&Path>,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
) -> ProviderSnapshot {
    execute_custom_plugin_with_timeout_flag(entry, config_path, cmd, clock).0
}

#[cfg(test)]
mod tests {
    use super::*;
    use pace_core::{CommandOutput, PaceStatus, VirtualClock};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct StubCmd {
        response: Mutex<Option<Result<CommandOutput, CommandError>>>,
        seen: Mutex<Option<(String, Vec<String>, u64)>>,
        bump_clock: Option<std::sync::Arc<AtomicU64>>,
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
                bump_clock: None,
            }
        }

        const fn err(err: CommandError) -> Self {
            Self {
                response: Mutex::new(Some(Err(err))),
                seen: Mutex::new(None),
                bump_clock: None,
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
            if let Some(ref clock) = self.bump_clock {
                clock.fetch_add(100, Ordering::SeqCst);
            }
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

    struct SteppingClock(std::sync::Arc<AtomicU64>);
    impl Clock for SteppingClock {
        fn now_unix_secs(&self) -> u64 {
            self.0.load(Ordering::SeqCst)
        }
    }

    #[cfg(unix)]
    fn write_secure_config(root: &Path, body: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = root.join(".config").join("pace");
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(PROVIDERS_CONFIG_FILE_NAME);
        std::fs::write(&path, body)?;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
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
    fn toml_schema_validates_defaults_clamps_reserved_id_and_redacts_parse_errors()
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

        let secret_err = parse_providers_config_str(
            "schema_version = 1\nSUPER_SECRET_SENTINEL = 123\n",
            PathBuf::from("/cfg/providers.toml"),
        )
        .err()
        .ok_or("expected parse error")?;
        assert!(!secret_err.contains("SUPER_SECRET_SENTINEL"));
        assert!(secret_err.contains("line 2"));

        let bad_schema_err = parse_providers_config_str(
            "schema_version = 987654\n",
            PathBuf::from("/cfg/providers.toml"),
        )
        .err()
        .ok_or("expected schema_version error")?;
        assert!(!bad_schema_err.contains("987654"));
        let bad_id_err = parse_providers_config_str(
            "schema_version = 1\n[[providers]]\nid = \"BAD_ID_SENTINEL\"\ndisplay_name = \"A\"\ncommand = [\"/bin/x\"]\n",
            PathBuf::from("/cfg/providers.toml"),
        )
        .err()
        .ok_or("expected invalid id error")?;
        assert!(!bad_id_err.contains("BAD_ID_SENTINEL"));
        let dup_id_err = parse_providers_config_str(
            "schema_version = 1\n[[providers]]\nid = \"dup-secret\"\ndisplay_name = \"A\"\ncommand = [\"/bin/a\"]\n[[providers]]\nid = \"dup-secret\"\ndisplay_name = \"B\"\ncommand = [\"/bin/b\"]\n",
            PathBuf::from("/cfg/providers.toml"),
        )
        .err()
        .ok_or("expected duplicate id error")?;
        assert!(!dup_id_err.contains("dup-secret"));

        let bad_cases = [
            "schema_version = 2\n",
            "schema_version = 1\n[[providers]]\nid = \"plugins\"\ndisplay_name = \"A\"\nenabled = false\ncommand = [\"/bin/x\"]\n",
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
    fn load_rejects_symlinks_permissions_and_tracks_content_only_fingerprint()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::fs_adapter::RealFileSystem;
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
        let (loaded, fp_secure) = load_providers_config_with_fingerprint(&fs);
        assert!(matches!(loaded, PluginsConfigLoad::Loaded(_)));
        let fp_secure = fp_secure.ok_or("missing secure fp")?;

        // Content-only edit at identical 0o600 mode must invalidate fingerprint.
        std::fs::write(&path, cfg_body.replace("My Proxy", "My Proxy V2"))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        let fp_edited = providers_config_state_fingerprint(&fs).ok_or("missing edited fp")?;
        assert_ne!(fp_secure, fp_edited);

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666))?;
        let (err_file, fp_insecure) = load_providers_config_with_fingerprint(&fs);
        assert!(matches!(
            err_file,
            PluginsConfigLoad::Error { ref reason, .. } if reason.contains("writable")
        ));
        assert_ne!(fp_edited, fp_insecure.ok_or("missing insecure fp")?);

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        std::fs::set_permissions(pace_dir, std::fs::Permissions::from_mode(0o775))?;
        assert!(matches!(
            load_providers_config(&fs),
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
    fn payload_validation_handles_statuses_reset_anchors_dupes_arrays_and_redaction()
    -> Result<(), Box<dyn std::error::Error>> {
        let entry = sample_entry(true)?;
        let now = 1_765_000_000;

        let active_snap = parse_plugin_payload(
            &entry,
            Some(Path::new("/cfg/providers.toml")),
            r#"{
                "contract": "pace_provider_v1",
                "status": "active",
                "plan_label": "Proxy\u0007 Plan",
                "account_label": "Team\nA",
                "windows": [
                    { "label": "Start", "kind": "daily_api", "used_percent": 10.0, "resets_at_unix_secs": 1765086400 },
                    { "label": "LongMonth", "kind": "monthly", "used_percent": 20.0, "resets_at_unix_secs": 1767678400 },
                    { "label": "Full", "kind": "daily_api", "used_percent": 100.0 }
                ]
            }"#,
            now,
        )?;
        let ProviderState::Active {
            plan_label,
            windows,
            ..
        } = &active_snap.state
        else {
            return Err("expected active state".into());
        };
        assert_eq!(plan_label.as_str(), "Proxy Plan");
        assert_eq!(windows[0].elapsed, Some(Ratio::ZERO));
        assert_eq!(windows[0].resets_at_unix_secs, Some(now + 86_400));
        assert_eq!(windows[1].elapsed, None);
        assert_eq!(windows[1].resets_at_unix_secs, Some(now + 31 * 86_400));
        assert_eq!(windows[2].pace, PaceStatus::Exhausted);

        let secret_json_err = parse_plugin_payload(
            &entry,
            None,
            r#"{"contract":"pace_provider_v1","status":"detected_no_api","SECRET_FIELD":"sk-12345"}"#,
            now,
        )
        .err()
        .ok_or("expected json error")?;
        assert!(!secret_json_err.contains("SECRET_FIELD"));
        assert!(!secret_json_err.contains("sk-12345"));

        let omitted_quota_model = parse_plugin_payload(
            &entry,
            None,
            r#"{"contract":"pace_provider_v1","status":"detected_no_api"}"#,
            now,
        )?;
        assert_eq!(omitted_quota_model.quota_model, None);

        let degraded_hint_161 = format!(
            r#"{{"contract":"pace_provider_v1","status":"degraded","hint":"{}"}}"#,
            "x".repeat(MAX_PLUGIN_DEGRADED_HINT_CHARS + 1)
        );
        let bad_payloads = [
            r#"["pace_provider_v1","detected_no_api"]"#,
            r#"{"contract":"pace_provider_v1","status":{"active":null},"windows":[{"label":"M","kind":"monthly","used_percent":10.0}]}"#,
            r#"{"contract":"pace_provider_v1","status":"active","windows":[{"label":"M","kind":{"monthly":null},"used_percent":10.0}]}"#,
            r#"{"contract":"pace_provider_v1","status":"detected_no_api","quota_model":{"credit_balance":null}}"#,
            r#"{"contract":"pace_provider_v1","status":"detected_no_api","quota_model":null}"#,
            r#"{"contract":"pace_provider_v1","status":"active","windows":[["M","monthly",10.0]]}"#,
            r#"{"contract":"pace_provider_v1","contract":"pace_provider_v1","status":"detected_no_api"}"#,
            r#"{"contract":"wrong","status":"detected_no_api"}"#,
            r#"{"contract":"pace_provider_v1","status":"active","windows":[]}"#,
            r#"{"contract":"pace_provider_v1","status":"detected_no_api","plan_label":"X"}"#,
            r#"{"contract":"pace_provider_v1","status":"degraded","windows":[{"label":"M","kind":"monthly","used_percent":1.0}]}"#,
            r#"{"contract":"pace_provider_v1","status":"active","windows":[{"label":"M","kind":"monthly","used_percent":10.0},{"label":"M","kind":"monthly","used_percent":20.0,"duration_secs":2678400}]}"#,
            r#"{"contract":"pace_provider_v1","status":"active","windows":[{"label":"M","kind":"monthly","used_percent":101.0}]}"#,
            r#"{"contract":"pace_provider_v1","status":"active","windows":[{"label":"M","kind":"monthly","used_percent":10.0,"resets_at_unix_secs":1000}]}"#,
            &degraded_hint_161,
        ];
        for bad in bad_payloads {
            assert!(
                parse_plugin_payload(&entry, None, bad, now).is_err(),
                "expected error for payload: {bad}"
            );
        }
        Ok(())
    }

    #[test]
    fn execute_samples_clock_after_run_and_separates_timeout_flag()
    -> Result<(), Box<dyn std::error::Error>> {
        let entry = sample_entry(true)?;
        let clock_val = std::sync::Arc::new(AtomicU64::new(1_765_000_000));
        let stepping = SteppingClock(std::sync::Arc::clone(&clock_val));
        let mut step_cmd = StubCmd::ok(
            r#"{"contract":"pace_provider_v1","status":"active","windows":[{"label":"C","kind":"monthly","used_percent":10.0,"resets_at_unix_secs":1765000050}]}"#
                .to_owned(),
        );
        step_cmd.bump_clock = Some(clock_val);
        let (stale_reset, timed_out_flag) =
            execute_custom_plugin_with_timeout_flag(&entry, None, &step_cmd, &stepping);
        assert!(!timed_out_flag);
        assert!(matches!(
            stale_reset.state,
            ProviderState::Degraded { ref reason } if reason.as_str().contains("past")
        ));

        let clock = VirtualClock::new(1_765_000_000);
        let degraded_timed_out_text = StubCmd::ok(
            r#"{"contract":"pace_provider_v1","status":"degraded","hint":"upstream request timed out"}"#
                .to_owned(),
        );
        let (deg_snap, deg_flag) =
            execute_custom_plugin_with_timeout_flag(&entry, None, &degraded_timed_out_text, &clock);
        assert!(!deg_flag);
        assert!(matches!(deg_snap.state, ProviderState::Degraded { .. }));
        assert_eq!(
            degraded_timed_out_text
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

        let real_timeout = StubCmd::err(CommandError::TimedOut {
            program: "/usr/bin/my-pace-plugin".to_owned(),
            timeout_ms: 2500,
        });
        let (_snap, flag) =
            execute_custom_plugin_with_timeout_flag(&entry, None, &real_timeout, &clock);
        assert!(flag);

        let big_cmd = StubCmd::ok("x".repeat(MAX_PLUGIN_STDOUT_BYTES + 10));
        let (capped, capped_flag) =
            execute_custom_plugin_with_timeout_flag(&entry, None, &big_cmd, &clock);
        assert!(!capped_flag);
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
            bump_clock: None,
        };
        let failed = execute_custom_plugin(&entry, None, &exit_cmd, &clock);
        let ProviderState::Degraded { reason } = failed.state else {
            return Err("expected degraded state".into());
        };
        assert!(!reason.as_str().contains("RAW_STDERR_LEAK_LINE"));
        assert!(!reason.as_str().contains("RAW_STDOUT_SECRET_TOKEN"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_config_dirs_report_missing_without_file_and_error_with_file()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::fs_adapter::RealFileSystem;
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        // 1. Symlinked `~/.config` without `providers.toml` -> Missing; with file -> Error.
        let tmp_cfg = tempfile::TempDir::new()?;
        let real_cfg_dir = tmp_cfg.path().join("dotfiles").join("config");
        let real_pace_dir = real_cfg_dir.join("pace");
        std::fs::create_dir_all(&real_pace_dir)?;
        std::fs::set_permissions(&real_pace_dir, std::fs::Permissions::from_mode(0o700))?;
        let home_cfg = tmp_cfg.path().join("home");
        std::fs::create_dir_all(&home_cfg)?;
        symlink(&real_cfg_dir, home_cfg.join(".config"))?;
        let fs_cfg = RealFileSystem::with_home(home_cfg.to_string_lossy().as_ref());
        assert_eq!(
            load_providers_config_with_fingerprint(&fs_cfg),
            (PluginsConfigLoad::Missing, None)
        );

        std::fs::write(
            real_pace_dir.join(PROVIDERS_CONFIG_FILE_NAME),
            "schema_version = 1\n",
        )?;
        let (cfg_err, cfg_fp) = load_providers_config_with_fingerprint(&fs_cfg);
        assert!(matches!(
            cfg_err,
            PluginsConfigLoad::Error { ref reason, .. }
                if reason.contains("refusing to traverse symlink")
        ));
        assert!(cfg_fp.is_some());

        // 2. Symlinked `~/.config/pace` without `providers.toml` -> Missing; with file -> Error.
        let tmp_pace = tempfile::TempDir::new()?;
        let target_pace_dir = tmp_pace.path().join("dotfiles").join("pace");
        std::fs::create_dir_all(&target_pace_dir)?;
        std::fs::set_permissions(&target_pace_dir, std::fs::Permissions::from_mode(0o700))?;
        let home_pace = tmp_pace.path().join("home");
        std::fs::create_dir_all(home_pace.join(".config"))?;
        symlink(&target_pace_dir, home_pace.join(".config").join("pace"))?;
        let fs_pace = RealFileSystem::with_home(home_pace.to_string_lossy().as_ref());
        assert_eq!(
            load_providers_config_with_fingerprint(&fs_pace),
            (PluginsConfigLoad::Missing, None)
        );

        std::fs::write(
            target_pace_dir.join(PROVIDERS_CONFIG_FILE_NAME),
            "schema_version = 1\n",
        )?;
        let (pace_err, pace_fp) = load_providers_config_with_fingerprint(&fs_pace);
        assert!(matches!(
            pace_err,
            PluginsConfigLoad::Error { ref reason, .. }
                if reason.contains("refusing to traverse symlink")
        ));
        assert!(pace_fp.is_some());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_dangling_and_eloop_config_dirs_report_error()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::fs_adapter::RealFileSystem;
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        // Dangling `providers.toml` symlink beneath a symlinked config dir -> Error (not Missing).
        let tmp_dangle = tempfile::TempDir::new()?;
        let real_cfg = tmp_dangle.path().join("dotfiles").join("config");
        let real_pace = real_cfg.join("pace");
        std::fs::create_dir_all(&real_pace)?;
        std::fs::set_permissions(&real_pace, std::fs::Permissions::from_mode(0o700))?;
        symlink(
            tmp_dangle.path().join("nonexistent-providers.toml"),
            real_pace.join(PROVIDERS_CONFIG_FILE_NAME),
        )?;
        let home_dangle = tmp_dangle.path().join("home");
        std::fs::create_dir_all(&home_dangle)?;
        symlink(&real_cfg, home_dangle.join(".config"))?;
        let fs_dangle = RealFileSystem::with_home(home_dangle.to_string_lossy().as_ref());
        let (dangle_err, dangle_fp) = load_providers_config_with_fingerprint(&fs_dangle);
        assert!(matches!(
            dangle_err,
            PluginsConfigLoad::Error { ref reason, .. }
                if reason.contains("refusing to traverse symlink")
        ));
        assert!(dangle_fp.is_some());

        // Non-NotFound stat error (ELOOP) via self-loop `~/.config/pace -> pace`.
        let tmp_loop = tempfile::TempDir::new()?;
        let cfg_dir = tmp_loop.path().join(".config");
        std::fs::create_dir_all(&cfg_dir)?;
        symlink("pace", cfg_dir.join("pace"))?;
        let default_path = cfg_dir.join("pace").join(PROVIDERS_CONFIG_FILE_NAME);
        let err_kind = std::fs::symlink_metadata(&default_path)
            .err()
            .ok_or("expected ELOOP stat error on self-loop symlink")?
            .kind();
        assert!(!matches!(
            err_kind,
            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
        ));
        let fs_loop = RealFileSystem::with_home(tmp_loop.path().to_string_lossy().as_ref());
        let (loop_err, loop_fp) = load_providers_config_with_fingerprint(&fs_loop);
        assert!(matches!(
            loop_err,
            PluginsConfigLoad::Error { ref reason, .. }
                if reason.contains("refusing to traverse symlink")
        ));
        assert!(loop_fp.is_some());
        Ok(())
    }

    #[test]
    fn active_payload_validates_and_ignores_hint() -> Result<(), Box<dyn std::error::Error>> {
        let entry = sample_entry(true)?;
        let now = 1_765_000_000;
        let ok_snap = parse_plugin_payload(
            &entry,
            Some(Path::new("/cfg/providers.toml")),
            r#"{"contract":"pace_provider_v1","status":"active","hint":"ignored note","windows":[{"label":"M","kind":"monthly","used_percent":12.0}]}"#,
            now,
        )?;
        assert!(matches!(ok_snap.state, ProviderState::Active { .. }));
        assert_eq!(ok_snap.last_attempt, None);

        let too_long = format!(
            r#"{{"contract":"pace_provider_v1","status":"active","hint":"{}","windows":[{{"label":"M","kind":"monthly","used_percent":12.0}}]}}"#,
            "x".repeat(MAX_PLUGIN_HINT_CHARS + 1)
        );
        assert!(parse_plugin_payload(&entry, None, &too_long, now).is_err());
        Ok(())
    }
}
