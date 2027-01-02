use crate::cache::{join_path, make_degraded, sanitize_cli_diagnostic, static_label};
use pace_core::{
    BUDGET_CONFIG_SCHEMA_VERSION, BudgetConfig, BudgetPeriod, Clock, CommandRunner,
    CustomProviderId, FileSystem, FsError, MAX_BUDGET_RULES, NonEmptyLabel, ProviderId,
    ProviderSnapshot, ProviderState, QuotaModel, QuotaWindow, RefreshAttempt, RefreshAttemptKind,
    SourceHealth, UsdAmount, WindowKind, make_budget_quota_window,
};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

/// Filename for persisted zero-secret local spend budget rules.
pub const BUDGETS_FILE_NAME: &str = "budgets.json";

/// Filename for the exclusive lock serializing local budget edits.
pub const BUDGETS_LOCK_FILE_NAME: &str = "budgets.lock";

/// Maximum byte size accepted when reading or writing `budgets.json` (`64 KiB`).
pub const MAX_BUDGETS_FILE_BYTES: usize = 64 * 1024;

const MAX_MICROUSD: f64 = 1_000_000_000_000_000.0;

/// Result of reading `<config_dir>/pace/budgets.json` (`~/.config/pace/budgets.json` only when
/// no config directory is reported).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BudgetsLoad {
    /// No `budgets.json` file exists.
    Missing,
    /// Validated budget configuration loaded from disk.
    Loaded(BudgetConfig),
    /// File existed but was oversized, symlinked, unreadable, or invalid JSON.
    Corrupt(String),
}

/// Returns the canonical path `<config_root>/pace/budgets.json`.
#[must_use]
pub fn budgets_path(config_root: &Path) -> PathBuf {
    config_root.join("pace").join(BUDGETS_FILE_NAME)
}

fn verify_base_dir(base_root: &Path, create: bool) -> Result<(), String> {
    if crate::fs_adapter::path_has_symlink_component(base_root) {
        return Err(format!(
            "refusing to traverse symlink or non-directory path {}",
            base_root.display()
        ));
    }
    match std::fs::symlink_metadata(base_root) {
        Ok(meta) if meta.file_type().is_dir() => Ok(()),
        Ok(_) => Err(format!(
            "refusing to traverse symlink or non-directory path {}",
            base_root.display()
        )),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound && create => {
            std::fs::create_dir_all(base_root).map_err(|create_err| {
                format!(
                    "failed to create directory {}: {create_err}",
                    base_root.display()
                )
            })?;
            let meta = std::fs::symlink_metadata(base_root).map_err(|stat_err| {
                format!(
                    "failed to stat directory {}: {stat_err}",
                    base_root.display()
                )
            })?;
            if meta.file_type().is_dir() {
                Ok(())
            } else {
                Err(format!(
                    "refusing to traverse symlink or non-directory path {}",
                    base_root.display()
                ))
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!("failed to stat {}: {err}", base_root.display())),
    }
}

/// Checks each segment in `subdirs` under `base_root` without following symlinks.
///
/// Returns `Ok(None)` when a segment does not exist yet.
///
/// # Errors
///
/// Returns an error if any existing segment (or `base_root` when present) is a symlink or non-directory.
pub fn verify_real_subdirs_existing(
    base_root: &Path,
    subdirs: &[&str],
) -> Result<Option<PathBuf>, String> {
    verify_base_dir(base_root, false)?;
    match std::fs::symlink_metadata(base_root) {
        Ok(meta) if meta.file_type().is_dir() => {}
        Ok(_) => {
            return Err(format!(
                "refusing to traverse symlink or non-directory path {}",
                base_root.display()
            ));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("failed to stat {}: {err}", base_root.display())),
    }
    let mut cur = base_root.to_path_buf();
    for segment in subdirs {
        cur.push(segment);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => {
                return Err(format!(
                    "refusing to traverse symlink or non-directory path {}",
                    cur.display()
                ));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(format!("failed to stat {}: {err}", cur.display())),
        }
    }
    Ok(Some(cur))
}

/// Creates and verifies each segment in `subdirs` under `base_root` without following symlinks.
///
/// # Errors
///
/// Returns an error if `base_root` or any created/existing segment is a symlink or non-directory,
/// or if directory creation fails.
pub fn ensure_real_subdirs(base_root: &Path, subdirs: &[&str]) -> Result<PathBuf, String> {
    verify_base_dir(base_root, true)?;
    let mut cur = base_root.to_path_buf();
    for segment in subdirs {
        cur.push(segment);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => {
                return Err(format!(
                    "refusing to traverse symlink or non-directory path {}",
                    cur.display()
                ));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if let Err(create_err) = std::fs::create_dir(&cur)
                    && create_err.kind() != std::io::ErrorKind::AlreadyExists
                {
                    return Err(format!(
                        "failed to create directory {}: {create_err}",
                        cur.display()
                    ));
                }
                let meta = std::fs::symlink_metadata(&cur).map_err(|stat_err| {
                    format!("failed to stat directory {}: {stat_err}", cur.display())
                })?;
                if !meta.file_type().is_dir() {
                    return Err(format!(
                        "refusing to traverse symlink or non-directory path {}",
                        cur.display()
                    ));
                }
            }
            Err(err) => return Err(format!("failed to stat {}: {err}", cur.display())),
        }
    }
    Ok(cur)
}

pub(crate) fn load_json_from_dir_nofollow<T: serde::de::DeserializeOwned>(
    pace_dir: &Path,
    file_name: &str,
    max_bytes: usize,
) -> Result<Option<T>, String> {
    use std::io::Read as _;

    let path = pace_dir.join(file_name);
    let file = match crate::fs_adapter::open_regular_file_nofollow(&path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.to_string()),
    };
    let limit = u64::try_from(max_bytes.saturating_add(1)).unwrap_or(u64::MAX);
    let mut bytes = Vec::new();
    file.take(limit)
        .read_to_end(&mut bytes)
        .map_err(|err| err.to_string())?;
    if bytes.len() > max_bytes {
        return Err(format!("{file_name} exceeds {max_bytes} byte limit"));
    }
    let raw = std::str::from_utf8(&bytes).map_err(|_| format!("{file_name} is not valid UTF-8"))?;
    serde_json::from_str::<T>(raw)
        .map(Some)
        .map_err(|err| format!("invalid {file_name}: {err}"))
}

/// Loads `budgets.json` directly from a verified directory without following symlinks.
#[must_use]
pub fn load_budgets_from_dir(pace_dir: &Path) -> BudgetsLoad {
    match load_json_from_dir_nofollow::<BudgetConfig>(
        pace_dir,
        BUDGETS_FILE_NAME,
        MAX_BUDGETS_FILE_BYTES,
    ) {
        Ok(None) => BudgetsLoad::Missing,
        Ok(Some(cfg)) => BudgetsLoad::Loaded(cfg),
        Err(err) => BudgetsLoad::Corrupt(err),
    }
}

pub(crate) fn with_dir_lock<T, F>(pace_dir: &Path, lock_file_name: &str, op: F) -> Result<T, String>
where
    F: FnOnce() -> Result<T, String>,
{
    if crate::fs_adapter::path_has_symlink_component(pace_dir) {
        return Err(format!(
            "refusing to lock {lock_file_name} under symlink or non-directory path {}",
            pace_dir.display()
        ));
    }
    let meta = std::fs::symlink_metadata(pace_dir)
        .map_err(|err| format!("failed to stat {}: {err}", pace_dir.display()))?;
    if !meta.file_type().is_dir() {
        return Err(format!(
            "refusing to lock {lock_file_name} under symlink or non-directory path {}",
            pace_dir.display()
        ));
    }
    let lock_path = pace_dir.join(lock_file_name);
    let lock_file = crate::fs_adapter::open_lock_file_nofollow(&lock_path)
        .map_err(|err| format!("failed to open {lock_file_name}: {err}"))?;
    lock_file
        .lock()
        .map_err(|err| format!("failed to lock {lock_file_name}: {err}"))?;
    op()
}

/// Holds an exclusive file lock on `<pace_dir>/budgets.lock` (nofollow) for `op`.
///
/// # Errors
///
/// Returns an error if `pace_dir` is a symlink/non-directory, the lock file cannot be opened
/// without following symlinks, or acquiring the lock fails.
pub fn with_budgets_lock<T, F>(pace_dir: &Path, op: F) -> Result<T, String>
where
    F: FnOnce() -> Result<T, String>,
{
    with_dir_lock(pace_dir, BUDGETS_LOCK_FILE_NAME, op)
}

pub(crate) fn config_dir_specs(fs: &dyn FileSystem) -> Vec<(String, Vec<&'static str>)> {
    let mut specs = Vec::new();
    // Strict XDG single-directory resolution: `fs.config_dir()` is authoritative whenever present,
    // falling back to `~/.config` only when `fs.config_dir()` returns `None`.
    if let Some(config_dir) = fs.config_dir() {
        specs.push((config_dir, vec!["pace"]));
    } else if let Some(home) = fs.home_dir() {
        specs.push((home.to_owned(), vec![".config", "pace"]));
    }
    specs
}

pub(crate) fn config_pace_dir_for_fs(fs: &dyn FileSystem) -> Option<PathBuf> {
    for (base, subdirs) in config_dir_specs(fs) {
        if let Ok(Some(dir)) = crate::cache::check_real_parent_dir(fs, &base, &subdirs) {
            return Some(PathBuf::from(dir));
        }
    }
    None
}

pub(crate) fn load_json_config_with_dir<T: serde::de::DeserializeOwned>(
    fs: &dyn FileSystem,
    file_name: &str,
    max_bytes: usize,
) -> Result<Option<(PathBuf, T)>, String> {
    for (base, subdirs) in config_dir_specs(fs) {
        let dir = match crate::cache::check_real_parent_dir(fs, &base, &subdirs) {
            Ok(Some(dir)) => dir,
            Ok(None) => continue,
            Err(err) => return Err(err.to_string()),
        };
        let path = join_path(&dir, &[file_name]);
        match fs.read_regular_bytes_bounded(&path, max_bytes) {
            Ok((_, true)) => {
                return Err(format!("{file_name} exceeds {max_bytes} byte limit"));
            }
            Ok((bytes, false)) => {
                let raw = std::str::from_utf8(&bytes)
                    .map_err(|_| format!("{file_name} is not valid UTF-8"))?;
                return serde_json::from_str::<T>(raw)
                    .map(|val| Some((PathBuf::from(&dir), val)))
                    .map_err(|err| format!("invalid {file_name}: {err}"));
            }
            Err(FsError::NotFound(_)) => {}
            Err(err) => return Err(err.to_string()),
        }
    }
    Ok(None)
}

const BUDGETS_FP_VERSION_PREFIX: &str = "v2:";
const BUDGETS_FP_DOMAIN_TAG: &[u8] = b"budgets-fp-v2\0";

fn read_budgets_raw_and_fingerprint(
    fs: &dyn FileSystem,
) -> (Option<Result<Vec<u8>, String>>, Option<String>) {
    use sha2::{Digest as _, Sha256};
    use std::fmt::Write as _;

    let specs = config_dir_specs(fs);
    let mut found_any = false;
    let mut first_result: Option<Result<Vec<u8>, String>> = None;
    let mut hasher = Sha256::new();
    hasher.update(BUDGETS_FP_DOMAIN_TAG);
    for (base, subdirs) in specs {
        let dir = match crate::cache::check_real_parent_dir(fs, &base, &subdirs) {
            Ok(Some(dir)) => dir,
            Ok(None) => {
                hasher.update(b"missing");
                continue;
            }
            Err(err) => {
                found_any = true;
                hasher.update(b"err");
                if first_result.is_none() {
                    first_result = Some(Err(err.to_string()));
                }
                continue;
            }
        };
        let path = join_path(&dir, &[BUDGETS_FILE_NAME]);
        match fs.read_regular_bytes_bounded(&path, MAX_BUDGETS_FILE_BYTES) {
            Ok((bytes, truncated)) => {
                found_any = true;
                hasher.update(if truncated {
                    b"trunc:".as_slice()
                } else {
                    b"ok:".as_slice()
                });
                hasher.update(bytes.len().to_be_bytes());
                hasher.update(&bytes);
                if first_result.is_none() {
                    first_result = Some(if truncated {
                        Err(format!(
                            "{BUDGETS_FILE_NAME} exceeds {MAX_BUDGETS_FILE_BYTES} byte limit"
                        ))
                    } else {
                        Ok(bytes)
                    });
                }
            }
            Err(FsError::NotFound(_)) => {
                hasher.update(b"missing");
            }
            Err(err) => {
                found_any = true;
                hasher.update(b"err");
                if first_result.is_none() {
                    first_result = Some(Err(err.to_string()));
                }
            }
        }
        hasher.update(b";");
    }
    if !found_any {
        return (None, None);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(BUDGETS_FP_VERSION_PREFIX.len() + 64);
    hex.push_str(BUDGETS_FP_VERSION_PREFIX);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    (first_result, Some(hex))
}

/// Loads zero-secret local spend budget rules and computes the matching versioned state
/// fingerprint from the same single bounded regular-file read.
#[must_use]
pub fn load_budgets_with_fingerprint(fs: &dyn FileSystem) -> (BudgetsLoad, Option<String>) {
    let (raw_opt, fp) = read_budgets_raw_and_fingerprint(fs);
    let load = match raw_opt {
        None => BudgetsLoad::Missing,
        Some(Err(err)) => BudgetsLoad::Corrupt(err),
        Some(Ok(bytes)) => std::str::from_utf8(&bytes).map_or_else(
            |_| BudgetsLoad::Corrupt(format!("{BUDGETS_FILE_NAME} is not valid UTF-8")),
            |raw| match serde_json::from_str::<BudgetConfig>(raw) {
                Ok(cfg) => BudgetsLoad::Loaded(cfg),
                Err(err) => BudgetsLoad::Corrupt(format!("invalid {BUDGETS_FILE_NAME}: {err}")),
            },
        ),
    };
    (load, fp)
}

/// Loads zero-secret local spend budget rules using bounded regular-file reads (no symlinks).
#[must_use]
pub fn load_budgets(fs: &dyn FileSystem) -> BudgetsLoad {
    load_budgets_with_fingerprint(fs).0
}

pub(crate) fn config_state_fingerprint(
    fs: &dyn FileSystem,
    file_name: &str,
    max_bytes: usize,
) -> Option<String> {
    use sha2::{Digest as _, Sha256};
    use std::fmt::Write as _;

    let specs = config_dir_specs(fs);
    let mut found_any = false;
    let mut hasher = Sha256::new();
    for (base, subdirs) in specs {
        let dir = match crate::cache::check_real_parent_dir(fs, &base, &subdirs) {
            Ok(Some(dir)) => dir,
            Ok(None) => {
                hasher.update(b"missing");
                continue;
            }
            Err(_) => {
                found_any = true;
                hasher.update(b"err");
                continue;
            }
        };
        let path = join_path(&dir, &[file_name]);
        match fs.read_regular_bytes_bounded(&path, max_bytes) {
            Ok((bytes, truncated)) => {
                found_any = true;
                hasher.update(if truncated {
                    b"trunc:".as_slice()
                } else {
                    b"ok:".as_slice()
                });
                hasher.update(bytes.len().to_be_bytes());
                hasher.update(&bytes);
            }
            Err(FsError::NotFound(_)) => {
                hasher.update(b"missing");
            }
            Err(_) => {
                found_any = true;
                hasher.update(b"err");
            }
        }
        hasher.update(b";");
    }
    if !found_any {
        return None;
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    Some(hex)
}

/// Computes a versioned SHA-256 fingerprint of `budgets.json` candidates, returning `None` when
/// absent so warm caches created without `budgets.json` remain valid.
#[must_use]
pub fn budgets_state_fingerprint(fs: &dyn FileSystem) -> Option<String> {
    read_budgets_raw_and_fingerprint(fs).1
}

pub(crate) fn save_json_to_dir_atomic<T: serde::Serialize>(
    config_root: &Path,
    file_name: &str,
    max_bytes: usize,
    value: &T,
) -> Result<PathBuf, String> {
    let dir = ensure_real_subdirs(config_root, &["pace"])?;
    let target = dir.join(file_name);
    if let Ok(meta) = std::fs::symlink_metadata(&target)
        && !meta.file_type().is_file()
    {
        return Err(format!(
            "refusing to overwrite symlink or non-regular {file_name}"
        ));
    }

    let mut json = serde_json::to_string_pretty(value)
        .map_err(|err| format!("failed to serialize {file_name}: {err}"))?;
    json.push('\n');
    if json.len() > max_bytes {
        return Err(format!(
            "serialized {file_name} exceeds {max_bytes} byte limit"
        ));
    }

    let mut tmp =
        NamedTempFile::new_in(&dir).map_err(|err| format!("failed to create temp file: {err}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = tmp
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    tmp.write_all(json.as_bytes())
        .map_err(|err| format!("failed to write temp {file_name}: {err}"))?;
    tmp.persist(&target)
        .map_err(|err| format!("failed to persist {file_name}: {}", err.error))?;
    Ok(target)
}

/// Atomically writes validated `config` to `<config_root>/pace/budgets.json` rejecting symlinks.
///
/// # Errors
///
/// Returns an error if validation fails, the config directory or target is a symlink, the
/// serialized payload exceeds [`MAX_BUDGETS_FILE_BYTES`], or disk persistence fails.
pub fn save_budgets_to_dir(config_root: &Path, config: &BudgetConfig) -> Result<PathBuf, String> {
    if config.schema_version != BUDGET_CONFIG_SCHEMA_VERSION {
        return Err(format!(
            "unsupported budgets schema_version {}, expected {BUDGET_CONFIG_SCHEMA_VERSION}",
            config.schema_version
        ));
    }
    if config.rules.len() > MAX_BUDGET_RULES {
        return Err(format!(
            "budgets config contains {} rules, max is {MAX_BUDGET_RULES}",
            config.rules.len()
        ));
    }
    save_json_to_dir_atomic(
        config_root,
        BUDGETS_FILE_NAME,
        MAX_BUDGETS_FILE_BYTES,
        config,
    )
}

/// Parses a budget spec such as `"$10/day"`, `"10.50/d"`, `"25/month"`, `"25/mo"`, or `"25/m"`.
///
/// # Errors
///
/// Returns an error if the format is malformed, the amount is zero/negative/non-finite/out of
/// range, or the period token is unrecognized.
pub fn parse_budget_spec(raw: &str) -> Result<(UsdAmount, BudgetPeriod), String> {
    let trimmed = raw.trim();
    let (amount_raw, period_raw) = trimmed
        .split_once('/')
        .ok_or_else(|| "expected `<amount>/<period>` (e.g. `$10/day` or `25/month`)".to_owned())?;
    if period_raw.contains('/') {
        return Err("expected a single `/` in `<amount>/<period>`".to_owned());
    }
    let period = BudgetPeriod::parse_str(period_raw).ok_or_else(|| {
        format!(
            "invalid budget period `{}` (expected day|daily|d or month|monthly|mo|m)",
            period_raw.trim()
        )
    })?;
    let amount_str = amount_raw.trim();
    let unsigned = amount_str.strip_prefix('$').unwrap_or(amount_str);
    let units = parse_tenth_cents_decimal(unsigned)?;
    if units == 0 {
        return Err("budget limit must be greater than zero USD".to_owned());
    }
    let amount = UsdAmount::from_tenth_cents(units).map_err(|err| err.to_string())?;
    Ok((amount, period))
}

fn parse_tenth_cents_decimal(raw: &str) -> Result<u64, String> {
    if raw.is_empty() {
        return Err("missing budget dollar amount".to_owned());
    }
    let (int_part, frac_part) = if let Some((i, f)) = raw.split_once('.') {
        if i.is_empty() || f.is_empty() || f.len() > 4 {
            return Err(format!("invalid USD amount `{raw}`"));
        }
        (i, f)
    } else {
        (raw, "")
    };
    if !int_part.bytes().all(|b| b.is_ascii_digit())
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(format!("invalid USD amount `{raw}`"));
    }
    let whole: u64 = int_part
        .parse()
        .map_err(|_| format!("USD amount `{raw}` is out of range"))?;
    let mut scaled_frac = 0_u64;
    for i in 0..4 {
        let digit = frac_part
            .as_bytes()
            .get(i)
            .map_or(0, |&b| u64::from(b - b'0'));
        scaled_frac = scaled_frac * 10 + digit;
    }
    whole
        .checked_mul(10_000)
        .and_then(|base| base.checked_add(scaled_frac))
        .ok_or_else(|| format!("USD amount `{raw}` is out of range"))
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "2026-12-28: finite non-negative USD clamped to <= 1e9 ($1B = 1e15 microusd < 2^53)"
)]
fn usd_f64_to_microusd(value: f64) -> u128 {
    if !value.is_finite() || value <= 0.0 {
        return 0;
    }
    let micro = value.mul_add(1_000_000.0, 0.5).clamp(0.0, MAX_MICROUSD);
    u128::from(micro as u64)
}

fn microusd_to_usd_amount(micro: u128) -> UsdAmount {
    let tenth_cents = u64::try_from(micro.saturating_add(50) / 100)
        .unwrap_or(UsdAmount::MAX_TENTH_CENTS)
        .min(UsdAmount::MAX_TENTH_CENTS);
    UsdAmount::from_tenth_cents(tenth_cents).unwrap_or(UsdAmount::ZERO)
}

struct SpendTotalsByProvider {
    daily_micro: BTreeMap<ProviderId, u128>,
    monthly_micro: BTreeMap<ProviderId, u128>,
    daily_unpriced: BTreeSet<ProviderId>,
    monthly_unpriced: BTreeSet<ProviderId>,
    partial_providers: BTreeSet<ProviderId>,
    undated_providers: BTreeSet<ProviderId>,
    collected_providers: BTreeSet<ProviderId>,
    retained_only_providers: BTreeSet<ProviderId>,
    anchor_now: u64,
    anchor_tz_offset: i32,
}

fn summarize_spend_for_budgets(
    spend: &pace_core::SpendSnapshot,
    anchor_tz_offset: i32,
) -> SpendTotalsByProvider {
    let today_date = spend.today_date.as_str();
    let month_prefix = today_date.get(..8);
    let mut totals = SpendTotalsByProvider {
        daily_micro: BTreeMap::new(),
        monthly_micro: BTreeMap::new(),
        daily_unpriced: BTreeSet::new(),
        monthly_unpriced: BTreeSet::new(),
        partial_providers: spend.partial_providers.iter().copied().collect(),
        undated_providers: BTreeSet::new(),
        collected_providers: BTreeSet::new(),
        retained_only_providers: BTreeSet::new(),
        anchor_now: spend.captured_at_unix_secs,
        anchor_tz_offset,
    };
    for bucket in &spend.daily {
        let is_today = bucket.date == today_date;
        let is_month = month_prefix.is_some_and(|m| bucket.date.starts_with(m));
        if !is_today && !is_month {
            continue;
        }
        for slice in &bucket.by_provider {
            let micro = usd_f64_to_microusd(slice.cost_usd);
            if is_today {
                *totals.daily_micro.entry(slice.provider_id).or_default() += micro;
                if slice.has_unpriced {
                    totals.daily_unpriced.insert(slice.provider_id);
                }
            }
            if is_month {
                *totals.monthly_micro.entry(slice.provider_id).or_default() += micro;
                if slice.has_unpriced {
                    totals.monthly_unpriced.insert(slice.provider_id);
                }
            }
        }
    }
    totals
}

fn select_budget_targets(
    budgets: &BudgetConfig,
    providers: &[ProviderSnapshot],
) -> BTreeMap<ProviderId, (usize, u8)> {
    // Attach local spend to at most one non-inactive snapshot per provider:
    // priority 2 = exact-scoped rule match, 1 = account_active == Some(true), 0 = first entry.
    let mut targets: BTreeMap<ProviderId, (usize, u8)> = BTreeMap::new();
    for (idx, provider) in providers.iter().enumerate() {
        if !provider.id.capabilities().supports_local_budget {
            continue;
        }
        if provider.account_active == Some(false) {
            continue;
        }
        let acct = provider.account_label.as_ref().map(NonEmptyLabel::as_str);
        let rules = budgets.rules_for_provider(provider.id, acct);
        if rules.is_empty() {
            continue;
        }
        let has_exact_rule = rules.iter().any(|r| r.account_label.is_some());
        let priority = if has_exact_rule {
            2
        } else {
            u8::from(provider.account_active == Some(true))
        };
        let replace = targets
            .get(&provider.id)
            .is_none_or(|&(_, best_prio)| priority > best_prio);
        if replace {
            targets.insert(provider.id, (idx, priority));
        }
    }
    targets
}

const WITHHELD_UNAVAILABLE: u8 = 1 << 0;
const WITHHELD_PARTIAL: u8 = 1 << 1;
const WITHHELD_UNDATED: u8 = 1 << 2;
const WITHHELD_UNPRICED: u8 = 1 << 3;
const WITHHELD_PARTIAL_EXCEEDED: u8 = 1 << 4;
const WITHHELD_UNPRICED_EXCEEDED: u8 = 1 << 5;
const WITHHELD_RETAINED_ONLY: u8 = 1 << 6;
const WITHHELD_RETAINED_ONLY_EXCEEDED: u8 = 1 << 7;

const WITHHELD_MSG_UNAVAILABLE: &str = "Local spend data unavailable; local budget withheld";
const WITHHELD_MSG_UNDATED: &str = "Local spend contains undated records; local budget withheld";
const WITHHELD_MSG_PARTIAL_AND_UNPRICED: &str =
    "Local spend scan is incomplete and includes unpriced model usage";
const WITHHELD_MSG_PARTIAL: &str = "Local spend scan is incomplete; local budget withheld";
const WITHHELD_MSG_UNPRICED: &str =
    "Local spend includes unpriced model usage; local budget withheld";
const WITHHELD_MSG_PARTIAL_EXCEEDED: &str =
    "Local spend scan is incomplete; scanned spend already exceeds local budget";
const WITHHELD_MSG_UNPRICED_EXCEEDED: &str =
    "Local spend includes unpriced model usage; priced spend already exceeds local budget";
const WITHHELD_MSG_RETAINED_ONLY: &str =
    "Only retained local spend history is available; local budget withheld";
const WITHHELD_MSG_RETAINED_ONLY_EXCEEDED: &str =
    "Only retained local spend history is available; retained spend already exceeds local budget";

const fn withheld_reason(flags: u8) -> &'static str {
    if flags & WITHHELD_UNAVAILABLE != 0 {
        return WITHHELD_MSG_UNAVAILABLE;
    }
    if flags & WITHHELD_UNDATED != 0 {
        return WITHHELD_MSG_UNDATED;
    }
    if flags & WITHHELD_RETAINED_ONLY != 0 {
        return WITHHELD_MSG_RETAINED_ONLY;
    }
    match (
        flags & WITHHELD_PARTIAL != 0,
        flags & WITHHELD_UNPRICED != 0,
    ) {
        (true, true) => WITHHELD_MSG_PARTIAL_AND_UNPRICED,
        (true, false) => WITHHELD_MSG_PARTIAL,
        (false, true) => WITHHELD_MSG_UNPRICED,
        (false, false) => {
            if flags & WITHHELD_PARTIAL_EXCEEDED != 0 {
                WITHHELD_MSG_PARTIAL_EXCEEDED
            } else if flags & WITHHELD_RETAINED_ONLY_EXCEEDED != 0 {
                WITHHELD_MSG_RETAINED_ONLY_EXCEEDED
            } else if flags & WITHHELD_UNPRICED_EXCEEDED != 0 {
                WITHHELD_MSG_UNPRICED_EXCEEDED
            } else {
                ""
            }
        }
    }
}

pub(crate) fn is_local_budget_withheld_message(msg: &str) -> bool {
    matches!(
        msg,
        WITHHELD_MSG_UNAVAILABLE
            | WITHHELD_MSG_UNDATED
            | WITHHELD_MSG_PARTIAL_AND_UNPRICED
            | WITHHELD_MSG_PARTIAL
            | WITHHELD_MSG_UNPRICED
            | WITHHELD_MSG_PARTIAL_EXCEEDED
            | WITHHELD_MSG_UNPRICED_EXCEEDED
            | WITHHELD_MSG_RETAINED_ONLY
            | WITHHELD_MSG_RETAINED_ONLY_EXCEEDED
    )
}

/// Returns the expected `<config_dir>/pace/budgets.json` path for diagnostics.
pub(crate) fn budgets_config_path_for_fs(fs: &dyn FileSystem) -> Option<PathBuf> {
    config_dir_specs(fs).into_iter().next().map(|(base, segs)| {
        let mut path = PathBuf::from(base);
        for seg in segs {
            path.push(seg);
        }
        path.push(BUDGETS_FILE_NAME);
        path
    })
}

fn make_budgets_diagnostic_snapshot(
    config_path: Option<&Path>,
    detail: &str,
    now_secs: u64,
) -> ProviderSnapshot {
    let detected = config_path.map(|p| p.to_string_lossy().into_owned());
    let mut snap = make_degraded(
        ProviderId::Custom(CustomProviderId::BUDGETS_CONFIG_ERROR),
        detected,
        detail,
    );
    snap.display_name = static_label("Local budgets");
    snap.short_code = static_label("Budgets");
    snap.last_attempt = Some(RefreshAttempt {
        kind: RefreshAttemptKind::NeedsAttention,
        attempted_at_unix_secs: now_secs,
        detail: NonEmptyLabel::new(detail).ok(),
        retry_after_unix_secs: None,
    });
    snap
}

/// Builds a sanitized `Degraded` snapshot carrying a `budgets.json` configuration error.
#[must_use]
pub(crate) fn make_budgets_config_error_snapshot(
    config_path: Option<&Path>,
    reason: &str,
    now_secs: u64,
) -> ProviderSnapshot {
    let detail = format!(
        "Local budgets.json error: {}",
        sanitize_cli_diagnostic(reason)
    );
    make_budgets_diagnostic_snapshot(config_path, &detail, now_secs)
}

/// Collects currently detected account labels for `provider_id` from local non-secret state
/// (`last-snapshot.json`, `usage.json`, `web-telemetry`, and `auth-index.json`) without spawning
/// external subprocesses.
#[must_use]
pub fn detect_known_accounts_for_provider(
    fs: &dyn FileSystem,
    provider_id: ProviderId,
) -> Vec<String> {
    let mut labels = BTreeSet::new();
    if let Some(cache_root) = fs.cache_dir()
        && let Ok(Some(pace_dir)) = crate::cache::check_real_parent_dir(fs, &cache_root, &["pace"])
    {
        let snap_path = join_path(&pace_dir, &["last-snapshot.json"]);
        if let Ok((bytes, false)) =
            fs.read_regular_bytes_bounded(&snap_path, crate::registry::MAX_SNAPSHOT_FILE_BYTES)
            && let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes)
            && let Some(providers) = val
                .get("providers")
                .or_else(|| val.get("snapshot").and_then(|s| s.get("providers")))
                .and_then(serde_json::Value::as_array)
        {
            for p in providers {
                let matches_id = p
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|id| id == provider_id.wire_id());
                if matches_id
                    && let Some(acct) = p
                        .get("account_label")
                        .and_then(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                {
                    labels.insert(acct.to_owned());
                }
            }
        }
    }
    if let crate::cache::CacheLoad::Loaded(cache) = crate::cache::load_usage_cache(fs) {
        for (raw_key, entry) in cache.providers {
            if ProviderId::from_cli_slug_or_alias(&raw_key) == Some(provider_id) {
                if let Some(acct) = entry
                    .account_label
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    labels.insert(acct.to_owned());
                }
                for acct in entry.accounts {
                    let trimmed = acct.account_label.trim();
                    if !trimmed.is_empty() {
                        labels.insert(trimmed.to_owned());
                    }
                }
            }
        }
    }
    if let crate::web_telemetry::WebTelemetryLoad::Loaded(web) =
        crate::web_telemetry::load_web_telemetry(fs, provider_id)
        && let Some(acct) = web
            .account_label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        labels.insert(acct.to_owned());
    }
    if let crate::secret_store::AuthIndexLoad::Loaded(idx) =
        crate::secret_store::load_auth_index(fs)
    {
        for entry in idx.entries {
            if entry.provider_id == provider_id && !entry.account_label.trim().is_empty() {
                labels.insert(entry.account_label);
            }
        }
    }
    labels.into_iter().collect()
}

fn build_budget_windows(
    provider_id: ProviderId,
    applicable: &[&pace_core::BudgetRule],
    totals: &SpendTotalsByProvider,
) -> (Vec<(QuotaWindow, bool)>, &'static str) {
    let has_collector = totals.collected_providers.contains(&provider_id);
    let is_retained_only = totals.retained_only_providers.contains(&provider_id);
    let is_partial = totals.partial_providers.contains(&provider_id);
    let is_undated = totals.undated_providers.contains(&provider_id);
    let mut flags = 0_u8;
    let mut new_windows: Vec<(QuotaWindow, bool)> = Vec::with_capacity(applicable.len());

    for rule in applicable {
        let spent_micro = match rule.period {
            BudgetPeriod::Daily => totals.daily_micro.get(&provider_id).copied().unwrap_or(0),
            BudgetPeriod::Monthly => totals.monthly_micro.get(&provider_id).copied().unwrap_or(0),
        };
        let spent_usd = microusd_to_usd_amount(spent_micro);
        let already_exceeded = spent_usd.to_tenth_cents() >= rule.limit_usd.to_tenth_cents();
        if is_partial {
            if !already_exceeded {
                flags |= WITHHELD_PARTIAL;
                continue;
            }
            flags |= WITHHELD_PARTIAL_EXCEEDED;
        } else if is_retained_only {
            if !already_exceeded {
                flags |= WITHHELD_RETAINED_ONLY;
                continue;
            }
            flags |= WITHHELD_RETAINED_ONLY_EXCEEDED;
        } else if !has_collector {
            flags |= WITHHELD_UNAVAILABLE;
            continue;
        }
        if is_undated {
            flags |= WITHHELD_UNDATED;
            continue;
        }
        let is_unpriced = match rule.period {
            BudgetPeriod::Daily => totals.daily_unpriced.contains(&provider_id),
            BudgetPeriod::Monthly => totals.monthly_unpriced.contains(&provider_id),
        };
        if is_unpriced {
            if !already_exceeded {
                flags |= WITHHELD_UNPRICED;
                continue;
            }
            flags |= WITHHELD_UNPRICED_EXCEEDED;
        }
        if let Ok(win) = make_budget_quota_window(
            spent_usd,
            rule.limit_usd,
            rule.period,
            None,
            totals.anchor_now,
            totals.anchor_tz_offset,
            Some(totals.anchor_now),
        ) {
            new_windows.push((win, rule.account_label.is_some()));
        }
    }

    (new_windows, withheld_reason(flags))
}

/// Exact local budget windows and withheld/promotion state attached by `budgets.json` during a sweep.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AttachedBudgetRecord {
    pub(crate) windows: Vec<(WindowKind, Option<NonEmptyLabel>)>,
    pub(crate) account_scoped_windows: Vec<(WindowKind, Option<NonEmptyLabel>)>,
    pub(crate) attached_withheld: bool,
    pub(crate) promoted_or_degraded_from_unconfigured: bool,
}

/// Map of `(provider_id, account_label)` to the exact local budget attachments made in a sweep.
pub(crate) type AttachedBudgetsMap = BTreeMap<(ProviderId, Option<String>), AttachedBudgetRecord>;

fn apply_budget_to_provider(
    provider: &mut ProviderSnapshot,
    budgets: &BudgetConfig,
    totals: &SpendTotalsByProvider,
) -> Option<AttachedBudgetRecord> {
    if matches!(provider.state, ProviderState::Degraded { .. })
        || !provider.id.capabilities().supports_local_budget
    {
        return None;
    }
    let acct = provider.account_label.as_ref().map(NonEmptyLabel::as_str);
    let applicable = budgets.rules_for_provider(provider.id, acct);
    if applicable.is_empty() {
        return None;
    }
    let (new_windows, reason) = build_budget_windows(provider.id, &applicable, totals);
    let withheld_attempt = (!reason.is_empty()
        && provider
            .last_attempt
            .as_ref()
            .is_none_or(|a| !a.is_failure()))
    .then(|| RefreshAttempt {
        kind: RefreshAttemptKind::TransientError,
        attempted_at_unix_secs: totals.anchor_now,
        detail: NonEmptyLabel::new(reason).ok(),
        retry_after_unix_secs: None,
    });

    let mut rec = AttachedBudgetRecord::default();
    match &mut provider.state {
        ProviderState::Active { windows, .. } => {
            for (win, is_account_scoped) in new_windows {
                if !windows
                    .iter()
                    .any(|w| w.kind == win.kind && w.pool_label == win.pool_label)
                {
                    rec.windows.push((win.kind, win.pool_label.clone()));
                    if is_account_scoped {
                        rec.account_scoped_windows
                            .push((win.kind, win.pool_label.clone()));
                    }
                    windows.push(win);
                }
            }
            if let Some(att) = withheld_attempt {
                rec.attached_withheld = true;
                provider.last_attempt = Some(att);
            }
        }
        ProviderState::Unconfigured { .. } if new_windows.is_empty() && !reason.is_empty() => {
            provider.source_health = SourceHealth::ParseError;
            provider.state = ProviderState::Degraded {
                reason: NonEmptyLabel::new(reason)
                    .unwrap_or_else(|_| static_label("Local spend unavailable")),
            };
            rec.promoted_or_degraded_from_unconfigured = true;
            if let Some(att) = withheld_attempt {
                rec.attached_withheld = true;
                provider.last_attempt = Some(att);
            }
        }
        ProviderState::Unconfigured { .. } if !new_windows.is_empty() => {
            provider.source_health = SourceHealth::LiveLocal;
            provider.quota_model = Some(QuotaModel::CreditBalance);
            rec.windows = new_windows
                .iter()
                .map(|(w, _)| (w.kind, w.pool_label.clone()))
                .collect();
            rec.account_scoped_windows = new_windows
                .iter()
                .filter(|(_, scoped)| *scoped)
                .map(|(w, _)| (w.kind, w.pool_label.clone()))
                .collect();
            rec.promoted_or_degraded_from_unconfigured = true;
            provider.state = ProviderState::Active {
                plan_label: static_label("Local budget"),
                windows: new_windows.into_iter().map(|(w, _)| w).collect(),
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            };
            if let Some(att) = withheld_attempt {
                rec.attached_withheld = true;
                provider.last_attempt = Some(att);
            }
        }
        ProviderState::Unconfigured { .. } | ProviderState::Degraded { .. } => {}
    }
    (!rec.windows.is_empty() || rec.attached_withheld || rec.promoted_or_degraded_from_unconfigured)
        .then_some(rec)
}

/// Builds an independent `custom:budgets` `Degraded` diagnostic when any account-scoped budget
/// rule matches no detected provider entry.
#[must_use]
pub(crate) fn build_unmatched_account_budgets_snapshot(
    fs: &dyn FileSystem,
    budgets: &BudgetConfig,
    providers: &[ProviderSnapshot],
    now_secs: u64,
) -> Option<ProviderSnapshot> {
    let mut unmatched_by_provider: BTreeMap<ProviderId, BTreeSet<String>> = BTreeMap::new();
    for rule in &budgets.rules {
        if !rule.provider_id.capabilities().supports_local_budget {
            continue;
        }
        let Some(ref label) = rule.account_label else {
            continue;
        };
        let matched = providers.iter().any(|p| {
            p.id == rule.provider_id
                && p.account_label.as_ref().map(NonEmptyLabel::as_str) == Some(label.as_str())
        });
        if !matched {
            unmatched_by_provider
                .entry(rule.provider_id)
                .or_default()
                .insert(label.as_str().to_owned());
        }
    }
    if unmatched_by_provider.is_empty() {
        return None;
    }
    let parts: Vec<String> = unmatched_by_provider
        .into_iter()
        .map(|(provider_id, labels)| {
            let formatted: Vec<String> = labels
                .into_iter()
                .map(|l| format!("'{}'", sanitize_cli_diagnostic(&l)))
                .collect();
            format!("{} ({})", provider_id.cli_slug(), formatted.join(", "))
        })
        .collect();
    let detail = format!(
        "Local budget account rule matched no detected account: {}",
        parts.join("; ")
    );
    let config_path = budgets_config_path_for_fs(fs);
    Some(make_budgets_diagnostic_snapshot(
        config_path.as_deref(),
        &detail,
        now_secs,
    ))
}

fn push_unmatched_account_budget_diagnostic(
    fs: &dyn FileSystem,
    budgets: &BudgetConfig,
    providers: &mut Vec<ProviderSnapshot>,
    now_secs: u64,
) {
    if let Some(diag) = build_unmatched_account_budgets_snapshot(fs, budgets, providers, now_secs) {
        providers.retain(|p| p.id != ProviderId::Custom(CustomProviderId::BUDGETS_CONFIG_ERROR));
        providers.push(diag);
    }
}

/// Attaches configured local spend budget windows using DST-accurate timezone attribution.
pub(crate) fn attach_local_budgets_with_tz(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    tz: &crate::spend::SpendTimeZone,
    persist_cache_root: Option<&Path>,
    budgets: &BudgetConfig,
    providers: &mut Vec<ProviderSnapshot>,
) -> AttachedBudgetsMap {
    let mut attached = AttachedBudgetsMap::new();
    if budgets.rules.is_empty() {
        return attached;
    }
    let targets = select_budget_targets(budgets, providers);
    if targets.is_empty() {
        push_unmatched_account_budget_diagnostic(fs, budgets, providers, clock.now_unix_secs());
        return attached;
    }
    let probe = crate::spend::probe_spend_for_budgets(fs, cmd, clock, tz, 31, persist_cache_root);
    let mut totals = summarize_spend_for_budgets(&probe.snapshot, probe.anchor_tz_offset);
    totals.collected_providers.extend(probe.collected_providers);
    totals
        .retained_only_providers
        .extend(probe.retained_only_providers);
    totals.undated_providers.extend(probe.undated_providers);
    if fs.home_dir().is_some() {
        for id in [
            ProviderId::ClaudePro,
            ProviderId::ChatGptPlus,
            ProviderId::GoogleUltra,
            ProviderId::GrokUltra,
            ProviderId::GitHubCopilot,
        ] {
            totals.collected_providers.insert(id);
        }
    }
    let mut attached_providers: BTreeSet<ProviderId> = BTreeSet::new();
    for (id, (idx, _)) in targets {
        if attached_providers.insert(id)
            && let Some(provider) = providers.get_mut(idx)
            && let Some(rec) = apply_budget_to_provider(provider, budgets, &totals)
        {
            let acct_key = provider
                .account_label
                .as_ref()
                .map(|l| l.as_str().to_owned());
            attached.insert((id, acct_key), rec);
        }
    }
    push_unmatched_account_budget_diagnostic(fs, budgets, providers, totals.anchor_now);
    attached
}

/// Attaches configured local spend budget windows onto matching provider snapshots.
///
/// Fast-paths immediately without scanning session logs when `budgets.rules` is empty.
/// Preserves `Degraded` providers unchanged, never attaches local spend to read-only multi-account
/// siblings (`account_active == Some(false)`), and withholds incomplete or unpriced budget windows.
pub fn attach_local_budgets(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    tz_offset_secs: i32,
    persist_cache_root: Option<&Path>,
    budgets: &BudgetConfig,
    providers: &mut Vec<ProviderSnapshot>,
) {
    let _ = attach_local_budgets_with_tz(
        fs,
        cmd,
        clock,
        &crate::spend::SpendTimeZone::FixedOffset(tz_offset_secs),
        persist_cache_root,
        budgets,
        providers,
    );
}

#[cfg(test)]
mod tests {
    use super::{
        BudgetsLoad, MAX_BUDGETS_FILE_BYTES, attach_local_budgets, budgets_state_fingerprint,
        load_budgets, parse_budget_spec, save_budgets_to_dir,
    };
    use crate::cache::{make_degraded, make_unconfigured, static_label};
    use crate::fs_adapter::{NullCommandRunner, RealFileSystem};
    use pace_core::{
        BudgetConfig, BudgetPeriod, BudgetRule, FileSystem, FsError, NonEmptyLabel, ProviderId,
        ProviderSnapshot, ProviderState, QuotaModel, Ratio, SourceHealth, UsdAmount, VirtualClock,
        WindowDuration, WindowKind, make_quota_window,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::TempDir;

    struct CountingFs {
        inner: RealFileSystem,
        reads: AtomicUsize,
        lists: AtomicUsize,
    }

    impl FileSystem for CountingFs {
        fn home_dir(&self) -> Option<&str> {
            self.inner.home_dir()
        }
        fn cache_dir(&self) -> Option<String> {
            self.inner.cache_dir()
        }
        fn config_dir(&self) -> Option<String> {
            self.inner.config_dir()
        }
        fn data_dir(&self) -> Option<String> {
            self.inner.data_dir()
        }
        fn is_dir(&self, path: &str) -> bool {
            self.inner.is_dir(path)
        }
        fn mtime_unix_secs(&self, path: &str) -> Result<u64, FsError> {
            self.inner.mtime_unix_secs(path)
        }
        fn read_to_string(&self, path: &str) -> Result<String, FsError> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            self.inner.read_to_string(path)
        }
        fn read_head(&self, path: &str, max_bytes: usize) -> Result<String, FsError> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            self.inner.read_head(path, max_bytes)
        }
        fn read_bytes_bounded(
            &self,
            path: &str,
            max_bytes: usize,
        ) -> Result<(Vec<u8>, bool), FsError> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            self.inner.read_bytes_bounded(path, max_bytes)
        }
        fn read_tail(&self, path: &str, max_bytes: usize) -> Result<String, FsError> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            self.inner.read_tail(path, max_bytes)
        }
        fn read_tail_filtered(
            &self,
            path: &str,
            max_scan_bytes: usize,
            needle: &str,
            max_out_bytes: usize,
        ) -> Result<Vec<String>, FsError> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            self.inner
                .read_tail_filtered(path, max_scan_bytes, needle, max_out_bytes)
        }
        fn list_dir(&self, dir_path: &str) -> Result<Vec<String>, FsError> {
            self.lists.fetch_add(1, Ordering::Relaxed);
            self.inner.list_dir(dir_path)
        }
    }

    #[test]
    fn parse_budget_spec_accepts_valid_and_rejects_malformed()
    -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(
            parse_budget_spec("$10/day")?,
            (UsdAmount::new(10.0)?, BudgetPeriod::Daily)
        );
        assert_eq!(
            parse_budget_spec("10.50/d")?,
            (UsdAmount::new(10.5)?, BudgetPeriod::Daily)
        );
        assert_eq!(
            parse_budget_spec("25/month")?,
            (UsdAmount::new(25.0)?, BudgetPeriod::Monthly)
        );
        assert_eq!(
            parse_budget_spec("25/mo")?,
            (UsdAmount::new(25.0)?, BudgetPeriod::Monthly)
        );
        assert_eq!(
            parse_budget_spec("0.25/m")?,
            (UsdAmount::new(0.25)?, BudgetPeriod::Monthly)
        );
        for bad in [
            "0/day",
            "-10/day",
            "$-10/day",
            "NaN/day",
            "inf/month",
            "10.12345/day",
            "10./day",
            "10/week",
            "10/day/extra",
            "/day",
        ] {
            assert!(
                parse_budget_spec(bad).is_err(),
                "expected error for `{bad}`"
            );
        }
        Ok(())
    }

    #[test]
    fn save_load_fingerprint_and_symlink_protection() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let fs = RealFileSystem::with_home(&home);
        let cfg_root = tmp.path().join(".config");

        assert_eq!(load_budgets(&fs), BudgetsLoad::Missing);
        assert_eq!(budgets_state_fingerprint(&fs), None);

        let mut cfg = BudgetConfig::default();
        cfg.upsert(BudgetRule::new(
            ProviderId::ClaudePro,
            None,
            BudgetPeriod::Daily,
            UsdAmount::new(10.0)?,
        )?)?;
        let saved = save_budgets_to_dir(&cfg_root, &cfg)?;
        assert_eq!(load_budgets(&fs), BudgetsLoad::Loaded(cfg.clone()));
        let fp1 = budgets_state_fingerprint(&fs).ok_or("missing fingerprint")?;

        cfg.upsert(BudgetRule::new(
            ProviderId::ClaudePro,
            None,
            BudgetPeriod::Daily,
            UsdAmount::new(20.0)?,
        )?)?;
        save_budgets_to_dir(&cfg_root, &cfg)?;
        let fp2 = budgets_state_fingerprint(&fs).ok_or("missing fingerprint 2")?;
        assert_ne!(fp1, fp2);

        let oversized = vec![b' '; MAX_BUDGETS_FILE_BYTES + 1];
        std::fs::write(&saved, oversized)?;
        assert!(matches!(load_budgets(&fs), BudgetsLoad::Corrupt(_)));

        std::fs::remove_file(&saved)?;
        assert_eq!(budgets_state_fingerprint(&fs), None);

        #[cfg(unix)]
        {
            let target = tmp.path().join("outside.json");
            std::fs::write(&target, "{}")?;
            std::os::unix::fs::symlink(&target, &saved)?;
            assert!(save_budgets_to_dir(&cfg_root, &cfg).is_err());
        }
        Ok(())
    }

    fn sample_budget_fixture()
    -> Result<(BudgetConfig, Vec<ProviderSnapshot>), Box<dyn std::error::Error>> {
        let mut cfg = BudgetConfig::default();
        for (id, acct, period, limit) in [
            (ProviderId::ClaudePro, None, BudgetPeriod::Daily, 10.0),
            (ProviderId::ClaudePro, None, BudgetPeriod::Monthly, 20.0),
            (
                ProviderId::ClaudePro,
                Some("Work"),
                BudgetPeriod::Daily,
                50.0,
            ),
            (ProviderId::GrokUltra, None, BudgetPeriod::Daily, 5.0),
            (ProviderId::OpenCodeGo, None, BudgetPeriod::Daily, 10.0),
        ] {
            let label = acct.map(NonEmptyLabel::new).transpose()?;
            cfg.upsert(BudgetRule::new(id, label, period, UsdAmount::new(limit)?)?)?;
        }
        let sub_win = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::new(0.2)?,
            Some(Ratio::new(0.5)?),
            WindowDuration::ROLLING_5H,
            Some(1_747_310_400),
            None,
            None,
        );
        let active_claude = ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: static_label("Claude"),
            short_code: static_label("Claude"),
            account_label: Some(NonEmptyLabel::new("Personal")?),
            account_active: Some(true),
            source_health: SourceHealth::LiveLocal,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: static_label("Claude Pro"),
                windows: vec![sub_win],
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };
        let mut sibling_claude = active_claude.clone();
        sibling_claude.account_label = Some(NonEmptyLabel::new("Work")?);
        sibling_claude.account_active = Some(false);
        let providers = vec![
            active_claude,
            sibling_claude,
            make_degraded(ProviderId::GrokUltra, None, "cli failed"),
            make_unconfigured(
                ProviderId::OpenCodeGo,
                SourceHealth::Missing,
                None,
                "not installed",
            ),
        ];
        Ok((cfg, providers))
    }

    #[test]
    fn attach_local_budgets_fast_paths_empty_and_respects_states_and_siblings()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let proj = tmp.path().join(".claude").join("projects").join("demo");
        std::fs::create_dir_all(&proj)?;
        // 2025-05-15T12:00:00Z = 1_747_310_400; 1M input tokens on claude-sonnet-4 is $3.00 per day.
        std::fs::write(
            proj.join("sess.jsonl"),
            concat!(
                r#"{"type":"assistant","timestamp":"2025-05-15T11:00:00Z","message":{"id":"m1","model":"claude-sonnet-4","usage":{"input_tokens":1000000,"output_tokens":0}}}"#,
                "\n",
                r#"{"type":"assistant","timestamp":"2025-05-10T11:00:00Z","message":{"id":"m2","model":"claude-sonnet-4","usage":{"input_tokens":1000000,"output_tokens":0}}}"#,
                "\n",
                r#"{"type":"assistant","timestamp":"2025-04-28T11:00:00Z","message":{"id":"m3","model":"claude-sonnet-4","usage":{"input_tokens":1000000,"output_tokens":0}}}"#,
                "\n"
            ),
        )?;

        let counting = CountingFs {
            inner: RealFileSystem::with_home(&home),
            reads: AtomicUsize::new(0),
            lists: AtomicUsize::new(0),
        };
        let cmd = NullCommandRunner;
        let clock = VirtualClock::new(1_747_310_400);

        let mut empty_providers = vec![make_unconfigured(
            ProviderId::ClaudePro,
            SourceHealth::Missing,
            None,
            "not set up",
        )];
        attach_local_budgets(
            &counting,
            &cmd,
            &clock,
            0,
            None,
            &BudgetConfig::default(),
            &mut empty_providers,
        );
        assert_eq!(counting.reads.load(Ordering::Relaxed), 0);
        assert_eq!(counting.lists.load(Ordering::Relaxed), 0);

        let (cfg, mut providers) = sample_budget_fixture()?;
        attach_local_budgets(&counting, &cmd, &clock, 0, None, &cfg, &mut providers);

        // Active primary receives unscoped Daily ($3/$10) and Monthly ($6/$20; April excluded).
        let ProviderState::Active {
            windows: p_wins, ..
        } = &providers[0].state
        else {
            return Err("expected active primary".into());
        };
        assert_eq!(p_wins.len(), 3);
        assert_eq!(p_wins[1].cost_usd, Some(UsdAmount::new(3.0)?));
        assert_eq!(p_wins[1].budget_usd, Some(UsdAmount::new(10.0)?));
        assert_eq!(p_wins[2].cost_usd, Some(UsdAmount::new(6.0)?));
        assert_eq!(p_wins[2].budget_usd, Some(UsdAmount::new(20.0)?));

        // Read-only sibling (account_active == Some(false)) never receives duplicated local spend,
        // even when a rule names its account_label.
        let ProviderState::Active {
            windows: s_wins, ..
        } = &providers[1].state
        else {
            return Err("expected active sibling".into());
        };
        assert_eq!(s_wins.len(), 1);

        assert!(matches!(providers[2].state, ProviderState::Degraded { .. }));
        // Absent `opencode` with no cache must NOT fabricate $0 or promote to LiveLocal.
        assert_eq!(providers[3].source_health, SourceHealth::ParseError);
        assert!(matches!(
            &providers[3].state,
            ProviderState::Degraded { reason } if reason.as_str().contains("unavailable")
        ));
        Ok(())
    }

    struct ZeroOpenCodeCmd;
    impl pace_core::CommandRunner for ZeroOpenCodeCmd {
        fn run(
            &self,
            program: &str,
            _args: &[&str],
            _timeout_ms: u64,
        ) -> Result<pace_core::CommandOutput, pace_core::CommandError> {
            if program == "opencode" {
                return Ok(pace_core::CommandOutput {
                    exit_code: 0,
                    stdout: r#"{"cost":0}"#.to_owned(),
                    stderr: String::new(),
                });
            }
            Err(pace_core::CommandError::NotFound(program.to_owned()))
        }
    }

    #[test]
    fn opencode_zero_spend_promotes_honestly_when_stats_succeeds()
    -> Result<(), Box<dyn std::error::Error>> {
        let clock = VirtualClock::new(1_747_310_400);
        let mut cfg = BudgetConfig::default();
        cfg.upsert(BudgetRule::new(
            ProviderId::OpenCodeGo,
            None,
            BudgetPeriod::Daily,
            UsdAmount::new(10.0)?,
        )?)?;
        let mut providers = vec![make_unconfigured(
            ProviderId::OpenCodeGo,
            SourceHealth::Missing,
            None,
            "not installed",
        )];
        attach_local_budgets(
            &NoHomeFs,
            &ZeroOpenCodeCmd,
            &clock,
            0,
            None,
            &cfg,
            &mut providers,
        );
        assert_eq!(providers[0].source_health, SourceHealth::LiveLocal);
        assert_eq!(providers[0].quota_model, Some(QuotaModel::CreditBalance));
        let ProviderState::Active {
            plan_label,
            windows,
            ..
        } = &providers[0].state
        else {
            return Err("expected promoted OpenCode budget on zero-spend success".into());
        };
        assert_eq!(plan_label.as_str(), "Local budget");
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].cost_usd, Some(UsdAmount::ZERO));
        assert_eq!(windows[0].budget_usd, Some(UsdAmount::new(10.0)?));
        Ok(())
    }

    #[test]
    fn dst_europe_london_keeps_feb_28_utc_late_session_out_of_march_budget()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let proj = tmp.path().join(".claude").join("projects").join("demo");
        std::fs::create_dir_all(&proj)?;
        std::fs::write(
            proj.join("sess.jsonl"),
            concat!(
                r#"{"type":"assistant","timestamp":"2026-02-28T23:30:00Z","message":{"id":"m1","model":"claude-sonnet-4","usage":{"input_tokens":1000000,"output_tokens":0}}}"#,
                "\n",
                r#"{"type":"assistant","timestamp":"2026-03-10T12:00:00Z","message":{"id":"m2","model":"claude-sonnet-4","usage":{"input_tokens":1000000,"output_tokens":0}}}"#,
                "\n"
            ),
        )?;
        let fs = RealFileSystem::with_home(&home);
        let cmd = NullCommandRunner;
        // 2026-03-29T12:00:00Z = 1_774_785_600 (Europe/London is in BST +01:00; Feb 28 was GMT +00:00).
        let now =
            u64::try_from(pace_core::ymd_to_days_since_epoch("2026-03-29").ok_or("bad date")?)?
                * 86_400
                + 12 * 3_600;
        let clock = VirtualClock::new(now);
        let london = jiff::tz::TimeZone::get("Europe/London")?;
        let mut cfg = BudgetConfig::default();
        cfg.upsert(BudgetRule::new(
            ProviderId::ClaudePro,
            None,
            BudgetPeriod::Monthly,
            UsdAmount::new(20.0)?,
        )?)?;
        let mut providers = vec![make_unconfigured(
            ProviderId::ClaudePro,
            SourceHealth::Missing,
            None,
            "not set up",
        )];
        super::attach_local_budgets_with_tz(
            &fs,
            &cmd,
            &clock,
            &crate::spend::SpendTimeZone::Named(london),
            None,
            &cfg,
            &mut providers,
        );
        let ProviderState::Active { windows, .. } = &providers[0].state else {
            return Err("expected active claude".into());
        };
        assert_eq!(windows[0].cost_usd, Some(UsdAmount::new(3.0)?));
        Ok(())
    }

    #[test]
    fn ticking_clock_across_midnight_uses_single_anchor_from_spend_snapshot()
    -> Result<(), Box<dyn std::error::Error>> {
        struct TickingClock {
            first: u64,
            after: u64,
            calls: AtomicUsize,
        }
        impl pace_core::Clock for TickingClock {
            fn now_unix_secs(&self) -> u64 {
                if self.calls.fetch_add(1, Ordering::Relaxed) == 0 {
                    self.first
                } else {
                    self.after
                }
            }
        }

        let tmp = TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let proj = tmp.path().join(".claude").join("projects").join("demo");
        std::fs::create_dir_all(&proj)?;
        std::fs::write(
            proj.join("sess.jsonl"),
            r#"{"type":"assistant","timestamp":"2026-05-14T23:00:00Z","message":{"id":"m1","model":"claude-sonnet-4","usage":{"input_tokens":1000000,"output_tokens":0}}}"#,
        )?;
        let may14_end =
            u64::try_from(pace_core::ymd_to_days_since_epoch("2026-05-14").ok_or("bad date")?)?
                * 86_400
                + 86_399;
        let may15_start = may14_end + 2;
        let clock = TickingClock {
            first: may14_end,
            after: may15_start,
            calls: AtomicUsize::new(0),
        };
        let fs = RealFileSystem::with_home(&home);
        let cmd = NullCommandRunner;
        let mut cfg = BudgetConfig::default();
        cfg.upsert(BudgetRule::new(
            ProviderId::ClaudePro,
            None,
            BudgetPeriod::Daily,
            UsdAmount::new(10.0)?,
        )?)?;
        let mut providers = vec![make_unconfigured(
            ProviderId::ClaudePro,
            SourceHealth::Missing,
            None,
            "not set up",
        )];
        attach_local_budgets(&fs, &cmd, &clock, 0, None, &cfg, &mut providers);
        assert_eq!(clock.calls.load(Ordering::Relaxed), 1);
        let ProviderState::Active { windows, .. } = &providers[0].state else {
            return Err("expected active claude".into());
        };
        assert_eq!(windows[0].cost_usd, Some(UsdAmount::new(3.0)?));
        assert_eq!(windows[0].observed_at_unix_secs, Some(may14_end));
        assert_eq!(windows[0].resets_at_unix_secs, Some(may14_end + 1));
        Ok(())
    }

    struct FailingOpencodeRunner;
    impl pace_core::CommandRunner for FailingOpencodeRunner {
        fn run(
            &self,
            program: &str,
            _args: &[&str],
            _timeout_ms: u64,
        ) -> Result<pace_core::CommandOutput, pace_core::CommandError> {
            if program == "opencode" {
                return Err(pace_core::CommandError::ExecutionFailed {
                    program: program.to_owned(),
                    reason: "boom".to_owned(),
                });
            }
            Err(pace_core::CommandError::NotFound(program.to_owned()))
        }
    }

    #[test]
    fn withholds_unpriced_and_partial_spend_honestly() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let proj = tmp.path().join(".claude").join("projects").join("demo");
        std::fs::create_dir_all(&proj)?;
        std::fs::write(
            proj.join("sess.jsonl"),
            r#"{"type":"assistant","timestamp":"2025-05-15T11:00:00Z","message":{"id":"m1","model":"custom-unpriced-model","usage":{"input_tokens":100000,"output_tokens":0}}}"#,
        )?;
        let fs = RealFileSystem::with_home(&home);
        let cmd = FailingOpencodeRunner;
        let clock = VirtualClock::new(1_747_310_400);

        let mut cfg = BudgetConfig::default();
        cfg.upsert(BudgetRule::new(
            ProviderId::ClaudePro,
            None,
            BudgetPeriod::Daily,
            UsdAmount::new(10.0)?,
        )?)?;
        cfg.upsert(BudgetRule::new(
            ProviderId::OpenCodeGo,
            None,
            BudgetPeriod::Daily,
            UsdAmount::new(10.0)?,
        )?)?;

        let sub_win = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::new(0.2)?,
            Some(Ratio::new(0.5)?),
            WindowDuration::ROLLING_5H,
            Some(1_747_310_400),
            None,
            None,
        );
        let mut providers = vec![
            make_unconfigured(
                ProviderId::ClaudePro,
                SourceHealth::Missing,
                None,
                "not set up",
            ),
            ProviderSnapshot {
                id: ProviderId::OpenCodeGo,
                display_name: static_label("OpenCode"),
                short_code: static_label("OpenCode"),
                account_label: None,
                account_active: None,
                source_health: SourceHealth::LiveLocal,
                detected_path: None,
                state: ProviderState::Active {
                    plan_label: static_label("OpenCode"),
                    windows: vec![sub_win],
                    sparkline: Vec::new(),
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            },
        ];
        attach_local_budgets(&fs, &cmd, &clock, 0, None, &cfg, &mut providers);

        // Unconfigured Claude with only unpriced spend -> Degraded (never fabricated $0).
        assert_eq!(providers[0].source_health, SourceHealth::ParseError);
        let ProviderState::Degraded { reason } = &providers[0].state else {
            return Err("expected degraded claude for unpriced spend".into());
        };
        assert!(reason.as_str().contains("unpriced"), "got: {reason}");

        // Active OpenCode with partial scan -> keeps subscription window, omits budget, records last_attempt.
        let ProviderState::Active { windows, .. } = &providers[1].state else {
            return Err("expected active opencode".into());
        };
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].kind, WindowKind::Rolling5h);
        let attempt = providers[1]
            .last_attempt
            .as_ref()
            .ok_or("expected last_attempt for partial spend")?;
        assert_eq!(attempt.kind, pace_core::RefreshAttemptKind::TransientError);
        assert!(
            attempt
                .detail
                .as_ref()
                .is_some_and(|d| d.as_str().contains("incomplete"))
        );
        Ok(())
    }

    struct NoHomeFs;
    impl FileSystem for NoHomeFs {
        fn home_dir(&self) -> Option<&str> {
            None
        }
        fn cache_dir(&self) -> Option<String> {
            None
        }
        fn config_dir(&self) -> Option<String> {
            None
        }
        fn data_dir(&self) -> Option<String> {
            None
        }
        fn is_dir(&self, _path: &str) -> bool {
            false
        }
        fn mtime_unix_secs(&self, path: &str) -> Result<u64, pace_core::FsError> {
            Err(pace_core::FsError::NotFound(path.to_owned()))
        }
        fn read_to_string(&self, path: &str) -> Result<String, pace_core::FsError> {
            Err(pace_core::FsError::NotFound(path.to_owned()))
        }
        fn read_head(&self, path: &str, _max_bytes: usize) -> Result<String, pace_core::FsError> {
            Err(pace_core::FsError::NotFound(path.to_owned()))
        }
        fn read_bytes_bounded(
            &self,
            path: &str,
            _max_bytes: usize,
        ) -> Result<(Vec<u8>, bool), pace_core::FsError> {
            Err(pace_core::FsError::NotFound(path.to_owned()))
        }
        fn read_tail(&self, path: &str, _max_bytes: usize) -> Result<String, pace_core::FsError> {
            Err(pace_core::FsError::NotFound(path.to_owned()))
        }
        fn read_tail_filtered(
            &self,
            path: &str,
            _max_scan_bytes: usize,
            _needle: &str,
            _max_out_bytes: usize,
        ) -> Result<Vec<String>, pace_core::FsError> {
            Err(pace_core::FsError::NotFound(path.to_owned()))
        }
        fn list_dir(&self, path: &str) -> Result<Vec<String>, pace_core::FsError> {
            Err(pace_core::FsError::NotFound(path.to_owned()))
        }
    }

    #[test]
    fn unavailable_spend_collector_and_unsupported_providers_never_fabricate_zero()
    -> Result<(), Box<dyn std::error::Error>> {
        let clock = VirtualClock::new(1_747_310_400);
        let custom = ProviderId::Custom(pace_core::CustomProviderId::new("my-api")?);
        let mut cfg = BudgetConfig::default();
        for id in [ProviderId::ClaudePro, ProviderId::OpenRouter, custom] {
            cfg.upsert(BudgetRule::new(
                id,
                None,
                BudgetPeriod::Daily,
                UsdAmount::new(10.0)?,
            )?)?;
        }
        let mut providers = vec![
            make_unconfigured(ProviderId::ClaudePro, SourceHealth::Missing, None, "miss"),
            make_unconfigured(ProviderId::OpenRouter, SourceHealth::Missing, None, "miss"),
            make_unconfigured(custom, SourceHealth::Missing, None, "miss"),
        ];
        attach_local_budgets(
            &NoHomeFs,
            &NullCommandRunner,
            &clock,
            0,
            None,
            &cfg,
            &mut providers,
        );
        assert_eq!(providers[0].source_health, SourceHealth::ParseError);
        assert!(matches!(
            &providers[0].state,
            ProviderState::Degraded { reason } if reason.as_str().contains("unavailable")
        ));
        assert!(matches!(
            providers[1].state,
            ProviderState::Unconfigured { .. }
        ));
        assert!(matches!(
            providers[2].state,
            ProviderState::Unconfigured { .. }
        ));
        Ok(())
    }

    fn tier_a_budget_cfg_and_providers()
    -> Result<(BudgetConfig, Vec<ProviderSnapshot>), Box<dyn std::error::Error>> {
        let mut cfg = BudgetConfig::default();
        for id in [ProviderId::Kimi, ProviderId::Aider, ProviderId::Cursor] {
            cfg.upsert(BudgetRule::new(
                id,
                None,
                BudgetPeriod::Monthly,
                UsdAmount::new(20.0)?,
            )?)?;
        }
        let providers = vec![
            make_unconfigured(ProviderId::Kimi, SourceHealth::DetectedNoApi, None, "kimi"),
            make_unconfigured(
                ProviderId::Aider,
                SourceHealth::DetectedNoApi,
                None,
                "aider",
            ),
            make_unconfigured(
                ProviderId::Cursor,
                SourceHealth::DetectedNoApi,
                None,
                "cursor",
            ),
        ];
        Ok((cfg, providers))
    }

    #[test]
    fn tier_a_local_budgets_promote_honestly_and_withhold_missing_or_undated()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let home = tmp.path();
        std::fs::create_dir_all(home.join(".kimi/sessions/h1/s1"))?;
        std::fs::write(
            home.join(".kimi/sessions/h1/s1/wire.jsonl"),
            r#"{"type":"StatusUpdate","timestamp":1747310000,"message_id":"k1","model":"moonshot-v1-32k","token_usage":{"input_other":1000000,"output":1000000}}"#,
        )?;
        std::fs::create_dir_all(home.join(".aider"))?;
        std::fs::write(
            home.join(".aider/analytics.jsonl"),
            r#"{"event":"message_send","time":1747310000,"properties":{"main_model":"deepseek-v3","prompt_tokens":1000,"completion_tokens":500,"cost":2.5}}"#,
        )?;
        std::fs::create_dir_all(home.join(".cursor"))?;

        let clock = VirtualClock::new(1_747_310_400);
        let fs = RealFileSystem::with_home(home.to_string_lossy().into_owned());
        let (cfg, mut with_home) = tier_a_budget_cfg_and_providers()?;
        attach_local_budgets(
            &fs,
            &NullCommandRunner,
            &clock,
            0,
            None,
            &cfg,
            &mut with_home,
        );
        for (prov, expected_usd) in [(&with_home[0], 4.0), (&with_home[1], 2.5)] {
            assert_eq!(prov.source_health, SourceHealth::LiveLocal);
            assert_eq!(prov.quota_model, Some(QuotaModel::CreditBalance));
            let ProviderState::Active { windows, .. } = &prov.state else {
                return Err(format!("expected active budget for {:?}", prov.id).into());
            };
            assert_eq!(windows[0].cost_usd, Some(UsdAmount::new(expected_usd)?));
            assert_eq!(windows[0].budget_usd, Some(UsdAmount::new(20.0)?));
        }
        assert!(matches!(
            &with_home[2].state,
            ProviderState::Degraded { reason } if reason.as_str().contains("unavailable")
        ));

        let (_, mut without_home) = tier_a_budget_cfg_and_providers()?;
        attach_local_budgets(
            &NoHomeFs,
            &NullCommandRunner,
            &clock,
            0,
            None,
            &cfg,
            &mut without_home,
        );
        for prov in &without_home {
            assert_eq!(prov.source_health, SourceHealth::ParseError);
            assert!(matches!(
                &prov.state,
                ProviderState::Degraded { reason } if reason.as_str().contains("unavailable")
            ));
        }
        Ok(())
    }

    #[test]
    fn tier_a_local_budgets_handle_empty_undated_missing_and_unreadable_sources()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let home = tmp.path();
        std::fs::create_dir_all(home.join(".cache/pace"))?;
        std::fs::create_dir_all(home.join(".aider"))?;
        let clock = VirtualClock::new(1_747_310_400);
        let fs = RealFileSystem::with_home(home.to_string_lossy().into_owned());
        let (cfg, mut with_empty) = tier_a_budget_cfg_and_providers()?;

        std::fs::write(home.join(".cache/pace/cursor-usage.jsonl"), "")?;
        attach_local_budgets(
            &fs,
            &NullCommandRunner,
            &clock,
            0,
            None,
            &cfg,
            &mut with_empty,
        );
        let ProviderState::Active { windows, .. } = &with_empty[2].state else {
            return Err("expected active cursor for empty readable export".into());
        };
        assert_eq!(windows[0].cost_usd, Some(UsdAmount::ZERO));
        assert!(matches!(
            &with_empty[1].state,
            ProviderState::Degraded { reason } if reason.as_str().contains("unavailable")
        ));

        std::fs::write(
            home.join(".cache/pace/cursor-usage.jsonl"),
            r#"{"model":"gpt-4o","input_tokens":1000,"output_tokens":100}"#,
        )?;
        let (_, mut with_undated) = tier_a_budget_cfg_and_providers()?;
        attach_local_budgets(
            &fs,
            &NullCommandRunner,
            &clock,
            0,
            None,
            &cfg,
            &mut with_undated,
        );
        assert!(matches!(
            &with_undated[2].state,
            ProviderState::Degraded { reason } if reason.as_str().contains("undated")
        ));

        std::fs::write(home.join(".aider/analytics.jsonl"), "")?;
        let (_, mut aider_empty) = tier_a_budget_cfg_and_providers()?;
        attach_local_budgets(
            &fs,
            &NullCommandRunner,
            &clock,
            0,
            None,
            &cfg,
            &mut aider_empty,
        );
        let ProviderState::Active { windows, .. } = &aider_empty[1].state else {
            return Err("expected active aider for empty readable analytics.jsonl".into());
        };
        assert_eq!(windows[0].cost_usd, Some(UsdAmount::ZERO));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let p = home.join(".aider/analytics.jsonl");
            let cache_dir = home.join(".cache");
            // Seed a warm cache entry first, then `chmod 000` (unchanged mtime/size).
            let (_, mut warm) = tier_a_budget_cfg_and_providers()?;
            attach_local_budgets(
                &fs,
                &NullCommandRunner,
                &clock,
                0,
                Some(&cache_dir),
                &cfg,
                &mut warm,
            );
            assert_eq!(warm[1].source_health, SourceHealth::LiveLocal);
            let orig = std::fs::metadata(&p)?.permissions();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o000))?;
            let can_read = std::fs::File::open(&p).is_ok();
            let (_, mut aider_unreadable) = tier_a_budget_cfg_and_providers()?;
            attach_local_budgets(
                &fs,
                &NullCommandRunner,
                &clock,
                0,
                Some(&cache_dir),
                &cfg,
                &mut aider_unreadable,
            );
            if !can_read {
                assert_ne!(aider_unreadable[1].source_health, SourceHealth::LiveLocal);
                assert!(matches!(
                    &aider_unreadable[1].state,
                    ProviderState::Degraded { reason } if reason.as_str().contains("incomplete")
                ));
            }
            let _ = std::fs::set_permissions(&p, orig);
        }
        Ok(())
    }

    struct SplitConfigFs {
        inner: RealFileSystem,
        xdg_config: Option<String>,
    }

    impl FileSystem for SplitConfigFs {
        fn home_dir(&self) -> Option<&str> {
            self.inner.home_dir()
        }
        fn cache_dir(&self) -> Option<String> {
            self.inner.cache_dir()
        }
        fn config_dir(&self) -> Option<String> {
            self.xdg_config.clone()
        }
        fn data_dir(&self) -> Option<String> {
            self.inner.data_dir()
        }
        fn is_dir(&self, path: &str) -> bool {
            self.inner.is_dir(path)
        }
        fn mtime_unix_secs(&self, path: &str) -> Result<u64, pace_core::FsError> {
            self.inner.mtime_unix_secs(path)
        }
        fn read_to_string(&self, path: &str) -> Result<String, pace_core::FsError> {
            self.inner.read_to_string(path)
        }
        fn read_head(&self, path: &str, max_bytes: usize) -> Result<String, pace_core::FsError> {
            self.inner.read_head(path, max_bytes)
        }
        fn read_bytes_bounded(
            &self,
            path: &str,
            max_bytes: usize,
        ) -> Result<(Vec<u8>, bool), pace_core::FsError> {
            self.inner.read_bytes_bounded(path, max_bytes)
        }
        fn read_tail(&self, path: &str, max_bytes: usize) -> Result<String, pace_core::FsError> {
            self.inner.read_tail(path, max_bytes)
        }
        fn read_tail_filtered(
            &self,
            path: &str,
            max_scan_bytes: usize,
            needle: &str,
            max_out_bytes: usize,
        ) -> Result<Vec<String>, pace_core::FsError> {
            self.inner
                .read_tail_filtered(path, max_scan_bytes, needle, max_out_bytes)
        }
        fn list_dir(&self, path: &str) -> Result<Vec<String>, pace_core::FsError> {
            self.inner.list_dir(path)
        }
    }

    #[test]
    fn explicit_config_dir_does_not_fall_back_and_none_uses_home_dot_config()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let empty_xdg = tmp.path().join("empty-xdg");
        std::fs::create_dir_all(&empty_xdg)?;
        let mut cfg = BudgetConfig::default();
        cfg.upsert(BudgetRule::new(
            ProviderId::ClaudePro,
            None,
            BudgetPeriod::Daily,
            UsdAmount::new(12.0)?,
        )?)?;
        save_budgets_to_dir(&tmp.path().join(".config"), &cfg)?;

        let explicit_xdg_fs = SplitConfigFs {
            inner: RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned()),
            xdg_config: Some(empty_xdg.to_string_lossy().into_owned()),
        };
        assert_eq!(load_budgets(&explicit_xdg_fs), BudgetsLoad::Missing);

        let no_config_dir_fs = SplitConfigFs {
            inner: RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned()),
            xdg_config: None,
        };
        assert_eq!(load_budgets(&no_config_dir_fs), BudgetsLoad::Loaded(cfg));
        Ok(())
    }

    #[test]
    fn exceeded_budget_still_trips_with_unpriced_model_and_bedrock_ids_are_priced()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let proj = tmp.path().join(".claude/projects/demo");
        std::fs::create_dir_all(&proj)?;
        // 1M input on Bedrock us.anthropic.claude-sonnet-4-5 ($3) + 1 unpriced custom model.
        std::fs::write(
            proj.join("sess.jsonl"),
            concat!(
                r#"{"type":"assistant","timestamp":"2025-05-15T11:00:00Z","message":{"id":"m1","model":"us.anthropic.claude-sonnet-4-5-20250929-v1:0","usage":{"input_tokens":1000000,"output_tokens":0}}}"#,
                "\n",
                r#"{"type":"assistant","timestamp":"2025-05-15T11:05:00Z","message":{"id":"m2","model":"custom-unpriced-sidecar","usage":{"input_tokens":500,"output_tokens":100}}}"#,
                "\n"
            ),
        )?;
        let fs = RealFileSystem::with_home(&home);
        let clock = VirtualClock::new(1_747_310_400);
        let mut cfg = BudgetConfig::default();
        cfg.upsert(BudgetRule::new(
            ProviderId::ClaudePro,
            None,
            BudgetPeriod::Daily,
            UsdAmount::new(1.0)?,
        )?)?;
        let mut providers = vec![make_unconfigured(
            ProviderId::ClaudePro,
            SourceHealth::Missing,
            None,
            "not set up",
        )];
        attach_local_budgets(
            &fs,
            &NullCommandRunner,
            &clock,
            0,
            None,
            &cfg,
            &mut providers,
        );
        let ProviderState::Active { windows, .. } = &providers[0].state else {
            return Err("expected exceeded budget window despite unpriced sibling model".into());
        };
        assert_eq!(windows.len(), 1);
        assert!(matches!(windows[0].pace, pace_core::PaceStatus::Exhausted));
        assert_eq!(windows[0].cost_usd, Some(UsdAmount::new(3.0)?));
        assert!(providers[0].last_attempt.is_some());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_claude_dir_enforces_exceeded_budget_and_broken_symlink_withholds()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::symlink;
        let clock = VirtualClock::new(1_747_310_400);
        let mut cfg = BudgetConfig::default();
        cfg.upsert(BudgetRule::new(
            ProviderId::ClaudePro,
            None,
            BudgetPeriod::Daily,
            UsdAmount::new(1.0)?,
        )?)?;

        let ext = TempDir::new()?;
        let ext_proj = ext.path().join("claude/projects/demo");
        std::fs::create_dir_all(&ext_proj)?;
        std::fs::write(
            ext_proj.join("sess.jsonl"),
            r#"{"type":"assistant","timestamp":"2025-05-15T11:00:00Z","message":{"id":"m1","model":"claude-sonnet-4-6","usage":{"input_tokens":5000000,"output_tokens":0}}}"#,
        )?;
        let home = TempDir::new()?;
        symlink(ext.path().join("claude"), home.path().join(".claude"))?;
        let fs = RealFileSystem::with_home(home.path().to_string_lossy().into_owned());
        let mut providers = vec![make_unconfigured(
            ProviderId::ClaudePro,
            SourceHealth::DetectedNoApi,
            None,
            "detected",
        )];
        attach_local_budgets(
            &fs,
            &NullCommandRunner,
            &clock,
            0,
            None,
            &cfg,
            &mut providers,
        );
        let ProviderState::Active { windows, .. } = &providers[0].state else {
            return Err("expected exceeded budget from symlinked ~/.claude".into());
        };
        assert!(matches!(windows[0].pace, pace_core::PaceStatus::Exhausted));
        assert_eq!(windows[0].cost_usd, Some(UsdAmount::new(15.0)?));

        // Broken symlink must degrade/withhold instead of fabricating 0%.
        let broken_home = TempDir::new()?;
        symlink(
            broken_home.path().join("does-not-exist"),
            broken_home.path().join(".claude"),
        )?;
        let broken_fs =
            RealFileSystem::with_home(broken_home.path().to_string_lossy().into_owned());
        let mut broken_providers = vec![make_unconfigured(
            ProviderId::ClaudePro,
            SourceHealth::Missing,
            None,
            "missing",
        )];
        attach_local_budgets(
            &broken_fs,
            &NullCommandRunner,
            &clock,
            0,
            None,
            &cfg,
            &mut broken_providers,
        );
        assert!(matches!(
            broken_providers[0].state,
            ProviderState::Degraded { .. }
        ));
        Ok(())
    }

    #[test]
    fn unmatched_account_budget_emits_independent_diagnostic_preserving_provider_errors()
    -> Result<(), Box<dyn std::error::Error>> {
        use pace_core::{CustomProviderId, RefreshAttempt, RefreshAttemptKind};
        let clock = VirtualClock::new(1_747_310_400);
        let mut cfg = BudgetConfig::default();
        cfg.upsert(BudgetRule::new(
            ProviderId::ClaudePro,
            Some(NonEmptyLabel::new("Wrok")?),
            BudgetPeriod::Daily,
            UsdAmount::new(1.0)?,
        )?)?;
        let sub_win = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::new(0.2)?,
            Some(Ratio::new(0.5)?),
            WindowDuration::ROLLING_5H,
            Some(1_747_310_400),
            None,
            None,
        );
        let auth_fail = RefreshAttempt {
            kind: RefreshAttemptKind::AuthExpired,
            attempted_at_unix_secs: 1_747_310_300,
            detail: Some(static_label("OAuth token expired")),
            retry_after_unix_secs: None,
        };
        let mut active_with_auth_err = vec![ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: static_label("Claude"),
            short_code: static_label("Claude"),
            account_label: None,
            account_active: None,
            source_health: SourceHealth::SnapshotCache,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: static_label("Claude"),
                windows: vec![sub_win],
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: Some(auth_fail.clone()),
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        }];
        attach_local_budgets(
            &NoHomeFs,
            &NullCommandRunner,
            &clock,
            0,
            None,
            &cfg,
            &mut active_with_auth_err,
        );
        assert_eq!(active_with_auth_err[0].last_attempt, Some(auth_fail));
        let diag = active_with_auth_err
            .iter()
            .find(|p| p.id == ProviderId::Custom(CustomProviderId::BUDGETS_CONFIG_ERROR))
            .ok_or("expected independent custom:budgets diagnostic alongside auth error")?;
        assert!(matches!(
            &diag.state,
            ProviderState::Degraded { reason } if reason.as_str().contains("Wrok")
        ));

        let mut degraded = vec![make_degraded(
            ProviderId::ClaudePro,
            None,
            "Invalid claude cache",
        )];
        attach_local_budgets(
            &NoHomeFs,
            &NullCommandRunner,
            &clock,
            0,
            None,
            &cfg,
            &mut degraded,
        );
        assert!(matches!(
            &degraded[0].state,
            ProviderState::Degraded { reason } if reason.as_str() == "Invalid claude cache"
        ));
        assert!(degraded.iter().any(|p| {
            p.id == ProviderId::Custom(CustomProviderId::BUDGETS_CONFIG_ERROR)
                && matches!(
                    &p.state,
                    ProviderState::Degraded { reason } if reason.as_str().contains("Wrok")
                )
        }));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn detect_known_accounts_rejects_symlinked_cache_parent()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::symlink;

        let ext = TempDir::new()?;
        let ext_pace = ext.path().join("pace");
        let ext_tel = ext_pace.join("web-telemetry");
        std::fs::create_dir_all(&ext_tel)?;
        std::fs::write(
            ext_pace.join("last-snapshot.json"),
            r#"{"snapshot":{"providers":[{"id":"claude_pro","account_label":"Work"}]}}"#,
        )?;
        let ext_claude_tel = ext_tel.join("claude-pro.json");
        std::fs::write(
            &ext_claude_tel,
            r#"{"schema_version":1,"provider":"claude_pro","source":"webview","plan_label":"Claude Web","account_label":"ExternalWeb","captured_at_unix_secs":1765000000,"windows":[{"kind":"rolling_5h","used_ratio":0.1,"elapsed_ratio":0.5,"window_secs":18000}]}"#,
        )?;

        // 1. Symlinked `.cache` ancestor blocks both snapshot and web-telemetry discovery.
        let home1 = TempDir::new()?;
        symlink(ext.path(), home1.path().join(".cache"))?;
        let fs1 = RealFileSystem::with_home(home1.path().to_string_lossy().into_owned());
        assert_eq!(
            super::detect_known_accounts_for_provider(&fs1, ProviderId::ClaudePro),
            Vec::<String>::new()
        );

        // 2. Symlinked `web-telemetry` dir blocks web account discovery.
        let home2 = TempDir::new()?;
        let pace2 = home2.path().join(".cache/pace");
        std::fs::create_dir_all(&pace2)?;
        symlink(&ext_tel, pace2.join("web-telemetry"))?;
        let fs2 = RealFileSystem::with_home(home2.path().to_string_lossy().into_owned());
        assert_eq!(
            super::detect_known_accounts_for_provider(&fs2, ProviderId::ClaudePro),
            Vec::<String>::new()
        );

        // 3. Symlinked leaf `claude-pro.json` blocks web account discovery.
        let home3 = TempDir::new()?;
        let tel3 = home3.path().join(".cache/pace/web-telemetry");
        std::fs::create_dir_all(&tel3)?;
        symlink(&ext_claude_tel, tel3.join("claude-pro.json"))?;
        let fs3 = RealFileSystem::with_home(home3.path().to_string_lossy().into_owned());
        assert_eq!(
            super::detect_known_accounts_for_provider(&fs3, ProviderId::ClaudePro),
            Vec::<String>::new()
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn pruned_last_kimi_log_still_enforces_exceeded_budget_and_withholds_unexceeded()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::symlink;

        let now = 1_747_310_400_u64;
        let clock = VirtualClock::new(now);
        let ext = TempDir::new()?;
        let ext_kimi = ext.path().join("kimi/sessions/proj/s1");
        std::fs::create_dir_all(&ext_kimi)?;
        let wire = ext_kimi.join("wire.jsonl");
        std::fs::write(
            &wire,
            format!(
                r#"{{"timestamp":{},"type":"StatusUpdate","message_id":"k1","model":"kimi-k2","token_usage":{{"input_other":2000000,"output":1000000,"input_cache_read":0,"input_cache_creation":0}}}}"#,
                now - 60
            ),
        )?;
        let home = TempDir::new()?;
        let cache_dir = home.path().join(".cache");
        symlink(ext.path().join("kimi"), home.path().join(".kimi"))?;
        let fs = RealFileSystem::with_home(home.path().to_string_lossy().into_owned());

        let mut low_cap = BudgetConfig::default();
        low_cap.upsert(BudgetRule::new(
            ProviderId::Kimi,
            None,
            BudgetPeriod::Daily,
            UsdAmount::new(1.0)?,
        )?)?;
        let mut live_provs = vec![make_unconfigured(
            ProviderId::Kimi,
            SourceHealth::DetectedNoApi,
            None,
            "kimi",
        )];
        attach_local_budgets(
            &fs,
            &NullCommandRunner,
            &clock,
            0,
            Some(&cache_dir),
            &low_cap,
            &mut live_provs,
        );
        assert!(matches!(
            &live_provs[0].state,
            ProviderState::Active { windows, .. }
                if windows.len() == 1 && matches!(windows[0].pace, pace_core::PaceStatus::Exhausted)
        ));

        // Prune the last wire.jsonl: exceeded budget must remain enforced with coverage warning.
        std::fs::remove_file(&wire)?;
        let mut pruned_exceeded = vec![make_unconfigured(
            ProviderId::Kimi,
            SourceHealth::DetectedNoApi,
            None,
            "kimi",
        )];
        attach_local_budgets(
            &fs,
            &NullCommandRunner,
            &clock,
            0,
            Some(&cache_dir),
            &low_cap,
            &mut pruned_exceeded,
        );
        let ProviderState::Active { windows, .. } = &pruned_exceeded[0].state else {
            return Err("expected exceeded Kimi budget to remain enforced after pruning".into());
        };
        assert_eq!(windows.len(), 1);
        assert!(matches!(windows[0].pace, pace_core::PaceStatus::Exhausted));
        assert!(pruned_exceeded[0].last_attempt.as_ref().is_some_and(|a| {
            a.detail
                .as_ref()
                .is_some_and(|d| d.as_str().contains("retained"))
        }));

        // Higher cap than retained spend must be withheld honestly (not fabricated OnPace).
        let mut high_cap = BudgetConfig::default();
        high_cap.upsert(BudgetRule::new(
            ProviderId::Kimi,
            None,
            BudgetPeriod::Daily,
            UsdAmount::new(100.0)?,
        )?)?;
        let mut pruned_under = vec![make_unconfigured(
            ProviderId::Kimi,
            SourceHealth::DetectedNoApi,
            None,
            "kimi",
        )];
        attach_local_budgets(
            &fs,
            &NullCommandRunner,
            &clock,
            0,
            Some(&cache_dir),
            &high_cap,
            &mut pruned_under,
        );
        assert!(matches!(
            &pruned_under[0].state,
            ProviderState::Degraded { reason } if reason.as_str().contains("retained")
        ));
        Ok(())
    }
}
