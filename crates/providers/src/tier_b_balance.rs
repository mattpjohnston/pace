#![allow(
    clippy::redundant_pub_crate,
    reason = "2026-12-29: workspace denies unreachable_pub while this module stays crate-private"
)]
//! Shared non-secret HTTP fetch, locked per-slot caching, host-level `curl_missing` backoff,
//! slot-aware invalidation, and atomic auth-index secret resolution for opt-in Tier B balance
//! adapters (`OpenRouter`, `Moonshot/Kimi`, `DeepSeek`).

use crate::budgets::{config_pace_dir_for_fs, ensure_real_subdirs, with_dir_lock};
use crate::cache::{
    check_real_parent_dir, join_path, make_attempt_failure, make_degraded, make_unconfigured,
    probe_local_only_with_cache, static_label,
};
use crate::http_curl::{
    ApiBackoffState, CurlHttpError, DEFAULT_CURL_MAX_BYTES, curl_get_json_with_headers,
    hash_cred_generation,
};
use crate::secret_store::{
    AUTH_INDEX_FILE_NAME, ApiRegion, AuthIndex, AuthIndexEntry, AuthIndexLoad,
    DEFAULT_ACCOUNT_LABEL, MAX_AUTH_INDEX_ENTRIES, load_auth_index_from_dir,
    provider_balance_cache_files, with_auth_index_lock,
};
use pace_core::{
    CreditBalanceEntry, FileSystem, NonEmptyLabel, ProviderId, ProviderSnapshot, ProviderState,
    QuotaModel, Ratio, RefreshAttempt, RefreshAttemptKind, SecretStoreError, SourceHealth,
    WindowDuration, WindowKind, pacing::make_quota_window,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

pub(super) const TIER_B_CURL_TIMEOUT_MS: u64 = 6_000;
pub(super) const TIER_B_FRESH_TTL_SECS: u64 = 300;
pub(super) const TIER_B_GRACE_TTL_SECS: u64 = 1_800;
pub(super) const TIER_B_AUTH_BACKOFF_SECS: u64 = 300;
pub(super) const TIER_B_RATE_LIMIT_BACKOFF_SECS: u64 = 600;
pub(super) const TIER_B_TRANSIENT_BACKOFF_SECS: u64 = 120;
pub(super) const TIER_B_CURL_MISSING_BACKOFF_SECS: u64 = 1_800;
const TIER_B_CACHE_RETENTION_SECS: u64 = 86_400;
const TIER_B_FUTURE_SKEW_SECS: u64 = 300;
const MAX_TIER_B_CACHE_BYTES: usize = 64 * 1024;
const TIER_B_CACHE_SCHEMA_VERSION: u32 = 1;
const TIER_B_CACHE_LOCK_FILE: &str = "tier-b-cache.lock";
const HOST_CURL_MISSING_BACKOFF_FILE: &str = "curl-missing-backoff.json";

const BACKOFF_REASON_UNAUTHORIZED: &str = "unauthorized";
const BACKOFF_REASON_RATE_LIMITED: &str = "rate_limited";
const BACKOFF_REASON_CURL_MISSING: &str = "curl_missing";
const BACKOFF_REASON_TRANSIENT: &str = "network_error";

/// Non-secret cached balance payload for a single Tier B account slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct CachedBalanceSlot<T> {
    pub(super) fetched_at_unix_secs: u64,
    pub(super) cred_fingerprint: String,
    pub(super) payload: T,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BalanceCacheFile<T> {
    schema_version: u32,
    slots: BTreeMap<String, CachedBalanceSlot<T>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BackoffMapFile {
    schema_version: u32,
    #[serde(default)]
    slots: BTreeMap<String, ApiBackoffState>,
}

/// Sanitized fetch error returned by Tier B HTTPS balance probes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum TierBFetchError {
    /// Upstream rejected the API key (HTTP 401 or 403). Never serves cached data.
    Unauthorized(u16),
    /// Upstream rate-limited requests (HTTP 429).
    RateLimited,
    /// `curl` executable was not found on `$PATH`.
    CurlNotFound,
    /// Network, timeout, unexpected HTTP status, or invalid JSON payload.
    Transient(String),
}

/// Shared per-slot cache, backoff, fetch, and grace-retention request descriptor.
pub(super) struct TierBSlotRequest<'a> {
    pub(super) provider: ProviderId,
    pub(super) cred_tag: &'a str,
    pub(super) entry: &'a AuthIndexEntry,
    pub(super) detected_path: Option<String>,
}

struct ResolvedSlotAuth {
    entry: AuthIndexEntry,
    secret: String,
    disk_config_dir: Option<PathBuf>,
}

/// Strict single-directory cache resolution: `fs.cache_dir()` is authoritative whenever present;
/// fall back to `<home>/.cache/pace` only when `fs.cache_dir()` returns `None`.
fn tier_b_cache_dir_spec(fs: &dyn FileSystem) -> Option<(String, Vec<&'static str>)> {
    fs.cache_dir().map_or_else(
        || {
            fs.home_dir()
                .map(|home| (home.to_owned(), vec![".cache", "pace"]))
        },
        |cache| Some((cache, vec!["pace"])),
    )
}

fn load_map_from_pace_dir<M: DeserializeOwned>(pace_dir: &Path, filename: &str) -> Option<M> {
    let file = crate::fs_adapter::open_regular_file_nofollow(&pace_dir.join(filename)).ok()?;
    let mut bytes = Vec::new();
    let cap = u64::try_from(MAX_TIER_B_CACHE_BYTES).unwrap_or(65_536);
    std::io::Read::read_to_end(
        &mut std::io::Read::take(file, cap.saturating_add(1)),
        &mut bytes,
    )
    .ok()?;
    if bytes.len() > MAX_TIER_B_CACHE_BYTES {
        return None;
    }
    let raw = std::str::from_utf8(&bytes).ok()?;
    serde_json::from_str::<M>(raw).ok()
}

fn load_map_from_fs<M: DeserializeOwned>(fs: &dyn FileSystem, filename: &str) -> Option<M> {
    let (base, subdirs) = tier_b_cache_dir_spec(fs)?;
    let dir = check_real_parent_dir(fs, &base, &subdirs).ok()??;
    let path = join_path(&dir, &[filename]);
    let Ok((bytes, false)) = fs.read_regular_bytes_bounded(&path, MAX_TIER_B_CACHE_BYTES) else {
        return None;
    };
    let raw = std::str::from_utf8(&bytes).ok()?;
    serde_json::from_str::<M>(raw).ok()
}

fn write_json_bounded_nofollow<T: Serialize>(
    pace_dir: &Path,
    filename: &str,
    value: &T,
) -> Result<bool, String> {
    let target = pace_dir.join(filename);
    if let Ok(meta) = fs::symlink_metadata(&target)
        && !meta.file_type().is_file()
    {
        return Err(format!("{filename} is not a regular file"));
    }
    let encoded = serde_json::to_string(value)
        .map_err(|err| format!("failed to encode {filename}: {err}"))?;
    if encoded.len() > MAX_TIER_B_CACHE_BYTES {
        return Ok(false);
    }
    let mut tmp = NamedTempFile::new_in(pace_dir)
        .map_err(|err| format!("failed to create temp file for {filename}: {err}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = tmp
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600));
    }
    tmp.write_all(encoded.as_bytes())
        .and_then(|()| tmp.flush())
        .map_err(|err| format!("failed to write {filename}: {err}"))?;
    tmp.persist(&target)
        .map_err(|err| format!("failed to persist {filename}: {err}"))?;
    Ok(true)
}

fn with_cache_lock<T, F>(cache_root: &Path, op: F) -> Result<T, String>
where
    F: FnOnce(&Path) -> Result<T, String>,
{
    let pace_dir = ensure_real_subdirs(cache_root, &["pace"])?;
    with_dir_lock(&pace_dir, TIER_B_CACHE_LOCK_FILE, || op(&pace_dir))
}

/// Returns the strict XDG path to `auth-index.json` when it exists as a regular file under a real
/// non-symlink parent directory.
#[must_use]
pub(super) fn auth_index_detected_path(fs: &dyn FileSystem) -> Option<String> {
    let pace_dir = config_pace_dir_for_fs(fs)?;
    let path = pace_dir
        .join(AUTH_INDEX_FILE_NAME)
        .to_string_lossy()
        .into_owned();
    fs.file_mtime_nanos(&path).ok().map(|_| path)
}

/// Returns configured `auth-index.json` slots for `provider` capped at [`MAX_AUTH_INDEX_ENTRIES`].
#[must_use]
pub(super) fn slots_for_provider(index: &AuthIndex, provider: ProviderId) -> Vec<&AuthIndexEntry> {
    index
        .entries
        .iter()
        .filter(|e| e.provider_id == provider)
        .take(MAX_AUTH_INDEX_ENTRIES)
        .collect()
}

/// Parses an optional JSON number ensuring it is finite and non-negative.
pub(super) fn validate_opt_non_negative(
    value: Option<f64>,
    err_msg: &str,
) -> Result<Option<f64>, TierBFetchError> {
    match value {
        None => Ok(None),
        Some(v) if v.is_finite() && v >= 0.0 => Ok(Some(v)),
        Some(_) => Err(TierBFetchError::Transient(err_msg.to_owned())),
    }
}

/// Attaches slot identity (`account_label`, `detected_path`, and `QuotaModel::CreditBalance`).
#[must_use]
pub(super) fn attach_slot_identity(
    mut snap: ProviderSnapshot,
    account_label: &str,
    detected_path: Option<String>,
) -> ProviderSnapshot {
    snap.account_label = NonEmptyLabel::new(account_label).ok();
    snap.detected_path = detected_path;
    snap.quota_model = Some(QuotaModel::CreditBalance);
    snap
}

/// Formats the `pace auth set <slug>` remediation command preserving account and Kimi CN region.
#[must_use]
pub(super) fn auth_set_cmd(provider: ProviderId, entry: &AuthIndexEntry) -> String {
    let mut cmd = format!("pace auth set {}", provider.cli_slug());
    if entry.account_label != DEFAULT_ACCOUNT_LABEL {
        cmd.push_str(" --account ");
        cmd.push_str(&entry.account_label);
    }
    if provider == ProviderId::Kimi && entry.region == Some(ApiRegion::Cn) {
        cmd.push_str(" --region cn");
    }
    cmd
}

/// Builds a `ProviderSnapshot` representing an unconfigured optional Tier B provider fallback.
#[must_use]
pub(super) fn probe_missing_tier_b(
    ctx: &crate::registry::ProviderProbeContext<'_>,
    provider: ProviderId,
    missing_hint: &str,
) -> crate::registry::ProviderProbeOutcome {
    crate::registry::ProviderProbeOutcome::new(probe_local_only_with_cache(
        provider,
        None,
        missing_hint,
        ctx.clock,
        ctx.cache,
    ))
}

/// Builds an exhausted `Active` snapshot using [`WindowKind::Balance`] (never a fabricated `30d`
/// cadence, elapsed ratio, or reset ETA).
#[must_use]
pub(super) fn build_exhausted_balance_snapshot(
    provider: ProviderId,
    plan_label: &str,
    pool_label: &str,
    fetched_at: u64,
    source_health: SourceHealth,
    last_attempt: Option<RefreshAttempt>,
    credit_balances: Vec<CreditBalanceEntry>,
) -> ProviderSnapshot {
    let window = make_quota_window(
        WindowKind::Balance,
        Some(static_label(pool_label)),
        Ratio::ONE,
        None,
        WindowDuration::MONTHLY_30D,
        Some(fetched_at),
        None,
        None,
    );
    ProviderSnapshot {
        id: provider,
        display_name: static_label(provider.display_name()),
        short_code: static_label(provider.short_code()),
        account_label: None,
        account_active: None,
        source_health,
        detected_path: None,
        state: ProviderState::Active {
            plan_label: static_label(plan_label),
            windows: vec![window],
            sparkline: Vec::new(),
            allowance_history: Vec::new(),
            top_attribution: None,
        },
        last_attempt,
        reset_tokens: None,
        quota_model: Some(QuotaModel::CreditBalance),
        credit_balances,
    }
}

/// Builds a connected `Active` snapshot for uncapped credit balances or verified API keys without
/// inventing a percentage denominator or reset cadence.
#[must_use]
pub(super) fn build_active_balance_snapshot(
    provider: ProviderId,
    plan_label: &str,
    credit_balances: Vec<CreditBalanceEntry>,
    source_health: SourceHealth,
    last_attempt: Option<RefreshAttempt>,
    detected_path: Option<String>,
) -> ProviderSnapshot {
    ProviderSnapshot {
        id: provider,
        display_name: static_label(provider.display_name()),
        short_code: static_label(provider.short_code()),
        account_label: None,
        account_active: None,
        source_health,
        detected_path,
        state: ProviderState::Active {
            plan_label: static_label(plan_label),
            windows: Vec::new(),
            sparkline: Vec::new(),
            allowance_history: Vec::new(),
            top_attribution: None,
        },
        last_attempt,
        reset_tokens: None,
        quota_model: Some(QuotaModel::CreditBalance),
        credit_balances,
    }
}

/// Builds a `ProviderProbeOutcome` from one or more probed Tier B account snapshots.
#[must_use]
pub(super) fn outcome_from_slots(
    provider: ProviderId,
    snapshots: Vec<ProviderSnapshot>,
) -> crate::registry::ProviderProbeOutcome {
    let mut iter = snapshots.into_iter();
    let Some(first) = iter.next() else {
        return crate::registry::ProviderProbeOutcome::new(make_unconfigured(
            provider,
            SourceHealth::Missing,
            None,
            "No API key configured.",
        ));
    };
    let rest: Vec<ProviderSnapshot> = iter.collect();
    crate::registry::ProviderProbeOutcome::new(first).with_extra_snapshots(rest)
}

const fn max_ttl_for_backoff_reason(reason: &str) -> Option<u64> {
    if eq_bytes(reason.as_bytes(), BACKOFF_REASON_UNAUTHORIZED.as_bytes()) {
        Some(TIER_B_AUTH_BACKOFF_SECS)
    } else if eq_bytes(reason.as_bytes(), BACKOFF_REASON_RATE_LIMITED.as_bytes()) {
        Some(TIER_B_RATE_LIMIT_BACKOFF_SECS)
    } else if eq_bytes(reason.as_bytes(), BACKOFF_REASON_CURL_MISSING.as_bytes()) {
        Some(TIER_B_CURL_MISSING_BACKOFF_SECS)
    } else if eq_bytes(reason.as_bytes(), BACKOFF_REASON_TRANSIENT.as_bytes()) {
        Some(TIER_B_TRANSIENT_BACKOFF_SECS)
    } else {
        None
    }
}

const fn eq_bytes(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

fn is_valid_active_backoff(state: &ApiBackoffState, now_secs: u64) -> bool {
    let Some(max_ttl) = max_ttl_for_backoff_reason(&state.reason) else {
        return false;
    };
    if state.written_at_unix > now_secs.saturating_add(TIER_B_FUTURE_SKEW_SECS) {
        return false;
    }
    if state.retry_after_unix <= now_secs {
        return false;
    }
    state.retry_after_unix
        <= now_secs.saturating_add(max_ttl.saturating_add(TIER_B_FUTURE_SKEW_SECS))
}

fn load_cached_slot<T: DeserializeOwned>(
    fs: &dyn FileSystem,
    balance_file: &str,
    slot_key: &str,
    cred_fp: &str,
    now_secs: u64,
    max_age_secs: u64,
) -> Option<CachedBalanceSlot<T>> {
    let file: BalanceCacheFile<T> = load_map_from_fs(fs, balance_file)?;
    if file.schema_version != TIER_B_CACHE_SCHEMA_VERSION {
        return None;
    }
    let slot = file.slots.get(slot_key)?;
    if slot.cred_fingerprint != cred_fp {
        return None;
    }
    if slot.fetched_at_unix_secs > now_secs.saturating_add(TIER_B_FUTURE_SKEW_SECS) {
        return None;
    }
    if now_secs.saturating_sub(slot.fetched_at_unix_secs) > max_age_secs {
        return None;
    }
    file.slots
        .into_iter()
        .find(|(k, _)| k == slot_key)
        .map(|(_, v)| v)
}

fn trim_and_write_balance_map<T: Serialize>(
    pace_dir: &Path,
    balance_file: &str,
    map: &mut BalanceCacheFile<T>,
    protected_key: Option<&str>,
) {
    while map.slots.len() > MAX_AUTH_INDEX_ENTRIES {
        let Some(oldest_key) = map
            .slots
            .iter()
            .filter(|(k, _)| Some(k.as_str()) != protected_key)
            .min_by_key(|(_, v)| v.fetched_at_unix_secs)
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        map.slots.remove(&oldest_key);
    }
    loop {
        if let Ok(len) = serde_json::to_string(map).map(|s| s.len())
            && len <= MAX_TIER_B_CACHE_BYTES
        {
            let _ = write_json_bounded_nofollow(pace_dir, balance_file, map);
            return;
        }
        let Some(evict_key) = map
            .slots
            .iter()
            .filter(|(k, _)| Some(k.as_str()) != protected_key)
            .min_by_key(|(_, v)| v.fetched_at_unix_secs)
            .map(|(k, _)| k.clone())
        else {
            return;
        };
        map.slots.remove(&evict_key);
    }
}

fn save_cached_slot<T: Serialize + DeserializeOwned>(
    cache_root: &Path,
    balance_file: &str,
    slot_key: &str,
    entry: CachedBalanceSlot<T>,
    now_secs: u64,
) {
    let _ = with_cache_lock(cache_root, |pace_dir| {
        let mut map = load_map_from_pace_dir::<BalanceCacheFile<T>>(pace_dir, balance_file)
            .filter(|m| m.schema_version == TIER_B_CACHE_SCHEMA_VERSION)
            .unwrap_or(BalanceCacheFile {
                schema_version: TIER_B_CACHE_SCHEMA_VERSION,
                slots: BTreeMap::new(),
            });
        let max_future = now_secs.saturating_add(TIER_B_FUTURE_SKEW_SECS);
        map.slots.retain(|_, v| {
            v.fetched_at_unix_secs <= max_future
                && now_secs.saturating_sub(v.fetched_at_unix_secs) <= TIER_B_CACHE_RETENTION_SECS
        });
        map.slots.insert(slot_key.to_owned(), entry);
        trim_and_write_balance_map(pace_dir, balance_file, &mut map, Some(slot_key));
        Ok(())
    });
}

fn remove_cached_slot_if_fp(cache_root: &Path, balance_file: &str, slot_key: &str, cred_fp: &str) {
    let _ = with_cache_lock(cache_root, |pace_dir| {
        let Some(mut map) =
            load_map_from_pace_dir::<BalanceCacheFile<serde_json::Value>>(pace_dir, balance_file)
                .filter(|m| m.schema_version == TIER_B_CACHE_SCHEMA_VERSION)
        else {
            return Ok(());
        };
        let matches_fp = map
            .slots
            .get(slot_key)
            .is_some_and(|v| v.cred_fingerprint == cred_fp);
        if !matches_fp {
            return Ok(());
        }
        map.slots.remove(slot_key);
        if map.slots.is_empty() {
            let _ = fs::remove_file(pace_dir.join(balance_file));
        } else {
            trim_and_write_balance_map(pace_dir, balance_file, &mut map, None);
        }
        Ok(())
    });
}

fn load_host_curl_missing_backoff(fs: &dyn FileSystem, now_secs: u64) -> Option<ApiBackoffState> {
    let state: ApiBackoffState = load_map_from_fs(fs, HOST_CURL_MISSING_BACKOFF_FILE)?;
    if state.reason != BACKOFF_REASON_CURL_MISSING {
        return None;
    }
    is_valid_active_backoff(&state, now_secs).then_some(state)
}

fn save_host_curl_missing_backoff(cache_root: &Path, state: &ApiBackoffState) {
    let _ = with_cache_lock(cache_root, |pace_dir| {
        let _ = write_json_bounded_nofollow(pace_dir, HOST_CURL_MISSING_BACKOFF_FILE, state);
        Ok(())
    });
}

fn load_slot_backoff(
    fs: &dyn FileSystem,
    backoff_file: &str,
    slot_key: &str,
    cred_fp: &str,
    now_secs: u64,
) -> Option<ApiBackoffState> {
    let file: BackoffMapFile = load_map_from_fs(fs, backoff_file)?;
    if file.schema_version != TIER_B_CACHE_SCHEMA_VERSION {
        return None;
    }
    let state = file.slots.get(slot_key)?;
    if !is_valid_active_backoff(state, now_secs) {
        return None;
    }
    if state.reason == BACKOFF_REASON_CURL_MISSING {
        return Some(state.clone());
    }
    if state.cred_fingerprint.as_deref() != Some(cred_fp) {
        return None;
    }
    Some(state.clone())
}

fn trim_and_write_backoff_map(
    pace_dir: &Path,
    backoff_file: &str,
    map: &mut BackoffMapFile,
    protected_key: Option<&str>,
) {
    while map.slots.len() > MAX_AUTH_INDEX_ENTRIES {
        let Some(soonest_key) = map
            .slots
            .iter()
            .filter(|(k, _)| Some(k.as_str()) != protected_key)
            .min_by_key(|(_, v)| v.retry_after_unix)
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        map.slots.remove(&soonest_key);
    }
    loop {
        if let Ok(len) = serde_json::to_string(map).map(|s| s.len())
            && len <= MAX_TIER_B_CACHE_BYTES
        {
            let _ = write_json_bounded_nofollow(pace_dir, backoff_file, map);
            return;
        }
        let Some(evict_key) = map
            .slots
            .iter()
            .filter(|(k, _)| Some(k.as_str()) != protected_key)
            .min_by_key(|(_, v)| v.retry_after_unix)
            .map(|(k, _)| k.clone())
        else {
            return;
        };
        map.slots.remove(&evict_key);
    }
}

fn save_slot_backoff(
    cache_root: &Path,
    backoff_file: &str,
    slot_key: &str,
    state: ApiBackoffState,
    now_secs: u64,
) {
    let _ = with_cache_lock(cache_root, |pace_dir| {
        let mut map = load_map_from_pace_dir::<BackoffMapFile>(pace_dir, backoff_file)
            .filter(|m| m.schema_version == TIER_B_CACHE_SCHEMA_VERSION)
            .unwrap_or(BackoffMapFile {
                schema_version: TIER_B_CACHE_SCHEMA_VERSION,
                slots: BTreeMap::new(),
            });
        map.slots
            .retain(|_, v| is_valid_active_backoff(v, now_secs));
        map.slots.insert(slot_key.to_owned(), state);
        trim_and_write_backoff_map(pace_dir, backoff_file, &mut map, Some(slot_key));
        Ok(())
    });
}

fn clear_slot_backoff(
    cache_root: &Path,
    backoff_file: &str,
    slot_key: &str,
    cred_fp: &str,
    fetch_started_at: u64,
    now_secs: u64,
) {
    let _ = with_cache_lock(cache_root, |pace_dir| {
        let Some(mut map) = load_map_from_pace_dir::<BackoffMapFile>(pace_dir, backoff_file)
            .filter(|m| m.schema_version == TIER_B_CACHE_SCHEMA_VERSION)
        else {
            return Ok(());
        };
        let should_remove = map.slots.get(slot_key).is_some_and(|st| {
            st.retry_after_unix <= now_secs
                || (st.reason != BACKOFF_REASON_CURL_MISSING
                    && (st.cred_fingerprint.as_deref() != Some(cred_fp)
                        || st.written_at_unix < fetch_started_at))
        });
        if !should_remove {
            return Ok(());
        }
        map.slots.remove(slot_key);
        map.slots
            .retain(|_, v| is_valid_active_backoff(v, now_secs));
        if map.slots.is_empty() {
            let _ = fs::remove_file(pace_dir.join(backoff_file));
        } else {
            trim_and_write_backoff_map(pace_dir, backoff_file, &mut map, None);
        }
        Ok(())
    });
}

fn slot_matches_account(key: &str, account_label: &str) -> bool {
    key == account_label
        || key
            .strip_prefix(account_label)
            .is_some_and(|rest| rest.starts_with(':'))
}

fn remove_file_ignoring_missing(
    path: &Path,
    name: &'static str,
    removed: &mut Vec<&'static str>,
    failed: &mut Vec<String>,
) {
    match fs::remove_file(path) {
        Ok(()) => removed.push(name),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => failed.push(format!("{name}: {err}")),
    }
}

fn invalidate_map_account(
    pace_dir: &Path,
    filename: &'static str,
    account_label: &str,
    removed: &mut Vec<&'static str>,
    failed: &mut Vec<String>,
    is_backoff: bool,
) {
    let path = pace_dir.join(filename);
    if !path.exists() {
        return;
    }
    if is_backoff {
        let Some(mut map) = load_map_from_pace_dir::<BackoffMapFile>(pace_dir, filename)
            .filter(|m| m.schema_version == TIER_B_CACHE_SCHEMA_VERSION)
        else {
            remove_file_ignoring_missing(&path, filename, removed, failed);
            return;
        };
        let before = map.slots.len();
        map.slots.retain(|k, v| {
            !slot_matches_account(k, account_label) || v.reason == BACKOFF_REASON_CURL_MISSING
        });
        if map.slots.is_empty() {
            remove_file_ignoring_missing(&path, filename, removed, failed);
        } else if map.slots.len() != before {
            match write_json_bounded_nofollow(pace_dir, filename, &map) {
                Ok(true) => removed.push(filename),
                Ok(false) => remove_file_ignoring_missing(&path, filename, removed, failed),
                Err(err) => failed.push(format!("{filename}: {err}")),
            }
        }
        return;
    }
    let Some(mut map) =
        load_map_from_pace_dir::<BalanceCacheFile<serde_json::Value>>(pace_dir, filename)
            .filter(|m| m.schema_version == TIER_B_CACHE_SCHEMA_VERSION)
    else {
        remove_file_ignoring_missing(&path, filename, removed, failed);
        return;
    };
    let before = map.slots.len();
    map.slots
        .retain(|k, _| !slot_matches_account(k, account_label));
    if map.slots.is_empty() {
        remove_file_ignoring_missing(&path, filename, removed, failed);
    } else if map.slots.len() != before {
        match write_json_bounded_nofollow(pace_dir, filename, &map) {
            Ok(true) => removed.push(filename),
            Ok(false) => remove_file_ignoring_missing(&path, filename, removed, failed),
            Err(err) => failed.push(format!("{filename}: {err}")),
        }
    }
}

/// Invalidates `last-snapshot.json` and only the specified account's Tier B cache entries.
///
/// Acquires `tier-b-cache.lock`, preserving sibling accounts and host-level
/// `curl-missing-backoff.json`.
#[must_use]
pub fn invalidate_tier_b_slot_caches(
    cache_pace_dir: &Path,
    provider: ProviderId,
    account_label: &str,
) -> (Vec<&'static str>, Vec<String>) {
    let mut removed = Vec::new();
    let mut failed = Vec::new();
    remove_file_ignoring_missing(
        &cache_pace_dir.join("last-snapshot.json"),
        "last-snapshot.json",
        &mut removed,
        &mut failed,
    );
    let Some([balance_file, backoff_file]) = provider_balance_cache_files(provider) else {
        return (removed, failed);
    };
    let lock_res = with_dir_lock(cache_pace_dir, TIER_B_CACHE_LOCK_FILE, || {
        invalidate_map_account(
            cache_pace_dir,
            balance_file,
            account_label,
            &mut removed,
            &mut failed,
            false,
        );
        invalidate_map_account(
            cache_pace_dir,
            backoff_file,
            account_label,
            &mut removed,
            &mut failed,
            true,
        );
        Ok(())
    });
    if let Err(err) = lock_res {
        // Fallback best-effort removal still refuses to touch host-level curl_missing backoff.
        failed.push(format!("{TIER_B_CACHE_LOCK_FILE}: {err}"));
    }
    (removed, failed)
}

/// Executes an allowlisted HTTPS GET using `Authorization: Bearer <secret>` piped over curl stdin.
pub(super) fn fetch_bearer_json(
    cmd: &dyn pace_core::CommandRunner,
    url: &str,
    secret: &str,
) -> Result<(u16, String), TierBFetchError> {
    let auth_header = format!("Bearer {secret}");
    let headers = [
        ("Authorization", auth_header.as_str()),
        ("Accept", "application/json"),
    ];
    curl_get_json_with_headers(
        cmd,
        url,
        &headers,
        TIER_B_CURL_TIMEOUT_MS,
        DEFAULT_CURL_MAX_BYTES,
    )
    .map_err(|err| match err {
        CurlHttpError::CurlNotFound => TierBFetchError::CurlNotFound,
        CurlHttpError::InvalidUrl | CurlHttpError::InvalidHeader => {
            TierBFetchError::Transient("request validation failed".to_owned())
        }
        CurlHttpError::NetworkError => TierBFetchError::Transient("network error".to_owned()),
        CurlHttpError::InvalidOutput => {
            TierBFetchError::Transient("invalid HTTP response".to_owned())
        }
    })
}

fn secret_error_snapshot(
    ctx: &crate::registry::ProviderProbeContext<'_>,
    provider: ProviderId,
    entry: &AuthIndexEntry,
    detected_path: Option<String>,
    err: Option<&SecretStoreError>,
) -> Box<ProviderSnapshot> {
    let (kind, reason) = match err {
        None => {
            let cmd = auth_set_cmd(provider, entry);
            (
                RefreshAttemptKind::AuthExpired,
                format!(
                    "{} API key missing from OS secret store; run `{cmd}`",
                    provider.display_name()
                ),
            )
        }
        Some(SecretStoreError::PermissionDenied(_)) => (
            RefreshAttemptKind::KeychainDenied,
            format!(
                "{} API key access denied by OS secret store",
                provider.display_name()
            ),
        ),
        Some(_) => (
            RefreshAttemptKind::TransientError,
            format!(
                "{} API key unavailable in OS secret store",
                provider.display_name()
            ),
        ),
    };
    let snap = make_degraded(provider, detected_path.clone(), &reason).with_last_attempt(Some(
        make_attempt_failure(kind, ctx.clock.now_unix_secs(), &reason),
    ));
    Box::new(attach_slot_identity(
        snap,
        &entry.account_label,
        detected_path,
    ))
}

fn resolve_slot_and_secret(
    ctx: &crate::registry::ProviderProbeContext<'_>,
    req: &TierBSlotRequest<'_>,
) -> Result<ResolvedSlotAuth, Box<ProviderSnapshot>> {
    let maybe_disk_dir = config_pace_dir_for_fs(ctx.fs)
        .filter(|dir| fs::symlink_metadata(dir.join(AUTH_INDEX_FILE_NAME)).is_ok());
    if let Some(pace_dir) = maybe_disk_dir {
        let locked_res = with_auth_index_lock(&pace_dir, || {
            let AuthIndexLoad::Loaded(live_idx) = load_auth_index_from_dir(&pace_dir) else {
                return Ok(Err(Box::new(attach_slot_identity(
                    make_degraded(
                        req.provider,
                        req.detected_path.clone(),
                        "auth-index.json changed or is unreadable; retry",
                    ),
                    &req.entry.account_label,
                    req.detected_path.clone(),
                ))));
            };
            let Some(live_entry) = live_idx
                .entries
                .iter()
                .find(|e| {
                    e.provider_id == req.provider && e.account_label == req.entry.account_label
                })
                .cloned()
            else {
                return Ok(Err(Box::new(attach_slot_identity(
                    make_degraded(
                        req.provider,
                        req.detected_path.clone(),
                        "API key slot was removed during refresh; retry",
                    ),
                    &req.entry.account_label,
                    req.detected_path.clone(),
                ))));
            };
            let secret = match ctx
                .secret_store
                .get(req.provider, &live_entry.account_label)
            {
                Ok(Some(s)) => s,
                Ok(None) => {
                    return Ok(Err(secret_error_snapshot(
                        ctx,
                        req.provider,
                        &live_entry,
                        req.detected_path.clone(),
                        None,
                    )));
                }
                Err(err) => {
                    return Ok(Err(secret_error_snapshot(
                        ctx,
                        req.provider,
                        &live_entry,
                        req.detected_path.clone(),
                        Some(&err),
                    )));
                }
            };
            Ok(Ok((live_entry, secret)))
        });
        return match locked_res {
            Ok(Ok((entry, secret))) => Ok(ResolvedSlotAuth {
                entry,
                secret,
                disk_config_dir: Some(pace_dir),
            }),
            Ok(Err(snap)) => Err(snap),
            Err(err_str) => Err(Box::new(attach_slot_identity(
                make_degraded(req.provider, req.detected_path.clone(), &err_str),
                &req.entry.account_label,
                req.detected_path.clone(),
            ))),
        };
    }

    let secret = match ctx.secret_store.get(req.provider, &req.entry.account_label) {
        Ok(Some(s)) => s,
        Ok(None) => {
            return Err(secret_error_snapshot(
                ctx,
                req.provider,
                req.entry,
                req.detected_path.clone(),
                None,
            ));
        }
        Err(err) => {
            return Err(secret_error_snapshot(
                ctx,
                req.provider,
                req.entry,
                req.detected_path.clone(),
                Some(&err),
            ));
        }
    };
    Ok(ResolvedSlotAuth {
        entry: req.entry.clone(),
        secret,
        disk_config_dir: None,
    })
}

fn slot_revision_matches(resolved: &ResolvedSlotAuth, provider: ProviderId) -> bool {
    let Some(ref pace_dir) = resolved.disk_config_dir else {
        return true;
    };
    let AuthIndexLoad::Loaded(live_idx) = load_auth_index_from_dir(pace_dir) else {
        return false;
    };
    live_idx.entries.iter().any(|e| {
        e.provider_id == provider
            && e.account_label == resolved.entry.account_label
            && e.region == resolved.entry.region
            && e.revision == resolved.entry.revision
    })
}

fn backoff_for_error(
    err: &TierBFetchError,
    now_secs: u64,
    cred_fp: &str,
) -> (ApiBackoffState, RefreshAttemptKind, String) {
    match err {
        TierBFetchError::Unauthorized(code) => (
            ApiBackoffState {
                retry_after_unix: now_secs.saturating_add(TIER_B_AUTH_BACKOFF_SECS),
                written_at_unix: now_secs,
                cred_fingerprint: Some(cred_fp.to_owned()),
                reason: BACKOFF_REASON_UNAUTHORIZED.to_owned(),
            },
            RefreshAttemptKind::AuthExpired,
            format!("HTTP {code}"),
        ),
        TierBFetchError::RateLimited => (
            ApiBackoffState {
                retry_after_unix: now_secs.saturating_add(TIER_B_RATE_LIMIT_BACKOFF_SECS),
                written_at_unix: now_secs,
                cred_fingerprint: Some(cred_fp.to_owned()),
                reason: BACKOFF_REASON_RATE_LIMITED.to_owned(),
            },
            RefreshAttemptKind::RateLimited,
            "rate limited (HTTP 429)".to_owned(),
        ),
        TierBFetchError::CurlNotFound => (
            ApiBackoffState {
                retry_after_unix: now_secs.saturating_add(TIER_B_CURL_MISSING_BACKOFF_SECS),
                written_at_unix: now_secs,
                cred_fingerprint: None,
                reason: BACKOFF_REASON_CURL_MISSING.to_owned(),
            },
            RefreshAttemptKind::TransientError,
            "curl not found".to_owned(),
        ),
        TierBFetchError::Transient(detail) => (
            ApiBackoffState {
                retry_after_unix: now_secs.saturating_add(TIER_B_TRANSIENT_BACKOFF_SECS),
                written_at_unix: now_secs,
                cred_fingerprint: Some(cred_fp.to_owned()),
                reason: BACKOFF_REASON_TRANSIENT.to_owned(),
            },
            RefreshAttemptKind::TransientError,
            detail.clone(),
        ),
    }
}

fn attempt_from_backoff(state: &ApiBackoffState, provider: ProviderId) -> (RefreshAttempt, String) {
    let (kind, detail) = match state.reason.as_str() {
        BACKOFF_REASON_UNAUTHORIZED => (
            RefreshAttemptKind::AuthExpired,
            format!("{} API key rejected", provider.display_name()),
        ),
        BACKOFF_REASON_RATE_LIMITED => (
            RefreshAttemptKind::RateLimited,
            format!(
                "{} balance API rate limited (backoff active)",
                provider.display_name()
            ),
        ),
        BACKOFF_REASON_CURL_MISSING => (
            RefreshAttemptKind::TransientError,
            format!(
                "curl unavailable for {} balance probe",
                provider.display_name()
            ),
        ),
        _ => (
            RefreshAttemptKind::TransientError,
            format!(
                "{} balance API temporarily unavailable (backoff active)",
                provider.display_name()
            ),
        ),
    };
    let mut attempt = make_attempt_failure(kind, state.written_at_unix, &detail);
    attempt.retry_after_unix_secs = Some(state.retry_after_unix);
    (attempt, detail)
}

fn build_failure_or_grace_snapshot<T, FBuild>(
    provider: ProviderId,
    entry: &AuthIndexEntry,
    detected_path: Option<String>,
    attempt: RefreshAttempt,
    reason_text: &str,
    grace_slot: Option<CachedBalanceSlot<T>>,
    build_fn: FBuild,
) -> ProviderSnapshot
where
    FBuild: FnOnce(&T, u64, SourceHealth, Option<RefreshAttempt>) -> ProviderSnapshot,
{
    if attempt.kind == RefreshAttemptKind::AuthExpired {
        let cmd = auth_set_cmd(provider, entry);
        let msg = format!(
            "{} API key rejected ({reason_text}); run `{cmd}`",
            provider.display_name()
        );
        let snap =
            make_degraded(provider, detected_path.clone(), &msg).with_last_attempt(Some(attempt));
        return attach_slot_identity(snap, &entry.account_label, detected_path);
    }
    if let Some(cached) = grace_slot {
        let candidate = build_fn(
            &cached.payload,
            cached.fetched_at_unix_secs,
            SourceHealth::SnapshotCache,
            Some(attempt.clone()),
        );
        if matches!(candidate.state, ProviderState::Active { .. }) {
            return attach_slot_identity(candidate, &entry.account_label, detected_path);
        }
    }
    let snap = make_degraded(provider, detected_path.clone(), reason_text)
        .with_last_attempt(Some(attempt));
    attach_slot_identity(snap, &entry.account_label, detected_path)
}

struct TierBErrorCtx<'a> {
    provider: ProviderId,
    entry: &'a AuthIndexEntry,
    detected_path: Option<String>,
    balance_file: &'a str,
    backoff_file: &'a str,
    slot_key: &'a str,
    cred_fp: &'a str,
}

fn handle_tier_b_fetch_err<T, FBuild>(
    ctx: &crate::registry::ProviderProbeContext<'_>,
    err_ctx: &TierBErrorCtx<'_>,
    err: &TierBFetchError,
    grace_slot: Option<CachedBalanceSlot<T>>,
    build_fn: FBuild,
) -> ProviderSnapshot
where
    FBuild: FnOnce(&T, u64, SourceHealth, Option<RefreshAttempt>) -> ProviderSnapshot,
{
    let err_now = ctx.clock.now_unix_secs();
    let (backoff, kind, detail) = backoff_for_error(err, err_now, err_ctx.cred_fp);
    if let Some(cache_root) = ctx.persist_cache_root {
        if matches!(err, TierBFetchError::CurlNotFound) {
            save_host_curl_missing_backoff(cache_root, &backoff);
        } else {
            save_slot_backoff(
                cache_root,
                err_ctx.backoff_file,
                err_ctx.slot_key,
                backoff.clone(),
                err_now,
            );
        }
        if matches!(err, TierBFetchError::Unauthorized(_)) {
            remove_cached_slot_if_fp(
                cache_root,
                err_ctx.balance_file,
                err_ctx.slot_key,
                err_ctx.cred_fp,
            );
        }
    }
    let mut attempt = make_attempt_failure(kind, err_now, &detail);
    attempt.retry_after_unix_secs = Some(backoff.retry_after_unix);
    let reason = if matches!(err, TierBFetchError::Unauthorized(_)) {
        detail
    } else {
        format!(
            "{} balance probe failed ({detail})",
            err_ctx.provider.display_name()
        )
    };
    let effective_grace = if matches!(err, TierBFetchError::Unauthorized(_)) {
        None
    } else {
        grace_slot
    };
    build_failure_or_grace_snapshot(
        err_ctx.provider,
        err_ctx.entry,
        err_ctx.detected_path.clone(),
        attempt,
        &reason,
        effective_grace,
        build_fn,
    )
}

fn slot_changed_degraded(
    ctx: &crate::registry::ProviderProbeContext<'_>,
    req: &TierBSlotRequest<'_>,
    account_label: &str,
) -> ProviderSnapshot {
    let msg = "API key slot changed during refresh; retry";
    let snap = make_degraded(req.provider, req.detected_path.clone(), msg).with_last_attempt(Some(
        make_attempt_failure(
            RefreshAttemptKind::TransientError,
            ctx.clock.now_unix_secs(),
            msg,
        ),
    ));
    attach_slot_identity(snap, account_label, req.detected_path.clone())
}

pub(super) fn probe_tier_b_slot<T, FSlotKey, FFetch, FExpired, FBuild>(
    ctx: &crate::registry::ProviderProbeContext<'_>,
    req: &TierBSlotRequest<'_>,
    slot_key_fn: FSlotKey,
    fetch_fn: FFetch,
    is_expired_fn: FExpired,
    build_fn: FBuild,
) -> ProviderSnapshot
where
    T: Serialize + DeserializeOwned,
    FSlotKey: FnOnce(&AuthIndexEntry) -> String,
    FFetch: FnOnce(&AuthIndexEntry, &str) -> Result<T, TierBFetchError>,
    FExpired: Fn(&T, u64) -> bool,
    FBuild: FnOnce(&T, u64, SourceHealth, Option<RefreshAttempt>) -> ProviderSnapshot,
{
    let Some([balance_file, backoff_file]) = provider_balance_cache_files(req.provider) else {
        let snap = make_degraded(
            req.provider,
            req.detected_path.clone(),
            "provider does not support balance caching",
        );
        return attach_slot_identity(snap, &req.entry.account_label, req.detected_path.clone());
    };
    let resolved = match resolve_slot_and_secret(ctx, req) {
        Ok(r) => r,
        Err(snap) => return *snap,
    };
    let slot_key = slot_key_fn(&resolved.entry);
    let cred_fp = hash_cred_generation(req.cred_tag, resolved.secret.as_bytes());
    let now_secs = ctx.clock.now_unix_secs();

    let grace_slot = load_cached_slot::<T>(
        ctx.fs,
        balance_file,
        &slot_key,
        &cred_fp,
        now_secs,
        TIER_B_GRACE_TTL_SECS,
    )
    .filter(|s| !is_expired_fn(&s.payload, now_secs));

    // Check host-level `curl_missing` and per-slot backoff BEFORE serving any cached balance so
    // an unauthorized rejection (401/403) is never bypassed by a fresh cache entry.
    if let Some(backoff) = load_host_curl_missing_backoff(ctx.fs, now_secs)
        .or_else(|| load_slot_backoff(ctx.fs, backoff_file, &slot_key, &cred_fp, now_secs))
    {
        let (attempt, reason) = attempt_from_backoff(&backoff, req.provider);
        return build_failure_or_grace_snapshot(
            req.provider,
            &resolved.entry,
            req.detected_path.clone(),
            attempt,
            &reason,
            grace_slot,
            build_fn,
        );
    }

    if !ctx.force_live
        && let Some(cached) = grace_slot
            .as_ref()
            .filter(|s| now_secs.saturating_sub(s.fetched_at_unix_secs) <= TIER_B_FRESH_TTL_SECS)
    {
        let snap = build_fn(
            &cached.payload,
            cached.fetched_at_unix_secs,
            SourceHealth::SnapshotCache,
            None,
        );
        return attach_slot_identity(
            snap,
            &resolved.entry.account_label,
            req.detected_path.clone(),
        );
    }

    let fetch_result = fetch_fn(&resolved.entry, &resolved.secret);
    if !slot_revision_matches(&resolved, req.provider) {
        return slot_changed_degraded(ctx, req, &resolved.entry.account_label);
    }
    match fetch_result {
        Ok(payload) => {
            let fetched_at = ctx.clock.now_unix_secs();
            let snap = build_fn(&payload, fetched_at, SourceHealth::LiveApi, None);
            if let Some(cache_root) = ctx.persist_cache_root {
                let slot = CachedBalanceSlot {
                    fetched_at_unix_secs: fetched_at,
                    cred_fingerprint: cred_fp.clone(),
                    payload,
                };
                save_cached_slot(cache_root, balance_file, &slot_key, slot, fetched_at);
                clear_slot_backoff(
                    cache_root,
                    backoff_file,
                    &slot_key,
                    &cred_fp,
                    now_secs,
                    fetched_at,
                );
            }
            attach_slot_identity(
                snap,
                &resolved.entry.account_label,
                req.detected_path.clone(),
            )
        }
        Err(err) => {
            let err_ctx = TierBErrorCtx {
                provider: req.provider,
                entry: &resolved.entry,
                detected_path: req.detected_path.clone(),
                balance_file,
                backoff_file,
                slot_key: &slot_key,
                cred_fp: &cred_fp,
            };
            handle_tier_b_fetch_err(ctx, &err_ctx, &err, grace_slot, build_fn)
        }
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use pace_core::{
        CommandError, CommandOutput, CommandRunner, ProviderId, SecretStore, SecretStoreError,
    };
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    /// In-memory `SecretStore` double for deterministic Tier B adapter tests.
    pub(crate) struct MockSecretStore {
        secrets: Mutex<BTreeMap<(String, String), String>>,
        error: Mutex<Option<SecretStoreError>>,
    }

    impl MockSecretStore {
        #[must_use]
        pub(crate) fn new() -> Self {
            Self {
                secrets: Mutex::new(BTreeMap::new()),
                error: Mutex::new(None),
            }
        }

        pub(crate) fn insert(&self, provider: ProviderId, account: &str, secret: &str) {
            if let Ok(mut map) = self.secrets.lock() {
                map.insert(
                    (provider.cli_slug().to_owned(), account.to_owned()),
                    secret.to_owned(),
                );
            }
        }

        pub(crate) fn set_error(&self, err: Option<SecretStoreError>) {
            if let Ok(mut guard) = self.error.lock() {
                *guard = err;
            }
        }
    }

    impl Default for MockSecretStore {
        fn default() -> Self {
            Self::new()
        }
    }

    impl SecretStore for MockSecretStore {
        fn get(
            &self,
            provider: ProviderId,
            account: &str,
        ) -> Result<Option<String>, SecretStoreError> {
            if let Ok(guard) = self.error.lock()
                && let Some(err) = guard.as_ref()
            {
                return Err(err.clone());
            }
            Ok(self.secrets.lock().ok().and_then(|map| {
                map.get(&(provider.cli_slug().to_owned(), account.to_owned()))
                    .cloned()
            }))
        }

        fn set(
            &self,
            provider: ProviderId,
            account: &str,
            secret: &str,
        ) -> Result<(), SecretStoreError> {
            self.insert(provider, account, secret);
            Ok(())
        }

        fn delete(&self, provider: ProviderId, account: &str) -> Result<bool, SecretStoreError> {
            Ok(self.secrets.lock().is_ok_and(|mut map| {
                map.remove(&(provider.cli_slug().to_owned(), account.to_owned()))
                    .is_some()
            }))
        }
    }

    type StubResponseMap = BTreeMap<String, Result<(u16, String), CommandError>>;
    type StubAuthResponseMap = BTreeMap<(String, String), Result<(u16, String), CommandError>>;

    /// Recorded stub `CommandRunner` returning canned curl HTTP responses per URL (and optional auth).
    pub(crate) struct StubCurlRunner {
        responses: Mutex<StubResponseMap>,
        auth_responses: Mutex<StubAuthResponseMap>,
        calls: Mutex<Vec<(String, Vec<String>, String)>>,
    }

    impl StubCurlRunner {
        #[must_use]
        pub(crate) fn new() -> Self {
            Self {
                responses: Mutex::new(BTreeMap::new()),
                auth_responses: Mutex::new(BTreeMap::new()),
                calls: Mutex::new(Vec::new()),
            }
        }

        pub(crate) fn on_url(&self, url: &str, status: u16, body: &str) {
            if let Ok(mut map) = self.responses.lock() {
                map.insert(url.to_owned(), Ok((status, body.to_owned())));
            }
        }

        pub(crate) fn on_url_bearer(&self, url: &str, secret: &str, status: u16, body: &str) {
            if let Ok(mut map) = self.auth_responses.lock() {
                map.insert(
                    (url.to_owned(), format!("Bearer {secret}")),
                    Ok((status, body.to_owned())),
                );
            }
        }

        pub(crate) fn calls(&self) -> Vec<(String, Vec<String>, String)> {
            self.calls.lock().map_or_default(|g| g.clone())
        }
    }

    impl Default for StubCurlRunner {
        fn default() -> Self {
            Self::new()
        }
    }

    impl CommandRunner for StubCurlRunner {
        fn run(
            &self,
            program: &str,
            _args: &[&str],
            _timeout_ms: u64,
        ) -> Result<CommandOutput, CommandError> {
            Err(CommandError::NotFound(program.to_owned()))
        }

        fn run_with_stdin(
            &self,
            program: &str,
            args: &[&str],
            stdin_payload: &str,
            _timeout_ms: u64,
        ) -> Result<CommandOutput, CommandError> {
            if let Ok(mut calls) = self.calls.lock() {
                calls.push((
                    program.to_owned(),
                    args.iter().map(|s| (*s).to_owned()).collect(),
                    stdin_payload.to_owned(),
                ));
            }
            let url = stdin_payload
                .lines()
                .find_map(|l| l.strip_prefix("url = \"").and_then(|r| r.strip_suffix('"')))
                .unwrap_or("");
            let bearer = stdin_payload
                .lines()
                .find_map(|l| {
                    l.strip_prefix("header = \"Authorization: ")
                        .and_then(|r| r.strip_suffix('"'))
                })
                .unwrap_or("");
            let auth_hit = self
                .auth_responses
                .lock()
                .ok()
                .and_then(|map| map.get(&(url.to_owned(), bearer.to_owned())).cloned());
            let resp = auth_hit.unwrap_or_else(|| {
                self.responses
                    .lock()
                    .ok()
                    .and_then(|map| map.get(url).cloned())
                    .unwrap_or_else(|| Err(CommandError::NotFound("unconfigured url".to_owned())))
            });
            let (status, body) = resp?;
            Ok(CommandOutput {
                exit_code: 0,
                stdout: format!(
                    "{body}\n{}{status}\n",
                    crate::http_curl::CURL_HTTP_STATUS_MARKER
                ),
                stderr: String::new(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_adapter::RealFileSystem;
    use pace_core::FsError;
    use std::sync::Arc;
    use tempfile::TempDir;

    struct SplitCacheFs {
        inner: RealFileSystem,
        config_dir: Option<String>,
        cache_dir: Option<String>,
    }

    impl FileSystem for SplitCacheFs {
        fn home_dir(&self) -> Option<&str> {
            self.inner.home_dir()
        }
        fn config_dir(&self) -> Option<String> {
            self.config_dir.clone()
        }
        fn cache_dir(&self) -> Option<String> {
            self.cache_dir.clone()
        }
        fn data_dir(&self) -> Option<String> {
            self.inner.data_dir()
        }
        fn is_dir(&self, path: &str) -> bool {
            self.inner.is_dir(path)
        }
        fn is_real_dir(&self, path: &str) -> bool {
            self.inner.is_real_dir(path)
        }
        fn check_real_dir(&self, path: &str) -> Result<bool, FsError> {
            self.inner.check_real_dir(path)
        }
        fn mtime_unix_secs(&self, path: &str) -> Result<u64, FsError> {
            self.inner.mtime_unix_secs(path)
        }
        fn file_mtime_nanos(&self, path: &str) -> Result<u128, FsError> {
            self.inner.file_mtime_nanos(path)
        }
        fn file_size_bytes(&self, path: &str) -> Result<u64, FsError> {
            self.inner.file_size_bytes(path)
        }
        fn read_to_string(&self, path: &str) -> Result<String, FsError> {
            self.inner.read_to_string(path)
        }
        fn read_head(&self, path: &str, max_bytes: usize) -> Result<String, FsError> {
            self.inner.read_head(path, max_bytes)
        }
        fn read_bytes_bounded(
            &self,
            path: &str,
            max_bytes: usize,
        ) -> Result<(Vec<u8>, bool), FsError> {
            self.inner.read_bytes_bounded(path, max_bytes)
        }
        fn read_regular_bytes_bounded(
            &self,
            path: &str,
            max_bytes: usize,
        ) -> Result<(Vec<u8>, bool), FsError> {
            self.inner.read_regular_bytes_bounded(path, max_bytes)
        }
        fn visit_lines_matching(
            &self,
            path: &str,
            needles: &[&str],
            visit: &mut dyn FnMut(&str),
        ) -> Result<(), FsError> {
            self.inner.visit_lines_matching(path, needles, visit)
        }
        fn read_tail(&self, path: &str, max_bytes: usize) -> Result<String, FsError> {
            self.inner.read_tail(path, max_bytes)
        }
        fn read_tail_filtered(
            &self,
            path: &str,
            max_scan_bytes: usize,
            needle: &str,
            max_out_bytes: usize,
        ) -> Result<Vec<String>, FsError> {
            self.inner
                .read_tail_filtered(path, max_scan_bytes, needle, max_out_bytes)
        }
        fn list_dir(&self, path: &str) -> Result<Vec<String>, FsError> {
            self.inner.list_dir(path)
        }
    }

    #[test]
    fn outcome_from_slots_handles_empty_without_panicking() {
        let out = outcome_from_slots(ProviderId::OpenRouter, Vec::new());
        assert_eq!(out.snapshot.id, ProviderId::OpenRouter);
        assert!(matches!(
            out.snapshot.state,
            ProviderState::Unconfigured { .. }
        ));
        assert_eq!(out.snapshot.source_health, SourceHealth::Missing);
        assert_eq!(out.extra_snapshots.len(), 0);
    }

    #[test]
    fn tier_b_cache_enforces_lock_cap_permissions_symlink_parents_and_xdg_isolation()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let xdg_cache = tmp.path().join("xdg-cache");
        let home_cache = tmp.path().join("home/.cache/pace");
        fs::create_dir_all(&home_cache)?;
        fs::write(
            home_cache.join("openrouter-balance.json"),
            r#"{"schema_version":1,"slots":{"default":{"fetched_at_unix_secs":1765000000,"cred_fingerprint":"fp","payload":{"x":1}}}}"#,
        )?;
        let fs_xdg = SplitCacheFs {
            inner: RealFileSystem::with_home(tmp.path().join("home").to_string_lossy().as_ref()),
            config_dir: Some(tmp.path().join("xdg-cfg").to_string_lossy().into_owned()),
            cache_dir: Some(xdg_cache.to_string_lossy().into_owned()),
        };
        // Strict XDG isolation: never falls back to ~/.cache when XDG cache_dir is set.
        assert!(
            load_cached_slot::<serde_json::Value>(
                &fs_xdg,
                "openrouter-balance.json",
                "default",
                "fp",
                1_765_000_010,
                300,
            )
            .is_none()
        );

        // Concurrent locked writes preserve all sibling slots.
        let root = Arc::new(xdg_cache.clone());
        let mut handles = Vec::new();
        for i in 0_u64..8 {
            let r = Arc::clone(&root);
            handles.push(std::thread::spawn(move || {
                save_cached_slot(
                    r.as_path(),
                    "openrouter-balance.json",
                    &format!("acct{i}"),
                    CachedBalanceSlot {
                        fetched_at_unix_secs: 1_765_000_000 + i,
                        cred_fingerprint: format!("fp{i}"),
                        payload: serde_json::json!({"ok": i}),
                    },
                    1_765_000_010,
                );
            }));
        }
        for h in handles {
            h.join().map_err(|_| "writer panicked")?;
        }
        let map: BalanceCacheFile<serde_json::Value> =
            load_map_from_fs(&fs_xdg, "openrouter-balance.json").ok_or("missing cache map")?;
        assert_eq!(map.slots.len(), 8);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(xdg_cache.join("pace/openrouter-balance.json"))?
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);

            // Symlinked `pace` parent directory is rejected on reads.
            let sym_cache = tmp.path().join("sym-cache");
            fs::create_dir_all(&sym_cache)?;
            std::os::unix::fs::symlink(xdg_cache.join("pace"), sym_cache.join("pace"))?;
            let fs_sym = SplitCacheFs {
                inner: RealFileSystem::with_home(
                    tmp.path().join("home").to_string_lossy().as_ref(),
                ),
                config_dir: None,
                cache_dir: Some(sym_cache.to_string_lossy().into_owned()),
            };
            assert!(
                load_map_from_fs::<BalanceCacheFile<serde_json::Value>>(
                    &fs_sym,
                    "openrouter-balance.json"
                )
                .is_none()
            );

            // Symlinked config `pace` parent directory is rejected by `load_auth_index`.
            let real_cfg = tmp.path().join("real-cfg/pace");
            let sym_cfg = tmp.path().join("sym-cfg");
            fs::create_dir_all(&real_cfg)?;
            fs::create_dir_all(&sym_cfg)?;
            fs::write(
                real_cfg.join(AUTH_INDEX_FILE_NAME),
                r#"{"schema_version":1,"entries":[]}"#,
            )?;
            std::os::unix::fs::symlink(&real_cfg, sym_cfg.join("pace"))?;
            let fs_sym_cfg = SplitCacheFs {
                inner: RealFileSystem::with_home(
                    tmp.path().join("home").to_string_lossy().as_ref(),
                ),
                config_dir: Some(sym_cfg.to_string_lossy().into_owned()),
                cache_dir: None,
            };
            assert!(matches!(
                crate::secret_store::load_auth_index(&fs_sym_cfg),
                AuthIndexLoad::Missing
            ));
            assert!(auth_index_detected_path(&fs_sym_cfg).is_none());
        }

        Ok(())
    }

    #[test]
    fn tier_b_cache_enforces_size_cap_backoff_validation_and_host_curl_missing()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let xdg_cache = tmp.path().join("xdg-cache");
        let fs_xdg = SplitCacheFs {
            inner: RealFileSystem::with_home(tmp.path().join("home").to_string_lossy().as_ref()),
            config_dir: Some(tmp.path().join("xdg-cfg").to_string_lossy().into_owned()),
            cache_dir: Some(xdg_cache.to_string_lossy().into_owned()),
        };
        for (k, ts) in [("acct0", 1_765_000_000_u64), ("acct1", 1_765_000_001_u64)] {
            save_cached_slot(
                &xdg_cache,
                "openrouter-balance.json",
                k,
                CachedBalanceSlot {
                    fetched_at_unix_secs: ts,
                    cred_fingerprint: format!("fp-{k}"),
                    payload: serde_json::json!({"ok": k}),
                },
                1_765_000_010,
            );
        }

        let bo_sample = ApiBackoffState {
            retry_after_unix: 1_765_000_500,
            written_at_unix: 1_765_000_042,
            cred_fingerprint: Some("fp0".to_owned()),
            reason: BACKOFF_REASON_RATE_LIMITED.to_owned(),
        };
        assert_eq!(
            attempt_from_backoff(&bo_sample, ProviderId::OpenRouter)
                .0
                .attempted_at_unix_secs,
            1_765_000_042
        );

        let huge = "x".repeat(MAX_TIER_B_CACHE_BYTES + 100);
        save_cached_slot(
            &xdg_cache,
            "openrouter-balance.json",
            "huge",
            CachedBalanceSlot {
                fetched_at_unix_secs: 1_765_000_050,
                cred_fingerprint: "fph".to_owned(),
                payload: serde_json::json!({"blob": huge}),
            },
            1_765_000_050,
        );
        let after_huge: BalanceCacheFile<serde_json::Value> =
            load_map_from_fs(&fs_xdg, "openrouter-balance.json")
                .ok_or("cache should stay valid")?;
        assert!(!after_huge.slots.contains_key("huge"));

        let forged = ApiBackoffState {
            retry_after_unix: 1_765_000_000 + 86_400 * 30,
            written_at_unix: 1_765_000_000,
            cred_fingerprint: Some("fp0".to_owned()),
            reason: BACKOFF_REASON_TRANSIENT.to_owned(),
        };
        save_slot_backoff(
            &xdg_cache,
            "openrouter-backoff.json",
            "acct0",
            forged,
            1_765_000_000,
        );
        assert!(
            load_slot_backoff(
                &fs_xdg,
                "openrouter-backoff.json",
                "acct0",
                "fp0",
                1_765_000_010
            )
            .is_none()
        );
        Ok(())
    }

    #[test]
    fn tier_b_same_second_backoff_and_host_curl_missing_survive_invalidation()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let xdg_cache = tmp.path().join("xdg-cache");
        let fs_xdg = SplitCacheFs {
            inner: RealFileSystem::with_home(tmp.path().join("home").to_string_lossy().as_ref()),
            config_dir: None,
            cache_dir: Some(xdg_cache.to_string_lossy().into_owned()),
        };
        for (k, ts) in [("acct0", 1_765_000_000_u64), ("acct1", 1_765_000_001_u64)] {
            save_cached_slot(
                &xdg_cache,
                "openrouter-balance.json",
                k,
                CachedBalanceSlot {
                    fetched_at_unix_secs: ts,
                    cred_fingerprint: format!("fp-{k}"),
                    payload: serde_json::json!({"ok": k}),
                },
                1_765_000_010,
            );
        }

        let same_sec = ApiBackoffState {
            retry_after_unix: 1_765_000_120,
            written_at_unix: 1_765_000_010,
            cred_fingerprint: Some("fp0".to_owned()),
            reason: BACKOFF_REASON_RATE_LIMITED.to_owned(),
        };
        save_slot_backoff(
            &xdg_cache,
            "openrouter-backoff.json",
            "acct0",
            same_sec,
            1_765_000_010,
        );
        clear_slot_backoff(
            &xdg_cache,
            "openrouter-backoff.json",
            "acct0",
            "fp0",
            1_765_000_010,
            1_765_000_010,
        );
        assert!(
            load_slot_backoff(
                &fs_xdg,
                "openrouter-backoff.json",
                "acct0",
                "fp0",
                1_765_000_015
            )
            .is_some()
        );

        let host_bo = ApiBackoffState {
            retry_after_unix: 1_765_001_000,
            written_at_unix: 1_765_000_010,
            cred_fingerprint: None,
            reason: BACKOFF_REASON_CURL_MISSING.to_owned(),
        };
        save_host_curl_missing_backoff(&xdg_cache, &host_bo);
        let (_, failed) =
            invalidate_tier_b_slot_caches(&xdg_cache.join("pace"), ProviderId::OpenRouter, "acct0");
        assert_eq!(failed.len(), 0);
        assert!(load_host_curl_missing_backoff(&fs_xdg, 1_765_000_020).is_some());
        let after_inval: BalanceCacheFile<serde_json::Value> =
            load_map_from_fs(&fs_xdg, "openrouter-balance.json").ok_or("siblings kept")?;
        assert!(!after_inval.slots.contains_key("acct0"));
        assert!(after_inval.slots.contains_key("acct1"));
        Ok(())
    }
}
