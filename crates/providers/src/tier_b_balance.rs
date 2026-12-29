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
    AUTH_INDEX_FILE_NAME, ApiRegion, AuthIndex, AuthIndexEntry, AuthIndexLoad, AuthKeyScope,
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
use std::sync::{Mutex, OnceLock};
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
pub(crate) const TIER_B_BALANCE_CACHE_SCHEMA_VERSION: u32 = 2;
const TIER_B_CACHE_LOCK_FILE: &str = "tier-b-cache.lock";
const HOST_CURL_MISSING_BACKOFF_FILE: &str = "curl-missing-backoff.json";
const TIER_B_SLOT_EPOCHS_FILE: &str = "tier-b-slot-epochs.json";
const MAX_SLOT_EPOCH_ENTRIES: usize = 256;

const BACKOFF_REASON_UNAUTHORIZED: &str = "unauthorized";
const BACKOFF_REASON_RATE_LIMITED: &str = "rate_limited";
const BACKOFF_REASON_CURL_MISSING: &str = "curl_missing";
const BACKOFF_REASON_TRANSIENT: &str = "network_error";

/// Non-secret cached balance payload for a single Tier B account slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct CachedBalanceSlot<T> {
    pub(super) fetched_at_unix_secs: u64,
    #[serde(default)]
    pub(super) publish_seq: u64,
    #[serde(default)]
    pub(super) unauth_seq: u64,
    pub(super) cred_fingerprint: String,
    pub(super) payload: T,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BalanceCacheFile<T> {
    schema_version: u32,
    slots: BTreeMap<String, CachedBalanceSlot<T>>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    slot_publish_seqs: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    evicted_publish_floor: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BackoffMapFile {
    schema_version: u32,
    #[serde(default)]
    slots: BTreeMap<String, ApiBackoffState>,
}

#[allow(
    clippy::trivially_copy_pass_by_ref,
    reason = "2026-12-29: serde skip_serializing_if passes &u64"
)]
const fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SlotEpochsFile {
    schema_version: u32,
    #[serde(default)]
    slots: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    publish_seqs: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    unauth_seqs: BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    evicted_epoch_floor: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    evicted_publish_floor: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    evicted_unauth_floor: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    provider_publish_floors: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct SlotVersions {
    slot_epoch: u64,
    evicted_floor: u64,
    max_publish_seq: u64,
    slot_publish_seq: Option<u64>,
    unauth_seq: u64,
}

const fn slot_publish_seq_advanced(pre: SlotVersions, disk: SlotVersions) -> bool {
    match (pre.slot_publish_seq, disk.slot_publish_seq) {
        (Some(pre_s), Some(disk_s)) => disk_s > pre_s,
        (None, Some(_)) => true,
        (Some(_) | None, None) => disk.evicted_floor > pre.max_publish_seq,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PublishedBalanceStamp {
    observed_at: u64,
    publish_seq: u64,
    unauth_seq: u64,
}

fn slot_epoch_key(provider: ProviderId, slot_key: &str) -> String {
    format!("{}:{slot_key}", provider.cli_slug())
}

/// Returns the canonical per-slot cache key (`<account>:<region>` for Kimi, `<account>` otherwise).
#[must_use]
pub fn tier_b_cache_slot_key(
    provider: ProviderId,
    account_label: &str,
    region: Option<ApiRegion>,
) -> String {
    if provider == ProviderId::Kimi {
        format!(
            "{account_label}:{}",
            region.unwrap_or(ApiRegion::Global).as_str()
        )
    } else {
        account_label.to_owned()
    }
}

fn extract_slot_versions(
    file: &SlotEpochsFile,
    provider: ProviderId,
    slot_key: &str,
) -> SlotVersions {
    let key = slot_epoch_key(provider, slot_key);
    let legacy_or_evicted_floor = file
        .publish_seqs
        .get(&key)
        .copied()
        .unwrap_or(file.evicted_publish_floor);
    let legacy_max = file.publish_seqs.values().copied().max().unwrap_or(0);
    let provider_floor = file
        .provider_publish_floors
        .get(provider.cli_slug())
        .copied()
        .unwrap_or(0);
    let evicted_floor = file.evicted_publish_floor.max(provider_floor);
    SlotVersions {
        slot_epoch: file
            .slots
            .get(&key)
            .copied()
            .unwrap_or(file.evicted_epoch_floor),
        evicted_floor,
        max_publish_seq: legacy_or_evicted_floor.max(legacy_max).max(provider_floor),
        slot_publish_seq: None,
        unauth_seq: file
            .unauth_seqs
            .get(&key)
            .copied()
            .unwrap_or(file.evicted_unauth_floor),
    }
}

fn ensure_slot_versions_present(map: &mut SlotEpochsFile, key: &str) {
    let epoch_floor = map.evicted_epoch_floor;
    let unauth_floor = map.evicted_unauth_floor;
    map.slots.entry(key.to_owned()).or_insert(epoch_floor);
    map.unauth_seqs
        .entry(key.to_owned())
        .or_insert(unauth_floor);
}

fn extract_balance_publish_seq<T>(
    file: &BalanceCacheFile<T>,
    slot_key: &str,
) -> (u64, u64, Option<u64>) {
    let in_slot = file.slots.get(slot_key).map(|s| s.publish_seq);
    let tracked = file.slot_publish_seqs.get(slot_key).copied();
    let slot_seq = match (in_slot, tracked) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    let max_seq = balance_file_publish_floor(file);
    (file.evicted_publish_floor, max_seq, slot_seq)
}

fn balance_file_publish_floor<T>(map: &BalanceCacheFile<T>) -> u64 {
    map.evicted_publish_floor
        .max(map.slot_publish_seqs.values().copied().max().unwrap_or(0))
        .max(map.slots.values().map(|s| s.publish_seq).max().unwrap_or(0))
}

fn load_json_map_from_fs_checked<M: DeserializeOwned>(
    fs: &dyn FileSystem,
    filename: &str,
) -> DiskMapLoad<M> {
    let Some((base, subdirs)) = tier_b_cache_dir_spec(fs) else {
        return DiskMapLoad::Missing;
    };
    let dir = match check_real_parent_dir(fs, &base, &subdirs) {
        Ok(Some(d)) => d,
        Ok(None) => return DiskMapLoad::Missing,
        Err(err) => return DiskMapLoad::IoError(err.to_string()),
    };
    let path = join_path(&dir, &[filename]);
    let raw_bytes = match fs.read_regular_bytes_bounded(&path, MAX_TIER_B_CACHE_BYTES) {
        Ok((bytes, false)) => bytes,
        Err(pace_core::FsError::NotFound(_)) => return DiskMapLoad::Missing,
        Ok((_, true)) => return DiskMapLoad::Corrupt,
        Err(err) => return DiskMapLoad::IoError(err.to_string()),
    };
    let Ok(raw) = std::str::from_utf8(&raw_bytes) else {
        return DiskMapLoad::Corrupt;
    };
    serde_json::from_str::<M>(raw).map_or(DiskMapLoad::Corrupt, DiskMapLoad::Loaded)
}

fn load_balance_publish_seq_from_fs(
    fs: &dyn FileSystem,
    provider: ProviderId,
    slot_key: &str,
) -> Option<(u64, u64, Option<u64>)> {
    let Some([balance_file, _]) = provider_balance_cache_files(provider) else {
        return Some((0, 0, None));
    };
    match load_json_map_from_fs_checked::<BalanceCacheFile<serde_json::Value>>(fs, balance_file) {
        DiskMapLoad::Loaded(file) if file.schema_version == TIER_B_BALANCE_CACHE_SCHEMA_VERSION => {
            Some(extract_balance_publish_seq(&file, slot_key))
        }
        DiskMapLoad::Missing | DiskMapLoad::Corrupt | DiskMapLoad::Loaded(_) => Some((0, 0, None)),
        DiskMapLoad::IoError(_) => None,
    }
}

fn load_balance_publish_seq_locked(
    pace_dir: &Path,
    provider: ProviderId,
    slot_key: &str,
) -> Option<(u64, u64, Option<u64>)> {
    let Some([balance_file, _]) = provider_balance_cache_files(provider) else {
        return Some((0, 0, None));
    };
    match load_map_from_pace_dir::<BalanceCacheFile<serde_json::Value>>(pace_dir, balance_file) {
        DiskMapLoad::Loaded(file) if file.schema_version == TIER_B_BALANCE_CACHE_SCHEMA_VERSION => {
            Some(extract_balance_publish_seq(&file, slot_key))
        }
        DiskMapLoad::Missing | DiskMapLoad::Corrupt | DiskMapLoad::Loaded(_) => Some((0, 0, None)),
        DiskMapLoad::IoError(_) => None,
    }
}

fn load_slot_epochs_only_from_fs(
    fs: &dyn FileSystem,
    provider: ProviderId,
    slot_key: &str,
) -> Option<SlotVersions> {
    match load_json_map_from_fs_checked::<SlotEpochsFile>(fs, TIER_B_SLOT_EPOCHS_FILE) {
        DiskMapLoad::Missing => Some(SlotVersions::default()),
        DiskMapLoad::Loaded(file) if file.schema_version == TIER_B_CACHE_SCHEMA_VERSION => {
            Some(extract_slot_versions(&file, provider, slot_key))
        }
        DiskMapLoad::Loaded(_) | DiskMapLoad::Corrupt | DiskMapLoad::IoError(_) => None,
    }
}

fn load_slot_epochs_only_locked(
    pace_dir: &Path,
    provider: ProviderId,
    slot_key: &str,
) -> Option<SlotVersions> {
    match load_map_from_pace_dir::<SlotEpochsFile>(pace_dir, TIER_B_SLOT_EPOCHS_FILE) {
        DiskMapLoad::Missing => Some(SlotVersions::default()),
        DiskMapLoad::Loaded(file) if file.schema_version == TIER_B_CACHE_SCHEMA_VERSION => {
            Some(extract_slot_versions(&file, provider, slot_key))
        }
        DiskMapLoad::Loaded(_) | DiskMapLoad::Corrupt | DiskMapLoad::IoError(_) => None,
    }
}

#[cfg(test)]
fn load_slot_versions_from_fs(
    fs: &dyn FileSystem,
    provider: ProviderId,
    slot_key: &str,
) -> Option<SlotVersions> {
    let mut versions = load_slot_epochs_only_from_fs(fs, provider, slot_key)?;
    let (bal_evicted, bal_max, bal_slot_seq) =
        load_balance_publish_seq_from_fs(fs, provider, slot_key)?;
    versions.evicted_floor = versions.evicted_floor.max(bal_evicted);
    versions.max_publish_seq = versions.max_publish_seq.max(bal_max);
    versions.slot_publish_seq = bal_slot_seq;
    Some(versions)
}

fn load_slot_epoch_from_fs(
    fs: &dyn FileSystem,
    provider: ProviderId,
    slot_key: &str,
) -> Option<u64> {
    load_slot_epochs_only_from_fs(fs, provider, slot_key).map(|v| v.slot_epoch)
}

fn sample_slot_publish_versions_best_effort(
    fs: &dyn FileSystem,
    provider: ProviderId,
    slot_key: &str,
) -> (u64, Option<u64>) {
    let epoch_max =
        load_slot_epochs_only_from_fs(fs, provider, slot_key).map_or(0, |v| v.max_publish_seq);
    let (_, bal_max, bal_slot_seq) =
        load_balance_publish_seq_from_fs(fs, provider, slot_key).unwrap_or((0, 0, None));
    (epoch_max.max(bal_max), bal_slot_seq)
}

fn slot_epoch_matches_locked(
    pace_dir: &Path,
    provider: ProviderId,
    slot_key: &str,
    expected: u64,
) -> bool {
    load_slot_epochs_only_locked(pace_dir, provider, slot_key)
        .is_some_and(|v| v.slot_epoch == expected)
}

fn drop_oldest_slot_epochs_key(
    map: &mut SlotEpochsFile,
    protected: &std::collections::BTreeSet<String>,
) -> bool {
    let mut keys = std::collections::BTreeSet::new();
    keys.extend(map.slots.keys().cloned());
    keys.extend(map.publish_seqs.keys().cloned());
    keys.extend(map.unauth_seqs.keys().cloned());
    let Some(drop_key) = keys
        .into_iter()
        .filter(|k| !protected.contains(k))
        .min_by_key(|k| {
            (
                map.slots.get(k).copied().unwrap_or(0),
                map.publish_seqs.get(k).copied().unwrap_or(0),
                map.unauth_seqs.get(k).copied().unwrap_or(0),
            )
        })
    else {
        return false;
    };
    if let Some(e) = map.slots.remove(&drop_key) {
        map.evicted_epoch_floor = map.evicted_epoch_floor.max(e);
    }
    if let Some(p) = map.publish_seqs.remove(&drop_key) {
        map.evicted_publish_floor = map.evicted_publish_floor.max(p);
    }
    if let Some(u) = map.unauth_seqs.remove(&drop_key) {
        map.evicted_unauth_floor = map.evicted_unauth_floor.max(u);
    }
    true
}

fn slot_epochs_key_count(map: &SlotEpochsFile) -> usize {
    let mut keys = std::collections::BTreeSet::new();
    keys.extend(map.slots.keys().map(String::as_str));
    keys.extend(map.publish_seqs.keys().map(String::as_str));
    keys.extend(map.unauth_seqs.keys().map(String::as_str));
    keys.len()
}

fn trim_and_write_slot_epochs_locked(
    pace_dir: &Path,
    map: &mut SlotEpochsFile,
    protected: &std::collections::BTreeSet<String>,
) -> Result<(), String> {
    while slot_epochs_key_count(map) > MAX_SLOT_EPOCH_ENTRIES {
        if !drop_oldest_slot_epochs_key(map, protected) {
            break;
        }
    }
    while serde_json::to_string(map).is_ok_and(|s| s.len() > MAX_TIER_B_CACHE_BYTES) {
        if !drop_oldest_slot_epochs_key(map, protected) {
            return Err(format!("{TIER_B_SLOT_EPOCHS_FILE}: exceeds size limit"));
        }
    }
    match write_json_bounded_nofollow(pace_dir, TIER_B_SLOT_EPOCHS_FILE, map) {
        Ok(true) => Ok(()),
        Ok(false) => Err(format!("{TIER_B_SLOT_EPOCHS_FILE}: exceeds size limit")),
        Err(err) => Err(format!("{TIER_B_SLOT_EPOCHS_FILE}: {err}")),
    }
}

fn bump_slot_epochs_locked(
    pace_dir: &Path,
    provider: ProviderId,
    slot_keys: &[&str],
    failed: &mut Vec<String>,
) {
    let mut map = match load_map_from_pace_dir::<SlotEpochsFile>(pace_dir, TIER_B_SLOT_EPOCHS_FILE)
    {
        DiskMapLoad::Loaded(m) if m.schema_version == TIER_B_CACHE_SCHEMA_VERSION => m,
        DiskMapLoad::Missing | DiskMapLoad::Corrupt | DiskMapLoad::Loaded(_) => SlotEpochsFile {
            schema_version: TIER_B_CACHE_SCHEMA_VERSION,
            ..SlotEpochsFile::default()
        },
        DiskMapLoad::IoError(err) => {
            failed.push(format!("{TIER_B_SLOT_EPOCHS_FILE}: {err}"));
            return;
        }
    };
    let protected: std::collections::BTreeSet<String> = slot_keys
        .iter()
        .map(|k| slot_epoch_key(provider, k))
        .collect();
    for key in &protected {
        ensure_slot_versions_present(&mut map, key);
        if let Some(entry) = map.slots.get_mut(key) {
            *entry = entry.saturating_add(1);
        }
    }
    if let Err(err) = trim_and_write_slot_epochs_locked(pace_dir, &mut map, &protected) {
        failed.push(err);
    }
}

fn load_slot_epochs_for_update(pace_dir: &Path) -> Option<SlotEpochsFile> {
    match load_map_from_pace_dir::<SlotEpochsFile>(pace_dir, TIER_B_SLOT_EPOCHS_FILE) {
        DiskMapLoad::Loaded(m) if m.schema_version == TIER_B_CACHE_SCHEMA_VERSION => Some(m),
        DiskMapLoad::Missing => Some(SlotEpochsFile {
            schema_version: TIER_B_CACHE_SCHEMA_VERSION,
            ..SlotEpochsFile::default()
        }),
        DiskMapLoad::Loaded(_) | DiskMapLoad::Corrupt | DiskMapLoad::IoError(_) => None,
    }
}

fn bump_slot_unauth_seq_locked(pace_dir: &Path, provider: ProviderId, slot_key: &str) -> bool {
    let Some(mut map) = load_slot_epochs_for_update(pace_dir) else {
        return false;
    };
    let key = slot_epoch_key(provider, slot_key);
    ensure_slot_versions_present(&mut map, &key);
    if let Some(entry) = map.unauth_seqs.get_mut(&key) {
        *entry = entry.saturating_add(1);
    }
    let protected = std::collections::BTreeSet::from([key]);
    trim_and_write_slot_epochs_locked(pace_dir, &mut map, &protected).is_ok()
}

fn raise_provider_publish_floor_locked(
    pace_dir: &Path,
    provider: ProviderId,
    min_floor: u64,
) -> bool {
    if min_floor == 0 {
        return true;
    }
    let Some(mut map) = load_slot_epochs_for_update(pace_dir) else {
        return false;
    };
    let key = provider.cli_slug().to_owned();
    let entry = map.provider_publish_floors.entry(key).or_insert(0);
    if *entry >= min_floor {
        return true;
    }
    *entry = min_floor;
    let protected = std::collections::BTreeSet::new();
    trim_and_write_slot_epochs_locked(pace_dir, &mut map, &protected).is_ok()
}

/// Returns `true` when the shared cache's slot invalidation epoch matches `expected`.
#[must_use]
pub(crate) fn slot_epoch_matches_fs(
    fs: &dyn FileSystem,
    provider: ProviderId,
    account_label: &str,
    region: Option<ApiRegion>,
    expected: u64,
) -> bool {
    let slot_key = tier_b_cache_slot_key(provider, account_label, region);
    load_slot_epoch_from_fs(fs, provider, &slot_key) == Some(expected)
}

/// Returns `true` when any persisted Tier B slot in `last-snapshot.json` has been invalidated.
#[must_use]
pub(crate) fn has_slot_epoch_mismatch_for_snapshot(
    fs: &dyn FileSystem,
    slot_gens: &[CachedTierBSlotGen],
) -> bool {
    slot_gens.iter().any(|g| {
        !slot_epoch_matches_fs(fs, g.provider_id, &g.account_label, g.region, g.slot_epoch)
    })
}

fn ensure_missing_cache_pace_dir(cache_pace_dir: &Path) -> Result<(), String> {
    if crate::fs_adapter::path_has_symlink_component(cache_pace_dir) {
        return Err("refusing to clean cache under symlink or non-directory path".to_owned());
    }
    let mut missing = Vec::new();
    let mut cur = cache_pace_dir;
    while !cur.exists() {
        let Some(name) = cur.file_name().and_then(|n| n.to_str()) else {
            return Err("invalid cache directory path".to_owned());
        };
        missing.push(name);
        let Some(parent) = cur.parent() else {
            return Err("invalid cache directory path".to_owned());
        };
        cur = parent;
    }
    missing.reverse();
    ensure_real_subdirs(cur, &missing).map(|_| ())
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
    slot_key: String,
    versions: SlotVersions,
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

enum DiskMapLoad<M> {
    Missing,
    Loaded(M),
    Corrupt,
    IoError(String),
}

fn load_map_from_pace_dir<M: DeserializeOwned>(pace_dir: &Path, filename: &str) -> DiskMapLoad<M> {
    let file = match crate::fs_adapter::open_regular_file_nofollow(&pace_dir.join(filename)) {
        Ok(f) => f,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return DiskMapLoad::Missing,
        Err(err) => return DiskMapLoad::IoError(err.to_string()),
    };
    let mut bytes = Vec::new();
    let cap = u64::try_from(MAX_TIER_B_CACHE_BYTES).unwrap_or(65_536);
    if let Err(err) = std::io::Read::read_to_end(
        &mut std::io::Read::take(file, cap.saturating_add(1)),
        &mut bytes,
    ) {
        return DiskMapLoad::IoError(err.to_string());
    }
    if bytes.len() > MAX_TIER_B_CACHE_BYTES {
        return DiskMapLoad::Corrupt;
    }
    let Ok(raw) = std::str::from_utf8(&bytes) else {
        return DiskMapLoad::Corrupt;
    };
    serde_json::from_str::<M>(raw).map_or(DiskMapLoad::Corrupt, DiskMapLoad::Loaded)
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

/// Acquires `tier-b-cache.lock` under `<cache_root>/pace` without exposing lock file internals.
pub(crate) fn with_tier_b_cache_lock<T, F>(cache_root: &Path, op: F) -> Result<T, String>
where
    F: FnOnce(&Path) -> Result<T, String>,
{
    with_cache_lock(cache_root, op)
}

type DeferredUnauthKey = (Option<PathBuf>, ProviderId, String);

#[derive(Debug, Clone, Serialize, Deserialize)]
struct UnauthTombstoneFile {
    schema_version: u32,
    slot_key: String,
    backoff: ApiBackoffState,
    purge_until_unix: u64,
    #[serde(default)]
    rejected_up_to_unauth_seq: u64,
}

#[derive(Debug, Clone)]
struct PendingUnauth {
    backoff: ApiBackoffState,
    active_backoff: bool,
    rejected_up_to_unauth_seq: u64,
}

fn unauth_tombstone_filename(provider: ProviderId, slot_key: &str) -> String {
    let digest = hash_cred_generation(provider.cli_slug(), slot_key.as_bytes());
    let short = digest.get(..16).unwrap_or(&digest);
    format!("{}-unauth-{short}.json", provider.cli_slug())
}

type DeferredUnauthEntry = (ApiBackoffState, u64, u64);

fn deferred_unauth_map() -> &'static Mutex<BTreeMap<DeferredUnauthKey, DeferredUnauthEntry>> {
    static MAP: OnceLock<Mutex<BTreeMap<DeferredUnauthKey, DeferredUnauthEntry>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(BTreeMap::new()))
}

enum PendingUnauthEval {
    Matched(PendingUnauth),
    Unmatched,
    ExpiredOrCorrupt,
}

fn evaluate_pending_unauth(
    backoff: ApiBackoffState,
    purge_until_unix: u64,
    rejected_up_to_unauth_seq: u64,
    expected_fp: Option<&str>,
    obs_ts: Option<u64>,
    now_secs: u64,
) -> PendingUnauthEval {
    let max_purge = backoff
        .written_at_unix
        .saturating_add(TIER_B_GRACE_TTL_SECS)
        .saturating_add(TIER_B_FUTURE_SKEW_SECS);
    if now_secs > purge_until_unix || purge_until_unix > max_purge {
        return PendingUnauthEval::ExpiredOrCorrupt;
    }
    if backoff.written_at_unix > now_secs.saturating_add(TIER_B_FUTURE_SKEW_SECS) {
        // Never treat future skew as expiry or delete a newer tombstone from a stale clock.
        return PendingUnauthEval::Unmatched;
    }
    if let Some(fp) = expected_fp {
        if backoff.cred_fingerprint.as_deref() != Some(fp) {
            return PendingUnauthEval::Unmatched;
        }
    } else if obs_ts.is_some_and(|obs| obs > backoff.written_at_unix) {
        return PendingUnauthEval::Unmatched;
    }
    let active_backoff = is_valid_active_backoff(&backoff, now_secs);
    PendingUnauthEval::Matched(PendingUnauth {
        backoff,
        active_backoff,
        rejected_up_to_unauth_seq,
    })
}

fn fs_cache_root(fs: &dyn FileSystem) -> Option<PathBuf> {
    fs.cache_dir()
        .map(PathBuf::from)
        .or_else(|| fs.home_dir().map(|h| PathBuf::from(h).join(".cache")))
}

fn record_in_process_unauth(
    scope_root: Option<&Path>,
    provider: ProviderId,
    slot_key: &str,
    backoff: &ApiBackoffState,
    rejected_up_to_unauth_seq: u64,
) {
    let purge_until_unix = backoff
        .written_at_unix
        .saturating_add(TIER_B_GRACE_TTL_SECS)
        .saturating_add(TIER_B_FUTURE_SKEW_SECS);
    let key = (
        scope_root.map(Path::to_path_buf),
        provider,
        slot_key.to_owned(),
    );
    if let Ok(mut guard) = deferred_unauth_map().lock() {
        let keep_existing = guard.get(&key).is_some_and(|(existing, purge_until, seq)| {
            existing.cred_fingerprint == backoff.cred_fingerprint
                && *purge_until >= backoff.written_at_unix
                && (existing.written_at_unix > backoff.written_at_unix
                    || *seq > rejected_up_to_unauth_seq)
        });
        if !keep_existing {
            guard.insert(
                key,
                (backoff.clone(), purge_until_unix, rejected_up_to_unauth_seq),
            );
        }
    }
}

fn record_incomplete_unauth_cleanup(
    cache_root: Option<&Path>,
    provider: ProviderId,
    slot_key: &str,
    backoff: &ApiBackoffState,
    rejected_up_to_unauth_seq: u64,
) {
    let purge_until_unix = backoff
        .written_at_unix
        .saturating_add(TIER_B_GRACE_TTL_SECS)
        .saturating_add(TIER_B_FUTURE_SKEW_SECS);
    let key = (
        cache_root.map(Path::to_path_buf),
        provider,
        slot_key.to_owned(),
    );
    if let Some(root) = cache_root {
        let pace_dir = root.join("pace");
        if crate::fs_adapter::check_real_dir_no_symlink_ancestors(&pace_dir).unwrap_or(false) {
            let filename = unauth_tombstone_filename(provider, slot_key);
            let keep_existing = read_tombstone_file(&pace_dir, &filename).is_some_and(|existing| {
                existing.schema_version == TIER_B_CACHE_SCHEMA_VERSION
                    && existing.slot_key == slot_key
                    && existing.backoff.cred_fingerprint == backoff.cred_fingerprint
                    && existing.purge_until_unix >= backoff.written_at_unix
                    && (existing.backoff.written_at_unix > backoff.written_at_unix
                        || existing.rejected_up_to_unauth_seq > rejected_up_to_unauth_seq)
            });
            if keep_existing {
                return;
            }
            let tombstone = UnauthTombstoneFile {
                schema_version: TIER_B_CACHE_SCHEMA_VERSION,
                slot_key: slot_key.to_owned(),
                backoff: backoff.clone(),
                purge_until_unix,
                rejected_up_to_unauth_seq,
            };
            let wrote_disk =
                write_json_bounded_nofollow(&pace_dir, &filename, &tombstone).is_ok_and(|w| w);
            if wrote_disk {
                if let Ok(mut guard) = deferred_unauth_map().lock() {
                    guard.remove(&key);
                }
                return;
            }
        }
    }
    record_in_process_unauth(
        cache_root,
        provider,
        slot_key,
        backoff,
        rejected_up_to_unauth_seq,
    );
}

fn read_tombstone_file(pace_dir: &Path, filename: &str) -> Option<UnauthTombstoneFile> {
    let path = pace_dir.join(filename);
    let file = crate::fs_adapter::open_regular_file_nofollow(&path).ok()?;
    let mut bytes = Vec::new();
    let limit = u64::try_from(MAX_TIER_B_CACHE_BYTES.saturating_add(1)).unwrap_or(u64::MAX);
    std::io::Read::read_to_end(&mut std::io::Read::take(file, limit), &mut bytes).ok()?;
    if bytes.len() > MAX_TIER_B_CACHE_BYTES {
        return None;
    }
    serde_json::from_slice::<UnauthTombstoneFile>(&bytes).ok()
}

fn load_pending_unauth_readonly(
    cache_root: Option<&Path>,
    provider: ProviderId,
    slot_key: &str,
    expected_fp: Option<&str>,
    obs_ts: Option<u64>,
    now_secs: u64,
) -> Option<PendingUnauth> {
    let key = (
        cache_root.map(Path::to_path_buf),
        provider,
        slot_key.to_owned(),
    );
    if let Ok(guard) = deferred_unauth_map().lock()
        && let Some((state, purge_until, rej_seq)) = guard.get(&key).cloned()
    {
        let eval =
            evaluate_pending_unauth(state, purge_until, rej_seq, expected_fp, obs_ts, now_secs);
        drop(guard);
        if let PendingUnauthEval::Matched(pending) = eval {
            return Some(pending);
        }
    }
    let root = cache_root?;
    let pace_dir = root.join("pace");
    if !crate::fs_adapter::check_real_dir_no_symlink_ancestors(&pace_dir).unwrap_or(false) {
        return None;
    }
    let filename = unauth_tombstone_filename(provider, slot_key);
    let tombstone = read_tombstone_file(&pace_dir, &filename)?;
    if tombstone.schema_version != TIER_B_CACHE_SCHEMA_VERSION || tombstone.slot_key != slot_key {
        return None;
    }
    match evaluate_pending_unauth(
        tombstone.backoff,
        tombstone.purge_until_unix,
        tombstone.rejected_up_to_unauth_seq,
        expected_fp,
        obs_ts,
        now_secs,
    ) {
        PendingUnauthEval::Matched(pending) => Some(pending),
        PendingUnauthEval::Unmatched | PendingUnauthEval::ExpiredOrCorrupt => None,
    }
}

fn load_pending_unauth_locked(
    pace_dir: &Path,
    cache_root: Option<&Path>,
    provider: ProviderId,
    slot_key: &str,
    expected_fp: Option<&str>,
    now_secs: u64,
) -> Option<PendingUnauth> {
    let key = (
        cache_root.map(Path::to_path_buf),
        provider,
        slot_key.to_owned(),
    );
    if let Ok(mut guard) = deferred_unauth_map().lock()
        && let Some((state, purge_until, rej_seq)) = guard.get(&key).cloned()
    {
        match evaluate_pending_unauth(state, purge_until, rej_seq, expected_fp, None, now_secs) {
            PendingUnauthEval::Matched(pending) => return Some(pending),
            PendingUnauthEval::ExpiredOrCorrupt => {
                guard.remove(&key);
            }
            PendingUnauthEval::Unmatched => {}
        }
    }
    let filename = unauth_tombstone_filename(provider, slot_key);
    let tombstone = read_tombstone_file(pace_dir, &filename)?;
    if tombstone.schema_version != TIER_B_CACHE_SCHEMA_VERSION || tombstone.slot_key != slot_key {
        return None;
    }
    match evaluate_pending_unauth(
        tombstone.backoff,
        tombstone.purge_until_unix,
        tombstone.rejected_up_to_unauth_seq,
        expected_fp,
        None,
        now_secs,
    ) {
        PendingUnauthEval::Matched(pending) => Some(pending),
        PendingUnauthEval::ExpiredOrCorrupt => {
            let _ = fs::remove_file(pace_dir.join(filename));
            None
        }
        PendingUnauthEval::Unmatched => None,
    }
}

fn clear_in_process_unauth_if_fp(
    scope_root: Option<&Path>,
    provider: ProviderId,
    slot_key: &str,
    cred_fp: &str,
) {
    let key = (
        scope_root.map(Path::to_path_buf),
        provider,
        slot_key.to_owned(),
    );
    if let Ok(mut guard) = deferred_unauth_map().lock()
        && guard
            .get(&key)
            .is_some_and(|(s, _, _)| s.cred_fingerprint.as_deref() == Some(cred_fp))
    {
        guard.remove(&key);
    }
}

fn clear_pending_unauth_if_fp(
    cache_root: Option<&Path>,
    provider: ProviderId,
    slot_key: &str,
    cred_fp: &str,
) {
    clear_in_process_unauth_if_fp(cache_root, provider, slot_key, cred_fp);
    let Some(root) = cache_root else {
        return;
    };
    let pace_dir = root.join("pace");
    if !crate::fs_adapter::check_real_dir_no_symlink_ancestors(&pace_dir).unwrap_or(false) {
        return;
    }
    let filename = unauth_tombstone_filename(provider, slot_key);
    let path = pace_dir.join(&filename);
    if !path.exists() {
        return;
    }
    let should_remove = read_tombstone_file(&pace_dir, &filename).is_none_or(|t| {
        t.schema_version != TIER_B_CACHE_SCHEMA_VERSION
            || t.slot_key != slot_key
            || t.backoff.cred_fingerprint.as_deref() == Some(cred_fp)
    });
    if should_remove {
        let _ = fs::remove_file(path);
    }
}

fn clear_deferred_unauth(cache_root: Option<&Path>, provider: ProviderId, slot_key: &str) {
    if let Ok(mut guard) = deferred_unauth_map().lock() {
        guard.remove(&(
            cache_root.map(Path::to_path_buf),
            provider,
            slot_key.to_owned(),
        ));
    }
}

/// Non-secret credential-generation binding persisted with `last-snapshot.json` for exact
/// ambient unauthorized backoff validation without leaking key material.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct CachedTierBSlotGen {
    pub(crate) provider_id: ProviderId,
    pub(crate) account_label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) region: Option<ApiRegion>,
    pub(crate) cred_fingerprint: String,
    #[serde(default)]
    pub(crate) slot_epoch: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) fetched_at_unix_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) publish_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) unauth_seq: Option<u64>,
    #[serde(default)]
    pub(crate) balance_cache_schema: u32,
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
pub(super) fn with_first_window_reset(
    mut snap: ProviderSnapshot,
    resets_at: Option<u64>,
) -> ProviderSnapshot {
    if let Some(ts) = resets_at
        && let ProviderState::Active { windows, .. } = &mut snap.state
        && let Some(first) = windows.first_mut()
    {
        first.resets_at_unix_secs = Some(ts);
    }
    snap
}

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
    if state.written_at_unix > state.retry_after_unix {
        return false;
    }
    if state.retry_after_unix <= now_secs {
        return false;
    }
    state.retry_after_unix.saturating_sub(state.written_at_unix) <= max_ttl
        && state.retry_after_unix
            <= now_secs.saturating_add(max_ttl.saturating_add(TIER_B_FUTURE_SKEW_SECS))
}

fn extract_eligible_slot<T>(
    mut file: BalanceCacheFile<T>,
    slot_key: &str,
    cred_fp: &str,
    current_unauth_seq: u64,
    now_secs: u64,
    max_age_secs: u64,
) -> Option<CachedBalanceSlot<T>> {
    if file.schema_version != TIER_B_BALANCE_CACHE_SCHEMA_VERSION {
        return None;
    }
    let slot = file.slots.remove(slot_key)?;
    if slot.cred_fingerprint != cred_fp
        || slot.unauth_seq < current_unauth_seq
        || slot.fetched_at_unix_secs > now_secs.saturating_add(TIER_B_FUTURE_SKEW_SECS)
        || now_secs.saturating_sub(slot.fetched_at_unix_secs) > max_age_secs
    {
        return None;
    }
    Some(slot)
}

fn load_cached_slot<T: DeserializeOwned>(
    fs: &dyn FileSystem,
    provider: ProviderId,
    slot_key: &str,
    cred_fp: &str,
    now_secs: u64,
    max_age_secs: u64,
) -> Option<CachedBalanceSlot<T>> {
    let [balance_file, _] = provider_balance_cache_files(provider)?;
    let current_unauth_seq = load_slot_epochs_only_from_fs(fs, provider, slot_key)?.unauth_seq;
    let file: BalanceCacheFile<T> = load_map_from_fs(fs, balance_file)?;
    extract_eligible_slot(
        file,
        slot_key,
        cred_fp,
        current_unauth_seq,
        now_secs,
        max_age_secs,
    )
}

fn evict_balance_slot_payload<T>(map: &mut BalanceCacheFile<T>, key: &str) {
    let slot_seq = map.slots.remove(key).map_or(0, |v| v.publish_seq);
    if slot_seq > 0 {
        map.slot_publish_seqs
            .entry(key.to_owned())
            .and_modify(|s| *s = (*s).max(slot_seq))
            .or_insert(slot_seq);
    }
}

fn evict_balance_slot_with_floor<T>(map: &mut BalanceCacheFile<T>, key: &str) {
    let slot_seq = map.slots.remove(key).map_or(0, |v| v.publish_seq);
    let tracked = map.slot_publish_seqs.remove(key).unwrap_or(0);
    map.evicted_publish_floor = map.evicted_publish_floor.max(tracked.max(slot_seq));
}

fn evict_oldest_seq_only<T>(map: &mut BalanceCacheFile<T>, protected_key: Option<&str>) -> bool {
    let Some(drop_key) = map
        .slot_publish_seqs
        .iter()
        .filter(|(k, _)| Some(k.as_str()) != protected_key && !map.slots.contains_key(*k))
        .min_by_key(|(_, seq)| **seq)
        .map(|(k, _)| k.clone())
    else {
        return false;
    };
    if let Some(seq) = map.slot_publish_seqs.remove(&drop_key) {
        map.evicted_publish_floor = map.evicted_publish_floor.max(seq);
    }
    true
}

fn trim_and_write_balance_map<T: Serialize>(
    pace_dir: &Path,
    balance_file: &str,
    map: &mut BalanceCacheFile<T>,
    protected_key: Option<&str>,
) -> bool {
    while map.slots.len() > MAX_AUTH_INDEX_ENTRIES {
        let Some(oldest_key) = map
            .slots
            .iter()
            .filter(|(k, _)| Some(k.as_str()) != protected_key)
            .min_by_key(|(_, v)| (v.fetched_at_unix_secs, v.publish_seq))
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        evict_balance_slot_payload(map, &oldest_key);
    }
    while map.slot_publish_seqs.len() > MAX_SLOT_EPOCH_ENTRIES {
        if !evict_oldest_seq_only(map, protected_key) {
            let Some(oldest_key) = map
                .slot_publish_seqs
                .iter()
                .filter(|(k, _)| Some(k.as_str()) != protected_key)
                .min_by_key(|(_, seq)| **seq)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            evict_balance_slot_with_floor(map, &oldest_key);
        }
    }
    loop {
        if let Ok(len) = serde_json::to_string(map).map(|s| s.len())
            && len <= MAX_TIER_B_CACHE_BYTES
        {
            return write_json_bounded_nofollow(pace_dir, balance_file, map).is_ok_and(|w| w);
        }
        let Some(evict_key) = map
            .slots
            .iter()
            .filter(|(k, _)| Some(k.as_str()) != protected_key)
            .min_by_key(|(_, v)| (v.fetched_at_unix_secs, v.publish_seq))
            .map(|(k, _)| k.clone())
        else {
            if evict_oldest_seq_only(map, protected_key) {
                continue;
            }
            return false;
        };
        evict_balance_slot_payload(map, &evict_key);
    }
}

fn load_cached_slot_locked<T: DeserializeOwned>(
    pace_dir: &Path,
    balance_file: &str,
    slot_key: &str,
    cred_fp: &str,
    current_unauth_seq: u64,
    now_secs: u64,
    max_age_secs: u64,
) -> Option<CachedBalanceSlot<T>> {
    let DiskMapLoad::Loaded(file) =
        load_map_from_pace_dir::<BalanceCacheFile<T>>(pace_dir, balance_file)
    else {
        return None;
    };
    extract_eligible_slot(
        file,
        slot_key,
        cred_fp,
        current_unauth_seq,
        now_secs,
        max_age_secs,
    )
}

fn save_cached_slot_locked<T: Serialize + DeserializeOwned>(
    pace_dir: &Path,
    balance_file: &str,
    slot_key: &str,
    entry: CachedBalanceSlot<T>,
    now_secs: u64,
) -> bool {
    let mut map = match load_map_from_pace_dir::<BalanceCacheFile<T>>(pace_dir, balance_file) {
        DiskMapLoad::Loaded(m) if m.schema_version == TIER_B_BALANCE_CACHE_SCHEMA_VERSION => m,
        DiskMapLoad::Missing | DiskMapLoad::Corrupt | DiskMapLoad::Loaded(_) => BalanceCacheFile {
            schema_version: TIER_B_BALANCE_CACHE_SCHEMA_VERSION,
            slots: BTreeMap::new(),
            slot_publish_seqs: BTreeMap::new(),
            evicted_publish_floor: 0,
        },
        DiskMapLoad::IoError(_) => return false,
    };
    let max_future = now_secs.saturating_add(TIER_B_FUTURE_SKEW_SECS);
    if map.slots.get(slot_key).is_some_and(|existing| {
        let existing_eligible = existing.fetched_at_unix_secs <= max_future
            && now_secs.saturating_sub(existing.fetched_at_unix_secs)
                <= TIER_B_CACHE_RETENTION_SECS;
        existing_eligible
            && existing.cred_fingerprint == entry.cred_fingerprint
            && (existing.fetched_at_unix_secs > entry.fetched_at_unix_secs
                || (existing.fetched_at_unix_secs == entry.fetched_at_unix_secs
                    && existing.publish_seq > entry.publish_seq))
    }) {
        return false;
    }
    let expired_keys: Vec<String> = map
        .slots
        .iter()
        .filter(|(_, v)| {
            v.fetched_at_unix_secs > max_future
                || now_secs.saturating_sub(v.fetched_at_unix_secs) > TIER_B_CACHE_RETENTION_SECS
        })
        .map(|(k, _)| k.clone())
        .collect();
    for k in expired_keys {
        evict_balance_slot_payload(&mut map, &k);
    }
    let entry_seq = entry.publish_seq;
    map.slot_publish_seqs
        .entry(slot_key.to_owned())
        .and_modify(|s| *s = (*s).max(entry_seq))
        .or_insert(entry_seq);
    map.slots.insert(slot_key.to_owned(), entry);
    trim_and_write_balance_map(pace_dir, balance_file, &mut map, Some(slot_key))
}

#[cfg(test)]
fn save_cached_slot<T: Serialize + DeserializeOwned>(
    cache_root: &Path,
    balance_file: &str,
    slot_key: &str,
    entry: CachedBalanceSlot<T>,
    now_secs: u64,
) {
    let _ = with_cache_lock(cache_root, |pace_dir| {
        save_cached_slot_locked(pace_dir, balance_file, slot_key, entry, now_secs);
        Ok(())
    });
}

fn remove_cached_slot_if_fp_and_unauth_locked(
    pace_dir: &Path,
    provider: ProviderId,
    balance_file: &str,
    slot_key: &str,
    cred_fp: &str,
    max_unauth_seq: Option<u64>,
) -> (bool, bool) {
    let mut map =
        match load_map_from_pace_dir::<BalanceCacheFile<serde_json::Value>>(pace_dir, balance_file)
        {
            DiskMapLoad::Loaded(m) if m.schema_version == TIER_B_BALANCE_CACHE_SCHEMA_VERSION => m,
            DiskMapLoad::Missing | DiskMapLoad::Corrupt | DiskMapLoad::Loaded(_) => {
                return (true, false);
            }
            DiskMapLoad::IoError(_) => return (false, false),
        };
    let should_remove = map.slots.get(slot_key).is_some_and(|v| {
        v.cred_fingerprint == cred_fp && max_unauth_seq.is_none_or(|max_u| v.unauth_seq <= max_u)
    });
    if !should_remove {
        return (true, false);
    }
    evict_balance_slot_payload(&mut map, slot_key);
    if map.slots.is_empty() {
        let floor = balance_file_publish_floor(&map);
        if !raise_provider_publish_floor_locked(pace_dir, provider, floor) {
            return (false, false);
        }
        let ok = match fs::remove_file(pace_dir.join(balance_file)) {
            Ok(()) => true,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
            Err(_) => false,
        };
        (ok, ok)
    } else {
        let ok = trim_and_write_balance_map(pace_dir, balance_file, &mut map, None);
        (ok, ok)
    }
}

fn has_newer_unauth_backoff_locked(
    pace_dir: &Path,
    backoff_file: &str,
    slot_key: &str,
    cred_fp: &str,
    fetch_started_at: u64,
) -> bool {
    let DiskMapLoad::Loaded(map) = load_map_from_pace_dir::<BackoffMapFile>(pace_dir, backoff_file)
    else {
        return false;
    };
    map.schema_version == TIER_B_CACHE_SCHEMA_VERSION
        && map.slots.get(slot_key).is_some_and(|state| {
            state.reason == BACKOFF_REASON_UNAUTHORIZED
                && state.cred_fingerprint.as_deref() == Some(cred_fp)
                && state.written_at_unix >= fetch_started_at
        })
}

fn find_active_unauth_backoff_locked(
    pace_dir: &Path,
    backoff_file: &str,
    slot_key: &str,
    cred_fp: &str,
    now_secs: u64,
) -> Option<ApiBackoffState> {
    let DiskMapLoad::Loaded(map) = load_map_from_pace_dir::<BackoffMapFile>(pace_dir, backoff_file)
    else {
        return None;
    };
    if map.schema_version != TIER_B_CACHE_SCHEMA_VERSION {
        return None;
    }
    let state = map.slots.get(slot_key)?;
    if state.reason == BACKOFF_REASON_UNAUTHORIZED
        && state.cred_fingerprint.as_deref() == Some(cred_fp)
        && is_valid_active_backoff(state, now_secs)
    {
        Some(state.clone())
    } else {
        None
    }
}

fn load_host_curl_missing_backoff(fs: &dyn FileSystem, now_secs: u64) -> Option<ApiBackoffState> {
    let state: ApiBackoffState = load_map_from_fs(fs, HOST_CURL_MISSING_BACKOFF_FILE)?;
    if state.reason != BACKOFF_REASON_CURL_MISSING {
        return None;
    }
    is_valid_active_backoff(&state, now_secs).then_some(state)
}

#[cfg(test)]
pub(crate) fn save_slot_backoff_for_test(
    cache_root: &Path,
    backoff_file: &str,
    slot_key: &str,
    cred_fp: &str,
    written_at_unix: u64,
    retry_after_unix: u64,
) {
    save_slot_backoff(
        cache_root,
        backoff_file,
        slot_key,
        ApiBackoffState {
            retry_after_unix,
            written_at_unix,
            cred_fingerprint: Some(cred_fp.to_owned()),
            reason: BACKOFF_REASON_UNAUTHORIZED.to_owned(),
        },
        written_at_unix,
    );
}

#[cfg(test)]
fn save_host_curl_missing_backoff(cache_root: &Path, state: &ApiBackoffState) {
    let _ = with_cache_lock(cache_root, |pace_dir| {
        let _ = write_json_bounded_nofollow(pace_dir, HOST_CURL_MISSING_BACKOFF_FILE, state);
        Ok(())
    });
}

/// Returns an active validated `unauthorized` backoff entry matching the exact slot key
/// (`<account>` or `<account>:<region>` for Kimi), constrained to `expected_fp` when known or
/// `written_at_unix >= obs_ts` otherwise so stale rejections never affect newer credentials or
/// opposite Kimi regions.
#[cfg(test)]
#[must_use]
pub(crate) fn find_active_unauth_backoff_for_slot(
    fs: &dyn FileSystem,
    provider: ProviderId,
    account_label: &str,
    region: Option<ApiRegion>,
    expected_fp: Option<&str>,
    obs_ts: Option<u64>,
    now_secs: u64,
) -> Option<(RefreshAttempt, String)> {
    let slot_key = tier_b_cache_slot_key(provider, account_label, region);
    let cache_root = fs
        .cache_dir()
        .map(PathBuf::from)
        .or_else(|| fs.home_dir().map(|h| PathBuf::from(h).join(".cache")));
    if let Some(pending) = load_pending_unauth_readonly(
        cache_root.as_deref(),
        provider,
        &slot_key,
        expected_fp,
        obs_ts,
        now_secs,
    ) && pending.active_backoff
    {
        return Some(attempt_from_backoff(&pending.backoff, provider));
    }
    let [_, backoff_file] = provider_balance_cache_files(provider)?;
    let map: BackoffMapFile = load_map_from_fs(fs, backoff_file)?;
    if map.schema_version != TIER_B_CACHE_SCHEMA_VERSION {
        return None;
    }
    let state = map.slots.get(&slot_key)?;
    if state.reason != BACKOFF_REASON_UNAUTHORIZED || !is_valid_active_backoff(state, now_secs) {
        return None;
    }
    if let Some(fp) = expected_fp {
        if state.cred_fingerprint.as_deref() != Some(fp) {
            return None;
        }
    } else if state.written_at_unix < obs_ts.unwrap_or(0) {
        return None;
    }
    Some(attempt_from_backoff(state, provider))
}

/// Result of validating a Tier B slot against unauthorized backoffs, tombstones, and disk cache.
#[derive(Debug, Clone)]
pub(crate) enum TierBSlotValidity {
    Valid,
    ActiveUnauth(RefreshAttempt, String),
    PurgedOrRejected(Option<(RefreshAttempt, String)>),
    SupersededByNewer,
}

/// Inputs for [`validate_tier_b_slot_state`].
pub(crate) struct TierBSlotCheck<'a> {
    pub(crate) provider: ProviderId,
    pub(crate) account_label: &'a str,
    pub(crate) region: Option<ApiRegion>,
    pub(crate) expected_fp: Option<&'a str>,
    pub(crate) balance_observed_at: Option<u64>,
    pub(crate) balance_publish_seq: Option<u64>,
    pub(crate) pre_unauth_seq: Option<u64>,
    pub(crate) fallback_obs_ts: u64,
    pub(crate) now_secs: u64,
}

/// Validates a Tier B slot against active/expired unauthorized rejections, pending tombstones,
/// purged cache slots, and strictly newer cached observations.
#[must_use]
pub(crate) fn validate_tier_b_slot_state(
    fs: &dyn FileSystem,
    check: &TierBSlotCheck<'_>,
) -> TierBSlotValidity {
    let slot_key = tier_b_cache_slot_key(check.provider, check.account_label, check.region);
    let cache_root = fs
        .cache_dir()
        .map(PathBuf::from)
        .or_else(|| fs.home_dir().map(|h| PathBuf::from(h).join(".cache")));
    let obs_ts = check.balance_observed_at.unwrap_or(check.fallback_obs_ts);
    if let Some(pending) = load_pending_unauth_readonly(
        cache_root.as_deref(),
        check.provider,
        &slot_key,
        check.expected_fp,
        Some(obs_ts),
        check.now_secs,
    ) {
        let info = attempt_from_backoff(&pending.backoff, check.provider);
        return if pending.active_backoff {
            TierBSlotValidity::ActiveUnauth(info.0, info.1)
        } else {
            TierBSlotValidity::PurgedOrRejected(Some(info))
        };
    }
    let Some([balance_file, backoff_file]) = provider_balance_cache_files(check.provider) else {
        return TierBSlotValidity::Valid;
    };
    if let Some(map) = load_map_from_fs::<BackoffMapFile>(fs, backoff_file)
        && map.schema_version == TIER_B_CACHE_SCHEMA_VERSION
        && let Some(state) = map.slots.get(&slot_key)
        && state.reason == BACKOFF_REASON_UNAUTHORIZED
        && check.expected_fp.map_or_else(
            || state.written_at_unix >= obs_ts,
            |fp| state.cred_fingerprint.as_deref() == Some(fp),
        )
    {
        let info = attempt_from_backoff(state, check.provider);
        if is_valid_active_backoff(state, check.now_secs) {
            return TierBSlotValidity::ActiveUnauth(info.0, info.1);
        }
        if state.written_at_unix >= obs_ts {
            return TierBSlotValidity::PurgedOrRejected(Some(info));
        }
    }
    let bal_slot = if let (Some(fp), Some(bal_ts)) = (check.expected_fp, check.balance_observed_at)
    {
        Some((
            fp,
            bal_ts,
            load_map_from_fs::<BalanceCacheFile<serde_json::Value>>(fs, balance_file),
        ))
    } else {
        None
    };
    let disk_versions = load_slot_epochs_only_from_fs(fs, check.provider, &slot_key);
    if let Some(expected_unauth) = check.pre_unauth_seq
        && disk_versions.is_none_or(|v| v.unauth_seq > expected_unauth)
    {
        return TierBSlotValidity::PurgedOrRejected(None);
    }
    if let Some((fp, bal_ts, loaded_map)) = bal_slot {
        let Some(bal_map) = loaded_map else {
            return TierBSlotValidity::PurgedOrRejected(None);
        };
        if bal_map.schema_version != TIER_B_BALANCE_CACHE_SCHEMA_VERSION {
            return TierBSlotValidity::PurgedOrRejected(None);
        }
        let Some(slot) = bal_map.slots.get(&slot_key) else {
            return TierBSlotValidity::PurgedOrRejected(None);
        };
        if slot.cred_fingerprint != fp {
            return TierBSlotValidity::PurgedOrRejected(None);
        }
        if disk_versions.is_none_or(|v| slot.unauth_seq < v.unauth_seq) {
            return TierBSlotValidity::PurgedOrRejected(None);
        }
        let superseded_by_seq = check
            .balance_publish_seq
            .is_some_and(|my_seq| slot.publish_seq > my_seq);
        if slot.fetched_at_unix_secs > bal_ts || superseded_by_seq {
            return TierBSlotValidity::SupersededByNewer;
        }
        if bal_ts > check.now_secs.saturating_add(TIER_B_FUTURE_SKEW_SECS) {
            return TierBSlotValidity::PurgedOrRejected(None);
        }
    }
    TierBSlotValidity::Valid
}

/// Returns `true` when a strictly newer, currently eligible Tier B balance reading exists on disk
/// for `(provider, account_label, region)` compared to `(pre_floor, pre_slot_seq)`.
#[must_use]
pub(crate) fn has_newer_valid_balance_published_since(
    fs: &dyn FileSystem,
    provider: ProviderId,
    account_label: &str,
    region: Option<ApiRegion>,
    pre_floor: u64,
    pre_slot_seq: Option<u64>,
    now_secs: u64,
) -> bool {
    let slot_key = tier_b_cache_slot_key(provider, account_label, region);
    let Some([balance_file, backoff_file]) = provider_balance_cache_files(provider) else {
        return false;
    };
    let Some(mut disk) = load_slot_epochs_only_from_fs(fs, provider, &slot_key) else {
        return false;
    };
    let Some((bal_evicted, bal_peak, bal_slot_seq)) =
        load_balance_publish_seq_from_fs(fs, provider, &slot_key)
    else {
        return false;
    };
    disk.evicted_floor = disk.evicted_floor.max(bal_evicted);
    disk.max_publish_seq = disk.max_publish_seq.max(bal_peak);
    disk.slot_publish_seq = bal_slot_seq;
    let pre = SlotVersions {
        slot_epoch: 0,
        evicted_floor: pre_floor,
        max_publish_seq: pre_floor,
        slot_publish_seq: pre_slot_seq,
        unauth_seq: 0,
    };
    if !slot_publish_seq_advanced(pre, disk) {
        return false;
    }
    let Some(bal_map) = load_map_from_fs::<BalanceCacheFile<serde_json::Value>>(fs, balance_file)
    else {
        return false;
    };
    if bal_map.schema_version != TIER_B_BALANCE_CACHE_SCHEMA_VERSION {
        return false;
    }
    let Some(slot) = bal_map.slots.get(&slot_key) else {
        return false;
    };
    if slot.unauth_seq < disk.unauth_seq
        || slot.fetched_at_unix_secs > now_secs.saturating_add(TIER_B_FUTURE_SKEW_SECS)
        || now_secs.saturating_sub(slot.fetched_at_unix_secs) > TIER_B_GRACE_TTL_SECS
    {
        return false;
    }
    let cache_root = fs
        .cache_dir()
        .map(PathBuf::from)
        .or_else(|| fs.home_dir().map(|h| PathBuf::from(h).join(".cache")));
    if load_pending_unauth_readonly(
        cache_root.as_deref(),
        provider,
        &slot_key,
        Some(&slot.cred_fingerprint),
        Some(slot.fetched_at_unix_secs),
        now_secs,
    )
    .is_some()
    {
        return false;
    }
    !load_map_from_fs::<BackoffMapFile>(fs, backoff_file).is_some_and(|map| {
        map.schema_version == TIER_B_CACHE_SCHEMA_VERSION
            && map.slots.get(&slot_key).is_some_and(|state| {
                state.reason == BACKOFF_REASON_UNAUTHORIZED
                    && state.cred_fingerprint.as_deref() == Some(slot.cred_fingerprint.as_str())
                    && is_valid_active_backoff(state, now_secs)
            })
    })
}

/// Returns `true` when any active configured Tier B provider account in `snapshot` has an active
/// or expired newer `unauthorized` backoff, pending cleanup tombstone, purged balance slot, or
/// strictly newer cached balance reading.
#[must_use]
pub(crate) fn has_invalidated_tier_b_slot_for_snapshot(
    fs: &dyn FileSystem,
    snapshot: &pace_core::DashboardSnapshot,
    slot_gens: &[CachedTierBSlotGen],
    now_secs: u64,
) -> bool {
    let live_idx = match crate::secret_store::load_auth_index(fs) {
        AuthIndexLoad::Loaded(idx) => Some(idx),
        AuthIndexLoad::Missing | AuthIndexLoad::Corrupt(_) => None,
    };
    snapshot.providers.iter().any(|p| {
        if !matches!(p.state, ProviderState::Active { .. }) {
            return false;
        }
        let Some(acct) = p.account_label.as_ref() else {
            return false;
        };
        let fallback_obs_ts =
            pace_core::provider_min_observed_ts(p, snapshot.captured_at_unix_secs);
        if let Some(slot_gen) = slot_gens
            .iter()
            .find(|g| g.provider_id == p.id && g.account_label == acct.as_str())
        {
            if slot_gen.balance_cache_schema != TIER_B_BALANCE_CACHE_SCHEMA_VERSION {
                return true;
            }
            return !matches!(
                validate_tier_b_slot_state(
                    fs,
                    &TierBSlotCheck {
                        provider: p.id,
                        account_label: acct.as_str(),
                        region: slot_gen.region,
                        expected_fp: Some(slot_gen.cred_fingerprint.as_str()),
                        balance_observed_at: slot_gen.fetched_at_unix_secs,
                        balance_publish_seq: slot_gen.publish_seq,
                        pre_unauth_seq: slot_gen.unauth_seq,
                        fallback_obs_ts,
                        now_secs,
                    },
                ),
                TierBSlotValidity::Valid
            );
        }
        live_idx.as_ref().is_some_and(|idx| {
            idx.entries
                .iter()
                .any(|e| e.provider_id == p.id && e.account_label == acct.as_str())
        })
    })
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
) -> bool {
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
            return write_json_bounded_nofollow(pace_dir, backoff_file, map).is_ok_and(|w| w);
        }
        let Some(evict_key) = map
            .slots
            .iter()
            .filter(|(k, _)| Some(k.as_str()) != protected_key)
            .min_by_key(|(_, v)| v.retry_after_unix)
            .map(|(k, _)| k.clone())
        else {
            return false;
        };
        map.slots.remove(&evict_key);
    }
}

fn save_slot_backoff_locked(
    pace_dir: &Path,
    backoff_file: &str,
    slot_key: &str,
    state: ApiBackoffState,
    now_secs: u64,
) -> bool {
    let mut map = match load_map_from_pace_dir::<BackoffMapFile>(pace_dir, backoff_file) {
        DiskMapLoad::Loaded(m) if m.schema_version == TIER_B_CACHE_SCHEMA_VERSION => m,
        DiskMapLoad::Missing | DiskMapLoad::Corrupt | DiskMapLoad::Loaded(_) => BackoffMapFile {
            schema_version: TIER_B_CACHE_SCHEMA_VERSION,
            slots: BTreeMap::new(),
        },
        DiskMapLoad::IoError(_) => return false,
    };
    map.slots
        .retain(|_, v| is_valid_active_backoff(v, now_secs));
    if state.reason != BACKOFF_REASON_UNAUTHORIZED
        && map.slots.get(slot_key).is_some_and(|existing| {
            existing.reason == BACKOFF_REASON_UNAUTHORIZED
                && is_valid_active_backoff(existing, now_secs)
                && existing.cred_fingerprint == state.cred_fingerprint
        })
    {
        return true;
    }
    map.slots.insert(slot_key.to_owned(), state);
    trim_and_write_backoff_map(pace_dir, backoff_file, &mut map, Some(slot_key))
}

#[cfg(test)]
fn save_slot_backoff(
    cache_root: &Path,
    backoff_file: &str,
    slot_key: &str,
    state: ApiBackoffState,
    now_secs: u64,
) {
    let _ = with_cache_lock(cache_root, |pace_dir| {
        save_slot_backoff_locked(pace_dir, backoff_file, slot_key, state, now_secs);
        Ok(())
    });
}

#[cfg(test)]
fn clear_slot_backoff(
    cache_root: &Path,
    backoff_file: &str,
    slot_key: &str,
    cred_fp: &str,
    fetch_started_at: u64,
    now_secs: u64,
) {
    let _ = with_cache_lock(cache_root, |pace_dir| {
        clear_slot_backoff_locked(
            pace_dir,
            backoff_file,
            slot_key,
            cred_fp,
            fetch_started_at,
            now_secs,
        );
        Ok(())
    });
}

fn clear_slot_backoff_locked(
    pace_dir: &Path,
    backoff_file: &str,
    slot_key: &str,
    cred_fp: &str,
    fetch_started_at: u64,
    now_secs: u64,
) {
    let mut map = match load_map_from_pace_dir::<BackoffMapFile>(pace_dir, backoff_file) {
        DiskMapLoad::Loaded(m) if m.schema_version == TIER_B_CACHE_SCHEMA_VERSION => m,
        DiskMapLoad::Missing
        | DiskMapLoad::Corrupt
        | DiskMapLoad::Loaded(_)
        | DiskMapLoad::IoError(_) => return,
    };
    let should_remove = map.slots.get(slot_key).is_some_and(|st| {
        st.retry_after_unix <= now_secs
            || (st.reason != BACKOFF_REASON_CURL_MISSING
                && st.cred_fingerprint.as_deref() == Some(cred_fp)
                && st.written_at_unix < fetch_started_at)
    });
    if !should_remove {
        return;
    }
    map.slots.remove(slot_key);
    map.slots
        .retain(|_, v| is_valid_active_backoff(v, now_secs));
    if map.slots.is_empty() {
        let _ = fs::remove_file(pace_dir.join(backoff_file));
    } else {
        trim_and_write_backoff_map(pace_dir, backoff_file, &mut map, None);
    }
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

fn invalidate_map_slots(
    pace_dir: &Path,
    provider: ProviderId,
    filename: &'static str,
    slot_keys: &[&str],
    removed: &mut Vec<&'static str>,
    failed: &mut Vec<String>,
    is_backoff: bool,
) {
    let path = pace_dir.join(filename);
    match fs::symlink_metadata(&path) {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
        Err(err) => {
            failed.push(format!("{filename}: {err}"));
            return;
        }
    }
    let key_matches = |k: &str| slot_keys.contains(&k);
    if is_backoff {
        let mut map = match load_map_from_pace_dir::<BackoffMapFile>(pace_dir, filename) {
            DiskMapLoad::Missing => return,
            DiskMapLoad::IoError(err) => {
                failed.push(format!("{filename}: {err}"));
                return;
            }
            DiskMapLoad::Loaded(m) if m.schema_version == TIER_B_CACHE_SCHEMA_VERSION => m,
            DiskMapLoad::Corrupt | DiskMapLoad::Loaded(_) => {
                remove_file_ignoring_missing(&path, filename, removed, failed);
                return;
            }
        };
        let before = map.slots.len();
        map.slots
            .retain(|k, v| !key_matches(k) || v.reason == BACKOFF_REASON_CURL_MISSING);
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
    let mut map =
        match load_map_from_pace_dir::<BalanceCacheFile<serde_json::Value>>(pace_dir, filename) {
            DiskMapLoad::Missing => return,
            DiskMapLoad::IoError(err) => {
                failed.push(format!("{filename}: {err}"));
                return;
            }
            DiskMapLoad::Loaded(m) if m.schema_version == TIER_B_BALANCE_CACHE_SCHEMA_VERSION => m,
            DiskMapLoad::Corrupt | DiskMapLoad::Loaded(_) => {
                remove_file_ignoring_missing(&path, filename, removed, failed);
                return;
            }
        };
    let to_remove: Vec<String> = map
        .slots
        .keys()
        .filter(|k| key_matches(k))
        .cloned()
        .collect();
    let changed = !to_remove.is_empty();
    for k in to_remove {
        evict_balance_slot_payload(&mut map, &k);
    }
    if map.slots.is_empty() {
        let floor = balance_file_publish_floor(&map);
        if !raise_provider_publish_floor_locked(pace_dir, provider, floor) {
            failed.push(format!(
                "{TIER_B_SLOT_EPOCHS_FILE}: failed to persist publish floor"
            ));
            return;
        }
        remove_file_ignoring_missing(&path, filename, removed, failed);
    } else if changed {
        match write_json_bounded_nofollow(pace_dir, filename, &map) {
            Ok(true) => removed.push(filename),
            Ok(false) => remove_file_ignoring_missing(&path, filename, removed, failed),
            Err(err) => failed.push(format!("{filename}: {err}")),
        }
    }
}

/// Invalidates `last-snapshot.json` and only the exact Tier B `slot_keys` cache entries.
///
/// Validates real non-symlink directories before unlinking anything, acquires
/// `tier-b-cache.lock`, preserves sibling accounts/regions and host-level
/// `curl-missing-backoff.json`, and refuses to delete unreadable maps on I/O errors.
#[must_use]
pub fn invalidate_tier_b_slot_caches(
    cache_pace_dir: &Path,
    provider: ProviderId,
    slot_keys: &[&str],
) -> (Vec<&'static str>, Vec<String>) {
    if slot_keys.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let cache_root = cache_pace_dir.parent();
    for key in slot_keys {
        clear_deferred_unauth(cache_root, provider, key);
    }
    let mut removed = Vec::new();
    let mut failed = Vec::new();
    match crate::fs_adapter::check_real_dir_no_symlink_ancestors(cache_pace_dir) {
        Ok(true) => {}
        Ok(false) => {
            let missing_clean = matches!(
                fs::symlink_metadata(cache_pace_dir),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound
            ) && !crate::fs_adapter::path_has_symlink_component(cache_pace_dir);
            if !missing_clean {
                failed
                    .push("refusing to clean cache under symlink or non-directory path".to_owned());
                return (removed, failed);
            }
            if let Err(err) = ensure_missing_cache_pace_dir(cache_pace_dir) {
                failed.push(err);
                return (removed, failed);
            }
        }
        Err(err) => {
            failed.push(err.to_string());
            return (removed, failed);
        }
    }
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
        invalidate_map_slots(
            cache_pace_dir,
            provider,
            balance_file,
            slot_keys,
            &mut removed,
            &mut failed,
            false,
        );
        invalidate_map_slots(
            cache_pace_dir,
            provider,
            backoff_file,
            slot_keys,
            &mut removed,
            &mut failed,
            true,
        );
        bump_slot_epochs_locked(cache_pace_dir, provider, slot_keys, &mut failed);
        Ok(())
    });
    for key in slot_keys {
        let tomb = unauth_tombstone_filename(provider, key);
        let tomb_path = cache_pace_dir.join(&tomb);
        if let Err(err) = fs::remove_file(&tomb_path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            failed.push(format!("{tomb}: {err}"));
        }
    }
    if let Err(err) = lock_res {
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

struct SlotResolveFailure {
    snapshot: ProviderSnapshot,
    live_entry: Option<AuthIndexEntry>,
    aborted_mid_sweep: bool,
}

fn read_slot_secret_for_entry(
    ctx: &crate::registry::ProviderProbeContext<'_>,
    req: &TierBSlotRequest<'_>,
    entry: &AuthIndexEntry,
) -> Result<String, Box<ProviderSnapshot>> {
    if req.provider == ProviderId::Kimi && entry.key_scope != Some(AuthKeyScope::Region) {
        let reason = format!(
            "Moonshot/Kimi key requires region-scoped reconfiguration; run `{}`",
            auth_set_cmd(req.provider, entry)
        );
        let snap = make_degraded(req.provider, req.detected_path.clone(), &reason)
            .with_last_attempt(Some(make_attempt_failure(
                RefreshAttemptKind::AuthExpired,
                ctx.clock.now_unix_secs(),
                &reason,
            )));
        return Err(Box::new(attach_slot_identity(
            snap,
            &entry.account_label,
            req.detected_path.clone(),
        )));
    }
    let Ok(store_key) = crate::secret_store::secret_store_account_key(
        req.provider,
        &entry.account_label,
        entry.region,
    ) else {
        return Err(secret_error_snapshot(
            ctx,
            req.provider,
            entry,
            req.detected_path.clone(),
            None,
        ));
    };
    match ctx.secret_store.get(req.provider, &store_key) {
        Ok(Some(s)) => Ok(s),
        Ok(None) => Err(secret_error_snapshot(
            ctx,
            req.provider,
            entry,
            req.detected_path.clone(),
            None,
        )),
        Err(err) => Err(secret_error_snapshot(
            ctx,
            req.provider,
            entry,
            req.detected_path.clone(),
            Some(&err),
        )),
    }
}

fn resolve_disk_auth_dir_for_probe(
    fs: &dyn FileSystem,
    auth_index: &AuthIndex,
) -> Result<Option<PathBuf>, &'static str> {
    if let Some(ref loaded_dir) = auth_index.loaded_from_dir {
        return if crate::fs_adapter::check_real_dir_no_symlink_ancestors(loaded_dir)
            .unwrap_or(false)
        {
            Ok(Some(loaded_dir.clone()))
        } else {
            Err("auth-index.json directory is unavailable or symlinked; retry")
        };
    }
    for (base, subdirs) in crate::budgets::config_dir_specs(fs) {
        let mut dir = PathBuf::from(&base);
        for seg in &subdirs {
            dir.push(seg);
        }
        if crate::fs_adapter::path_has_symlink_component(&dir) {
            return Err("auth-index.json directory is unavailable or symlinked; retry");
        }
        let idx_path = dir.join(AUTH_INDEX_FILE_NAME);
        match fs::symlink_metadata(&idx_path) {
            Ok(_) => {
                return if crate::fs_adapter::check_real_dir_no_symlink_ancestors(&dir)
                    .unwrap_or(false)
                {
                    Ok(Some(dir))
                } else {
                    Err("auth-index.json directory is unavailable or symlinked; retry")
                };
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {
                return Err("auth-index.json directory is unavailable or symlinked; retry");
            }
        }
    }
    Ok(None)
}

fn resolve_entry_secret_with_epoch(
    ctx: &crate::registry::ProviderProbeContext<'_>,
    req: &TierBSlotRequest<'_>,
    entry: AuthIndexEntry,
    disk_config_dir: Option<PathBuf>,
) -> Result<ResolvedSlotAuth, Box<SlotResolveFailure>> {
    let slot_key = tier_b_cache_slot_key(req.provider, &entry.account_label, entry.region);
    let Some(pre_versions) = load_slot_epochs_only_from_fs(ctx.fs, req.provider, &slot_key) else {
        return Err(Box::new(SlotResolveFailure {
            snapshot: slot_changed_degraded(ctx, req, &entry.account_label),
            live_entry: Some(entry),
            aborted_mid_sweep: true,
        }));
    };
    let secret = read_slot_secret_for_entry(ctx, req, &entry).map_err(|snap| {
        Box::new(SlotResolveFailure {
            snapshot: *snap,
            live_entry: Some(entry.clone()),
            aborted_mid_sweep: false,
        })
    })?;
    if load_slot_epochs_only_from_fs(ctx.fs, req.provider, &slot_key)
        .is_none_or(|v| v.slot_epoch != pre_versions.slot_epoch)
    {
        return Err(Box::new(SlotResolveFailure {
            snapshot: slot_changed_degraded(ctx, req, &entry.account_label),
            live_entry: Some(entry),
            aborted_mid_sweep: true,
        }));
    }
    Ok(ResolvedSlotAuth {
        entry,
        secret,
        slot_key,
        versions: pre_versions,
        disk_config_dir,
    })
}

fn resolve_slot_and_secret(
    ctx: &crate::registry::ProviderProbeContext<'_>,
    req: &TierBSlotRequest<'_>,
) -> Result<ResolvedSlotAuth, Box<SlotResolveFailure>> {
    if ctx.secret_store.is_disabled() {
        return Err(Box::new(SlotResolveFailure {
            snapshot: *secret_error_snapshot(
                ctx,
                req.provider,
                req.entry,
                req.detected_path.clone(),
                None,
            ),
            live_entry: None,
            aborted_mid_sweep: false,
        }));
    }
    let maybe_disk_dir = match resolve_disk_auth_dir_for_probe(ctx.fs, ctx.auth_index) {
        Ok(dir) => dir,
        Err(msg) => {
            return Err(Box::new(SlotResolveFailure {
                snapshot: attach_slot_identity(
                    make_degraded(req.provider, req.detected_path.clone(), msg),
                    &req.entry.account_label,
                    req.detected_path.clone(),
                ),
                live_entry: None,
                aborted_mid_sweep: true,
            }));
        }
    };
    if let Some(pace_dir) = maybe_disk_dir {
        let locked_res = with_auth_index_lock(&pace_dir, || {
            let AuthIndexLoad::Loaded(live_idx) = load_auth_index_from_dir(&pace_dir) else {
                return Ok(Err(Box::new(SlotResolveFailure {
                    snapshot: attach_slot_identity(
                        make_degraded(
                            req.provider,
                            req.detected_path.clone(),
                            "auth-index.json changed or is unreadable; retry",
                        ),
                        &req.entry.account_label,
                        req.detected_path.clone(),
                    ),
                    live_entry: None,
                    aborted_mid_sweep: true,
                })));
            };
            let Some(live_entry) = live_idx
                .entries
                .iter()
                .find(|e| {
                    e.provider_id == req.provider && e.account_label == req.entry.account_label
                })
                .cloned()
            else {
                return Ok(Err(Box::new(SlotResolveFailure {
                    snapshot: attach_slot_identity(
                        make_degraded(
                            req.provider,
                            req.detected_path.clone(),
                            "API key slot was removed during refresh; retry",
                        ),
                        &req.entry.account_label,
                        req.detected_path.clone(),
                    ),
                    live_entry: None,
                    aborted_mid_sweep: true,
                })));
            };
            Ok(resolve_entry_secret_with_epoch(
                ctx,
                req,
                live_entry,
                Some(pace_dir.clone()),
            ))
        });
        return match locked_res {
            Ok(res) => res,
            Err(err_str) => Err(Box::new(SlotResolveFailure {
                snapshot: attach_slot_identity(
                    make_degraded(req.provider, req.detected_path.clone(), &err_str),
                    &req.entry.account_label,
                    req.detected_path.clone(),
                ),
                live_entry: None,
                aborted_mid_sweep: true,
            })),
        };
    }

    resolve_entry_secret_with_epoch(ctx, req, req.entry.clone(), None)
}

fn slot_matches_index(idx: &AuthIndex, provider: ProviderId, entry: &AuthIndexEntry) -> bool {
    idx.entries.iter().any(|e| {
        e.provider_id == provider
            && e.account_label == entry.account_label
            && e.region == entry.region
            && e.key_scope == entry.key_scope
            && e.revision == entry.revision
    })
}

fn slot_revision_matches(
    fs: &dyn FileSystem,
    resolved: &ResolvedSlotAuth,
    provider: ProviderId,
) -> bool {
    if let Some(ref pace_dir) = resolved.disk_config_dir {
        if !crate::fs_adapter::check_real_dir_no_symlink_ancestors(pace_dir).unwrap_or(false) {
            return false;
        }
        return matches!(
            load_auth_index_from_dir(pace_dir),
            AuthIndexLoad::Loaded(live_idx) if slot_matches_index(&live_idx, provider, &resolved.entry)
        );
    }
    match crate::secret_store::load_auth_index(fs) {
        AuthIndexLoad::Missing => true,
        AuthIndexLoad::Loaded(live_idx) => slot_matches_index(&live_idx, provider, &resolved.entry),
        AuthIndexLoad::Corrupt(_) => false,
    }
}

fn with_optional_auth_lock<T, F>(disk_config_dir: Option<&Path>, op: F) -> Result<T, String>
where
    F: FnOnce() -> Result<T, String>,
{
    match disk_config_dir {
        Some(pace_dir) => with_auth_index_lock(pace_dir, op),
        None => op(),
    }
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
    slot_epoch: u64,
}

fn attempt_from_unauth_with_flag(
    state: &ApiBackoffState,
    provider: ProviderId,
    incomplete: bool,
) -> (RefreshAttempt, String) {
    let (mut attempt, mut reason) = attempt_from_backoff(state, provider);
    if incomplete {
        reason.push_str(" (cache/backoff cleanup incomplete)");
        attempt.detail = NonEmptyLabel::new(&reason).ok();
    }
    (attempt, reason)
}

enum DeferredUnauthReplay {
    None,
    ActiveBackoff(ApiBackoffState, bool),
    PurgedExpiredBackoff {
        written_at_unix: u64,
        purge_incomplete: bool,
    },
}

#[derive(Clone, Copy)]
enum UnauthReplayMode {
    Fresh,
    Deferred {
        max_unauth_seq: u64,
        bump_unauth: bool,
    },
}

fn has_post_recovery_balance_locked(
    pace_dir: &Path,
    balance_file: &str,
    slot_key: &str,
    cred_fp: &str,
    rejected_up_to_unauth_seq: u64,
) -> bool {
    let DiskMapLoad::Loaded(map) =
        load_map_from_pace_dir::<BalanceCacheFile<serde_json::Value>>(pace_dir, balance_file)
    else {
        return false;
    };
    map.schema_version == TIER_B_BALANCE_CACHE_SCHEMA_VERSION
        && map.slots.get(slot_key).is_some_and(|s| {
            s.cred_fingerprint == cred_fp && s.unauth_seq > rejected_up_to_unauth_seq
        })
}

fn replay_deferred_unauth_locked(
    pace_dir: &Path,
    cache_root: Option<&Path>,
    err_ctx: &TierBErrorCtx<'_>,
    now_secs: u64,
) -> DeferredUnauthReplay {
    let Some(pending) = load_pending_unauth_locked(
        pace_dir,
        cache_root,
        err_ctx.provider,
        err_ctx.slot_key,
        Some(err_ctx.cred_fp),
        now_secs,
    ) else {
        return DeferredUnauthReplay::None;
    };
    let disk_unauth = load_slot_epochs_only_locked(pace_dir, err_ctx.provider, err_ctx.slot_key)
        .map(|v| v.unauth_seq);
    let need_bump = disk_unauth.is_none_or(|u| u <= pending.rejected_up_to_unauth_seq);
    if !need_bump
        && has_post_recovery_balance_locked(
            pace_dir,
            err_ctx.balance_file,
            err_ctx.slot_key,
            err_ctx.cred_fp,
            pending.rejected_up_to_unauth_seq,
        )
    {
        clear_pending_unauth_if_fp(
            cache_root,
            err_ctx.provider,
            err_ctx.slot_key,
            err_ctx.cred_fp,
        );
        return DeferredUnauthReplay::None;
    }
    if pending.active_backoff {
        let unauth_err = TierBFetchError::Unauthorized(401);
        let (_, incomplete, _) = persist_tier_b_fetch_err_locked(
            pace_dir,
            err_ctx,
            &unauth_err,
            &pending.backoff,
            now_secs,
            UnauthReplayMode::Deferred {
                max_unauth_seq: pending.rejected_up_to_unauth_seq,
                bump_unauth: need_bump,
            },
        );
        if !incomplete {
            clear_pending_unauth_if_fp(
                cache_root,
                err_ctx.provider,
                err_ctx.slot_key,
                err_ctx.cred_fp,
            );
        }
        return DeferredUnauthReplay::ActiveBackoff(pending.backoff, incomplete);
    }
    let (purge_ok, removed_slot) = remove_cached_slot_if_fp_and_unauth_locked(
        pace_dir,
        err_ctx.provider,
        err_ctx.balance_file,
        err_ctx.slot_key,
        err_ctx.cred_fp,
        Some(pending.rejected_up_to_unauth_seq),
    );
    let unauth_seq_ok = if need_bump {
        bump_slot_unauth_seq_locked(pace_dir, err_ctx.provider, err_ctx.slot_key)
    } else {
        true
    };
    let snap_ok = if removed_slot || need_bump {
        match fs::remove_file(pace_dir.join("last-snapshot.json")) {
            Ok(()) => true,
            Err(io_err) if io_err.kind() == std::io::ErrorKind::NotFound => true,
            Err(_) => false,
        }
    } else {
        true
    };
    if purge_ok && unauth_seq_ok && snap_ok {
        clear_pending_unauth_if_fp(
            cache_root,
            err_ctx.provider,
            err_ctx.slot_key,
            err_ctx.cred_fp,
        );
    }
    if !need_bump && !removed_slot && purge_ok {
        return DeferredUnauthReplay::None;
    }
    DeferredUnauthReplay::PurgedExpiredBackoff {
        written_at_unix: pending.backoff.written_at_unix,
        purge_incomplete: !(purge_ok && unauth_seq_ok && snap_ok),
    }
}

fn cache_lock_degraded(
    ctx: &crate::registry::ProviderProbeContext<'_>,
    req: &TierBSlotRequest<'_>,
    account_label: &str,
) -> ProviderSnapshot {
    let msg = "Tier B balance cache lock failed; retry";
    let snap = make_degraded(req.provider, req.detected_path.clone(), msg).with_last_attempt(Some(
        make_attempt_failure(
            RefreshAttemptKind::TransientError,
            ctx.clock.now_unix_secs(),
            msg,
        ),
    ));
    attach_slot_identity(snap, account_label, req.detected_path.clone())
}

enum PublishOutcome {
    Published(Box<ProviderSnapshot>, Option<PublishedBalanceStamp>),
    SlotChanged,
    Unauthorized(ApiBackoffState, bool),
    CacheLockFailed,
}

struct PublishOkCall<'a, FUsable> {
    fetch_started_at: u64,
    fetched_at: u64,
    lock_now: u64,
    pre_versions: SlotVersions,
    is_usable_fn: &'a FUsable,
}

fn check_publish_ok_preconditions_locked<FUsable>(
    pace_dir: &Path,
    cache_root: Option<&Path>,
    err_ctx: &TierBErrorCtx<'_>,
    call: &PublishOkCall<'_, FUsable>,
) -> Result<SlotVersions, PublishOutcome> {
    let Some(mut disk_versions) =
        load_slot_epochs_only_locked(pace_dir, err_ctx.provider, err_ctx.slot_key)
    else {
        return Err(PublishOutcome::SlotChanged);
    };
    if disk_versions.slot_epoch != err_ctx.slot_epoch {
        return Err(PublishOutcome::SlotChanged);
    }
    let pre_replay_unauth = disk_versions.unauth_seq;
    match replay_deferred_unauth_locked(pace_dir, cache_root, err_ctx, call.lock_now) {
        DeferredUnauthReplay::ActiveBackoff(unauth, incomplete) => {
            return Err(PublishOutcome::Unauthorized(unauth, incomplete));
        }
        DeferredUnauthReplay::PurgedExpiredBackoff {
            purge_incomplete: true,
            ..
        } => {
            return Err(PublishOutcome::CacheLockFailed);
        }
        DeferredUnauthReplay::PurgedExpiredBackoff {
            written_at_unix, ..
        } if written_at_unix >= call.fetch_started_at => {
            return Err(PublishOutcome::SlotChanged);
        }
        DeferredUnauthReplay::PurgedExpiredBackoff { .. } => {
            let Some(reloaded) =
                load_slot_epochs_only_locked(pace_dir, err_ctx.provider, err_ctx.slot_key)
            else {
                return Err(PublishOutcome::SlotChanged);
            };
            if reloaded.slot_epoch != err_ctx.slot_epoch {
                return Err(PublishOutcome::SlotChanged);
            }
            disk_versions = reloaded;
        }
        DeferredUnauthReplay::None => {}
    }
    if let Some(unauth) = find_active_unauth_backoff_locked(
        pace_dir,
        err_ctx.backoff_file,
        err_ctx.slot_key,
        err_ctx.cred_fp,
        call.lock_now,
    ) {
        return Err(PublishOutcome::Unauthorized(unauth, false));
    }
    if has_newer_unauth_backoff_locked(
        pace_dir,
        err_ctx.backoff_file,
        err_ctx.slot_key,
        err_ctx.cred_fp,
        call.fetch_started_at,
    ) || pre_replay_unauth > call.pre_versions.unauth_seq
    {
        return Err(PublishOutcome::SlotChanged);
    }
    if call.fetched_at > call.lock_now.saturating_add(TIER_B_FUTURE_SKEW_SECS) {
        return Err(PublishOutcome::SlotChanged);
    }
    let Some((bal_evicted, bal_max, bal_slot_seq)) =
        load_balance_publish_seq_locked(pace_dir, err_ctx.provider, err_ctx.slot_key)
    else {
        return Err(PublishOutcome::SlotChanged);
    };
    disk_versions.evicted_floor = disk_versions.evicted_floor.max(bal_evicted);
    disk_versions.max_publish_seq = disk_versions.max_publish_seq.max(bal_max);
    disk_versions.slot_publish_seq = bal_slot_seq;
    Ok(disk_versions)
}

fn publish_tier_b_ok_locked<T, FUsable, FBuild>(
    pace_dir: &Path,
    cache_root: Option<&Path>,
    err_ctx: &TierBErrorCtx<'_>,
    payload_slot: &mut Option<T>,
    build_slot: &mut Option<FBuild>,
    call: &PublishOkCall<'_, FUsable>,
) -> PublishOutcome
where
    T: Serialize + DeserializeOwned,
    FUsable: Fn(&T, u64) -> bool,
    FBuild: FnOnce(&T, u64, SourceHealth, Option<RefreshAttempt>) -> ProviderSnapshot,
{
    let disk_versions =
        match check_publish_ok_preconditions_locked(pace_dir, cache_root, err_ctx, call) {
            Ok(v) => v,
            Err(outcome) => return outcome,
        };
    let existing_slot = load_cached_slot_locked::<T>(
        pace_dir,
        err_ctx.balance_file,
        err_ctx.slot_key,
        err_ctx.cred_fp,
        disk_versions.unauth_seq,
        call.lock_now,
        TIER_B_GRACE_TTL_SECS,
    );
    let seq_advanced = slot_publish_seq_advanced(call.pre_versions, disk_versions);
    let existing_missing = existing_slot.is_none();
    let existing_seq = existing_slot.as_ref().map_or(0, |s| s.publish_seq);
    if let Some(existing) = existing_slot
        && (existing.fetched_at_unix_secs > call.fetched_at
            || (existing.fetched_at_unix_secs == call.fetched_at
                && (existing.publish_seq > call.pre_versions.max_publish_seq || seq_advanced)))
    {
        if !(call.is_usable_fn)(&existing.payload, call.lock_now) {
            return PublishOutcome::SlotChanged;
        }
        let Some(f) = build_slot.take() else {
            return PublishOutcome::SlotChanged;
        };
        return PublishOutcome::Published(
            Box::new(f(
                &existing.payload,
                existing.fetched_at_unix_secs,
                SourceHealth::LiveApi,
                None,
            )),
            Some(PublishedBalanceStamp {
                observed_at: existing.fetched_at_unix_secs,
                publish_seq: existing.publish_seq,
                unauth_seq: disk_versions.unauth_seq,
            }),
        );
    }
    if existing_missing && seq_advanced {
        return PublishOutcome::SlotChanged;
    }
    let next_seq = disk_versions
        .max_publish_seq
        .max(existing_seq)
        .saturating_add(1);
    let (Some(p), Some(f)) = (payload_slot.take(), build_slot.take()) else {
        return PublishOutcome::SlotChanged;
    };
    let published_snap = Box::new(f(&p, call.fetched_at, SourceHealth::LiveApi, None));
    let slot = CachedBalanceSlot {
        fetched_at_unix_secs: call.fetched_at,
        publish_seq: next_seq,
        unauth_seq: disk_versions.unauth_seq,
        cred_fingerprint: err_ctx.cred_fp.to_owned(),
        payload: p,
    };
    if !save_cached_slot_locked(
        pace_dir,
        err_ctx.balance_file,
        err_ctx.slot_key,
        slot,
        call.lock_now,
    ) {
        return PublishOutcome::CacheLockFailed;
    }
    clear_slot_backoff_locked(
        pace_dir,
        err_ctx.backoff_file,
        err_ctx.slot_key,
        err_ctx.cred_fp,
        call.fetch_started_at,
        call.lock_now,
    );
    clear_pending_unauth_if_fp(
        cache_root,
        err_ctx.provider,
        err_ctx.slot_key,
        err_ctx.cred_fp,
    );
    PublishOutcome::Published(
        published_snap,
        Some(PublishedBalanceStamp {
            observed_at: call.fetched_at,
            publish_seq: next_seq,
            unauth_seq: disk_versions.unauth_seq,
        }),
    )
}

struct PublishOkRequest<'a, T, FUsable> {
    payload: T,
    fetch_started_at: u64,
    pre_versions: SlotVersions,
    is_usable_fn: &'a FUsable,
}

fn finalize_publish_outcome<T, FBuild>(
    ctx: &crate::registry::ProviderProbeContext<'_>,
    req: &TierBSlotRequest<'_>,
    resolved: &ResolvedSlotAuth,
    outcome: PublishOutcome,
    build_slot: Option<FBuild>,
) -> (ProviderSnapshot, Option<PublishedBalanceStamp>, bool)
where
    FBuild: FnOnce(&T, u64, SourceHealth, Option<RefreshAttempt>) -> ProviderSnapshot,
{
    match outcome {
        PublishOutcome::SlotChanged => (
            slot_changed_degraded(ctx, req, &resolved.entry.account_label),
            None,
            true,
        ),
        PublishOutcome::CacheLockFailed => (
            cache_lock_degraded(ctx, req, &resolved.entry.account_label),
            None,
            true,
        ),
        PublishOutcome::Unauthorized(unauth, incomplete) => {
            let Some(f) = build_slot else {
                return (
                    slot_changed_degraded(ctx, req, &resolved.entry.account_label),
                    None,
                    true,
                );
            };
            let (attempt, reason) =
                attempt_from_unauth_with_flag(&unauth, req.provider, incomplete);
            (
                build_failure_or_grace_snapshot(
                    req.provider,
                    &resolved.entry,
                    req.detected_path.clone(),
                    attempt,
                    &reason,
                    None::<CachedBalanceSlot<T>>,
                    f,
                ),
                None,
                false,
            )
        }
        PublishOutcome::Published(snap, obs_ts) => (
            attach_slot_identity(
                *snap,
                &resolved.entry.account_label,
                req.detected_path.clone(),
            ),
            obs_ts,
            false,
        ),
    }
}

fn publish_tier_b_ok<T, FUsable, FBuild>(
    ctx: &crate::registry::ProviderProbeContext<'_>,
    req: &TierBSlotRequest<'_>,
    resolved: &ResolvedSlotAuth,
    err_ctx: &TierBErrorCtx<'_>,
    ok_req: PublishOkRequest<'_, T, FUsable>,
    build_fn: FBuild,
) -> (ProviderSnapshot, Option<PublishedBalanceStamp>, bool)
where
    T: Serialize + DeserializeOwned,
    FUsable: Fn(&T, u64) -> bool,
    FBuild: FnOnce(&T, u64, SourceHealth, Option<RefreshAttempt>) -> ProviderSnapshot,
{
    let fetched_at = ctx.clock.now_unix_secs();
    let mut payload_slot = Some(ok_req.payload);
    let mut build_slot = Some(build_fn);
    let mut outcome = PublishOutcome::SlotChanged;
    let lock_res = with_optional_auth_lock(resolved.disk_config_dir.as_deref(), || {
        if !slot_revision_matches(ctx.fs, resolved, req.provider) {
            outcome = PublishOutcome::SlotChanged;
            return Ok(());
        }
        if let Some(cache_root) = ctx.persist_cache_root {
            let cache_res = with_cache_lock(cache_root, |pace_dir| {
                let call = PublishOkCall {
                    fetch_started_at: ok_req.fetch_started_at,
                    fetched_at,
                    lock_now: ctx.clock.now_unix_secs(),
                    pre_versions: ok_req.pre_versions,
                    is_usable_fn: ok_req.is_usable_fn,
                };
                outcome = publish_tier_b_ok_locked(
                    pace_dir,
                    ctx.persist_cache_root,
                    err_ctx,
                    &mut payload_slot,
                    &mut build_slot,
                    &call,
                );
                Ok(())
            });
            if cache_res.is_err() {
                outcome = PublishOutcome::CacheLockFailed;
            }
        } else if let Some(pending) = load_pending_unauth_readonly(
            fs_cache_root(ctx.fs).as_deref(),
            err_ctx.provider,
            err_ctx.slot_key,
            Some(err_ctx.cred_fp),
            None,
            ctx.clock.now_unix_secs(),
        ) {
            if pending.active_backoff {
                outcome = PublishOutcome::Unauthorized(pending.backoff, true);
            } else if pending.backoff.written_at_unix >= ok_req.fetch_started_at {
                outcome = PublishOutcome::SlotChanged;
            } else if let (Some(p), Some(f)) = (payload_slot.take(), build_slot.take()) {
                clear_in_process_unauth_if_fp(
                    fs_cache_root(ctx.fs).as_deref(),
                    err_ctx.provider,
                    err_ctx.slot_key,
                    err_ctx.cred_fp,
                );
                outcome = PublishOutcome::Published(
                    Box::new(f(&p, fetched_at, SourceHealth::LiveApi, None)),
                    None,
                );
            }
        } else if let (Some(p), Some(f)) = (payload_slot.take(), build_slot.take()) {
            outcome = PublishOutcome::Published(
                Box::new(f(&p, fetched_at, SourceHealth::LiveApi, None)),
                None,
            );
        }
        Ok(())
    });
    if lock_res.is_err() {
        return (
            cache_lock_degraded(ctx, req, &resolved.entry.account_label),
            None,
            true,
        );
    }
    finalize_publish_outcome(ctx, req, resolved, outcome, build_slot)
}

fn persist_tier_b_fetch_err_locked(
    pace_dir: &Path,
    err_ctx: &TierBErrorCtx<'_>,
    err: &TierBFetchError,
    backoff: &ApiBackoffState,
    err_now: u64,
    replay_mode: UnauthReplayMode,
) -> (Option<ApiBackoffState>, bool, Option<u64>) {
    if matches!(err, TierBFetchError::Unauthorized(_)) {
        let (max_unauth_seq, bump_unauth) = match replay_mode {
            UnauthReplayMode::Fresh => (None, true),
            UnauthReplayMode::Deferred {
                max_unauth_seq,
                bump_unauth,
            } => (Some(max_unauth_seq), bump_unauth),
        };
        let pre_unauth = load_slot_epochs_only_locked(pace_dir, err_ctx.provider, err_ctx.slot_key)
            .map(|v| v.unauth_seq);
        let backoff_ok = save_slot_backoff_locked(
            pace_dir,
            err_ctx.backoff_file,
            err_ctx.slot_key,
            backoff.clone(),
            err_now,
        );
        let (purge_ok, _) = remove_cached_slot_if_fp_and_unauth_locked(
            pace_dir,
            err_ctx.provider,
            err_ctx.balance_file,
            err_ctx.slot_key,
            err_ctx.cred_fp,
            max_unauth_seq,
        );
        let unauth_seq_ok = if bump_unauth {
            bump_slot_unauth_seq_locked(pace_dir, err_ctx.provider, err_ctx.slot_key)
        } else {
            true
        };
        let snap_ok = match fs::remove_file(pace_dir.join("last-snapshot.json")) {
            Ok(()) => true,
            Err(io_err) if io_err.kind() == std::io::ErrorKind::NotFound => true,
            Err(_) => false,
        };
        return (
            None,
            !(backoff_ok && purge_ok && unauth_seq_ok && snap_ok),
            pre_unauth,
        );
    }
    if let Some(unauth) = find_active_unauth_backoff_locked(
        pace_dir,
        err_ctx.backoff_file,
        err_ctx.slot_key,
        err_ctx.cred_fp,
        err_now,
    ) {
        return (Some(unauth), false, None);
    }
    if matches!(err, TierBFetchError::CurlNotFound) {
        let _ = write_json_bounded_nofollow(pace_dir, HOST_CURL_MISSING_BACKOFF_FILE, backoff);
    } else {
        let _ = save_slot_backoff_locked(
            pace_dir,
            err_ctx.backoff_file,
            err_ctx.slot_key,
            backoff.clone(),
            err_now,
        );
    }
    (None, false, None)
}

#[derive(Clone, Copy)]
enum UnauthCleanupState {
    Complete { handled_locked: bool },
    Incomplete { handled_locked: bool },
}

impl UnauthCleanupState {
    const fn is_incomplete(self) -> bool {
        matches!(self, Self::Incomplete { .. })
    }

    const fn handled_locked(self) -> bool {
        match self {
            Self::Complete { handled_locked } | Self::Incomplete { handled_locked } => {
                handled_locked
            }
        }
    }
}

struct FetchErrPersistResult<T> {
    lock_failed: bool,
    slot_changed: bool,
    existing_unauth: Option<ApiBackoffState>,
    unauth_cleanup: UnauthCleanupState,
    rejected_up_to_unauth_seq: u64,
    effective_backoff: Option<ApiBackoffState>,
    effective_now: Option<u64>,
    revalidated_grace: Option<CachedBalanceSlot<T>>,
    grace_versions: SlotVersions,
}

struct FetchErrCall<'a, T, FUsable> {
    fetch_started_at: u64,
    err_now: u64,
    pre_versions: SlotVersions,
    err: &'a TierBFetchError,
    grace_slot: Option<CachedBalanceSlot<T>>,
    is_usable_fn: &'a FUsable,
}

enum LockedTransientOutcome<T> {
    SlotChanged,
    ExistingUnauth(ApiBackoffState, bool),
    Superseded(Option<CachedBalanceSlot<T>>, SlotVersions),
    Persist(Option<CachedBalanceSlot<T>>, SlotVersions),
}

fn revalidate_transient_grace_locked<T, FUsable>(
    pace_dir: &Path,
    cache_root: Option<&Path>,
    err_ctx: &TierBErrorCtx<'_>,
    fetch_started_at: u64,
    lock_now: u64,
    pre_versions: SlotVersions,
    is_usable_fn: &FUsable,
) -> LockedTransientOutcome<T>
where
    T: DeserializeOwned,
    FUsable: Fn(&T, u64) -> bool,
{
    let Some(mut disk_versions) =
        load_slot_epochs_only_locked(pace_dir, err_ctx.provider, err_ctx.slot_key)
    else {
        return LockedTransientOutcome::SlotChanged;
    };
    if disk_versions.slot_epoch != err_ctx.slot_epoch {
        return LockedTransientOutcome::SlotChanged;
    }
    let purged_unauth = match replay_deferred_unauth_locked(pace_dir, cache_root, err_ctx, lock_now)
    {
        DeferredUnauthReplay::ActiveBackoff(unauth, incomplete) => {
            return LockedTransientOutcome::ExistingUnauth(unauth, incomplete);
        }
        DeferredUnauthReplay::PurgedExpiredBackoff { .. } => true,
        DeferredUnauthReplay::None => false,
    };
    if let Some(unauth) = find_active_unauth_backoff_locked(
        pace_dir,
        err_ctx.backoff_file,
        err_ctx.slot_key,
        err_ctx.cred_fp,
        lock_now,
    ) {
        return LockedTransientOutcome::ExistingUnauth(unauth, false);
    }
    if purged_unauth || disk_versions.unauth_seq > pre_versions.unauth_seq {
        return LockedTransientOutcome::SlotChanged;
    }
    let Some((bal_evicted, bal_max, bal_slot_seq)) =
        load_balance_publish_seq_locked(pace_dir, err_ctx.provider, err_ctx.slot_key)
    else {
        return LockedTransientOutcome::SlotChanged;
    };
    disk_versions.evicted_floor = disk_versions.evicted_floor.max(bal_evicted);
    disk_versions.max_publish_seq = disk_versions.max_publish_seq.max(bal_max);
    disk_versions.slot_publish_seq = bal_slot_seq;
    let disk_grace = load_cached_slot_locked::<T>(
        pace_dir,
        err_ctx.balance_file,
        err_ctx.slot_key,
        err_ctx.cred_fp,
        disk_versions.unauth_seq,
        lock_now,
        TIER_B_GRACE_TTL_SECS,
    )
    .filter(|s| is_usable_fn(&s.payload, lock_now));
    let seq_advanced = slot_publish_seq_advanced(pre_versions, disk_versions);
    let superseded_by_disk = disk_grace.as_ref().is_some_and(|s| {
        s.fetched_at_unix_secs > fetch_started_at
            || (s.fetched_at_unix_secs == fetch_started_at
                && (s.publish_seq > pre_versions.max_publish_seq || seq_advanced))
    });
    if superseded_by_disk {
        return LockedTransientOutcome::Superseded(disk_grace, disk_versions);
    }
    LockedTransientOutcome::Persist(disk_grace, disk_versions)
}

fn persist_fetch_err_unlocked_fallback<T, FUsable>(
    fs: &dyn FileSystem,
    err_ctx: &TierBErrorCtx<'_>,
    call: &mut FetchErrCall<'_, T, FUsable>,
) -> (Option<ApiBackoffState>, bool, Option<CachedBalanceSlot<T>>)
where
    FUsable: Fn(&T, u64) -> bool,
{
    match load_pending_unauth_readonly(
        fs_cache_root(fs).as_deref(),
        err_ctx.provider,
        err_ctx.slot_key,
        Some(err_ctx.cred_fp),
        None,
        call.err_now,
    ) {
        Some(p) if p.active_backoff => (Some(p.backoff), true, None),
        Some(_) => (None, false, None),
        None => {
            let grace = call.grace_slot.take().filter(|s| {
                call.err_now.saturating_sub(s.fetched_at_unix_secs) <= TIER_B_GRACE_TTL_SECS
                    && (call.is_usable_fn)(&s.payload, call.err_now)
            });
            (None, false, grace)
        }
    }
}

fn sync_unauth_tombstone_locked(
    cache_root: Option<&Path>,
    err_ctx: &TierBErrorCtx<'_>,
    locked_backoff: &ApiBackoffState,
    incomplete: bool,
    rejected_up_to_unauth_seq: u64,
) -> UnauthCleanupState {
    if incomplete {
        record_incomplete_unauth_cleanup(
            cache_root,
            err_ctx.provider,
            err_ctx.slot_key,
            locked_backoff,
            rejected_up_to_unauth_seq,
        );
        UnauthCleanupState::Incomplete {
            handled_locked: true,
        }
    } else {
        clear_pending_unauth_if_fp(
            cache_root,
            err_ctx.provider,
            err_ctx.slot_key,
            err_ctx.cred_fp,
        );
        UnauthCleanupState::Complete {
            handled_locked: true,
        }
    }
}

struct LockedPersistState<T> {
    epoch_ok: bool,
    existing_unauth: Option<ApiBackoffState>,
    unauth_cleanup: UnauthCleanupState,
    rejected_up_to_unauth_seq: u64,
    effective_backoff: Option<ApiBackoffState>,
    effective_now: Option<u64>,
    revalidated_grace: Option<CachedBalanceSlot<T>>,
    grace_versions: SlotVersions,
}

fn persist_fetch_err_inside_cache_lock<T, FUsable>(
    pace_dir: &Path,
    ctx: &crate::registry::ProviderProbeContext<'_>,
    err_ctx: &TierBErrorCtx<'_>,
    call: &FetchErrCall<'_, T, FUsable>,
    is_unauth: bool,
    state: &mut LockedPersistState<T>,
) where
    T: DeserializeOwned,
    FUsable: Fn(&T, u64) -> bool,
{
    let lock_now = ctx.clock.now_unix_secs();
    state.effective_now = Some(lock_now);
    if !slot_epoch_matches_locked(
        pace_dir,
        err_ctx.provider,
        err_ctx.slot_key,
        err_ctx.slot_epoch,
    ) {
        state.epoch_ok = false;
        return;
    }
    let (locked_backoff, _, _) = backoff_for_error(call.err, lock_now, err_ctx.cred_fp);
    if !is_unauth {
        match revalidate_transient_grace_locked(
            pace_dir,
            ctx.persist_cache_root,
            err_ctx,
            call.fetch_started_at,
            lock_now,
            call.pre_versions,
            call.is_usable_fn,
        ) {
            LockedTransientOutcome::SlotChanged => {
                state.epoch_ok = false;
                return;
            }
            LockedTransientOutcome::ExistingUnauth(unauth, incomplete) => {
                state.existing_unauth = Some(unauth);
                state.unauth_cleanup = if incomplete {
                    UnauthCleanupState::Incomplete {
                        handled_locked: false,
                    }
                } else {
                    UnauthCleanupState::Complete {
                        handled_locked: false,
                    }
                };
                return;
            }
            LockedTransientOutcome::Superseded(disk_grace, dv) => {
                state.effective_backoff = Some(locked_backoff);
                state.revalidated_grace = disk_grace;
                state.grace_versions = dv;
                return;
            }
            LockedTransientOutcome::Persist(disk_grace, dv) => {
                state.revalidated_grace = disk_grace;
                state.grace_versions = dv;
            }
        }
    }
    let (unauth, incomplete, rej_seq) = persist_tier_b_fetch_err_locked(
        pace_dir,
        err_ctx,
        call.err,
        &locked_backoff,
        lock_now,
        UnauthReplayMode::Fresh,
    );
    state.effective_backoff = Some(locked_backoff.clone());
    state.existing_unauth = unauth;
    if let Some(u) = rej_seq {
        state.rejected_up_to_unauth_seq = u;
    }
    state.unauth_cleanup = if is_unauth {
        sync_unauth_tombstone_locked(
            ctx.persist_cache_root,
            err_ctx,
            &locked_backoff,
            incomplete,
            state.rejected_up_to_unauth_seq,
        )
    } else if incomplete {
        UnauthCleanupState::Incomplete {
            handled_locked: false,
        }
    } else {
        UnauthCleanupState::Complete {
            handled_locked: false,
        }
    };
}

fn persist_tier_b_fetch_err_with_locks<T, FUsable>(
    ctx: &crate::registry::ProviderProbeContext<'_>,
    req: &TierBSlotRequest<'_>,
    resolved: &ResolvedSlotAuth,
    err_ctx: &TierBErrorCtx<'_>,
    mut call: FetchErrCall<'_, T, FUsable>,
) -> FetchErrPersistResult<T>
where
    T: DeserializeOwned,
    FUsable: Fn(&T, u64) -> bool,
{
    let is_unauth = matches!(call.err, TierBFetchError::Unauthorized(_));
    let mut cache_lock_failed = false;
    let mut state = LockedPersistState {
        epoch_ok: true,
        existing_unauth: None,
        unauth_cleanup: UnauthCleanupState::Complete {
            handled_locked: false,
        },
        rejected_up_to_unauth_seq: call.pre_versions.unauth_seq,
        effective_backoff: None,
        effective_now: None,
        revalidated_grace: None,
        grace_versions: call.pre_versions,
    };
    let lock_res = with_optional_auth_lock(resolved.disk_config_dir.as_deref(), || {
        if !slot_revision_matches(ctx.fs, resolved, req.provider) {
            return Ok(false);
        }
        if let Some(cache_root) = ctx.persist_cache_root {
            let cache_res = with_cache_lock(cache_root, |pace_dir| {
                persist_fetch_err_inside_cache_lock(
                    pace_dir, ctx, err_ctx, &call, is_unauth, &mut state,
                );
                Ok(())
            });
            if cache_res.is_err() {
                cache_lock_failed = true;
            } else if !state.epoch_ok {
                return Ok(false);
            }
        } else if is_unauth {
            let (unauth_backoff, _, _) = backoff_for_error(call.err, call.err_now, err_ctx.cred_fp);
            record_in_process_unauth(
                fs_cache_root(ctx.fs).as_deref(),
                err_ctx.provider,
                err_ctx.slot_key,
                &unauth_backoff,
                call.pre_versions.unauth_seq,
            );
            state.effective_backoff = Some(unauth_backoff);
            state.effective_now = Some(call.err_now);
            state.unauth_cleanup = UnauthCleanupState::Incomplete {
                handled_locked: true,
            };
        } else {
            let (unauth, incomplete, grace) =
                persist_fetch_err_unlocked_fallback(ctx.fs, err_ctx, &mut call);
            state.existing_unauth = unauth;
            state.unauth_cleanup = if incomplete {
                UnauthCleanupState::Incomplete {
                    handled_locked: false,
                }
            } else {
                UnauthCleanupState::Complete {
                    handled_locked: false,
                }
            };
            state.revalidated_grace = grace;
        }
        Ok(true)
    });
    FetchErrPersistResult {
        lock_failed: lock_res.is_err() || matches!(lock_res, Ok(true) if cache_lock_failed),
        slot_changed: matches!(lock_res, Ok(false)),
        existing_unauth: state.existing_unauth,
        unauth_cleanup: state.unauth_cleanup,
        rejected_up_to_unauth_seq: state.rejected_up_to_unauth_seq,
        effective_backoff: state.effective_backoff,
        effective_now: state.effective_now,
        revalidated_grace: state.revalidated_grace,
        grace_versions: state.grace_versions,
    }
}

fn finalize_unauth_cleanup_detail(
    ctx: &crate::registry::ProviderProbeContext<'_>,
    err_ctx: &TierBErrorCtx<'_>,
    incomplete: bool,
    tombstone_handled_locked: bool,
    rejected_up_to_unauth_seq: u64,
    final_backoff: &ApiBackoffState,
    detail: &mut String,
) {
    if incomplete {
        if !tombstone_handled_locked {
            if ctx.persist_cache_root.is_some() {
                record_incomplete_unauth_cleanup(
                    ctx.persist_cache_root,
                    err_ctx.provider,
                    err_ctx.slot_key,
                    final_backoff,
                    rejected_up_to_unauth_seq,
                );
            } else {
                record_in_process_unauth(
                    fs_cache_root(ctx.fs).as_deref(),
                    err_ctx.provider,
                    err_ctx.slot_key,
                    final_backoff,
                    rejected_up_to_unauth_seq,
                );
            }
        }
        detail.push_str(" (cache/backoff cleanup incomplete)");
    } else if !tombstone_handled_locked {
        clear_pending_unauth_if_fp(
            ctx.persist_cache_root,
            err_ctx.provider,
            err_ctx.slot_key,
            err_ctx.cred_fp,
        );
    }
}

fn handle_tier_b_fetch_err<T, FUsable, FBuild>(
    ctx: &crate::registry::ProviderProbeContext<'_>,
    req: &TierBSlotRequest<'_>,
    resolved: &ResolvedSlotAuth,
    err_ctx: &TierBErrorCtx<'_>,
    call: FetchErrCall<'_, T, FUsable>,
    build_fn: FBuild,
) -> (ProviderSnapshot, Option<PublishedBalanceStamp>, bool)
where
    T: DeserializeOwned,
    FUsable: Fn(&T, u64) -> bool,
    FBuild: FnOnce(&T, u64, SourceHealth, Option<RefreshAttempt>) -> ProviderSnapshot,
{
    let err_now = call.err_now;
    let err = call.err;
    let (backoff, kind, mut detail) = backoff_for_error(err, err_now, err_ctx.cred_fp);
    let is_unauth = matches!(err, TierBFetchError::Unauthorized(_));
    let persisted = persist_tier_b_fetch_err_with_locks(ctx, req, resolved, err_ctx, call);
    let final_backoff = persisted.effective_backoff.unwrap_or(backoff);
    let final_now = persisted.effective_now.unwrap_or(err_now);
    if persisted.lock_failed && !is_unauth {
        return (
            cache_lock_degraded(ctx, req, &resolved.entry.account_label),
            None,
            true,
        );
    }
    if !persisted.lock_failed && persisted.slot_changed {
        return (
            slot_changed_degraded(ctx, req, &resolved.entry.account_label),
            None,
            true,
        );
    }
    if !persisted.lock_failed
        && let Some(unauth) = persisted.existing_unauth
    {
        let (attempt, reason) = attempt_from_unauth_with_flag(
            &unauth,
            err_ctx.provider,
            persisted.unauth_cleanup.is_incomplete(),
        );
        return (
            build_failure_or_grace_snapshot(
                err_ctx.provider,
                err_ctx.entry,
                err_ctx.detected_path.clone(),
                attempt,
                &reason,
                None,
                build_fn,
            ),
            None,
            false,
        );
    }
    if is_unauth {
        finalize_unauth_cleanup_detail(
            ctx,
            err_ctx,
            persisted.lock_failed || persisted.unauth_cleanup.is_incomplete(),
            persisted.unauth_cleanup.handled_locked(),
            persisted.rejected_up_to_unauth_seq,
            &final_backoff,
            &mut detail,
        );
    }
    let mut attempt = make_attempt_failure(kind, final_now, &detail);
    attempt.retry_after_unix_secs = Some(final_backoff.retry_after_unix);
    let reason = if is_unauth {
        detail
    } else {
        format!(
            "{} balance probe failed ({detail})",
            err_ctx.provider.display_name()
        )
    };
    let grace_stamp = persisted
        .revalidated_grace
        .as_ref()
        .map(|s| PublishedBalanceStamp {
            observed_at: s.fetched_at_unix_secs,
            publish_seq: s
                .publish_seq
                .max(persisted.grace_versions.slot_publish_seq.unwrap_or(0)),
            unauth_seq: persisted.grace_versions.unauth_seq,
        });
    let effective_grace = if is_unauth {
        None
    } else {
        persisted.revalidated_grace
    };
    let snap = build_failure_or_grace_snapshot(
        err_ctx.provider,
        err_ctx.entry,
        err_ctx.detected_path.clone(),
        attempt,
        &reason,
        effective_grace,
        build_fn,
    );
    let persisted_obs_ts = if !is_unauth
        && ctx.persist_cache_root.is_some()
        && matches!(snap.state, ProviderState::Active { .. })
    {
        grace_stamp
    } else {
        None
    };
    (snap, persisted_obs_ts, false)
}

fn load_prioritized_backoff(
    fs: &dyn FileSystem,
    backoff_file: &str,
    slot_key: &str,
    cred_fp: &str,
    now_secs: u64,
) -> Option<ApiBackoffState> {
    let slot_backoff = load_slot_backoff(fs, backoff_file, slot_key, cred_fp, now_secs);
    let host_backoff = load_host_curl_missing_backoff(fs, now_secs);
    if slot_backoff
        .as_ref()
        .is_some_and(|b| b.reason == BACKOFF_REASON_UNAUTHORIZED)
    {
        slot_backoff
    } else {
        host_backoff.or(slot_backoff)
    }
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

fn check_resolved_slot_epoch(
    ctx: &crate::registry::ProviderProbeContext<'_>,
    req: &TierBSlotRequest<'_>,
    resolved: &ResolvedSlotAuth,
    err_ctx: &TierBErrorCtx<'_>,
) -> Result<SlotVersions, Box<ProviderSnapshot>> {
    match with_optional_auth_lock(resolved.disk_config_dir.as_deref(), || {
        Ok(slot_revision_matches(ctx.fs, resolved, req.provider))
    }) {
        Err(_) => {
            return Err(Box::new(cache_lock_degraded(
                ctx,
                req,
                &resolved.entry.account_label,
            )));
        }
        Ok(false) => {
            return Err(Box::new(slot_changed_degraded(
                ctx,
                req,
                &resolved.entry.account_label,
            )));
        }
        Ok(true) => {}
    }
    let Some(versions) = load_slot_epochs_only_from_fs(ctx.fs, req.provider, err_ctx.slot_key)
    else {
        return Err(Box::new(slot_changed_degraded(
            ctx,
            req,
            &resolved.entry.account_label,
        )));
    };
    if versions.slot_epoch != err_ctx.slot_epoch {
        return Err(Box::new(slot_changed_degraded(
            ctx,
            req,
            &resolved.entry.account_label,
        )));
    }
    Ok(versions)
}

enum PreHttpSlotCheck {
    Ready(SlotVersions),
    ActiveUnauth(ApiBackoffState, bool),
    Aborted(Box<ProviderSnapshot>),
}

fn check_resolved_slot_revision(
    ctx: &crate::registry::ProviderProbeContext<'_>,
    req: &TierBSlotRequest<'_>,
    resolved: &ResolvedSlotAuth,
    err_ctx: &TierBErrorCtx<'_>,
) -> PreHttpSlotCheck {
    let mut versions = match check_resolved_slot_epoch(ctx, req, resolved, err_ctx) {
        Ok(v) => v,
        Err(snap) => return PreHttpSlotCheck::Aborted(snap),
    };
    let check_now = ctx.clock.now_unix_secs();
    let mem_root = ctx
        .persist_cache_root
        .map(Path::to_path_buf)
        .or_else(|| fs_cache_root(ctx.fs));
    if let Some(pending) = load_pending_unauth_readonly(
        mem_root.as_deref(),
        req.provider,
        err_ctx.slot_key,
        Some(err_ctx.cred_fp),
        None,
        check_now,
    ) && pending.active_backoff
    {
        return PreHttpSlotCheck::ActiveUnauth(pending.backoff, true);
    }
    if let Some(backoff) = load_slot_backoff(
        ctx.fs,
        err_ctx.backoff_file,
        err_ctx.slot_key,
        err_ctx.cred_fp,
        check_now,
    ) && backoff.reason == BACKOFF_REASON_UNAUTHORIZED
    {
        return PreHttpSlotCheck::ActiveUnauth(backoff, false);
    }
    let Some((bal_evicted, bal_max, bal_slot_seq)) =
        load_balance_publish_seq_from_fs(ctx.fs, req.provider, err_ctx.slot_key)
    else {
        return PreHttpSlotCheck::Aborted(Box::new(slot_changed_degraded(
            ctx,
            req,
            &resolved.entry.account_label,
        )));
    };
    versions.evicted_floor = versions.evicted_floor.max(bal_evicted);
    versions.max_publish_seq = versions.max_publish_seq.max(bal_max);
    versions.slot_publish_seq = bal_slot_seq;
    PreHttpSlotCheck::Ready(versions)
}

enum DeferredPreProbe {
    Unauth(ApiBackoffState, bool),
    SlotChanged,
}

fn handle_deferred_unauth_before_probe<T, FBuild>(
    ctx: &crate::registry::ProviderProbeContext<'_>,
    req: &TierBSlotRequest<'_>,
    resolved: &ResolvedSlotAuth,
    err_ctx: &TierBErrorCtx<'_>,
    deferred: &ApiBackoffState,
    build_fn: FBuild,
) -> (Box<ProviderSnapshot>, bool)
where
    T: Serialize + DeserializeOwned,
    FBuild: FnOnce(&T, u64, SourceHealth, Option<RefreshAttempt>) -> ProviderSnapshot,
{
    if let Err(snap) = check_resolved_slot_epoch(ctx, req, resolved, err_ctx) {
        return (snap, true);
    }
    let mut still_incomplete = true;
    let mut effective_backoff = deferred.clone();
    if let Some(cache_root) = ctx.persist_cache_root {
        let replay = with_optional_auth_lock(resolved.disk_config_dir.as_deref(), || {
            if !slot_revision_matches(ctx.fs, resolved, req.provider) {
                return Ok(DeferredPreProbe::SlotChanged);
            }
            with_cache_lock(cache_root, |pace_dir| {
                if !slot_epoch_matches_locked(
                    pace_dir,
                    err_ctx.provider,
                    err_ctx.slot_key,
                    err_ctx.slot_epoch,
                ) {
                    return Ok(DeferredPreProbe::SlotChanged);
                }
                let lock_now = ctx.clock.now_unix_secs();
                Ok(
                    match replay_deferred_unauth_locked(
                        pace_dir,
                        ctx.persist_cache_root,
                        err_ctx,
                        lock_now,
                    ) {
                        DeferredUnauthReplay::ActiveBackoff(bo, incomplete) => {
                            DeferredPreProbe::Unauth(bo, incomplete)
                        }
                        DeferredUnauthReplay::PurgedExpiredBackoff {
                            purge_incomplete, ..
                        } => DeferredPreProbe::Unauth(deferred.clone(), purge_incomplete),
                        DeferredUnauthReplay::None => find_active_unauth_backoff_locked(
                            pace_dir,
                            err_ctx.backoff_file,
                            err_ctx.slot_key,
                            err_ctx.cred_fp,
                            lock_now,
                        )
                        .map_or(DeferredPreProbe::SlotChanged, |bo| {
                            DeferredPreProbe::Unauth(bo, false)
                        }),
                    },
                )
            })
        });
        match replay {
            Ok(DeferredPreProbe::Unauth(bo, inc)) => {
                effective_backoff = bo;
                still_incomplete = inc;
            }
            Ok(DeferredPreProbe::SlotChanged) => {
                return (
                    Box::new(slot_changed_degraded(
                        ctx,
                        req,
                        &resolved.entry.account_label,
                    )),
                    true,
                );
            }
            Err(_) => {}
        }
    }
    let (attempt, reason) =
        attempt_from_unauth_with_flag(&effective_backoff, req.provider, still_incomplete);
    (
        Box::new(build_failure_or_grace_snapshot(
            req.provider,
            &resolved.entry,
            req.detected_path.clone(),
            attempt,
            &reason,
            None,
            build_fn,
        )),
        false,
    )
}

fn try_purge_expired_pending_unauth(
    ctx: &crate::registry::ProviderProbeContext<'_>,
    req: &TierBSlotRequest<'_>,
    resolved: &ResolvedSlotAuth,
    err_ctx: &TierBErrorCtx<'_>,
) {
    let Some(cache_root) = ctx.persist_cache_root else {
        return;
    };
    let _ = with_optional_auth_lock(resolved.disk_config_dir.as_deref(), || {
        if !slot_revision_matches(ctx.fs, resolved, req.provider) {
            return Ok(false);
        }
        with_cache_lock(cache_root, |pace_dir| {
            if !slot_epoch_matches_locked(
                pace_dir,
                err_ctx.provider,
                err_ctx.slot_key,
                err_ctx.slot_epoch,
            ) {
                return Ok(false);
            }
            let lock_now = ctx.clock.now_unix_secs();
            let _ =
                replay_deferred_unauth_locked(pace_dir, ctx.persist_cache_root, err_ctx, lock_now);
            Ok(true)
        })
    });
}

enum CacheOrBackoff<T, FBuild> {
    Proceed(Option<CachedBalanceSlot<T>>, FBuild),
    Return(Box<ProviderSnapshot>, Option<PublishedBalanceStamp>, bool),
}

fn active_balance_stamp<T>(
    ctx: &crate::registry::ProviderProbeContext<'_>,
    snap: &ProviderSnapshot,
    slot: Option<&CachedBalanceSlot<T>>,
    unauth_seq: u64,
) -> Option<PublishedBalanceStamp> {
    if ctx.persist_cache_root.is_none() || !matches!(snap.state, ProviderState::Active { .. }) {
        return None;
    }
    slot.map(|s| PublishedBalanceStamp {
        observed_at: s.fetched_at_unix_secs,
        publish_seq: s.publish_seq,
        unauth_seq,
    })
}

fn try_serve_backoff_or_fresh_cache<T, FBuild>(
    ctx: &crate::registry::ProviderProbeContext<'_>,
    req: &TierBSlotRequest<'_>,
    resolved: &ResolvedSlotAuth,
    err_ctx: &TierBErrorCtx<'_>,
    grace_slot: Option<CachedBalanceSlot<T>>,
    build_fn: FBuild,
) -> CacheOrBackoff<T, FBuild>
where
    T: Serialize + DeserializeOwned,
    FBuild: FnOnce(&T, u64, SourceHealth, Option<RefreshAttempt>) -> ProviderSnapshot,
{
    let check_now = ctx.clock.now_unix_secs();
    let mut grace_slot = grace_slot;
    let mem_root = ctx
        .persist_cache_root
        .map(Path::to_path_buf)
        .or_else(|| fs_cache_root(ctx.fs));
    if let Some(pending) = load_pending_unauth_readonly(
        mem_root.as_deref(),
        req.provider,
        err_ctx.slot_key,
        Some(err_ctx.cred_fp),
        None,
        check_now,
    ) {
        if pending.active_backoff {
            let (snap, aborted) = handle_deferred_unauth_before_probe(
                ctx,
                req,
                resolved,
                err_ctx,
                &pending.backoff,
                build_fn,
            );
            return CacheOrBackoff::Return(snap, None, aborted);
        }
        grace_slot = None;
        try_purge_expired_pending_unauth(ctx, req, resolved, err_ctx);
    }
    if let Some(backoff) = load_prioritized_backoff(
        ctx.fs,
        err_ctx.backoff_file,
        err_ctx.slot_key,
        err_ctx.cred_fp,
        check_now,
    ) {
        let post_versions = match check_resolved_slot_epoch(ctx, req, resolved, err_ctx) {
            Ok(v) => v,
            Err(snap) => return CacheOrBackoff::Return(snap, None, true),
        };
        let (attempt, reason) = attempt_from_backoff(&backoff, req.provider);
        let grace_stamp = grace_slot.as_ref().map(|s| PublishedBalanceStamp {
            observed_at: s.fetched_at_unix_secs,
            publish_seq: s.publish_seq,
            unauth_seq: post_versions.unauth_seq,
        });
        let snap = build_failure_or_grace_snapshot(
            req.provider,
            &resolved.entry,
            req.detected_path.clone(),
            attempt,
            &reason,
            grace_slot,
            build_fn,
        );
        let obs_ts = if ctx.persist_cache_root.is_some()
            && matches!(snap.state, ProviderState::Active { .. })
        {
            grace_stamp
        } else {
            None
        };
        return CacheOrBackoff::Return(Box::new(snap), obs_ts, false);
    }
    if !ctx.force_live
        && let Some(cached) = grace_slot
            .as_ref()
            .filter(|s| check_now.saturating_sub(s.fetched_at_unix_secs) <= TIER_B_FRESH_TTL_SECS)
    {
        let post_versions = match check_resolved_slot_epoch(ctx, req, resolved, err_ctx) {
            Ok(v) => v,
            Err(snap) => return CacheOrBackoff::Return(snap, None, true),
        };
        // Serve unexpired fresh cache hits as `LiveApi` so routine sweeps stay current and keep
        // allowance history continuous in the `api` scope.
        let snap = build_fn(
            &cached.payload,
            cached.fetched_at_unix_secs,
            SourceHealth::LiveApi,
            None,
        );
        let obs_ts = active_balance_stamp(ctx, &snap, Some(cached), post_versions.unauth_seq);
        return CacheOrBackoff::Return(
            Box::new(attach_slot_identity(
                snap,
                &resolved.entry.account_label,
                req.detected_path.clone(),
            )),
            obs_ts,
            false,
        );
    }
    CacheOrBackoff::Proceed(grace_slot, build_fn)
}

fn initial_tier_b_slot_meta(
    req: &TierBSlotRequest<'_>,
    pre_publish_floor: u64,
    pre_slot_publish_seq: Option<u64>,
) -> crate::registry::TierBProbedSlot {
    crate::registry::TierBProbedSlot {
        provider: req.provider,
        account_label: req.entry.account_label.clone(),
        region: req.entry.region,
        key_scope: req.entry.key_scope,
        revision: req.entry.revision,
        cred_fingerprint: None,
        slot_epoch: None,
        balance_observed_at: None,
        balance_publish_seq: None,
        pre_unauth_seq: None,
        pre_publish_floor,
        pre_slot_publish_seq,
        aborted_mid_sweep: false,
    }
}

fn probed_slot_meta(
    provider: ProviderId,
    entry: &AuthIndexEntry,
    cred_fingerprint: Option<String>,
    slot_epoch: Option<u64>,
    stamp: Option<PublishedBalanceStamp>,
    pre_pub: (u64, Option<u64>),
    aborted_mid_sweep: bool,
) -> crate::registry::TierBProbedSlot {
    crate::registry::TierBProbedSlot {
        provider,
        account_label: entry.account_label.clone(),
        region: entry.region,
        key_scope: entry.key_scope,
        revision: entry.revision,
        cred_fingerprint,
        slot_epoch,
        balance_observed_at: stamp.map(|s| s.observed_at),
        balance_publish_seq: stamp.map(|s| s.publish_seq),
        pre_unauth_seq: stamp.map(|s| s.unauth_seq),
        pre_publish_floor: pre_pub.0,
        pre_slot_publish_seq: pre_pub.1,
        aborted_mid_sweep,
    }
}

fn resolve_slot_failure_meta(
    provider: ProviderId,
    fail: &SlotResolveFailure,
    initial_meta: crate::registry::TierBProbedSlot,
    pre_pub: (u64, Option<u64>),
) -> crate::registry::TierBProbedSlot {
    fail.live_entry.as_ref().map_or(
        crate::registry::TierBProbedSlot {
            aborted_mid_sweep: fail.aborted_mid_sweep,
            ..initial_meta
        },
        |live| {
            probed_slot_meta(
                provider,
                live,
                None,
                None,
                None,
                pre_pub,
                fail.aborted_mid_sweep,
            )
        },
    )
}

struct TierBHttpDispatch<T> {
    now_secs: u64,
    fetch_pre_versions: SlotVersions,
    grace_slot: Option<CachedBalanceSlot<T>>,
}

struct TierBFetchFns<FFetch, FUsable, FBuild> {
    fetch: FFetch,
    is_usable: FUsable,
    build: FBuild,
}

fn execute_tier_b_http_and_finalize<T, FFetch, FUsable, FBuild>(
    ctx: &crate::registry::ProviderProbeContext<'_>,
    req: &TierBSlotRequest<'_>,
    resolved: &ResolvedSlotAuth,
    err_ctx: &TierBErrorCtx<'_>,
    dispatch: TierBHttpDispatch<T>,
    fns: TierBFetchFns<FFetch, FUsable, FBuild>,
) -> (ProviderSnapshot, Option<PublishedBalanceStamp>, bool)
where
    T: Serialize + DeserializeOwned,
    FFetch: FnOnce(&AuthIndexEntry, &str) -> Result<T, TierBFetchError>,
    FUsable: Fn(&T, u64) -> bool,
    FBuild: FnOnce(&T, u64, SourceHealth, Option<RefreshAttempt>) -> ProviderSnapshot,
{
    let err = match (fns.fetch)(&resolved.entry, &resolved.secret) {
        Ok(payload) if (fns.is_usable)(&payload, ctx.clock.now_unix_secs()) => {
            let ok_req = PublishOkRequest {
                payload,
                fetch_started_at: dispatch.now_secs,
                pre_versions: dispatch.fetch_pre_versions,
                is_usable_fn: &fns.is_usable,
            };
            return publish_tier_b_ok(ctx, req, resolved, err_ctx, ok_req, fns.build);
        }
        Ok(_) => {
            TierBFetchError::Transient("upstream balance payload invalid or expired".to_owned())
        }
        Err(err) => err,
    };
    let call = FetchErrCall {
        fetch_started_at: dispatch.now_secs,
        err_now: ctx.clock.now_unix_secs(),
        pre_versions: dispatch.fetch_pre_versions,
        err: &err,
        grace_slot: dispatch.grace_slot,
        is_usable_fn: &fns.is_usable,
    };
    handle_tier_b_fetch_err(ctx, req, resolved, err_ctx, call, fns.build)
}

fn finish_pre_http_unauth<T, FBuild>(
    ctx: &crate::registry::ProviderProbeContext<'_>,
    req: &TierBSlotRequest<'_>,
    resolved: &ResolvedSlotAuth,
    err_ctx: &TierBErrorCtx<'_>,
    unauth: &ApiBackoffState,
    from_pending: bool,
    build_fn: FBuild,
) -> (ProviderSnapshot, bool)
where
    T: Serialize + DeserializeOwned,
    FBuild: FnOnce(&T, u64, SourceHealth, Option<RefreshAttempt>) -> ProviderSnapshot,
{
    if from_pending {
        let (snap, aborted) =
            handle_deferred_unauth_before_probe(ctx, req, resolved, err_ctx, unauth, build_fn);
        return (*snap, aborted);
    }
    let (attempt, reason) = attempt_from_backoff(unauth, req.provider);
    let snap = build_failure_or_grace_snapshot(
        req.provider,
        &resolved.entry,
        req.detected_path.clone(),
        attempt,
        &reason,
        None,
        build_fn,
    );
    (snap, false)
}

pub(super) fn probe_tier_b_slot<T, FFetch, FUsable, FBuild>(
    ctx: &crate::registry::ProviderProbeContext<'_>,
    req: &TierBSlotRequest<'_>,
    fetch_fn: FFetch,
    is_usable_fn: FUsable,
    build_fn: FBuild,
) -> (ProviderSnapshot, crate::registry::TierBProbedSlot)
where
    T: Serialize + DeserializeOwned,
    FFetch: FnOnce(&AuthIndexEntry, &str) -> Result<T, TierBFetchError>,
    FUsable: Fn(&T, u64) -> bool,
    FBuild: FnOnce(&T, u64, SourceHealth, Option<RefreshAttempt>) -> ProviderSnapshot,
{
    let init_slot_key =
        tier_b_cache_slot_key(req.provider, &req.entry.account_label, req.entry.region);
    let pre_pub = sample_slot_publish_versions_best_effort(ctx.fs, req.provider, &init_slot_key);
    let initial_meta = initial_tier_b_slot_meta(req, pre_pub.0, pre_pub.1);
    let Some([balance_file, backoff_file]) = provider_balance_cache_files(req.provider) else {
        let snap = make_degraded(
            req.provider,
            req.detected_path.clone(),
            "provider does not support balance caching",
        );
        return (
            attach_slot_identity(snap, &req.entry.account_label, req.detected_path.clone()),
            initial_meta,
        );
    };
    let resolved = match resolve_slot_and_secret(ctx, req) {
        Ok(r) => r,
        Err(fail) => {
            return (
                fail.snapshot.clone(),
                resolve_slot_failure_meta(req.provider, &fail, initial_meta, pre_pub),
            );
        }
    };
    let cred_fp = hash_cred_generation(req.cred_tag, resolved.secret.as_bytes());
    let now_secs = ctx.clock.now_unix_secs();
    let grace_slot = load_cached_slot::<T>(
        ctx.fs,
        req.provider,
        &resolved.slot_key,
        &cred_fp,
        now_secs,
        TIER_B_GRACE_TTL_SECS,
    )
    .filter(|s| is_usable_fn(&s.payload, now_secs));
    let err_ctx = TierBErrorCtx {
        provider: req.provider,
        entry: &resolved.entry,
        detected_path: req.detected_path.clone(),
        balance_file,
        backoff_file,
        slot_key: &resolved.slot_key,
        cred_fp: &cred_fp,
        slot_epoch: resolved.versions.slot_epoch,
    };
    let meta_with = |stamp: Option<PublishedBalanceStamp>, aborted: bool| {
        probed_slot_meta(
            req.provider,
            &resolved.entry,
            Some(cred_fp.clone()),
            Some(resolved.versions.slot_epoch),
            stamp,
            pre_pub,
            aborted,
        )
    };
    let (grace_slot, build_fn) =
        match try_serve_backoff_or_fresh_cache(ctx, req, &resolved, &err_ctx, grace_slot, build_fn)
        {
            CacheOrBackoff::Proceed(g, b) => (g, b),
            CacheOrBackoff::Return(snap, obs_ts, aborted) => {
                return (*snap, meta_with(obs_ts, aborted));
            }
        };
    let fetch_pre_versions = match check_resolved_slot_revision(ctx, req, &resolved, &err_ctx) {
        PreHttpSlotCheck::Ready(v) => v,
        PreHttpSlotCheck::ActiveUnauth(unauth, from_pending) => {
            let (snap, aborted) = finish_pre_http_unauth(
                ctx,
                req,
                &resolved,
                &err_ctx,
                &unauth,
                from_pending,
                build_fn,
            );
            return (snap, meta_with(None, aborted));
        }
        PreHttpSlotCheck::Aborted(snap) => return (*snap, meta_with(None, true)),
    };
    let (snap, obs_ts, aborted) = execute_tier_b_http_and_finalize(
        ctx,
        req,
        &resolved,
        &err_ctx,
        TierBHttpDispatch {
            now_secs,
            fetch_pre_versions,
            grace_slot,
        },
        TierBFetchFns {
            fetch: fetch_fn,
            is_usable: is_usable_fn,
            build: build_fn,
        },
    );
    (snap, meta_with(obs_ts, aborted))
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

    fn unescape_curl_quoted(raw: &str) -> String {
        let mut out = String::with_capacity(raw.len());
        let mut chars = raw.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('\\') | None => out.push('\\'),
                    Some('"') => out.push('"'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                }
            } else {
                out.push(ch);
            }
        }
        out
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
                .map_or_default(unescape_curl_quoted);
            let bearer = stdin_payload
                .lines()
                .find_map(|l| {
                    l.strip_prefix("header = \"Authorization: ")
                        .and_then(|r| r.strip_suffix('"'))
                })
                .map_or_default(unescape_curl_quoted);
            let auth_hit = self
                .auth_responses
                .lock()
                .ok()
                .and_then(|map| map.get(&(url.clone(), bearer)).cloned());
            let resp = auth_hit.unwrap_or_else(|| {
                self.responses
                    .lock()
                    .ok()
                    .and_then(|map| map.get(&url).cloned())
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
            r#"{"schema_version":2,"slots":{"default":{"fetched_at_unix_secs":1765000000,"cred_fingerprint":"fp","payload":{"x":1}}}}"#,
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
                ProviderId::OpenRouter,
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
                        publish_seq: 0,
                        unauth_seq: 0,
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
                    publish_seq: 0,
                    unauth_seq: 0,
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
                publish_seq: 0,
                unauth_seq: 0,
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
                    publish_seq: 0,
                    unauth_seq: 0,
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
        let (_, failed) = invalidate_tier_b_slot_caches(
            &xdg_cache.join("pace"),
            ProviderId::OpenRouter,
            &["acct0"],
        );
        assert_eq!(failed.len(), 0);
        assert!(load_host_curl_missing_backoff(&fs_xdg, 1_765_000_020).is_some());
        let after_inval: BalanceCacheFile<serde_json::Value> =
            load_map_from_fs(&fs_xdg, "openrouter-balance.json").ok_or("siblings kept")?;
        assert!(!after_inval.slots.contains_key("acct0"));
        assert!(after_inval.slots.contains_key("acct1"));
        Ok(())
    }

    #[test]
    fn tier_b_aggregate_cap_eviction_and_backoff_timestamp_validation()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let xdg_cache = tmp.path().join("xdg-cache");
        let fs_xdg = SplitCacheFs {
            inner: RealFileSystem::with_home(tmp.path().join("home").to_string_lossy().as_ref()),
            config_dir: None,
            cache_dir: Some(xdg_cache.to_string_lossy().into_owned()),
        };
        // Multiple valid entries exceeding 64 KiB evict oldest balance slots, preserving newest.
        let chunk = "a".repeat(20_000);
        for (i, ts) in [
            (0_u64, 1_765_000_000_u64),
            (1, 1_765_000_010),
            (2, 1_765_000_020),
            (3, 1_765_000_030),
        ] {
            save_cached_slot(
                &xdg_cache,
                "openrouter-balance.json",
                &format!("s{i}"),
                CachedBalanceSlot {
                    fetched_at_unix_secs: ts,
                    publish_seq: 0,
                    unauth_seq: 0,
                    cred_fingerprint: format!("fp{i}"),
                    payload: serde_json::json!({"blob": chunk}),
                },
                1_765_000_040,
            );
        }
        let trimmed: BalanceCacheFile<serde_json::Value> =
            load_map_from_fs(&fs_xdg, "openrouter-balance.json").ok_or("expected trimmed map")?;
        assert!(!trimmed.slots.contains_key("s0"));
        assert!(trimmed.slots.contains_key("s1"));
        assert!(trimmed.slots.contains_key("s2"));
        assert!(trimmed.slots.contains_key("s3"));

        // Aggregate 64 KiB backoff eviction drops soonest `retry_after_unix` while preserving longer siblings.
        let mut bo_map = BackoffMapFile {
            schema_version: TIER_B_CACHE_SCHEMA_VERSION,
            slots: BTreeMap::new(),
        };
        let long_pad = "r".repeat(18_000);
        for (k, written, retry) in [
            ("soon", 1_765_000_030_u64, 1_765_000_050_u64),
            ("mid", 1_765_000_010, 1_765_000_200),
            ("late1", 1_765_000_005, 1_765_000_300),
            ("late2", 1_765_000_001, 1_765_000_400),
        ] {
            bo_map.slots.insert(
                k.to_owned(),
                ApiBackoffState {
                    retry_after_unix: retry,
                    written_at_unix: written,
                    cred_fingerprint: Some("fp".to_owned()),
                    reason: long_pad.clone(),
                },
            );
        }
        let pace_dir = xdg_cache.join("pace");
        fs::create_dir_all(&pace_dir)?;
        trim_and_write_backoff_map(&pace_dir, "openrouter-backoff.json", &mut bo_map, None);
        let trimmed_bo: BackoffMapFile =
            load_map_from_fs(&fs_xdg, "openrouter-backoff.json").ok_or("expected backoff map")?;
        assert!(!trimmed_bo.slots.contains_key("soon"));
        assert!(trimmed_bo.slots.contains_key("mid"));
        assert!(trimmed_bo.slots.contains_key("late1"));
        assert!(trimmed_bo.slots.contains_key("late2"));

        // Invalid backoff timestamps: span > max_ttl or written_at > retry_after.
        let span_too_long = ApiBackoffState {
            retry_after_unix: 1_400,
            written_at_unix: 0,
            cred_fingerprint: Some("fp".to_owned()),
            reason: BACKOFF_REASON_TRANSIENT.to_owned(),
        };
        assert!(!is_valid_active_backoff(&span_too_long, 1_000));
        let inverted = ApiBackoffState {
            retry_after_unix: 1_050,
            written_at_unix: 1_060,
            cred_fingerprint: Some("fp".to_owned()),
            reason: BACKOFF_REASON_TRANSIENT.to_owned(),
        };
        assert!(!is_valid_active_backoff(&inverted, 1_000));
        Ok(())
    }

    #[test]
    fn tier_b_concurrent_401_beats_500_host_backoff_and_stub_unescapes_keys()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let clock = pace_core::VirtualClock::new(1_765_000_000);
        let store = test_support::MockSecretStore::new();
        let secret = r#"sk-"quote"\slash"#;
        store.insert(ProviderId::OpenRouter, "default", secret);

        // StubCurlRunner unescapes `\"` and `\\` in curl header values.
        let cmd = test_support::StubCurlRunner::new();
        cmd.on_url_bearer(
            crate::openrouter::OPENROUTER_KEY_URL,
            secret,
            200,
            r#"{"data":{"limit":20.0,"limit_remaining":10.0}}"#,
        );
        let entry = AuthIndexEntry {
            provider_id: ProviderId::OpenRouter,
            account_label: "default".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: 1_765_000_000,
            revision: 1,
        };
        let mut idx = AuthIndex::default();
        idx.upsert(entry)?;
        let ctx = crate::registry::ProviderProbeContext {
            fs: &fs,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache_root),
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &idx,
        };
        let ok = crate::openrouter::probe_slots(&ctx);
        assert_eq!(ok.snapshot.source_health, SourceHealth::LiveApi);

        // Seed active unauthorized backoff AND host curl_missing backoff; 401 MUST win.
        let fp = hash_cred_generation("openrouter", secret.as_bytes());
        save_host_curl_missing_backoff(
            &cache_root,
            &ApiBackoffState {
                retry_after_unix: 1_765_001_000,
                written_at_unix: 1_765_000_000,
                cred_fingerprint: None,
                reason: BACKOFF_REASON_CURL_MISSING.to_owned(),
            },
        );
        save_slot_backoff(
            &cache_root,
            "openrouter-backoff.json",
            "default",
            ApiBackoffState {
                retry_after_unix: 1_765_000_300,
                written_at_unix: 1_765_000_000,
                cred_fingerprint: Some(fp),
                reason: BACKOFF_REASON_UNAUTHORIZED.to_owned(),
            },
            1_765_000_000,
        );
        let won = crate::openrouter::probe_slots(&ctx);
        assert!(matches!(won.snapshot.state, ProviderState::Degraded { .. }));
        assert_eq!(
            won.snapshot.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::AuthExpired)
        );
        Ok(())
    }

    #[test]
    fn tier_b_concurrent_500_does_not_overwrite_401_or_resurrect_grace()
    -> Result<(), Box<dyn std::error::Error>> {
        let (now, tmp) = (1_765_000_000_u64, TempDir::new()?);
        let cache_root = tmp.path().join(".cache");
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let (clock, store, secret) = (
            pace_core::VirtualClock::new(now),
            test_support::MockSecretStore::new(),
            "sk-or-race-401-500",
        );
        store.insert(ProviderId::OpenRouter, "default", secret);
        let fp = hash_cred_generation("openrouter", secret.as_bytes());
        let entry = AuthIndexEntry {
            provider_id: ProviderId::OpenRouter,
            account_label: "default".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: now,
            revision: 1,
        };
        let mut idx = AuthIndex::default();
        idx.upsert(entry.clone())?;
        let req = TierBSlotRequest {
            provider: ProviderId::OpenRouter,
            cred_tag: "openrouter",
            entry: &entry,
            detected_path: None,
        };
        let resolved = ResolvedSlotAuth {
            entry: entry.clone(),
            secret: secret.to_owned(),
            slot_key: "default".to_owned(),
            versions: SlotVersions::default(),
            disk_config_dir: None,
        };
        let err_ctx = TierBErrorCtx {
            provider: ProviderId::OpenRouter,
            entry: &entry,
            detected_path: None,
            balance_file: "openrouter-balance.json",
            backoff_file: "openrouter-backoff.json",
            slot_key: "default",
            cred_fp: &fp,
            slot_epoch: 0,
        };
        let unauth = ApiBackoffState {
            retry_after_unix: now + 300,
            written_at_unix: now,
            cred_fingerprint: Some(fp.clone()),
            reason: BACKOFF_REASON_UNAUTHORIZED.to_owned(),
        };
        save_slot_backoff(
            &cache_root,
            "openrouter-backoff.json",
            "default",
            unauth,
            now,
        );
        let cmd = test_support::StubCurlRunner::new();
        let ctx = crate::registry::ProviderProbeContext {
            fs: &fs,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache_root),
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &idx,
        };
        let stale_grace = Some(amt_balance_slot(now, 0, &fp, 99.0));
        let err = TierBFetchError::Transient("HTTP 500".to_owned());
        let always_usable = |_: &serde_json::Value, _: u64| true;
        let call = FetchErrCall {
            fetch_started_at: now,
            err_now: now,
            pre_versions: SlotVersions::default(),
            err: &err,
            grace_slot: stale_grace,
            is_usable_fn: &always_usable,
        };
        let (snap, _, _) =
            handle_tier_b_fetch_err(&ctx, &req, &resolved, &err_ctx, call, build_amt_test_snap);
        assert!(matches!(snap.state, ProviderState::Degraded { .. }));
        assert_eq!(
            snap.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::AuthExpired)
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn tier_b_symlink_ancestor_and_unreadable_map_preserve_siblings_and_snapshot()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = TempDir::new()?;
        let real_cfg = tmp.path().join("real/config/pace");
        fs::create_dir_all(&real_cfg)?;
        fs::write(
            real_cfg.join(AUTH_INDEX_FILE_NAME),
            r#"{"schema_version":1,"entries":[]}"#,
        )?;
        std::os::unix::fs::symlink(tmp.path().join("real"), tmp.path().join("link"))?;
        let fs_anc = SplitCacheFs {
            inner: RealFileSystem::with_home(tmp.path().join("home").to_string_lossy().as_ref()),
            config_dir: Some(
                tmp.path()
                    .join("link/config")
                    .to_string_lossy()
                    .into_owned(),
            ),
            cache_dir: None,
        };
        assert!(matches!(
            crate::secret_store::load_auth_index(&fs_anc),
            AuthIndexLoad::Missing
        ));

        // Symlinked cache dir refuses to unlink `last-snapshot.json`.
        let real_cache_root = tmp.path().join("real-cache-parent");
        let real_cache = real_cache_root.join("pace");
        fs::create_dir_all(&real_cache)?;
        fs::write(real_cache.join("last-snapshot.json"), "{}")?;
        let sym_pace = tmp.path().join("sym-cache-pace");
        std::os::unix::fs::symlink(&real_cache, &sym_pace)?;
        let (_, sym_failed) =
            invalidate_tier_b_slot_caches(&sym_pace, ProviderId::OpenRouter, &["acct0"]);
        assert_ne!(sym_failed, [] as [String; 0]);
        assert!(real_cache.join("last-snapshot.json").exists());

        // Unreadable map (0o000) preserves sibling file contents on cleanup and save.
        let bal_path = real_cache.join("openrouter-balance.json");
        let original = r#"{"schema_version":2,"slots":{"acct0":{"fetched_at_unix_secs":1765000000,"cred_fingerprint":"fp0","payload":{"x":1}},"acct1":{"fetched_at_unix_secs":1765000000,"cred_fingerprint":"fp1","payload":{"x":2}}}}"#;
        fs::write(&bal_path, original)?;
        fs::set_permissions(&bal_path, fs::Permissions::from_mode(0o000))?;
        let is_non_root = fs::read(&bal_path).is_err();
        let (_, io_failed) =
            invalidate_tier_b_slot_caches(&real_cache, ProviderId::OpenRouter, &["acct0"]);
        save_cached_slot(
            &real_cache_root,
            "openrouter-balance.json",
            "acct0",
            CachedBalanceSlot {
                fetched_at_unix_secs: 1_765_000_010,
                publish_seq: 0,
                unauth_seq: 0,
                cred_fingerprint: "fp0".to_owned(),
                payload: serde_json::json!({"x": 3}),
            },
            1_765_000_010,
        );
        fs::set_permissions(&bal_path, fs::Permissions::from_mode(0o600))?;
        if is_non_root {
            assert!(
                io_failed
                    .iter()
                    .any(|e| e.contains("openrouter-balance.json")),
                "expected unreadable map error, got: {io_failed:?}"
            );
            assert_eq!(fs::read_to_string(&bal_path)?, original);
        }
        Ok(())
    }

    struct AtomicClock(std::sync::atomic::AtomicU64);
    impl pace_core::Clock for AtomicClock {
        fn now_unix_secs(&self) -> u64 {
            self.0.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    fn build_openrouter_test_snap(
        _: &serde_json::Value,
        ts: u64,
        h: SourceHealth,
        att: Option<RefreshAttempt>,
    ) -> ProviderSnapshot {
        build_active_balance_snapshot(
            ProviderId::OpenRouter,
            "OpenRouter",
            CreditBalanceEntry::new("USD", Some(5.0), None, None, None, Some(ts))
                .into_iter()
                .collect(),
            h,
            att,
            None,
        )
    }

    #[test]
    fn tier_b_lock_failure_and_disappearing_config_fail_closed()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cfg_root = tmp.path().join(".config");
        let cfg_pace = cfg_root.join("pace");
        let cache_root = tmp.path().join(".cache");
        let cache_pace = cache_root.join("pace");
        fs::create_dir_all(&cache_pace)?;
        let mut idx = AuthIndex::default();
        idx.upsert(AuthIndexEntry {
            provider_id: ProviderId::OpenRouter,
            account_label: "default".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: 1_765_000_000,
            revision: 0,
        })?;
        crate::secret_store::save_auth_index_to_dir(&cfg_root, &idx)?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let AuthIndexLoad::Loaded(disk_idx) = crate::secret_store::load_auth_index(&fs_handle)
        else {
            return Err("expected disk auth index".into());
        };
        let store = test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-key");
        let cmd = test_support::StubCurlRunner::new();
        let clock = AtomicClock(std::sync::atomic::AtomicU64::new(1_765_000_000));
        let entry = disk_idx.entries[0].clone();
        let req = TierBSlotRequest {
            provider: ProviderId::OpenRouter,
            entry: &entry,
            detected_path: None,
            cred_tag: "or",
        };
        let ctx = crate::registry::ProviderProbeContext {
            fs: &fs_handle,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache_root),
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &disk_idx,
        };

        // 1. Directory at tier-b-cache.lock reports cache lock failure, NOT slot rotation.
        let _ = fs::remove_file(cache_pace.join(TIER_B_CACHE_LOCK_FILE));
        fs::create_dir_all(cache_pace.join(TIER_B_CACHE_LOCK_FILE))?;
        let (lock_err, _) = probe_tier_b_slot(
            &ctx,
            &req,
            |_, _| Ok(serde_json::json!({"ok": true})),
            |_, _| true,
            build_openrouter_test_snap,
        );
        let ProviderState::Degraded { reason } = &lock_err.state else {
            return Err("expected degraded on lock dir".into());
        };
        assert!(reason.as_str().contains("cache lock"), "{reason}");
        assert!(!reason.as_str().contains("slot changed"), "{reason}");
        fs::remove_dir(cache_pace.join(TIER_B_CACHE_LOCK_FILE))?;

        // 2. Disappearing config dir after disk load fails closed without calling HTTP.
        fs::remove_dir_all(&cfg_pace)?;
        let mut called = false;
        let (gone, _) = probe_tier_b_slot(
            &ctx,
            &req,
            |_, _| {
                called = true;
                Ok(serde_json::json!({"ok": true}))
            },
            |_, _| true,
            build_openrouter_test_snap,
        );
        assert!(!called);
        assert!(matches!(gone.state, ProviderState::Degraded { .. }));
        Ok(())
    }

    #[test]
    fn tier_b_grace_ttl_expiry_during_http_refuses_grace() -> Result<(), Box<dyn std::error::Error>>
    {
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = test_support::StubCurlRunner::new();
        let clock = AtomicClock(std::sync::atomic::AtomicU64::new(1_765_001_799));
        let store = test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-key");
        let mut idx = AuthIndex::default();
        idx.upsert(AuthIndexEntry {
            provider_id: ProviderId::OpenRouter,
            account_label: "default".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: 1_765_000_000,
            revision: 0,
        })?;
        let fp = hash_cred_generation("or", b"fake-or-key");
        save_cached_slot(
            &cache_root,
            "openrouter-balance.json",
            "default",
            CachedBalanceSlot {
                fetched_at_unix_secs: 1_765_000_000,
                publish_seq: 0,
                unauth_seq: 0,
                cred_fingerprint: fp,
                payload: serde_json::json!({"ok": true}),
            },
            1_765_000_000,
        );
        let entry = idx.entries[0].clone();
        let req = TierBSlotRequest {
            provider: ProviderId::OpenRouter,
            entry: &entry,
            detected_path: None,
            cred_tag: "or",
        };
        let ctx = crate::registry::ProviderProbeContext {
            fs: &fs_handle,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache_root),
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &idx,
        };
        let (expired_grace, _) = probe_tier_b_slot(
            &ctx,
            &req,
            |_, _| {
                clock
                    .0
                    .store(1_765_001_801, std::sync::atomic::Ordering::SeqCst);
                Err(TierBFetchError::Transient("HTTP 500".to_owned()))
            },
            |_, _| true,
            build_openrouter_test_snap,
        );
        assert!(matches!(
            expired_grace.state,
            ProviderState::Degraded { .. }
        ));
        Ok(())
    }

    #[test]
    fn tier_b_concurrent_401_beats_200_and_500_end_to_end() -> Result<(), Box<dyn std::error::Error>>
    {
        for is_200 in [true, false] {
            let tmp = TempDir::new()?;
            let cache_root = tmp.path().join(".cache");
            let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
            let cmd = test_support::StubCurlRunner::new();
            let clock = AtomicClock(std::sync::atomic::AtomicU64::new(1_765_000_000));
            let store = test_support::MockSecretStore::new();
            store.insert(ProviderId::OpenRouter, "default", "fake-or-race");
            let mut idx = AuthIndex::default();
            idx.upsert(AuthIndexEntry {
                provider_id: ProviderId::OpenRouter,
                account_label: "default".to_owned(),
                region: None,
                key_scope: None,
                updated_at_unix_secs: 1_765_000_000,
                revision: 0,
            })?;
            let fp = hash_cred_generation("or", b"fake-or-race");
            save_cached_slot(
                &cache_root,
                "openrouter-balance.json",
                "default",
                CachedBalanceSlot {
                    fetched_at_unix_secs: 1_765_000_000,
                    publish_seq: 0,
                    unauth_seq: 0,
                    cred_fingerprint: fp,
                    payload: serde_json::json!({"ok": true}),
                },
                1_765_000_000,
            );
            let entry = idx.entries[0].clone();
            let req = TierBSlotRequest {
                provider: ProviderId::OpenRouter,
                entry: &entry,
                detected_path: None,
                cred_tag: "or",
            };
            let ctx = crate::registry::ProviderProbeContext {
                fs: &fs_handle,
                cmd: &cmd,
                clock: &clock,
                cache: &crate::cache::CacheLoad::Missing,
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: true,
                secret_store: &store,
                auth_index: &idx,
            };
            let outer_calls = std::sync::atomic::AtomicUsize::new(0);
            let inner_calls = std::sync::atomic::AtomicUsize::new(0);
            let (won, _) = probe_tier_b_slot(
                &ctx,
                &req,
                |_, _| {
                    outer_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let (inner, _) = probe_tier_b_slot(
                        &ctx,
                        &req,
                        |_, _| {
                            inner_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            Err(TierBFetchError::Unauthorized(401))
                        },
                        |_, _| true,
                        build_openrouter_test_snap,
                    );
                    assert_eq!(
                        inner.last_attempt.as_ref().map(|a| a.kind),
                        Some(RefreshAttemptKind::AuthExpired)
                    );
                    if is_200 {
                        Ok(serde_json::json!({"ok": true}))
                    } else {
                        Err(TierBFetchError::Transient("HTTP 500".to_owned()))
                    }
                },
                |_, _| true,
                build_openrouter_test_snap,
            );
            assert_eq!(outer_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(inner_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
            assert_eq!(
                won.last_attempt.as_ref().map(|a| a.kind),
                Some(RefreshAttemptKind::AuthExpired)
            );
            assert!(!cache_root.join("pace/openrouter-balance.json").exists());
        }
        Ok(())
    }

    #[test]
    fn unauthorized_reports_incomplete_cleanup_when_cache_lock_fails()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let cache_pace = cache_root.join("pace");
        let fp = hash_cred_generation("or", b"fake-or-lockfail");
        save_cached_slot(
            &cache_root,
            "openrouter-balance.json",
            "default",
            CachedBalanceSlot {
                fetched_at_unix_secs: 1_765_000_000,
                publish_seq: 0,
                unauth_seq: 0,
                cred_fingerprint: fp,
                payload: serde_json::json!({"ok": true}),
            },
            1_765_000_000,
        );
        let _ = fs::remove_file(cache_pace.join(TIER_B_CACHE_LOCK_FILE));
        fs::create_dir_all(cache_pace.join(TIER_B_CACHE_LOCK_FILE))?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = test_support::StubCurlRunner::new();
        let clock = AtomicClock(std::sync::atomic::AtomicU64::new(1_765_000_000));
        let store = test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-lockfail");
        let mut idx = AuthIndex::default();
        idx.upsert(AuthIndexEntry {
            provider_id: ProviderId::OpenRouter,
            account_label: "default".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: 1_765_000_000,
            revision: 0,
        })?;
        let entry = idx.entries[0].clone();
        let req = TierBSlotRequest {
            provider: ProviderId::OpenRouter,
            entry: &entry,
            detected_path: None,
            cred_tag: "or",
        };
        let ctx = crate::registry::ProviderProbeContext {
            fs: &fs_handle,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache_root),
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &idx,
        };
        let (snap, _) = probe_tier_b_slot(
            &ctx,
            &req,
            |_, _| Err(TierBFetchError::Unauthorized(401)),
            |_, _| true,
            build_openrouter_test_snap,
        );
        assert_eq!(
            snap.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::AuthExpired)
        );
        let detail = snap
            .last_attempt
            .as_ref()
            .and_then(|a| a.detail.as_ref())
            .map_or("", pace_core::NonEmptyLabel::as_str);
        assert!(
            detail.contains("(cache/backoff cleanup incomplete)"),
            "detail={detail}"
        );

        // Once lock recovers, a routine unforced refresh must NOT serve the rejected balance;
        // it replays cleanup, persists backoff, and purges openrouter-balance.json.
        fs::remove_dir_all(cache_pace.join(TIER_B_CACHE_LOCK_FILE))?;
        let ctx_unforced = crate::registry::ProviderProbeContext {
            force_live: false,
            ..ctx
        };
        let (retry, _) = probe_tier_b_slot(
            &ctx_unforced,
            &req,
            |_, _| Err(TierBFetchError::Transient("must not fetch".to_owned())),
            |_, _| true,
            build_openrouter_test_snap,
        );
        assert_eq!(
            retry.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::AuthExpired)
        );
        assert!(!cache_pace.join("openrouter-balance.json").exists());
        assert!(cache_pace.join("openrouter-backoff.json").exists());
        Ok(())
    }

    fn seed_fresh_openrouter_and_break_lock(
        cache_root: &Path,
        fp: &str,
        now: u64,
    ) -> std::io::Result<PathBuf> {
        let cache_pace = cache_root.join("pace");
        save_cached_slot(
            cache_root,
            "openrouter-balance.json",
            "default",
            CachedBalanceSlot {
                fetched_at_unix_secs: now,
                publish_seq: 0,
                unauth_seq: 0,
                cred_fingerprint: fp.to_owned(),
                payload: serde_json::json!({"ok": true}),
            },
            now,
        );
        let lock_path = cache_pace.join(TIER_B_CACHE_LOCK_FILE);
        let _ = fs::remove_file(&lock_path);
        fs::create_dir_all(&lock_path)?;
        Ok(lock_path)
    }

    #[test]
    fn deferred_unauth_survives_other_fp_probe_and_blocks_concurrent_200()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let cache_pace = cache_root.join("pace");
        let fp_old = hash_cred_generation("or", b"fake-or-old");
        let fp_new = hash_cred_generation("or", b"fake-or-new");
        let lock_path = seed_fresh_openrouter_and_break_lock(&cache_root, &fp_old, now)?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = test_support::StubCurlRunner::new();
        let clock = AtomicClock(std::sync::atomic::AtomicU64::new(now));
        let store = test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-old");
        let mut idx = AuthIndex::default();
        idx.upsert(AuthIndexEntry {
            provider_id: ProviderId::OpenRouter,
            account_label: "default".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: now,
            revision: 0,
        })?;
        let entry = idx.entries[0].clone();
        let req = TierBSlotRequest {
            provider: ProviderId::OpenRouter,
            entry: &entry,
            detected_path: None,
            cred_tag: "or",
        };
        let ctx = crate::registry::ProviderProbeContext {
            fs: &fs_handle,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache_root),
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &idx,
        };
        let _ = probe_tier_b_slot(
            &ctx,
            &req,
            |_, _| Err(TierBFetchError::Unauthorized(401)),
            |_, _| true,
            build_openrouter_test_snap,
        );
        // Probing for a different fingerprint must return None without clearing fp_old's marker.
        assert!(
            find_active_unauth_backoff_for_slot(
                &fs_handle,
                ProviderId::OpenRouter,
                "default",
                None,
                Some(fp_new.as_str()),
                None,
                now + 5,
            )
            .is_none()
        );
        fs::remove_dir_all(&lock_path)?;
        let resolved = ResolvedSlotAuth {
            entry: entry.clone(),
            secret: "fake-or-old".to_owned(),
            slot_key: "default".to_owned(),
            versions: SlotVersions::default(),
            disk_config_dir: None,
        };
        let err_ctx = TierBErrorCtx {
            provider: ProviderId::OpenRouter,
            entry: &entry,
            detected_path: None,
            balance_file: "openrouter-balance.json",
            backoff_file: "openrouter-backoff.json",
            slot_key: "default",
            cred_fp: &fp_old,
            slot_epoch: 0,
        };
        let always_usable = |_: &serde_json::Value, _: u64| true;
        let (snap, _, _) = publish_tier_b_ok(
            &ctx,
            &req,
            &resolved,
            &err_ctx,
            PublishOkRequest {
                payload: serde_json::json!({"ok": true}),
                fetch_started_at: now,
                pre_versions: SlotVersions::default(),
                is_usable_fn: &always_usable,
            },
            build_openrouter_test_snap,
        );
        assert_eq!(
            snap.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::AuthExpired)
        );
        assert!(!cache_pace.join("openrouter-balance.json").exists());
        assert!(cache_pace.join("openrouter-backoff.json").exists());
        Ok(())
    }

    fn default_openrouter_index(now: u64) -> Result<AuthIndex, Box<dyn std::error::Error>> {
        let mut idx = AuthIndex::default();
        idx.upsert(AuthIndexEntry {
            provider_id: ProviderId::OpenRouter,
            account_label: "default".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: now,
            revision: 0,
        })?;
        Ok(idx)
    }

    struct TestSeqClock {
        times: Vec<u64>,
        idx: std::sync::atomic::AtomicUsize,
    }

    impl pace_core::Clock for TestSeqClock {
        fn now_unix_secs(&self) -> u64 {
            let i = self.idx.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.times
                .get(i)
                .or_else(|| self.times.last())
                .copied()
                .unwrap_or(0)
        }
    }

    #[test]
    fn delayed_500_and_200_use_live_lock_clock_and_preserve_newer_401()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        for return_ok in [false, true] {
            let tmp = TempDir::new()?;
            let cache_root = tmp.path().join(".cache");
            let fp = hash_cred_generation("or", b"fake-or-seq");
            save_cached_slot(
                &cache_root,
                "openrouter-balance.json",
                "default",
                CachedBalanceSlot {
                    fetched_at_unix_secs: now,
                    publish_seq: 0,
                    unauth_seq: 0,
                    cred_fingerprint: fp.clone(),
                    payload: serde_json::json!({"ok": true}),
                },
                now,
            );
            let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
            let cmd = test_support::StubCurlRunner::new();
            let clock = TestSeqClock {
                times: if return_ok {
                    vec![now, now, now, now, now, now + 302]
                } else {
                    vec![now, now, now, now, now + 302]
                },
                idx: std::sync::atomic::AtomicUsize::new(0),
            };
            let store = test_support::MockSecretStore::new();
            store.insert(ProviderId::OpenRouter, "default", "fake-or-seq");
            let idx = default_openrouter_index(now)?;
            let req = TierBSlotRequest {
                provider: ProviderId::OpenRouter,
                entry: &idx.entries[0],
                detected_path: None,
                cred_tag: "or",
            };
            let ctx = crate::registry::ProviderProbeContext {
                fs: &fs_handle,
                cmd: &cmd,
                clock: &clock,
                cache: &crate::cache::CacheLoad::Missing,
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: true,
                secret_store: &store,
                auth_index: &idx,
            };
            let cache_for_fetch = cache_root.clone();
            let fp_for_fetch = fp;
            let (snap, _) = probe_tier_b_slot(
                &ctx,
                &req,
                |_, _| {
                    save_slot_backoff_for_test(
                        &cache_for_fetch,
                        "openrouter-backoff.json",
                        "default",
                        &fp_for_fetch,
                        now + 301,
                        now + 601,
                    );
                    if return_ok {
                        Ok(serde_json::json!({"ok": true}))
                    } else {
                        Err(TierBFetchError::Transient("slow 500".to_owned()))
                    }
                },
                |_, _| true,
                build_openrouter_test_snap,
            );
            assert_eq!(
                clock.idx.load(std::sync::atomic::Ordering::SeqCst),
                clock.times.len(),
                "expected now+302 read strictly inside tier-b-cache.lock"
            );
            assert_eq!(
                snap.last_attempt.as_ref().map(|a| a.kind),
                Some(RefreshAttemptKind::AuthExpired)
            );
            let bo: BackoffMapFile = serde_json::from_str(&fs::read_to_string(
                cache_root.join("pace/openrouter-backoff.json"),
            )?)?;
            assert_eq!(
                bo.slots.get("default").map(|s| s.reason.as_str()),
                Some(BACKOFF_REASON_UNAUTHORIZED)
            );
        }
        Ok(())
    }

    #[test]
    fn tombstone_replays_cleanup_across_fresh_process() -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = TempDir::new()?;
        let cache = tmp.path().join(".cache");
        let pace = cache.join("pace");
        let fp = hash_cred_generation("or", b"fake-or-tomb");
        let lock = seed_fresh_openrouter_and_break_lock(&cache, &fp, now)?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = test_support::StubCurlRunner::new();
        let clock = AtomicClock(std::sync::atomic::AtomicU64::new(now));
        let store = test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-tomb");
        let idx = default_openrouter_index(now)?;
        let req = TierBSlotRequest {
            provider: ProviderId::OpenRouter,
            entry: &idx.entries[0],
            detected_path: None,
            cred_tag: "or",
        };
        let ctx = crate::registry::ProviderProbeContext {
            fs: &fs_handle,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache),
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &idx,
        };
        let _ = probe_tier_b_slot(
            &ctx,
            &req,
            |_, _| Err(TierBFetchError::Unauthorized(401)),
            |_, _| true,
            build_openrouter_test_snap,
        );
        clear_deferred_unauth(Some(&cache), ProviderId::OpenRouter, "default");
        let tomb = pace.join(unauth_tombstone_filename(ProviderId::OpenRouter, "default"));
        assert!(tomb.exists());
        fs::remove_dir_all(&lock)?;
        let (replayed, _) = probe_tier_b_slot(
            &crate::registry::ProviderProbeContext {
                force_live: false,
                ..ctx
            },
            &req,
            |_, _| Err(TierBFetchError::Transient("must not fetch".to_owned())),
            |_, _| true,
            build_openrouter_test_snap,
        );
        assert_eq!(
            replayed.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::AuthExpired)
        );
        assert!(!pace.join("openrouter-balance.json").exists());
        assert!(pace.join("openrouter-backoff.json").exists());
        assert!(!tomb.exists());
        Ok(())
    }

    #[test]
    fn tombstone_suppresses_post_300s_500_grace_balance() -> Result<(), Box<dyn std::error::Error>>
    {
        let now = 1_765_000_000_u64;
        let tmp = TempDir::new()?;
        let cache = tmp.path().join(".cache");
        let fp = hash_cred_generation("or", b"fake-or-tomb");
        let lock = seed_fresh_openrouter_and_break_lock(&cache, &fp, now)?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = test_support::StubCurlRunner::new();
        let clock = AtomicClock(std::sync::atomic::AtomicU64::new(now));
        let store = test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-tomb");
        let idx = default_openrouter_index(now)?;
        let req = TierBSlotRequest {
            provider: ProviderId::OpenRouter,
            entry: &idx.entries[0],
            detected_path: None,
            cred_tag: "or",
        };
        let ctx = crate::registry::ProviderProbeContext {
            fs: &fs_handle,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache),
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &idx,
        };
        let _ = probe_tier_b_slot(
            &ctx,
            &req,
            |_, _| Err(TierBFetchError::Unauthorized(401)),
            |_, _| true,
            build_openrouter_test_snap,
        );
        clear_deferred_unauth(Some(&cache), ProviderId::OpenRouter, "default");
        clock
            .0
            .store(now + 305, std::sync::atomic::Ordering::SeqCst);
        fs::remove_dir_all(&lock)?;
        let (post_300, _) = probe_tier_b_slot(
            &ctx,
            &req,
            |_, _| Err(TierBFetchError::Transient("500".to_owned())),
            |_, _| true,
            build_openrouter_test_snap,
        );
        assert!(matches!(post_300.state, ProviderState::Degraded { .. }));
        Ok(())
    }

    fn build_amt_test_snap(
        p: &serde_json::Value,
        ts: u64,
        h: SourceHealth,
        att: Option<RefreshAttempt>,
    ) -> ProviderSnapshot {
        let amt = p.get("amt").and_then(serde_json::Value::as_f64);
        build_active_balance_snapshot(
            ProviderId::OpenRouter,
            "OpenRouter",
            CreditBalanceEntry::new("USD", amt, None, None, None, Some(ts))
                .into_iter()
                .collect(),
            h,
            att,
            None,
        )
    }

    #[test]
    fn delayed_500_does_not_resurrect_purged_balance() -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let fp = hash_cred_generation("or", b"fake-or-reval");
        let tmp_a = TempDir::new()?;
        let cache_a = tmp_a.path().join(".cache");
        save_cached_slot(
            &cache_a,
            "openrouter-balance.json",
            "default",
            CachedBalanceSlot {
                fetched_at_unix_secs: now - 60,
                publish_seq: 0,
                unauth_seq: 0,
                cred_fingerprint: fp.clone(),
                payload: serde_json::json!({"amt": 10.0}),
            },
            now - 60,
        );
        let clock_a = AtomicClock(std::sync::atomic::AtomicU64::new(now));
        let fs_a = RealFileSystem::with_home(tmp_a.path().to_string_lossy().as_ref());
        let cmd = test_support::StubCurlRunner::new();
        let store = test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-reval");
        let idx = default_openrouter_index(now)?;
        let req = TierBSlotRequest {
            provider: ProviderId::OpenRouter,
            entry: &idx.entries[0],
            detected_path: None,
            cred_tag: "or",
        };
        let ctx_a = crate::registry::ProviderProbeContext {
            fs: &fs_a,
            cmd: &cmd,
            clock: &clock_a,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache_a),
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &idx,
        };
        let c_a = cache_a.clone();
        let cred_hash_a = fp;
        let (snap_a, _) = probe_tier_b_slot(
            &ctx_a,
            &req,
            |_, _| {
                let _ = with_cache_lock(&c_a, |pace| {
                    remove_cached_slot_if_fp_and_unauth_locked(
                        pace,
                        ProviderId::OpenRouter,
                        "openrouter-balance.json",
                        "default",
                        &cred_hash_a,
                        None,
                    );
                    save_slot_backoff_locked(
                        pace,
                        "openrouter-backoff.json",
                        "default",
                        ApiBackoffState {
                            retry_after_unix: now + 301,
                            written_at_unix: now + 1,
                            cred_fingerprint: Some(cred_hash_a.clone()),
                            reason: BACKOFF_REASON_UNAUTHORIZED.to_owned(),
                        },
                        now + 1,
                    );
                    Ok(())
                });
                clock_a
                    .0
                    .store(now + 302, std::sync::atomic::Ordering::SeqCst);
                Err(TierBFetchError::Transient("500".to_owned()))
            },
            |_, _| true,
            build_amt_test_snap,
        );
        assert!(matches!(snap_a.state, ProviderState::Degraded { .. }));
        Ok(())
    }

    #[test]
    fn delayed_500_does_not_clobber_newer_200_balance() -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let fp = hash_cred_generation("or", b"fake-or-reval");
        let tmp_b = TempDir::new()?;
        let cache_b = tmp_b.path().join(".cache");
        save_cached_slot(
            &cache_b,
            "openrouter-balance.json",
            "default",
            CachedBalanceSlot {
                fetched_at_unix_secs: now - 60,
                publish_seq: 0,
                unauth_seq: 0,
                cred_fingerprint: fp.clone(),
                payload: serde_json::json!({"amt": 10.0}),
            },
            now - 60,
        );
        let clock_b = AtomicClock(std::sync::atomic::AtomicU64::new(now));
        let fs_b = RealFileSystem::with_home(tmp_b.path().to_string_lossy().as_ref());
        let cmd = test_support::StubCurlRunner::new();
        let store = test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-reval");
        let idx = default_openrouter_index(now)?;
        let req = TierBSlotRequest {
            provider: ProviderId::OpenRouter,
            entry: &idx.entries[0],
            detected_path: None,
            cred_tag: "or",
        };
        let ctx_b = crate::registry::ProviderProbeContext {
            fs: &fs_b,
            cmd: &cmd,
            clock: &clock_b,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache_b),
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &idx,
        };
        let c_b = cache_b.clone();
        let (snap_b, _) = probe_tier_b_slot(
            &ctx_b,
            &req,
            |_, _| {
                save_cached_slot(
                    &c_b,
                    "openrouter-balance.json",
                    "default",
                    CachedBalanceSlot {
                        fetched_at_unix_secs: now + 1,
                        publish_seq: 0,
                        unauth_seq: 0,
                        cred_fingerprint: fp.clone(),
                        payload: serde_json::json!({"amt": 0.0}),
                    },
                    now + 1,
                );
                clock_b
                    .0
                    .store(now + 2, std::sync::atomic::Ordering::SeqCst);
                Err(TierBFetchError::Transient("500".to_owned()))
            },
            |_, _| true,
            build_amt_test_snap,
        );
        assert_eq!(snap_b.credit_balances[0].remaining, Some(0.0));
        assert!(!cache_b.join("pace/openrouter-backoff.json").exists());
        Ok(())
    }

    #[test]
    fn stale_reader_preserves_future_skewed_tombstone_and_live_clock_honors_it()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = TempDir::new()?;
        let cache = tmp.path().join(".cache");
        let pace = cache.join("pace");
        let fp = hash_cred_generation("or", b"fake-or-skew");
        save_cached_slot(
            &cache,
            "openrouter-balance.json",
            "default",
            CachedBalanceSlot {
                fetched_at_unix_secs: now,
                publish_seq: 0,
                unauth_seq: 0,
                cred_fingerprint: fp.clone(),
                payload: serde_json::json!({"ok": true}),
            },
            now,
        );
        record_incomplete_unauth_cleanup(
            Some(&cache),
            ProviderId::OpenRouter,
            "default",
            &ApiBackoffState {
                retry_after_unix: now + 601,
                written_at_unix: now + 301,
                cred_fingerprint: Some(fp.clone()),
                reason: BACKOFF_REASON_UNAUTHORIZED.to_owned(),
            },
            0,
        );
        clear_deferred_unauth(Some(&cache), ProviderId::OpenRouter, "default");
        let tomb = pace.join(unauth_tombstone_filename(ProviderId::OpenRouter, "default"));
        assert!(tomb.exists());
        assert!(
            load_pending_unauth_readonly(
                Some(&cache),
                ProviderId::OpenRouter,
                "default",
                Some(&fp),
                None,
                now
            )
            .is_none()
        );
        assert!(
            tomb.exists(),
            "readonly check must never delete future tombstone"
        );

        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = test_support::StubCurlRunner::new();
        let clock = TestSeqClock {
            times: vec![now, now + 302],
            idx: std::sync::atomic::AtomicUsize::new(0),
        };
        let store = test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-skew");
        let idx = default_openrouter_index(now)?;
        let req = TierBSlotRequest {
            provider: ProviderId::OpenRouter,
            entry: &idx.entries[0],
            detected_path: None,
            cred_tag: "or",
        };
        let ctx = crate::registry::ProviderProbeContext {
            fs: &fs_handle,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache),
            allow_macos_keychain: false,
            force_live: false,
            secret_store: &store,
            auth_index: &idx,
        };
        let (snap, _) = probe_tier_b_slot(
            &ctx,
            &req,
            |_, _| Err(TierBFetchError::Transient("must not fetch".to_owned())),
            |_, _| true,
            build_openrouter_test_snap,
        );
        assert_eq!(
            snap.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::AuthExpired)
        );
        assert!(!pace.join("openrouter-balance.json").exists());
        assert!(pace.join("openrouter-backoff.json").exists());
        assert!(!tomb.exists());
        Ok(())
    }

    #[test]
    fn cross_root_slot_epoch_blocks_stale_publish_and_ambient_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = TempDir::new()?;
        let missing_cache_pace = tmp.path().join("new-cache/pace");
        let (_, failed) =
            invalidate_tier_b_slot_caches(&missing_cache_pace, ProviderId::OpenRouter, &["work"]);
        assert!(failed.is_empty(), "{failed:?}");
        assert!(missing_cache_pace.join(TIER_B_SLOT_EPOCHS_FILE).exists());

        let cache = tmp.path().join(".cache");
        let pace = cache.join("pace");
        fs::create_dir_all(&pace)?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = test_support::StubCurlRunner::new();
        let clock = AtomicClock(std::sync::atomic::AtomicU64::new(now));
        let store = test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "work", "fake-or-work");
        let mut idx = AuthIndex::default();
        idx.upsert(AuthIndexEntry {
            provider_id: ProviderId::OpenRouter,
            account_label: "work".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: now,
            revision: 0,
        })?;
        let req = TierBSlotRequest {
            provider: ProviderId::OpenRouter,
            entry: &idx.entries[0],
            detected_path: None,
            cred_tag: "or",
        };
        let ctx = crate::registry::ProviderProbeContext {
            fs: &fs_handle,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache),
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &idx,
        };
        let pace_for_fetch = pace.clone();
        let (snap, meta) = probe_tier_b_slot(
            &ctx,
            &req,
            |_, _| {
                let _ = invalidate_tier_b_slot_caches(
                    &pace_for_fetch,
                    ProviderId::OpenRouter,
                    &["work"],
                );
                Ok(serde_json::json!({"ok": true}))
            },
            |_, _| true,
            build_openrouter_test_snap,
        );
        assert!(matches!(snap.state, ProviderState::Degraded { .. }));
        assert!(!pace.join("openrouter-balance.json").exists());
        assert!(has_slot_epoch_mismatch_for_snapshot(
            &fs_handle,
            &[CachedTierBSlotGen {
                provider_id: ProviderId::OpenRouter,
                account_label: "work".to_owned(),
                region: None,
                cred_fingerprint: "fp".to_owned(),
                slot_epoch: meta.slot_epoch.unwrap_or(0),
                fetched_at_unix_secs: meta.balance_observed_at,
                publish_seq: meta.balance_publish_seq,
                unauth_seq: meta.pre_unauth_seq,
                balance_cache_schema: TIER_B_BALANCE_CACHE_SCHEMA_VERSION,
            }],
        ));
        Ok(())
    }

    #[test]
    fn delayed_200_returns_newer_disk_reading_without_overwriting_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = TempDir::new()?;
        let cache = tmp.path().join(".cache");
        let fp = hash_cred_generation("or", b"fake-or-200-race");
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = test_support::StubCurlRunner::new();
        let clock = AtomicClock(std::sync::atomic::AtomicU64::new(now));
        let store = test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-200-race");
        let idx = default_openrouter_index(now)?;
        let req = TierBSlotRequest {
            provider: ProviderId::OpenRouter,
            entry: &idx.entries[0],
            detected_path: None,
            cred_tag: "or",
        };
        let ctx = crate::registry::ProviderProbeContext {
            fs: &fs_handle,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache),
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &idx,
        };
        let cache_b = cache.clone();
        let fp_b = fp;
        let (snap, meta) = probe_tier_b_slot(
            &ctx,
            &req,
            |_, _| {
                save_cached_slot(
                    &cache_b,
                    "openrouter-balance.json",
                    "default",
                    CachedBalanceSlot {
                        fetched_at_unix_secs: now + 1,
                        publish_seq: 0,
                        unauth_seq: 0,
                        cred_fingerprint: fp_b.clone(),
                        payload: serde_json::json!({"amt": 0.0}),
                    },
                    now + 1,
                );
                Ok(serde_json::json!({"amt": 10.0}))
            },
            |_, _| true,
            build_amt_test_snap,
        );
        assert_eq!(snap.credit_balances[0].remaining, Some(0.0));
        assert_eq!(meta.balance_observed_at, Some(now + 1));
        let stored: BalanceCacheFile<serde_json::Value> =
            load_map_from_fs(&fs_handle, "openrouter-balance.json").ok_or("missing cache")?;
        assert_eq!(stored.slots["default"].fetched_at_unix_secs, now + 1);
        assert_eq!(stored.slots["default"].payload["amt"], 0.0);
        Ok(())
    }

    #[test]
    fn epoch_bump_during_secret_read_aborts_without_fetch() -> Result<(), Box<dyn std::error::Error>>
    {
        struct BumpingSecretStore {
            cache_pace: PathBuf,
        }
        impl pace_core::SecretStore for BumpingSecretStore {
            fn get(
                &self,
                _provider: ProviderId,
                _account: &str,
            ) -> Result<Option<String>, SecretStoreError> {
                let _ = invalidate_tier_b_slot_caches(
                    &self.cache_pace,
                    ProviderId::OpenRouter,
                    &["work"],
                );
                Ok(Some("fake-or-bump".to_owned()))
            }
            fn set(&self, _p: ProviderId, _a: &str, _s: &str) -> Result<(), SecretStoreError> {
                Ok(())
            }
            fn delete(&self, _p: ProviderId, _a: &str) -> Result<bool, SecretStoreError> {
                Ok(false)
            }
        }
        let now = 1_765_000_000_u64;
        let tmp = TempDir::new()?;
        let cache = tmp.path().join(".cache");
        let pace = cache.join("pace");
        fs::create_dir_all(&pace)?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = test_support::StubCurlRunner::new();
        let clock = AtomicClock(std::sync::atomic::AtomicU64::new(now));
        let mut idx = AuthIndex::default();
        idx.upsert(AuthIndexEntry {
            provider_id: ProviderId::OpenRouter,
            account_label: "work".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: now,
            revision: 0,
        })?;
        let req = TierBSlotRequest {
            provider: ProviderId::OpenRouter,
            entry: &idx.entries[0],
            detected_path: None,
            cred_tag: "or",
        };
        let store = BumpingSecretStore {
            cache_pace: pace.clone(),
        };
        let ctx = crate::registry::ProviderProbeContext {
            fs: &fs_handle,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache),
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &idx,
        };
        let fetches = std::sync::atomic::AtomicUsize::new(0);
        let (snap, _) = probe_tier_b_slot(
            &ctx,
            &req,
            |_, _| {
                fetches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(serde_json::json!({"ok": true}))
            },
            |_, _| true,
            build_openrouter_test_snap,
        );
        assert!(matches!(snap.state, ProviderState::Degraded { .. }));
        assert_eq!(fetches.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(!pace.join("openrouter-balance.json").exists());
        Ok(())
    }

    #[test]
    fn same_second_delayed_200_returns_newer_disk_reading_without_overwriting_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = TempDir::new()?;
        let cache = tmp.path().join(".cache");
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = test_support::StubCurlRunner::new();
        let clock = AtomicClock(std::sync::atomic::AtomicU64::new(now));
        let store = test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-samesec-200");
        let idx = default_openrouter_index(now)?;
        let req = TierBSlotRequest {
            provider: ProviderId::OpenRouter,
            entry: &idx.entries[0],
            detected_path: None,
            cred_tag: "or",
        };
        let ctx = crate::registry::ProviderProbeContext {
            fs: &fs_handle,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache),
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &idx,
        };
        let (snap_a, meta_a) = probe_tier_b_slot(
            &ctx,
            &req,
            |_, _| {
                let (snap_b, meta_b) = probe_tier_b_slot(
                    &ctx,
                    &req,
                    |_, _| Ok(serde_json::json!({"amt": 0.0})),
                    |_, _| true,
                    build_amt_test_snap,
                );
                assert_eq!(snap_b.credit_balances[0].remaining, Some(0.0));
                assert_eq!(meta_b.balance_publish_seq, Some(1));
                Ok(serde_json::json!({"amt": 10.0}))
            },
            |_, _| true,
            build_amt_test_snap,
        );
        assert_eq!(snap_a.credit_balances[0].remaining, Some(0.0));
        assert_eq!(meta_a.balance_observed_at, Some(now));
        assert_eq!(meta_a.balance_publish_seq, Some(1));
        let stored: BalanceCacheFile<serde_json::Value> =
            load_map_from_fs(&fs_handle, "openrouter-balance.json").ok_or("missing cache")?;
        assert_eq!(stored.slots["default"].payload["amt"], 0.0);
        assert_eq!(stored.slots["default"].publish_seq, 1);
        Ok(())
    }

    #[test]
    fn delayed_200_rejected_after_expired_401_evicted_by_sibling_transient_error()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = TempDir::new()?;
        let cache = tmp.path().join(".cache");
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = test_support::StubCurlRunner::new();
        let clock = AtomicClock(std::sync::atomic::AtomicU64::new(now));
        let store = test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-unauth-seq");
        let idx = default_openrouter_index(now)?;
        let req = TierBSlotRequest {
            provider: ProviderId::OpenRouter,
            entry: &idx.entries[0],
            detected_path: None,
            cred_tag: "or",
        };
        let ctx = crate::registry::ProviderProbeContext {
            fs: &fs_handle,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache),
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &idx,
        };
        let cache_b = cache.clone();
        let (snap_a, meta_a) = probe_tier_b_slot(
            &ctx,
            &req,
            |_, _| {
                clock.0.store(now + 1, std::sync::atomic::Ordering::SeqCst);
                let _ = probe_tier_b_slot(
                    &ctx,
                    &req,
                    |_, _| Err(TierBFetchError::Unauthorized(401)),
                    |_, _| true,
                    build_amt_test_snap,
                );
                // Advance past 300s backoff expiry and let a sibling transient error evict it.
                clock
                    .0
                    .store(now + 302, std::sync::atomic::Ordering::SeqCst);
                let _ = with_cache_lock(&cache_b, |pace_dir| {
                    save_slot_backoff_locked(
                        pace_dir,
                        "openrouter-backoff.json",
                        "sibling",
                        ApiBackoffState {
                            reason: BACKOFF_REASON_TRANSIENT.to_owned(),
                            written_at_unix: now + 302,
                            retry_after_unix: now + 422,
                            cred_fingerprint: Some("fp-sib".to_owned()),
                        },
                        now + 302,
                    );
                    Ok(())
                });
                let bmap: BackoffMapFile = load_map_from_fs(&fs_handle, "openrouter-backoff.json")
                    .ok_or_else(|| TierBFetchError::Transient("missing backoff map".to_owned()))?;
                assert!(!bmap.slots.contains_key("default"));
                Ok(serde_json::json!({"amt": 10.0}))
            },
            |_, _| true,
            build_amt_test_snap,
        );
        assert!(matches!(snap_a.state, ProviderState::Degraded { .. }));
        assert!(meta_a.balance_observed_at.is_none());
        assert!(!cache.join("pace/openrouter-balance.json").exists());
        // A brand-new probe starting after backoff expiry succeeds.
        let (snap_c, _) = probe_tier_b_slot(
            &ctx,
            &req,
            |_, _| Ok(serde_json::json!({"amt": 7.0})),
            |_, _| true,
            build_amt_test_snap,
        );
        assert_eq!(snap_c.credit_balances[0].remaining, Some(7.0));
        Ok(())
    }

    #[test]
    fn future_skewed_balance_cache_is_overwritten_by_fresh_200()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = TempDir::new()?;
        let cache = tmp.path().join(".cache");
        let fp = hash_cred_generation("or", b"fake-or-future");
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = test_support::StubCurlRunner::new();
        let clock = AtomicClock(std::sync::atomic::AtomicU64::new(now));
        let store = test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-future");
        let idx = default_openrouter_index(now)?;
        save_cached_slot(
            &cache,
            "openrouter-balance.json",
            "default",
            CachedBalanceSlot {
                fetched_at_unix_secs: now + 3_600,
                publish_seq: 5,
                unauth_seq: 0,
                cred_fingerprint: fp,
                payload: serde_json::json!({"amt": 99.0}),
            },
            now + 3_600,
        );
        let req = TierBSlotRequest {
            provider: ProviderId::OpenRouter,
            entry: &idx.entries[0],
            detected_path: None,
            cred_tag: "or",
        };
        let ctx = crate::registry::ProviderProbeContext {
            fs: &fs_handle,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache),
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &idx,
        };
        let (snap, _) = probe_tier_b_slot(
            &ctx,
            &req,
            |_, _| Ok(serde_json::json!({"amt": 12.0})),
            |_, _| true,
            build_amt_test_snap,
        );
        assert_eq!(snap.credit_balances[0].remaining, Some(12.0));
        let stored: BalanceCacheFile<serde_json::Value> =
            load_map_from_fs(&fs_handle, "openrouter-balance.json").ok_or("missing cache")?;
        assert_eq!(stored.slots["default"].fetched_at_unix_secs, now);
        assert_eq!(stored.slots["default"].payload["amt"], 12.0);
        Ok(())
    }

    #[test]
    fn pre_http_same_root_revision_change_aborts_without_fetch()
    -> Result<(), Box<dyn std::error::Error>> {
        struct MutatingRevisionStore {
            cfg_dir: PathBuf,
            now: u64,
        }
        impl pace_core::SecretStore for MutatingRevisionStore {
            fn get(&self, _p: ProviderId, _a: &str) -> Result<Option<String>, SecretStoreError> {
                if let AuthIndexLoad::Loaded(mut updated) =
                    load_auth_index_from_dir(&self.cfg_dir.join("pace"))
                {
                    let _ = updated.upsert(AuthIndexEntry {
                        provider_id: ProviderId::OpenRouter,
                        account_label: "default".to_owned(),
                        region: None,
                        key_scope: None,
                        updated_at_unix_secs: self.now + 1,
                        revision: 0,
                    });
                    let _ = crate::secret_store::save_auth_index_to_dir(&self.cfg_dir, &updated);
                }
                Ok(Some("fake-or-rev".to_owned()))
            }
            fn set(&self, _p: ProviderId, _a: &str, _s: &str) -> Result<(), SecretStoreError> {
                Ok(())
            }
            fn delete(&self, _p: ProviderId, _a: &str) -> Result<bool, SecretStoreError> {
                Ok(false)
            }
        }
        let now = 1_765_000_000_u64;
        let tmp = TempDir::new()?;
        let cfg = tmp.path().join(".config");
        let cache = tmp.path().join(".cache");
        let idx = default_openrouter_index(now)?;
        crate::secret_store::save_auth_index_to_dir(&cfg, &idx)?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = test_support::StubCurlRunner::new();
        let clock = AtomicClock(std::sync::atomic::AtomicU64::new(now));
        let store = MutatingRevisionStore { cfg_dir: cfg, now };
        let req = TierBSlotRequest {
            provider: ProviderId::OpenRouter,
            entry: &idx.entries[0],
            detected_path: None,
            cred_tag: "or",
        };
        let ctx = crate::registry::ProviderProbeContext {
            fs: &fs_handle,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache),
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &idx,
        };
        let fetches = std::sync::atomic::AtomicUsize::new(0);
        let (snap, _) = probe_tier_b_slot(
            &ctx,
            &req,
            |_, _| {
                fetches.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(serde_json::json!({"ok": true}))
            },
            |_, _| true,
            build_openrouter_test_snap,
        );
        assert!(matches!(snap.state, ProviderState::Degraded { .. }));
        assert_eq!(fetches.load(std::sync::atomic::Ordering::SeqCst), 0);
        Ok(())
    }

    #[test]
    fn overlapping_newer_200_beats_earlier_published_200() -> Result<(), Box<dyn std::error::Error>>
    {
        let now = 1_765_000_000_u64;
        let tmp = TempDir::new()?;
        let cache = tmp.path().join(".cache");
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = test_support::StubCurlRunner::new();
        let clock = AtomicClock(std::sync::atomic::AtomicU64::new(now));
        let store = test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-overlap");
        let idx = default_openrouter_index(now)?;
        let req = TierBSlotRequest {
            provider: ProviderId::OpenRouter,
            entry: &idx.entries[0],
            detected_path: None,
            cred_tag: "or",
        };
        let ctx = crate::registry::ProviderProbeContext {
            fs: &fs_handle,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache),
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &idx,
        };
        let (snap_b, meta_b) = probe_tier_b_slot(
            &ctx,
            &req,
            |_, _| {
                let (snap_a, meta_a) = probe_tier_b_slot(
                    &ctx,
                    &req,
                    |_, _| Ok(serde_json::json!({"amt": 10.0})),
                    |_, _| true,
                    build_amt_test_snap,
                );
                assert_eq!(snap_a.credit_balances[0].remaining, Some(10.0));
                assert_eq!(meta_a.balance_publish_seq, Some(1));
                clock.0.store(now + 1, std::sync::atomic::Ordering::SeqCst);
                Ok(serde_json::json!({"amt": 0.0}))
            },
            |_, _| true,
            build_amt_test_snap,
        );
        assert_eq!(snap_b.credit_balances[0].remaining, Some(0.0));
        assert_eq!(meta_b.balance_observed_at, Some(now + 1));
        assert_eq!(meta_b.balance_publish_seq, Some(2));
        let stored: BalanceCacheFile<serde_json::Value> =
            load_map_from_fs(&fs_handle, "openrouter-balance.json").ok_or("missing cache")?;
        assert_eq!(stored.slots["default"].payload["amt"], 0.0);
        assert_eq!(stored.slots["default"].publish_seq, 2);
        Ok(())
    }

    #[test]
    fn failed_balance_write_does_not_advance_publish_seq_or_return_unstamped()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = TempDir::new()?;
        let cache = tmp.path().join(".cache");
        let pace = cache.join("pace");
        let bal_dir = pace.join("openrouter-balance.json");
        let fp = hash_cred_generation("or", b"fake-or-writefail");
        save_slot_backoff(
            &cache,
            "openrouter-backoff.json",
            "default",
            ApiBackoffState {
                reason: BACKOFF_REASON_TRANSIENT.to_owned(),
                written_at_unix: now - 10,
                retry_after_unix: now - 1,
                cred_fingerprint: Some(fp),
            },
            now,
        );
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = test_support::StubCurlRunner::new();
        let clock = AtomicClock(std::sync::atomic::AtomicU64::new(now));
        let store = test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-writefail");
        let idx = default_openrouter_index(now)?;
        let req = TierBSlotRequest {
            provider: ProviderId::OpenRouter,
            entry: &idx.entries[0],
            detected_path: None,
            cred_tag: "or",
        };
        let ctx = crate::registry::ProviderProbeContext {
            fs: &fs_handle,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache),
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &idx,
        };
        let (snap, meta) = probe_tier_b_slot(
            &ctx,
            &req,
            |_, _| {
                fs::create_dir_all(&bal_dir).ok();
                Ok(serde_json::json!({"amt": 10.0}))
            },
            |_, _| true,
            build_amt_test_snap,
        );
        assert!(matches!(snap.state, ProviderState::Degraded { .. }));
        assert!(meta.balance_observed_at.is_none());
        assert!(meta.aborted_mid_sweep);
        assert!(pace.join("openrouter-backoff.json").exists());
        fs::remove_dir_all(&bal_dir)?;
        let v = load_slot_versions_from_fs(&fs_handle, ProviderId::OpenRouter, "default")
            .ok_or("missing versions")?;
        assert_eq!(v.evicted_floor, 0);
        assert_eq!(v.max_publish_seq, 0);
        assert_eq!(v.slot_publish_seq, None);
        Ok(())
    }

    #[test]
    fn evicted_slot_versions_preserve_monotonic_floors() -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = TempDir::new()?;
        let cache = tmp.path().join(".cache");
        let pace = cache.join("pace");
        fs::create_dir_all(&pace)?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let amt_slot = |ts, seq| CachedBalanceSlot {
            fetched_at_unix_secs: ts,
            publish_seq: seq,
            unauth_seq: 0,
            cred_fingerprint: "fp".to_owned(),
            payload: serde_json::json!({"amt": 1.0}),
        };
        let _ = with_cache_lock(&cache, |pd| {
            let bf = "openrouter-balance.json";
            let _ = save_cached_slot_locked(pd, bf, "default", amt_slot(now - 10, 2), now);
            let _ = bump_slot_unauth_seq_locked(pd, ProviderId::OpenRouter, "default");
            for i in 0..(MAX_SLOT_EPOCH_ENTRIES + 5) {
                let k = format!("other-{i:03}");
                let _ = save_cached_slot_locked(pd, bf, &k, amt_slot(now, 10), now);
                let _ = bump_slot_unauth_seq_locked(pd, ProviderId::OpenRouter, &k);
            }
            Ok(())
        });
        let raw_file: SlotEpochsFile =
            load_map_from_fs(&fs_handle, TIER_B_SLOT_EPOCHS_FILE).ok_or("missing epochs file")?;
        assert!(!raw_file.unauth_seqs.contains_key("openrouter:default"));
        let versions = load_slot_versions_from_fs(&fs_handle, ProviderId::OpenRouter, "default")
            .ok_or("missing versions")?;
        assert!(versions.max_publish_seq >= 2);
        assert!(versions.unauth_seq >= 1);

        let store = test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-floor");
        let idx = default_openrouter_index(now)?;
        let entry = idx.entries[0].clone();
        let req = TierBSlotRequest {
            provider: ProviderId::OpenRouter,
            entry: &entry,
            detected_path: None,
            cred_tag: "or",
        };
        let resolved = ResolvedSlotAuth {
            entry: entry.clone(),
            secret: "fake-or-floor".to_owned(),
            slot_key: "default".to_owned(),
            versions: SlotVersions::default(),
            disk_config_dir: None,
        };
        let fp = hash_cred_generation("or", b"fake-or-floor");
        let err_ctx = TierBErrorCtx {
            provider: ProviderId::OpenRouter,
            entry: &entry,
            detected_path: None,
            balance_file: "openrouter-balance.json",
            backoff_file: "openrouter-backoff.json",
            slot_key: "default",
            cred_fp: &fp,
            slot_epoch: versions.slot_epoch,
        };
        let cmd = test_support::StubCurlRunner::new();
        let clock = AtomicClock(std::sync::atomic::AtomicU64::new(now));
        let ctx = crate::registry::ProviderProbeContext {
            fs: &fs_handle,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache),
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &idx,
        };
        let always_usable = |_: &serde_json::Value, _: u64| true;
        let (delayed_snap, _, aborted) = publish_tier_b_ok(
            &ctx,
            &req,
            &resolved,
            &err_ctx,
            PublishOkRequest {
                payload: serde_json::json!({"amt": 5.0}),
                fetch_started_at: now,
                pre_versions: SlotVersions::default(),
                is_usable_fn: &always_usable,
            },
            build_amt_test_snap,
        );
        assert!(matches!(delayed_snap.state, ProviderState::Degraded { .. }));
        assert!(aborted);
        let (fresh_snap, fresh_meta) = probe_tier_b_slot(
            &ctx,
            &req,
            |_, _| Ok(serde_json::json!({"amt": 8.0})),
            |_, _| true,
            build_amt_test_snap,
        );
        assert_eq!(fresh_snap.credit_balances[0].remaining, Some(8.0));
        assert!(fresh_meta.balance_publish_seq.unwrap_or(0) > versions.max_publish_seq);
        Ok(())
    }

    #[test]
    fn failed_atomic_balance_replace_preserves_prior_balance_for_reads()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = TempDir::new()?;
        let cache = tmp.path().join(".cache");
        let pace = cache.join("pace");
        let fp = hash_cred_generation("or", b"fake-or-atomic");
        let slot = CachedBalanceSlot {
            fetched_at_unix_secs: now - 30,
            publish_seq: 1,
            unauth_seq: 0,
            cred_fingerprint: fp.clone(),
            payload: serde_json::json!({"amt": 5.0}),
        };
        save_cached_slot(&cache, "openrouter-balance.json", "default", slot, now);
        let expired = ApiBackoffState {
            reason: BACKOFF_REASON_TRANSIENT.to_owned(),
            written_at_unix: now - 10,
            retry_after_unix: now - 1,
            cred_fingerprint: Some(fp),
        };
        save_slot_backoff(&cache, "openrouter-backoff.json", "default", expired, now);
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = test_support::StubCurlRunner::new();
        let clock = AtomicClock(std::sync::atomic::AtomicU64::new(now));
        let store = test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-atomic");
        let idx = default_openrouter_index(now)?;
        let req = TierBSlotRequest {
            provider: ProviderId::OpenRouter,
            entry: &idx.entries[0],
            detected_path: None,
            cred_tag: "or",
        };
        let ctx_for = |force_live| crate::registry::ProviderProbeContext {
            fs: &fs_handle,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache),
            allow_macos_keychain: false,
            force_live,
            secret_store: &store,
            auth_index: &idx,
        };
        let huge = "x".repeat(MAX_TIER_B_CACHE_BYTES + 128);
        let forced_ctx = ctx_for(true);
        let (fail_snap, fail_meta) = probe_tier_b_slot(
            &forced_ctx,
            &req,
            |_, _| Ok(serde_json::json!({"amt": 99.0, "blob": huge})),
            |_, _| true,
            build_amt_test_snap,
        );
        assert!(matches!(fail_snap.state, ProviderState::Degraded { .. }));
        assert!(fail_meta.balance_observed_at.is_none());
        assert!(fail_meta.aborted_mid_sweep);
        assert!(pace.join("openrouter-backoff.json").exists());
        let raw_bal: BalanceCacheFile<serde_json::Value> =
            load_map_from_fs(&fs_handle, "openrouter-balance.json").ok_or("missing cache file")?;
        assert_eq!(raw_bal.slots["default"].payload["amt"], 5.0);
        assert_eq!(raw_bal.slots["default"].publish_seq, 1);
        let ord_ctx = ctx_for(false);
        let (ord_snap, ord_meta) = probe_tier_b_slot(
            &ord_ctx,
            &req,
            |_, _| Ok(serde_json::json!({"amt": 12.0})),
            |_, _| true,
            build_amt_test_snap,
        );
        assert_eq!(ord_snap.source_health, SourceHealth::LiveApi);
        assert_eq!(ord_snap.credit_balances[0].remaining, Some(5.0));
        assert_eq!(ord_meta.balance_publish_seq, Some(1));
        let (forced_snap, forced_meta) = probe_tier_b_slot(
            &forced_ctx,
            &req,
            |_, _| Ok(serde_json::json!({"amt": 15.0})),
            |_, _| true,
            build_amt_test_snap,
        );
        assert_eq!(forced_snap.credit_balances[0].remaining, Some(15.0));
        assert_eq!(forced_meta.balance_publish_seq, Some(2));
        Ok(())
    }

    #[test]
    fn evicted_balance_publish_floor_stays_monotonic_and_valid()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = TempDir::new()?;
        let cache = tmp.path().join(".cache");
        let pace = cache.join("pace");
        fs::create_dir_all(&pace)?;
        let _ = with_cache_lock(&cache, |pd| {
            let _ = save_cached_slot_locked(
                pd,
                "openrouter-balance.json",
                "default",
                CachedBalanceSlot {
                    fetched_at_unix_secs: now - 10,
                    publish_seq: 3,
                    unauth_seq: 0,
                    cred_fingerprint: "fp".to_owned(),
                    payload: serde_json::json!({"amt": 2.0}),
                },
                now,
            );
            let _ = bump_slot_unauth_seq_locked(pd, ProviderId::OpenRouter, "victim");
            for i in 0..(MAX_SLOT_EPOCH_ENTRIES + 2) {
                let _ = save_cached_slot_locked(
                    pd,
                    "openrouter-balance.json",
                    &format!("filler-{i:03}"),
                    CachedBalanceSlot {
                        fetched_at_unix_secs: now,
                        publish_seq: 7,
                        unauth_seq: 0,
                        cred_fingerprint: "fp".to_owned(),
                        payload: serde_json::json!({"amt": 1.0}),
                    },
                    now,
                );
            }
            Ok(())
        });
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let pre_bal: BalanceCacheFile<serde_json::Value> =
            load_map_from_fs(&fs_handle, "openrouter-balance.json").ok_or("missing balance")?;
        assert!(pre_bal.evicted_publish_floor >= 3);
        let cmd = test_support::StubCurlRunner::new();
        let clock = AtomicClock(std::sync::atomic::AtomicU64::new(now));
        let store = test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-evict");
        let idx = default_openrouter_index(now)?;
        let req = TierBSlotRequest {
            provider: ProviderId::OpenRouter,
            entry: &idx.entries[0],
            detected_path: None,
            cred_tag: "or",
        };
        let ctx = crate::registry::ProviderProbeContext {
            fs: &fs_handle,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache),
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &idx,
        };
        let (snap, meta) = probe_tier_b_slot(
            &ctx,
            &req,
            |_, _| Ok(serde_json::json!({"amt": 33.0})),
            |_, _| true,
            build_amt_test_snap,
        );
        assert_eq!(snap.credit_balances[0].remaining, Some(33.0));
        assert!(meta.balance_publish_seq.unwrap_or(0) > pre_bal.evicted_publish_floor);
        let fp = hash_cred_generation("or", b"fake-or-evict");
        let check = TierBSlotCheck {
            provider: ProviderId::OpenRouter,
            account_label: "default",
            region: None,
            expected_fp: Some(&fp),
            balance_observed_at: meta.balance_observed_at,
            balance_publish_seq: meta.balance_publish_seq,
            pre_unauth_seq: meta.pre_unauth_seq,
            fallback_obs_ts: now,
            now_secs: now,
        };
        assert!(matches!(
            validate_tier_b_slot_state(&fs_handle, &check),
            TierBSlotValidity::Valid
        ));
        Ok(())
    }

    #[test]
    fn legacy_sparse_slot_epochs_preserves_nonzero_floors_on_upgrade()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cache = tmp.path().join(".cache");
        let pace = cache.join("pace");
        fs::create_dir_all(&pace)?;
        fs::write(
            pace.join(TIER_B_SLOT_EPOCHS_FILE),
            r#"{"schema_version":1,"slots":{},"publish_seqs":{"openrouter:default":2},"evicted_epoch_floor":2,"evicted_unauth_floor":3}"#,
        )?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let before = load_slot_versions_from_fs(&fs_handle, ProviderId::OpenRouter, "default")
            .ok_or("missing versions")?;
        assert_eq!(before.slot_epoch, 2);
        assert_eq!(before.max_publish_seq, 2);
        assert_eq!(before.unauth_seq, 3);
        let _ = with_cache_lock(&cache, |pd| {
            assert!(bump_slot_unauth_seq_locked(
                pd,
                ProviderId::OpenRouter,
                "default"
            ));
            Ok(())
        });
        let after = load_slot_versions_from_fs(&fs_handle, ProviderId::OpenRouter, "default")
            .ok_or("missing updated versions")?;
        assert_eq!(after.slot_epoch, 2);
        assert_eq!(after.max_publish_seq, 2);
        assert_eq!(after.unauth_seq, 4);
        let raw_file: SlotEpochsFile =
            load_map_from_fs(&fs_handle, TIER_B_SLOT_EPOCHS_FILE).ok_or("missing epochs file")?;
        assert_eq!(raw_file.slots.get("openrouter:default").copied(), Some(2));
        Ok(())
    }

    #[test]
    fn clock_rollback_between_fetch_and_lock_rejects_future_skewed_publish()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = TempDir::new()?;
        let cache = tmp.path().join(".cache");
        let fp = hash_cred_generation("or", b"fake-or-rollback");
        save_cached_slot(
            &cache,
            "openrouter-balance.json",
            "default",
            CachedBalanceSlot {
                fetched_at_unix_secs: now,
                publish_seq: 1,
                unauth_seq: 0,
                cred_fingerprint: fp.clone(),
                payload: serde_json::json!({"amt": 10.0}),
            },
            now,
        );
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = test_support::StubCurlRunner::new();
        let clock = TestSeqClock {
            times: vec![now + 3_600, now + 1],
            idx: std::sync::atomic::AtomicUsize::new(0),
        };
        let store = test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-rollback");
        let idx = default_openrouter_index(now)?;
        let req = TierBSlotRequest {
            provider: ProviderId::OpenRouter,
            entry: &idx.entries[0],
            detected_path: None,
            cred_tag: "or",
        };
        let resolved = ResolvedSlotAuth {
            entry: idx.entries[0].clone(),
            slot_key: "default".to_owned(),
            secret: "fake-or-rollback".to_owned(),
            disk_config_dir: None,
            versions: SlotVersions {
                slot_epoch: 0,
                evicted_floor: 0,
                max_publish_seq: 1,
                slot_publish_seq: Some(1),
                unauth_seq: 0,
            },
        };
        let err_ctx = TierBErrorCtx {
            provider: ProviderId::OpenRouter,
            entry: &resolved.entry,
            detected_path: None,
            balance_file: "openrouter-balance.json",
            backoff_file: "openrouter-backoff.json",
            slot_key: "default",
            cred_fp: &fp,
            slot_epoch: 0,
        };
        let ctx = crate::registry::ProviderProbeContext {
            fs: &fs_handle,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache),
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &idx,
        };
        let always_usable = |_: &serde_json::Value, _: u64| true;
        let (snap, meta, aborted) = publish_tier_b_ok(
            &ctx,
            &req,
            &resolved,
            &err_ctx,
            PublishOkRequest {
                payload: serde_json::json!({"amt": 99.0}),
                fetch_started_at: now + 3_599,
                pre_versions: SlotVersions {
                    slot_epoch: 0,
                    evicted_floor: 0,
                    max_publish_seq: 1,
                    slot_publish_seq: Some(1),
                    unauth_seq: 0,
                },
                is_usable_fn: &always_usable,
            },
            build_amt_test_snap,
        );
        assert!(matches!(snap.state, ProviderState::Degraded { .. }));
        assert!(meta.is_none());
        assert!(aborted);
        let stored: BalanceCacheFile<serde_json::Value> =
            load_map_from_fs(&fs_handle, "openrouter-balance.json").ok_or("missing cache")?;
        assert_eq!(stored.slots["default"].fetched_at_unix_secs, now);
        assert_eq!(stored.slots["default"].payload["amt"], 10.0);
        Ok(())
    }

    fn make_acct_index(
        provider: ProviderId,
        accounts: &[&str],
        now: u64,
    ) -> Result<AuthIndex, Box<dyn std::error::Error>> {
        let mut idx = AuthIndex::default();
        for acct in accounts {
            idx.upsert(AuthIndexEntry {
                provider_id: provider,
                account_label: (*acct).to_owned(),
                region: None,
                key_scope: None,
                updated_at_unix_secs: now,
                revision: 0,
            })?;
        }
        Ok(idx)
    }

    #[test]
    fn legacy_v1_uncommitted_orphan_and_post_eviction_are_rejected_and_replaced()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = TempDir::new()?;
        let cache = tmp.path().join(".cache");
        let pace = cache.join("pace");
        fs::create_dir_all(&pace)?;
        let fp = hash_cred_generation("or", b"fake-or-legacy-v1");
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = test_support::StubCurlRunner::new();
        let clock = AtomicClock(std::sync::atomic::AtomicU64::new(now));
        let store = test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-legacy-v1");
        let idx = default_openrouter_index(now)?;
        let req = TierBSlotRequest {
            provider: ProviderId::OpenRouter,
            entry: &idx.entries[0],
            detected_path: None,
            cred_tag: "or",
        };
        let ctx = crate::registry::ProviderProbeContext {
            fs: &fs_handle,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache),
            allow_macos_keychain: false,
            force_live: false,
            secret_store: &store,
            auth_index: &idx,
        };
        let check = TierBSlotCheck {
            provider: ProviderId::OpenRouter,
            account_label: "default",
            region: None,
            expected_fp: Some(&fp),
            balance_observed_at: Some(now - 10),
            balance_publish_seq: Some(5),
            pre_unauth_seq: Some(0),
            fallback_obs_ts: now - 10,
            now_secs: now,
        };
        fs::write(
            pace.join(TIER_B_SLOT_EPOCHS_FILE),
            r#"{"schema_version":1,"slots":{},"publish_seqs":{"openrouter:default":1}}"#,
        )?;
        fs::write(
            pace.join("openrouter-balance.json"),
            format!(
                r#"{{"schema_version":1,"slots":{{"default":{{"fetched_at_unix_secs":{},"publish_seq":5,"cred_fingerprint":"{fp}","payload":{{"amt":77.0}}}}}}}}"#,
                now - 10
            ),
        )?;
        assert!(matches!(
            validate_tier_b_slot_state(&fs_handle, &check),
            TierBSlotValidity::PurgedOrRejected(None)
        ));
        let (snap1, _) = probe_tier_b_slot(
            &ctx,
            &req,
            |_, _| Ok(serde_json::json!({"amt": 11.0})),
            |_, _| true,
            build_amt_test_snap,
        );
        assert_eq!(snap1.credit_balances[0].remaining, Some(11.0));
        let stored1: BalanceCacheFile<serde_json::Value> =
            load_map_from_fs(&fs_handle, "openrouter-balance.json").ok_or("missing v2 file")?;
        assert_eq!(stored1.schema_version, TIER_B_BALANCE_CACHE_SCHEMA_VERSION);
        assert_eq!(stored1.slot_publish_seqs.get("default").copied(), Some(2));

        // Post-eviction legacy v1 file without slot_publish_seqs must also be rejected and replaced.
        fs::remove_file(pace.join(TIER_B_SLOT_EPOCHS_FILE))?;
        fs::write(
            pace.join("openrouter-balance.json"),
            format!(
                r#"{{"schema_version":1,"slots":{{"default":{{"fetched_at_unix_secs":{},"publish_seq":9,"cred_fingerprint":"{fp}","payload":{{"amt":88.0}}}}}},"evicted_publish_floor":4}}"#,
                now - 5
            ),
        )?;
        assert!(matches!(
            validate_tier_b_slot_state(&fs_handle, &check),
            TierBSlotValidity::PurgedOrRejected(None)
        ));
        let (snap2, _) = probe_tier_b_slot(
            &ctx,
            &req,
            |_, _| Ok(serde_json::json!({"amt": 22.0})),
            |_, _| true,
            build_amt_test_snap,
        );
        assert_eq!(snap2.credit_balances[0].remaining, Some(22.0));
        let stored2: BalanceCacheFile<serde_json::Value> =
            load_map_from_fs(&fs_handle, "openrouter-balance.json").ok_or("missing v2 file")?;
        assert_eq!(stored2.schema_version, TIER_B_BALANCE_CACHE_SCHEMA_VERSION);
        Ok(())
    }

    fn amt_balance_slot(
        fetched_at_unix_secs: u64,
        publish_seq: u64,
        cred_fingerprint: &str,
        amt: f64,
    ) -> CachedBalanceSlot<serde_json::Value> {
        CachedBalanceSlot {
            fetched_at_unix_secs,
            publish_seq,
            unauth_seq: 0,
            cred_fingerprint: cred_fingerprint.to_owned(),
            payload: serde_json::json!({"amt": amt}),
        }
    }

    fn call_publish_amt_ok(
        ctx: &crate::registry::ProviderProbeContext<'_>,
        entry: &AuthIndexEntry,
        secret: &str,
        slot_key: &str,
        pre_versions: SlotVersions,
        amt: f64,
    ) -> (ProviderSnapshot, Option<PublishedBalanceStamp>, bool) {
        let req = TierBSlotRequest {
            provider: ProviderId::OpenRouter,
            entry,
            detected_path: None,
            cred_tag: "or",
        };
        let resolved = ResolvedSlotAuth {
            entry: entry.clone(),
            secret: secret.to_owned(),
            slot_key: slot_key.to_owned(),
            versions: pre_versions,
            disk_config_dir: None,
        };
        let fp = hash_cred_generation("or", secret.as_bytes());
        let err_ctx = TierBErrorCtx {
            provider: ProviderId::OpenRouter,
            entry,
            detected_path: None,
            balance_file: "openrouter-balance.json",
            backoff_file: "openrouter-backoff.json",
            slot_key,
            cred_fp: &fp,
            slot_epoch: pre_versions.slot_epoch,
        };
        let always_usable = |_: &serde_json::Value, _: u64| true;
        publish_tier_b_ok(
            ctx,
            &req,
            &resolved,
            &err_ctx,
            PublishOkRequest {
                payload: serde_json::json!({"amt": amt}),
                fetch_started_at: ctx.clock.now_unix_secs(),
                pre_versions,
                is_usable_fn: &always_usable,
            },
            build_amt_test_snap,
        )
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_balance_file_still_records_401_and_purges_on_recovery()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt as _;

        let (now, tmp) = (1_765_000_000_u64, TempDir::new()?);
        let cache = tmp.path().join(".cache");
        let bal_path = cache.join("pace/openrouter-balance.json");
        let fp = hash_cred_generation("or", b"fake-or-401-io");
        let slot = amt_balance_slot(now - 10, 1, &fp, 50.0);
        save_cached_slot(&cache, "openrouter-balance.json", "default", slot, now);
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = test_support::StubCurlRunner::new();
        let clock = AtomicClock(std::sync::atomic::AtomicU64::new(now));
        let store = test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-401-io");
        let idx = default_openrouter_index(now)?;
        let req = TierBSlotRequest {
            provider: ProviderId::OpenRouter,
            entry: &idx.entries[0],
            detected_path: None,
            cred_tag: "or",
        };
        let forced_ctx = crate::registry::ProviderProbeContext {
            fs: &fs_handle,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache),
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &idx,
        };
        let mut was_unreadable = false;
        let (snap1, _) = probe_tier_b_slot(
            &forced_ctx,
            &req,
            |_, _| {
                if fs::set_permissions(&bal_path, fs::Permissions::from_mode(0o000)).is_ok() {
                    was_unreadable = fs::read(&bal_path).is_err();
                }
                Err(TierBFetchError::Unauthorized(401))
            },
            |_, _| true,
            build_amt_test_snap,
        );
        let kind = |s: &ProviderSnapshot| s.last_attempt.as_ref().map(|a| a.kind);
        assert_eq!(kind(&snap1), Some(RefreshAttemptKind::AuthExpired));
        let epochs: SlotEpochsFile =
            load_map_from_fs(&fs_handle, TIER_B_SLOT_EPOCHS_FILE).ok_or("missing epochs")?;
        let unauth = epochs.unauth_seqs.get("openrouter:default").copied();
        assert!(unauth.unwrap_or(0) >= 1);
        let ord_ctx = crate::registry::ProviderProbeContext {
            force_live: false,
            ..forced_ctx
        };
        if was_unreadable {
            let (mid, _) = probe_tier_b_slot(
                &ord_ctx,
                &req,
                |_, _| Ok(serde_json::json!({"amt": 99.0})),
                |_, _| true,
                build_amt_test_snap,
            );
            assert_eq!(kind(&mid), Some(RefreshAttemptKind::AuthExpired));
        }
        let _ = fs::set_permissions(&bal_path, fs::Permissions::from_mode(0o600));
        let check = TierBSlotCheck {
            provider: ProviderId::OpenRouter,
            account_label: "default",
            region: None,
            expected_fp: Some(&fp),
            balance_observed_at: Some(now - 10),
            balance_publish_seq: Some(1),
            pre_unauth_seq: Some(0),
            fallback_obs_ts: now - 10,
            now_secs: now,
        };
        assert!(matches!(
            validate_tier_b_slot_state(&fs_handle, &check),
            TierBSlotValidity::ActiveUnauth(_, _)
        ));
        let (snap2, _) = probe_tier_b_slot(
            &ord_ctx,
            &req,
            |_, _| Ok(serde_json::json!({"amt": 99.0})),
            |_, _| true,
            build_amt_test_snap,
        );
        assert_eq!(kind(&snap2), Some(RefreshAttemptKind::AuthExpired));
        assert_eq!(
            snap2.credit_balances,
            [] as [pace_core::CreditBalanceEntry; 0]
        );
        if was_unreadable {
            assert!(!bal_path.exists());
        }
        Ok(())
    }

    #[test]
    fn removing_last_balance_preserves_provider_publish_floor_against_same_second_stale_write()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = TempDir::new()?;
        let cache = tmp.path().join(".cache");
        let pace = cache.join("pace");
        fs::create_dir_all(&pace)?;
        let fp_b = hash_cred_generation("or", b"fake-or-acct-b");
        let bal_path = pace.join("openrouter-balance.json");
        let init = BalanceCacheFile {
            schema_version: TIER_B_BALANCE_CACHE_SCHEMA_VERSION,
            slots: BTreeMap::from([("b".to_owned(), amt_balance_slot(now - 5, 12, &fp_b, 50.0))]),
            slot_publish_seqs: BTreeMap::from([("b".to_owned(), 12)]),
            evicted_publish_floor: 12,
        };
        fs::write(&bal_path, serde_json::to_string(&init)?)?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let pre_a = load_slot_versions_from_fs(&fs_handle, ProviderId::OpenRouter, "a")
            .ok_or("missing pre_a versions")?;
        assert_eq!(pre_a.evicted_floor, 12);
        assert_eq!(pre_a.max_publish_seq, 12);
        assert_eq!(pre_a.slot_publish_seq, None);
        let _ = with_cache_lock(&cache, |pd| {
            assert!(
                remove_cached_slot_if_fp_and_unauth_locked(
                    pd,
                    ProviderId::OpenRouter,
                    "openrouter-balance.json",
                    "b",
                    &fp_b,
                    None,
                )
                .0
            );
            Ok(())
        });
        assert!(!bal_path.exists());
        let epochs: SlotEpochsFile =
            load_map_from_fs(&fs_handle, TIER_B_SLOT_EPOCHS_FILE).ok_or("missing epochs")?;
        assert_eq!(epochs.provider_publish_floors.get("openrouter"), Some(&12));
        let (cmd, clock, store) = (
            test_support::StubCurlRunner::new(),
            AtomicClock(std::sync::atomic::AtomicU64::new(now)),
            test_support::MockSecretStore::new(),
        );
        store.insert(ProviderId::OpenRouter, "a", "fake-or-acct-a");
        let idx = make_acct_index(ProviderId::OpenRouter, &["a"], now)?;
        let req = TierBSlotRequest {
            provider: ProviderId::OpenRouter,
            entry: &idx.entries[0],
            detected_path: None,
            cred_tag: "or",
        };
        let ctx = crate::registry::ProviderProbeContext {
            fs: &fs_handle,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache),
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &idx,
        };
        let (fast_snap, fast_meta) = probe_tier_b_slot(
            &ctx,
            &req,
            |_, _| Ok(serde_json::json!({"amt": 42.0})),
            |_, _| true,
            build_amt_test_snap,
        );
        assert_eq!(fast_snap.credit_balances[0].remaining, Some(42.0));
        assert_eq!(fast_meta.balance_publish_seq, Some(13));
        let (slow_snap, slow_stamp, aborted) =
            call_publish_amt_ok(&ctx, &idx.entries[0], "fake-or-acct-a", "a", pre_a, 7.0);
        assert!(!aborted);
        assert_eq!(slow_snap.credit_balances[0].remaining, Some(42.0));
        assert_eq!(slow_stamp.map(|s| s.publish_seq), Some(13));
        let stored: BalanceCacheFile<serde_json::Value> =
            load_map_from_fs(&fs_handle, "openrouter-balance.json").ok_or("missing balance")?;
        assert_eq!(stored.slots["a"].payload["amt"], 42.0);
        assert_eq!(stored.slots["a"].publish_seq, 13);
        Ok(())
    }

    #[test]
    fn unrelated_account_eviction_does_not_abort_inflight_first_fetch()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = TempDir::new()?;
        let cache = tmp.path().join(".cache");
        fs::create_dir_all(cache.join("pace"))?;
        let _ = with_cache_lock(&cache, |pd| {
            let bf = "openrouter-balance.json";
            let _ =
                save_cached_slot_locked(pd, bf, "b", amt_balance_slot(now, 1, "fp-b", 1.0), now);
            let _ = save_cached_slot_locked(
                pd,
                bf,
                "c",
                amt_balance_slot(now - 20, 10, "fp-c", 2.0),
                now,
            );
            Ok(())
        });
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let pre_a = load_slot_versions_from_fs(&fs_handle, ProviderId::OpenRouter, "a")
            .ok_or("missing pre_a")?;
        assert_eq!(pre_a.evicted_floor, 0);
        assert_eq!(pre_a.max_publish_seq, 10);
        assert_eq!(pre_a.slot_publish_seq, None);
        let _ = with_cache_lock(&cache, |pd| {
            for i in 0..MAX_SLOT_EPOCH_ENTRIES {
                let k = format!("fill-{i:03}");
                let _ = save_cached_slot_locked(
                    pd,
                    "openrouter-balance.json",
                    &k,
                    amt_balance_slot(now, 20, "fp-f", 3.0),
                    now,
                );
            }
            Ok(())
        });
        let mid: BalanceCacheFile<serde_json::Value> =
            load_map_from_fs(&fs_handle, "openrouter-balance.json").ok_or("missing mid balance")?;
        assert!(!mid.slots.contains_key("c"));
        assert_eq!(mid.evicted_publish_floor, 10);
        let (cmd, clock, store) = (
            test_support::StubCurlRunner::new(),
            AtomicClock(std::sync::atomic::AtomicU64::new(now)),
            test_support::MockSecretStore::new(),
        );
        store.insert(ProviderId::OpenRouter, "a", "fake-or-first-a");
        let idx = make_acct_index(ProviderId::OpenRouter, &["a"], now)?;
        let ctx = crate::registry::ProviderProbeContext {
            fs: &fs_handle,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache),
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &idx,
        };
        let (snap, stamp, aborted) =
            call_publish_amt_ok(&ctx, &idx.entries[0], "fake-or-first-a", "a", pre_a, 19.0);
        assert!(!aborted);
        assert_eq!(snap.source_health, SourceHealth::LiveApi);
        assert_eq!(snap.credit_balances[0].remaining, Some(19.0));
        assert!(stamp.is_some_and(|s| s.publish_seq > mid.evicted_publish_floor));
        Ok(())
    }

    #[test]
    fn oversized_balance_file_recovers_on_forced_refresh() -> Result<(), Box<dyn std::error::Error>>
    {
        let now = 1_765_000_000_u64;
        let tmp = TempDir::new()?;
        let cache = tmp.path().join(".cache");
        let pace = cache.join("pace");
        fs::create_dir_all(&pace)?;
        fs::write(
            pace.join("openrouter-balance.json"),
            "x".repeat(MAX_TIER_B_CACHE_BYTES + 256),
        )?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = test_support::StubCurlRunner::new();
        let clock = AtomicClock(std::sync::atomic::AtomicU64::new(now));
        let store = test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-oversized");
        let idx = default_openrouter_index(now)?;
        let req = TierBSlotRequest {
            provider: ProviderId::OpenRouter,
            entry: &idx.entries[0],
            detected_path: None,
            cred_tag: "or",
        };
        let ctx = crate::registry::ProviderProbeContext {
            fs: &fs_handle,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache),
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &idx,
        };
        let (snap, meta) = probe_tier_b_slot(
            &ctx,
            &req,
            |_, _| Ok(serde_json::json!({"amt": 25.0})),
            |_, _| true,
            build_amt_test_snap,
        );
        assert_eq!(snap.source_health, SourceHealth::LiveApi);
        assert_eq!(snap.credit_balances[0].remaining, Some(25.0));
        assert!(!meta.aborted_mid_sweep);
        let stored: BalanceCacheFile<serde_json::Value> =
            load_map_from_fs(&fs_handle, "openrouter-balance.json").ok_or("missing recovered")?;
        assert_eq!(stored.schema_version, TIER_B_BALANCE_CACHE_SCHEMA_VERSION);
        assert_eq!(stored.slots["default"].payload["amt"], 25.0);
        Ok(())
    }

    #[test]
    fn legacy_v1_dashboard_snapshot_remains_invalid_after_same_second_v2_replacement()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = TempDir::new()?;
        let cache = tmp.path().join(".cache");
        let cfg = tmp.path().join(".config");
        let pace = cache.join("pace");
        fs::create_dir_all(&pace)?;
        let fp = hash_cred_generation("or", b"fake-or-legacy-dash");
        let idx = default_openrouter_index(now)?;
        crate::secret_store::save_auth_index_to_dir(&cfg, &idx)?;
        let v2 = BalanceCacheFile {
            schema_version: TIER_B_BALANCE_CACHE_SCHEMA_VERSION,
            slots: BTreeMap::from([("default".to_owned(), amt_balance_slot(now, 2, &fp, 11.0))]),
            slot_publish_seqs: BTreeMap::from([("default".to_owned(), 2)]),
            evicted_publish_floor: 0,
        };
        fs::write(
            pace.join("openrouter-balance.json"),
            serde_json::to_string(&v2)?,
        )?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let p = build_amt_test_snap(
            &serde_json::json!({"amt": 77.0}),
            now,
            SourceHealth::LiveApi,
            None,
        );
        let snap = pace_core::build_dashboard(now, vec![attach_slot_identity(p, "default", None)]);
        let mk_gen = |schema, seq| CachedTierBSlotGen {
            provider_id: ProviderId::OpenRouter,
            account_label: "default".to_owned(),
            region: None,
            cred_fingerprint: fp.clone(),
            slot_epoch: 0,
            fetched_at_unix_secs: Some(now),
            publish_seq: Some(seq),
            unauth_seq: Some(0),
            balance_cache_schema: schema,
        };
        assert!(has_invalidated_tier_b_slot_for_snapshot(
            &fs_handle,
            &snap,
            &[mk_gen(0, 5)],
            now
        ));
        assert!(has_invalidated_tier_b_slot_for_snapshot(
            &fs_handle,
            &snap,
            &[],
            now
        ));
        assert!(!has_invalidated_tier_b_slot_for_snapshot(
            &fs_handle,
            &snap,
            &[mk_gen(TIER_B_BALANCE_CACHE_SCHEMA_VERSION, 2)],
            now
        ));
        Ok(())
    }

    #[test]
    fn rejected_balance_stays_unusable_at_and_past_tombstone_expiry_on_503()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = TempDir::new()?;
        let cache = tmp.path().join(".cache");
        let fp = hash_cred_generation("or", b"fake-or-tomb-exp");
        save_cached_slot(
            &cache,
            "openrouter-balance.json",
            "default",
            amt_balance_slot(now, 1, &fp, 50.0),
            now,
        );
        let unauth = ApiBackoffState {
            reason: BACKOFF_REASON_UNAUTHORIZED.to_owned(),
            written_at_unix: now,
            retry_after_unix: now + 300,
            cred_fingerprint: Some(fp.clone()),
        };
        save_slot_backoff(
            &cache,
            "openrouter-backoff.json",
            "default",
            unauth.clone(),
            now,
        );
        let _ = with_cache_lock(&cache, |pd| {
            assert!(bump_slot_unauth_seq_locked(
                pd,
                ProviderId::OpenRouter,
                "default"
            ));
            Ok(())
        });
        record_incomplete_unauth_cleanup(
            Some(&cache),
            ProviderId::OpenRouter,
            "default",
            &unauth,
            0,
        );
        let at_expiry = now + TIER_B_GRACE_TTL_SECS;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = test_support::StubCurlRunner::new();
        let clock = AtomicClock(std::sync::atomic::AtomicU64::new(at_expiry));
        let store = test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-tomb-exp");
        let idx = default_openrouter_index(now)?;
        let req = TierBSlotRequest {
            provider: ProviderId::OpenRouter,
            entry: &idx.entries[0],
            detected_path: None,
            cred_tag: "or",
        };
        let ctx = crate::registry::ProviderProbeContext {
            fs: &fs_handle,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache),
            allow_macos_keychain: false,
            force_live: false,
            secret_store: &store,
            auth_index: &idx,
        };
        let (snap, _) = probe_tier_b_slot(
            &ctx,
            &req,
            |_, _| Err(TierBFetchError::Transient("503".to_owned())),
            |_, _| true,
            build_amt_test_snap,
        );
        assert_eq!(
            snap.credit_balances,
            [] as [pace_core::CreditBalanceEntry; 0]
        );
        assert_ne!(snap.source_health, SourceHealth::LiveApi);
        let past_skew = at_expiry + TIER_B_FUTURE_SKEW_SECS + 1;
        assert!(
            load_cached_slot::<serde_json::Value>(
                &fs_handle,
                ProviderId::OpenRouter,
                "default",
                &fp,
                past_skew,
                TIER_B_GRACE_TTL_SECS + TIER_B_FUTURE_SKEW_SECS + 60,
            )
            .is_none()
        );
        Ok(())
    }

    #[test]
    fn stale_expired_deferred_cleanup_does_not_delete_newer_successful_balance()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = TempDir::new()?;
        let cache = tmp.path().join(".cache");
        let pace = cache.join("pace");
        fs::create_dir_all(&pace)?;
        let fp = hash_cred_generation("or", b"fake-or-deferred-race");
        let stale_unauth = ApiBackoffState {
            reason: BACKOFF_REASON_UNAUTHORIZED.to_owned(),
            written_at_unix: now - 400,
            retry_after_unix: now - 100,
            cred_fingerprint: Some(fp.clone()),
        };
        record_incomplete_unauth_cleanup(
            Some(&cache),
            ProviderId::OpenRouter,
            "default",
            &stale_unauth,
            0,
        );
        let _ = with_cache_lock(&cache, |pd| {
            assert!(bump_slot_unauth_seq_locked(
                pd,
                ProviderId::OpenRouter,
                "default"
            ));
            let recovered = CachedBalanceSlot {
                fetched_at_unix_secs: now,
                publish_seq: 2,
                unauth_seq: 1,
                cred_fingerprint: fp.clone(),
                payload: serde_json::json!({"amt": 42.0}),
            };
            assert!(save_cached_slot_locked(
                pd,
                "openrouter-balance.json",
                "default",
                recovered,
                now
            ));
            Ok(())
        });
        let snap_path = pace.join("last-snapshot.json");
        fs::write(&snap_path, "{}")?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = test_support::StubCurlRunner::new();
        let clock = AtomicClock(std::sync::atomic::AtomicU64::new(now));
        let store = test_support::MockSecretStore::new();
        let idx = default_openrouter_index(now)?;
        let req = TierBSlotRequest {
            provider: ProviderId::OpenRouter,
            entry: &idx.entries[0],
            detected_path: None,
            cred_tag: "or",
        };
        let resolved = ResolvedSlotAuth {
            entry: idx.entries[0].clone(),
            secret: "fake-or-deferred-race".to_owned(),
            slot_key: "default".to_owned(),
            versions: SlotVersions::default(),
            disk_config_dir: None,
        };
        let err_ctx = TierBErrorCtx {
            provider: ProviderId::OpenRouter,
            entry: &idx.entries[0],
            detected_path: None,
            balance_file: "openrouter-balance.json",
            backoff_file: "openrouter-backoff.json",
            slot_key: "default",
            cred_fp: &fp,
            slot_epoch: 0,
        };
        let ctx = crate::registry::ProviderProbeContext {
            fs: &fs_handle,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache),
            allow_macos_keychain: false,
            force_live: false,
            secret_store: &store,
            auth_index: &idx,
        };
        try_purge_expired_pending_unauth(&ctx, &req, &resolved, &err_ctx);
        let stored: BalanceCacheFile<serde_json::Value> =
            load_map_from_fs(&fs_handle, "openrouter-balance.json").ok_or("missing balance")?;
        assert_eq!(stored.slots["default"].payload["amt"], 42.0);
        assert_eq!(stored.slots["default"].publish_seq, 2);
        assert!(snap_path.exists());
        assert!(
            !pace
                .join(unauth_tombstone_filename(ProviderId::OpenRouter, "default"))
                .exists()
        );
        Ok(())
    }

    #[test]
    fn payload_eviction_preserves_per_slot_publish_seq_in_both_directions()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp_false = TempDir::new()?;
        let cache_f = tmp_false.path().join(".cache");
        fs::create_dir_all(cache_f.join("pace"))?;
        let _ = with_cache_lock(&cache_f, |pd| {
            assert!(raise_provider_publish_floor_locked(
                pd,
                ProviderId::OpenRouter,
                10
            ));
            let old = amt_balance_slot(now - TIER_B_CACHE_RETENTION_SECS - 10, 1, "fp-a", 5.0);
            assert!(save_cached_slot_locked(
                pd,
                "openrouter-balance.json",
                "a",
                old,
                now
            ));
            Ok(())
        });
        let fs_f = RealFileSystem::with_home(tmp_false.path().to_string_lossy().as_ref());
        let pre_a = load_slot_versions_from_fs(&fs_f, ProviderId::OpenRouter, "a")
            .ok_or("missing pre_a")?;
        let _ = with_cache_lock(&cache_f, |pd| {
            let b = amt_balance_slot(now, 11, "fp-b", 9.0);
            assert!(save_cached_slot_locked(
                pd,
                "openrouter-balance.json",
                "b",
                b,
                now
            ));
            Ok(())
        });
        let (cmd, clock, store) = (
            test_support::StubCurlRunner::new(),
            AtomicClock(std::sync::atomic::AtomicU64::new(now)),
            test_support::MockSecretStore::new(),
        );
        let idx = make_acct_index(ProviderId::OpenRouter, &["a"], now)?;
        let ctx_f = crate::registry::ProviderProbeContext {
            fs: &fs_f,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache_f),
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &idx,
        };
        let (snap_f, stamp_f, aborted_f) =
            call_publish_amt_ok(&ctx_f, &idx.entries[0], "fake-or-a", "a", pre_a, 15.0);
        assert!(!aborted_f);
        assert_eq!(snap_f.credit_balances[0].remaining, Some(15.0));
        assert!(stamp_f.is_some_and(|s| s.publish_seq >= 11));

        let tmp_miss = TempDir::new()?;
        let cache_m = tmp_miss.path().join(".cache");
        fs::create_dir_all(cache_m.join("pace"))?;
        let fs_m = RealFileSystem::with_home(tmp_miss.path().to_string_lossy().as_ref());
        let pre_first = load_slot_versions_from_fs(&fs_m, ProviderId::OpenRouter, "a")
            .ok_or("missing pre_first")?;
        let _ = with_cache_lock(&cache_m, |pd| {
            let bf = "openrouter-balance.json";
            assert!(save_cached_slot_locked(
                pd,
                bf,
                "a",
                amt_balance_slot(now, 1, "fp-a", 9.0),
                now
            ));
            for i in 0..=MAX_AUTH_INDEX_ENTRIES {
                let s = amt_balance_slot(now, 2, "fp-s", 1.0);
                assert!(save_cached_slot_locked(
                    pd,
                    bf,
                    &format!("z-{i:03}"),
                    s,
                    now
                ));
            }
            Ok(())
        });
        let ctx_m = crate::registry::ProviderProbeContext {
            fs: &fs_m,
            persist_cache_root: Some(&cache_m),
            ..ctx_f
        };
        let (snap_m, _, aborted_m) =
            call_publish_amt_ok(&ctx_m, &idx.entries[0], "fake-or-a", "a", pre_first, 7.0);
        assert!(aborted_m);
        assert!(matches!(snap_m.state, ProviderState::Degraded { .. }));
        Ok(())
    }

    #[cfg(unix)]
    fn call_handle_amt_503(
        ctx: &crate::registry::ProviderProbeContext<'_>,
        entry: &AuthIndexEntry,
        secret: &str,
        pre: SlotVersions,
        now: u64,
    ) -> ProviderSnapshot {
        let req = TierBSlotRequest {
            provider: ProviderId::OpenRouter,
            entry,
            detected_path: None,
            cred_tag: "or",
        };
        let resolved = ResolvedSlotAuth {
            entry: entry.clone(),
            secret: secret.to_owned(),
            slot_key: "default".to_owned(),
            versions: pre,
            disk_config_dir: None,
        };
        let fp = hash_cred_generation("or", secret.as_bytes());
        let err_ctx = TierBErrorCtx {
            provider: ProviderId::OpenRouter,
            entry,
            detected_path: None,
            balance_file: "openrouter-balance.json",
            backoff_file: "openrouter-backoff.json",
            slot_key: "default",
            cred_fp: &fp,
            slot_epoch: pre.slot_epoch,
        };
        let transient = TierBFetchError::Transient("503".to_owned());
        let always = |_: &serde_json::Value, _: u64| true;
        handle_tier_b_fetch_err(
            ctx,
            &req,
            &resolved,
            &err_ctx,
            FetchErrCall {
                fetch_started_at: now,
                err_now: now,
                pre_versions: pre,
                err: &transient,
                grace_slot: None,
                is_usable_fn: &always,
            },
            build_amt_test_snap,
        )
        .0
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_200_and_503_during_unreadable_balance_report_auth_expired()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt as _;

        let (now, tmp) = (1_765_000_000_u64, TempDir::new()?);
        let cache = tmp.path().join(".cache");
        let bal_path = cache.join("pace/openrouter-balance.json");
        let fp = hash_cred_generation("or", b"fake-or-conc-unauth");
        save_cached_slot(
            &cache,
            "openrouter-balance.json",
            "default",
            amt_balance_slot(now - 5, 1, &fp, 50.0),
            now,
        );
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let pre = load_slot_versions_from_fs(&fs_handle, ProviderId::OpenRouter, "default")
            .ok_or("missing pre")?;
        let unauth = ApiBackoffState {
            reason: BACKOFF_REASON_UNAUTHORIZED.to_owned(),
            written_at_unix: now,
            retry_after_unix: now + 300,
            cred_fingerprint: Some(fp),
        };
        save_slot_backoff(&cache, "openrouter-backoff.json", "default", unauth, now);
        let _ = with_cache_lock(&cache, |pd| {
            assert!(bump_slot_unauth_seq_locked(
                pd,
                ProviderId::OpenRouter,
                "default"
            ));
            Ok(())
        });
        let was_unreadable = fs::set_permissions(&bal_path, fs::Permissions::from_mode(0o000))
            .is_ok()
            && fs::read(&bal_path).is_err();
        let (cmd, clock, store) = (
            test_support::StubCurlRunner::new(),
            AtomicClock(std::sync::atomic::AtomicU64::new(now)),
            test_support::MockSecretStore::new(),
        );
        let idx = default_openrouter_index(now)?;
        let ctx = crate::registry::ProviderProbeContext {
            fs: &fs_handle,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache),
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &idx,
        };
        if was_unreadable {
            let (ok_snap, _, _) = call_publish_amt_ok(
                &ctx,
                &idx.entries[0],
                "fake-or-conc-unauth",
                "default",
                pre,
                60.0,
            );
            let err_snap =
                call_handle_amt_503(&ctx, &idx.entries[0], "fake-or-conc-unauth", pre, now);
            let kind = |s: &ProviderSnapshot| s.last_attempt.as_ref().map(|a| a.kind);
            assert_eq!(kind(&ok_snap), Some(RefreshAttemptKind::AuthExpired));
            assert_eq!(kind(&err_snap), Some(RefreshAttemptKind::AuthExpired));
        }
        let _ = fs::set_permissions(&bal_path, fs::Permissions::from_mode(0o600));
        Ok(())
    }

    #[test]
    fn no_root_401_records_in_process_rejection_and_blocks_subsequent_503_grace()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = TempDir::new()?;
        let cache = tmp.path().join(".cache");
        fs::create_dir_all(cache.join("pace"))?;
        let fp = hash_cred_generation("or", b"fake-or-noroot");
        save_cached_slot(
            &cache,
            "openrouter-balance.json",
            "default",
            amt_balance_slot(now - 301, 1, &fp, 55.0),
            now,
        );
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = test_support::StubCurlRunner::new();
        let clock = AtomicClock(std::sync::atomic::AtomicU64::new(now));
        let store = test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-noroot");
        let idx = default_openrouter_index(now)?;
        let req = TierBSlotRequest {
            provider: ProviderId::OpenRouter,
            entry: &idx.entries[0],
            detected_path: None,
            cred_tag: "or",
        };
        let ctx = crate::registry::ProviderProbeContext {
            fs: &fs_handle,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: None,
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &idx,
        };
        let (s1, _) = probe_tier_b_slot(
            &ctx,
            &req,
            |_, _| Err(TierBFetchError::Unauthorized(401)),
            |_, _| true,
            build_amt_test_snap,
        );
        assert_eq!(
            s1.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::AuthExpired)
        );
        assert_eq!(s1.credit_balances, [] as [pace_core::CreditBalanceEntry; 0]);
        clock.0.store(now + 1, std::sync::atomic::Ordering::SeqCst);
        let (s2, _) = probe_tier_b_slot(
            &ctx,
            &req,
            |_, _| Err(TierBFetchError::Transient("503".to_owned())),
            |_, _| true,
            build_amt_test_snap,
        );
        assert_eq!(
            s2.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::AuthExpired)
        );
        assert_ne!(s2.source_health, SourceHealth::SnapshotCache);
        assert_eq!(s2.credit_balances, [] as [pace_core::CreditBalanceEntry; 0]);
        clear_deferred_unauth(Some(&cache), ProviderId::OpenRouter, "default");
        Ok(())
    }

    #[test]
    fn expired_tombstone_replay_during_200_stamps_reloaded_unauth_seq()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = TempDir::new()?;
        let cache = tmp.path().join(".cache");
        let pace = cache.join("pace");
        fs::create_dir_all(&pace)?;
        let fp = hash_cred_generation("or", b"fake-or-reloaded");
        let tomb = ApiBackoffState {
            reason: BACKOFF_REASON_UNAUTHORIZED.to_owned(),
            written_at_unix: now - 301,
            retry_after_unix: now - 1,
            cred_fingerprint: Some(fp),
        };
        record_incomplete_unauth_cleanup(Some(&cache), ProviderId::OpenRouter, "default", &tomb, 0);
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let pre = load_slot_versions_from_fs(&fs_handle, ProviderId::OpenRouter, "default")
            .ok_or("missing pre")?;
        assert_eq!(pre.unauth_seq, 0);
        let (cmd, clock, store) = (
            test_support::StubCurlRunner::new(),
            AtomicClock(std::sync::atomic::AtomicU64::new(now)),
            test_support::MockSecretStore::new(),
        );
        let idx = default_openrouter_index(now)?;
        let ctx = crate::registry::ProviderProbeContext {
            fs: &fs_handle,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache),
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &idx,
        };
        let (snap, stamp, aborted) = call_publish_amt_ok(
            &ctx,
            &idx.entries[0],
            "fake-or-reloaded",
            "default",
            pre,
            42.0,
        );
        assert!(!aborted);
        assert_eq!(snap.credit_balances[0].remaining, Some(42.0));
        assert_eq!(stamp.map(|s| s.unauth_seq), Some(1));
        let stored: BalanceCacheFile<serde_json::Value> =
            load_map_from_fs(&fs_handle, "openrouter-balance.json").ok_or("missing stored")?;
        assert_eq!(stored.slots["default"].unauth_seq, 1);
        let fp_read = hash_cred_generation("or", b"fake-or-reloaded");
        assert!(
            load_cached_slot::<serde_json::Value>(
                &fs_handle,
                ProviderId::OpenRouter,
                "default",
                &fp_read,
                now,
                TIER_B_GRACE_TTL_SECS,
            )
            .is_some()
        );
        assert!(
            !pace
                .join(unauth_tombstone_filename(ProviderId::OpenRouter, "default"))
                .exists()
        );
        Ok(())
    }

    fn seed_recovered_gen1(cache: &Path, fp: &str, now: u64) {
        let _ = with_cache_lock(cache, |pd| {
            assert!(bump_slot_unauth_seq_locked(
                pd,
                ProviderId::OpenRouter,
                "default"
            ));
            let recovered = CachedBalanceSlot {
                fetched_at_unix_secs: now,
                publish_seq: 2,
                unauth_seq: 1,
                cred_fingerprint: fp.to_owned(),
                payload: serde_json::json!({"amt": 42.0}),
            };
            assert!(save_cached_slot_locked(
                pd,
                "openrouter-balance.json",
                "default",
                recovered,
                now
            ));
            Ok(())
        });
    }

    #[test]
    fn active_deferred_replay_after_expiry_preserves_newer_recovery_balance_and_dashboard()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = TempDir::new()?;
        let cache = tmp.path().join(".cache");
        let pace = cache.join("pace");
        fs::create_dir_all(&pace)?;
        let fp = hash_cred_generation("or", b"fake-or-act-def");
        seed_recovered_gen1(&cache, &fp, now);
        let snap_path = pace.join("last-snapshot.json");
        fs::write(&snap_path, "{}")?;
        let stale_active = ApiBackoffState {
            reason: BACKOFF_REASON_UNAUTHORIZED.to_owned(),
            written_at_unix: now - 10,
            retry_after_unix: now + 290,
            cred_fingerprint: Some(fp.clone()),
        };
        record_incomplete_unauth_cleanup(
            Some(&cache),
            ProviderId::OpenRouter,
            "default",
            &stale_active,
            0,
        );
        assert!(snap_path.exists());
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let (cmd, clock, store) = (
            test_support::StubCurlRunner::new(),
            AtomicClock(std::sync::atomic::AtomicU64::new(now)),
            test_support::MockSecretStore::new(),
        );
        let idx = default_openrouter_index(now)?;
        let req = TierBSlotRequest {
            provider: ProviderId::OpenRouter,
            entry: &idx.entries[0],
            detected_path: None,
            cred_tag: "or",
        };
        let resolved = ResolvedSlotAuth {
            entry: idx.entries[0].clone(),
            secret: "fake-or-act-def".to_owned(),
            slot_key: "default".to_owned(),
            versions: SlotVersions::default(),
            disk_config_dir: None,
        };
        let err_ctx = TierBErrorCtx {
            provider: ProviderId::OpenRouter,
            entry: &idx.entries[0],
            detected_path: None,
            balance_file: "openrouter-balance.json",
            backoff_file: "openrouter-backoff.json",
            slot_key: "default",
            cred_fp: &fp,
            slot_epoch: 0,
        };
        let ctx = crate::registry::ProviderProbeContext {
            fs: &fs_handle,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache),
            allow_macos_keychain: false,
            force_live: false,
            secret_store: &store,
            auth_index: &idx,
        };
        let (snap, aborted) = handle_deferred_unauth_before_probe(
            &ctx,
            &req,
            &resolved,
            &err_ctx,
            &stale_active,
            build_amt_test_snap,
        );
        assert!(aborted);
        assert!(matches!(snap.state, ProviderState::Degraded { .. }));
        assert_ne!(
            snap.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::AuthExpired)
        );
        let epochs = load_slot_epochs_only_from_fs(&fs_handle, ProviderId::OpenRouter, "default")
            .ok_or("missing epochs")?;
        assert_eq!(epochs.unauth_seq, 1);
        let stored: BalanceCacheFile<serde_json::Value> =
            load_map_from_fs(&fs_handle, "openrouter-balance.json").ok_or("missing balance")?;
        assert_eq!(stored.slots["default"].payload["amt"], 42.0);
        assert!(snap_path.exists());
        assert!(
            !pace
                .join(unauth_tombstone_filename(ProviderId::OpenRouter, "default"))
                .exists()
        );
        Ok(())
    }

    #[test]
    fn sequence_map_eviction_at_256_blocks_stale_first_fetch()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = TempDir::new()?;
        let cache = tmp.path().join(".cache");
        fs::create_dir_all(cache.join("pace"))?;
        let _ = with_cache_lock(&cache, |pd| {
            let mut slots = BTreeMap::new();
            let mut seqs = BTreeMap::new();
            for i in 0..MAX_SLOT_EPOCH_ENTRIES {
                let k = format!("s-{i:03}");
                seqs.insert(k.clone(), 1);
                if i < MAX_AUTH_INDEX_ENTRIES {
                    slots.insert(k, amt_balance_slot(now, 1, "fp-s", 1.0));
                }
            }
            let init = BalanceCacheFile {
                schema_version: TIER_B_BALANCE_CACHE_SCHEMA_VERSION,
                slots,
                slot_publish_seqs: seqs,
                evicted_publish_floor: 0,
            };
            assert!(
                write_json_bounded_nofollow(pd, "openrouter-balance.json", &init).is_ok_and(|w| w)
            );
            Ok(())
        });
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let pre_a = load_slot_versions_from_fs(&fs_handle, ProviderId::OpenRouter, "a")
            .ok_or("missing pre_a")?;
        assert_eq!(pre_a.evicted_floor, 0);
        assert_eq!(pre_a.max_publish_seq, 1);
        assert_eq!(pre_a.slot_publish_seq, None);
        let (cmd, clock, store) = (
            test_support::StubCurlRunner::new(),
            AtomicClock(std::sync::atomic::AtomicU64::new(now)),
            test_support::MockSecretStore::new(),
        );
        let idx = make_acct_index(ProviderId::OpenRouter, &["a"], now)?;
        let ctx = crate::registry::ProviderProbeContext {
            fs: &fs_handle,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache),
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &idx,
        };
        let (_, fast_stamp, fast_aborted) =
            call_publish_amt_ok(&ctx, &idx.entries[0], "fake-or-a", "a", pre_a, 20.0);
        assert!(!fast_aborted);
        assert_eq!(fast_stamp.map(|s| s.publish_seq), Some(2));
        let _ = with_cache_lock(&cache, |pd| {
            for i in 0..MAX_SLOT_EPOCH_ENTRIES {
                let k = format!("t-{i:03}");
                assert!(save_cached_slot_locked(
                    pd,
                    "openrouter-balance.json",
                    &k,
                    amt_balance_slot(now, 3, "fp-t", 3.0),
                    now
                ));
            }
            Ok(())
        });
        let mid: BalanceCacheFile<serde_json::Value> =
            load_map_from_fs(&fs_handle, "openrouter-balance.json").ok_or("missing mid")?;
        assert!(!mid.slots.contains_key("a"));
        assert!(!mid.slot_publish_seqs.contains_key("a"));
        assert!(mid.evicted_publish_floor >= 2);
        let (slow_snap, _, slow_aborted) =
            call_publish_amt_ok(&ctx, &idx.entries[0], "fake-or-a", "a", pre_a, 5.0);
        assert!(slow_aborted);
        assert!(matches!(slow_snap.state, ProviderState::Degraded { .. }));
        let after: BalanceCacheFile<serde_json::Value> =
            load_map_from_fs(&fs_handle, "openrouter-balance.json").ok_or("missing after")?;
        assert!(!after.slots.contains_key("a"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn pre_http_unreadable_balance_surfaces_active_401_not_slot_changed()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt as _;
        let now = 1_765_000_000_u64;
        let tmp = TempDir::new()?;
        let cache = tmp.path().join(".cache");
        let pace = cache.join("pace");
        fs::create_dir_all(&pace)?;
        let fp = hash_cred_generation("or", b"fake-or-prehttp");
        let bal_path = pace.join("openrouter-balance.json");
        save_cached_slot(
            &cache,
            "openrouter-balance.json",
            "default",
            amt_balance_slot(now - 5, 1, &fp, 50.0),
            now,
        );
        let unauth = ApiBackoffState {
            reason: BACKOFF_REASON_UNAUTHORIZED.to_owned(),
            written_at_unix: now,
            retry_after_unix: now + 300,
            cred_fingerprint: Some(fp.clone()),
        };
        save_slot_backoff(&cache, "openrouter-backoff.json", "default", unauth, now);
        let _ = with_cache_lock(&cache, |pd| {
            assert!(bump_slot_unauth_seq_locked(
                pd,
                ProviderId::OpenRouter,
                "default"
            ));
            Ok(())
        });
        let was_unreadable = fs::set_permissions(&bal_path, fs::Permissions::from_mode(0o000))
            .is_ok()
            && fs::read(&bal_path).is_err();
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let (cmd, clock, store) = (
            test_support::StubCurlRunner::new(),
            AtomicClock(std::sync::atomic::AtomicU64::new(now)),
            test_support::MockSecretStore::new(),
        );
        let idx = default_openrouter_index(now)?;
        let req = TierBSlotRequest {
            provider: ProviderId::OpenRouter,
            entry: &idx.entries[0],
            detected_path: None,
            cred_tag: "or",
        };
        let resolved = ResolvedSlotAuth {
            entry: idx.entries[0].clone(),
            secret: "fake-or-prehttp".to_owned(),
            slot_key: "default".to_owned(),
            versions: SlotVersions::default(),
            disk_config_dir: None,
        };
        let err_ctx = TierBErrorCtx {
            provider: ProviderId::OpenRouter,
            entry: &idx.entries[0],
            detected_path: None,
            balance_file: "openrouter-balance.json",
            backoff_file: "openrouter-backoff.json",
            slot_key: "default",
            cred_fp: &fp,
            slot_epoch: 0,
        };
        let ctx = crate::registry::ProviderProbeContext {
            fs: &fs_handle,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache),
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &idx,
        };
        if was_unreadable {
            assert!(matches!(
                check_resolved_slot_revision(&ctx, &req, &resolved, &err_ctx),
                PreHttpSlotCheck::ActiveUnauth(_, false)
            ));
        }
        let _ = fs::set_permissions(&bal_path, fs::Permissions::from_mode(0o600));
        Ok(())
    }

    #[test]
    fn concurrent_replay_completed_by_sibling_still_returns_auth_expired()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = TempDir::new()?;
        let cache = tmp.path().join(".cache");
        let pace = cache.join("pace");
        fs::create_dir_all(&pace)?;
        let fp = hash_cred_generation("or", b"fake-or-sib-replay");
        save_cached_slot(
            &cache,
            "openrouter-balance.json",
            "default",
            amt_balance_slot(now, 1, &fp, 25.0),
            now,
        );
        let deferred = ApiBackoffState {
            reason: BACKOFF_REASON_UNAUTHORIZED.to_owned(),
            written_at_unix: now,
            retry_after_unix: now + 300,
            cred_fingerprint: Some(fp.clone()),
        };
        record_incomplete_unauth_cleanup(
            Some(&cache),
            ProviderId::OpenRouter,
            "default",
            &deferred,
            0,
        );
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let (cmd, clock, store) = (
            test_support::StubCurlRunner::new(),
            AtomicClock(std::sync::atomic::AtomicU64::new(now + 10)),
            test_support::MockSecretStore::new(),
        );
        let idx = default_openrouter_index(now)?;
        let req = TierBSlotRequest {
            provider: ProviderId::OpenRouter,
            entry: &idx.entries[0],
            detected_path: None,
            cred_tag: "or",
        };
        let resolved = ResolvedSlotAuth {
            entry: idx.entries[0].clone(),
            secret: "fake-or-sib-replay".to_owned(),
            slot_key: "default".to_owned(),
            versions: SlotVersions::default(),
            disk_config_dir: None,
        };
        let err_ctx = TierBErrorCtx {
            provider: ProviderId::OpenRouter,
            entry: &idx.entries[0],
            detected_path: None,
            balance_file: "openrouter-balance.json",
            backoff_file: "openrouter-backoff.json",
            slot_key: "default",
            cred_fp: &fp,
            slot_epoch: 0,
        };
        let ctx = crate::registry::ProviderProbeContext {
            fs: &fs_handle,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: Some(&cache),
            allow_macos_keychain: false,
            force_live: false,
            secret_store: &store,
            auth_index: &idx,
        };
        let run = || {
            handle_deferred_unauth_before_probe(
                &ctx,
                &req,
                &resolved,
                &err_ctx,
                &deferred,
                build_amt_test_snap,
            )
        };
        let (snap_b, aborted_b) = run();
        assert!(!aborted_b);
        assert_eq!(
            snap_b.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::AuthExpired)
        );
        let (snap_a, aborted_a) = run();
        assert!(!aborted_a);
        assert_eq!(
            snap_a.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::AuthExpired)
        );
        let detail_a = snap_a
            .last_attempt
            .as_ref()
            .and_then(|a| a.detail.as_ref())
            .map_or("", NonEmptyLabel::as_str);
        assert!(!detail_a.contains("cleanup incomplete"));
        Ok(())
    }

    struct NoHomeCacheFs(RealFileSystem);

    impl FileSystem for NoHomeCacheFs {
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
        fn is_dir(&self, path: &str) -> bool {
            self.0.is_dir(path)
        }
        fn mtime_unix_secs(&self, path: &str) -> Result<u64, pace_core::FsError> {
            self.0.mtime_unix_secs(path)
        }
        fn read_to_string(&self, path: &str) -> Result<String, pace_core::FsError> {
            self.0.read_to_string(path)
        }
        fn read_head(&self, path: &str, max_bytes: usize) -> Result<String, pace_core::FsError> {
            self.0.read_head(path, max_bytes)
        }
        fn read_bytes_bounded(
            &self,
            path: &str,
            max_bytes: usize,
        ) -> Result<(Vec<u8>, bool), pace_core::FsError> {
            self.0.read_bytes_bounded(path, max_bytes)
        }
        fn read_tail(&self, path: &str, max_bytes: usize) -> Result<String, pace_core::FsError> {
            self.0.read_tail(path, max_bytes)
        }
        fn read_tail_filtered(
            &self,
            path: &str,
            max_scan_bytes: usize,
            needle: &str,
            max_out_bytes: usize,
        ) -> Result<Vec<String>, pace_core::FsError> {
            self.0
                .read_tail_filtered(path, max_scan_bytes, needle, max_out_bytes)
        }
        fn list_dir(&self, dir_path: &str) -> Result<Vec<String>, pace_core::FsError> {
            self.0.list_dir(dir_path)
        }
    }

    #[test]
    fn no_root_recovery_clears_in_process_rejection_so_validation_accepts_200()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = TempDir::new()?;
        let fs_handle = NoHomeCacheFs(RealFileSystem::with_home(
            tmp.path().to_string_lossy().as_ref(),
        ));
        let cmd = test_support::StubCurlRunner::new();
        let clock = AtomicClock(std::sync::atomic::AtomicU64::new(now));
        let store = test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-noroot-rec");
        let idx = default_openrouter_index(now)?;
        let req = TierBSlotRequest {
            provider: ProviderId::OpenRouter,
            entry: &idx.entries[0],
            detected_path: None,
            cred_tag: "or",
        };
        let ctx = crate::registry::ProviderProbeContext {
            fs: &fs_handle,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: None,
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &idx,
        };
        let (s1, _) = probe_tier_b_slot(
            &ctx,
            &req,
            |_, _| Err(TierBFetchError::Unauthorized(401)),
            |_, _| true,
            build_amt_test_snap,
        );
        assert_eq!(
            s1.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::AuthExpired)
        );
        let fp = hash_cred_generation("or", b"fake-or-noroot-rec");
        let recovered_at = now + 301;
        clock
            .0
            .store(recovered_at, std::sync::atomic::Ordering::SeqCst);
        let (s2, _) = probe_tier_b_slot(
            &ctx,
            &req,
            |_, _| Ok(serde_json::json!({"amt": 33.0})),
            |_, _| true,
            build_amt_test_snap,
        );
        assert!(matches!(s2.state, ProviderState::Active { .. }));
        assert_eq!(s2.credit_balances[0].remaining, Some(33.0));
        assert!(
            load_pending_unauth_readonly(
                None,
                ProviderId::OpenRouter,
                "default",
                Some(&fp),
                None,
                recovered_at,
            )
            .is_none()
        );
        assert!(matches!(
            validate_tier_b_slot_state(
                &fs_handle,
                &TierBSlotCheck {
                    provider: ProviderId::OpenRouter,
                    account_label: "default",
                    region: None,
                    expected_fp: Some(&fp),
                    balance_observed_at: None,
                    balance_publish_seq: None,
                    pre_unauth_seq: None,
                    fallback_obs_ts: recovered_at,
                    now_secs: recovered_at,
                },
            ),
            TierBSlotValidity::Valid
        ));
        Ok(())
    }
}
