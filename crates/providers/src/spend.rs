use crate::cache::{join_path, parse_rfc3339_unix};
use crate::fs_adapter::{
    NullCommandRunner, RealCommandRunner, RealFileSystem, SystemClock, open_lock_file_nofollow,
    open_regular_file_nofollow,
};
use pace_core::{
    Clock, CommandError, CommandRunner, ExactMicroDecimal, ExactMicroDelta, FileSystem, FsError,
    NonEmptyLabel, ProviderId, RECENT_RATE_WINDOW_SECS, SpendRollupEntry, SpendSnapshot,
    TokenCounts, UNATTRIBUTED_PROJECT, VirtualClock, build_spend_snapshot_with_coverage,
    days_since_epoch_to_ymd, lookup_model_pricing, tokens_per_min_over_recent_window,
    unix_secs_to_ymd, ymd_to_days_since_epoch,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

const LEDGER_CACHE_VERSION: u32 = 26;
const LEDGER_CACHE_MIGRATABLE_VERSION: u32 = 21;
const CURRENT_PARSER_REV: u32 = 1;
const LEDGER_CACHE_FILE: &str = "token-ledger-v2.json";
const LEDGER_LOCK_FILE: &str = "token-ledger.lock";
const MAX_LEDGER_CACHE_BYTES: u64 = 64 * 1024 * 1024;
const OPENCODE_STATS_TTL_SECS: u64 = 300;
const OPENCODE_FALLBACK_MAX_AGE_SECS: u64 = 900;
const OPENCODE_TIMEOUT_MS: u64 = 10_000;
const GROK_PICO_PER_TICK: u128 = 100;
const GROK_SUMMARY_MAX_BYTES: usize = 64 * 1024;
const COPILOT_WORKSPACE_MAX_BYTES: usize = 64 * 1024;
const COPILOT_OTEL_MAX_DEPTH: usize = 4;
const COPILOT_OTEL_MAX_FILES: usize = 256;
const SECS_PER_DAY: u64 = 86_400;

const fn is_in_recent_window(ts_unix_secs: u64, now_secs: u64) -> bool {
    ts_unix_secs <= now_secs && now_secs.saturating_sub(ts_unix_secs) <= RECENT_RATE_WINDOW_SECS
}

fn recent_tokens_from_agy_and_grok(
    agy_events: &[CachedAntigravityEvent],
    grok_project: &str,
    grok_events: &[CachedGrokEvent],
    now_secs: u64,
) -> u64 {
    let mut total = agy_events
        .iter()
        .filter(|ev| !ev.ts_inferred && is_in_recent_window(ev.ts_unix_secs, now_secs))
        .fold(0_u64, |acc, ev| acc.saturating_add(ev.tokens.total()));
    if grok_events
        .iter()
        .any(|ev| !ev.ts_inferred && is_in_recent_window(ev.ts_unix_secs, now_secs))
    {
        let reconciled =
            replay_grok_events_with_bucketer(grok_project, grok_events, |ts, ts_inferred| {
                if ts_inferred {
                    "0_older".to_owned()
                } else if ts > now_secs {
                    "2_future".to_owned()
                } else if is_in_recent_window(ts, now_secs) {
                    "1_recent".to_owned()
                } else {
                    "0_older".to_owned()
                }
            });
        for entry in reconciled {
            if entry.date == "1_recent" {
                total = total.saturating_add(entry.tokens.total());
            }
        }
    }
    total
}

fn recent_tokens_from_extra_events(events: &[CachedSpendEvent], now_secs: u64) -> u64 {
    events
        .iter()
        .filter(|ev| !ev.ts_inferred && is_in_recent_window(ev.ts_unix_secs, now_secs))
        .fold(0_u64, |acc, ev| acc.saturating_add(ev.tokens.total()))
}

fn recent_tokens_from_cached_file(cached: &CachedFileRollup, now_secs: u64) -> u64 {
    recent_tokens_from_agy_and_grok(
        &cached.agy_events,
        cached
            .grok_project
            .as_deref()
            .unwrap_or(UNATTRIBUTED_PROJECT),
        &cached.grok_events,
        now_secs,
    )
    .saturating_add(recent_tokens_from_extra_events(
        &cached.extra_events,
        now_secs,
    ))
}

#[derive(Clone)]
pub(crate) enum DateMapper {
    SystemLocal(jiff::tz::TimeZone),
    FixedOffset(i32),
}

impl DateMapper {
    fn system_local() -> Self {
        Self::SystemLocal(jiff::tz::TimeZone::system())
    }

    fn cache_zone_key(&self, now_secs: u64) -> String {
        match self {
            Self::SystemLocal(tz) => tz.iana_name().map_or_else(
                || {
                    format!(
                        "system-local:{}:{}",
                        self.offset_at(now_secs),
                        self.offset_at(now_secs.saturating_sub(180 * SECS_PER_DAY)),
                    )
                },
                ToOwned::to_owned,
            ),
            Self::FixedOffset(off) => format!("fixed:{off}"),
        }
    }

    fn offset_at(&self, unix_secs: u64) -> i32 {
        match self {
            Self::SystemLocal(tz) => i64::try_from(unix_secs)
                .ok()
                .and_then(|s| jiff::Timestamp::from_second(s).ok())
                .map_or(0, |ts| tz.to_offset(ts).seconds()),
            Self::FixedOffset(off) => *off,
        }
    }

    fn to_ymd(&self, unix_secs: u64) -> String {
        match self {
            Self::SystemLocal(tz) => i64::try_from(unix_secs)
                .ok()
                .and_then(|s| jiff::Timestamp::from_second(s).ok())
                .map_or_else(
                    || unix_secs_to_ymd(unix_secs, 0),
                    |ts| {
                        let d = tz.to_datetime(ts).date();
                        format!("{:04}-{:02}-{:02}", d.year(), d.month(), d.day())
                    },
                ),
            Self::FixedOffset(off) => unix_secs_to_ymd(unix_secs, *off),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ClaudeMessageRollup {
    #[serde(default)]
    message_id: Option<String>,
    date: String,
    #[serde(default)]
    ts_unix_secs: Option<u64>,
    #[serde(default)]
    ts_inferred: bool,
    model: String,
    project: String,
    tokens: TokenCounts,
    #[serde(default)]
    cache_write_1h_tokens: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedClaudeFile {
    mtime_nanos: u128,
    file_size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file_id: Option<(u64, u64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    head_hash: Option<String>,
    #[serde(default)]
    zone_key: String,
    #[serde(default)]
    parser_rev: u32,
    messages: Vec<ClaudeMessageRollup>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedAntigravityEvent {
    ts_unix_secs: u64,
    #[serde(default)]
    ts_inferred: bool,
    model: String,
    tokens: TokenCounts,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedGrokEvent {
    ts_unix_secs: u64,
    #[serde(default)]
    ts_inferred: bool,
    #[serde(default)]
    is_usage_update: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prompt_id: Option<String>,
    model_usage: Vec<(String, GrokModelUsage)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedCopilotEvent {
    ts_unix_secs: u64,
    #[serde(default)]
    ts_inferred: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    run_start_unix_secs: Option<u64>,
    #[serde(default)]
    is_shutdown_residual: bool,
    model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    span_id: Option<String>,
    tokens: TokenCounts,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CachedSpendEvent {
    pub(crate) ts_unix_secs: u64,
    #[serde(default)]
    pub(crate) ts_inferred: bool,
    pub(crate) provider: ProviderId,
    pub(crate) model: String,
    #[serde(default)]
    pub(crate) model_is_explicit: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) model_ts_unix_secs: Option<u64>,
    pub(crate) project: String,
    pub(crate) tokens: TokenCounts,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reported_cost_microusd: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reported_cost_exact: Option<ExactMicroDelta>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedFileRollup {
    mtime_nanos: u128,
    file_size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    file_id: Option<(u64, u64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    head_hash: Option<String>,
    #[serde(default)]
    aux_mtime_nanos: u128,
    #[serde(default)]
    aux_size_bytes: u64,
    #[serde(default)]
    zone_key: String,
    #[serde(default)]
    parser_rev: u32,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    has_session_meta: bool,
    #[serde(default)]
    fork_cutoff_nanos: Option<i128>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    codex_items: Vec<CodexTimelineItem>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    agy_events: Vec<CachedAntigravityEvent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    grok_project: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    grok_events: Vec<CachedGrokEvent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    copilot_project: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    copilot_events: Vec<CachedCopilotEvent>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    extra_events: Vec<CachedSpendEvent>,
    entries: Vec<SpendRollupEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedOpenCodeStats {
    captured_at_unix_secs: u64,
    #[serde(default)]
    zone_key: String,
    entries: Vec<SpendRollupEntry>,
}

#[derive(Debug, Default)]
struct LedgerUpdates {
    claude_put: BTreeMap<String, CachedClaudeFile>,
    claude_remove: HashSet<String>,
    files_put: BTreeMap<String, CachedFileRollup>,
    files_remove: HashSet<String>,
    codex_sids_put: BTreeMap<String, CachedCodexSid>,
    codex_sids_remove: HashSet<String>,
    opencode_put: Option<(String, CachedOpenCodeStats)>,
    opencode_remove: Option<String>,
    loaded_opencode_ts: BTreeMap<String, u64>,
    active_codex_sids: HashSet<String>,
}

pub(crate) fn is_read_failure(err: &FsError) -> bool {
    match err {
        FsError::NotFound(_) => false,
        FsError::ReadFailed { reason, .. } => reason != "not a regular file",
    }
}

pub(crate) fn deserialize_null_default_u64<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<u64>::deserialize(deserializer)?.unwrap_or(0))
}

pub(crate) fn is_real_dir_checked(fs: &dyn FileSystem, path: &str, partial: &mut bool) -> bool {
    match fs.check_real_dir(path) {
        Ok(is_dir) => is_dir,
        Err(err) => {
            if is_read_failure(&err) {
                *partial = true;
            }
            false
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedCodexSid {
    mtime_nanos: u128,
    file_size_bytes: u64,
    #[serde(default)]
    session_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TokenLedgerCacheFile {
    version: u32,
    zone_key: String,
    #[serde(default)]
    claude_files: BTreeMap<String, CachedClaudeFile>,
    #[serde(default)]
    files: BTreeMap<String, CachedFileRollup>,
    #[serde(default)]
    codex_sids: BTreeMap<String, CachedCodexSid>,
    #[serde(default)]
    opencode_caches: BTreeMap<String, CachedOpenCodeStats>,
}

impl TokenLedgerCacheFile {
    const fn empty(zone_key: String) -> Self {
        Self {
            version: LEDGER_CACHE_VERSION,
            zone_key,
            claude_files: BTreeMap::new(),
            files: BTreeMap::new(),
            codex_sids: BTreeMap::new(),
            opencode_caches: BTreeMap::new(),
        }
    }
}

fn cache_file_path(cache_root: &Path) -> PathBuf {
    cache_root.join("pace").join(LEDGER_CACHE_FILE)
}

fn normalize_no_trailing_sep(path: &Path) -> PathBuf {
    let norm: PathBuf = path.components().collect();
    if norm.as_os_str().is_empty() {
        path.to_path_buf()
    } else {
        norm
    }
}

use crate::fs_adapter::path_has_symlink_component;

fn is_real_dir_path(path: &Path) -> bool {
    let target = normalize_no_trailing_sep(path);
    fs::symlink_metadata(&target).is_ok_and(|m| m.file_type().is_dir())
}

fn ensure_real_dir(path: &Path, create_parents: bool) -> bool {
    let target = normalize_no_trailing_sep(path);
    match fs::symlink_metadata(&target) {
        Ok(meta) => meta.file_type().is_dir(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let res = if create_parents {
                fs::create_dir_all(&target)
            } else {
                fs::create_dir(&target)
            };
            res.is_ok() && is_real_dir_path(&target)
        }
        Err(_) => false,
    }
}

fn load_ledger_cache(cache_root: Option<&Path>, zone_key: &str) -> TokenLedgerCacheFile {
    let Some(root) = cache_root else {
        return TokenLedgerCacheFile::empty(zone_key.to_owned());
    };
    let norm_root = normalize_no_trailing_sep(root);
    if path_has_symlink_component(&norm_root)
        || !is_real_dir_path(&norm_root)
        || !is_real_dir_path(&norm_root.join("pace"))
    {
        return TokenLedgerCacheFile::empty(zone_key.to_owned());
    }
    let path = cache_file_path(&norm_root);
    let Ok(file) = open_regular_file_nofollow(&path) else {
        return TokenLedgerCacheFile::empty(zone_key.to_owned());
    };
    let mut bytes = Vec::new();
    if file
        .take(MAX_LEDGER_CACHE_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .is_err()
        || u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_LEDGER_CACHE_BYTES
    {
        return TokenLedgerCacheFile::empty(zone_key.to_owned());
    }
    match serde_json::from_slice::<TokenLedgerCacheFile>(&bytes) {
        Ok(mut parsed)
            if matches!(
                parsed.version,
                LEDGER_CACHE_MIGRATABLE_VERSION..=22 | 25 | LEDGER_CACHE_VERSION
            ) =>
        {
            // Migrate v21/v22/v25 ledgers cleanly (preserving pruned history while letting
            // `parser_rev` re-parse live files after parser fixes), while forcing v23/v24 ledgers
            // written before `ts_inferred` and the Cursor cache-only prefilter to rebuild from disk.
            parsed.version = LEDGER_CACHE_VERSION;
            // Backfill per-entry zone_key from legacy ledger-level zone_key so timezone changes
            // invalidate live files while preserving pruned history across time zones.
            let ledger_zone = parsed.zone_key.clone();
            for entry in parsed.claude_files.values_mut() {
                if entry.zone_key.is_empty() {
                    entry.zone_key.clone_from(&ledger_zone);
                }
            }
            for entry in parsed.files.values_mut() {
                if entry.zone_key.is_empty() {
                    entry.zone_key.clone_from(&ledger_zone);
                }
            }
            for entry in parsed.opencode_caches.values_mut() {
                if entry.zone_key.is_empty() {
                    entry.zone_key.clone_from(&ledger_zone);
                }
            }
            parsed
        }
        _ => TokenLedgerCacheFile::empty(zone_key.to_owned()),
    }
}

fn encode_bounded_ledger(ledger: &mut TokenLedgerCacheFile, max_bytes: usize) -> Option<Vec<u8>> {
    let mut encoded = serde_json::to_vec(ledger).ok()?;
    while encoded.len() > max_bytes {
        if !ledger.codex_sids.is_empty() {
            // Recomputable older-file SID metadata is always evicted before durable spend rollups.
            ledger.codex_sids.clear();
            encoded = serde_json::to_vec(ledger).ok()?;
            continue;
        }
        let mut entries: Vec<(bool, String, u128)> = ledger
            .claude_files
            .iter()
            .map(|(k, v)| (true, k.clone(), v.mtime_nanos))
            .chain(
                ledger
                    .files
                    .iter()
                    .map(|(k, v)| (false, k.clone(), v.mtime_nanos)),
            )
            .collect();
        if entries.is_empty() {
            if !ledger.opencode_caches.is_empty() {
                ledger.opencode_caches.clear();
                encoded = serde_json::to_vec(ledger).ok()?;
                continue;
            }
            return None;
        }
        entries.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.1.cmp(&b.1)));
        let total = entries.len();
        let excess = encoded.len().saturating_sub(max_bytes);
        let drop_count = (total.saturating_mul(excess) / encoded.len())
            .saturating_add(total / 10)
            .clamp(1, total);
        for (is_claude, key, _) in entries.into_iter().take(drop_count) {
            if is_claude {
                ledger.claude_files.remove(&key);
            } else {
                ledger.files.remove(&key);
            }
        }
        encoded = serde_json::to_vec(ledger).ok()?;
    }
    Some(encoded)
}

fn merge_ledger_updates(
    latest: &mut TokenLedgerCacheFile,
    updates: LedgerUpdates,
    zone_key: &str,
    now_secs: u64,
    max_retention_cutoff: u64,
) {
    for k in updates.claude_remove {
        latest.claude_files.remove(&k);
    }
    for (k, v) in updates.claude_put {
        let replace = latest.claude_files.get(&k).is_none_or(|cur| {
            v.mtime_nanos >= cur.mtime_nanos
                || (v.mtime_nanos == cur.mtime_nanos && cur.zone_key != v.zone_key)
        });
        if replace {
            latest.claude_files.insert(k, v);
        }
    }
    for k in updates.files_remove {
        latest.files.remove(&k);
    }
    for (k, v) in updates.files_put {
        let replace = latest.files.get(&k).is_none_or(|cur| {
            v.mtime_nanos >= cur.mtime_nanos
                || (v.mtime_nanos == cur.mtime_nanos && cur.zone_key != v.zone_key)
        });
        if replace {
            latest.files.insert(k, v);
        }
    }
    for k in updates.codex_sids_remove {
        latest.codex_sids.remove(&k);
    }
    for (k, v) in updates.codex_sids_put {
        let replace = latest
            .codex_sids
            .get(&k)
            .is_none_or(|cur| v.mtime_nanos >= cur.mtime_nanos);
        if replace {
            latest.codex_sids.insert(k, v);
        }
    }
    let loaded_opencode_ts = updates.loaded_opencode_ts;
    let is_concurrent_newer = |k: &str, cur_ts: u64| -> bool {
        let initial_ts = loaded_opencode_ts.get(k).copied();
        cur_ts > now_secs && initial_ts.is_none_or(|t| cur_ts > t)
    };
    if let Some(rm_key) = updates.opencode_remove {
        let should_remove = latest.opencode_caches.get(&rm_key).is_some_and(|cur| {
            let initial_ts = loaded_opencode_ts.get(&rm_key).copied();
            let written_concurrently = cur.captured_at_unix_secs >= now_secs
                && initial_ts.is_none_or(|t| cur.captured_at_unix_secs > t);
            !written_concurrently
        });
        if should_remove {
            latest.opencode_caches.remove(&rm_key);
        }
    }
    if let Some((oc_key, oc_val)) = updates.opencode_put {
        let replace = latest.opencode_caches.get(&oc_key).is_none_or(|cur| {
            let is_rolled_back_future = cur.captured_at_unix_secs > now_secs
                && !is_concurrent_newer(&oc_key, cur.captured_at_unix_secs);
            is_rolled_back_future || oc_val.captured_at_unix_secs >= cur.captured_at_unix_secs
        });
        if replace {
            latest.opencode_caches.insert(oc_key, oc_val);
        }
    }

    latest.claude_files.retain(|_, v| {
        u64::try_from(v.mtime_nanos / 1_000_000_000).unwrap_or(0) >= max_retention_cutoff
    });
    let mut protected_codex_sids = updates.active_codex_sids;
    for v in latest.files.values() {
        let mtime_secs = u64::try_from(v.mtime_nanos / 1_000_000_000).unwrap_or(0);
        if mtime_secs >= max_retention_cutoff
            && let Some(sid) = v.session_id.as_deref()
        {
            protected_codex_sids.insert(sid.to_owned());
        }
    }
    for v in latest.codex_sids.values() {
        let mtime_secs = u64::try_from(v.mtime_nanos / 1_000_000_000).unwrap_or(0);
        if mtime_secs >= max_retention_cutoff
            && let Some(sid) = v.session_id.as_deref()
        {
            protected_codex_sids.insert(sid.to_owned());
        }
    }
    latest.files.retain(|_, v| {
        let mtime_secs = u64::try_from(v.mtime_nanos / 1_000_000_000).unwrap_or(0);
        mtime_secs >= max_retention_cutoff
            || v.session_id
                .as_deref()
                .is_some_and(|sid| protected_codex_sids.contains(sid))
    });
    latest.opencode_caches.retain(|k, v| {
        is_concurrent_newer(k, v.captured_at_unix_secs)
            || now_secs
                .checked_sub(v.captured_at_unix_secs)
                .is_some_and(|age| age <= OPENCODE_FALLBACK_MAX_AGE_SECS)
    });
    latest.version = LEDGER_CACHE_VERSION;
    zone_key.clone_into(&mut latest.zone_key);
}

fn save_ledger_cache_merged(
    cache_root: Option<&Path>,
    zone_key: &str,
    now_secs: u64,
    max_retention_cutoff: u64,
    updates: LedgerUpdates,
) {
    let Some(root) = cache_root else {
        return;
    };
    let norm_root = normalize_no_trailing_sep(root);
    if path_has_symlink_component(&norm_root) || !ensure_real_dir(&norm_root, true) {
        return;
    }
    let dir = norm_root.join("pace");
    if !ensure_real_dir(&dir, false) || path_has_symlink_component(&dir) {
        return;
    }
    let target = dir.join(LEDGER_CACHE_FILE);
    if fs::symlink_metadata(&target).is_ok_and(|m| !m.file_type().is_file()) {
        return;
    }
    // Serialize cross-process read-merge-write cycles with an exclusive file lock so overlapping
    // CLI and desktop scans never overwrite each other's newly harvested durable entries.
    let lock_path = dir.join(LEDGER_LOCK_FILE);
    let Ok(lock_file) = open_lock_file_nofollow(&lock_path) else {
        return;
    };
    if lock_file.lock().is_err() {
        return;
    }

    let mut latest = load_ledger_cache(Some(&norm_root), zone_key);
    merge_ledger_updates(
        &mut latest,
        updates,
        zone_key,
        now_secs,
        max_retention_cutoff,
    );

    let max_bytes = usize::try_from(MAX_LEDGER_CACHE_BYTES).unwrap_or(usize::MAX);
    let Some(encoded) = encode_bounded_ledger(&mut latest, max_bytes) else {
        if !path_has_symlink_component(&dir)
            && is_real_dir_path(&dir)
            && fs::symlink_metadata(&target).is_ok_and(|m| m.file_type().is_file())
        {
            let _ = fs::remove_file(&target);
        }
        drop(lock_file);
        return;
    };
    let Ok(mut tmp) = NamedTempFile::new_in(&dir) else {
        drop(lock_file);
        return;
    };
    if tmp.write_all(&encoded).is_err() || tmp.flush().is_err() {
        drop(lock_file);
        return;
    }
    if path_has_symlink_component(&dir)
        || !is_real_dir_path(&dir)
        || fs::symlink_metadata(&target).is_ok_and(|m| !m.file_type().is_file())
    {
        drop(lock_file);
        return;
    }
    let _ = tmp.persist(&target);
    drop(lock_file);
}

fn safe_label(raw: &str, fallback: &str) -> NonEmptyLabel {
    NonEmptyLabel::new(raw)
        .or_else(|_| NonEmptyLabel::new(fallback))
        .unwrap_or_else(|_| NonEmptyLabel::fallback())
}

pub(crate) fn path_basename(raw: &str) -> Option<String> {
    raw.rsplit(['/', '\\'])
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn is_jsonl_name(name: &str) -> bool {
    Path::new(name)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"))
}

fn path_under_dir(path: &str, dir: &str) -> bool {
    let norm_path = normalize_no_trailing_sep(Path::new(path));
    let norm_dir = normalize_no_trailing_sep(Path::new(dir));
    norm_path.starts_with(&norm_dir)
}

fn is_missing_on_disk(fs: &dyn FileSystem, path: &str) -> bool {
    matches!(fs.file_mtime_nanos(path), Err(FsError::NotFound(_)))
}

type RollupKey = (String, String, String, bool, bool);
type RollupVal = (TokenCounts, u64, ExactMicroDelta);

#[derive(Default)]
struct RollupBag {
    // Keyed by `(date, model, project, has_reported_cost, estimated_date)` so records with
    // reported cost or estimated dates never mask exact/catalog records for sibling entries.
    map: BTreeMap<RollupKey, RollupVal>,
}

impl RollupBag {
    fn add(
        &mut self,
        date: String,
        model: String,
        project: String,
        tokens: TokenCounts,
        cache_write_1h: u64,
        reported_cost: Option<ExactMicroDelta>,
    ) {
        self.add_with_estimated(
            date,
            model,
            project,
            tokens,
            cache_write_1h,
            reported_cost,
            false,
        );
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "internal rollup accumulator key/value fields"
    )]
    fn add_with_estimated(
        &mut self,
        date: String,
        model: String,
        project: String,
        tokens: TokenCounts,
        cache_write_1h: u64,
        reported_cost: Option<ExactMicroDelta>,
        estimated_date: bool,
    ) {
        if tokens.is_empty() && reported_cost.as_ref().is_none_or(ExactMicroDelta::is_zero) {
            return;
        }
        let has_reported = reported_cost.is_some();
        let entry = self
            .map
            .entry((date, model, project, has_reported, estimated_date))
            .or_default();
        entry.0 = entry.0.saturating_add(tokens);
        entry.1 = entry.1.saturating_add(cache_write_1h);
        if let Some(cost) = reported_cost {
            entry.2.add_assign(&cost);
        }
    }

    fn into_entries(self, provider: ProviderId) -> Vec<SpendRollupEntry> {
        self.map
            .into_iter()
            .map(
                |((date, model, project, has_reported, estimated_date), (tokens, cw1h, cost))| {
                    let (reported_cost_microusd, reported_cost_exact) = if has_reported {
                        let micro = cost.to_microusd();
                        let exact = (!cost.is_whole_microusd()).then_some(cost);
                        (Some(micro), exact)
                    } else {
                        (None, None)
                    };
                    SpendRollupEntry {
                        date,
                        provider,
                        model: safe_label(&model, "unknown"),
                        project: safe_label(&project, "workspace"),
                        tokens,
                        cache_write_1h_tokens: cw1h,
                        reported_cost_microusd,
                        reported_cost_exact,
                        estimated_date,
                    }
                },
            )
            .collect()
    }
}

const MAX_PLAUSIBLE_UNIX_SECS: u64 = 4_102_444_800;

pub(crate) fn parse_nonneg_cost_raw(raw: &str) -> Option<ExactMicroDecimal> {
    let trimmed = raw.trim();
    if let Some(pos) = ExactMicroDecimal::parse_positive_json_number(trimmed) {
        return Some(pos);
    }
    // Accept explicit finite JSON zero literals including `-0` / `-0.0`, while rejecting
    // genuinely negative costs, leading zeroes (`00`), trailing dots (`0.`), or non-numbers.
    let unsigned = trimmed.strip_prefix('-').unwrap_or(trimmed);
    let (mantissa, exp) = match unsigned.split_once(['e', 'E']) {
        Some((m, e)) => (m, e),
        None => (unsigned, "0"),
    };
    let exp_digits = exp.strip_prefix(['+', '-']).unwrap_or(exp);
    if exp_digits.is_empty() || !exp_digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let (int_part, frac_part) = match mantissa.split_once('.') {
        Some((i, f)) => {
            if f.is_empty() {
                return None;
            }
            (i, f)
        }
        None => (mantissa, ""),
    };
    (int_part == "0" && frac_part.bytes().all(|b| b == b'0')).then(ExactMicroDecimal::default)
}

pub(crate) fn optional_cost_fields(
    cost: Option<ExactMicroDecimal>,
) -> (Option<u64>, Option<ExactMicroDelta>) {
    cost.map_or((None, None), |dec| {
        let delta = ExactMicroDelta::from_decimal(dec);
        let micro = delta.to_microusd();
        let exact = (!delta.is_whole_microusd()).then_some(delta);
        (Some(micro), exact)
    })
}

pub(crate) fn parse_json_timestamp_unix(val: &serde_json::Value) -> Option<u64> {
    match val {
        serde_json::Value::Number(n) => {
            if let Some(u) = n.as_u64() {
                return (u <= MAX_PLAUSIBLE_UNIX_SECS).then_some(u);
            }
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "2026-12-29: finite non-negative Unix timestamp bounded to 0..=4102444800"
            )]
            n.as_f64()
                .filter(|f| f.is_finite() && *f >= 0.0 && *f <= 4_102_444_800.0)
                .map(|f| f as u64)
        }
        serde_json::Value::String(s) => {
            parse_rfc3339_unix(s.trim()).filter(|&u| u <= MAX_PLAUSIBLE_UNIX_SECS)
        }
        _ => None,
    }
}

pub(crate) fn replay_extra_events(
    dates: &DateMapper,
    events: &[CachedSpendEvent],
) -> Vec<SpendRollupEntry> {
    let mut bags: BTreeMap<ProviderId, RollupBag> = BTreeMap::new();
    for ev in events {
        let cost = ev.reported_cost_exact.clone().or_else(|| {
            ev.reported_cost_microusd
                .map(ExactMicroDelta::from_microusd)
        });
        bags.entry(ev.provider).or_default().add_with_estimated(
            dates.to_ymd(ev.ts_unix_secs),
            ev.model.clone(),
            ev.project.clone(),
            ev.tokens,
            0,
            cost,
            ev.ts_inferred,
        );
    }
    bags.into_iter()
        .flat_map(|(provider, bag)| bag.into_entries(provider))
        .collect()
}

pub(crate) fn push_candidate_with_aux_fingerprint(
    fs: &dyn FileSystem,
    path: String,
    aux_fingerprint: (u128, u64),
    cutoff_secs: u64,
    out: &mut Vec<CandidateFile>,
    partial: &mut bool,
) {
    let mtime_nanos = match fs.file_mtime_nanos(&path) {
        Ok(m) => m,
        Err(err) => {
            if is_read_failure(&err) {
                *partial = true;
            }
            return;
        }
    };
    let mtime_secs = u64::try_from(mtime_nanos / 1_000_000_000).unwrap_or(u64::MAX);
    if mtime_secs < cutoff_secs {
        return;
    }
    let size = match fs.file_size_bytes(&path) {
        Ok(s) => s,
        Err(err) => {
            if is_read_failure(&err) {
                *partial = true;
            }
            return;
        }
    };
    let file_id = fs.file_identity(&path);
    out.push(CandidateFile {
        path,
        file_id,
        mtime_secs,
        mtime_nanos,
        file_size_bytes: size,
        aux_mtime_nanos: aux_fingerprint.0,
        aux_size_bytes: aux_fingerprint.1,
    });
}

pub(crate) struct CandidateFile {
    path: String,
    pub(crate) file_id: Option<(u64, u64)>,
    pub(crate) mtime_secs: u64,
    mtime_nanos: u128,
    file_size_bytes: u64,
    aux_mtime_nanos: u128,
    aux_size_bytes: u64,
}

/// Deduplicates hardlinked regular files by `(dev, ino)`, deterministically keeping the
/// lexicographically smallest path while preserving surviving order and entries without `file_id`.
fn dedup_hardlinked_candidates(candidates: Vec<CandidateFile>) -> Vec<CandidateFile> {
    let mut best_path_by_id: HashMap<(u64, u64), String> = HashMap::new();
    for file in &candidates {
        if let Some(fid) = file.file_id {
            best_path_by_id
                .entry(fid)
                .and_modify(|cur| {
                    if file.path < *cur {
                        cur.clone_from(&file.path);
                    }
                })
                .or_insert_with(|| file.path.clone());
        }
    }
    let mut emitted_ids: HashSet<(u64, u64)> = HashSet::new();
    candidates
        .into_iter()
        .filter(|file| {
            file.file_id.is_none_or(|fid| {
                best_path_by_id.get(&fid).is_some_and(|p| *p == file.path)
                    && emitted_ids.insert(fid)
            })
        })
        .collect()
}

pub(crate) fn push_candidate_if_recent(
    fs: &dyn FileSystem,
    path: String,
    aux_path: Option<&str>,
    cutoff_secs: u64,
    out: &mut Vec<CandidateFile>,
    partial: &mut bool,
) {
    let mtime_nanos = match fs.file_mtime_nanos(&path) {
        Ok(m) => m,
        Err(err) => {
            if is_read_failure(&err) {
                *partial = true;
            }
            return;
        }
    };
    let mtime_secs = u64::try_from(mtime_nanos / 1_000_000_000).unwrap_or(u64::MAX);
    if mtime_secs < cutoff_secs {
        return;
    }
    let size = match fs.file_size_bytes(&path) {
        Ok(s) => s,
        Err(err) => {
            if is_read_failure(&err) {
                *partial = true;
            }
            return;
        }
    };
    let (aux_mtime_nanos, aux_size) = aux_path.map_or((0, 0), |ap| {
        (
            fs.file_mtime_nanos(ap).unwrap_or(0),
            fs.file_size_bytes(ap).unwrap_or(0),
        )
    });
    let file_id = fs.file_identity(&path);
    out.push(CandidateFile {
        path,
        file_id,
        mtime_secs,
        mtime_nanos,
        file_size_bytes: size,
        aux_mtime_nanos,
        aux_size_bytes: aux_size,
    });
}

pub(crate) struct ParsedCachedFile {
    entries: Vec<SpendRollupEntry>,
    cacheable: bool,
    partial: bool,
    agy_events: Vec<CachedAntigravityEvent>,
    grok_project: Option<String>,
    grok_events: Vec<CachedGrokEvent>,
    copilot_project: Option<String>,
    copilot_events: Vec<CachedCopilotEvent>,
    extra_events: Vec<CachedSpendEvent>,
}

impl ParsedCachedFile {
    pub(crate) const fn from_extra_events(
        entries: Vec<SpendRollupEntry>,
        extra_events: Vec<CachedSpendEvent>,
        cacheable: bool,
        partial: bool,
    ) -> Self {
        Self {
            entries,
            cacheable,
            partial,
            agy_events: Vec::new(),
            grok_project: None,
            grok_events: Vec::new(),
            copilot_project: None,
            copilot_events: Vec::new(),
            extra_events,
        }
    }
}

const LEDGER_HEAD_HASH_BYTES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum LedgerFileScope {
    Claude,
    Codex,
    Antigravity,
    Grok,
    CopilotSession,
    CopilotOtel,
    Kimi,
    Aider,
    Cursor,
}

impl LedgerFileScope {
    const fn for_tier_a(id: ProviderId) -> Option<Self> {
        match id {
            ProviderId::Kimi => Some(Self::Kimi),
            ProviderId::Aider => Some(Self::Aider),
            ProviderId::Cursor => Some(Self::Cursor),
            _ => None,
        }
    }
}

struct LiveFileIdentity {
    head_hash: String,
    mtime_nanos: u128,
    file_size_bytes: u64,
}

fn compute_file_head_hash(fs: &dyn FileSystem, path: &str) -> Option<String> {
    let (bytes, _) = fs
        .read_regular_bytes_bounded(path, LEDGER_HEAD_HASH_BYTES)
        .ok()?;
    let line = bytes
        .split(|&b| b == b'\n')
        .map(|l| l.strip_suffix(b"\r").unwrap_or(l))
        .find(|l| !l.is_empty())?;
    let mut hasher = Sha256::new();
    hasher.update(b"pace-spend-head-v1\0");
    hasher.update(line);
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(32);
    for byte in &digest[..16] {
        let _ = write!(hex, "{byte:02x}");
    }
    Some(hex)
}

fn resolve_live_head_hash(
    fs: &dyn FileSystem,
    file: &CandidateFile,
    cached_head_hash: Option<&str>,
) -> Option<String> {
    file.file_id?;
    if let Some(existing) = cached_head_hash {
        return Some(existing.to_owned());
    }
    compute_file_head_hash(fs, &file.path)
}

fn backfill_file_rollup(
    cached: &CachedFileRollup,
    file: &CandidateFile,
    head_hash: Option<&str>,
    updates: &mut LedgerUpdates,
) {
    if file.file_id.is_some()
        && (cached.file_id != file.file_id
            || (head_hash.is_some() && cached.head_hash.as_deref() != head_hash))
    {
        let mut backfilled = cached.clone();
        backfilled.file_id = file.file_id;
        if let Some(h) = head_hash {
            backfilled.head_hash = Some(h.to_owned());
        }
        updates.files_put.insert(file.path.clone(), backfilled);
    }
}

fn infer_file_scope_under_home(
    fs: &dyn FileSystem,
    home: &str,
    path: &str,
) -> Option<LedgerFileScope> {
    let mappings: &[(&[&str], LedgerFileScope)] = &[
        (&[".codex"], LedgerFileScope::Codex),
        (&[".codex", "sessions"], LedgerFileScope::Codex),
        (&[".codex", "archived_sessions"], LedgerFileScope::Codex),
        (&[".gemini"], LedgerFileScope::Antigravity),
        (
            &[".gemini", "antigravity-cli", "brain"],
            LedgerFileScope::Antigravity,
        ),
        (&[".grok"], LedgerFileScope::Grok),
        (&[".grok", "sessions"], LedgerFileScope::Grok),
        (
            &[".copilot", "session-state"],
            LedgerFileScope::CopilotSession,
        ),
        (&[".copilot", "otel"], LedgerFileScope::CopilotOtel),
        (&[".kimi"], LedgerFileScope::Kimi),
        (&[".kimi", "sessions"], LedgerFileScope::Kimi),
        (&[".kimi-code"], LedgerFileScope::Kimi),
        (&[".kimi-code", "sessions"], LedgerFileScope::Kimi),
        (&[".aider"], LedgerFileScope::Aider),
        (&[".config", "aider"], LedgerFileScope::Aider),
        (&[".cache", "pace"], LedgerFileScope::Cursor),
        (&[".cursor-usage-tracker"], LedgerFileScope::Cursor),
    ];
    for &(segs, scope) in mappings {
        let roots = provider_retention_roots(fs, home, &[segs]);
        if path_under_any_root(path, &roots) {
            return Some(scope);
        }
    }
    None
}

#[derive(Default)]
struct SeenLedgerKeys {
    claude: HashSet<String>,
    files: HashSet<String>,
    codex_sids: HashSet<String>,
    live_identities: HashMap<(LedgerFileScope, (u64, u64)), Vec<LiveFileIdentity>>,
}

impl SeenLedgerKeys {
    fn record_live_identity(
        &mut self,
        scope: LedgerFileScope,
        file: &CandidateFile,
        head_hash: Option<&str>,
    ) {
        if let (Some(fid), Some(hash)) = (file.file_id, head_hash) {
            self.live_identities
                .entry((scope, fid))
                .or_default()
                .push(LiveFileIdentity {
                    head_hash: hash.to_owned(),
                    mtime_nanos: file.mtime_nanos,
                    file_size_bytes: file.file_size_bytes,
                });
        }
    }

    fn matches_live_alias(
        &self,
        scope: LedgerFileScope,
        file_id: Option<(u64, u64)>,
        head_hash: Option<&str>,
        mtime_nanos: u128,
        file_size_bytes: u64,
    ) -> bool {
        let (Some(fid), Some(hash)) = (file_id, head_hash) else {
            return false;
        };
        self.live_identities
            .get(&(scope, fid))
            .is_some_and(|entries| {
                entries.iter().any(|live| {
                    live.head_hash == hash
                        && live.mtime_nanos >= mtime_nanos
                        && live.file_size_bytes >= file_size_bytes
                })
            })
    }

    fn is_live_file_alias(
        &self,
        scope: LedgerFileScope,
        path: &str,
        cached: &CachedFileRollup,
    ) -> bool {
        self.files.contains(path)
            || self.matches_live_alias(
                scope,
                cached.file_id,
                cached.head_hash.as_deref(),
                cached.mtime_nanos,
                cached.file_size_bytes,
            )
    }

    fn is_live_claude_alias(&self, path: &str, cached: &CachedClaudeFile) -> bool {
        self.claude.contains(path)
            || self.matches_live_alias(
                LedgerFileScope::Claude,
                cached.file_id,
                cached.head_hash.as_deref(),
                cached.mtime_nanos,
                cached.file_size_bytes,
            )
    }
}

fn backfill_claude_file(
    cached: &CachedClaudeFile,
    file: &CandidateFile,
    head_hash: Option<&str>,
    updates: &mut LedgerUpdates,
) {
    if file.file_id.is_some()
        && (cached.file_id != file.file_id
            || (head_hash.is_some() && cached.head_hash.as_deref() != head_hash))
    {
        let mut backfilled = cached.clone();
        backfilled.file_id = file.file_id;
        if let Some(h) = head_hash {
            backfilled.head_hash = Some(h.to_owned());
        }
        updates.claude_put.insert(file.path.clone(), backfilled);
    }
}

const fn scope_expected_provider(scope: LedgerFileScope) -> ProviderId {
    match scope {
        LedgerFileScope::Antigravity => ProviderId::GoogleUltra,
        LedgerFileScope::Grok => ProviderId::GrokUltra,
        LedgerFileScope::Codex => ProviderId::ChatGptPlus,
        LedgerFileScope::CopilotSession | LedgerFileScope::CopilotOtel => ProviderId::GitHubCopilot,
        LedgerFileScope::Kimi => ProviderId::Kimi,
        LedgerFileScope::Aider => ProviderId::Aider,
        LedgerFileScope::Cursor => ProviderId::Cursor,
        LedgerFileScope::Claude => ProviderId::ClaudePro,
    }
}

fn cached_rollup_owned_by_scope(scope: LedgerFileScope, cached: &CachedFileRollup) -> bool {
    let expected = scope_expected_provider(scope);
    match scope {
        LedgerFileScope::Antigravity => {
            !cached.agy_events.is_empty()
                || (cached.grok_events.is_empty()
                    && cached.copilot_events.is_empty()
                    && cached.extra_events.is_empty()
                    && cached.codex_items.is_empty()
                    && cached.entries.iter().any(|e| e.provider == expected))
        }
        LedgerFileScope::Grok => {
            !cached.grok_events.is_empty()
                || (cached.agy_events.is_empty()
                    && cached.copilot_events.is_empty()
                    && cached.extra_events.is_empty()
                    && cached.codex_items.is_empty()
                    && cached.entries.iter().any(|e| e.provider == expected))
        }
        LedgerFileScope::Codex => {
            cached.agy_events.is_empty()
                && cached.grok_events.is_empty()
                && cached.copilot_events.is_empty()
                && cached.extra_events.is_empty()
                && (!cached.codex_items.is_empty()
                    || cached.session_id.is_some()
                    || cached.has_session_meta
                    || cached.entries.iter().all(|e| e.provider == expected))
        }
        _ => true,
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "pruned rollup replay filters by scope, root, retention cutoff, and timezone"
)]
fn replay_pruned_cached_files(
    fs: &dyn FileSystem,
    scope: LedgerFileScope,
    pruned_roots: &[String],
    zone_key: &str,
    now_secs: u64,
    max_retention_cutoff: u64,
    dates: &DateMapper,
    cache: &TokenLedgerCacheFile,
    seen: &SeenLedgerKeys,
    recent_tokens: &mut u64,
    all: &mut Vec<SpendRollupEntry>,
) {
    let expected = scope_expected_provider(scope);
    for (path, cached) in &cache.files {
        if seen.is_live_file_alias(scope, path, cached)
            || !path_under_any_root(path, pruned_roots)
            || !cached_rollup_owned_by_scope(scope, cached)
        {
            continue;
        }
        let mtime_secs = u64::try_from(cached.mtime_nanos / 1_000_000_000).unwrap_or(0);
        if mtime_secs < max_retention_cutoff || !is_missing_on_disk(fs, path) {
            continue;
        }
        *recent_tokens =
            recent_tokens.saturating_add(recent_tokens_from_cached_file(cached, now_secs));
        let replayed = if cached.zone_key == zone_key {
            cached.entries.clone()
        } else {
            replay_cached_rollup_for_zone(dates, cached)
        };
        all.extend(replayed.into_iter().filter(|e| e.provider == expected));
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "incremental file scanner includes zone, timezone reprojection, and coverage tracking"
)]
fn scan_cached_files<F>(
    fs: &dyn FileSystem,
    scope: LedgerFileScope,
    pruned_roots: &[String],
    zone_key: &str,
    now_secs: u64,
    max_retention_cutoff: u64,
    candidates: Vec<CandidateFile>,
    dates: &DateMapper,
    cache: &TokenLedgerCacheFile,
    updates: &mut LedgerUpdates,
    seen: &mut SeenLedgerKeys,
    force: bool,
    partial: &mut bool,
    recent_tokens: &mut u64,
    parse: F,
) -> Vec<SpendRollupEntry>
where
    F: Fn(&str) -> Result<ParsedCachedFile, FsError>,
{
    let mut all = Vec::new();
    for file in candidates {
        seen.files.insert(file.path.clone());
        if !force
            && let Some(cached) = cache.files.get(&file.path)
            && cached.parser_rev == CURRENT_PARSER_REV
            && cached.zone_key == zone_key
            && cached.mtime_nanos == file.mtime_nanos
            && cached.file_size_bytes == file.file_size_bytes
            && cached.aux_mtime_nanos == file.aux_mtime_nanos
            && cached.aux_size_bytes == file.aux_size_bytes
        {
            let head_hash = resolve_live_head_hash(fs, &file, cached.head_hash.as_deref());
            backfill_file_rollup(cached, &file, head_hash.as_deref(), updates);
            seen.record_live_identity(scope, &file, head_hash.as_deref());
            all.extend(cached.entries.iter().cloned());
            *recent_tokens =
                recent_tokens.saturating_add(recent_tokens_from_cached_file(cached, now_secs));
            continue;
        }
        // Only persist parsed entries on Ok + cacheable so transient read errors (including
        // auxiliary metadata like Grok summary.json) are never cached permanently.
        let parsed = match parse(&file.path) {
            Ok(p) => p,
            Err(err) => {
                if is_read_failure(&err) {
                    *partial = true;
                }
                continue;
            }
        };
        let head_hash = file
            .file_id
            .and_then(|_| compute_file_head_hash(fs, &file.path));
        seen.record_live_identity(scope, &file, head_hash.as_deref());
        all.extend(parsed.entries.iter().cloned());
        *recent_tokens = recent_tokens
            .saturating_add(recent_tokens_from_agy_and_grok(
                &parsed.agy_events,
                parsed
                    .grok_project
                    .as_deref()
                    .unwrap_or(UNATTRIBUTED_PROJECT),
                &parsed.grok_events,
                now_secs,
            ))
            .saturating_add(recent_tokens_from_extra_events(
                &parsed.extra_events,
                now_secs,
            ));
        *partial |= parsed.partial;
        if parsed.cacheable {
            updates.files_put.insert(
                file.path,
                CachedFileRollup {
                    mtime_nanos: file.mtime_nanos,
                    file_size_bytes: file.file_size_bytes,
                    file_id: file.file_id,
                    head_hash,
                    aux_mtime_nanos: file.aux_mtime_nanos,
                    aux_size_bytes: file.aux_size_bytes,
                    zone_key: zone_key.to_owned(),
                    parser_rev: CURRENT_PARSER_REV,
                    session_id: None,
                    has_session_meta: false,
                    fork_cutoff_nanos: None,
                    codex_items: Vec::new(),
                    agy_events: parsed.agy_events,
                    grok_project: parsed.grok_project,
                    grok_events: parsed.grok_events,
                    copilot_project: parsed.copilot_project,
                    copilot_events: parsed.copilot_events,
                    extra_events: parsed.extra_events,
                    entries: parsed.entries,
                },
            );
        } else {
            updates.files_remove.insert(file.path);
        }
    }
    // Preserve cached history for upstream session logs pruned from disk within retention,
    // re-projecting stored timestamped events when the active timezone changes.
    replay_pruned_cached_files(
        fs,
        scope,
        pruned_roots,
        zone_key,
        now_secs,
        max_retention_cutoff,
        dates,
        cache,
        seen,
        recent_tokens,
        &mut all,
    );
    all
}

fn replay_cached_rollup_for_zone(
    dates: &DateMapper,
    cached: &CachedFileRollup,
) -> Vec<SpendRollupEntry> {
    if !cached.agy_events.is_empty() {
        return replay_antigravity_events(dates, &cached.agy_events);
    }
    if !cached.grok_events.is_empty() {
        let project = cached
            .grok_project
            .as_deref()
            .unwrap_or(UNATTRIBUTED_PROJECT);
        return replay_grok_events(dates, project, &cached.grok_events);
    }
    if !cached.copilot_events.is_empty() {
        let project = cached
            .copilot_project
            .as_deref()
            .unwrap_or(UNATTRIBUTED_PROJECT);
        return replay_copilot_events(dates, project, &cached.copilot_events);
    }
    if !cached.extra_events.is_empty() {
        return replay_extra_events(dates, &cached.extra_events);
    }
    cached.entries.clone()
}

// --- 1. Claude Code (`~/.claude/projects/*/*.jsonl` + `*/subagents/*.jsonl`) ---

#[derive(Debug, Deserialize)]
struct ClaudeLine {
    #[serde(default)]
    timestamp: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    message: Option<ClaudeMessage>,
}

#[derive(Debug, Deserialize)]
struct ClaudeMessage {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    usage: Option<ClaudeUsage>,
}

#[derive(Debug, Default, Deserialize)]
struct ClaudeCacheCreation {
    #[serde(default, deserialize_with = "deserialize_null_default_u64")]
    ephemeral_1h_input_tokens: u64,
}

#[derive(Debug, Deserialize)]
struct ClaudeUsage {
    #[serde(default, deserialize_with = "deserialize_null_default_u64")]
    input_tokens: u64,
    #[serde(default, deserialize_with = "deserialize_null_default_u64")]
    output_tokens: u64,
    #[serde(default, deserialize_with = "deserialize_null_default_u64")]
    cache_read_input_tokens: u64,
    #[serde(default, deserialize_with = "deserialize_null_default_u64")]
    cache_creation_input_tokens: u64,
    #[serde(default)]
    cache_creation: Option<ClaudeCacheCreation>,
}

const MAX_CLAUDE_SUBAGENT_DEPTH: usize = 6;

pub(crate) fn resolve_real_dir_under(
    fs: &dyn FileSystem,
    home: &str,
    segments: &[&str],
    partial: &mut bool,
) -> Option<String> {
    let mut cur = home.to_owned();
    for seg in segments {
        cur = join_path(&cur, &[seg]);
        if !is_real_dir_checked(fs, &cur, partial) {
            return None;
        }
    }
    Some(cur)
}

pub(crate) fn resolve_provider_dir_under(
    fs: &dyn FileSystem,
    home: &str,
    segments: &[&str],
    partial: &mut bool,
) -> Option<String> {
    let mut cur = home.to_owned();
    for seg in segments {
        cur = join_path(&cur, &[seg]);
        match fs.resolve_dir(&cur) {
            Ok(Some(resolved)) => cur = resolved,
            Ok(None) => return None,
            Err(err) => {
                if is_read_failure(&err) {
                    *partial = true;
                }
                return None;
            }
        }
    }
    Some(cur)
}

pub(crate) fn provider_retention_roots(
    fs: &dyn FileSystem,
    home: &str,
    segs_list: &[&[&str]],
) -> Vec<String> {
    let mut roots = Vec::new();
    let mut push_unique = |candidate: String| {
        if !roots.contains(&candidate) {
            roots.push(candidate);
        }
    };
    for &segs in segs_list {
        push_unique(join_path(home, segs));
        if let Some(resolved) = resolve_provider_dir_under(fs, home, segs, &mut false) {
            push_unique(resolved);
        }
        if segs.len() > 1
            && let Some(resolved_parent) =
                resolve_provider_dir_under(fs, home, &segs[..1], &mut false)
        {
            push_unique(join_path(&resolved_parent, &segs[1..]));
        }
    }
    roots
}

pub(crate) fn path_under_any_root(path: &str, roots: &[String]) -> bool {
    roots.iter().any(|root| path_under_dir(path, root))
}

fn collect_claude_subagent_files(
    fs: &dyn FileSystem,
    dir: &str,
    cutoff_secs: u64,
    depth: usize,
    found: &mut Vec<CandidateFile>,
    partial: &mut bool,
) {
    let entries = match fs.list_dir(dir) {
        Ok(e) => e,
        Err(err) => {
            if is_read_failure(&err) {
                *partial = true;
            }
            return;
        }
    };
    for name in entries {
        let child = join_path(dir, &[&name]);
        if is_jsonl_name(&name) {
            push_candidate_if_recent(fs, child, None, cutoff_secs, found, partial);
        } else if is_real_dir_checked(fs, &child, partial) {
            if depth < MAX_CLAUDE_SUBAGENT_DEPTH {
                collect_claude_subagent_files(fs, &child, cutoff_secs, depth + 1, found, partial);
            } else {
                *partial = true;
            }
        }
    }
}

fn collect_claude_files(
    fs: &dyn FileSystem,
    home: &str,
    cutoff_secs: u64,
    partial: &mut bool,
) -> Vec<CandidateFile> {
    let Some(projects_dir) =
        resolve_provider_dir_under(fs, home, &[".claude", "projects"], partial)
    else {
        return Vec::new();
    };
    let project_dirs = match fs.list_dir(&projects_dir) {
        Ok(dirs) => dirs,
        Err(err) => {
            if is_read_failure(&err) {
                *partial = true;
            }
            return Vec::new();
        }
    };
    let mut found = Vec::new();
    for proj in project_dirs {
        let proj_path = join_path(&projects_dir, &[&proj]);
        if !is_real_dir_checked(fs, &proj_path, partial) {
            continue;
        }
        let entries = match fs.list_dir(&proj_path) {
            Ok(e) => e,
            Err(err) => {
                if is_read_failure(&err) {
                    *partial = true;
                }
                continue;
            }
        };
        for name in entries {
            let child = join_path(&proj_path, &[&name]);
            if is_jsonl_name(&name) {
                push_candidate_if_recent(fs, child, None, cutoff_secs, &mut found, partial);
            } else if is_real_dir_checked(fs, &child, partial) {
                let sub_dir = join_path(&child, &["subagents"]);
                if is_real_dir_checked(fs, &sub_dir, partial) {
                    collect_claude_subagent_files(
                        fs,
                        &sub_dir,
                        cutoff_secs,
                        0,
                        &mut found,
                        partial,
                    );
                }
            }
        }
    }
    found.sort_by_key(|f| std::cmp::Reverse(f.mtime_secs));
    dedup_hardlinked_candidates(found)
}

fn claude_project_from_path(file_path: &str) -> String {
    let parts: Vec<&str> = file_path.split(['/', '\\']).collect();
    let slug = parts
        .windows(2)
        .rposition(|w| w == [".claude", "projects"])
        .filter(|&idx| idx.saturating_add(3) < parts.len())
        .and_then(|idx| parts.get(idx.saturating_add(2)).copied())
        .or_else(|| {
            parts
                .iter()
                .rposition(|p| *p == "projects")
                .filter(|&idx| idx.saturating_add(2) < parts.len())
                .and_then(|idx| parts.get(idx.saturating_add(1)).copied())
        });
    if let Some(slug) = slug {
        if let Some(tail) = slug.rsplit('-').find(|s| !s.is_empty()) {
            return tail.to_owned();
        }
        if !slug.is_empty() {
            return slug.to_owned();
        }
    }
    "claude".to_owned()
}

fn claude_usage_rank(
    rec: &ClaudeMessageRollup,
) -> (u64, u64, u64, u64, u64, u64, bool, &str, &str, &str) {
    (
        rec.tokens.output,
        rec.tokens.total(),
        rec.tokens.cache_read,
        rec.tokens.cache_write,
        rec.tokens.reasoning,
        rec.tokens.input,
        !rec.model.trim().is_empty(),
        rec.date.as_str(),
        rec.model.as_str(),
        rec.project.as_str(),
    )
}

fn merge_claude_message(
    map: &mut HashMap<String, ClaudeMessageRollup>,
    id: String,
    mut rec: ClaudeMessageRollup,
) {
    if let Some(prev) = map.get_mut(&id) {
        let best_1h = prev.cache_write_1h_tokens.max(rec.cache_write_1h_tokens);
        if prev.model.trim().is_empty() && !rec.model.trim().is_empty() {
            prev.model.clone_from(&rec.model);
        } else if !prev.model.trim().is_empty() && rec.model.trim().is_empty() {
            rec.model.clone_from(&prev.model);
        }
        let prev_explicit = (prev.ts_inferred != rec.ts_inferred && !prev.ts_inferred)
            .then(|| (prev.date.clone(), prev.ts_unix_secs));
        let rec_explicit = (prev.ts_inferred != rec.ts_inferred && !rec.ts_inferred)
            .then(|| (rec.date.clone(), rec.ts_unix_secs));
        if claude_usage_rank(&rec) > claude_usage_rank(prev) {
            *prev = rec;
        }
        if prev.ts_inferred
            && let Some((explicit_date, explicit_ts)) = rec_explicit.or(prev_explicit)
        {
            prev.date = explicit_date;
            prev.ts_unix_secs = explicit_ts;
            prev.ts_inferred = false;
        }
        // Keep the unclamped maximum observed 1h cache-write count across all duplicates;
        // clamp to the winning record's `cache_write` only after global dedupe finishes.
        prev.cache_write_1h_tokens = best_1h;
    } else {
        map.insert(id, rec);
    }
}

fn parse_claude_file(
    fs: &dyn FileSystem,
    file_path: &str,
    dates: &DateMapper,
) -> Result<Vec<ClaudeMessageRollup>, FsError> {
    let fallback_ts = fs.mtime_unix_secs(file_path).unwrap_or(0);
    let fallback_project = claude_project_from_path(file_path);

    let mut deduped: HashMap<String, ClaudeMessageRollup> = HashMap::new();
    let mut anonymous: Vec<ClaudeMessageRollup> = Vec::new();

    fs.visit_lines_matching(file_path, &["\"usage\""], &mut |raw| {
        let Ok(ev) = serde_json::from_str::<ClaudeLine>(raw) else {
            return;
        };
        let Some(msg) = ev.message else {
            return;
        };
        let Some(usage) = msg.usage else {
            return;
        };
        let raw_model = msg
            .model
            .map(|m| m.trim().to_owned())
            .filter(|m| !m.is_empty());
        if raw_model
            .as_deref()
            .is_some_and(|m| m.eq_ignore_ascii_case("<synthetic>"))
        {
            return;
        }
        let cw1h = usage
            .cache_creation
            .map_or(0, |c| c.ephemeral_1h_input_tokens);
        let message_id = msg.id.filter(|id| !id.trim().is_empty());
        let tokens = TokenCounts {
            input: usage.input_tokens,
            output: usage.output_tokens,
            cache_read: usage.cache_read_input_tokens,
            cache_write: usage.cache_creation_input_tokens,
            reasoning: 0,
        };
        let model = if let Some(model) = raw_model {
            // Keep identified metadata-only 1h cache-write frames so dedupe preserves `cw1h`
            // before clamping to the winning record's aggregate `cache_write`.
            if tokens.is_empty() && (cw1h == 0 || message_id.is_none()) {
                return;
            }
            model
        } else if message_id.is_some() && (!tokens.is_empty() || cw1h > 0) {
            String::new()
        } else {
            return;
        };
        let parsed_ts = ev.timestamp.as_deref().and_then(parse_rfc3339_unix);
        let ts_inferred = parsed_ts.is_none();
        let ts = parsed_ts.unwrap_or(fallback_ts);
        let date = dates.to_ymd(ts);
        let project = ev
            .cwd
            .as_deref()
            .and_then(path_basename)
            .unwrap_or_else(|| fallback_project.clone());
        let rec = ClaudeMessageRollup {
            message_id,
            date,
            ts_unix_secs: Some(ts),
            ts_inferred,
            model,
            project,
            tokens,
            cache_write_1h_tokens: cw1h,
        };
        if let Some(id) = rec.message_id.clone() {
            merge_claude_message(&mut deduped, id, rec);
        } else {
            anonymous.push(rec);
        }
    })?;

    anonymous.extend(deduped.into_values());
    Ok(anonymous)
}

#[allow(
    clippy::too_many_arguments,
    reason = "incremental Claude scanner merges live files with pruned ledger retention"
)]
fn scan_claude_files(
    fs: &dyn FileSystem,
    home: &str,
    zone_key: &str,
    now_secs: u64,
    max_retention_cutoff: u64,
    candidates: Vec<CandidateFile>,
    dates: &DateMapper,
    cache: &TokenLedgerCacheFile,
    updates: &mut LedgerUpdates,
    seen: &mut SeenLedgerKeys,
    force: bool,
    partial: &mut bool,
    recent_tokens: &mut u64,
) -> Vec<SpendRollupEntry> {
    let mut global_deduped: HashMap<String, ClaudeMessageRollup> = HashMap::new();
    let mut anonymous: Vec<ClaudeMessageRollup> = Vec::new();

    for file in candidates {
        seen.claude.insert(file.path.clone());
        let messages = if !force
            && let Some(cached) = cache.claude_files.get(&file.path)
            && cached.parser_rev == CURRENT_PARSER_REV
            && cached.zone_key == zone_key
            && cached.mtime_nanos == file.mtime_nanos
            && cached.file_size_bytes == file.file_size_bytes
        {
            let head_hash = resolve_live_head_hash(fs, &file, cached.head_hash.as_deref());
            backfill_claude_file(cached, &file, head_hash.as_deref(), updates);
            seen.record_live_identity(LedgerFileScope::Claude, &file, head_hash.as_deref());
            cached.messages.clone()
        } else {
            let parsed = match parse_claude_file(fs, &file.path, dates) {
                Ok(p) => p,
                Err(err) => {
                    if is_read_failure(&err) {
                        *partial = true;
                    }
                    continue;
                }
            };
            let head_hash = file
                .file_id
                .and_then(|_| compute_file_head_hash(fs, &file.path));
            seen.record_live_identity(LedgerFileScope::Claude, &file, head_hash.as_deref());
            updates.claude_put.insert(
                file.path,
                CachedClaudeFile {
                    mtime_nanos: file.mtime_nanos,
                    file_size_bytes: file.file_size_bytes,
                    file_id: file.file_id,
                    head_hash,
                    zone_key: zone_key.to_owned(),
                    parser_rev: CURRENT_PARSER_REV,
                    messages: parsed.clone(),
                },
            );
            parsed
        };

        for rec in messages {
            if let Some(id) = rec.message_id.clone() {
                merge_claude_message(&mut global_deduped, id, rec);
            } else {
                anonymous.push(rec);
            }
        }
    }

    // Retain previously harvested Claude sessions pruned from disk, re-projecting timestamps
    // into the current timezone so timezone changes never erase or misattribute pruned history.
    let claude_roots = provider_retention_roots(fs, home, &[&[".claude", "projects"]]);
    for (path, cached) in &cache.claude_files {
        if seen.is_live_claude_alias(path, cached) || !path_under_any_root(path, &claude_roots) {
            continue;
        }
        let mtime_secs = u64::try_from(cached.mtime_nanos / 1_000_000_000).unwrap_or(0);
        if mtime_secs < max_retention_cutoff || !is_missing_on_disk(fs, path) {
            continue;
        }
        let reproject = cached.zone_key != zone_key;
        for rec in &cached.messages {
            let mut item = rec.clone();
            if reproject && let Some(ts) = item.ts_unix_secs {
                item.date = dates.to_ymd(ts);
            }
            if let Some(id) = item.message_id.clone() {
                merge_claude_message(&mut global_deduped, id, item);
            } else {
                anonymous.push(item);
            }
        }
    }

    let mut bag = RollupBag::default();
    for rec in anonymous.into_iter().chain(global_deduped.into_values()) {
        if rec.model.trim().is_empty() || rec.tokens.is_empty() {
            continue;
        }
        if !rec.ts_inferred
            && rec
                .ts_unix_secs
                .is_some_and(|ts| is_in_recent_window(ts, now_secs))
        {
            *recent_tokens = recent_tokens.saturating_add(rec.tokens.total());
        }
        let clamped_1h = rec.cache_write_1h_tokens.min(rec.tokens.cache_write);
        bag.add_with_estimated(
            rec.date,
            rec.model,
            rec.project,
            rec.tokens,
            clamped_1h,
            None,
            rec.ts_inferred,
        );
    }
    bag.into_entries(ProviderId::ClaudePro)
}

// --- 2. Codex (`~/.codex/sessions/...` + `~/.codex/archived_sessions/...`) ---

#[derive(Debug, Deserialize)]
struct CodexRolloutLine {
    #[serde(default)]
    timestamp: Option<String>,
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default)]
    payload: Option<CodexPayload>,
}

#[derive(Debug, Deserialize)]
struct CodexPayload {
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    timestamp: Option<String>,
    #[serde(default)]
    forked_from_id: Option<String>,
    #[serde(default)]
    parent_thread_id: Option<String>,
    #[serde(default)]
    source: Option<serde_json::Value>,
    #[serde(default)]
    info: Option<CodexTokenInfo>,
}

#[derive(Debug, Deserialize)]
struct CodexTokenInfo {
    #[serde(default)]
    total_token_usage: Option<CodexUsageBlock>,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
struct CodexUsageBlock {
    #[serde(
        default,
        rename = "input_tokens",
        deserialize_with = "deserialize_null_default_u64"
    )]
    input: u64,
    #[serde(
        default,
        rename = "cached_input_tokens",
        deserialize_with = "deserialize_null_default_u64"
    )]
    cached_input: u64,
    #[serde(
        default,
        rename = "cache_write_input_tokens",
        deserialize_with = "deserialize_null_default_u64"
    )]
    cache_write_input: u64,
    #[serde(
        default,
        rename = "output_tokens",
        deserialize_with = "deserialize_null_default_u64"
    )]
    output: u64,
    #[serde(
        default,
        rename = "reasoning_output_tokens",
        deserialize_with = "deserialize_null_default_u64"
    )]
    reasoning_output: u64,
}

impl CodexUsageBlock {
    fn monotonic_delta_with_reclass(self, high_water: &mut Self) -> (TokenCounts, u64, u64) {
        let d_in_total = self.input.saturating_sub(high_water.input);
        let eff_cached = self.cached_input.min(self.input);
        let d_cached_raw = eff_cached.saturating_sub(high_water.cached_input);
        let d_cached = d_cached_raw.min(d_in_total);
        let reclass_cache = d_cached_raw.saturating_sub(d_cached);
        let d_write = self
            .cache_write_input
            .saturating_sub(high_water.cache_write_input);
        let d_out_total = self.output.saturating_sub(high_water.output);
        let eff_reason = self.reasoning_output.min(self.output);
        let d_reason_raw = eff_reason.saturating_sub(high_water.reasoning_output);
        let d_reason = d_reason_raw.min(d_out_total);
        let reclass_reason = d_reason_raw.saturating_sub(d_reason);

        if self.input > high_water.input {
            high_water.input = self.input;
        }
        if eff_cached > high_water.cached_input {
            high_water.cached_input = eff_cached;
        }
        if self.cache_write_input > high_water.cache_write_input {
            high_water.cache_write_input = self.cache_write_input;
        }
        if self.output > high_water.output {
            high_water.output = self.output;
        }
        if eff_reason > high_water.reasoning_output {
            high_water.reasoning_output = eff_reason;
        }

        (
            TokenCounts {
                input: d_in_total.saturating_sub(d_cached),
                output: d_out_total.saturating_sub(d_reason),
                cache_read: d_cached,
                cache_write: d_write,
                reasoning: d_reason,
            },
            reclass_cache,
            reclass_reason,
        )
    }

    fn absorb_high_water(self, high_water: &mut Self) {
        let _ = self.monotonic_delta_with_reclass(high_water);
    }
}

fn is_ascii_digits_len(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_digit())
}

fn collect_codex_tree(
    fs: &dyn FileSystem,
    root: &str,
    cutoff_secs: u64,
    found: &mut Vec<CandidateFile>,
    partial: &mut bool,
) {
    if !is_real_dir_checked(fs, root, partial) {
        return;
    }
    let entries = match fs.list_dir(root) {
        Ok(e) => e,
        Err(err) => {
            if is_read_failure(&err) {
                *partial = true;
            }
            return;
        }
    };
    for name in entries {
        let child = join_path(root, &[&name]);
        if name.starts_with("rollout-") && is_jsonl_name(&name) {
            push_candidate_if_recent(fs, child, None, cutoff_secs, found, partial);
            continue;
        }
        if !is_ascii_digits_len(&name, 4) || !is_real_dir_checked(fs, &child, partial) {
            continue;
        }
        let months = match fs.list_dir(&child) {
            Ok(m) => m,
            Err(err) => {
                if is_read_failure(&err) {
                    *partial = true;
                }
                continue;
            }
        };
        for m in months {
            if !is_ascii_digits_len(&m, 2) {
                continue;
            }
            let m_dir = join_path(&child, &[&m]);
            if !is_real_dir_checked(fs, &m_dir, partial) {
                continue;
            }
            let days = match fs.list_dir(&m_dir) {
                Ok(d) => d,
                Err(err) => {
                    if is_read_failure(&err) {
                        *partial = true;
                    }
                    continue;
                }
            };
            for d in days {
                if !is_ascii_digits_len(&d, 2) {
                    continue;
                }
                let d_dir = join_path(&m_dir, &[&d]);
                if !is_real_dir_checked(fs, &d_dir, partial) {
                    continue;
                }
                let files = match fs.list_dir(&d_dir) {
                    Ok(f) => f,
                    Err(err) => {
                        if is_read_failure(&err) {
                            *partial = true;
                        }
                        continue;
                    }
                };
                for f in files {
                    if f.starts_with("rollout-") && is_jsonl_name(&f) {
                        let p = join_path(&d_dir, &[&f]);
                        push_candidate_if_recent(fs, p, None, cutoff_secs, found, partial);
                    }
                }
            }
        }
    }
}

fn collect_codex_files(
    fs: &dyn FileSystem,
    home: &str,
    cutoff_secs: u64,
    partial: &mut bool,
) -> Vec<CandidateFile> {
    let mut found = Vec::new();
    if let Some(sessions) = resolve_provider_dir_under(fs, home, &[".codex", "sessions"], partial) {
        collect_codex_tree(fs, &sessions, cutoff_secs, &mut found, partial);
    }
    if let Some(archived) =
        resolve_provider_dir_under(fs, home, &[".codex", "archived_sessions"], partial)
    {
        collect_codex_tree(fs, &archived, cutoff_secs, &mut found, partial);
    }
    found.sort_by_key(|f| std::cmp::Reverse(f.mtime_secs));
    dedup_hardlinked_candidates(found)
}

fn parse_rfc3339_nanos(raw: &str) -> Option<i128> {
    raw.trim()
        .parse::<jiff::Timestamp>()
        .ok()
        .map(jiff::Timestamp::as_nanosecond)
        .or_else(|| parse_rfc3339_unix(raw).map(|s| i128::from(s).saturating_mul(1_000_000_000)))
}

fn apply_codex_reclass(
    bag: &mut RollupBag,
    emitted: &mut [(RollupKey, u64, u64)],
    mut cache_left: u64,
    mut reason_left: u64,
) {
    if cache_left == 0 && reason_left == 0 {
        return;
    }
    for (key, avail_in, avail_out) in emitted.iter_mut().rev() {
        let Some(entry) = bag.map.get_mut(key) else {
            continue;
        };
        let move_cache = cache_left.min(*avail_in).min(entry.0.input);
        if move_cache > 0 {
            entry.0.input = entry.0.input.saturating_sub(move_cache);
            entry.0.cache_read = entry.0.cache_read.saturating_add(move_cache);
            *avail_in = avail_in.saturating_sub(move_cache);
            cache_left = cache_left.saturating_sub(move_cache);
        }
        let move_reason = reason_left.min(*avail_out).min(entry.0.output);
        if move_reason > 0 {
            entry.0.output = entry.0.output.saturating_sub(move_reason);
            entry.0.reasoning = entry.0.reasoning.saturating_add(move_reason);
            *avail_out = avail_out.saturating_sub(move_reason);
            reason_left = reason_left.saturating_sub(move_reason);
        }
        if cache_left == 0 && reason_left == 0 {
            return;
        }
    }
}

type CodexCandidateRank = (bool, u64, bool, u64, u128, bool, std::cmp::Reverse<String>);

fn is_archived_codex_path(path: &str) -> bool {
    let parts: Vec<&str> = path.split(['/', '\\']).collect();
    parts
        .windows(2)
        .any(|w| w == [".codex", "archived_sessions"])
}

struct CodexScannedFile {
    path: String,
    basename: Option<String>,
    session_id: Option<String>,
    has_session_meta: bool,
    fork_cutoff_nanos: Option<i128>,
    file_size_bytes: u64,
    mtime_nanos: u128,
    zone_matches: bool,
    codex_items: Vec<CodexTimelineItem>,
    entries: Vec<SpendRollupEntry>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct CodexTokenSample {
    ev_nanos: i128,
    ts: u64,
    #[serde(default)]
    ts_inferred: bool,
    usage: CodexUsageBlock,
}

#[derive(Default)]
struct CodexReplayState {
    high_water: CodexUsageBlock,
    bag: RollupBag,
    emitted: Vec<(RollupKey, u64, u64)>,
    recent_tokens: u64,
}

type CodexContextStamp = Option<(String, i128)>;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CodexTimelineItem {
    ev_nanos: i128,
    phase: u8,
    sample: Option<CodexTokenSample>,
    model: CodexContextStamp,
    project: CodexContextStamp,
    has_session_meta: bool,
    is_active: bool,
    file_idx: usize,
    line_idx: usize,
}

struct CollectedCodexFile {
    session_id: Option<String>,
    has_session_meta: bool,
    fork_cutoff_nanos: Option<i128>,
    items: Vec<CodexTimelineItem>,
}

fn ingest_codex_token_event(
    dates: &DateMapper,
    now_secs: Option<u64>,
    fork_cutoff_nanos: Option<i128>,
    sample: &CodexTokenSample,
    model: &str,
    project: &str,
    state: &mut CodexReplayState,
) {
    // Copied parent history inside a forked rollout precedes or equals the exact
    // nanosecond fork timestamp: absorb it into high-water mark without double-counting.
    if let Some(fork_ns) = fork_cutoff_nanos
        && sample.ev_nanos <= fork_ns
    {
        sample.usage.absorb_high_water(&mut state.high_water);
        return;
    }
    let (tokens, reclass_cache, reclass_reason) = sample
        .usage
        .monotonic_delta_with_reclass(&mut state.high_water);
    apply_codex_reclass(
        &mut state.bag,
        &mut state.emitted,
        reclass_cache,
        reclass_reason,
    );
    if tokens.is_empty() {
        return;
    }
    if !sample.ts_inferred && now_secs.is_some_and(|now| is_in_recent_window(sample.ts, now)) {
        state.recent_tokens = state.recent_tokens.saturating_add(tokens.total());
    }
    let date = dates.to_ymd(sample.ts);
    let key = (
        date.clone(),
        model.to_owned(),
        project.to_owned(),
        false,
        sample.ts_inferred,
    );
    state.bag.add_with_estimated(
        date,
        model.to_owned(),
        project.to_owned(),
        tokens,
        0,
        None,
        sample.ts_inferred,
    );
    if tokens.input > 0 || tokens.output > 0 {
        if let Some(last) = state.emitted.last_mut()
            && last.0 == key
        {
            last.1 = last.1.saturating_add(tokens.input);
            last.2 = last.2.saturating_add(tokens.output);
        } else {
            state.emitted.push((key, tokens.input, tokens.output));
        }
    }
}

fn record_unique_basename_sid(map: &mut BTreeMap<String, Option<String>>, base: &str, sid: &str) {
    match map.get_mut(base) {
        Some(slot) => {
            if slot.as_deref() != Some(sid) {
                *slot = None;
            }
        }
        None => {
            map.insert(base.to_owned(), Some(sid.to_owned()));
        }
    }
}

fn propagate_codex_session_ids_by_basename(scanned: &mut [CodexScannedFile]) {
    let mut sid_by_name: BTreeMap<String, Option<String>> = BTreeMap::new();
    for item in scanned.iter() {
        if let (Some(base), Some(sid)) = (item.basename.as_deref(), item.session_id.as_deref()) {
            record_unique_basename_sid(&mut sid_by_name, base, sid);
        }
    }
    for item in scanned.iter_mut() {
        if item.session_id.is_some() {
            continue;
        }
        if let Some(base) = item.basename.as_deref()
            && let Some(Some(sid)) = sid_by_name.get(base)
        {
            item.session_id = Some(sid.clone());
        }
    }
}

fn codex_item_rank(item: &CodexScannedFile) -> CodexCandidateRank {
    let total_tokens = item
        .entries
        .iter()
        .fold(0_u64, |acc, e| acc.saturating_add(e.tokens.total()));
    let is_active = !is_archived_codex_path(&item.path);
    (
        item.fork_cutoff_nanos.is_some(),
        total_tokens,
        item.has_session_meta,
        item.file_size_bytes,
        item.mtime_nanos,
        is_active,
        std::cmp::Reverse(item.path.clone()),
    )
}

struct CodexScanAcc {
    session_id: Option<String>,
    has_session_meta: bool,
    fork_cutoff_nanos: Option<i128>,
    local_project: CodexContextStamp,
    local_model: CodexContextStamp,
    seen_token_nanos: HashSet<i128>,
    last_event_nanos: Option<i128>,
    line_idx: usize,
    items: Vec<CodexTimelineItem>,
}

#[derive(Debug, Deserialize)]
struct CodexTimestampOnlyPayload {
    #[serde(default)]
    timestamp: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CodexTimestampOnlyLine {
    #[serde(default)]
    timestamp: Option<String>,
    #[serde(default)]
    payload: Option<CodexTimestampOnlyPayload>,
}

fn record_codex_timestamp_only(raw: &str, acc: &mut CodexScanAcc) {
    if let Ok(ts_line) = serde_json::from_str::<CodexTimestampOnlyLine>(raw)
        && let Some(ns) = ts_line
            .timestamp
            .as_deref()
            .and_then(parse_rfc3339_nanos)
            .or_else(|| {
                ts_line
                    .payload
                    .and_then(|p| p.timestamp)
                    .as_deref()
                    .and_then(parse_rfc3339_nanos)
            })
    {
        acc.last_event_nanos = Some(ns);
    }
}

fn record_codex_line(
    raw: &str,
    (fallback_ts, fallback_nanos): (u64, i128),
    (is_active, file_idx): (bool, usize),
    acc: &mut CodexScanAcc,
) {
    let cur_line = acc.line_idx;
    acc.line_idx = acc.line_idx.saturating_add(1);
    if !raw.contains("\"session_meta\"")
        && !raw.contains("\"turn_context\"")
        && !raw.contains("\"token_count\"")
    {
        record_codex_timestamp_only(raw, acc);
        return;
    }
    let Ok(ev) = serde_json::from_str::<CodexRolloutLine>(raw) else {
        return;
    };
    let Some(payload) = ev.payload else {
        return;
    };
    if ev.kind == "session_meta" {
        apply_codex_session_meta(
            ev.timestamp.as_deref(),
            &payload,
            &mut acc.has_session_meta,
            &mut acc.session_id,
            &mut acc.fork_cutoff_nanos,
        );
    }
    let project = payload.cwd.as_deref().and_then(path_basename);
    let model = payload.model.filter(|m| !m.trim().is_empty());
    let parsed_nanos = ev
        .timestamp
        .as_deref()
        .and_then(parse_rfc3339_nanos)
        .or_else(|| payload.timestamp.as_deref().and_then(parse_rfc3339_nanos));
    if let Some(ns) = parsed_nanos {
        acc.last_event_nanos = Some(ns);
    }
    if project.is_some() || model.is_some() {
        let ctx_nanos = parsed_nanos.or(acc.last_event_nanos).unwrap_or(i128::MIN);
        if let Some(ref p) = project {
            acc.local_project = Some((p.clone(), ctx_nanos));
        }
        if let Some(ref m) = model {
            acc.local_model = Some((m.clone(), ctx_nanos));
        }
        let phase = if acc.seen_token_nanos.contains(&ctx_nanos) {
            2
        } else {
            0
        };
        acc.items.push(CodexTimelineItem {
            ev_nanos: ctx_nanos,
            phase,
            sample: None,
            model: model.map(|m| (m, ctx_nanos)),
            project: project.map(|p| (p, ctx_nanos)),
            has_session_meta: false,
            is_active,
            file_idx,
            line_idx: cur_line,
        });
    }
    if ev.kind == "event_msg"
        && payload.kind == "token_count"
        && let Some(usage) = payload.info.and_then(|i| i.total_token_usage)
    {
        let ts_inferred = parsed_nanos.is_none();
        let ev_nanos = parsed_nanos.unwrap_or(fallback_nanos);
        let ts = u64::try_from(ev_nanos.div_euclid(1_000_000_000)).unwrap_or(fallback_ts);
        acc.seen_token_nanos.insert(ev_nanos);
        acc.last_event_nanos = Some(ev_nanos);
        acc.items.push(CodexTimelineItem {
            ev_nanos,
            phase: 1,
            sample: Some(CodexTokenSample {
                ev_nanos,
                ts,
                ts_inferred,
                usage,
            }),
            model: acc.local_model.clone(),
            project: acc.local_project.clone(),
            has_session_meta: false,
            is_active,
            file_idx,
            line_idx: cur_line,
        });
    }
}

fn collect_codex_file_data(
    fs: &dyn FileSystem,
    file_path: &str,
    is_active: bool,
    file_idx: usize,
) -> Result<CollectedCodexFile, FsError> {
    let fallback_ts = fs.mtime_unix_secs(file_path).unwrap_or(0);
    let fallback_nanos = i128::from(fallback_ts).saturating_mul(1_000_000_000);
    let mut acc = CodexScanAcc {
        session_id: None,
        has_session_meta: false,
        fork_cutoff_nanos: None,
        local_project: None,
        local_model: None,
        seen_token_nanos: HashSet::new(),
        last_event_nanos: None,
        line_idx: 0,
        items: Vec::new(),
    };
    fs.visit_lines_matching(
        file_path,
        &[
            "\"session_meta\"",
            "\"turn_context\"",
            "\"token_count\"",
            "\"timestamp\"",
        ],
        &mut |raw| {
            record_codex_line(
                raw,
                (fallback_ts, fallback_nanos),
                (is_active, file_idx),
                &mut acc,
            );
        },
    )?;
    for item in &mut acc.items {
        item.has_session_meta = acc.has_session_meta;
    }
    Ok(CollectedCodexFile {
        session_id: acc.session_id,
        has_session_meta: acc.has_session_meta,
        fork_cutoff_nanos: acc.fork_cutoff_nanos,
        items: acc.items,
    })
}

fn resolve_codex_ctx(
    local: &CodexContextStamp,
    running: &(String, Option<i128>),
    ev_nanos: i128,
) -> String {
    match local {
        Some((val, ctx_ns)) if *ctx_ns <= ev_nanos && running.1.is_none_or(|r| *ctx_ns >= r) => {
            val.clone()
        }
        _ => running.0.clone(),
    }
}

fn replay_codex_timeline(
    dates: &DateMapper,
    now_secs: Option<u64>,
    fork_cutoff_nanos: Option<i128>,
    mut items: Vec<CodexTimelineItem>,
) -> (Vec<SpendRollupEntry>, u64) {
    items.sort_by_key(|e| {
        let u = e.sample.as_ref().map(|s| s.usage);
        (
            e.ev_nanos,
            e.phase,
            (
                u.map_or(0, |x| x.input),
                u.map_or(0, |x| x.output),
                u.map_or(0, |x| x.cached_input),
                u.map_or(0, |x| x.cache_write_input),
                u.map_or(0, |x| x.reasoning_output),
            ),
            e.project.is_none(),
            e.model.is_none(),
            !e.has_session_meta,
            !e.is_active,
            e.file_idx,
            e.line_idx,
        )
    });
    let mut state = CodexReplayState::default();
    let mut running_project = ("codex".to_owned(), None);
    let mut running_model = ("unknown".to_owned(), None);
    for item in &items {
        if item.phase != 1 {
            if let Some((p, _)) = &item.project {
                running_project = (p.clone(), Some(item.ev_nanos));
            }
            if let Some((m, _)) = &item.model {
                running_model = (m.clone(), Some(item.ev_nanos));
            }
        } else if let Some(sample) = &item.sample {
            let eff_model = resolve_codex_ctx(&item.model, &running_model, item.ev_nanos);
            let eff_project = resolve_codex_ctx(&item.project, &running_project, item.ev_nanos);
            ingest_codex_token_event(
                dates,
                now_secs,
                fork_cutoff_nanos,
                sample,
                &eff_model,
                &eff_project,
                &mut state,
            );
        }
    }
    (
        state.bag.into_entries(ProviderId::ChatGptPlus),
        state.recent_tokens,
    )
}

fn select_best_codex_group(
    fs: &dyn FileSystem,
    dates: &DateMapper,
    now_secs: u64,
    group: Vec<CodexScannedFile>,
    partial: &mut bool,
) -> (Vec<SpendRollupEntry>, u64) {
    if group.len() <= 1 {
        return group.into_iter().next().map_or_else(
            || (Vec::new(), 0),
            |item| {
                let has_recent = item.codex_items.iter().any(|ev| {
                    ev.sample
                        .is_some_and(|s| is_in_recent_window(s.ts, now_secs))
                });
                if (!item.zone_matches || has_recent) && !item.codex_items.is_empty() {
                    replay_codex_timeline(
                        dates,
                        Some(now_secs),
                        item.fork_cutoff_nanos,
                        item.codex_items,
                    )
                } else {
                    (item.entries, 0)
                }
            },
        );
    }
    let mut group_cutoff = group.iter().filter_map(|item| item.fork_cutoff_nanos).min();
    let mut items = Vec::new();
    let mut any_timeline = false;

    for (file_idx, item) in group.iter().enumerate() {
        let is_active = !is_archived_codex_path(&item.path);
        if !item.codex_items.is_empty() {
            // Replay directly from persisted session timeline items so pruned continuation files
            // preserve cumulative baselines and warm moved/archived scans avoid disk re-reads.
            any_timeline = true;
            for mut ev in item.codex_items.clone() {
                ev.is_active = is_active;
                ev.file_idx = file_idx;
                items.push(ev);
            }
            continue;
        }
        let data = match collect_codex_file_data(fs, &item.path, is_active, file_idx) {
            Ok(d) => d,
            Err(err) => {
                if is_read_failure(&err) {
                    *partial = true;
                }
                continue;
            }
        };
        if let Some(c) = data.fork_cutoff_nanos {
            group_cutoff = Some(group_cutoff.map_or(c, |cur| cur.min(c)));
        }
        any_timeline = true;
        items.extend(data.items);
    }
    if !any_timeline {
        return (
            group
                .into_iter()
                .max_by(|a, b| codex_item_rank(a).cmp(&codex_item_rank(b)))
                .map_or_else(Vec::new, |best| best.entries),
            0,
        );
    }
    replay_codex_timeline(dates, Some(now_secs), group_cutoff, items)
}

#[allow(
    clippy::too_many_arguments,
    reason = "Codex candidate loader threads zone key, incremental cache, and merge updates"
)]
fn load_codex_candidate(
    fs: &dyn FileSystem,
    file: CandidateFile,
    zone_key: &str,
    dates: &DateMapper,
    cache: &TokenLedgerCacheFile,
    updates: &mut LedgerUpdates,
    seen: &mut SeenLedgerKeys,
    force: bool,
    partial: &mut bool,
) -> Option<CodexScannedFile> {
    seen.files.insert(file.path.clone());
    let (session_id, has_session_meta, fork_cutoff_nanos, codex_items, entries) = if !force
        && let Some(cached) = cache.files.get(&file.path)
        && cached.parser_rev == CURRENT_PARSER_REV
        && cached.zone_key == zone_key
        && cached.mtime_nanos == file.mtime_nanos
        && cached.file_size_bytes == file.file_size_bytes
    {
        let head_hash = resolve_live_head_hash(fs, &file, cached.head_hash.as_deref());
        backfill_file_rollup(cached, &file, head_hash.as_deref(), updates);
        seen.record_live_identity(LedgerFileScope::Codex, &file, head_hash.as_deref());
        (
            cached.session_id.clone(),
            cached.has_session_meta,
            cached.fork_cutoff_nanos,
            cached.codex_items.clone(),
            cached.entries.clone(),
        )
    } else {
        let parsed = match parse_codex_file(fs, &file.path, dates) {
            Ok(p) => p,
            Err(err) => {
                if is_read_failure(&err) {
                    *partial = true;
                }
                return None;
            }
        };
        let head_hash = file
            .file_id
            .and_then(|_| compute_file_head_hash(fs, &file.path));
        seen.record_live_identity(LedgerFileScope::Codex, &file, head_hash.as_deref());
        updates.files_put.insert(
            file.path.clone(),
            CachedFileRollup {
                mtime_nanos: file.mtime_nanos,
                file_size_bytes: file.file_size_bytes,
                file_id: file.file_id,
                head_hash,
                aux_mtime_nanos: 0,
                aux_size_bytes: 0,
                zone_key: zone_key.to_owned(),
                parser_rev: CURRENT_PARSER_REV,
                session_id: parsed.session_id.clone(),
                has_session_meta: parsed.has_session_meta,
                fork_cutoff_nanos: parsed.fork_cutoff_nanos,
                codex_items: parsed.codex_items.clone(),
                agy_events: Vec::new(),
                grok_project: None,
                grok_events: Vec::new(),
                copilot_project: None,
                copilot_events: Vec::new(),
                extra_events: Vec::new(),
                entries: parsed.entries.clone(),
            },
        );
        (
            parsed.session_id,
            parsed.has_session_meta,
            parsed.fork_cutoff_nanos,
            parsed.codex_items,
            parsed.entries,
        )
    };
    let basename = path_basename(&file.path);
    Some(CodexScannedFile {
        path: file.path,
        basename,
        session_id,
        has_session_meta,
        fork_cutoff_nanos,
        file_size_bytes: file.file_size_bytes,
        mtime_nanos: file.mtime_nanos,
        zone_matches: true,
        codex_items,
        entries,
    })
}

fn extract_codex_session_id_line(raw: &str) -> Option<String> {
    if !raw.contains("\"session_meta\"") {
        return None;
    }
    let ev = serde_json::from_str::<CodexRolloutLine>(raw).ok()?;
    if ev.kind != "session_meta" {
        return None;
    }
    ev.payload
        .and_then(|p| p.id)
        .map(|id| id.trim().to_owned())
        .filter(|id| !id.is_empty())
}

fn read_codex_session_id(fs: &dyn FileSystem, path: &str) -> Result<Option<String>, FsError> {
    let mut found = None;
    fs.visit_lines_matching(path, &["\"session_meta\""], &mut |line| {
        if let Some(id) = extract_codex_session_id_line(line) {
            found = Some(id);
        }
    })?;
    Ok(found)
}

fn cached_or_read_codex_sid(
    fs: &dyn FileSystem,
    file: &CandidateFile,
    cache: &TokenLedgerCacheFile,
    updates: &mut LedgerUpdates,
    seen_codex_sid_keys: &mut HashSet<String>,
    force: bool,
    partial: &mut bool,
) -> Option<String> {
    seen_codex_sid_keys.insert(file.path.clone());
    if !force
        && let Some(cached) = cache.files.get(&file.path)
        && cached.mtime_nanos == file.mtime_nanos
        && cached.file_size_bytes == file.file_size_bytes
    {
        return cached.session_id.clone();
    }
    if !force
        && let Some(cached) = cache.codex_sids.get(&file.path)
        && cached.mtime_nanos == file.mtime_nanos
        && cached.file_size_bytes == file.file_size_bytes
    {
        return cached.session_id.clone();
    }
    let sid = match read_codex_session_id(fs, &file.path) {
        Ok(s) => s,
        Err(err) => {
            if is_read_failure(&err) {
                *partial = true;
            }
            return None;
        }
    };
    updates.codex_sids_put.insert(
        file.path.clone(),
        CachedCodexSid {
            mtime_nanos: file.mtime_nanos,
            file_size_bytes: file.file_size_bytes,
            session_id: sid.clone(),
        },
    );
    sid
}

#[allow(
    clippy::too_many_arguments,
    reason = "sibling expansion threads incremental file and SID caches"
)]
fn expand_older_codex_siblings(
    fs: &dyn FileSystem,
    older: Vec<CandidateFile>,
    zone_key: &str,
    dates: &DateMapper,
    cache: &TokenLedgerCacheFile,
    updates: &mut LedgerUpdates,
    seen: &mut SeenLedgerKeys,
    force: bool,
    partial: &mut bool,
    scanned: &mut Vec<CodexScannedFile>,
) {
    let mut known_basenames: HashSet<String> =
        scanned.iter().filter_map(|i| i.basename.clone()).collect();
    let mut known_sids: HashSet<String> = scanned
        .iter()
        .filter_map(|i| i.session_id.clone())
        .collect();
    let mut pending: Vec<(CandidateFile, Option<Option<String>>)> =
        older.into_iter().map(|f| (f, None)).collect();
    while !pending.is_empty() && (!known_basenames.is_empty() || !known_sids.is_empty()) {
        let mut next = Vec::new();
        let mut progressed = false;
        for (file, mut probed_sid) in pending {
            let matches_base = path_basename(&file.path)
                .as_deref()
                .is_some_and(|b| known_basenames.contains(b));
            let matches_sid = if !matches_base && !known_sids.is_empty() {
                let sid_ref = probed_sid.get_or_insert_with(|| {
                    cached_or_read_codex_sid(
                        fs,
                        &file,
                        cache,
                        updates,
                        &mut seen.codex_sids,
                        force,
                        partial,
                    )
                });
                sid_ref.as_deref().is_some_and(|s| known_sids.contains(s))
            } else {
                false
            };
            if matches_base || matches_sid {
                if let Some(item) = load_codex_candidate(
                    fs, file, zone_key, dates, cache, updates, seen, force, partial,
                ) {
                    if let Some(base) = item.basename.clone() {
                        known_basenames.insert(base);
                    }
                    if let Some(sid) = item.session_id.clone() {
                        known_sids.insert(sid);
                    }
                    scanned.push(item);
                    progressed = true;
                }
            } else {
                next.push((file, probed_sid));
            }
        }
        if !progressed {
            break;
        }
        pending = next;
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "pruned Codex rehydration filters by root, retention cutoff, and active session keys"
)]
fn rehydrate_pruned_codex_files(
    fs: &dyn FileSystem,
    codex_roots: &[String],
    zone_key: &str,
    cache: &TokenLedgerCacheFile,
    seen: &SeenLedgerKeys,
    rehydrated: &mut HashSet<String>,
    scanned: &mut Vec<CodexScannedFile>,
    predicate: impl Fn(&str, &CachedFileRollup) -> bool,
) {
    for (path, cached) in &cache.files {
        if seen.files.contains(path)
            || seen.matches_live_alias(
                LedgerFileScope::Codex,
                cached.file_id,
                cached.head_hash.as_deref(),
                cached.mtime_nanos,
                cached.file_size_bytes,
            )
            || rehydrated.contains(path)
            || !path_under_any_root(path, codex_roots)
            || !cached_rollup_owned_by_scope(LedgerFileScope::Codex, cached)
            || !predicate(path, cached)
            || !is_missing_on_disk(fs, path)
        {
            continue;
        }
        rehydrated.insert(path.clone());
        scanned.push(CodexScannedFile {
            path: path.clone(),
            basename: path_basename(path),
            session_id: cached.session_id.clone(),
            has_session_meta: cached.has_session_meta,
            fork_cutoff_nanos: cached.fork_cutoff_nanos,
            file_size_bytes: cached.file_size_bytes,
            mtime_nanos: cached.mtime_nanos,
            zone_matches: cached.zone_key == zone_key,
            codex_items: cached.codex_items.clone(),
            entries: cached.entries.clone(),
        });
    }
}

fn codex_retention_roots(fs: &dyn FileSystem, home: &str) -> Vec<String> {
    provider_retention_roots(
        fs,
        home,
        &[
            &[".codex"],
            &[".codex", "sessions"],
            &[".codex", "archived_sessions"],
        ],
    )
}

#[allow(
    clippy::too_many_arguments,
    reason = "Codex scanner integrates live rollouts, SID cache, and pruned ledger retention"
)]
fn scan_codex_files(
    fs: &dyn FileSystem,
    home: &str,
    zone_key: &str,
    now_secs: u64,
    candidates: Vec<CandidateFile>,
    cutoff_secs: u64,
    max_retention_cutoff: u64,
    dates: &DateMapper,
    cache: &TokenLedgerCacheFile,
    updates: &mut LedgerUpdates,
    seen: &mut SeenLedgerKeys,
    force: bool,
    partial: &mut bool,
    recent_tokens: &mut u64,
) -> Vec<SpendRollupEntry> {
    let (recent, older): (Vec<_>, Vec<_>) = candidates
        .into_iter()
        .partition(|f| f.mtime_secs >= cutoff_secs);
    let mut scanned = Vec::new();
    for file in recent {
        if let Some(item) = load_codex_candidate(
            fs, file, zone_key, dates, cache, updates, seen, force, partial,
        ) {
            scanned.push(item);
        }
    }

    // Rehydrate within-retention pruned Codex files BEFORE expanding older live siblings so a
    // surviving older baseline on disk is still paired when a newer continuation is pruned first.
    let codex_roots = codex_retention_roots(fs, home);
    let mut rehydrated = HashSet::new();
    rehydrate_pruned_codex_files(
        fs,
        &codex_roots,
        zone_key,
        cache,
        seen,
        &mut rehydrated,
        &mut scanned,
        |_, cached| {
            u64::try_from(cached.mtime_nanos / 1_000_000_000).unwrap_or(0) >= max_retention_cutoff
        },
    );

    if !scanned.is_empty() && !older.is_empty() {
        expand_older_codex_siblings(
            fs,
            older,
            zone_key,
            dates,
            cache,
            updates,
            seen,
            force,
            partial,
            &mut scanned,
        );
    }
    propagate_codex_session_ids_by_basename(&mut scanned);

    // Rehydrate >92d pruned baseline files matching ANY live or retained pruned continuation.
    let retained_sids: HashSet<String> = scanned
        .iter()
        .filter_map(|i| i.session_id.clone())
        .collect();
    let retained_basenames: HashSet<String> =
        scanned.iter().filter_map(|i| i.basename.clone()).collect();
    rehydrate_pruned_codex_files(
        fs,
        &codex_roots,
        zone_key,
        cache,
        seen,
        &mut rehydrated,
        &mut scanned,
        |path, cached| {
            cached
                .session_id
                .as_deref()
                .is_some_and(|sid| retained_sids.contains(sid))
                || path_basename(path)
                    .as_deref()
                    .is_some_and(|b| retained_basenames.contains(b))
        },
    );
    propagate_codex_session_ids_by_basename(&mut scanned);
    updates
        .active_codex_sids
        .extend(scanned.iter().filter_map(|i| i.session_id.clone()));

    let mut by_session: BTreeMap<String, Vec<CodexScannedFile>> = BTreeMap::new();
    let mut by_basename: BTreeMap<String, Vec<CodexScannedFile>> = BTreeMap::new();
    let mut unnamed: Vec<CodexScannedFile> = Vec::new();
    for item in scanned {
        if let Some(sid) = item.session_id.clone() {
            by_session.entry(sid).or_default().push(item);
        } else if let Some(base) = item.basename.clone() {
            by_basename.entry(base).or_default().push(item);
        } else {
            unnamed.push(item);
        }
    }
    let mut out = Vec::new();
    for group in by_session.into_values() {
        let (entries, recent) = select_best_codex_group(fs, dates, now_secs, group, partial);
        *recent_tokens = recent_tokens.saturating_add(recent);
        out.extend(entries);
    }
    for group in by_basename.into_values() {
        let (entries, recent) = select_best_codex_group(fs, dates, now_secs, group, partial);
        *recent_tokens = recent_tokens.saturating_add(recent);
        out.extend(entries);
    }
    for item in unnamed {
        let (entries, recent) = select_best_codex_group(fs, dates, now_secs, vec![item], partial);
        *recent_tokens = recent_tokens.saturating_add(recent);
        out.extend(entries);
    }
    out
}

struct ParsedCodexFile {
    session_id: Option<String>,
    has_session_meta: bool,
    fork_cutoff_nanos: Option<i128>,
    codex_items: Vec<CodexTimelineItem>,
    entries: Vec<SpendRollupEntry>,
}

fn codex_payload_has_parent_link(payload: &CodexPayload) -> bool {
    let has_non_empty = |opt: Option<&str>| opt.is_some_and(|s| !s.trim().is_empty());
    has_non_empty(payload.forked_from_id.as_deref())
        || has_non_empty(payload.parent_thread_id.as_deref())
        || payload
            .source
            .as_ref()
            .and_then(|s| s.get("subagent"))
            .and_then(|s| s.get("thread_spawn"))
            .and_then(|s| s.get("parent_thread_id"))
            .and_then(serde_json::Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
}

fn apply_codex_session_meta(
    ev_timestamp: Option<&str>,
    payload: &CodexPayload,
    has_session_meta: &mut bool,
    session_id: &mut Option<String>,
    fork_cutoff_nanos: &mut Option<i128>,
) {
    *has_session_meta = true;
    if let Some(id) = payload
        .id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        *session_id = Some(id.to_owned());
    }
    if codex_payload_has_parent_link(payload)
        && let Some(parsed_cutoff) = payload
            .timestamp
            .as_deref()
            .and_then(parse_rfc3339_nanos)
            .or_else(|| ev_timestamp.and_then(parse_rfc3339_nanos))
    {
        *fork_cutoff_nanos =
            Some(fork_cutoff_nanos.map_or(parsed_cutoff, |cur| cur.min(parsed_cutoff)));
    }
}

fn parse_codex_file(
    fs: &dyn FileSystem,
    file_path: &str,
    dates: &DateMapper,
) -> Result<ParsedCodexFile, FsError> {
    let data = collect_codex_file_data(fs, file_path, !is_archived_codex_path(file_path), 0)?;
    let (entries, _) =
        replay_codex_timeline(dates, None, data.fork_cutoff_nanos, data.items.clone());
    Ok(ParsedCodexFile {
        session_id: data.session_id,
        has_session_meta: data.has_session_meta,
        fork_cutoff_nanos: data.fork_cutoff_nanos,
        codex_items: data.items,
        entries,
    })
}

// --- 3. Google AI Ultra / Antigravity (`~/.gemini/antigravity-cli/brain/*/.system_generated/logs/transcript.jsonl`) ---

#[derive(Debug, Deserialize)]
struct AntigravityLine {
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_default_u64")]
    input_tokens: u64,
    #[serde(default, deserialize_with = "deserialize_null_default_u64")]
    cache_read_tokens: u64,
    #[serde(default, deserialize_with = "deserialize_null_default_u64")]
    output_tokens: u64,
}

fn collect_antigravity_files(
    fs: &dyn FileSystem,
    home: &str,
    cutoff_secs: u64,
    partial: &mut bool,
) -> Vec<CandidateFile> {
    let Some(brain_dir) =
        resolve_provider_dir_under(fs, home, &[".gemini", "antigravity-cli", "brain"], partial)
    else {
        return Vec::new();
    };
    let convs = match fs.list_dir(&brain_dir) {
        Ok(c) => c,
        Err(err) => {
            if is_read_failure(&err) {
                *partial = true;
            }
            return Vec::new();
        }
    };
    let mut found = Vec::new();
    for conv in convs {
        let conv_dir = join_path(&brain_dir, &[&conv]);
        if !is_real_dir_checked(fs, &conv_dir, partial) {
            continue;
        }
        let sysgen_dir = join_path(&conv_dir, &[".system_generated"]);
        if !is_real_dir_checked(fs, &sysgen_dir, partial) {
            continue;
        }
        let logs_dir = join_path(&sysgen_dir, &["logs"]);
        if !is_real_dir_checked(fs, &logs_dir, partial) {
            continue;
        }
        let log_path = join_path(&logs_dir, &["transcript.jsonl"]);
        push_candidate_if_recent(fs, log_path, None, cutoff_secs, &mut found, partial);
    }
    found.sort_by_key(|f| std::cmp::Reverse(f.mtime_secs));
    dedup_hardlinked_candidates(found)
}

fn replay_antigravity_events(
    dates: &DateMapper,
    events: &[CachedAntigravityEvent],
) -> Vec<SpendRollupEntry> {
    let mut bag = RollupBag::default();
    for ev in events {
        bag.add_with_estimated(
            dates.to_ymd(ev.ts_unix_secs),
            ev.model.clone(),
            "antigravity".to_owned(),
            ev.tokens,
            0,
            None,
            ev.ts_inferred,
        );
    }
    bag.into_entries(ProviderId::GoogleUltra)
}

fn parse_antigravity_file(
    fs: &dyn FileSystem,
    file_path: &str,
    dates: &DateMapper,
) -> Result<ParsedCachedFile, FsError> {
    let fallback_ts = fs.mtime_unix_secs(file_path).unwrap_or(0);
    let mut grouped: BTreeMap<(u64, bool, String), TokenCounts> = BTreeMap::new();

    fs.visit_lines_matching(
        file_path,
        &[
            "\"input_tokens\"",
            "\"output_tokens\"",
            "\"cache_read_tokens\"",
        ],
        &mut |raw| {
            let Ok(ev) = serde_json::from_str::<AntigravityLine>(raw) else {
                return;
            };
            let tokens = TokenCounts {
                input: ev.input_tokens,
                output: ev.output_tokens,
                cache_read: ev.cache_read_tokens,
                cache_write: 0,
                reasoning: 0,
            };
            if tokens.is_empty() {
                return;
            }
            let parsed_ts = ev.created_at.as_deref().and_then(parse_rfc3339_unix);
            let ts_inferred = parsed_ts.is_none();
            let ts = parsed_ts.unwrap_or(fallback_ts);
            let model = ev
                .model
                .filter(|m| !m.trim().is_empty())
                .unwrap_or_else(|| "unknown".to_owned());
            let slot = grouped.entry((ts, ts_inferred, model)).or_default();
            *slot = slot.saturating_add(tokens);
        },
    )?;

    let agy_events: Vec<CachedAntigravityEvent> = grouped
        .into_iter()
        .map(
            |((ts_unix_secs, ts_inferred, model), tokens)| CachedAntigravityEvent {
                ts_unix_secs,
                ts_inferred,
                model,
                tokens,
            },
        )
        .collect();
    let entries = replay_antigravity_events(dates, &agy_events);
    Ok(ParsedCachedFile {
        entries,
        cacheable: true,
        partial: false,
        agy_events,
        grok_project: None,
        grok_events: Vec::new(),
        copilot_project: None,
        copilot_events: Vec::new(),
        extra_events: Vec::new(),
    })
}

// --- 4. Grok Ultra (`~/.grok/sessions/*/*/updates.jsonl` + sibling `summary.json`) ---

#[derive(Debug, Deserialize)]
struct GrokSummary {
    #[serde(default)]
    info: Option<GrokSummaryInfo>,
}

#[derive(Debug, Deserialize)]
struct GrokSummaryInfo {
    #[serde(default)]
    cwd: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GrokUpdateLine {
    #[serde(default)]
    timestamp: Option<u64>,
    #[serde(default)]
    params: Option<GrokUpdateParams>,
}

#[derive(Debug, Deserialize)]
struct GrokUpdateParams {
    #[serde(default)]
    update: Option<GrokUpdateBody>,
}

#[derive(Debug, Deserialize)]
struct GrokUpdateBody {
    #[serde(default, rename = "sessionUpdate")]
    session_update: Option<String>,
    #[serde(default)]
    prompt_id: Option<String>,
    #[serde(default)]
    usage: Option<GrokUsageBody>,
}

#[derive(Debug, Deserialize)]
struct GrokUsageBody {
    #[serde(default, rename = "modelUsage")]
    model_usage: BTreeMap<String, GrokModelUsage>,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
struct GrokModelUsage {
    #[serde(
        default,
        rename = "inputTokens",
        deserialize_with = "deserialize_null_default_u64"
    )]
    input_tokens: u64,
    #[serde(
        default,
        rename = "outputTokens",
        deserialize_with = "deserialize_null_default_u64"
    )]
    output_tokens: u64,
    #[serde(
        default,
        rename = "cachedReadTokens",
        deserialize_with = "deserialize_null_default_u64"
    )]
    cached_read_tokens: u64,
    #[serde(
        default,
        rename = "cacheCreationTokens",
        deserialize_with = "deserialize_null_default_u64"
    )]
    cache_creation_tokens: u64,
    #[serde(
        default,
        rename = "reasoningTokens",
        deserialize_with = "deserialize_null_default_u64"
    )]
    reasoning_tokens: u64,
    #[serde(
        default,
        rename = "costUsdTicks",
        deserialize_with = "deserialize_null_default_u64"
    )]
    cost_usd_ticks: u64,
}

impl GrokModelUsage {
    fn to_tokens(self) -> TokenCounts {
        let cached = self.cached_read_tokens.min(self.input_tokens);
        let reason = self.reasoning_tokens.min(self.output_tokens);
        TokenCounts {
            input: self.input_tokens.saturating_sub(cached),
            output: self.output_tokens.saturating_sub(reason),
            cache_read: cached,
            cache_write: self.cache_creation_tokens,
            reasoning: reason,
        }
    }

    fn monotonic_delta_with_reclass(self, high_water: &mut Self) -> (TokenCounts, u64, u64, u128) {
        let prev_norm = high_water.to_tokens();
        let prev_ticks = high_water.cost_usd_ticks;
        high_water.input_tokens = high_water.input_tokens.max(self.input_tokens);
        high_water.cached_read_tokens = high_water.cached_read_tokens.max(self.cached_read_tokens);
        high_water.cache_creation_tokens = high_water
            .cache_creation_tokens
            .max(self.cache_creation_tokens);
        high_water.output_tokens = high_water.output_tokens.max(self.output_tokens);
        high_water.reasoning_tokens = high_water.reasoning_tokens.max(self.reasoning_tokens);
        high_water.cost_usd_ticks = high_water.cost_usd_ticks.max(self.cost_usd_ticks);
        let next_norm = high_water.to_tokens();
        let reclass_cache = prev_norm.input.saturating_sub(next_norm.input);
        let reclass_reason = prev_norm.output.saturating_sub(next_norm.output);
        let net_add = TokenCounts {
            input: next_norm.input.saturating_sub(prev_norm.input),
            output: next_norm.output.saturating_sub(prev_norm.output),
            cache_read: next_norm
                .cache_read
                .saturating_sub(prev_norm.cache_read)
                .saturating_sub(reclass_cache),
            cache_write: next_norm.cache_write.saturating_sub(prev_norm.cache_write),
            reasoning: next_norm
                .reasoning
                .saturating_sub(prev_norm.reasoning)
                .saturating_sub(reclass_reason),
        };
        let d_ticks = u128::from(high_water.cost_usd_ticks.saturating_sub(prev_ticks));
        (net_add, reclass_cache, reclass_reason, d_ticks)
    }
}

fn grok_summary_path(updates_path: &str) -> Option<String> {
    Path::new(updates_path)
        .parent()
        .map(|p| p.join("summary.json").to_string_lossy().into_owned())
}

fn collect_grok_files(
    fs: &dyn FileSystem,
    home: &str,
    cutoff_secs: u64,
    partial: &mut bool,
) -> Vec<CandidateFile> {
    let Some(sessions_dir) = resolve_provider_dir_under(fs, home, &[".grok", "sessions"], partial)
    else {
        return Vec::new();
    };
    let workspaces = match fs.list_dir(&sessions_dir) {
        Ok(w) => w,
        Err(err) => {
            if is_read_failure(&err) {
                *partial = true;
            }
            return Vec::new();
        }
    };
    let mut found = Vec::new();
    for ws in workspaces {
        let ws_dir = join_path(&sessions_dir, &[&ws]);
        if !is_real_dir_checked(fs, &ws_dir, partial) {
            continue;
        }
        let sessions = match fs.list_dir(&ws_dir) {
            Ok(s) => s,
            Err(err) => {
                if is_read_failure(&err) {
                    *partial = true;
                }
                continue;
            }
        };
        for sess in sessions {
            let sess_dir = join_path(&ws_dir, &[&sess]);
            if !is_real_dir_checked(fs, &sess_dir, partial) {
                continue;
            }
            let updates_path = join_path(&sess_dir, &["updates.jsonl"]);
            let summary_path = join_path(&sess_dir, &["summary.json"]);
            push_candidate_if_recent(
                fs,
                updates_path,
                Some(&summary_path),
                cutoff_secs,
                &mut found,
                partial,
            );
        }
    }
    found.sort_by_key(|f| std::cmp::Reverse(f.mtime_secs));
    dedup_hardlinked_candidates(found)
}

fn grok_project_for_updates(fs: &dyn FileSystem, updates_path: &str) -> (String, bool, bool) {
    let Some(sp) = grok_summary_path(updates_path) else {
        return (UNATTRIBUTED_PROJECT.to_owned(), true, false);
    };
    match fs.read_regular_bytes_bounded(&sp, GROK_SUMMARY_MAX_BYTES) {
        Ok((bytes, truncated)) => {
            if !truncated
                && let Ok(parsed) = serde_json::from_slice::<GrokSummary>(&bytes)
                && let Some(cwd) = parsed
                    .info
                    .and_then(|i| i.cwd)
                    .as_deref()
                    .and_then(path_basename)
            {
                (cwd, true, false)
            } else {
                (UNATTRIBUTED_PROJECT.to_owned(), true, false)
            }
        }
        Err(FsError::NotFound(_)) => (UNATTRIBUTED_PROJECT.to_owned(), true, false),
        Err(err) => (
            UNATTRIBUTED_PROJECT.to_owned(),
            false,
            is_read_failure(&err),
        ),
    }
}

const fn min_counts(a: TokenCounts, b: TokenCounts) -> TokenCounts {
    TokenCounts {
        input: if a.input < b.input { a.input } else { b.input },
        output: if a.output < b.output {
            a.output
        } else {
            b.output
        },
        cache_read: if a.cache_read < b.cache_read {
            a.cache_read
        } else {
            b.cache_read
        },
        cache_write: if a.cache_write < b.cache_write {
            a.cache_write
        } else {
            b.cache_write
        },
        reasoning: if a.reasoning < b.reasoning {
            a.reasoning
        } else {
            b.reasoning
        },
    }
}

struct GrokPricedTurn {
    seq: u64,
    unmatched_tok: TokenCounts,
    unmatched_ticks: u128,
    matched_any_settled: bool,
    matched_any_pending: bool,
    max_matched_pending_seq: Option<u64>,
    min_reconciled_cost_only_seq: Option<u64>,
    matched_settlement_seqs: Vec<u64>,
}

#[derive(Default)]
struct GrokTurnDay {
    priced_tok: TokenCounts,
    priced_ticks: u128,
    priced_turns: Vec<GrokPricedTurn>,
    cost_only_turns: Vec<(u64, u128)>,
    tickless_turns: Vec<(u64, TokenCounts)>,
}

struct GrokCumRow {
    seq: u64,
    date: String,
    tok: TokenCounts,
    ticks: u128,
    settled: bool,
    originally_cost_only: bool,
    covered_by_explicit_cost: bool,
    settlement_seq: Option<u64>,
}

type GrokModelRows = BTreeMap<String, Vec<GrokCumRow>>;

struct GrokReconcileCtx<'a> {
    model: &'a str,
    project: &'a str,
    bag: &'a mut RollupBag,
    reported_by_date: &'a mut BTreeMap<String, (TokenCounts, u128)>,
}

/// Streams cumulative `usage_update` deltas in chronological order so each completion matches
/// its nearest cumulative delta instead of consuming unrelated earlier settled history.
#[derive(Default)]
struct GrokCumulativeAcc {
    prev: HashMap<String, GrokModelUsage>,
    pending: BTreeMap<String, Vec<(u64, String, TokenCounts)>>,
    settled: BTreeMap<String, Vec<GrokCumRow>>,
}

fn reclassify_bucket(tok: &mut TokenCounts, cache_left: &mut u64, reason_left: &mut u64) {
    let move_cache = (*cache_left).min(tok.input);
    if move_cache > 0 {
        tok.input = tok.input.saturating_sub(move_cache);
        tok.cache_read = tok.cache_read.saturating_add(move_cache);
        *cache_left = cache_left.saturating_sub(move_cache);
    }
    let move_reason = (*reason_left).min(tok.output);
    if move_reason > 0 {
        tok.output = tok.output.saturating_sub(move_reason);
        tok.reasoning = tok.reasoning.saturating_add(move_reason);
        *reason_left = reason_left.saturating_sub(move_reason);
    }
}

impl GrokCumulativeAcc {
    fn apply_reclass(&mut self, model: &str, mut cache_left: u64, mut reason_left: u64) {
        if cache_left == 0 && reason_left == 0 {
            return;
        }
        if let Some(chunks) = self.pending.get_mut(model) {
            for (_, _, tok) in chunks.iter_mut().rev() {
                reclassify_bucket(tok, &mut cache_left, &mut reason_left);
                if cache_left == 0 && reason_left == 0 {
                    return;
                }
            }
        }
        if let Some(rows) = self.settled.get_mut(model) {
            for row in rows.iter_mut().rev() {
                reclassify_bucket(&mut row.tok, &mut cache_left, &mut reason_left);
                if cache_left == 0 && reason_left == 0 {
                    return;
                }
            }
        }
    }

    fn record(&mut self, seq: u64, date: &str, model: String, cur: GrokModelUsage) {
        let hw = self.prev.entry(model.clone()).or_default();
        let (tokens, reclass_cache, reclass_reason, ticks) = cur.monotonic_delta_with_reclass(hw);
        self.apply_reclass(&model, reclass_cache, reclass_reason);
        if tokens.is_empty() && ticks == 0 {
            return;
        }
        if !tokens.is_empty() {
            self.pending
                .entry(model.clone())
                .or_default()
                .push((seq, date.to_owned(), tokens));
        }
        if ticks == 0 {
            return;
        }
        let pending_chunks: Vec<(u64, String, TokenCounts)> = self
            .pending
            .remove(&model)
            .map_or_default(|v| v.into_iter().filter(|(_, _, t)| !t.is_empty()).collect());
        if pending_chunks.is_empty() {
            self.settled.entry(model).or_default().push(GrokCumRow {
                seq,
                date: date.to_owned(),
                tok: TokenCounts::default(),
                ticks,
                settled: true,
                originally_cost_only: true,
                covered_by_explicit_cost: false,
                settlement_seq: Some(seq),
            });
            return;
        }
        let total_tok: u128 = pending_chunks.iter().fold(0_u128, |acc, (_, _, t)| {
            acc.saturating_add(u128::from(t.total()))
        });
        let mut left_ticks = ticks;
        let last_idx = pending_chunks.len().saturating_sub(1);
        let out = self.settled.entry(model).or_default();
        for (idx, (chunk_seq, d, tok)) in pending_chunks.into_iter().enumerate() {
            let share = if idx == last_idx || total_tok == 0 {
                left_ticks
            } else {
                let s = ticks.saturating_mul(u128::from(tok.total())) / total_tok;
                let clamped = s.min(left_ticks);
                left_ticks = left_ticks.saturating_sub(clamped);
                clamped
            };
            out.push(GrokCumRow {
                seq: chunk_seq,
                date: d,
                tok,
                ticks: share,
                settled: true,
                originally_cost_only: false,
                covered_by_explicit_cost: false,
                settlement_seq: Some(seq),
            });
        }
    }

    fn into_model_rows(self) -> GrokModelRows {
        let mut by_model: GrokModelRows = BTreeMap::new();
        for (model, rows) in self.settled {
            by_model.entry(model).or_default().extend(rows);
        }
        for (model, chunks) in self.pending {
            let entry = by_model.entry(model).or_default();
            for (seq, date, tok) in chunks {
                entry.push(GrokCumRow {
                    seq,
                    date,
                    tok,
                    ticks: 0,
                    settled: false,
                    originally_cost_only: false,
                    covered_by_explicit_cost: false,
                    settlement_seq: None,
                });
            }
        }
        for rows in by_model.values_mut() {
            rows.sort_by_key(|r| r.seq);
        }
        by_model
    }
}

fn take_conserved_pair(a: &mut u64, b: &mut u64) -> u64 {
    let taken = (*a).min(*b);
    *a = a.saturating_sub(taken);
    *b = b.saturating_sub(taken);
    taken
}

fn take_conserved_overlap_shifts(
    turn_tok: &mut TokenCounts,
    cum_tok: &mut TokenCounts,
) -> (u64, u64, u64, u64) {
    let in_to_cr = take_conserved_pair(&mut turn_tok.input, &mut cum_tok.cache_read);
    let cr_to_in = take_conserved_pair(&mut turn_tok.cache_read, &mut cum_tok.input);
    let out_to_rs = take_conserved_pair(&mut turn_tok.output, &mut cum_tok.reasoning);
    let rs_to_out = take_conserved_pair(&mut turn_tok.reasoning, &mut cum_tok.output);
    (in_to_cr, cr_to_in, out_to_rs, rs_to_out)
}

fn take_conserved_overlap_counts(
    turn_tok: &mut TokenCounts,
    cum_tok: &mut TokenCounts,
) -> TokenCounts {
    let (in_to_cr, cr_to_in, out_to_rs, rs_to_out) =
        take_conserved_overlap_shifts(turn_tok, cum_tok);
    TokenCounts {
        input: cr_to_in,
        output: rs_to_out,
        cache_read: in_to_cr,
        cache_write: 0,
        reasoning: out_to_rs,
    }
}

fn apply_shifts_to_priced_tok(
    priced_tok: &mut TokenCounts,
    (in_to_cr, cr_to_in, out_to_rs, rs_to_out): (u64, u64, u64, u64),
) {
    let mv_ic = in_to_cr.min(priced_tok.input);
    priced_tok.input = priced_tok.input.saturating_sub(mv_ic);
    priced_tok.cache_read = priced_tok.cache_read.saturating_add(mv_ic);
    let mv_ci = cr_to_in.min(priced_tok.cache_read);
    priced_tok.cache_read = priced_tok.cache_read.saturating_sub(mv_ci);
    priced_tok.input = priced_tok.input.saturating_add(mv_ci);
    let mv_or = out_to_rs.min(priced_tok.output);
    priced_tok.output = priced_tok.output.saturating_sub(mv_or);
    priced_tok.reasoning = priced_tok.reasoning.saturating_add(mv_or);
    let mv_ro = rs_to_out.min(priced_tok.reasoning);
    priced_tok.reasoning = priced_tok.reasoning.saturating_sub(mv_ro);
    priced_tok.output = priced_tok.output.saturating_add(mv_ro);
}

fn priced_turn_candidate_indices(
    cum_rows: &[GrokCumRow],
    turn_date: &str,
    turn_seq: u64,
) -> Vec<usize> {
    let mut same_pending_before: Vec<usize> = Vec::new();
    let mut same_pending_after: Vec<usize> = Vec::new();
    let mut same_settled_before: Vec<usize> = Vec::new();
    let mut same_settled_after: Vec<usize> = Vec::new();
    let mut cross_after: Vec<usize> = Vec::new();
    let mut cross_before: Vec<usize> = Vec::new();
    for (i, r) in cum_rows.iter().enumerate() {
        if r.date == turn_date {
            match (r.settled, r.seq <= turn_seq) {
                (false, true) => same_pending_before.push(i),
                (false, false) => same_pending_after.push(i),
                (true, true) => same_settled_before.push(i),
                (true, false) => same_settled_after.push(i),
            }
        } else if r.date.as_str() > turn_date {
            cross_after.push(i);
        } else {
            cross_before.push(i);
        }
    }
    same_pending_before.sort_by_key(|&i| std::cmp::Reverse(cum_rows[i].seq));
    same_pending_after.sort_by_key(|&i| cum_rows[i].seq);
    same_settled_before.sort_by_key(|&i| std::cmp::Reverse(cum_rows[i].seq));
    same_settled_after.sort_by_key(|&i| cum_rows[i].seq);
    cross_after.sort_by(|&a, &b| {
        cum_rows[a]
            .date
            .cmp(&cum_rows[b].date)
            .then_with(|| cum_rows[a].seq.cmp(&cum_rows[b].seq))
    });
    cross_before.sort_by(|&a, &b| {
        cum_rows[b]
            .date
            .cmp(&cum_rows[a].date)
            .then_with(|| cum_rows[b].seq.cmp(&cum_rows[a].seq))
    });
    same_pending_before
        .into_iter()
        .chain(same_pending_after)
        .chain(same_settled_before)
        .chain(same_settled_after)
        .chain(cross_after)
        .chain(cross_before)
        .collect()
}

fn has_later_same_day_pending(cum_rows: &[GrokCumRow], idx: usize) -> bool {
    let row = &cum_rows[idx];
    cum_rows
        .iter()
        .any(|r| !r.settled && !r.tok.is_empty() && r.date == row.date && r.seq > row.seq)
}

fn can_reconcile_residual_ticks(
    turn_date: &str,
    pt: &GrokPricedTurn,
    cum: &GrokCumRow,
    has_later_pending: bool,
) -> bool {
    if !cum.settled || cum.ticks == 0 || pt.unmatched_ticks == 0 {
        return false;
    }
    if cum.date == turn_date && cum.tok.is_empty() {
        return pt.matched_any_settled
            || pt.matched_any_pending
            || !(cum.originally_cost_only && has_later_pending);
    }
    if !pt.unmatched_tok.is_empty() {
        return false;
    }
    if cum.originally_cost_only {
        if pt.matched_any_settled && !pt.matched_any_pending {
            cum.date.as_str() >= turn_date || cum.ticks == pt.unmatched_ticks
        } else if pt.matched_any_settled || pt.matched_any_pending {
            // Cross-day originally cost-only rows require exact tick equality so unrelated
            // earlier-day adjustments are never drained by pending-only or mixed completions.
            cum.ticks == pt.unmatched_ticks
        } else {
            false
        }
    } else {
        pt.matched_any_settled
            && !pt.matched_any_pending
            && cum
                .settlement_seq
                .is_some_and(|s| pt.matched_settlement_seqs.contains(&s))
    }
}

fn match_priced_turn_against_row(
    priced_tok: &mut TokenCounts,
    pt: &mut GrokPricedTurn,
    cum: &mut GrokCumRow,
) {
    let take_tok = min_counts(pt.unmatched_tok, cum.tok);
    let mut matched = if take_tok.is_empty() {
        false
    } else {
        pt.unmatched_tok = sub_counts(pt.unmatched_tok, take_tok);
        cum.tok = sub_counts(cum.tok, take_tok);
        true
    };
    let shifts = take_conserved_overlap_shifts(&mut pt.unmatched_tok, &mut cum.tok);
    if shifts != (0, 0, 0, 0) {
        apply_shifts_to_priced_tok(priced_tok, shifts);
        matched = true;
    }
    if matched {
        if cum.settled {
            pt.matched_any_settled = true;
            if let Some(s) = cum.settlement_seq
                && !pt.matched_settlement_seqs.contains(&s)
            {
                pt.matched_settlement_seqs.push(s);
            }
        } else {
            pt.matched_any_pending = true;
            pt.max_matched_pending_seq = Some(
                pt.max_matched_pending_seq
                    .map_or(cum.seq, |cur| cur.max(cum.seq)),
            );
        }
        let take_ticks = pt.unmatched_ticks.min(cum.ticks);
        pt.unmatched_ticks = pt.unmatched_ticks.saturating_sub(take_ticks);
        cum.ticks = cum.ticks.saturating_sub(take_ticks);
    }
}

const RESIDUAL_TURN_TIERS: [(bool, bool, bool); 5] = [
    (true, true, true),    // fully token-matched, settled-backed
    (true, false, true),   // fully token-matched, pending-only
    (false, true, true),   // partially token-matched, settled-backed
    (false, false, true),  // partially token-matched, pending-only
    (false, false, false), // unmatched token-bearing (same-day tokenless only when allowed)
];

fn reconcile_residual_explicit_ticks_with_cum_row(
    turn_date: &str,
    turn: &mut GrokTurnDay,
    cum: &mut GrokCumRow,
    has_later_pending: bool,
) {
    if !cum.settled {
        return;
    }
    // Reconcile cost-only completions first, then priced completions by match strength.
    let mut took_cost_only = false;
    for (_, cost_ticks) in &mut turn.cost_only_turns {
        if *cost_ticks == 0 || cum.ticks == 0 {
            continue;
        }
        let take = (*cost_ticks).min(cum.ticks);
        *cost_ticks = cost_ticks.saturating_sub(take);
        cum.ticks = cum.ticks.saturating_sub(take);
        took_cost_only = true;
    }
    if cum.originally_cost_only && took_cost_only {
        cum.covered_by_explicit_cost = true;
    }
    for (want_empty_tok, want_settled, want_matched) in RESIDUAL_TURN_TIERS {
        for pt in &mut turn.priced_turns {
            let is_matched = pt.matched_any_settled || pt.matched_any_pending;
            if pt.unmatched_tok.is_empty() == want_empty_tok
                && pt.matched_any_settled == want_settled
                && is_matched == want_matched
                && can_reconcile_residual_ticks(turn_date, pt, cum, has_later_pending)
            {
                let take_leftover = pt.unmatched_ticks.min(cum.ticks);
                pt.unmatched_ticks = pt.unmatched_ticks.saturating_sub(take_leftover);
                cum.ticks = cum.ticks.saturating_sub(take_leftover);
                if take_leftover > 0 && cum.originally_cost_only && cum.date == turn_date {
                    pt.min_reconciled_cost_only_seq = Some(
                        pt.min_reconciled_cost_only_seq
                            .map_or(cum.seq, |cur| cur.min(cum.seq)),
                    );
                }
            }
        }
    }
}

fn reconcile_tickless_turn_with_cum_row(
    ctx: &mut GrokReconcileCtx<'_>,
    turn_date: &str,
    turn_tok: &mut TokenCounts,
    cum: &mut GrokCumRow,
) {
    let row_total = u128::from(cum.tok.total());
    let exact = min_counts(*turn_tok, cum.tok);
    if !exact.is_empty() {
        *turn_tok = sub_counts(*turn_tok, exact);
        cum.tok = sub_counts(cum.tok, exact);
    }
    let shifted = take_conserved_overlap_counts(turn_tok, &mut cum.tok);
    let overlap = exact.saturating_add(shifted);
    if overlap.is_empty() {
        return;
    }
    let overlap_total = u128::from(overlap.total());
    if cum.settled {
        let share = if overlap_total == row_total {
            cum.ticks
        } else {
            cum.ticks
                .saturating_mul(overlap_total)
                .checked_div(row_total)
                .unwrap_or(0)
                .min(cum.ticks)
        };
        cum.ticks = cum.ticks.saturating_sub(share);
        let slot = ctx
            .reported_by_date
            .entry(turn_date.to_owned())
            .or_default();
        slot.0 = slot.0.saturating_add(overlap);
        slot.1 = slot.1.saturating_add(share);
    } else {
        ctx.bag.add(
            turn_date.to_owned(),
            ctx.model.to_owned(),
            ctx.project.to_owned(),
            overlap,
            0,
            None,
        );
    }
}

fn cross_date_cum_indices(
    cum_rows: &[GrokCumRow],
    turn_date: &str,
    want_after: bool,
    want_settled: bool,
) -> Vec<usize> {
    let mut indices: Vec<usize> = cum_rows
        .iter()
        .enumerate()
        .filter_map(|(idx, row)| {
            let is_after = row.date.as_str() >= turn_date;
            (is_after == want_after && row.settled == want_settled).then_some(idx)
        })
        .collect();
    if !want_after {
        indices.reverse();
    }
    indices
}

const CROSS_DATE_PRIORITY: [(bool, bool); 4] =
    [(true, true), (true, false), (false, true), (false, false)];

fn is_full_exact_or_conserved_match(mut a: TokenCounts, mut b: TokenCounts) -> bool {
    let exact = min_counts(a, b);
    a = sub_counts(a, exact);
    b = sub_counts(b, exact);
    let _ = take_conserved_overlap_shifts(&mut a, &mut b);
    a.is_empty() && b.is_empty()
}

fn same_day_pending_before_indices(
    cum_rows: &[GrokCumRow],
    turn_date: &str,
    turn_seq: u64,
) -> Vec<usize> {
    let mut indices: Vec<usize> = cum_rows
        .iter()
        .enumerate()
        .filter_map(|(i, r)| (!r.settled && r.date == turn_date && r.seq <= turn_seq).then_some(i))
        .collect();
    indices.sort_by_key(|&i| std::cmp::Reverse(cum_rows[i].seq));
    indices
}

#[derive(Clone, Copy)]
enum SettledScope {
    SameDayBefore,
    SameDayAfter,
    CrossDayAfter,
    CrossDayBefore,
}

fn exact_tick_settled_index(
    cum_rows: &[GrokCumRow],
    turn_date: &str,
    pt: &GrokPricedTurn,
    scope: SettledScope,
) -> Option<usize> {
    let matches = cum_rows.iter().enumerate().filter(|(_, r)| {
        let in_scope = match scope {
            SettledScope::SameDayBefore => r.date == turn_date && r.seq <= pt.seq,
            SettledScope::SameDayAfter => r.date == turn_date && r.seq > pt.seq,
            SettledScope::CrossDayAfter => r.date.as_str() > turn_date,
            SettledScope::CrossDayBefore => r.date.as_str() < turn_date,
        };
        in_scope
            && r.settled
            && r.ticks > 0
            && r.ticks == pt.unmatched_ticks
            && is_full_exact_or_conserved_match(pt.unmatched_tok, r.tok)
    });
    match scope {
        SettledScope::SameDayBefore => matches.max_by_key(|(_, r)| r.seq),
        SettledScope::SameDayAfter => matches.min_by_key(|(_, r)| r.seq),
        SettledScope::CrossDayAfter => {
            matches.min_by(|(_, a), (_, b)| a.date.cmp(&b.date).then_with(|| a.seq.cmp(&b.seq)))
        }
        SettledScope::CrossDayBefore => {
            matches.max_by(|(_, a), (_, b)| a.date.cmp(&b.date).then_with(|| a.seq.cmp(&b.seq)))
        }
    }
    .map(|(i, _)| i)
}

fn row_proximity_key<'a>(r: &'a GrokCumRow, turn_date: &str, turn_seq: u64) -> (u8, &'a str, u64) {
    if r.date == turn_date {
        if r.seq <= turn_seq {
            (0, "", u64::MAX.saturating_sub(r.seq))
        } else {
            (1, "", r.seq)
        }
    } else if r.date.as_str() > turn_date {
        (2, r.date.as_str(), r.seq)
    } else {
        // Earlier dates prefer closest date descending, then closest seq descending.
        (3, r.date.as_str(), u64::MAX.saturating_sub(r.seq))
    }
}

fn cmp_row_proximity(
    a: &GrokCumRow,
    b: &GrokCumRow,
    turn_date: &str,
    turn_seq: u64,
) -> std::cmp::Ordering {
    let ka = row_proximity_key(a, turn_date, turn_seq);
    let kb = row_proximity_key(b, turn_date, turn_seq);
    ka.0.cmp(&kb.0)
        .then_with(|| {
            if ka.0 == 3 {
                kb.1.cmp(ka.1)
            } else {
                ka.1.cmp(kb.1)
            }
        })
        .then_with(|| ka.2.cmp(&kb.2))
}

fn all_pending_indices_by_proximity(
    cum_rows: &[GrokCumRow],
    turn_date: &str,
    turn_seq: u64,
) -> Vec<usize> {
    let mut indices: Vec<usize> = cum_rows
        .iter()
        .enumerate()
        .filter_map(|(i, r)| (!r.settled).then_some(i))
        .collect();
    indices.sort_by(|&a, &b| cmp_row_proximity(&cum_rows[a], &cum_rows[b], turn_date, turn_seq));
    indices
}

fn all_settled_indices_by_ticks_desc(
    cum_rows: &[GrokCumRow],
    turn_date: &str,
    pt: &GrokPricedTurn,
) -> Vec<usize> {
    let mut indices: Vec<usize> = cum_rows
        .iter()
        .enumerate()
        .filter_map(|(i, r)| r.settled.then_some(i))
        .collect();
    indices.sort_by(|&a, &b| {
        let ra = &cum_rows[a];
        let rb = &cum_rows[b];
        let a_cross = ra.date != turn_date;
        let b_cross = rb.date != turn_date;
        let a_partial = !is_full_exact_or_conserved_match(pt.unmatched_tok, ra.tok);
        let b_partial = !is_full_exact_or_conserved_match(pt.unmatched_tok, rb.tok);
        a_cross
            .cmp(&b_cross)
            .then_with(|| a_partial.cmp(&b_partial))
            .then_with(|| rb.ticks.cmp(&ra.ticks))
            .then_with(|| cmp_row_proximity(ra, rb, turn_date, pt.seq))
    });
    indices
}

fn reconcile_grok_global_nonexact(
    model_turns: &mut BTreeMap<String, GrokTurnDay>,
    cum_rows: &mut [GrokCumRow],
) {
    let mut entries: Vec<(String, usize, u128, u64)> = Vec::new();
    for (date, turn) in model_turns.iter() {
        for (idx, pt) in turn.priced_turns.iter().enumerate() {
            if !pt.unmatched_tok.is_empty() {
                entries.push((date.clone(), idx, pt.unmatched_ticks, pt.seq));
            }
        }
    }
    // Lowest-cost turns globally claim pending rows first (proximity breaks ties).
    entries.sort_by(|a, b| {
        a.2.cmp(&b.2)
            .then_with(|| a.0.cmp(&b.0))
            .then_with(|| a.3.cmp(&b.3))
    });
    for (date, turn_idx, _, _) in &entries {
        if let Some(turn) = model_turns.get_mut(date) {
            let pt = &mut turn.priced_turns[*turn_idx];
            if !pt.unmatched_tok.is_empty() {
                for idx in all_pending_indices_by_proximity(cum_rows, date, pt.seq) {
                    match_priced_turn_against_row(&mut turn.priced_tok, pt, &mut cum_rows[idx]);
                }
            }
        }
    }
    // Highest-cost turns globally absorb highest-tick settled rows (proximity breaks ties).
    entries.sort_by(|a, b| {
        b.2.cmp(&a.2)
            .then_with(|| a.0.cmp(&b.0))
            .then_with(|| a.3.cmp(&b.3))
    });
    for (date, turn_idx, _, _) in entries {
        if let Some(turn) = model_turns.get_mut(&date) {
            let pt = &mut turn.priced_turns[turn_idx];
            if !pt.unmatched_tok.is_empty() {
                for idx in all_settled_indices_by_ticks_desc(cum_rows, &date, pt) {
                    match_priced_turn_against_row(&mut turn.priced_tok, pt, &mut cum_rows[idx]);
                }
            }
        }
    }
}

fn reserve_exact_cost_only_completions_same_day(
    model_turns: &mut BTreeMap<String, GrokTurnDay>,
    cum_rows: &mut [GrokCumRow],
) {
    for row in cum_rows.iter_mut() {
        if !row.settled || !row.originally_cost_only || row.ticks == 0 {
            continue;
        }
        let target_ticks = row.ticks;
        let row_seq = row.seq;
        let Some(turn) = model_turns.get_mut(&row.date) else {
            continue;
        };
        let best_idx = turn
            .cost_only_turns
            .iter()
            .enumerate()
            .filter(|(_, (_, ticks))| *ticks == target_ticks)
            .min_by_key(|(_, (c_seq, _))| {
                if *c_seq >= row_seq {
                    (0_u8, *c_seq)
                } else {
                    (1_u8, u64::MAX.saturating_sub(*c_seq))
                }
            })
            .map(|(idx, _)| idx);
        if let Some(idx) = best_idx {
            turn.cost_only_turns[idx].1 = 0;
            row.ticks = 0;
            row.covered_by_explicit_cost = true;
            continue;
        }
        let sum_cost_only = turn
            .cost_only_turns
            .iter()
            .fold(0_u128, |acc, (_, t)| acc.saturating_add(*t));
        if sum_cost_only == target_ticks {
            for (_, t) in &mut turn.cost_only_turns {
                *t = 0;
            }
            row.ticks = 0;
            row.covered_by_explicit_cost = true;
        }
    }
}

fn reserve_exact_tokenless_same_day(
    model_turns: &mut BTreeMap<String, GrokTurnDay>,
    cum_rows: &mut [GrokCumRow],
) {
    // Pass 0: reserve exact-tick same-day originally cost-only rows for cost-only completions
    // ahead of coincidentally equal priced completions.
    reserve_exact_cost_only_completions_same_day(model_turns, cum_rows);
    // Pass 1: reserve exact-tick same-day tokenless settled rows for unmatched priced
    // completions before cost-only completions greedily split those rows.
    for idx in 0..cum_rows.len() {
        let has_later_pending = has_later_same_day_pending(cum_rows, idx);
        let row = &mut cum_rows[idx];
        if !row.settled || !row.tok.is_empty() || row.ticks == 0 {
            continue;
        }
        if row.originally_cost_only && has_later_pending {
            continue;
        }
        let target_ticks = row.ticks;
        if let Some(turn) = model_turns.get_mut(&row.date) {
            for pt in &mut turn.priced_turns {
                if !pt.matched_any_settled
                    && !pt.matched_any_pending
                    && pt.unmatched_ticks == target_ticks
                {
                    pt.unmatched_ticks = 0;
                    row.ticks = 0;
                    break;
                }
            }
        }
    }
    // Pass 2: reserve exact-tick same-day tokenless settled rows for eligible matched
    // priced completions (fully token-matched first, then partial), unless an unreconciled
    // same-day cost-only completion still has priority in Phase A2.
    for want_fully_matched in [true, false] {
        for idx in 0..cum_rows.len() {
            let has_later_pending = has_later_same_day_pending(cum_rows, idx);
            let row = &mut cum_rows[idx];
            if !row.settled || !row.tok.is_empty() || row.ticks == 0 {
                continue;
            }
            let target_ticks = row.ticks;
            let row_date = row.date.clone();
            if let Some(turn) = model_turns.get_mut(&row_date) {
                if turn.cost_only_turns.iter().any(|(_, t)| *t > 0) {
                    continue;
                }
                for pt in &mut turn.priced_turns {
                    if pt.unmatched_tok.is_empty() == want_fully_matched
                        && pt.unmatched_ticks == target_ticks
                        && can_reconcile_residual_ticks(&row_date, pt, row, has_later_pending)
                    {
                        pt.unmatched_ticks = 0;
                        row.ticks = 0;
                        break;
                    }
                }
            }
        }
    }
}

fn reconcile_shifted_pre_token_cost_same_day(
    model_turns: &mut BTreeMap<String, GrokTurnDay>,
    cum_rows: &mut [GrokCumRow],
) {
    for (turn_date, turn) in model_turns.iter_mut() {
        for want_empty_tok in [true, false] {
            for pt in &mut turn.priced_turns {
                if pt.unmatched_tok.is_empty() != want_empty_tok
                    || pt.unmatched_ticks == 0
                    || !pt.matched_any_pending
                    || pt.matched_any_settled
                {
                    continue;
                }
                let (Some(cost_only_seq), Some(max_pending_seq)) =
                    (pt.min_reconciled_cost_only_seq, pt.max_matched_pending_seq)
                else {
                    continue;
                };
                for cum in cum_rows.iter_mut().rev() {
                    if cum.settled
                        && cum.date == *turn_date
                        && cum.ticks > 0
                        && cum.seq > cost_only_seq
                        && cum.seq < max_pending_seq
                    {
                        let take = pt.unmatched_ticks.min(cum.ticks);
                        pt.unmatched_ticks = pt.unmatched_ticks.saturating_sub(take);
                        cum.ticks = cum.ticks.saturating_sub(take);
                        if pt.unmatched_ticks == 0 {
                            break;
                        }
                    }
                }
            }
        }
    }
}

fn reconcile_shifted_pre_token_cost_cross_day(
    model_turns: &mut BTreeMap<String, GrokTurnDay>,
    cum_rows: &mut [GrokCumRow],
) {
    for (turn_date, turn) in model_turns.iter_mut() {
        for pt in &mut turn.priced_turns {
            if !pt.unmatched_tok.is_empty()
                || pt.unmatched_ticks == 0
                || !pt.matched_any_pending
                || pt.matched_any_settled
            {
                continue;
            }
            let Some(max_pending_seq) = pt.max_matched_pending_seq else {
                continue;
            };
            let mut sum = 0_u128;
            let mut span = Vec::new();
            let mut matched = false;
            let mut has_depleted = false;
            let mut seen_orig_cost_only = false;
            let mut anchor_date: Option<&str> = None;
            for idx in (0..cum_rows.len()).rev() {
                let cum = &cum_rows[idx];
                if cum.seq >= max_pending_seq {
                    continue;
                }
                if cum.tok.is_empty() && cum.ticks == 0 {
                    continue;
                }
                if !cum.settled || !cum.tok.is_empty() || cum.date.as_str() >= turn_date.as_str() {
                    break;
                }
                if let Some(date) = anchor_date {
                    if cum.date.as_str() != date {
                        break;
                    }
                } else {
                    anchor_date = Some(cum.date.as_str());
                }
                if cum.originally_cost_only {
                    if !has_depleted {
                        break;
                    }
                    seen_orig_cost_only = true;
                    sum = sum.saturating_add(cum.ticks);
                    span.push(idx);
                    if sum == pt.unmatched_ticks {
                        matched = true;
                        break;
                    }
                    if sum > pt.unmatched_ticks {
                        break;
                    }
                } else {
                    if seen_orig_cost_only {
                        break;
                    }
                    has_depleted = true;
                    sum = sum.saturating_add(cum.ticks);
                    if sum >= pt.unmatched_ticks {
                        break;
                    }
                    span.push(idx);
                }
            }
            if matched {
                for idx in span {
                    cum_rows[idx].ticks = 0;
                }
                pt.unmatched_ticks = 0;
            }
        }
    }
}

fn reconcile_grok_explicit_phases(
    model_turns: &mut BTreeMap<String, GrokTurnDay>,
    cum_rows: &mut [GrokCumRow],
) {
    // Phase A1a: reserve same-day preceding pending deltas for the completions that follow them.
    for (turn_date, turn) in model_turns.iter_mut() {
        let mut priced_turns = std::mem::take(&mut turn.priced_turns);
        for pt in &mut priced_turns {
            if pt.unmatched_tok.is_empty() && pt.unmatched_ticks == 0 {
                continue;
            }
            for idx in same_day_pending_before_indices(cum_rows, turn_date, pt.seq) {
                match_priced_turn_against_row(&mut turn.priced_tok, pt, &mut cum_rows[idx]);
            }
        }
        turn.priced_turns = priced_turns;
    }

    // Phase A1b: reserve exact-token/exact-tick settled rows before generic delayed pending matching.
    for scope in [
        SettledScope::SameDayBefore,
        SettledScope::SameDayAfter,
        SettledScope::CrossDayAfter,
        SettledScope::CrossDayBefore,
    ] {
        for (turn_date, turn) in model_turns.iter_mut() {
            let mut priced_turns = std::mem::take(&mut turn.priced_turns);
            for pt in &mut priced_turns {
                if pt.matched_any_pending
                    || pt.matched_any_settled
                    || (pt.unmatched_tok.is_empty() && pt.unmatched_ticks == 0)
                {
                    continue;
                }
                if let Some(idx) = exact_tick_settled_index(cum_rows, turn_date, pt, scope) {
                    match_priced_turn_against_row(&mut turn.priced_tok, pt, &mut cum_rows[idx]);
                }
            }
            turn.priced_turns = priced_turns;
        }
    }

    // Phase A1c: global rearrangement-optimal non-exact pairing across all dates.
    reconcile_grok_global_nonexact(model_turns, cum_rows);

    // Phase A2a: reserve exact-tick same-day tokenless settled rows before greedy residual
    // tick allocation can split them across unrelated turns.
    reserve_exact_tokenless_same_day(model_turns, cum_rows);

    // Phase A2: reconcile residual explicit ticks (cost-only and priced turns) against residual
    // settled ticks across all dates before tickless completions run.
    for idx in 0..cum_rows.len() {
        let has_later_pending = has_later_same_day_pending(cum_rows, idx);
        let row_date = cum_rows[idx].date.clone();
        if let Some(turn) = model_turns.get_mut(&row_date) {
            reconcile_residual_explicit_ticks_with_cum_row(
                &row_date,
                turn,
                &mut cum_rows[idx],
                has_later_pending,
            );
        }
    }
    for (turn_date, turn) in model_turns.iter_mut() {
        for (want_after, want_settled) in CROSS_DATE_PRIORITY {
            for idx in cross_date_cum_indices(cum_rows, turn_date, want_after, want_settled) {
                let has_later_pending = has_later_same_day_pending(cum_rows, idx);
                reconcile_residual_explicit_ticks_with_cum_row(
                    turn_date,
                    turn,
                    &mut cum_rows[idx],
                    has_later_pending,
                );
            }
        }
    }
    reconcile_shifted_pre_token_cost_same_day(model_turns, cum_rows);
    reconcile_shifted_pre_token_cost_cross_day(model_turns, cum_rows);
}

fn attach_residual_cost_only_to_pending(cum_rows: &mut [GrokCumRow]) {
    for i in 0..cum_rows.len() {
        if !cum_rows[i].settled
            || !cum_rows[i].originally_cost_only
            || !cum_rows[i].tok.is_empty()
            || cum_rows[i].ticks == 0
        {
            continue;
        }
        let cost_date = cum_rows[i].date.clone();
        let cost_seq = cum_rows[i].seq;
        let ticks = cum_rows[i].ticks;
        let settle_seq = cum_rows[i].settlement_seq;
        let pending_idxs: Vec<usize> = cum_rows
            .iter()
            .enumerate()
            .filter_map(|(j, r)| {
                (!r.settled && !r.tok.is_empty() && r.date == cost_date && r.seq > cost_seq)
                    .then_some(j)
            })
            .collect();
        if pending_idxs.is_empty() {
            continue;
        }
        let total_tok: u128 = pending_idxs.iter().fold(0_u128, |acc, &j| {
            acc.saturating_add(u128::from(cum_rows[j].tok.total()))
        });
        let mut left_ticks = ticks;
        let last = pending_idxs.len().saturating_sub(1);
        for (pos, j) in pending_idxs.into_iter().enumerate() {
            let share = if pos == last || total_tok == 0 {
                left_ticks
            } else {
                let s = ticks.saturating_mul(u128::from(cum_rows[j].tok.total())) / total_tok;
                let clamped = s.min(left_ticks);
                left_ticks = left_ticks.saturating_sub(clamped);
                clamped
            };
            cum_rows[j].ticks = share;
            cum_rows[j].settled = true;
            cum_rows[j].settlement_seq = settle_seq;
        }
        cum_rows[i].ticks = 0;
        cum_rows[i].covered_by_explicit_cost = false;
    }
    // Pass 2: if a cost-only completion already consumed an originally cost-only row's ticks,
    // still settle subsequent same-day pending token deltas at $0 so catalog pricing cannot
    // double-charge them.
    for i in 0..cum_rows.len() {
        if !cum_rows[i].settled
            || !cum_rows[i].originally_cost_only
            || !cum_rows[i].tok.is_empty()
            || !cum_rows[i].covered_by_explicit_cost
        {
            continue;
        }
        let cost_date = cum_rows[i].date.clone();
        let cost_seq = cum_rows[i].seq;
        let settle_seq = cum_rows[i].settlement_seq;
        for r in cum_rows.iter_mut() {
            if !r.settled && !r.tok.is_empty() && r.date == cost_date && r.seq > cost_seq {
                r.ticks = 0;
                r.settled = true;
                r.settlement_seq = settle_seq;
            }
        }
        cum_rows[i].covered_by_explicit_cost = false;
    }
}

fn merge_grok_turns_and_cumulative(
    turn_days: BTreeMap<(String, String), GrokTurnDay>,
    cumulative: GrokCumulativeAcc,
    project: &str,
    inferred_buckets: &HashSet<(String, String)>,
) -> Vec<SpendRollupEntry> {
    let mut turns_by_model: BTreeMap<String, BTreeMap<String, GrokTurnDay>> = BTreeMap::new();
    for ((date, model), day) in turn_days {
        turns_by_model.entry(model).or_default().insert(date, day);
    }
    let mut cum_by_model = cumulative.into_model_rows();
    let models: std::collections::BTreeSet<String> = turns_by_model
        .keys()
        .chain(cum_by_model.keys())
        .cloned()
        .collect();

    let mut bag = RollupBag::default();
    for model in models {
        let mut model_turns = turns_by_model.remove(&model).unwrap_or_default();
        let mut cum_rows = cum_by_model.remove(&model).unwrap_or_default();
        reconcile_grok_explicit_phases(&mut model_turns, &mut cum_rows);
        // Attach unclaimed same-day cost-only ticks onto subsequent pending token deltas before
        // Phase B (tickless completions) or catalog fallback runs.
        attach_residual_cost_only_to_pending(&mut cum_rows);

        // Phase B: match tickless completions chronologically (exact + conserved per candidate)
        // against residual cumulative deltas.
        let mut reported_by_date: BTreeMap<String, (TokenCounts, u128)> = BTreeMap::new();
        let mut ctx = GrokReconcileCtx {
            model: &model,
            project,
            bag: &mut bag,
            reported_by_date: &mut reported_by_date,
        };
        for (turn_date, turn) in &mut model_turns {
            for (turn_seq, turn_tok) in &mut turn.tickless_turns {
                if turn_tok.is_empty() {
                    continue;
                }
                for idx in priced_turn_candidate_indices(&cum_rows, turn_date, *turn_seq) {
                    reconcile_tickless_turn_with_cum_row(
                        &mut ctx,
                        turn_date,
                        turn_tok,
                        &mut cum_rows[idx],
                    );
                    if turn_tok.is_empty() {
                        break;
                    }
                }
            }
        }
        for (turn_date, turn) in model_turns {
            if !turn.priced_tok.is_empty() || turn.priced_ticks > 0 {
                let slot = reported_by_date.entry(turn_date.clone()).or_default();
                slot.0 = slot.0.saturating_add(turn.priced_tok);
                slot.1 = slot.1.saturating_add(turn.priced_ticks);
            }
            let est = inferred_buckets.contains(&(turn_date.clone(), model.clone()));
            for (_, rem_tok) in turn.tickless_turns {
                bag.add_with_estimated(
                    turn_date.clone(),
                    model.clone(),
                    project.to_owned(),
                    rem_tok,
                    0,
                    None,
                    est,
                );
            }
        }
        for row in cum_rows {
            if row.tok.is_empty() && row.ticks == 0 {
                continue;
            }
            if row.settled {
                let slot = reported_by_date.entry(row.date).or_default();
                slot.0 = slot.0.saturating_add(row.tok);
                slot.1 = slot.1.saturating_add(row.ticks);
            } else {
                let est = inferred_buckets.contains(&(row.date.clone(), model.clone()));
                bag.add_with_estimated(
                    row.date,
                    model.clone(),
                    project.to_owned(),
                    row.tok,
                    0,
                    None,
                    est,
                );
            }
        }
        for (date, (tok, ticks)) in reported_by_date {
            let est = inferred_buckets.contains(&(date.clone(), model.clone()));
            bag.add_with_estimated(
                date,
                model.clone(),
                project.to_owned(),
                tok,
                0,
                Some(ExactMicroDelta::from_pico(
                    ticks.saturating_mul(GROK_PICO_PER_TICK),
                )),
                est,
            );
        }
    }
    bag.into_entries(ProviderId::GrokUltra)
}

type GrokMergedTurn = (u64, String, String, TokenCounts, u64);

const fn grok_token_rank(tok: TokenCounts) -> (u64, u64, u64, u64, u64) {
    (
        tok.total(),
        tok.cache_read,
        tok.cache_write,
        tok.reasoning,
        tok.input,
    )
}

fn populate_grok_turn_days(
    turn_days: &mut BTreeMap<(String, String), GrokTurnDay>,
    mut merged_turns: Vec<GrokMergedTurn>,
) {
    merged_turns.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.2.cmp(&b.2)));
    for (event_seq, date, model, tokens, ticks_u64) in merged_turns {
        let slot = turn_days.entry((date, model)).or_default();
        if ticks_u64 > 0 {
            let ticks = u128::from(ticks_u64);
            slot.priced_tok = slot.priced_tok.saturating_add(tokens);
            slot.priced_ticks = slot.priced_ticks.saturating_add(ticks);
            if tokens.is_empty() {
                slot.cost_only_turns.push((event_seq, ticks));
            } else {
                slot.priced_turns.push(GrokPricedTurn {
                    seq: event_seq,
                    unmatched_tok: tokens,
                    unmatched_ticks: ticks,
                    matched_any_settled: false,
                    matched_any_pending: false,
                    max_matched_pending_seq: None,
                    min_reconciled_cost_only_seq: None,
                    matched_settlement_seqs: Vec::new(),
                });
            }
        } else {
            slot.tickless_turns.push((event_seq, tokens));
        }
    }
}

fn grok_usage_advances(cur: GrokModelUsage, hw: &mut GrokModelUsage) -> bool {
    let advanced = cur.input_tokens > hw.input_tokens
        || cur.output_tokens > hw.output_tokens
        || cur.cached_read_tokens > hw.cached_read_tokens
        || cur.cache_creation_tokens > hw.cache_creation_tokens
        || cur.reasoning_tokens > hw.reasoning_tokens
        || cur.cost_usd_ticks > hw.cost_usd_ticks;
    if advanced {
        hw.input_tokens = hw.input_tokens.max(cur.input_tokens);
        hw.output_tokens = hw.output_tokens.max(cur.output_tokens);
        hw.cached_read_tokens = hw.cached_read_tokens.max(cur.cached_read_tokens);
        hw.cache_creation_tokens = hw.cache_creation_tokens.max(cur.cache_creation_tokens);
        hw.reasoning_tokens = hw.reasoning_tokens.max(cur.reasoning_tokens);
        hw.cost_usd_ticks = hw.cost_usd_ticks.max(cur.cost_usd_ticks);
    }
    advanced
}

fn replay_grok_events(
    dates: &DateMapper,
    project: &str,
    events: &[CachedGrokEvent],
) -> Vec<SpendRollupEntry> {
    replay_grok_events_with_bucketer(project, events, |ts, _| dates.to_ymd(ts))
}

fn replay_grok_events_with_bucketer(
    project: &str,
    events: &[CachedGrokEvent],
    bucket_for_ts: impl Fn(u64, bool) -> String,
) -> Vec<SpendRollupEntry> {
    let mut keyed_prompts: BTreeMap<(String, String), (u64, String, TokenCounts, u64)> =
        BTreeMap::new();
    let mut anonymous_turns: Vec<GrokMergedTurn> = Vec::new();
    let mut turn_days: BTreeMap<(String, String), GrokTurnDay> = BTreeMap::new();
    let mut cumulative = GrokCumulativeAcc::default();
    let mut inferred_buckets: HashSet<(String, String)> = HashSet::new();
    let mut event_seq = 0_u64;

    for ev in events {
        let date = bucket_for_ts(ev.ts_unix_secs, ev.ts_inferred);
        if ev.ts_inferred {
            for (model, cur) in &ev.model_usage {
                if !cur.to_tokens().is_empty() || cur.cost_usd_ticks > 0 {
                    inferred_buckets.insert((date.clone(), model.clone()));
                }
            }
        }
        if ev.is_usage_update {
            for (model, cur) in &ev.model_usage {
                cumulative.record(event_seq, &date, model.clone(), *cur);
            }
            event_seq = event_seq.saturating_add(1);
            continue;
        }
        let non_empty: Vec<(String, TokenCounts, u64)> = ev
            .model_usage
            .iter()
            .filter_map(|(model, cur)| {
                let tokens = cur.to_tokens();
                (!tokens.is_empty() || cur.cost_usd_ticks > 0).then_some((
                    model.clone(),
                    tokens,
                    cur.cost_usd_ticks,
                ))
            })
            .collect();
        if non_empty.is_empty() {
            continue;
        }
        if let Some(pid) = ev.prompt_id.as_deref() {
            for (model, tokens, ticks_u64) in non_empty {
                match keyed_prompts.get_mut(&(pid.to_owned(), model.clone())) {
                    Some((prev_seq, prev_date, prev_tok, prev_ticks)) => {
                        if grok_token_rank(tokens) > grok_token_rank(*prev_tok)
                            || (tokens == *prev_tok && ticks_u64 > *prev_ticks)
                        {
                            *prev_seq = event_seq;
                            prev_date.clone_from(&date);
                            *prev_tok = tokens;
                        }
                        *prev_ticks = (*prev_ticks).max(ticks_u64);
                    }
                    None => {
                        keyed_prompts.insert(
                            (pid.to_owned(), model),
                            (event_seq, date.clone(), tokens, ticks_u64),
                        );
                    }
                }
            }
        } else {
            for (model, tokens, ticks_u64) in non_empty {
                anonymous_turns.push((event_seq, date.clone(), model, tokens, ticks_u64));
            }
        }
        event_seq = event_seq.saturating_add(1);
    }

    let mut merged_turns = anonymous_turns;
    merged_turns.extend(
        keyed_prompts
            .into_iter()
            .map(|((_, model), (seq, date, tokens, ticks))| (seq, date, model, tokens, ticks)),
    );
    populate_grok_turn_days(&mut turn_days, merged_turns);
    merge_grok_turns_and_cumulative(turn_days, cumulative, project, &inferred_buckets)
}

fn parse_grok_file(
    fs: &dyn FileSystem,
    file_path: &str,
    dates: &DateMapper,
) -> Result<ParsedCachedFile, FsError> {
    let fallback_ts = fs.mtime_unix_secs(file_path).unwrap_or(0);
    let (project, summary_cacheable, summary_partial) = grok_project_for_updates(fs, file_path);

    let mut events: Vec<CachedGrokEvent> = Vec::new();
    let mut cum_hw: HashMap<String, GrokModelUsage> = HashMap::new();

    fs.visit_lines_matching(file_path, &["\"modelUsage\""], &mut |raw| {
        let Ok(ev) = serde_json::from_str::<GrokUpdateLine>(raw) else {
            return;
        };
        let Some(body) = ev.params.and_then(|p| p.update) else {
            return;
        };
        let Some(model_usage) = body.usage.map(|u| u.model_usage) else {
            return;
        };
        let ts_inferred = ev.timestamp.is_none();
        let ts = ev.timestamp.unwrap_or(fallback_ts);

        if body.session_update.as_deref() == Some("usage_update") {
            let changed: Vec<(String, GrokModelUsage)> = model_usage
                .into_iter()
                .filter(|(model, cur)| {
                    let hw = cum_hw.entry(model.clone()).or_default();
                    grok_usage_advances(*cur, hw)
                })
                .collect();
            if !changed.is_empty() {
                events.push(CachedGrokEvent {
                    ts_unix_secs: ts,
                    ts_inferred,
                    is_usage_update: true,
                    prompt_id: None,
                    model_usage: changed,
                });
            }
            return;
        }

        let prompt_id = body.prompt_id.filter(|s| !s.trim().is_empty());
        let non_empty: Vec<(String, GrokModelUsage)> = model_usage
            .into_iter()
            .filter(|(_, cur)| !cur.to_tokens().is_empty() || cur.cost_usd_ticks > 0)
            .collect();
        if non_empty.is_empty() {
            return;
        }
        events.push(CachedGrokEvent {
            ts_unix_secs: ts,
            ts_inferred,
            is_usage_update: false,
            prompt_id,
            model_usage: non_empty,
        });
    })?;

    let entries = replay_grok_events(dates, &project, &events);
    Ok(ParsedCachedFile {
        entries,
        cacheable: summary_cacheable,
        partial: summary_partial,
        agy_events: Vec::new(),
        grok_project: Some(project),
        grok_events: events,
        copilot_project: None,
        copilot_events: Vec::new(),
        extra_events: Vec::new(),
    })
}

// --- 4b. GitHub Copilot (`~/.copilot/session-state/*/events.jsonl` + `~/.copilot/otel/**/*.jsonl`) ---

#[derive(Debug, Default, Clone, Copy, Deserialize)]
struct CopilotUsageTokens {
    #[serde(
        default,
        alias = "inputTokens",
        alias = "input_tokens",
        deserialize_with = "deserialize_null_default_u64"
    )]
    input: u64,
    #[serde(
        default,
        alias = "outputTokens",
        alias = "output_tokens",
        deserialize_with = "deserialize_null_default_u64"
    )]
    output: u64,
    #[serde(
        default,
        alias = "cacheReadTokens",
        alias = "cache_read_tokens",
        alias = "cachedInputTokens",
        deserialize_with = "deserialize_null_default_u64"
    )]
    cache_read: u64,
    #[serde(
        default,
        alias = "cacheWriteTokens",
        alias = "cache_write_tokens",
        alias = "cacheCreationTokens",
        deserialize_with = "deserialize_null_default_u64"
    )]
    cache_write: u64,
    #[serde(
        default,
        alias = "reasoningTokens",
        alias = "reasoning_tokens",
        deserialize_with = "deserialize_null_default_u64"
    )]
    reasoning: u64,
}

impl CopilotUsageTokens {
    const fn to_normalized(self) -> TokenCounts {
        normalize_copilot_tokens(
            self.input,
            self.output,
            self.cache_read,
            self.cache_write,
            self.reasoning,
        )
    }
}

const fn normalize_copilot_tokens(
    raw_input: u64,
    raw_output: u64,
    cache_read: u64,
    cache_write: u64,
    reasoning: u64,
) -> TokenCounts {
    let cached_read_in_input = if cache_read < raw_input {
        cache_read
    } else {
        raw_input
    };
    let rem_input = raw_input.saturating_sub(cached_read_in_input);
    let cached_write_in_input = if cache_write < rem_input {
        cache_write
    } else {
        rem_input
    };
    let uncached_input = rem_input.saturating_sub(cached_write_in_input);
    let reason_in_output = if reasoning < raw_output {
        reasoning
    } else {
        raw_output
    };
    TokenCounts {
        input: uncached_input,
        output: raw_output.saturating_sub(reason_in_output),
        cache_read,
        cache_write,
        reasoning,
    }
}

#[derive(Debug, Deserialize)]
struct CopilotEventEnvelope {
    #[serde(default, rename = "type")]
    event_type: String,
    #[serde(default)]
    timestamp: Option<String>,
    #[serde(default)]
    data: Option<serde_json::Value>,
}

#[derive(Debug, Default, Deserialize)]
struct CopilotSessionContext {
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default, alias = "gitRoot", alias = "git_root")]
    git_root: Option<String>,
    #[serde(default)]
    repository: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct CopilotSessionStartData {
    #[serde(default, alias = "sessionId", alias = "session_id")]
    session_id: Option<String>,
    #[serde(
        default,
        alias = "startTime",
        alias = "start_time",
        alias = "resumeTime",
        alias = "resume_time"
    )]
    start_time: Option<String>,
    #[serde(default, alias = "selectedModel", alias = "selected_model")]
    selected_model: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    context: Option<CopilotSessionContext>,
}

#[derive(Debug, Default, Deserialize)]
struct CopilotModelChangeData {
    #[serde(default, alias = "newModel", alias = "new_model")]
    new_model: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct CopilotAssistantUsageData {
    #[serde(default)]
    model: Option<String>,
    #[serde(flatten)]
    flat: CopilotUsageTokens,
    #[serde(default)]
    usage: Option<CopilotUsageTokens>,
}

#[derive(Debug, Default, Deserialize)]
struct CopilotModelMetric {
    #[serde(default)]
    usage: Option<CopilotUsageTokens>,
    #[serde(flatten)]
    flat: CopilotUsageTokens,
}

#[derive(Debug, Default, Deserialize)]
struct CopilotShutdownData {
    #[serde(default, alias = "sessionStartTime", alias = "session_start_time")]
    session_start_time: Option<u64>,
    #[serde(default, alias = "totalPremiumRequests")]
    _total_premium_requests: f64,
    #[serde(default, alias = "totalNanoAiu")]
    _total_nano_aiu: f64,
    #[serde(default, alias = "modelMetrics")]
    model_metrics: BTreeMap<String, CopilotModelMetric>,
}

const fn normalize_epoch_secs(raw: u64) -> u64 {
    if raw >= 100_000_000_000_000_000 {
        raw / 1_000_000_000
    } else if raw >= 100_000_000_000_000 {
        raw / 1_000_000
    } else if raw >= 100_000_000_000 {
        raw / 1_000
    } else {
        raw
    }
}

fn unquote_yaml_scalar(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || matches!(trimmed, "null" | "~" | "\"\"" | "''") {
        return None;
    }
    if let Some(inner) = trimmed
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
    {
        let unescaped = inner.replace("''", "'");
        return (!unescaped.trim().is_empty()).then_some(unescaped);
    }
    if let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        let unescaped = inner.replace("\\\"", "\"").replace("\\\\", "\\");
        return (!unescaped.trim().is_empty()).then_some(unescaped);
    }
    Some(trimmed.to_owned())
}

fn parse_copilot_workspace_project(raw: &str) -> Option<String> {
    let mut cwd_val: Option<String> = None;
    let mut fallback_val: Option<String> = None;
    for line in raw.lines() {
        if line.starts_with([' ', '\t', '#']) {
            continue;
        }
        let Some((key, val_part)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let Some(val) = unquote_yaml_scalar(val_part) else {
            continue;
        };
        match key {
            "cwd" if cwd_val.is_none() => {
                cwd_val = path_basename(&val);
            }
            "working_directory" | "workingDirectory" | "git_root" | "gitRoot" | "repository"
                if fallback_val.is_none() =>
            {
                fallback_val = path_basename(&val);
            }
            _ => {}
        }
    }
    cwd_val.or(fallback_val)
}

fn copilot_workspace_path(events_path: &str) -> Option<String> {
    Path::new(events_path)
        .parent()
        .map(|p| p.join("workspace.yaml").to_string_lossy().into_owned())
}

fn copilot_session_dir_id(events_path: &str) -> Option<String> {
    Path::new(events_path)
        .parent()
        .and_then(Path::file_name)
        .and_then(std::ffi::OsStr::to_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn copilot_project_for_events(
    fs: &dyn FileSystem,
    events_path: &str,
) -> (Option<String>, bool, bool) {
    let Some(wp) = copilot_workspace_path(events_path) else {
        return (None, true, false);
    };
    match fs.read_regular_bytes_bounded(&wp, COPILOT_WORKSPACE_MAX_BYTES) {
        Ok((bytes, truncated)) => {
            if truncated {
                return (None, true, false);
            }
            let proj = std::str::from_utf8(&bytes)
                .ok()
                .and_then(parse_copilot_workspace_project);
            (proj, true, false)
        }
        Err(FsError::NotFound(_)) => (None, true, false),
        Err(err) => (None, false, is_read_failure(&err)),
    }
}

fn collect_copilot_session_files(
    fs: &dyn FileSystem,
    home: &str,
    cutoff_secs: u64,
    partial: &mut bool,
) -> Vec<CandidateFile> {
    let Some(state_dir) =
        resolve_provider_dir_under(fs, home, &[".copilot", "session-state"], partial)
    else {
        return Vec::new();
    };
    let sessions = match fs.list_dir(&state_dir) {
        Ok(s) => s,
        Err(err) => {
            if is_read_failure(&err) {
                *partial = true;
            }
            return Vec::new();
        }
    };
    let mut found = Vec::new();
    for sess in sessions {
        let sess_dir = join_path(&state_dir, &[&sess]);
        if !is_real_dir_checked(fs, &sess_dir, partial) {
            continue;
        }
        let events_path = join_path(&sess_dir, &["events.jsonl"]);
        let ws_path = join_path(&sess_dir, &["workspace.yaml"]);
        push_candidate_if_recent(
            fs,
            events_path,
            Some(&ws_path),
            cutoff_secs,
            &mut found,
            partial,
        );
    }
    found.sort_by_key(|f| std::cmp::Reverse(f.mtime_secs));
    dedup_hardlinked_candidates(found)
}

fn collect_copilot_otel_files_in(
    fs: &dyn FileSystem,
    dir: &str,
    depth: usize,
    cutoff_secs: u64,
    out: &mut Vec<CandidateFile>,
    partial: &mut bool,
) {
    if depth > COPILOT_OTEL_MAX_DEPTH {
        return;
    }
    let mut entries = match fs.list_dir(dir) {
        Ok(list) => list,
        Err(err) => {
            if is_read_failure(&err) {
                *partial = true;
            }
            return;
        }
    };
    entries.sort();
    for name in entries {
        let child = join_path(dir, &[&name]);
        if is_jsonl_name(&name) {
            push_candidate_if_recent(fs, child, None, cutoff_secs, out, partial);
        } else if is_real_dir_checked(fs, &child, partial) {
            if depth < COPILOT_OTEL_MAX_DEPTH {
                collect_copilot_otel_files_in(fs, &child, depth + 1, cutoff_secs, out, partial);
            } else {
                *partial = true;
            }
        }
    }
}

fn collect_copilot_otel_files(
    fs: &dyn FileSystem,
    home: &str,
    cutoff_secs: u64,
    partial: &mut bool,
) -> Vec<CandidateFile> {
    let Some(otel_dir) = resolve_provider_dir_under(fs, home, &[".copilot", "otel"], partial)
    else {
        return Vec::new();
    };
    let mut found = Vec::new();
    collect_copilot_otel_files_in(fs, &otel_dir, 0, cutoff_secs, &mut found, partial);
    found.sort_by(|a, b| {
        b.mtime_nanos
            .cmp(&a.mtime_nanos)
            .then_with(|| a.path.cmp(&b.path))
    });
    let mut found = dedup_hardlinked_candidates(found);
    if found.len() > COPILOT_OTEL_MAX_FILES {
        *partial = true;
        found.truncate(COPILOT_OTEL_MAX_FILES);
    }
    found
}

fn clean_copilot_model(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|m| !m.is_empty() && !m.eq_ignore_ascii_case("auto"))
        .map(ToOwned::to_owned)
}

fn replay_copilot_events(
    dates: &DateMapper,
    default_project: &str,
    events: &[CachedCopilotEvent],
) -> Vec<SpendRollupEntry> {
    let mut bag = RollupBag::default();
    for ev in events {
        let project = ev.project.as_deref().unwrap_or(default_project).to_owned();
        bag.add_with_estimated(
            dates.to_ymd(ev.ts_unix_secs),
            ev.model.clone(),
            project,
            ev.tokens,
            0,
            None,
            ev.ts_inferred,
        );
    }
    bag.into_entries(ProviderId::GitHubCopilot)
}

/// Reconciles `candidate` against `budget` by cancelling exact buckets first and then cross-matching
/// remaining counts within inclusive input (`input + cache_read + cache_write`) and inclusive output
/// (`output + reasoning`) totals so mismatched cache/reasoning detail never inflates token totals.
fn reconcile_copilot_overlap(mut candidate: TokenCounts, budget: &mut TokenCounts) -> TokenCounts {
    let exact = min_counts(candidate, *budget);
    candidate = sub_counts(candidate, exact);
    *budget = sub_counts(*budget, exact);

    let _ = take_conserved_pair(&mut candidate.input, &mut budget.cache_read);
    let _ = take_conserved_pair(&mut candidate.input, &mut budget.cache_write);
    let _ = take_conserved_pair(&mut candidate.cache_read, &mut budget.input);
    let _ = take_conserved_pair(&mut candidate.cache_read, &mut budget.cache_write);
    let _ = take_conserved_pair(&mut candidate.cache_write, &mut budget.input);
    let _ = take_conserved_pair(&mut candidate.cache_write, &mut budget.cache_read);

    let _ = take_conserved_pair(&mut candidate.output, &mut budget.reasoning);
    let _ = take_conserved_pair(&mut candidate.reasoning, &mut budget.output);

    candidate
}

/// Picks the larger cumulative breakdown per inclusive input/output family without combining
/// unsplit and split sub-buckets across duplicate shutdown summaries for the same run.
const fn max_inclusive_counts(prev: TokenCounts, next: TokenCounts) -> TokenCounts {
    let prev_in = prev
        .input
        .saturating_add(prev.cache_read)
        .saturating_add(prev.cache_write);
    let next_in = next
        .input
        .saturating_add(next.cache_read)
        .saturating_add(next.cache_write);
    let prev_cached = prev.cache_read.saturating_add(prev.cache_write);
    let next_cached = next.cache_read.saturating_add(next.cache_write);
    let (input, cache_read, cache_write) =
        if next_in > prev_in || (next_in == prev_in && next_cached > prev_cached) {
            (next.input, next.cache_read, next.cache_write)
        } else {
            (prev.input, prev.cache_read, prev.cache_write)
        };

    let prev_out = prev.output.saturating_add(prev.reasoning);
    let next_out = next.output.saturating_add(next.reasoning);
    let (output, reasoning) =
        if next_out > prev_out || (next_out == prev_out && next.reasoning > prev.reasoning) {
            (next.output, next.reasoning)
        } else {
            (prev.output, prev.reasoning)
        };

    TokenCounts {
        input,
        output,
        cache_read,
        cache_write,
        reasoning,
    }
}

#[derive(Default)]
struct CopilotRunState {
    run_key: Option<u64>,
    start_ts: Option<u64>,
    has_shutdown: bool,
    usage_totals: BTreeMap<String, TokenCounts>,
    shutdown_metrics: BTreeMap<String, (u64, TokenCounts, bool)>,
}

#[derive(Default)]
struct CopilotSessionParseState {
    session_id: Option<String>,
    session_start_ts: Option<u64>,
    current_model: Option<String>,
    start_project: Option<String>,
    usage_events: Vec<CachedCopilotEvent>,
    current_run: CopilotRunState,
}

impl CopilotSessionParseState {
    fn flush_current_run(&mut self) {
        let run = std::mem::take(&mut self.current_run);
        for (model, (ts, shut_tok, ts_inferred)) in run.shutdown_metrics {
            let mut seen = run.usage_totals.get(&model).copied().unwrap_or_default();
            let residual = reconcile_copilot_overlap(shut_tok, &mut seen);
            if !residual.is_empty() {
                self.usage_events.push(CachedCopilotEvent {
                    ts_unix_secs: ts,
                    ts_inferred,
                    run_start_unix_secs: run.start_ts.map(|start| start.min(ts)),
                    is_shutdown_residual: true,
                    model,
                    project: None,
                    session_id: None,
                    span_id: None,
                    tokens: residual,
                });
            }
        }
    }

    fn handle_line(&mut self, raw: &str, fallback_ts: u64) {
        let Ok(env) = serde_json::from_str::<CopilotEventEnvelope>(raw) else {
            return;
        };
        let Some(data_val) = env.data else {
            return;
        };
        let env_ts = env.timestamp.as_deref().and_then(parse_rfc3339_unix);
        match env.event_type.as_str() {
            "session.start" | "session.resume" => self.handle_start(data_val, env_ts),
            "session.model_change" => {
                if let Ok(mc) = serde_json::from_value::<CopilotModelChangeData>(data_val)
                    && let Some(m) = clean_copilot_model(mc.new_model.as_deref())
                {
                    self.current_model = Some(m);
                }
            }
            "assistant.usage" => self.handle_assistant_usage(data_val, env_ts, fallback_ts),
            "session.shutdown" => self.handle_shutdown(data_val, env_ts, fallback_ts),
            _ => {}
        }
    }

    fn handle_start(&mut self, data_val: serde_json::Value, env_ts: Option<u64>) {
        let Ok(start) = serde_json::from_value::<CopilotSessionStartData>(data_val) else {
            return;
        };
        if self.current_run.has_shutdown
            || !self.current_run.usage_totals.is_empty()
            || !self.current_run.shutdown_metrics.is_empty()
        {
            self.flush_current_run();
        }
        if let Some(sid) = start.session_id.filter(|s| !s.trim().is_empty()) {
            self.session_id = Some(sid);
        }
        let start_ts = start
            .start_time
            .as_deref()
            .and_then(parse_rfc3339_unix)
            .or(env_ts);
        self.session_start_ts = start_ts;
        self.current_run.run_key = start_ts;
        self.current_run.start_ts = start_ts;
        if let Some(m) = clean_copilot_model(start.selected_model.as_deref()) {
            self.current_model = Some(m);
        }
        if self.start_project.is_none() {
            let ctx = start.context.as_ref();
            self.start_project = start
                .cwd
                .as_deref()
                .or_else(|| ctx.and_then(|c| c.cwd.as_deref()))
                .or_else(|| ctx.and_then(|c| c.git_root.as_deref()))
                .or_else(|| ctx.and_then(|c| c.repository.as_deref()))
                .and_then(path_basename);
        }
    }

    fn handle_assistant_usage(
        &mut self,
        data_val: serde_json::Value,
        env_ts: Option<u64>,
        fallback_ts: u64,
    ) {
        let Ok(usage_data) = serde_json::from_value::<CopilotAssistantUsageData>(data_val) else {
            return;
        };
        let raw_tokens = usage_data.usage.unwrap_or(usage_data.flat);
        let tokens = raw_tokens.to_normalized();
        if tokens.is_empty() {
            return;
        }
        if self.current_run.has_shutdown {
            // An `assistant.usage` after a prior `session.shutdown` starts a new resumed run even
            // if the CLI omitted an explicit `session.resume` event.
            self.flush_current_run();
            self.session_start_ts = env_ts;
            self.current_run.run_key = env_ts;
            self.current_run.start_ts = env_ts;
        } else if self.current_run.start_ts.is_none() {
            self.current_run.start_ts = env_ts.or(self.session_start_ts);
        }
        let model = clean_copilot_model(usage_data.model.as_deref())
            .or_else(|| self.current_model.clone())
            .unwrap_or_else(|| "unknown".to_owned());
        let parsed_ts = env_ts.or(self.session_start_ts);
        let ts_inferred = parsed_ts.is_none();
        let ts = parsed_ts.unwrap_or(fallback_ts);
        let entry = self
            .current_run
            .usage_totals
            .entry(model.clone())
            .or_default();
        *entry = entry.saturating_add(tokens);
        self.usage_events.push(CachedCopilotEvent {
            ts_unix_secs: ts,
            ts_inferred,
            run_start_unix_secs: None,
            is_shutdown_residual: false,
            model,
            project: None,
            session_id: None,
            span_id: None,
            tokens,
        });
    }

    fn handle_shutdown(
        &mut self,
        data_val: serde_json::Value,
        env_ts: Option<u64>,
        fallback_ts: u64,
    ) {
        let Ok(shutdown) = serde_json::from_value::<CopilotShutdownData>(data_val) else {
            return;
        };
        let shutdown_run_key = shutdown.session_start_time.map(normalize_epoch_secs);
        if self.current_run.has_shutdown
            && let (Some(new_key), Some(prev_key)) = (shutdown_run_key, self.current_run.run_key)
            && new_key != prev_key
        {
            self.flush_current_run();
            self.session_start_ts = Some(new_key);
            self.current_run.start_ts = Some(new_key);
        }
        self.current_run.has_shutdown = true;
        if let Some(key) = shutdown_run_key {
            self.current_run.run_key = Some(key);
            self.current_run.start_ts =
                Some(self.current_run.start_ts.map_or(key, |prev| prev.min(key)));
        } else {
            if self.current_run.run_key.is_none() {
                self.current_run.run_key = self.session_start_ts;
            }
            if self.current_run.start_ts.is_none() {
                self.current_run.start_ts = self.session_start_ts;
            }
        }
        let parsed_ts = env_ts.or(shutdown_run_key).or(self.session_start_ts);
        let ts_inferred = parsed_ts.is_none();
        let ts = parsed_ts.unwrap_or(fallback_ts);
        for (model_key, metric) in shutdown.model_metrics {
            let tokens = metric.usage.unwrap_or(metric.flat).to_normalized();
            if tokens.is_empty() {
                continue;
            }
            let model = clean_copilot_model(Some(&model_key))
                .or_else(|| self.current_model.clone())
                .unwrap_or_else(|| "unknown".to_owned());
            self.current_run
                .shutdown_metrics
                .entry(model)
                .and_modify(|(prev_ts, prev_tok, prev_inferred)| {
                    *prev_tok = max_inclusive_counts(*prev_tok, tokens);
                    match (*prev_inferred, ts_inferred) {
                        (true, false) => {
                            *prev_ts = ts;
                            *prev_inferred = false;
                        }
                        (false, true) => {}
                        _ => {
                            *prev_ts = (*prev_ts).max(ts);
                        }
                    }
                })
                .or_insert((ts, tokens, ts_inferred));
        }
    }

    fn into_events(mut self, session_id: Option<&str>) -> Vec<CachedCopilotEvent> {
        self.flush_current_run();
        for ev in &mut self.usage_events {
            ev.session_id = session_id.map(ToOwned::to_owned);
        }
        self.usage_events
    }
}

fn parse_copilot_session_file(
    fs: &dyn FileSystem,
    file_path: &str,
    dates: &DateMapper,
) -> Result<ParsedCachedFile, FsError> {
    let fallback_ts = fs.mtime_unix_secs(file_path).unwrap_or(0);
    let (ws_project, ws_cacheable, ws_partial) = copilot_project_for_events(fs, file_path);
    let mut state = CopilotSessionParseState::default();

    fs.visit_lines_matching(
        file_path,
        &[
            "\"session.start\"",
            "\"session.resume\"",
            "\"session.model_change\"",
            "\"assistant.usage\"",
            "\"session.shutdown\"",
        ],
        &mut |raw| state.handle_line(raw, fallback_ts),
    )?;

    let project = ws_project
        .or_else(|| state.start_project.clone())
        .unwrap_or_else(|| UNATTRIBUTED_PROJECT.to_owned());
    let resolved_sid = state
        .session_id
        .clone()
        .or_else(|| copilot_session_dir_id(file_path));
    let events = state.into_events(resolved_sid.as_deref());
    let entries = replay_copilot_events(dates, &project, &events);

    Ok(ParsedCachedFile {
        entries,
        cacheable: ws_cacheable,
        partial: ws_partial,
        agy_events: Vec::new(),
        grok_project: None,
        grok_events: Vec::new(),
        copilot_project: Some(project),
        copilot_events: events,
        extra_events: Vec::new(),
    })
}

fn otel_value_to_u64(val: &serde_json::Value) -> Option<u64> {
    if let Some(n) = val.as_u64() {
        return Some(n);
    }
    if let Some(s) = val.as_str() {
        return s.trim().parse::<u64>().ok();
    }
    if let Some(obj) = val.as_object() {
        if let Some(iv) = obj.get("intValue") {
            return otel_value_to_u64(iv);
        }
        if let Some(dv) = obj.get("doubleValue").and_then(serde_json::Value::as_f64)
            && dv.is_finite()
            && dv >= 0.0
        {
            return format!("{dv:.0}").parse::<u64>().ok();
        }
    }
    None
}

fn otel_value_to_str(val: &serde_json::Value) -> Option<String> {
    if let Some(s) = val.as_str() {
        let trimmed = s.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    val.as_object()
        .and_then(|obj| obj.get("stringValue"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn parse_otel_timestamp(span: &serde_json::Map<String, serde_json::Value>) -> Option<u64> {
    for key in ["endTimeUnixNano", "startTimeUnixNano"] {
        if let Some(ts) = span.get(key).and_then(otel_value_to_u64)
            && ts > 0
        {
            return Some(normalize_epoch_secs(ts));
        }
    }
    for key in ["endTime", "startTime", "timestamp"] {
        let Some(val) = span.get(key) else {
            continue;
        };
        if let Some(arr) = val.as_array()
            && let Some(secs) = arr.first().and_then(otel_value_to_u64)
            && secs > 0
        {
            return Some(normalize_epoch_secs(secs));
        }
        if let Some(s) = val.as_str()
            && let Some(ts) = parse_rfc3339_unix(s)
        {
            return Some(ts);
        }
        if let Some(n) = otel_value_to_u64(val)
            && n > 0
        {
            return Some(normalize_epoch_secs(n));
        }
    }
    None
}

fn extract_otel_attr_map(
    raw_attrs: Option<&serde_json::Value>,
) -> BTreeMap<String, serde_json::Value> {
    let mut out = BTreeMap::new();
    match raw_attrs {
        Some(serde_json::Value::Object(map)) => {
            for (k, v) in map {
                out.insert(k.clone(), v.clone());
            }
        }
        Some(serde_json::Value::Array(items)) => {
            for item in items {
                if let Some(obj) = item.as_object()
                    && let Some(k) = obj.get("key").and_then(serde_json::Value::as_str)
                    && let Some(v) = obj.get("value")
                {
                    out.insert(k.to_owned(), v.clone());
                }
            }
        }
        _ => {}
    }
    out
}

fn is_parent_aggregate_otel_op(s: &str) -> bool {
    let lower = s.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "invoke_agent" | "create_agent" | "execute_tool"
    ) || lower.starts_with("invoke_agent ")
        || lower.starts_with("invoke_agent.")
        || lower.starts_with("create_agent ")
        || lower.starts_with("create_agent.")
        || lower.starts_with("execute_tool ")
        || lower.starts_with("execute_tool.")
}

fn extract_otel_span_tokens(attrs: &BTreeMap<String, serde_json::Value>) -> TokenCounts {
    let first_u64 = |keys: &[&str]| -> u64 {
        keys.iter()
            .find_map(|k| attrs.get(*k).and_then(otel_value_to_u64))
            .unwrap_or(0)
    };
    let raw_input = first_u64(&[
        "gen_ai.usage.input_tokens",
        "gen_ai.usage.prompt_tokens",
        "input_tokens",
    ]);
    let raw_output = first_u64(&[
        "gen_ai.usage.output_tokens",
        "gen_ai.usage.completion_tokens",
        "output_tokens",
    ]);
    let cache_read = first_u64(&[
        "gen_ai.usage.cache_read.input_tokens",
        "gen_ai.usage.cache_read_input_tokens",
        "gen_ai.usage.cached_tokens",
        "cache_read_tokens",
    ]);
    let cache_write = first_u64(&[
        "gen_ai.usage.cache_write.input_tokens",
        "gen_ai.usage.cache_creation.input_tokens",
        "gen_ai.usage.cache_creation_input_tokens",
        "cache_write_tokens",
    ]);
    let reasoning = first_u64(&[
        "gen_ai.usage.reasoning.output_tokens",
        "gen_ai.usage.reasoning_tokens",
        "gen_ai.usage.output_tokens.reasoning",
        "reasoning_tokens",
    ]);
    normalize_copilot_tokens(raw_input, raw_output, cache_read, cache_write, reasoning)
}

fn extract_otel_span_event(
    span: &serde_json::Map<String, serde_json::Value>,
    resource_attrs: &BTreeMap<String, serde_json::Value>,
    fallback_ts: u64,
) -> Option<CachedCopilotEvent> {
    let attrs = extract_otel_attr_map(span.get("attributes"));
    let first_str = |keys: &[&str]| -> Option<String> {
        keys.iter()
            .find_map(|k| attrs.get(*k).and_then(otel_value_to_str))
    };
    let first_str_with_resource = |keys: &[&str]| -> Option<String> {
        first_str(keys).or_else(|| {
            keys.iter()
                .find_map(|k| resource_attrs.get(*k).and_then(otel_value_to_str))
        })
    };
    if first_str(&["gen_ai.operation.name"])
        .as_deref()
        .is_some_and(is_parent_aggregate_otel_op)
        || span
            .get("name")
            .and_then(otel_value_to_str)
            .as_deref()
            .is_some_and(is_parent_aggregate_otel_op)
    {
        return None;
    }
    let tokens = extract_otel_span_tokens(&attrs);
    if tokens.is_empty() {
        return None;
    }

    let model = clean_copilot_model(
        first_str(&["gen_ai.response.model", "gen_ai.request.model", "model"]).as_deref(),
    )
    .unwrap_or_else(|| "unknown".to_owned());
    let project =
        first_str_with_resource(&["cwd", "copilot.cwd", "copilot.workspace", "workspace.path"])
            .as_deref()
            .and_then(path_basename);
    let session_id = first_str_with_resource(&[
        "gen_ai.conversation.id",
        "gen_ai.session.id",
        "copilot.session_id",
        "copilot.sessionId",
        "session.id",
        "sessionId",
    ]);
    let trace_id = span
        .get("traceId")
        .or_else(|| span.get("trace_id"))
        .and_then(otel_value_to_str);
    let raw_span_id = span
        .get("spanId")
        .or_else(|| span.get("span_id"))
        .or_else(|| span.get("id"))
        .and_then(otel_value_to_str)
        .or_else(|| first_str(&["gen_ai.response.id"]));
    let span_id = match (trace_id, raw_span_id) {
        (Some(tid), Some(sid)) => Some(format!("{tid}:{sid}")),
        (None, Some(sid)) => Some(sid),
        _ => None,
    };
    let parsed_ts = parse_otel_timestamp(span);
    let ts_inferred = parsed_ts.is_none();
    let ts_unix_secs = parsed_ts.unwrap_or(fallback_ts);

    Some(CachedCopilotEvent {
        ts_unix_secs,
        ts_inferred,
        run_start_unix_secs: None,
        is_shutdown_residual: false,
        model,
        project,
        session_id,
        span_id,
        tokens,
    })
}

fn should_replace_otel_span(prev: &CachedCopilotEvent, next: &CachedCopilotEvent) -> bool {
    let next_total = next.tokens.total();
    let prev_total = prev.tokens.total();
    if next_total != prev_total {
        return next_total > prev_total;
    }
    let next_meta = (next.project.is_some(), next.session_id.is_some());
    let prev_meta = (prev.project.is_some(), prev.session_id.is_some());
    next_meta > prev_meta
}

fn insert_deduped_otel_event(
    ev: CachedCopilotEvent,
    keyed: &mut BTreeMap<String, CachedCopilotEvent>,
    anon: &mut Vec<CachedCopilotEvent>,
) {
    if let Some(sid) = ev.span_id.clone() {
        let replace = keyed
            .get(&sid)
            .is_none_or(|prev| should_replace_otel_span(prev, &ev));
        if replace {
            keyed.insert(sid, ev);
        }
    } else {
        anon.push(ev);
    }
}

fn push_otel_span_record(
    span: &serde_json::Map<String, serde_json::Value>,
    resource_attrs: &BTreeMap<String, serde_json::Value>,
    fallback_ts: u64,
    keyed: &mut BTreeMap<String, CachedCopilotEvent>,
    anon: &mut Vec<CachedCopilotEvent>,
) {
    if let Some(ev) = extract_otel_span_event(span, resource_attrs, fallback_ts) {
        insert_deduped_otel_event(ev, keyed, anon);
    }
}

fn parse_copilot_otel_file(
    fs: &dyn FileSystem,
    file_path: &str,
    dates: &DateMapper,
) -> Result<ParsedCachedFile, FsError> {
    let fallback_ts = fs.mtime_unix_secs(file_path).unwrap_or(0);
    let mut keyed: BTreeMap<String, CachedCopilotEvent> = BTreeMap::new();
    let mut anon: Vec<CachedCopilotEvent> = Vec::new();
    let empty_resource_attrs = BTreeMap::new();

    fs.visit_lines_matching(
        file_path,
        &[
            "gen_ai.usage",
            "input_tokens",
            "output_tokens",
            "prompt_tokens",
            "completion_tokens",
        ],
        &mut |raw| {
            let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
                return;
            };
            let Some(obj) = val.as_object() else {
                return;
            };
            if let Some(res_spans) = obj
                .get("resourceSpans")
                .and_then(serde_json::Value::as_array)
            {
                for rs in res_spans {
                    let resource_attrs =
                        extract_otel_attr_map(rs.get("resource").and_then(|r| r.get("attributes")));
                    let Some(scope_spans) =
                        rs.get("scopeSpans").and_then(serde_json::Value::as_array)
                    else {
                        continue;
                    };
                    for ss in scope_spans {
                        let Some(spans) = ss.get("spans").and_then(serde_json::Value::as_array)
                        else {
                            continue;
                        };
                        for span in spans {
                            if let Some(span_obj) = span.as_object() {
                                push_otel_span_record(
                                    span_obj,
                                    &resource_attrs,
                                    fallback_ts,
                                    &mut keyed,
                                    &mut anon,
                                );
                            }
                        }
                    }
                }
            } else {
                push_otel_span_record(
                    obj,
                    &empty_resource_attrs,
                    fallback_ts,
                    &mut keyed,
                    &mut anon,
                );
            }
        },
    )?;

    let mut events = anon;
    events.extend(keyed.into_values());
    let entries = replay_copilot_events(dates, UNATTRIBUTED_PROJECT, &events);
    Ok(ParsedCachedFile {
        entries,
        cacheable: true,
        partial: false,
        agy_events: Vec::new(),
        grok_project: None,
        grok_events: Vec::new(),
        copilot_project: Some(UNATTRIBUTED_PROJECT.to_owned()),
        copilot_events: events,
        extra_events: Vec::new(),
    })
}

struct CopilotScanCtx<'a> {
    fs: &'a dyn FileSystem,
    home: &'a str,
    zone_key: &'a str,
    now_secs: u64,
    cutoff_secs: u64,
    max_retention_cutoff: u64,
    dates: &'a DateMapper,
    cache: &'a TokenLedgerCacheFile,
    force: bool,
}

fn make_copilot_cached_rollup(
    file: &CandidateFile,
    head_hash: Option<String>,
    zone_key: &str,
    parsed: ParsedCachedFile,
) -> CachedFileRollup {
    CachedFileRollup {
        mtime_nanos: file.mtime_nanos,
        file_size_bytes: file.file_size_bytes,
        file_id: file.file_id,
        head_hash,
        aux_mtime_nanos: file.aux_mtime_nanos,
        aux_size_bytes: file.aux_size_bytes,
        zone_key: zone_key.to_owned(),
        parser_rev: CURRENT_PARSER_REV,
        session_id: None,
        has_session_meta: false,
        fork_cutoff_nanos: None,
        codex_items: Vec::new(),
        agy_events: Vec::new(),
        grok_project: None,
        grok_events: Vec::new(),
        copilot_project: parsed.copilot_project,
        copilot_events: parsed.copilot_events,
        extra_events: Vec::new(),
        entries: parsed.entries,
    }
}

struct PendingShutdownResidual {
    session_id: Option<String>,
    model: String,
    project: String,
    run_start_unix_secs: Option<u64>,
    shutdown_ts_unix_secs: u64,
    ts_inferred: bool,
    tokens: TokenCounts,
}

const COPILOT_SESSIONLESS_OTEL_WINDOW_TOLERANCE_SECS: u64 = 120;

fn recent_tokens_for_shutdown_residual(res: &PendingShutdownResidual, now_secs: u64) -> u64 {
    let total = res.tokens.total();
    if total == 0 || res.shutdown_ts_unix_secs > now_secs {
        return 0;
    }
    let window_start = now_secs.saturating_sub(RECENT_RATE_WINDOW_SECS);
    if res.shutdown_ts_unix_secs < window_start {
        return 0;
    }
    // Without a known run start, skip rate contribution rather than spiking a long session into 5m.
    let Some(raw_start) = res.run_start_unix_secs else {
        return 0;
    };
    let start_ts = raw_start.min(res.shutdown_ts_unix_secs);
    if start_ts >= window_start {
        return total;
    }
    let run_dur = res.shutdown_ts_unix_secs.saturating_sub(start_ts);
    let overlap = res.shutdown_ts_unix_secs.saturating_sub(window_start);
    if run_dur == 0 {
        return total;
    }
    if overlap == 0 {
        return 0;
    }
    let num = u128::from(total)
        .saturating_mul(u128::from(overlap))
        .saturating_add(u128::from(run_dur / 2));
    u64::try_from(num / u128::from(run_dur)).unwrap_or(u64::MAX)
}

fn copilot_project_compatible(otel_project: Option<&str>, session_project: &str) -> bool {
    otel_project.is_none()
        || session_project == UNATTRIBUTED_PROJECT
        || otel_project == Some(session_project)
}

fn is_exact_copilot_project(otel_project: Option<&str>, session_project: &str) -> bool {
    otel_project.is_some()
        && session_project != UNATTRIBUTED_PROJECT
        && otel_project == Some(session_project)
}

const fn timestamp_distance_to_range(ts: u64, min_ts: u64, max_ts: u64) -> u64 {
    if ts < min_ts {
        min_ts - ts
    } else {
        ts.saturating_sub(max_ts)
    }
}

#[derive(Default)]
struct CopilotSessionCoverage {
    /// Per-`(session_id, date, model)` token floor already counted from dated `assistant.usage` events.
    day_model_totals: BTreeMap<(String, String, String), TokenCounts>,
    /// Earliest and latest `assistant.usage` timestamps per `(session_id, date, model)` for sessionless `OTel` matching.
    day_model_time_bounds: BTreeMap<(String, String, String), (u64, u64)>,
    /// Unassigned `session.shutdown` residuals reconciled against `OTel` spans across `[run_start, shutdown_ts]`
    /// before attributing any remaining usage to the shutdown date.
    shutdown_residuals: Vec<PendingShutdownResidual>,
    /// Known non-default project label per `session_id` from `workspace.yaml` / `session.start`.
    session_projects: HashMap<String, String>,
}

impl CopilotSessionCoverage {
    fn record_events(
        &mut self,
        dates: &DateMapper,
        now_secs: u64,
        default_project: &str,
        events: &[CachedCopilotEvent],
        bag: &mut RollupBag,
        recent_tokens: &mut u64,
    ) {
        for ev in events {
            let proj = ev.project.as_deref().unwrap_or(default_project);
            if let Some(sid) = ev.session_id.as_deref()
                && proj != UNATTRIBUTED_PROJECT
            {
                self.session_projects
                    .entry(sid.to_owned())
                    .or_insert_with(|| proj.to_owned());
            }
            if ev.is_shutdown_residual {
                self.shutdown_residuals.push(PendingShutdownResidual {
                    session_id: ev.session_id.clone(),
                    model: ev.model.clone(),
                    project: proj.to_owned(),
                    run_start_unix_secs: ev.run_start_unix_secs,
                    shutdown_ts_unix_secs: ev.ts_unix_secs,
                    ts_inferred: ev.ts_inferred,
                    tokens: ev.tokens,
                });
                continue;
            }
            if !ev.ts_inferred && is_in_recent_window(ev.ts_unix_secs, now_secs) {
                *recent_tokens = recent_tokens.saturating_add(ev.tokens.total());
            }
            let date = dates.to_ymd(ev.ts_unix_secs);
            bag.add_with_estimated(
                date.clone(),
                ev.model.clone(),
                proj.to_owned(),
                ev.tokens,
                0,
                None,
                ev.ts_inferred,
            );
            if let Some(sid) = ev.session_id.as_deref() {
                let key = (sid.to_owned(), date, ev.model.clone());
                let slot = self.day_model_totals.entry(key.clone()).or_default();
                *slot = slot.saturating_add(ev.tokens);
                self.day_model_time_bounds
                    .entry(key)
                    .and_modify(|(min_ts, max_ts)| {
                        *min_ts = (*min_ts).min(ev.ts_unix_secs);
                        *max_ts = (*max_ts).max(ev.ts_unix_secs);
                    })
                    .or_insert((ev.ts_unix_secs, ev.ts_unix_secs));
            }
        }
    }
}

fn scan_copilot_session_state(
    ctx: &CopilotScanCtx<'_>,
    updates: &mut LedgerUpdates,
    seen: &mut SeenLedgerKeys,
    partial: &mut bool,
    recent_tokens: &mut u64,
) -> (Vec<SpendRollupEntry>, CopilotSessionCoverage) {
    let mut bag = RollupBag::default();
    let mut coverage = CopilotSessionCoverage::default();
    let sess_roots = provider_retention_roots(ctx.fs, ctx.home, &[&[".copilot", "session-state"]]);
    let sess_files = collect_copilot_session_files(ctx.fs, ctx.home, ctx.cutoff_secs, partial);

    for file in sess_files {
        seen.files.insert(file.path.clone());
        if !ctx.force
            && let Some(cached) = ctx.cache.files.get(&file.path)
            && cached.parser_rev == CURRENT_PARSER_REV
            && cached.zone_key == ctx.zone_key
            && cached.mtime_nanos == file.mtime_nanos
            && cached.file_size_bytes == file.file_size_bytes
            && cached.aux_mtime_nanos == file.aux_mtime_nanos
            && cached.aux_size_bytes == file.aux_size_bytes
        {
            let head_hash = resolve_live_head_hash(ctx.fs, &file, cached.head_hash.as_deref());
            backfill_file_rollup(cached, &file, head_hash.as_deref(), updates);
            seen.record_live_identity(LedgerFileScope::CopilotSession, &file, head_hash.as_deref());
            let proj = cached
                .copilot_project
                .as_deref()
                .unwrap_or(UNATTRIBUTED_PROJECT);
            coverage.record_events(
                ctx.dates,
                ctx.now_secs,
                proj,
                &cached.copilot_events,
                &mut bag,
                recent_tokens,
            );
            continue;
        }
        let parsed = match parse_copilot_session_file(ctx.fs, &file.path, ctx.dates) {
            Ok(p) => p,
            Err(err) => {
                if is_read_failure(&err) {
                    *partial = true;
                }
                continue;
            }
        };
        let head_hash = file
            .file_id
            .and_then(|_| compute_file_head_hash(ctx.fs, &file.path));
        seen.record_live_identity(LedgerFileScope::CopilotSession, &file, head_hash.as_deref());
        let proj = parsed
            .copilot_project
            .as_deref()
            .unwrap_or(UNATTRIBUTED_PROJECT);
        coverage.record_events(
            ctx.dates,
            ctx.now_secs,
            proj,
            &parsed.copilot_events,
            &mut bag,
            recent_tokens,
        );
        *partial |= parsed.partial;
        if parsed.cacheable {
            updates.files_put.insert(
                file.path.clone(),
                make_copilot_cached_rollup(&file, head_hash, ctx.zone_key, parsed),
            );
        } else {
            updates.files_remove.insert(file.path);
        }
    }
    for (path, cached) in &ctx.cache.files {
        if seen.is_live_file_alias(LedgerFileScope::CopilotSession, path, cached)
            || !path_under_any_root(path, &sess_roots)
        {
            continue;
        }
        let mtime_secs = u64::try_from(cached.mtime_nanos / 1_000_000_000).unwrap_or(0);
        if mtime_secs < ctx.max_retention_cutoff || !is_missing_on_disk(ctx.fs, path) {
            continue;
        }
        let proj = cached
            .copilot_project
            .as_deref()
            .unwrap_or(UNATTRIBUTED_PROJECT);
        coverage.record_events(
            ctx.dates,
            ctx.now_secs,
            proj,
            &cached.copilot_events,
            &mut bag,
            recent_tokens,
        );
    }
    coverage.shutdown_residuals.sort_by(|a, b| {
        a.shutdown_ts_unix_secs
            .cmp(&b.shutdown_ts_unix_secs)
            .then_with(|| a.run_start_unix_secs.cmp(&b.run_start_unix_secs))
            .then_with(|| a.session_id.cmp(&b.session_id))
            .then_with(|| a.model.cmp(&b.model))
    });
    (bag.into_entries(ProviderId::GitHubCopilot), coverage)
}

struct SessionlessOtelCandidate {
    key: (String, String, String),
    exact_project: bool,
    distance_secs: u64,
    project: String,
}

fn reconcile_otel_against_session_usage(
    coverage: &mut CopilotSessionCoverage,
    ev: &CachedCopilotEvent,
    date: &str,
) -> (TokenCounts, Option<String>) {
    if let Some(sid) = ev.session_id.as_deref() {
        let tokens = coverage
            .day_model_totals
            .get_mut(&(sid.to_owned(), date.to_owned(), ev.model.clone()))
            .map_or(ev.tokens, |budget| {
                reconcile_copilot_overlap(ev.tokens, budget)
            });
        return (tokens, None);
    }

    let mut candidates: Vec<SessionlessOtelCandidate> = coverage
        .day_model_totals
        .iter()
        .filter_map(|(key, budget)| {
            if key.1 != date || key.2 != ev.model || budget.is_empty() {
                return None;
            }
            let &(min_ts, max_ts) = coverage.day_model_time_bounds.get(key)?;
            let within = min_ts.saturating_sub(COPILOT_SESSIONLESS_OTEL_WINDOW_TOLERANCE_SECS)
                <= ev.ts_unix_secs
                && ev.ts_unix_secs
                    <= max_ts.saturating_add(COPILOT_SESSIONLESS_OTEL_WINDOW_TOLERANCE_SECS);
            if !within {
                return None;
            }
            let sess_proj = coverage
                .session_projects
                .get(&key.0)
                .map_or(UNATTRIBUTED_PROJECT, String::as_str);
            if !copilot_project_compatible(ev.project.as_deref(), sess_proj) {
                return None;
            }
            Some(SessionlessOtelCandidate {
                key: key.clone(),
                exact_project: is_exact_copilot_project(ev.project.as_deref(), sess_proj),
                distance_secs: timestamp_distance_to_range(ev.ts_unix_secs, min_ts, max_ts),
                project: sess_proj.to_owned(),
            })
        })
        .collect();
    candidates.sort_by(|a, b| {
        (!a.exact_project)
            .cmp(&(!b.exact_project))
            .then_with(|| a.distance_secs.cmp(&b.distance_secs))
            .then_with(|| a.key.0.cmp(&b.key.0))
    });

    let mut remaining = ev.tokens;
    let mut matched_projects: BTreeSet<String> = BTreeSet::new();
    for candidate in candidates {
        if remaining.is_empty() {
            break;
        }
        if let Some(budget) = coverage.day_model_totals.get_mut(&candidate.key) {
            let before = remaining;
            remaining = reconcile_copilot_overlap(remaining, budget);
            if remaining != before && candidate.project != UNATTRIBUTED_PROJECT {
                matched_projects.insert(candidate.project);
            }
        }
    }
    let inherited_project = if ev.project.is_none() && matched_projects.len() == 1 {
        matched_projects.into_iter().next()
    } else {
        None
    };
    (remaining, inherited_project)
}

fn deduct_otel_from_shutdown_residuals(
    dates: &DateMapper,
    residuals: &mut [PendingShutdownResidual],
    ev: &CachedCopilotEvent,
    ev_date: &str,
    mut otel_budget: TokenCounts,
) -> Option<String> {
    if let Some(sid) = ev.session_id.as_deref() {
        for res in residuals {
            if otel_budget.is_empty() {
                break;
            }
            if res.tokens.is_empty()
                || res.session_id.as_deref() != Some(sid)
                || res.model != ev.model
            {
                continue;
            }
            let in_run_window = match res.run_start_unix_secs {
                Some(start_ts) => {
                    ev.ts_unix_secs >= start_ts && ev.ts_unix_secs <= res.shutdown_ts_unix_secs
                }
                None => {
                    ev.ts_unix_secs <= res.shutdown_ts_unix_secs
                        && dates.to_ymd(res.shutdown_ts_unix_secs) == ev_date
                }
            };
            if in_run_window {
                res.tokens = reconcile_copilot_overlap(res.tokens, &mut otel_budget);
            }
        }
        return None;
    }

    let mut matching: Vec<(bool, usize)> = residuals
        .iter()
        .enumerate()
        .filter_map(|(idx, res)| {
            if res.tokens.is_empty()
                || res.model != ev.model
                || !copilot_project_compatible(ev.project.as_deref(), &res.project)
            {
                return None;
            }
            let start_ts = res.run_start_unix_secs?;
            if ev.ts_unix_secs < start_ts || ev.ts_unix_secs > res.shutdown_ts_unix_secs {
                return None;
            }
            let exact = is_exact_copilot_project(ev.project.as_deref(), &res.project);
            Some((exact, idx))
        })
        .collect();
    matching.sort_by(|a, b| (!a.0).cmp(&(!b.0)).then_with(|| a.1.cmp(&b.1)));

    let mut inherited_project = None;
    for (_, idx) in matching {
        if otel_budget.is_empty() {
            break;
        }
        let res = &mut residuals[idx];
        let before = res.tokens;
        res.tokens = reconcile_copilot_overlap(res.tokens, &mut otel_budget);
        if res.tokens != before
            && inherited_project.is_none()
            && ev.project.is_none()
            && res.project != UNATTRIBUTED_PROJECT
        {
            inherited_project = Some(res.project.clone());
        }
    }
    inherited_project
}

fn collect_deduped_copilot_otel_events(
    ctx: &CopilotScanCtx<'_>,
    updates: &mut LedgerUpdates,
    seen: &mut SeenLedgerKeys,
    partial: &mut bool,
) -> Vec<CachedCopilotEvent> {
    let otel_roots = provider_retention_roots(ctx.fs, ctx.home, &[&[".copilot", "otel"]]);
    let otel_files = collect_copilot_otel_files(ctx.fs, ctx.home, ctx.cutoff_secs, partial);
    let mut keyed: BTreeMap<String, CachedCopilotEvent> = BTreeMap::new();
    let mut anon: Vec<CachedCopilotEvent> = Vec::new();

    for file in otel_files {
        seen.files.insert(file.path.clone());
        if !ctx.force
            && let Some(cached) = ctx.cache.files.get(&file.path)
            && cached.parser_rev == CURRENT_PARSER_REV
            && cached.zone_key == ctx.zone_key
            && cached.mtime_nanos == file.mtime_nanos
            && cached.file_size_bytes == file.file_size_bytes
        {
            let head_hash = resolve_live_head_hash(ctx.fs, &file, cached.head_hash.as_deref());
            backfill_file_rollup(cached, &file, head_hash.as_deref(), updates);
            seen.record_live_identity(LedgerFileScope::CopilotOtel, &file, head_hash.as_deref());
            for ev in &cached.copilot_events {
                insert_deduped_otel_event(ev.clone(), &mut keyed, &mut anon);
            }
            continue;
        }
        let parsed = match parse_copilot_otel_file(ctx.fs, &file.path, ctx.dates) {
            Ok(p) => p,
            Err(err) => {
                if is_read_failure(&err) {
                    *partial = true;
                }
                continue;
            }
        };
        let head_hash = file
            .file_id
            .and_then(|_| compute_file_head_hash(ctx.fs, &file.path));
        seen.record_live_identity(LedgerFileScope::CopilotOtel, &file, head_hash.as_deref());
        for ev in &parsed.copilot_events {
            insert_deduped_otel_event(ev.clone(), &mut keyed, &mut anon);
        }
        *partial |= parsed.partial;
        updates.files_put.insert(
            file.path.clone(),
            make_copilot_cached_rollup(&file, head_hash, ctx.zone_key, parsed),
        );
    }
    for (path, cached) in &ctx.cache.files {
        if seen.files.contains(path)
            || seen.matches_live_alias(
                LedgerFileScope::CopilotOtel,
                cached.file_id,
                cached.head_hash.as_deref(),
                cached.mtime_nanos,
                cached.file_size_bytes,
            )
            || !path_under_any_root(path, &otel_roots)
        {
            continue;
        }
        let mtime_secs = u64::try_from(cached.mtime_nanos / 1_000_000_000).unwrap_or(0);
        if mtime_secs < ctx.max_retention_cutoff || !is_missing_on_disk(ctx.fs, path) {
            continue;
        }
        for ev in &cached.copilot_events {
            insert_deduped_otel_event(ev.clone(), &mut keyed, &mut anon);
        }
    }

    let mut all_events = anon;
    all_events.extend(keyed.into_values());
    // Reconcile session-ID-tagged spans first so sessionless fallback matching only sees leftovers.
    all_events.sort_by(|a, b| {
        a.session_id
            .is_none()
            .cmp(&b.session_id.is_none())
            .then_with(|| a.ts_unix_secs.cmp(&b.ts_unix_secs))
            .then_with(|| a.span_id.cmp(&b.span_id))
            .then_with(|| a.model.cmp(&b.model))
    });
    all_events
}

fn scan_copilot_otel(
    ctx: &CopilotScanCtx<'_>,
    updates: &mut LedgerUpdates,
    seen: &mut SeenLedgerKeys,
    mut coverage: CopilotSessionCoverage,
    partial: &mut bool,
    recent_tokens: &mut u64,
) -> Vec<SpendRollupEntry> {
    let all_events = collect_deduped_copilot_otel_events(ctx, updates, seen, partial);

    let mut bag = RollupBag::default();
    for ev in all_events {
        let date = ctx.dates.to_ymd(ev.ts_unix_secs);
        // Reconcile overlapping `assistant.usage` and OTel spans using inclusive input/output totals
        // so mismatched cache/reasoning detail never double-counts.
        let (tokens, usage_project) =
            reconcile_otel_against_session_usage(&mut coverage, &ev, &date);
        if tokens.is_empty() {
            continue;
        }
        if !ev.ts_inferred && is_in_recent_window(ev.ts_unix_secs, ctx.now_secs) {
            *recent_tokens = recent_tokens.saturating_add(tokens.total());
        }
        // Deduct newly emitted OTel spans from matching run-level shutdown residuals across
        // `[run_start, shutdown_ts]` so overnight shutdown summaries never double-count pre-midnight spans.
        let residual_project = deduct_otel_from_shutdown_residuals(
            ctx.dates,
            &mut coverage.shutdown_residuals,
            &ev,
            &date,
            tokens,
        );
        let project = ev
            .project
            .as_deref()
            .or_else(|| {
                ev.session_id
                    .as_deref()
                    .and_then(|sid| coverage.session_projects.get(sid).map(String::as_str))
            })
            .or(residual_project.as_deref())
            .or(usage_project.as_deref())
            .unwrap_or(UNATTRIBUTED_PROJECT)
            .to_owned();
        bag.add_with_estimated(date, ev.model, project, tokens, 0, None, ev.ts_inferred);
    }

    for res in coverage.shutdown_residuals {
        if res.tokens.is_empty() {
            continue;
        }
        if !res.ts_inferred {
            *recent_tokens = recent_tokens
                .saturating_add(recent_tokens_for_shutdown_residual(&res, ctx.now_secs));
        }
        let date = ctx.dates.to_ymd(res.shutdown_ts_unix_secs);
        bag.add_with_estimated(
            date,
            res.model,
            res.project,
            res.tokens,
            0,
            None,
            res.ts_inferred,
        );
    }
    bag.into_entries(ProviderId::GitHubCopilot)
}

fn scan_copilot_spend_logs(
    ctx: &CopilotScanCtx<'_>,
    updates: &mut LedgerUpdates,
    seen: &mut SeenLedgerKeys,
    partial: &mut bool,
    recent_tokens: &mut u64,
) -> Vec<SpendRollupEntry> {
    let (mut entries, coverage) =
        scan_copilot_session_state(ctx, updates, seen, partial, recent_tokens);
    entries.extend(scan_copilot_otel(
        ctx,
        updates,
        seen,
        coverage,
        partial,
        recent_tokens,
    ));
    entries
}

// --- 5. OpenCode Go (`opencode stats --days N --json --models --cost`) ---

#[derive(Debug, Deserialize)]
struct OpenCodeStatsPayload {
    #[serde(default)]
    activity: Vec<OpenCodeActivityDay>,
    #[serde(default)]
    models: OpenCodeModelsField,
    #[serde(default)]
    tokens: Option<OpenCodeTokenStat>,
    #[serde(default)]
    cost: Option<Box<serde_json::value::RawValue>>,
}

#[derive(Debug)]
enum OpenCodeModelsField {
    List(Vec<OpenCodeModelStat>),
    Map(BTreeMap<String, OpenCodeModelStat>),
}

impl<'de> Deserialize<'de> for OpenCodeModelsField {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct ModelsVisitor;

        impl<'de> serde::de::Visitor<'de> for ModelsVisitor {
            type Value = OpenCodeModelsField;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a sequence or map of OpenCode model statistics")
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                let mut out = Vec::new();
                while let Some(item) = seq.next_element()? {
                    out.push(item);
                }
                Ok(OpenCodeModelsField::List(out))
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut out = BTreeMap::new();
                while let Some((k, v)) = map.next_entry()? {
                    out.insert(k, v);
                }
                Ok(OpenCodeModelsField::Map(out))
            }
        }

        // Manual visitor avoids `serde(untagged)` Content buffering, which rejects `RawValue`.
        deserializer.deserialize_any(ModelsVisitor)
    }
}

impl Default for OpenCodeModelsField {
    fn default() -> Self {
        Self::List(Vec::new())
    }
}

impl OpenCodeModelsField {
    fn into_vec(self) -> Vec<OpenCodeModelStat> {
        match self {
            Self::List(v) => v,
            Self::Map(m) => m.into_values().collect(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct OpenCodeActivityDay {
    #[serde(default)]
    date: String,
    #[serde(default)]
    steps: u64,
}

#[derive(Debug, Deserialize)]
struct OpenCodeModelStat {
    #[serde(default)]
    model: Option<OpenCodeModelMeta>,
    #[serde(default)]
    tokens: Option<OpenCodeTokenStat>,
    #[serde(default)]
    cost: Option<Box<serde_json::value::RawValue>>,
}

#[derive(Debug, Deserialize)]
struct OpenCodeModelMeta {
    #[serde(default)]
    id: String,
    #[serde(default, rename = "providerID")]
    provider_id: String,
}

#[derive(Debug, Default, Deserialize)]
struct OpenCodeTokenStat {
    #[serde(default)]
    input: u64,
    #[serde(default)]
    output: u64,
    #[serde(default)]
    reasoning: u64,
    #[serde(default)]
    cache: Option<OpenCodeCacheStat>,
}

#[derive(Debug, Default, Deserialize)]
struct OpenCodeCacheStat {
    #[serde(default)]
    read: u64,
    #[serde(default)]
    write: u64,
}

fn to_opencode_counts(stat: &OpenCodeTokenStat) -> TokenCounts {
    let (read, write) = stat.cache.as_ref().map_or((0, 0), |c| (c.read, c.write));
    TokenCounts {
        input: stat.input,
        output: stat.output,
        cache_read: read,
        cache_write: write,
        reasoning: stat.reasoning,
    }
}

const fn sub_counts(a: TokenCounts, b: TokenCounts) -> TokenCounts {
    TokenCounts {
        input: a.input.saturating_sub(b.input),
        output: a.output.saturating_sub(b.output),
        cache_read: a.cache_read.saturating_sub(b.cache_read),
        cache_write: a.cache_write.saturating_sub(b.cache_write),
        reasoning: a.reasoning.saturating_sub(b.reasoning),
    }
}

fn scale_count(total: u64, weight: u64, weight_sum: u64) -> u64 {
    if weight_sum == 0 || total == 0 {
        return 0;
    }
    let val = u128::from(total).saturating_mul(u128::from(weight)) / u128::from(weight_sum);
    u64::try_from(val).unwrap_or(u64::MAX)
}

fn scale_pico(total_pico: u128, weight: u64, weight_sum: u64) -> u128 {
    if weight_sum == 0 || total_pico == 0 || weight == 0 {
        return 0;
    }
    let w = u128::from(weight);
    let ws = u128::from(weight_sum);
    let q = total_pico / ws;
    let r = total_pico % ws;
    q.saturating_mul(w).saturating_add(r.saturating_mul(w) / ws)
}

enum OpenCodeProbeOutcome {
    Ok(OpenCodeStatsPayload),
    NotInstalled,
    Failed,
}

impl OpenCodeProbeOutcome {
    fn into_option(self) -> Option<OpenCodeStatsPayload> {
        match self {
            Self::Ok(p) => Some(p),
            Self::NotInstalled | Self::Failed => None,
        }
    }

    const fn is_failed(&self) -> bool {
        matches!(self, Self::Failed)
    }
}

fn run_opencode_stats(cmd: &dyn CommandRunner, days_arg: &str) -> OpenCodeProbeOutcome {
    match cmd.run(
        "opencode",
        &["stats", "--days", days_arg, "--json", "--models", "--cost"],
        OPENCODE_TIMEOUT_MS,
    ) {
        Ok(out) if out.exit_code == 0 => serde_json::from_str::<OpenCodeStatsPayload>(&out.stdout)
            .map_or(OpenCodeProbeOutcome::Failed, OpenCodeProbeOutcome::Ok),
        Err(CommandError::NotFound(_)) => OpenCodeProbeOutcome::NotInstalled,
        Ok(_) | Err(_) => OpenCodeProbeOutcome::Failed,
    }
}

fn normalize_opencode_proj(provider_id: &str) -> String {
    let trimmed = provider_id.trim();
    if trimmed.is_empty() {
        "opencode".to_owned()
    } else {
        trimmed.to_owned()
    }
}

#[derive(Clone, Default)]
struct OpenCodeKeyTotal {
    tokens: TokenCounts,
    cost: ExactMicroDelta,
    has_reported_cost: bool,
    unreported_tokens: TokenCounts,
}

impl OpenCodeKeyTotal {
    const fn is_partially_priced(&self) -> bool {
        self.has_reported_cost && !self.unreported_tokens.is_empty()
    }

    fn reported_cost(&self) -> Option<ExactMicroDelta> {
        if self.has_reported_cost {
            Some(self.cost.clone())
        } else {
            None
        }
    }

    fn as_pair(&self) -> (TokenCounts, Option<ExactMicroDelta>) {
        (self.tokens, self.reported_cost())
    }

    fn reported_pair(&self) -> (TokenCounts, Option<ExactMicroDelta>) {
        (
            sub_counts(self.tokens, self.unreported_tokens),
            self.reported_cost(),
        )
    }

    const fn unreported_pair(&self) -> (TokenCounts, Option<ExactMicroDelta>) {
        (self.unreported_tokens, None)
    }
}

#[derive(Default)]
struct OpenCodeAcc {
    tokens: TokenCounts,
    cost: ExactMicroDecimal,
    has_reported_cost: bool,
    unreported_tokens: TokenCounts,
}

type OpenCodeModelTotals = BTreeMap<(String, String), OpenCodeKeyTotal>;

/// Aggregates `opencode stats` model entries by `(provider_id, model_id)` so multiple variants
/// of the same model never cause today's or 7-day totals to be subtracted more than once.
fn aggregate_opencode_models(models: Vec<OpenCodeModelStat>) -> OpenCodeModelTotals {
    let mut accs: BTreeMap<(String, String), OpenCodeAcc> = BTreeMap::new();
    for entry in models {
        let Some(meta) = entry.model else {
            continue;
        };
        if meta.id.trim().is_empty() {
            continue;
        }
        let counts = entry
            .tokens
            .as_ref()
            .map_or_else(TokenCounts::default, to_opencode_counts);
        let parsed_cost = entry
            .cost
            .as_deref()
            .and_then(|raw| ExactMicroDecimal::parse_positive_json_number(raw.get()));
        // Preserve explicitly present zero-valued keys so reconciliation can distinguish them
        // from omitted keys; empty outputs are suppressed during emission.
        let proj = normalize_opencode_proj(&meta.provider_id);
        let slot = accs.entry((proj, meta.id)).or_default();
        slot.tokens = slot.tokens.saturating_add(counts);
        if let Some(cost) = parsed_cost {
            slot.cost.add_assign(&cost);
            slot.has_reported_cost = true;
        } else if !counts.is_empty() {
            slot.unreported_tokens = slot.unreported_tokens.saturating_add(counts);
        }
    }
    accs.into_iter()
        .map(|(k, acc)| {
            let cost = if acc.has_reported_cost {
                ExactMicroDelta::from_decimal(acc.cost)
            } else {
                ExactMicroDelta::default()
            };
            (
                k,
                OpenCodeKeyTotal {
                    tokens: acc.tokens,
                    cost,
                    has_reported_cost: acc.has_reported_cost,
                    unreported_tokens: acc.unreported_tokens,
                },
            )
        })
        .collect()
}

struct OpenCodePayloadTotals {
    models: OpenCodeModelTotals,
    top_tokens: TokenCounts,
    own_model_tokens: TokenCounts,
    top_cost: Option<ExactMicroDelta>,
    own_accounted_cost: ExactMicroDelta,
}

/// Parses an `OpenCode` stats payload into per-model totals plus raw top-level aggregate totals
/// so compaction/other residual tokens and costs are computed after cross-horizon model reconciliation.
fn aggregate_opencode_payload(payload: OpenCodeStatsPayload) -> OpenCodePayloadTotals {
    let models = aggregate_opencode_models(payload.models.into_vec());
    let mut own_model_tokens = TokenCounts::default();
    let mut own_accounted_cost = ExactMicroDelta::default();
    for ((_, model_id), entry) in &models {
        own_model_tokens = own_model_tokens.saturating_add(entry.tokens);
        if entry.has_reported_cost {
            own_accounted_cost.add_assign(&entry.cost);
        }
        if !entry.unreported_tokens.is_empty()
            && let Some(pricing) = lookup_model_pricing(model_id)
        {
            own_accounted_cost.add_assign(&ExactMicroDelta::from_pico(
                pricing.estimate_cost_pico(entry.unreported_tokens),
            ));
        }
    }

    let top_tokens = payload
        .tokens
        .as_ref()
        .map_or_else(TokenCounts::default, to_opencode_counts);
    let top_cost = payload
        .cost
        .as_deref()
        .and_then(|raw| ExactMicroDecimal::parse_positive_json_number(raw.get()))
        .map(ExactMicroDelta::from_decimal);
    OpenCodePayloadTotals {
        models,
        top_tokens,
        own_model_tokens,
        top_cost,
        own_accounted_cost,
    }
}

fn resolve_opencode_residual(
    horizon: &OpenCodePayloadTotals,
    emitted_tokens: TokenCounts,
    emitted_cost: &ExactMicroDelta,
    use_own_floor: bool,
    all_emitted_reported: bool,
) -> OpenCodeKeyTotal {
    let accounted_tokens = if use_own_floor {
        max_counts(emitted_tokens, horizon.own_model_tokens)
    } else {
        emitted_tokens
    };
    let residual_tokens = sub_counts(horizon.top_tokens, accounted_tokens);
    let accounted = if use_own_floor && horizon.own_accounted_cost > *emitted_cost {
        &horizon.own_accounted_cost
    } else {
        emitted_cost
    };
    let residual_cost = if !residual_tokens.is_empty() || all_emitted_reported {
        horizon
            .top_cost
            .as_ref()
            .filter(|tc| *tc > accounted)
            .map(|tc| tc.saturating_sub(accounted))
            .filter(|delta| !delta.is_zero())
    } else {
        None
    };
    let has_reported_cost = residual_cost.is_some();
    OpenCodeKeyTotal {
        tokens: residual_tokens,
        cost: residual_cost.unwrap_or_default(),
        has_reported_cost,
        unreported_tokens: if has_reported_cost {
            TokenCounts::default()
        } else {
            residual_tokens
        },
    }
}

fn filter_activity_range(
    days: &[(i64, String, u64)],
    min_day: i64,
    max_day: i64,
) -> Vec<(String, u64)> {
    days.iter()
        .filter(|(d, _, _)| *d >= min_day && *d <= max_day)
        .map(|(_, s, w)| (s.clone(), *w))
        .collect()
}

fn collect_opencode_valid_days(
    activity: &[OpenCodeActivityDay],
    earliest_day: i64,
    today_day: i64,
) -> Vec<(i64, String, u64)> {
    activity
        .iter()
        .filter_map(|a| {
            let d = ymd_to_days_since_epoch(&a.date)?;
            (a.steps > 0 && d >= earliest_day && d <= today_day).then_some((
                d,
                a.date.clone(),
                a.steps,
            ))
        })
        .collect()
}

struct OpenCodeHorizons {
    today: Option<OpenCodePayloadTotals>,
    week: Option<OpenCodePayloadTotals>,
    period: OpenCodePayloadTotals,
    activity: Vec<(i64, String, u64)>,
}

#[derive(Clone, Copy)]
enum OpenCodeBandSlot {
    Today,
    Mid,
    Outer,
}

#[derive(Default, Clone)]
struct OpenCodeBandCosts {
    today_tokens: TokenCounts,
    mid_tokens: TokenCounts,
    outer_tokens: TokenCounts,
    today: ExactMicroDelta,
    mid: ExactMicroDelta,
    outer: ExactMicroDelta,
    today_has_unreported: bool,
    mid_has_unreported: bool,
    outer_has_unreported: bool,
}

impl OpenCodeBandCosts {
    fn record(
        &mut self,
        slot: OpenCodeBandSlot,
        model_id: &str,
        counts: TokenCounts,
        reported: Option<&ExactMicroDelta>,
    ) {
        if counts.is_empty() && reported.is_none_or(ExactMicroDelta::is_zero) {
            return;
        }
        let (tok_slot, cost_slot, unrep_slot) = match slot {
            OpenCodeBandSlot::Today => (
                &mut self.today_tokens,
                &mut self.today,
                &mut self.today_has_unreported,
            ),
            OpenCodeBandSlot::Mid => (
                &mut self.mid_tokens,
                &mut self.mid,
                &mut self.mid_has_unreported,
            ),
            OpenCodeBandSlot::Outer => (
                &mut self.outer_tokens,
                &mut self.outer,
                &mut self.outer_has_unreported,
            ),
        };
        *tok_slot = tok_slot.saturating_add(counts);
        if let Some(cost) = reported {
            cost_slot.add_assign(cost);
        } else if !counts.is_empty() {
            *unrep_slot = true;
            if let Some(pricing) = lookup_model_pricing(model_id) {
                cost_slot.add_assign(&ExactMicroDelta::from_pico(
                    pricing.estimate_cost_pico(counts),
                ));
            }
        }
    }

    fn merge_from(&mut self, other: &Self) {
        self.today_tokens = self.today_tokens.saturating_add(other.today_tokens);
        self.mid_tokens = self.mid_tokens.saturating_add(other.mid_tokens);
        self.outer_tokens = self.outer_tokens.saturating_add(other.outer_tokens);
        self.today.add_assign(&other.today);
        self.mid.add_assign(&other.mid);
        self.outer.add_assign(&other.outer);
        self.today_has_unreported |= other.today_has_unreported;
        self.mid_has_unreported |= other.mid_has_unreported;
        self.outer_has_unreported |= other.outer_has_unreported;
    }

    const fn cumulative_mid_tokens(&self) -> TokenCounts {
        self.today_tokens.saturating_add(self.mid_tokens)
    }

    const fn cumulative_outer_tokens(&self) -> TokenCounts {
        self.cumulative_mid_tokens()
            .saturating_add(self.outer_tokens)
    }

    fn cumulative_mid(&self) -> ExactMicroDelta {
        self.today.plus(&self.mid)
    }

    fn cumulative_outer(&self) -> ExactMicroDelta {
        self.cumulative_mid().plus(&self.outer)
    }
}

#[derive(Default)]
struct DeferredDayBand {
    reported: Vec<(String, TokenCounts, ExactMicroDelta)>,
    catalog: BTreeMap<String, TokenCounts>,
}

#[derive(Default)]
struct OpenCodeBandCollector {
    immediate: RollupBag,
    deferred: BTreeMap<Vec<(String, u64)>, DeferredDayBand>,
    band_costs: OpenCodeBandCosts,
    today_model_dropped: bool,
}

impl OpenCodeBandCollector {
    #[allow(
        clippy::too_many_arguments,
        reason = "band collector records emitted band slot alongside days, tokens, and reported cost"
    )]
    fn push(
        &mut self,
        slot: Option<OpenCodeBandSlot>,
        days: &[(String, u64)],
        fallback_date: &str,
        estimated_fallback: bool,
        model_id: &str,
        counts: TokenCounts,
        reported: Option<ExactMicroDelta>,
    ) {
        if counts.is_empty() && reported.as_ref().is_none_or(ExactMicroDelta::is_zero) {
            return;
        }
        if let Some(band_slot) = slot {
            self.band_costs
                .record(band_slot, model_id, counts, reported.as_ref());
        }
        if !days.iter().any(|(_, weight)| *weight > 0) {
            self.immediate.add_with_estimated(
                fallback_date.to_owned(),
                model_id.to_owned(),
                UNATTRIBUTED_PROJECT.to_owned(),
                counts,
                0,
                reported,
                estimated_fallback,
            );
            return;
        }
        let deferred_slot = self.deferred.entry(days.to_vec()).or_default();
        if let Some(cost) = reported {
            deferred_slot
                .reported
                .push((model_id.to_owned(), counts, cost));
        } else {
            let entry = deferred_slot
                .catalog
                .entry(model_id.to_owned())
                .or_default();
            *entry = entry.saturating_add(counts);
        }
    }

    fn flush_into(self, bag: &mut RollupBag) {
        for ((date, model, project, has_reported, estimated), (tokens, cw1h, cost)) in
            self.immediate.map
        {
            bag.add_with_estimated(
                date,
                model,
                project,
                tokens,
                cw1h,
                has_reported.then_some(cost),
                estimated,
            );
        }
        for (days, band) in self.deferred {
            let weight_sum = days
                .iter()
                .fold(0_u64, |acc, (_, s)| acc.saturating_add(*s));
            let estimated = days.len() > 1;
            if !band.reported.is_empty() {
                flush_deferred_reported_band(bag, &days, weight_sum, estimated, band.reported);
            }
            for (model_id, counts) in band.catalog {
                let mut remaining = counts;
                for (index, (date, steps)) in days.iter().enumerate() {
                    let daily = if index + 1 == days.len() {
                        remaining
                    } else {
                        weighted_tokens(counts, remaining, *steps, weight_sum)
                    };
                    remaining = sub_counts(remaining, daily);
                    bag.add_with_estimated(
                        date.clone(),
                        model_id.clone(),
                        UNATTRIBUTED_PROJECT.to_owned(),
                        daily,
                        0,
                        None,
                        estimated,
                    );
                }
            }
        }
    }
}

fn flush_deferred_reported_band(
    bag: &mut RollupBag,
    days: &[(String, u64)],
    weight_sum: u64,
    estimated: bool,
    reported: Vec<(String, TokenCounts, ExactMicroDelta)>,
) {
    let mut total_tok = TokenCounts::default();
    let mut total_cost = ExactMicroDelta::default();
    let mut rem_models: Vec<(String, TokenCounts, ExactMicroDelta)> = Vec::new();
    for (model_id, counts, cost) in reported {
        total_tok = total_tok.saturating_add(counts);
        total_cost.add_assign(&cost);
        if let Some(existing) = rem_models.iter_mut().find(|(m, _, _)| *m == model_id) {
            existing.1 = existing.1.saturating_add(counts);
            existing.2.add_assign(&cost);
        } else {
            rem_models.push((model_id, counts, cost));
        }
    }
    let rem_pico = total_cost.to_pico_trunc();
    let mut left_tok = total_tok;
    let mut left_cost = total_cost;
    let last_idx = days.len().saturating_sub(1);
    for (idx, (date, steps)) in days.iter().enumerate() {
        let (mut day_tok, mut day_cost) = if idx == last_idx {
            (
                std::mem::take(&mut left_tok),
                std::mem::take(&mut left_cost),
            )
        } else {
            let dt = weighted_tokens(total_tok, left_tok, *steps, weight_sum);
            let dc = ExactMicroDelta::from_pico(scale_pico(rem_pico, *steps, weight_sum))
                .min(left_cost.clone());
            left_tok = sub_counts(left_tok, dt);
            left_cost = left_cost.saturating_sub(&dc);
            (dt, dc)
        };
        for (model_id, m_tok, m_cost) in &mut rem_models {
            if day_tok.is_empty() && day_cost.is_zero() {
                break;
            }
            let take_tok = min_counts(*m_tok, day_tok);
            let take_cost = m_cost.clone().min(day_cost.clone());
            if !take_tok.is_empty() || !take_cost.is_zero() {
                *m_tok = sub_counts(*m_tok, take_tok);
                *m_cost = m_cost.saturating_sub(&take_cost);
                day_tok = sub_counts(day_tok, take_tok);
                day_cost = day_cost.saturating_sub(&take_cost);
                bag.add_with_estimated(
                    date.clone(),
                    model_id.clone(),
                    UNATTRIBUTED_PROJECT.to_owned(),
                    take_tok,
                    0,
                    Some(take_cost),
                    estimated,
                );
            }
        }
    }
}

fn weighted_tokens(
    total: TokenCounts,
    remaining: TokenCounts,
    steps: u64,
    weight_sum: u64,
) -> TokenCounts {
    let share = |n| scale_count(n, steps, weight_sum);
    min_counts(
        remaining,
        TokenCounts {
            input: share(total.input),
            output: share(total.output),
            cache_read: share(total.cache_read),
            cache_write: share(total.cache_write),
            reasoning: share(total.reasoning),
        },
    )
}

const fn tok_le(a: TokenCounts, b: TokenCounts) -> bool {
    a.input <= b.input
        && a.output <= b.output
        && a.cache_read <= b.cache_read
        && a.cache_write <= b.cache_write
        && a.reasoning <= b.reasoning
}

struct OpenCodeThreeBandCtx<'a> {
    today_date: &'a str,
    today_probe_ok: bool,
    mid_days_excl_today: &'a [(String, u64)],
    mid_days_incl_today: &'a [(String, u64)],
    outer_days: &'a [(String, u64)],
    fallback_mid: &'a str,
    fallback_outer: &'a str,
}

// Horizons are cumulative. A missing cost means catalog pricing, distinct from a reported zero.
type OpenCodeHorizon = (TokenCounts, Option<ExactMicroDelta>);

fn split_reported_mid_for_missing_today(
    model_id: &str,
    tc: TokenCounts,
    (mc, mcost): (TokenCounts, &ExactMicroDelta),
) -> (ExactMicroDelta, ExactMicroDelta) {
    if let Some(p) = lookup_model_pricing(model_id) {
        let est_t = ExactMicroDelta::from_pico(p.estimate_cost_pico(tc));
        if est_t <= *mcost {
            let rem = mcost.saturating_sub(&est_t);
            return (est_t, rem);
        }
    }
    let (sa, sb, _) = alloc_three_way(mcost, tc.total(), sub_counts(mc, tc).total(), 0);
    (sa, sb)
}

// Return disjoint costs for today, the rest of the middle window, and the older days.
// Only coherent observations can be cached. Estimates fill gaps for this display only.
fn opencode_band_costs(
    model_id: &str,
    (tc, today): OpenCodeHorizon,
    (mc, mid): OpenCodeHorizon,
    (oc, outer): OpenCodeHorizon,
) -> ([Option<ExactMicroDelta>; 3], bool) {
    let mid_tokens = sub_counts(mc, tc).total();
    let outer_tokens = sub_counts(oc, mc).total();
    let reported = |(a, b, c)| [Some(a), Some(b), Some(c)];
    let split_all = |cost: &ExactMicroDelta| {
        reported(alloc_three_way(cost, tc.total(), mid_tokens, outer_tokens))
    };
    let zero = ExactMicroDelta::default();
    let costs = match (today, mid, outer) {
        (None, None, None) => return ([None, None, None], true),
        (today, Some(m), outer)
            if today.as_ref().is_none_or(|t| t <= &m) && outer.as_ref().is_none_or(|o| &m <= o) =>
        {
            let known_today = today.is_some() || tc.is_empty();
            let (a, b) = if known_today {
                let t = today.unwrap_or_default();
                let delta = m.saturating_sub(&t);
                (t, delta)
            } else {
                split_reported_mid_for_missing_today(model_id, tc, (mc, &m))
            };
            let older = outer.map(|o| o.saturating_sub(&m));
            let complete = known_today && older.is_some();
            return ([Some(a), Some(b), older], complete);
        }
        (None, None, Some(o)) if mc.is_empty() => return (reported((zero.clone(), zero, o)), true),
        (None, None, Some(o)) => {
            if let Some(p) = lookup_model_pricing(model_id)
                && let t = ExactMicroDelta::from_pico(p.estimate_cost_pico(tc))
                && let m = ExactMicroDelta::from_pico(p.estimate_cost_pico(mc))
                && t <= m
                && m <= o
            {
                let delta = m.saturating_sub(&t);
                reported((t, delta, o.saturating_sub(&m)))
            } else {
                split_all(&o)
            }
        }
        (today, _, None) => [Some(today.unwrap_or_default()), None, None],
        // Preserve consistent endpoints even when the middle observation is unusable.
        (Some(t), mid, Some(o)) if t <= o => {
            let diff = o.saturating_sub(&t);
            if mid.is_none()
                && let Some(p) = lookup_model_pricing(model_id)
                && let estimate = ExactMicroDelta::from_pico(
                    p.estimate_cost_pico(mc)
                        .saturating_sub(p.estimate_cost_pico(tc)),
                )
                && let cumulative = t.plus(&estimate)
                && cumulative <= o
            {
                reported((t, estimate, o.saturating_sub(&cumulative)))
            } else {
                let (_, b, c) = alloc_three_way(&diff, 0, mid_tokens, outer_tokens);
                reported((t, b, c))
            }
        }
        (Some(t), mid, Some(_)) => {
            let delta = mid.unwrap_or_default().saturating_sub(&t);
            reported((t, delta, zero))
        }
        (None, Some(_), Some(o)) => split_all(&o),
    };
    (costs, false)
}

fn emit_opencode_three_band_key(
    collector: &mut OpenCodeBandCollector,
    ctx: &OpenCodeThreeBandCtx<'_>,
    model_id: &str,
    mut today: OpenCodeHorizon,
    mut mid: OpenCodeHorizon,
    mut outer: OpenCodeHorizon,
) -> bool {
    // Normalize lagging windows once, keeping the compatible inner observations.
    let mut cacheable = tok_le(mid.0, outer.0);
    if !cacheable {
        outer = mid.clone();
    }
    let exclude_today = ctx.today_probe_ok && tok_le(today.0, outer.0);
    if !tok_le(today.0, mid.0) {
        if exclude_today {
            mid = today.clone();
        } else {
            if !today.0.is_empty() || today.1.as_ref().is_some_and(|c| !c.is_zero()) {
                collector.today_model_dropped = true;
            }
            today = (TokenCounts::default(), None);
        }
        cacheable = false;
    }
    let (tc, mut tcost) = today;
    let (mc, mut mcost) = mid;
    let (oc, ocost) = outer;
    if !tc.is_empty() && tc == mc && tcost.is_some() && mcost.is_none() {
        mcost.clone_from(&tcost);
        cacheable = false;
    }
    if !mc.is_empty() && mc == oc {
        if mcost.is_none() && ocost.is_some() {
            mcost.clone_from(&ocost);
        } else if mcost.is_some() && ocost != mcost {
            cacheable = false;
        }
    }
    if !tc.is_empty() && tc == mc {
        if tcost.is_none() && mcost.is_some() {
            tcost.clone_from(&mcost);
        } else if tcost.is_some() && mcost != tcost {
            cacheable = false;
        }
    }

    let ([a, b, c], consistent) =
        opencode_band_costs(model_id, (tc, tcost), (mc, mcost), (oc, ocost));
    let mid_days = if exclude_today {
        ctx.mid_days_excl_today
    } else {
        ctx.mid_days_incl_today
    };
    collector.push(
        Some(OpenCodeBandSlot::Today),
        &[],
        ctx.today_date,
        !ctx.today_probe_ok,
        model_id,
        tc,
        a,
    );
    collector.push(
        Some(OpenCodeBandSlot::Mid),
        mid_days,
        ctx.fallback_mid,
        true,
        model_id,
        sub_counts(mc, tc),
        b,
    );
    collector.push(
        Some(OpenCodeBandSlot::Outer),
        ctx.outer_days,
        ctx.fallback_outer,
        true,
        model_id,
        sub_counts(oc, mc),
        c,
    );
    cacheable && consistent
}

fn augment_partial_total(
    v: &OpenCodeKeyTotal,
    model_id: &str,
) -> (TokenCounts, Option<ExactMicroDelta>) {
    let extra = if v.is_partially_priced() {
        lookup_model_pricing(model_id).map_or(0, |p| p.estimate_cost_pico(v.unreported_tokens))
    } else {
        0
    };
    let cost = v.reported_cost().map(|c| {
        if extra > 0 {
            c.plus(&ExactMicroDelta::from_pico(extra))
        } else {
            c
        }
    });
    (v.tokens, cost)
}

const fn max_counts(a: TokenCounts, b: TokenCounts) -> TokenCounts {
    TokenCounts {
        input: if a.input > b.input { a.input } else { b.input },
        output: if a.output > b.output {
            a.output
        } else {
            b.output
        },
        cache_read: if a.cache_read > b.cache_read {
            a.cache_read
        } else {
            b.cache_read
        },
        cache_write: if a.cache_write > b.cache_write {
            a.cache_write
        } else {
            b.cache_write
        },
        reasoning: if a.reasoning > b.reasoning {
            a.reasoning
        } else {
            b.reasoning
        },
    }
}

fn effective_opencode_unreported(
    ctx: &OpenCodeThreeBandCtx<'_>,
    tv: &OpenCodeKeyTotal,
    mv: &OpenCodeKeyTotal,
    ov: &OpenCodeKeyTotal,
) -> (TokenCounts, TokenCounts) {
    let mut eff_today = tv.clone();
    let mut eff_mid = mv.clone();
    let mut eff_outer = ov.clone();
    if !tok_le(eff_mid.tokens, eff_outer.tokens) {
        eff_outer = eff_mid.clone();
    }
    if !tok_le(eff_today.tokens, eff_mid.tokens) {
        if ctx.today_probe_ok && tok_le(eff_today.tokens, eff_outer.tokens) {
            eff_mid = eff_today.clone();
        } else {
            eff_today = OpenCodeKeyTotal::default();
        }
    }
    let rem_unrep = max_counts(
        eff_today.unreported_tokens,
        max_counts(eff_mid.unreported_tokens, eff_outer.unreported_tokens),
    );
    (eff_today.unreported_tokens, rem_unrep)
}

fn peel_unpriced_from_tmp_bag(
    tmp_bag: &mut RollupBag,
    keys: &[RollupKey],
    budget: &mut TokenCounts,
) -> Vec<(String, String, String, bool, TokenCounts)> {
    let mut peeled = Vec::new();
    for key in keys {
        if budget.is_empty() {
            break;
        }
        if let Some(val) = tmp_bag.map.get_mut(key) {
            let take = min_counts(val.0, *budget);
            if !take.is_empty() {
                val.0 = sub_counts(val.0, take);
                *budget = sub_counts(*budget, take);
                peeled.push((key.0.clone(), key.1.clone(), key.2.clone(), key.4, take));
            }
        }
    }
    peeled
}

fn emit_opencode_unpriced_partial_fallback(
    collector: &mut OpenCodeBandCollector,
    ctx: &OpenCodeThreeBandCtx<'_>,
    model_id: &str,
    tv: &OpenCodeKeyTotal,
    mv: &OpenCodeKeyTotal,
    ov: &OpenCodeKeyTotal,
) {
    let mut tmp_collector = OpenCodeBandCollector::default();
    let _ = emit_opencode_three_band_key(
        &mut tmp_collector,
        ctx,
        model_id,
        tv.as_pair(),
        mv.as_pair(),
        ov.as_pair(),
    );
    let tmp_costs = tmp_collector.band_costs.clone();
    collector.today_model_dropped |= tmp_collector.today_model_dropped;
    let mut tmp_bag = RollupBag::default();
    tmp_collector.flush_into(&mut tmp_bag);
    collector.band_costs.merge_from(&tmp_costs);
    let (today_unrep, mut rem_unrep) = effective_opencode_unreported(ctx, tv, mv, ov);
    for ((_, _, _, has_reported, _), (tokens, _, _)) in &tmp_bag.map {
        if !has_reported {
            rem_unrep = sub_counts(rem_unrep, *tokens);
        }
    }
    let mut today_keys = Vec::new();
    let mut other_keys = Vec::new();
    for key in tmp_bag.map.keys() {
        if key.3 {
            if key.0 == ctx.today_date {
                today_keys.push(key.clone());
            } else {
                other_keys.push(key.clone());
            }
        }
    }
    let mut peeled = Vec::new();
    if !today_unrep.is_empty() && !rem_unrep.is_empty() {
        let target = min_counts(today_unrep, rem_unrep);
        let mut today_budget = target;
        peeled.extend(peel_unpriced_from_tmp_bag(
            &mut tmp_bag,
            &today_keys,
            &mut today_budget,
        ));
        let taken_today = sub_counts(target, today_budget);
        rem_unrep = sub_counts(rem_unrep, taken_today);
    }
    peeled.extend(peel_unpriced_from_tmp_bag(
        &mut tmp_bag,
        &other_keys,
        &mut rem_unrep,
    ));
    peeled.extend(peel_unpriced_from_tmp_bag(
        &mut tmp_bag,
        &today_keys,
        &mut rem_unrep,
    ));
    for ((date, model, project, has_reported, estimated), (tokens, cw1h, cost)) in tmp_bag.map {
        collector.immediate.add_with_estimated(
            date,
            model,
            project,
            tokens,
            cw1h,
            has_reported.then_some(cost),
            estimated,
        );
    }
    for (date, model, project, estimated, tokens) in peeled {
        if date == ctx.today_date {
            collector.band_costs.today_has_unreported = true;
        } else {
            collector.band_costs.mid_has_unreported = true;
            collector.band_costs.outer_has_unreported = true;
        }
        collector
            .immediate
            .add_with_estimated(date, model, project, tokens, 0, None, estimated);
    }
}

fn emit_opencode_key_total(
    collector: &mut OpenCodeBandCollector,
    ctx: &OpenCodeThreeBandCtx<'_>,
    model_id: &str,
    tv: &OpenCodeKeyTotal,
    mv: &OpenCodeKeyTotal,
    ov: &OpenCodeKeyTotal,
) -> bool {
    if !tv.is_partially_priced() && !mv.is_partially_priced() && !ov.is_partially_priced() {
        return emit_opencode_three_band_key(
            collector,
            ctx,
            model_id,
            tv.as_pair(),
            mv.as_pair(),
            ov.as_pair(),
        );
    }
    let (t_rep, m_rep, o_rep) = (tv.reported_pair(), mv.reported_pair(), ov.reported_pair());
    let (t_unrep, m_unrep, o_unrep) = (
        tv.unreported_pair(),
        mv.unreported_pair(),
        ov.unreported_pair(),
    );
    if tok_le(t_rep.0, m_rep.0)
        && tok_le(m_rep.0, o_rep.0)
        && tok_le(t_unrep.0, m_unrep.0)
        && tok_le(m_unrep.0, o_unrep.0)
    {
        let _ = emit_opencode_three_band_key(collector, ctx, model_id, t_rep, m_rep, o_rep);
        let _ = emit_opencode_three_band_key(collector, ctx, model_id, t_unrep, m_unrep, o_unrep);
    } else if lookup_model_pricing(model_id).is_none() {
        emit_opencode_unpriced_partial_fallback(collector, ctx, model_id, tv, mv, ov);
    } else {
        let _ = emit_opencode_three_band_key(
            collector,
            ctx,
            model_id,
            augment_partial_total(tv, model_id),
            augment_partial_total(mv, model_id),
            augment_partial_total(ov, model_id),
        );
    }
    false
}

const OPENCODE_RESIDUAL_KEY: (&str, &str) = ("(aggregate)", "(compaction/other)");

#[derive(Clone, Copy)]
struct OpenCodeBandOutcome {
    cacheable: bool,
    partial: bool,
}

/// Reconciles synthetic `OpenCode` compaction/other residual bands without interpolating
/// weekly residual cost onto explicitly unpriced today tokens, fabricating reported-zero
/// coverage for zero-cost historical residuals, or discarding valid current-day observations
/// when an outer horizon omits or under-reports residual cost.
fn emit_opencode_residual_bands(
    collector: &mut OpenCodeBandCollector,
    ctx: &OpenCodeThreeBandCtx<'_>,
    tv: &OpenCodeKeyTotal,
    mv: &OpenCodeKeyTotal,
    ov: &OpenCodeKeyTotal,
) -> OpenCodeBandOutcome {
    let mut t_tok = tv.tokens;
    let mut m_tok = mv.tokens;
    let mut o_tok = ov.tokens;
    let mut t_cost = if tv.has_reported_cost {
        tv.cost.clone()
    } else {
        ExactMicroDelta::default()
    };
    let mut m_cost = if mv.has_reported_cost {
        mv.cost.clone()
    } else {
        ExactMicroDelta::default()
    };
    let mut o_cost = if ov.has_reported_cost {
        ov.cost.clone()
    } else {
        ExactMicroDelta::default()
    };

    let mut cacheable = tok_le(m_tok, o_tok) && m_cost <= o_cost;
    let mut partial = !cacheable;
    if !tok_le(m_tok, o_tok) {
        o_tok = m_tok;
    }
    if m_cost > o_cost {
        o_cost = m_cost.clone();
    }
    let exclude_today = ctx.today_probe_ok && tok_le(t_tok, o_tok);
    if !tok_le(t_tok, m_tok) || t_cost > m_cost {
        if exclude_today {
            if !tok_le(t_tok, m_tok) {
                m_tok = t_tok;
            }
            if t_cost > m_cost {
                m_cost = t_cost.clone();
                if m_cost > o_cost {
                    o_cost = m_cost.clone();
                }
            }
        } else {
            t_tok = TokenCounts::default();
            t_cost = ExactMicroDelta::default();
        }
        cacheable = false;
        partial = true;
    }

    let opt_cost = |c: ExactMicroDelta| (!c.is_zero()).then_some(c);
    let mid_days = if exclude_today {
        ctx.mid_days_excl_today
    } else {
        ctx.mid_days_incl_today
    };
    let mid_tok = sub_counts(m_tok, t_tok);
    let mid_cost = m_cost.saturating_sub(&t_cost);
    let outer_tok = sub_counts(o_tok, m_tok);
    let outer_cost = o_cost.saturating_sub(&m_cost);

    collector.push(
        None,
        &[],
        ctx.today_date,
        !ctx.today_probe_ok,
        OPENCODE_RESIDUAL_KEY.1,
        t_tok,
        opt_cost(t_cost),
    );
    collector.push(
        None,
        mid_days,
        ctx.fallback_mid,
        true,
        OPENCODE_RESIDUAL_KEY.1,
        mid_tok,
        opt_cost(mid_cost),
    );
    collector.push(
        None,
        ctx.outer_days,
        ctx.fallback_outer,
        true,
        OPENCODE_RESIDUAL_KEY.1,
        outer_tok,
        opt_cost(outer_cost),
    );
    OpenCodeBandOutcome { cacheable, partial }
}

fn opencode_aggregate_total(
    h: &OpenCodePayloadTotals,
    emitted_cost: &ExactMicroDelta,
) -> OpenCodeKeyTotal {
    let tokens = max_counts(h.top_tokens, h.own_model_tokens);
    let cost = h
        .top_cost
        .clone()
        .or_else(|| (!emitted_cost.is_zero()).then(|| emitted_cost.clone()))
        .or_else(|| (!h.own_accounted_cost.is_zero()).then(|| h.own_accounted_cost.clone()));
    let has_reported_cost = cost.is_some();
    OpenCodeKeyTotal {
        tokens,
        cost: cost.unwrap_or_default(),
        has_reported_cost,
        unreported_tokens: if has_reported_cost {
            TokenCounts::default()
        } else {
            tokens
        },
    }
}

fn emit_opencode_reconciled_residuals(
    collector: &mut OpenCodeBandCollector,
    ctx: &OpenCodeThreeBandCtx<'_>,
    today: Option<&OpenCodePayloadTotals>,
    mid: &OpenCodePayloadTotals,
    outer: &OpenCodePayloadTotals,
) -> OpenCodeBandOutcome {
    // Compute compaction/other residual tokens & costs AFTER model bands reconcile across horizons
    // so omitted model breakdowns or propagated model prices never double-count into residuals.
    let emitted_today_tokens = collector.band_costs.today_tokens;
    let emitted_mid_tokens = collector.band_costs.cumulative_mid_tokens();
    let emitted_outer_tokens = collector.band_costs.cumulative_outer_tokens();
    let emitted_today = collector.band_costs.today.clone();
    let emitted_mid = collector.band_costs.cumulative_mid();
    let emitted_outer = collector.band_costs.cumulative_outer();
    let today_all_rep = !collector.band_costs.today_has_unreported;
    let mid_all_rep = today_all_rep && !collector.band_costs.mid_has_unreported;
    let outer_all_rep = mid_all_rep && !collector.band_costs.outer_has_unreported;

    let tv_res = today.map(|t| {
        resolve_opencode_residual(
            t,
            emitted_today_tokens,
            &emitted_today,
            collector.today_model_dropped,
            today_all_rep,
        )
    });
    let mv_res =
        resolve_opencode_residual(mid, emitted_mid_tokens, &emitted_mid, false, mid_all_rep);
    let ov_res = resolve_opencode_residual(
        outer,
        emitted_outer_tokens,
        &emitted_outer,
        false,
        outer_all_rep,
    );
    let empty = OpenCodeKeyTotal::default();
    let mid_grew_models =
        emitted_mid_tokens != emitted_today_tokens || emitted_mid != emitted_today;
    let outer_grew_models =
        emitted_outer_tokens != emitted_mid_tokens || emitted_outer != emitted_mid;
    let tv_exceeds_mv = tv_res.as_ref().is_some_and(|tv| {
        !tok_le(tv.tokens, mv_res.tokens) || (tv.has_reported_cost && tv.cost > mv_res.cost)
    });
    let mv_exceeds_ov = !tok_le(mv_res.tokens, ov_res.tokens)
        || (mv_res.has_reported_cost && mv_res.cost > ov_res.cost);
    if (tv_exceeds_mv && mid_grew_models) || (mv_exceeds_ov && outer_grew_models) {
        // An inner horizon omitted model rows present in an outer horizon, making per-model plus
        // residual subtraction inconsistent across bands. Fall back to aggregate horizon
        // reconciliation so today, 7d, and period totals stay exact without double-counting.
        *collector = OpenCodeBandCollector::default();
        let t_agg = today.map(|t| opencode_aggregate_total(t, &emitted_today));
        let m_agg = opencode_aggregate_total(mid, &emitted_mid);
        let o_agg = opencode_aggregate_total(outer, &emitted_outer);
        let _ = emit_opencode_residual_bands(
            collector,
            ctx,
            t_agg.as_ref().unwrap_or(&empty),
            &m_agg,
            &o_agg,
        );
        return OpenCodeBandOutcome {
            cacheable: false,
            partial: true,
        };
    }

    let is_non_empty = |k: &OpenCodeKeyTotal| !k.tokens.is_empty() || k.has_reported_cost;
    let mv_present = is_non_empty(&mv_res);
    let ov_present = is_non_empty(&ov_res);
    if let Some(ref tv) = tv_res
        && is_non_empty(tv)
        && !mv_present
        && !ov_present
    {
        // Outer horizons omitted today's residual entirely: preserve today uncached and flag partial.
        let _ = emit_opencode_residual_bands(collector, ctx, tv, tv, tv);
        return OpenCodeBandOutcome {
            cacheable: false,
            partial: true,
        };
    }
    if tv_res.as_ref().is_some_and(is_non_empty) || mv_present || ov_present {
        let tv = tv_res.as_ref().unwrap_or(&empty);
        return emit_opencode_residual_bands(collector, ctx, tv, &mv_res, &ov_res);
    }
    OpenCodeBandOutcome {
        cacheable: true,
        partial: false,
    }
}

fn emit_opencode_three_bands(
    bag: &mut RollupBag,
    ctx: &OpenCodeThreeBandCtx<'_>,
    today: Option<&OpenCodePayloadTotals>,
    mid: &OpenCodePayloadTotals,
    outer: &OpenCodePayloadTotals,
) -> OpenCodeBandOutcome {
    let mut keys: BTreeSet<(String, String)> = outer
        .models
        .keys()
        .chain(mid.models.keys())
        .cloned()
        .collect();
    if let Some(t) = today {
        keys.extend(t.models.keys().cloned());
    }
    let mut collector = OpenCodeBandCollector::default();
    let empty = OpenCodeKeyTotal::default();
    let mut cacheable = today.is_some();
    for key in keys {
        let tv_opt = today.and_then(|t| t.models.get(&key));
        let mv_opt = mid.models.get(&key);
        let ov_opt = outer.models.get(&key);
        if let Some(tv) = tv_opt
            && mv_opt.is_none()
            && ov_opt.is_none()
            && (!tv.tokens.is_empty() || tv.has_reported_cost)
        {
            // Weekly/outer responses omitted this key entirely: retain today's observation uncached.
            let _ = emit_opencode_key_total(&mut collector, ctx, &key.1, tv, tv, tv);
            cacheable = false;
            continue;
        }
        let tv = tv_opt.unwrap_or(&empty);
        let mv = mv_opt.unwrap_or(&empty);
        let ov = ov_opt.unwrap_or(&empty);
        cacheable &= emit_opencode_key_total(&mut collector, ctx, &key.1, tv, mv, ov);
    }

    let residual_outcome =
        emit_opencode_reconciled_residuals(&mut collector, ctx, today, mid, outer);
    cacheable &= residual_outcome.cacheable;
    collector.flush_into(bag);
    OpenCodeBandOutcome {
        cacheable,
        partial: residual_outcome.partial,
    }
}

fn emit_opencode_short(
    h: &OpenCodeHorizons,
    today_date: &str,
    window_days: u16,
    bag: &mut RollupBag,
) -> OpenCodeBandOutcome {
    let today_day = ymd_to_days_since_epoch(today_date).unwrap_or(0);
    let window_start_day = today_day - i64::from(window_days.saturating_sub(1));
    let week_start_day = today_day - 6;
    let fallback_week_date = days_since_epoch_to_ymd(today_day - 1);
    let fallback_outer = days_since_epoch_to_ymd(window_start_day - 1);

    let mid_days_excl_today = filter_activity_range(&h.activity, window_start_day, today_day - 1);
    let mid_days_incl_today = filter_activity_range(&h.activity, window_start_day, today_day);
    let Some(ref wt) = h.week else {
        let ctx = OpenCodeThreeBandCtx {
            today_date,
            today_probe_ok: h.today.is_some(),
            mid_days_excl_today: &mid_days_excl_today,
            mid_days_incl_today: &mid_days_incl_today,
            outer_days: &[],
            fallback_mid: &fallback_week_date,
            fallback_outer: &fallback_outer,
        };
        let res = emit_opencode_three_bands(bag, &ctx, h.today.as_ref(), &h.period, &h.period);
        return OpenCodeBandOutcome {
            cacheable: false,
            partial: res.partial,
        };
    };

    let outer_days = filter_activity_range(&h.activity, week_start_day, window_start_day - 1);
    let ctx = OpenCodeThreeBandCtx {
        today_date,
        today_probe_ok: h.today.is_some(),
        mid_days_excl_today: &mid_days_excl_today,
        mid_days_incl_today: &mid_days_incl_today,
        outer_days: &outer_days,
        fallback_mid: &fallback_week_date,
        fallback_outer: &fallback_outer,
    };
    emit_opencode_three_bands(bag, &ctx, h.today.as_ref(), &h.period, wt)
}

fn alloc_three_way(
    total_cost: &ExactMicroDelta,
    a: u64,
    b: u64,
    c: u64,
) -> (ExactMicroDelta, ExactMicroDelta, ExactMicroDelta) {
    if total_cost.is_zero() {
        return (
            ExactMicroDelta::default(),
            ExactMicroDelta::default(),
            ExactMicroDelta::default(),
        );
    }
    let sum = u128::from(a)
        .saturating_add(u128::from(b))
        .saturating_add(u128::from(c));
    if sum == 0 {
        return (
            ExactMicroDelta::default(),
            ExactMicroDelta::default(),
            total_cost.clone(),
        );
    }
    let total_pico = total_cost.to_pico_trunc();
    let share = |w: u64| {
        let wu = u128::from(w);
        let quot = total_pico / sum;
        let rem = total_pico % sum;
        ExactMicroDelta::from_pico(
            quot.saturating_mul(wu)
                .saturating_add(rem.saturating_mul(wu) / sum),
        )
    };
    if c > 0 {
        let sa = share(a);
        let sb = share(b).min(total_cost.saturating_sub(&sa));
        let sc = total_cost.saturating_sub(&sa).saturating_sub(&sb);
        (sa, sb, sc)
    } else if b > 0 {
        let sa = share(a);
        let sb = total_cost.saturating_sub(&sa);
        (sa, sb, ExactMicroDelta::default())
    } else {
        (
            total_cost.clone(),
            ExactMicroDelta::default(),
            ExactMicroDelta::default(),
        )
    }
}

fn emit_opencode_long(
    h: &OpenCodeHorizons,
    today_date: &str,
    window_days: u16,
    bag: &mut RollupBag,
) -> OpenCodeBandOutcome {
    let today_day = ymd_to_days_since_epoch(today_date).unwrap_or(0);
    let window_start_day = today_day - i64::from(window_days.saturating_sub(1));
    let week_start_day = today_day - 6;
    let fallback_week_date = days_since_epoch_to_ymd(today_day - 1);
    let fallback_older_date = days_since_epoch_to_ymd(today_day - 7);

    if window_days != 7
        && let Some(ref wt) = h.week
    {
        let mid_days_excl_today = filter_activity_range(&h.activity, week_start_day, today_day - 1);
        let mid_days_incl_today = filter_activity_range(&h.activity, week_start_day, today_day);
        let outer_days = filter_activity_range(&h.activity, window_start_day, week_start_day - 1);
        let ctx = OpenCodeThreeBandCtx {
            today_date,
            today_probe_ok: h.today.is_some(),
            mid_days_excl_today: &mid_days_excl_today,
            mid_days_incl_today: &mid_days_incl_today,
            outer_days: &outer_days,
            fallback_mid: &fallback_week_date,
            fallback_outer: &fallback_older_date,
        };
        return emit_opencode_three_bands(bag, &ctx, h.today.as_ref(), wt, &h.period);
    }

    let mid_days_excl_today = filter_activity_range(&h.activity, window_start_day, today_day - 1);
    let mid_days_incl_today = filter_activity_range(&h.activity, window_start_day, today_day);
    let ctx = OpenCodeThreeBandCtx {
        today_date,
        today_probe_ok: h.today.is_some(),
        mid_days_excl_today: &mid_days_excl_today,
        mid_days_incl_today: &mid_days_incl_today,
        outer_days: &[],
        fallback_mid: &fallback_week_date,
        fallback_outer: &fallback_older_date,
    };
    let reconciled = emit_opencode_three_bands(bag, &ctx, h.today.as_ref(), &h.period, &h.period);
    OpenCodeBandOutcome {
        cacheable: window_days == 7 && reconciled.cacheable,
        partial: reconciled.partial,
    }
}

fn collect_opencode_window_bands(
    period: OpenCodeStatsPayload,
    today_payload: Option<OpenCodeStatsPayload>,
    week_payload: Option<OpenCodeStatsPayload>,
    today_date: &str,
    window_days: u16,
) -> (Vec<SpendRollupEntry>, OpenCodeBandOutcome) {
    let today_day = ymd_to_days_since_epoch(today_date).unwrap_or(0);
    let window_start_day = today_day - i64::from(window_days.saturating_sub(1));
    let earliest_day = window_start_day.min(today_day - 6);
    let activity = {
        let activity_src = if window_days < 7 {
            week_payload
                .as_ref()
                .map_or(period.activity.as_slice(), |w| w.activity.as_slice())
        } else {
            period.activity.as_slice()
        };
        collect_opencode_valid_days(activity_src, earliest_day, today_day)
    };
    let horizons = OpenCodeHorizons {
        today: today_payload.map(aggregate_opencode_payload),
        week: week_payload.map(aggregate_opencode_payload),
        period: aggregate_opencode_payload(period),
        activity,
    };
    let mut bag = RollupBag::default();
    let outcome = if window_days < 7 {
        emit_opencode_short(&horizons, today_date, window_days, &mut bag)
    } else {
        emit_opencode_long(&horizons, today_date, window_days, &mut bag)
    };
    (bag.into_entries(ProviderId::OpenCodeGo), outcome)
}

fn normalize_scope_dir(dir: Option<String>) -> String {
    dir.map_or_else(String::new, |d| {
        normalize_no_trailing_sep(Path::new(&d))
            .to_string_lossy()
            .into_owned()
    })
}

fn opencode_cache_key(fs: &dyn FileSystem, window_days: u16) -> String {
    let home = normalize_scope_dir(fs.home_dir().map(str::to_owned));
    let data = normalize_scope_dir(fs.data_dir());
    format!("{window_days}|{}|{home}|{}|{data}", home.len(), data.len())
}

struct OpenCodeCollectResult {
    entries: Vec<SpendRollupEntry>,
    partial: bool,
    collected: bool,
}

#[allow(
    clippy::too_many_arguments,
    reason = "1-day OpenCode probe coordinates timezone key, cache fallback, and merge updates"
)]
fn collect_opencode_one_day(
    cmd: &dyn CommandRunner,
    today_date: &str,
    zone_key: &str,
    cache_key: &str,
    now_unix_secs: u64,
    cache: &TokenLedgerCacheFile,
    updates: &mut LedgerUpdates,
    force: bool,
) -> OpenCodeCollectResult {
    let today_res = run_opencode_stats(cmd, "0");
    let week_res = run_opencode_stats(cmd, "7");
    let any_failed = today_res.is_failed() || week_res.is_failed();
    let today_stats = today_res.into_option();
    let week_stats = week_res.into_option();
    let Some(today_stats) = today_stats else {
        if let Some(week) = week_stats {
            updates.opencode_remove = Some(cache_key.to_owned());
            return OpenCodeCollectResult {
                entries: collect_opencode_partial_inner(None, Some(week), today_date),
                partial: true,
                collected: true,
            };
        }
        let fallback = opencode_stale_fallback(cache, cache_key, zone_key, now_unix_secs, force);
        let collected = !fallback.is_empty();
        let partial = any_failed || collected;
        return OpenCodeCollectResult {
            entries: fallback,
            partial,
            collected,
        };
    };
    let today_totals = aggregate_opencode_payload(today_stats);
    let today_day = ymd_to_days_since_epoch(today_date).unwrap_or(0);
    let week_start_day = today_day - 6;
    let fallback_week_date = days_since_epoch_to_ymd(today_day - 1);
    let (week_totals, week_days_excl, week_days_incl) = match week_stats {
        Some(ws) => {
            let days = collect_opencode_valid_days(&ws.activity, week_start_day, today_day);
            (
                Some(aggregate_opencode_payload(ws)),
                filter_activity_range(&days, week_start_day, today_day - 1),
                filter_activity_range(&days, week_start_day, today_day),
            )
        }
        None => (None, Vec::new(), Vec::new()),
    };
    let mut bag = RollupBag::default();
    let mid = week_totals.as_ref().unwrap_or(&today_totals);
    let ctx = OpenCodeThreeBandCtx {
        today_date,
        today_probe_ok: true,
        mid_days_excl_today: &week_days_excl,
        mid_days_incl_today: &week_days_incl,
        outer_days: &[],
        fallback_mid: &fallback_week_date,
        fallback_outer: &fallback_week_date,
    };
    let outcome = emit_opencode_three_bands(&mut bag, &ctx, Some(&today_totals), mid, mid);
    let entries = bag.into_entries(ProviderId::OpenCodeGo);
    let partial = any_failed || week_totals.is_none() || outcome.partial;
    if !partial && outcome.cacheable {
        updates.opencode_put = Some((
            cache_key.to_owned(),
            CachedOpenCodeStats {
                captured_at_unix_secs: now_unix_secs,
                zone_key: zone_key.to_owned(),
                entries: entries.clone(),
            },
        ));
    } else {
        updates.opencode_remove = Some(cache_key.to_owned());
    }
    OpenCodeCollectResult {
        entries,
        partial,
        collected: true,
    }
}

fn opencode_stale_fallback(
    cache: &TokenLedgerCacheFile,
    cache_key: &str,
    zone_key: &str,
    now_unix_secs: u64,
    force: bool,
) -> Vec<SpendRollupEntry> {
    if !force
        && let Some(cached) = cache.opencode_caches.get(cache_key)
        && cached.zone_key == zone_key
        && now_unix_secs
            .checked_sub(cached.captured_at_unix_secs)
            .is_some_and(|age| age <= OPENCODE_FALLBACK_MAX_AGE_SECS)
    {
        cached.entries.clone()
    } else {
        Vec::new()
    }
}

fn collect_opencode_partial_inner(
    today_payload: Option<OpenCodeStatsPayload>,
    week_payload: Option<OpenCodeStatsPayload>,
    today_date: &str,
) -> Vec<SpendRollupEntry> {
    if let Some(week) = week_payload {
        return collect_opencode_window_bands(week, today_payload, None, today_date, 7).0;
    }
    if let Some(today) = today_payload {
        let today_totals = aggregate_opencode_payload(today);
        let ctx = OpenCodeThreeBandCtx {
            today_date,
            today_probe_ok: true,
            mid_days_excl_today: &[],
            mid_days_incl_today: &[],
            outer_days: &[],
            fallback_mid: today_date,
            fallback_outer: today_date,
        };
        let mut bag = RollupBag::default();
        let _ = emit_opencode_three_bands(
            &mut bag,
            &ctx,
            Some(&today_totals),
            &today_totals,
            &today_totals,
        );
        return bag.into_entries(ProviderId::OpenCodeGo);
    }
    Vec::new()
}

#[allow(
    clippy::too_many_arguments,
    reason = "OpenCode collector coordinates horizons, timezone key, and merge updates"
)]
fn collect_opencode_entries(
    cmd: &dyn CommandRunner,
    today_date: &str,
    zone_key: &str,
    window_days: u16,
    cache_key: &str,
    now_unix_secs: u64,
    cache: &TokenLedgerCacheFile,
    updates: &mut LedgerUpdates,
    force: bool,
) -> OpenCodeCollectResult {
    if !force
        && let Some(cached) = cache.opencode_caches.get(cache_key)
        && cached.zone_key == zone_key
        && now_unix_secs
            .checked_sub(cached.captured_at_unix_secs)
            .is_some_and(|age| age < OPENCODE_STATS_TTL_SECS)
    {
        return OpenCodeCollectResult {
            entries: cached.entries.clone(),
            partial: false,
            collected: true,
        };
    }

    if window_days <= 1 {
        return collect_opencode_one_day(
            cmd,
            today_date,
            zone_key,
            cache_key,
            now_unix_secs,
            cache,
            updates,
            force,
        );
    }

    // Query nested horizons strictly shortest-first (`0`, `period` if <7 else `7`, then outer)
    // so concurrent session writes never make an inner horizon exceed an outer horizon silently.
    let today_res = run_opencode_stats(cmd, "0");
    let days_str = window_days.to_string();
    let (period_res, week_res) = match window_days.cmp(&7) {
        std::cmp::Ordering::Less => {
            let p = run_opencode_stats(cmd, &days_str);
            let w = run_opencode_stats(cmd, "7");
            (p, Some(w))
        }
        std::cmp::Ordering::Equal => (run_opencode_stats(cmd, "7"), None),
        std::cmp::Ordering::Greater => {
            let w = run_opencode_stats(cmd, "7");
            let p = run_opencode_stats(cmd, &days_str);
            (p, Some(w))
        }
    };
    let any_failed = today_res.is_failed()
        || period_res.is_failed()
        || week_res
            .as_ref()
            .is_some_and(OpenCodeProbeOutcome::is_failed);
    let today_payload = today_res.into_option();
    let period_opt = period_res.into_option();
    let week_payload = week_res.and_then(OpenCodeProbeOutcome::into_option);

    let Some(period) = period_opt else {
        if today_payload.is_some() || week_payload.is_some() {
            updates.opencode_remove = Some(cache_key.to_owned());
            return OpenCodeCollectResult {
                entries: collect_opencode_partial_inner(today_payload, week_payload, today_date),
                partial: true,
                collected: true,
            };
        }
        let fallback = opencode_stale_fallback(cache, cache_key, zone_key, now_unix_secs, force);
        let collected = !fallback.is_empty();
        let partial = any_failed || collected;
        return OpenCodeCollectResult {
            entries: fallback,
            partial,
            collected,
        };
    };

    let probe_partial =
        any_failed || today_payload.is_none() || (window_days != 7 && week_payload.is_none());
    let (entries, outcome) =
        collect_opencode_window_bands(period, today_payload, week_payload, today_date, window_days);
    let partial = probe_partial || outcome.partial;
    if outcome.cacheable && !partial {
        updates.opencode_put = Some((
            cache_key.to_owned(),
            CachedOpenCodeStats {
                captured_at_unix_secs: now_unix_secs,
                zone_key: zone_key.to_owned(),
                entries: entries.clone(),
            },
        ));
    } else {
        updates.opencode_remove = Some(cache_key.to_owned());
    }
    OpenCodeCollectResult {
        entries,
        partial,
        collected: true,
    }
}

/// Resolves the host system's current UTC offset in seconds for `now_unix_secs`.
#[must_use]
pub fn local_tz_offset_secs(now_unix_secs: u64) -> i32 {
    DateMapper::system_local().offset_at(now_unix_secs)
}

/// Timezone strategy used when aggregating local spend for calendar budgets.
#[derive(Clone)]
pub(crate) enum SpendTimeZone {
    /// Host local timezone with historical DST transitions applied per timestamp.
    SystemLocal,
    /// Deterministic fixed offset in seconds east of UTC (tests and fixtures).
    FixedOffset(i32),
    /// Explicit IANA timezone (DST regression tests).
    #[cfg(test)]
    Named(jiff::tz::TimeZone),
}

/// Result of probing local spend logs for calendar budget enforcement.
pub(crate) struct BudgetSpendProbe {
    pub(crate) snapshot: SpendSnapshot,
    pub(crate) anchor_tz_offset: i32,
    pub(crate) collected_providers: BTreeSet<ProviderId>,
    pub(crate) retained_only_providers: BTreeSet<ProviderId>,
    pub(crate) undated_providers: BTreeSet<ProviderId>,
}

/// Scans local spend logs using DST-accurate calendar attribution and returns coverage metadata.
#[must_use]
pub(crate) fn probe_spend_for_budgets(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    tz: &SpendTimeZone,
    window_days: u16,
    cache_root: Option<&Path>,
) -> BudgetSpendProbe {
    let dates = match tz {
        SpendTimeZone::SystemLocal => DateMapper::system_local(),
        SpendTimeZone::FixedOffset(off) => DateMapper::FixedOffset(*off),
        #[cfg(test)]
        SpendTimeZone::Named(zone) => DateMapper::SystemLocal(zone.clone()),
    };
    let mut probe = probe_spend_inner(fs, cmd, clock, &dates, window_days, cache_root, false, true);
    probe.anchor_tz_offset = dates.offset_at(probe.snapshot.captured_at_unix_secs);
    probe
}

/// Scans all 6 core and 3 optional Tier A local provider session logs incrementally and aggregates a [`SpendSnapshot`].
///
/// File rollups are incrementally cached by nanosecond `(mtime_nanos, file_size_bytes)` (plus
/// sibling metadata fingerprints). Setting `force = true` bypasses file and `OpenCode` caches.
#[must_use]
pub fn probe_spend(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    tz_offset_secs: i32,
    window_days: u16,
    cache_root: Option<&Path>,
    force: bool,
) -> SpendSnapshot {
    let dates = DateMapper::FixedOffset(tz_offset_secs);
    probe_spend_inner(fs, cmd, clock, &dates, window_days, cache_root, force, true).snapshot
}

fn collect_owned_spend_roots(fs: &dyn FileSystem, home: &str) -> Vec<String> {
    let mut roots = vec![home.to_owned()];
    for resolved in provider_retention_roots(
        fs,
        home,
        &[
            &[".claude"],
            &[".claude", "projects"],
            &[".codex"],
            &[".codex", "sessions"],
            &[".codex", "archived_sessions"],
            &[".gemini"],
            &[".gemini", "antigravity-cli", "brain"],
            &[".grok"],
            &[".grok", "sessions"],
            &[".copilot", "session-state"],
            &[".copilot", "otel"],
            &[".kimi"],
            &[".kimi", "sessions"],
            &[".kimi-code"],
            &[".kimi-code", "sessions"],
            &[".aider"],
            &[".config", "aider"],
            &[".cache", "pace"],
            &[".cursor-usage-tracker"],
        ],
    ) {
        if !roots.iter().any(|r| path_under_dir(&resolved, r)) {
            roots.push(resolved);
        }
    }
    roots
}

#[allow(
    clippy::too_many_arguments,
    reason = "records home-scoped invalidations without dropping concurrent sibling scan records"
)]
fn collect_invalidated_ledger_keys(
    fs: &dyn FileSystem,
    cache: &TokenLedgerCacheFile,
    updates: &mut LedgerUpdates,
    seen: &SeenLedgerKeys,
    cutoff_secs: u64,
    max_retention_cutoff: u64,
    apply_mtime_cutoff: bool,
) {
    let Some(home) = fs.home_dir() else {
        return;
    };
    let owned_roots = collect_owned_spend_roots(fs, home);
    let under_owned = |key: &str| owned_roots.iter().any(|root| path_under_dir(key, root));
    let should_evict = |seen_paths: &HashSet<String>, key: &str, mtime_nanos: u128| {
        if seen_paths.contains(key) || !under_owned(key) {
            return false;
        }
        let mtime_secs = u64::try_from(mtime_nanos / 1_000_000_000).unwrap_or(0);
        if mtime_secs < max_retention_cutoff {
            return true;
        }
        if apply_mtime_cutoff && mtime_secs < cutoff_secs {
            return false;
        }
        // Keep genuinely deleted logs for 90d retention; evict paths replaced by symlinks/FIFOs.
        !is_missing_on_disk(fs, key)
    };
    for (k, v) in &cache.claude_files {
        let aliased_by_live = !seen.claude.contains(k)
            && under_owned(k)
            && seen.matches_live_alias(
                LedgerFileScope::Claude,
                v.file_id,
                v.head_hash.as_deref(),
                v.mtime_nanos,
                v.file_size_bytes,
            );
        if aliased_by_live || should_evict(&seen.claude, k, v.mtime_nanos) {
            updates.claude_remove.insert(k.clone());
        }
    }
    let mut protected_sids = updates.active_codex_sids.clone();
    for v in cache.files.values() {
        let mtime_secs = u64::try_from(v.mtime_nanos / 1_000_000_000).unwrap_or(0);
        if mtime_secs >= max_retention_cutoff
            && let Some(sid) = v.session_id.as_deref()
        {
            protected_sids.insert(sid.to_owned());
        }
    }
    for v in cache.codex_sids.values() {
        let mtime_secs = u64::try_from(v.mtime_nanos / 1_000_000_000).unwrap_or(0);
        if mtime_secs >= max_retention_cutoff
            && let Some(sid) = v.session_id.as_deref()
        {
            protected_sids.insert(sid.to_owned());
        }
    }
    for (k, v) in &cache.files {
        let aliased_by_live = !seen.files.contains(k)
            && infer_file_scope_under_home(fs, home, k).is_some_and(|scope| {
                seen.matches_live_alias(
                    scope,
                    v.file_id,
                    v.head_hash.as_deref(),
                    v.mtime_nanos,
                    v.file_size_bytes,
                )
            });
        let protected = v
            .session_id
            .as_deref()
            .is_some_and(|sid| protected_sids.contains(sid));
        // Never bypass `protected_sids`: a live fork may rely on a retained parent baseline.
        if !protected && (aliased_by_live || should_evict(&seen.files, k, v.mtime_nanos)) {
            updates.files_remove.insert(k.clone());
        }
    }
    for k in cache.codex_sids.keys() {
        if !seen.codex_sids.contains(k) && under_owned(k) && is_missing_on_disk(fs, k) {
            updates.codex_sids_remove.insert(k.clone());
        }
    }
}

fn scan_agy_and_grok(
    ctx: &CopilotScanCtx<'_>,
    updates: &mut LedgerUpdates,
    seen: &mut SeenLedgerKeys,
    partial_providers: &mut BTreeSet<ProviderId>,
    recent_tokens: &mut u64,
) -> Vec<SpendRollupEntry> {
    let mut entries = Vec::new();
    let mut agy_partial = false;
    let agy_files = collect_antigravity_files(ctx.fs, ctx.home, ctx.cutoff_secs, &mut agy_partial);
    let agy_roots = provider_retention_roots(
        ctx.fs,
        ctx.home,
        &[&[".gemini"], &[".gemini", "antigravity-cli", "brain"]],
    );
    entries.extend(scan_cached_files(
        ctx.fs,
        LedgerFileScope::Antigravity,
        &agy_roots,
        ctx.zone_key,
        ctx.now_secs,
        ctx.max_retention_cutoff,
        agy_files,
        ctx.dates,
        ctx.cache,
        updates,
        seen,
        ctx.force,
        &mut agy_partial,
        recent_tokens,
        |p| parse_antigravity_file(ctx.fs, p, ctx.dates),
    ));
    if agy_partial {
        partial_providers.insert(ProviderId::GoogleUltra);
    }

    let mut grok_partial = false;
    let grok_files = collect_grok_files(ctx.fs, ctx.home, ctx.cutoff_secs, &mut grok_partial);
    let grok_roots =
        provider_retention_roots(ctx.fs, ctx.home, &[&[".grok"], &[".grok", "sessions"]]);
    entries.extend(scan_cached_files(
        ctx.fs,
        LedgerFileScope::Grok,
        &grok_roots,
        ctx.zone_key,
        ctx.now_secs,
        ctx.max_retention_cutoff,
        grok_files,
        ctx.dates,
        ctx.cache,
        updates,
        seen,
        ctx.force,
        &mut grok_partial,
        recent_tokens,
        |p| parse_grok_file(ctx.fs, p, ctx.dates),
    ));
    if grok_partial {
        partial_providers.insert(ProviderId::GrokUltra);
    }
    entries
}

#[derive(Default)]
struct SpendCoverageSets {
    partial: BTreeSet<ProviderId>,
    collected: BTreeSet<ProviderId>,
    retained_only: BTreeSet<ProviderId>,
    undated: BTreeSet<ProviderId>,
}

#[allow(
    clippy::too_many_arguments,
    reason = "file-log scan helper aggregates the local file-based providers"
)]
fn scan_home_spend_logs(
    fs: &dyn FileSystem,
    home: &str,
    zone_key: &str,
    now_secs: u64,
    cutoff_secs: u64,
    max_retention_cutoff: u64,
    dates: &DateMapper,
    cache: &TokenLedgerCacheFile,
    updates: &mut LedgerUpdates,
    seen: &mut SeenLedgerKeys,
    force: bool,
    coverage: &mut SpendCoverageSets,
    recent_tokens: &mut u64,
) -> Vec<SpendRollupEntry> {
    let mut entries = Vec::new();
    let mut claude_partial = false;
    let claude_files = collect_claude_files(fs, home, cutoff_secs, &mut claude_partial);
    entries.extend(scan_claude_files(
        fs,
        home,
        zone_key,
        now_secs,
        max_retention_cutoff,
        claude_files,
        dates,
        cache,
        updates,
        seen,
        force,
        &mut claude_partial,
        recent_tokens,
    ));
    if claude_partial {
        coverage.partial.insert(ProviderId::ClaudePro);
    }

    let mut codex_partial = false;
    let codex_files = collect_codex_files(fs, home, 0, &mut codex_partial);
    entries.extend(scan_codex_files(
        fs,
        home,
        zone_key,
        now_secs,
        codex_files,
        cutoff_secs,
        max_retention_cutoff,
        dates,
        cache,
        updates,
        seen,
        force,
        &mut codex_partial,
        recent_tokens,
    ));
    if codex_partial {
        coverage.partial.insert(ProviderId::ChatGptPlus);
    }

    let ctx = CopilotScanCtx {
        fs,
        home,
        zone_key,
        now_secs,
        cutoff_secs,
        max_retention_cutoff,
        dates,
        cache,
        force,
    };
    entries.extend(scan_agy_and_grok(
        &ctx,
        updates,
        seen,
        &mut coverage.partial,
        recent_tokens,
    ));

    let mut copilot_partial = false;
    entries.extend(scan_copilot_spend_logs(
        &ctx,
        updates,
        seen,
        &mut copilot_partial,
        recent_tokens,
    ));
    if copilot_partial {
        coverage.partial.insert(ProviderId::GitHubCopilot);
    }

    entries.extend(scan_tier_a_spend_logs(
        &ctx,
        updates,
        seen,
        coverage,
        recent_tokens,
    ));
    // Core scanners emit `estimated_date` strictly on mtime fallback; OpenCode step-weighted
    // splits run later inside `finalize_spend_coverage` so this never flags OpenCode.
    for entry in &entries {
        if entry.estimated_date {
            coverage.undated.insert(entry.provider);
        }
    }
    entries
}

type TierAParser = fn(&dyn FileSystem, &str, &DateMapper) -> Result<ParsedCachedFile, FsError>;

fn load_or_parse_extra_events(
    ctx: &CopilotScanCtx<'_>,
    scope: LedgerFileScope,
    file: CandidateFile,
    updates: &mut LedgerUpdates,
    seen: &mut SeenLedgerKeys,
    partial: &mut bool,
    parse_fn: TierAParser,
) -> Vec<CachedSpendEvent> {
    seen.files.insert(file.path.clone());
    if !ctx.force
        && let Some(cached) = ctx.cache.files.get(&file.path)
        && cached.parser_rev == CURRENT_PARSER_REV
        && cached.zone_key == ctx.zone_key
        && cached.mtime_nanos == file.mtime_nanos
        && cached.file_size_bytes == file.file_size_bytes
        && cached.aux_mtime_nanos == file.aux_mtime_nanos
        && cached.aux_size_bytes == file.aux_size_bytes
    {
        // Re-check readability on warm hits so `chmod 000`, vanish, or symlink swaps cannot silently drop spend.
        if ctx.fs.read_regular_bytes_bounded(&file.path, 0).is_ok() {
            let head_hash = resolve_live_head_hash(ctx.fs, &file, cached.head_hash.as_deref());
            backfill_file_rollup(cached, &file, head_hash.as_deref(), updates);
            seen.record_live_identity(scope, &file, head_hash.as_deref());
            return cached.extra_events.clone();
        }
        *partial = true;
        updates.files_remove.insert(file.path);
        return Vec::new();
    }
    let parsed = match parse_fn(ctx.fs, &file.path, ctx.dates) {
        Ok(p) => p,
        Err(err) => {
            if is_read_failure(&err) {
                *partial = true;
            }
            return Vec::new();
        }
    };
    let head_hash = file
        .file_id
        .and_then(|_| compute_file_head_hash(ctx.fs, &file.path));
    seen.record_live_identity(scope, &file, head_hash.as_deref());
    *partial |= parsed.partial;
    let events = parsed.extra_events.clone();
    if parsed.cacheable {
        updates.files_put.insert(
            file.path,
            CachedFileRollup {
                mtime_nanos: file.mtime_nanos,
                file_size_bytes: file.file_size_bytes,
                file_id: file.file_id,
                head_hash,
                aux_mtime_nanos: file.aux_mtime_nanos,
                aux_size_bytes: file.aux_size_bytes,
                zone_key: ctx.zone_key.to_owned(),
                parser_rev: CURRENT_PARSER_REV,
                session_id: None,
                has_session_meta: false,
                fork_cutoff_nanos: None,
                codex_items: Vec::new(),
                agy_events: Vec::new(),
                grok_project: None,
                grok_events: Vec::new(),
                copilot_project: None,
                copilot_events: Vec::new(),
                extra_events: parsed.extra_events,
                entries: parsed.entries,
            },
        );
    } else {
        updates.files_remove.insert(file.path);
    }
    events
}

#[derive(Default)]
struct PrunedTierA {
    events: Vec<CachedSpendEvent>,
    fallback_entries: Vec<SpendRollupEntry>,
}

enum PrunedPathFilter<'a> {
    UnderRoots(&'a [String]),
    ExactFile(&'a str),
}

impl PrunedPathFilter<'_> {
    fn matches(&self, path: &str) -> bool {
        match self {
            Self::UnderRoots(roots) => path_under_any_root(path, roots),
            Self::ExactFile(exact) => path == *exact,
        }
    }
}

fn collect_pruned_extra_events(
    ctx: &CopilotScanCtx<'_>,
    scope: LedgerFileScope,
    expected_provider: ProviderId,
    filter: &PrunedPathFilter<'_>,
    seen: &SeenLedgerKeys,
) -> PrunedTierA {
    let mut out = PrunedTierA::default();
    for (path, cached) in &ctx.cache.files {
        if seen.files.contains(path)
            || seen.matches_live_alias(
                scope,
                cached.file_id,
                cached.head_hash.as_deref(),
                cached.mtime_nanos,
                cached.file_size_bytes,
            )
            || !filter.matches(path)
        {
            continue;
        }
        let mtime_secs = u64::try_from(cached.mtime_nanos / 1_000_000_000).unwrap_or(0);
        if mtime_secs < ctx.max_retention_cutoff || !is_missing_on_disk(ctx.fs, path) {
            continue;
        }
        if cached.extra_events.is_empty() {
            out.fallback_entries.extend(
                cached
                    .entries
                    .iter()
                    .filter(|e| e.provider == expected_provider)
                    .cloned(),
            );
        } else {
            out.events.extend(
                cached
                    .extra_events
                    .iter()
                    .filter(|ev| ev.provider == expected_provider)
                    .cloned(),
            );
        }
    }
    out
}

fn scan_kimi_spend_logs(
    ctx: &CopilotScanCtx<'_>,
    updates: &mut LedgerUpdates,
    seen: &mut SeenLedgerKeys,
    coverage: &mut SpendCoverageSets,
    recent_tokens: &mut u64,
) -> Vec<SpendRollupEntry> {
    let mut prov_partial = false;
    let roots =
        crate::kimi_local::collect_kimi_roots(ctx.fs, ctx.home, ctx.cutoff_secs, &mut prov_partial);
    let mut found_any = false;
    let mut all_events = Vec::new();
    let mut fallback_entries = Vec::new();
    let (pruned_root_groups, root_files): (Vec<Vec<String>>, Vec<Vec<CandidateFile>>) =
        roots.into_iter().unzip();
    let pruned_roots: Vec<String> = pruned_root_groups.into_iter().flatten().collect();
    let files = dedup_hardlinked_candidates(root_files.into_iter().flatten().collect());
    if !files.is_empty() {
        found_any = true;
    }
    for file in files {
        all_events.extend(load_or_parse_extra_events(
            ctx,
            LedgerFileScope::Kimi,
            file,
            updates,
            seen,
            &mut prov_partial,
            crate::kimi_local::parse_kimi_file,
        ));
    }
    let pruned = collect_pruned_extra_events(
        ctx,
        LedgerFileScope::Kimi,
        ProviderId::Kimi,
        &PrunedPathFilter::UnderRoots(&pruned_roots),
        seen,
    );
    let has_retained = !pruned.events.is_empty() || !pruned.fallback_entries.is_empty();
    all_events.extend(pruned.events);
    fallback_entries.extend(pruned.fallback_entries);
    let reconciled = crate::kimi_local::reconcile_kimi_events(all_events);
    if reconciled.iter().any(|ev| ev.ts_inferred) {
        coverage.undated.insert(ProviderId::Kimi);
    }
    *recent_tokens =
        recent_tokens.saturating_add(recent_tokens_from_extra_events(&reconciled, ctx.now_secs));
    if prov_partial {
        coverage.partial.insert(ProviderId::Kimi);
    } else if found_any {
        coverage.collected.insert(ProviderId::Kimi);
    } else if has_retained {
        coverage.retained_only.insert(ProviderId::Kimi);
    }
    let mut out = replay_extra_events(ctx.dates, &reconciled);
    out.extend(fallback_entries);
    out
}

#[allow(
    clippy::too_many_arguments,
    reason = "canonical single-file Tier A scanner tracks partial, collected, and undated state"
)]
fn scan_canonical_tier_a_provider(
    id: ProviderId,
    specs: &[(&[&str], &str)],
    parse_fn: TierAParser,
    ctx: &CopilotScanCtx<'_>,
    updates: &mut LedgerUpdates,
    seen: &mut SeenLedgerKeys,
    coverage: &mut SpendCoverageSets,
    recent_tokens: &mut u64,
) -> Vec<SpendRollupEntry> {
    let mut prov_partial = false;
    let mut winning_events: Option<Vec<CachedSpendEvent>> = None;
    let mut winning_fallback: Vec<SpendRollupEntry> = Vec::new();
    let mut found_live = false;
    let mut exact_paths = Vec::with_capacity(specs.len());

    // Pass 1: prefer a live file in canonical order, isolating discovery errors per root so
    // an inaccessible secondary directory never marks a healthy live primary as partial.
    for &(segs, filename) in specs {
        let spec_dir = join_path(ctx.home, segs);
        exact_paths.push(join_path(&spec_dir, &[filename]));
        let mut root_partial = false;
        let mut files = Vec::new();
        if let Some(dir) = resolve_real_dir_under(ctx.fs, ctx.home, segs, &mut root_partial) {
            let full = join_path(&dir, &[filename]);
            push_candidate_if_recent(
                ctx.fs,
                full,
                None,
                ctx.cutoff_secs,
                &mut files,
                &mut root_partial,
            );
        }
        if found_live || prov_partial {
            for file in files {
                seen.files.insert(file.path);
            }
            continue;
        }
        if let Some(first) = files.into_iter().next() {
            found_live = true;
            let scope = LedgerFileScope::for_tier_a(id).unwrap_or(LedgerFileScope::Cursor);
            winning_events = Some(load_or_parse_extra_events(
                ctx,
                scope,
                first,
                updates,
                seen,
                &mut prov_partial,
                parse_fn,
            ));
        } else if root_partial {
            prov_partial = true;
        }
    }

    // Pass 2: fall back to retained cache only when no live file was found or errored.
    let mut has_retained = false;
    if winning_events.is_none() && !prov_partial {
        let scope = LedgerFileScope::for_tier_a(id).unwrap_or(LedgerFileScope::Cursor);
        for exact_path in &exact_paths {
            let pruned = collect_pruned_extra_events(
                ctx,
                scope,
                id,
                &PrunedPathFilter::ExactFile(exact_path),
                seen,
            );
            if !pruned.events.is_empty() || !pruned.fallback_entries.is_empty() {
                has_retained = true;
                winning_events = Some(pruned.events);
                winning_fallback = pruned.fallback_entries;
                break;
            }
        }
    }

    let events = winning_events.unwrap_or_default();
    if events.iter().any(|ev| ev.ts_inferred) {
        coverage.undated.insert(id);
    }
    *recent_tokens =
        recent_tokens.saturating_add(recent_tokens_from_extra_events(&events, ctx.now_secs));
    if prov_partial {
        coverage.partial.insert(id);
    } else if found_live {
        coverage.collected.insert(id);
    } else if has_retained {
        coverage.retained_only.insert(id);
    }
    let mut out = replay_extra_events(ctx.dates, &events);
    out.extend(winning_fallback);
    out
}

fn scan_tier_a_spend_logs(
    ctx: &CopilotScanCtx<'_>,
    updates: &mut LedgerUpdates,
    seen: &mut SeenLedgerKeys,
    coverage: &mut SpendCoverageSets,
    recent_tokens: &mut u64,
) -> Vec<SpendRollupEntry> {
    let mut entries = scan_kimi_spend_logs(ctx, updates, seen, coverage, recent_tokens);
    entries.extend(scan_canonical_tier_a_provider(
        ProviderId::Aider,
        &crate::aider::AIDER_FILE_SPECS,
        crate::aider::parse_aider_file,
        ctx,
        updates,
        seen,
        coverage,
        recent_tokens,
    ));
    entries.extend(scan_canonical_tier_a_provider(
        ProviderId::Cursor,
        &crate::cursor::CURSOR_FILE_SPECS,
        crate::cursor::parse_cursor_file,
        ctx,
        updates,
        seen,
        coverage,
        recent_tokens,
    ));
    entries
}

#[allow(
    clippy::too_many_arguments,
    reason = "internal helper separates DST-aware DateMapper and fixture cutoff toggle"
)]
fn probe_spend_inner(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    dates: &DateMapper,
    window_days: u16,
    cache_root: Option<&Path>,
    force: bool,
    apply_mtime_cutoff: bool,
) -> BudgetSpendProbe {
    let now_secs = clock.now_unix_secs();
    let clamped_days = window_days.clamp(1, pace_core::MAX_SPEND_WINDOW_DAYS);
    let today_date = dates.to_ymd(now_secs);
    let today_tz_offset = dates.offset_at(now_secs);
    // Always scan at least 7 days (+1 day boundary buffer) so `last_7d` stays accurate even for `--days 1`.
    let scan_days = clamped_days.max(7).saturating_add(1);
    let cutoff_secs = if apply_mtime_cutoff {
        now_secs.saturating_sub(u64::from(scan_days) * SECS_PER_DAY)
    } else {
        0
    };

    let max_retention_cutoff = now_secs.saturating_sub(
        u64::from(pace_core::MAX_SPEND_WINDOW_DAYS.saturating_add(2)) * SECS_PER_DAY,
    );

    let zone_key = dates.cache_zone_key(now_secs);
    let cache = load_ledger_cache(cache_root, &zone_key);
    let mut updates = LedgerUpdates {
        loaded_opencode_ts: cache
            .opencode_caches
            .iter()
            .map(|(k, v)| (k.clone(), v.captured_at_unix_secs))
            .collect(),
        ..LedgerUpdates::default()
    };
    let mut seen = SeenLedgerKeys::default();
    let mut coverage = SpendCoverageSets::default();
    let mut recent_tokens = 0_u64;
    let mut entries = fs.home_dir().map_or_else(Vec::new, |home| {
        scan_home_spend_logs(
            fs,
            home,
            &zone_key,
            now_secs,
            cutoff_secs,
            max_retention_cutoff,
            dates,
            &cache,
            &mut updates,
            &mut seen,
            force,
            &mut coverage,
            &mut recent_tokens,
        )
    });
    let retained_only_providers = coverage.retained_only;

    let (partial_providers, collected_providers, undated_providers) = finalize_spend_coverage(
        fs,
        cmd,
        &cache,
        &mut updates,
        &today_date,
        &zone_key,
        clamped_days,
        now_secs,
        force,
        &mut entries,
        coverage.partial,
        coverage.collected,
        coverage.undated,
    );
    collect_invalidated_ledger_keys(
        fs,
        &cache,
        &mut updates,
        &seen,
        cutoff_secs,
        max_retention_cutoff,
        apply_mtime_cutoff,
    );
    save_ledger_cache_merged(
        cache_root,
        &zone_key,
        now_secs,
        max_retention_cutoff,
        updates,
    );

    let partial_vec: Vec<ProviderId> = partial_providers.into_iter().collect();
    let snapshot = build_spend_snapshot_with_coverage(
        now_secs,
        today_tz_offset,
        clamped_days,
        &entries,
        &partial_vec,
    )
    .with_recent_tokens_per_min(tokens_per_min_over_recent_window(recent_tokens));
    BudgetSpendProbe {
        snapshot,
        anchor_tz_offset: today_tz_offset,
        collected_providers,
        retained_only_providers,
        undated_providers,
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "attaches OpenCode spend and coverage sets before persisting the merged ledger"
)]
fn finalize_spend_coverage(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    cache: &TokenLedgerCacheFile,
    updates: &mut LedgerUpdates,
    today_date: &str,
    zone_key: &str,
    clamped_days: u16,
    now_secs: u64,
    force: bool,
    entries: &mut Vec<SpendRollupEntry>,
    mut partial_providers: BTreeSet<ProviderId>,
    mut collected_providers: BTreeSet<ProviderId>,
    undated_providers: BTreeSet<ProviderId>,
) -> (
    BTreeSet<ProviderId>,
    BTreeSet<ProviderId>,
    BTreeSet<ProviderId>,
) {
    let oc_cache_key = opencode_cache_key(fs, clamped_days);
    let opencode = collect_opencode_entries(
        cmd,
        today_date,
        zone_key,
        clamped_days,
        &oc_cache_key,
        now_secs,
        cache,
        updates,
        force,
    );
    entries.extend(opencode.entries);
    if opencode.partial {
        partial_providers.insert(ProviderId::OpenCodeGo);
    }
    if opencode.collected {
        collected_providers.insert(ProviderId::OpenCodeGo);
    }
    (partial_providers, collected_providers, undated_providers)
}

/// Probes the local workstation's 6 core and 3 optional Tier A providers using DST-accurate local time and incremental cache.
#[must_use]
pub fn probe_local_spend_cached(window_days: u16, force: bool) -> SpendSnapshot {
    let fs = RealFileSystem::from_env();
    let cmd = RealCommandRunner;
    let clock = SystemClock;
    let dates = DateMapper::system_local();
    let cache_root = fs.cache_dir().map(PathBuf::from);
    probe_spend_inner(
        &fs,
        &cmd,
        &clock,
        &dates,
        window_days,
        cache_root.as_deref(),
        force,
        true,
    )
    .snapshot
}

/// Deterministic fixture-dir spend probe (UTC, zero external commands, no cache mutation).
#[must_use]
pub fn probe_fixture_spend(
    fixture_dir: &str,
    now_unix_secs: u64,
    window_days: u16,
) -> SpendSnapshot {
    let fs = RealFileSystem::with_home(fixture_dir);
    let cmd = NullCommandRunner;
    let clock = VirtualClock::new(now_unix_secs);
    let dates = DateMapper::FixedOffset(0);
    probe_spend_inner(&fs, &cmd, &clock, &dates, window_days, None, true, false).snapshot
}

#[cfg(test)]
mod tests {
    use super::probe_spend;
    use crate::fs_adapter::{NullCommandRunner, RealFileSystem};
    use pace_core::{
        CommandError, CommandOutput, CommandRunner, FileSystem, FsError, ProviderId, VirtualClock,
    };
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::Path;
    use tempfile::TempDir;

    struct FakeOpenCodeRunner {
        period: String,
        week: Option<String>,
        today: Option<String>,
    }

    impl CommandRunner for FakeOpenCodeRunner {
        fn run(
            &self,
            program: &str,
            args: &[&str],
            _timeout_ms: u64,
        ) -> Result<CommandOutput, CommandError> {
            if program != "opencode" {
                return Err(CommandError::NotFound(program.to_owned()));
            }
            let stdout = if args.contains(&"0") {
                self.today
                    .clone()
                    .ok_or_else(|| CommandError::ExecutionFailed {
                        program: "opencode".to_owned(),
                        reason: "simulated --days 0 failure".to_owned(),
                    })?
            } else if args.contains(&"7") {
                self.week
                    .clone()
                    .ok_or_else(|| CommandError::ExecutionFailed {
                        program: "opencode".to_owned(),
                        reason: "simulated --days 7 failure".to_owned(),
                    })?
            } else {
                self.period.clone()
            };
            Ok(CommandOutput {
                exit_code: 0,
                stdout,
                stderr: String::new(),
            })
        }
    }

    fn seed_five_provider_spend_fixture(
        home: &std::path::Path,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // 1. Claude Code JSONL (cross-file duplicate message.id + 1h cache write)
        let claude_dir = home.join(".claude/projects/-home-matt-repos-pace");
        let sub_dir = claude_dir.join("sess-a/subagents");
        fs::create_dir_all(&sub_dir)?;
        fs::write(
            claude_dir.join("sess.jsonl"),
            concat!(
                r#"{"timestamp":"2026-12-20T10:00:00Z","cwd":"/home/user/repos/pace","message":{"id":"msg_1","model":"claude-sonnet-4-6","usage":{"input_tokens":1000,"output_tokens":50,"cache_read_input_tokens":10000,"cache_creation_input_tokens":500,"cache_creation":{"ephemeral_1h_input_tokens":500}}}}"#,
                "\n",
                r#"{"timestamp":"2026-12-20T10:00:02Z","cwd":"/home/user/repos/pace","message":{"id":"msg_1","model":"claude-sonnet-4-6","usage":{"input_tokens":1000,"output_tokens":200,"cache_read_input_tokens":10000,"cache_creation_input_tokens":500,"cache_creation":{"ephemeral_1h_input_tokens":500}}}}"#,
                "\n"
            ),
        )?;
        // Duplicate of msg_1 in a subagent file — cross-file dedupe must count it once!
        fs::write(
            sub_dir.join("agent-1.jsonl"),
            r#"{"timestamp":"2026-12-20T10:00:02Z","cwd":"/home/user/repos/pace","message":{"id":"msg_1","model":"claude-sonnet-4-6","usage":{"input_tokens":1000,"output_tokens":200,"cache_read_input_tokens":10000,"cache_creation_input_tokens":500,"cache_creation":{"ephemeral_1h_input_tokens":500}}}}"#,
        )?;

        // 2. Codex rollout JSONL (including regression `20000 -> 0 -> 30000` + forked rollout + archived rollout)
        let codex_dir = home.join(".codex/sessions/2026/12/20");
        fs::create_dir_all(&codex_dir)?;
        fs::write(
            codex_dir.join("rollout-2026-12-20T09-00-00.jsonl"),
            concat!(
                r#"{"type":"session_meta","timestamp":"2026-12-20T09:00:00Z","payload":{"cwd":"/home/user/repos/pace","model":"gpt-5.3-codex"}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-12-20T09:01:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":20000,"cached_input_tokens":15000,"cache_write_input_tokens":0,"output_tokens":1000,"reasoning_output_tokens":400}}}}"#,
                "\n",
                // Counter regression to 0 must NOT inflate subsequent totals!
                r#"{"type":"event_msg","timestamp":"2026-12-20T09:01:30Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":0,"cached_input_tokens":0,"cache_write_input_tokens":0,"output_tokens":0,"reasoning_output_tokens":0}}}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-12-20T09:02:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":30000,"cached_input_tokens":22000,"cache_write_input_tokens":0,"output_tokens":1500,"reasoning_output_tokens":600}}}}"#,
                "\n"
            ),
        )?;
        // Forked rollout copying parent 30000 history before fork timestamp + 1000 new input tokens after fork.
        fs::write(
            codex_dir.join("rollout-2026-12-20T10-00-00.jsonl"),
            concat!(
                r#"{"type":"session_meta","timestamp":"2026-12-20T10:00:00Z","payload":{"cwd":"/home/user/repos/pace","model":"gpt-5.3-codex","forked_from_id":"parent-1","timestamp":"2026-12-20T10:00:00Z"}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-12-20T09:02:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":30000,"cached_input_tokens":22000,"cache_write_input_tokens":0,"output_tokens":1500,"reasoning_output_tokens":600}}}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-12-20T10:05:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":31000,"cached_input_tokens":22000,"cache_write_input_tokens":0,"output_tokens":1500,"reasoning_output_tokens":600}}}}"#,
                "\n"
            ),
        )?;

        // 3. Google Antigravity transcript.jsonl (including a cache-only record!)
        let agy_dir = home.join(".gemini/antigravity-cli/brain/conv-1/.system_generated/logs");
        fs::create_dir_all(&agy_dir)?;
        fs::write(
            agy_dir.join("transcript.jsonl"),
            concat!(
                r#"{"created_at":"2026-12-19T15:00:00Z","model":"gemini-4-neon-xhigh","input_tokens":10000,"cache_read_tokens":40000,"output_tokens":2000}"#,
                "\n",
                r#"{"created_at":"2026-12-19T15:01:00Z","model":"gemini-4-neon-xhigh","cache_read_tokens":500}"#,
                "\n"
            ),
        )?;

        // 4. Grok Ultra updates.jsonl (both turn_completed AND usage_update in same file -> must NOT double count!)
        let grok_dir = home.join(".grok/sessions/ws1/sess1");
        fs::create_dir_all(&grok_dir)?;
        fs::write(
            grok_dir.join("summary.json"),
            r#"{"info":{"cwd":"/home/user/repos/baro"}}"#,
        )?;
        fs::write(
            grok_dir.join("updates.jsonl"),
            concat!(
                r#"{"timestamp":1797681600,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4.7-build":{"inputTokens":100000,"outputTokens":5000,"cachedReadTokens":80000,"cacheCreationTokens":0,"reasoningTokens":1000,"costUsdTicks":374000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797681600,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4.7-build":{"inputTokens":80000,"outputTokens":4000,"cachedReadTokens":64000,"cacheCreationTokens":0,"reasoningTokens":800,"costUsdTicks":300000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797681610,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4.7-build":{"inputTokens":80000,"outputTokens":4000,"cachedReadTokens":64000,"cacheCreationTokens":0,"reasoningTokens":800,"costUsdTicks":300000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797681620,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p2","usage":{"modelUsage":{"grok-4.7-build":{"inputTokens":20000,"outputTokens":1000,"cachedReadTokens":16000,"cacheCreationTokens":0,"reasoningTokens":200,"costUsdTicks":74000000}}}}}}"#,
                "\n"
            ),
        )?;
        Ok(())
    }

    #[test]
    fn scans_all_five_providers_dedupes_and_caches_incrementally()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let home = tmp.path();
        // Fixed timestamp: 2026-12-20T12:00:00Z
        let now = 1_797_768_000_u64;
        seed_five_provider_spend_fixture(home)?;

        // 5. OpenCode Go stats with TWO providers sharing the same model ID + corrupt activity date!
        let stats_30_json = r#"{"activity":[{"date":"9223372036854775807-01-01","steps":5},{"date":"2026-12-18","steps":30},{"date":"2026-12-20","steps":10}],"models":[{"model":{"id":"deepseek-v4.1-flash","providerID":"prov-a"},"tokens":{"input":10000,"output":2000,"reasoning":1000,"cache":{"read":40000,"write":0}},"cost":0},{"model":{"id":"deepseek-v4.1-flash","providerID":"prov-b"},"tokens":{"input":10000,"output":2000,"reasoning":1000,"cache":{"read":40000,"write":0}},"cost":0}]}"#;
        let runner = FakeOpenCodeRunner {
            today: Some(r#"{"activity":[{"date":"2026-12-20","steps":10}],"models":[{"model":{"id":"deepseek-v4.1-flash","providerID":"prov-a"},"tokens":{"input":5000,"output":1000,"reasoning":500,"cache":{"read":20000,"write":0}},"cost":0},{"model":{"id":"deepseek-v4.1-flash","providerID":"prov-b"},"tokens":{"input":5000,"output":1000,"reasoning":500,"cache":{"read":20000,"write":0}},"cost":0}]}"#.to_owned()),
            week: Some(stats_30_json.to_owned()),
            period: stats_30_json.to_owned(),
        };

        let fs_adapter = RealFileSystem::with_home(home.to_string_lossy().into_owned());
        let cache_root = home.join(".cache");
        let clock = VirtualClock::new(now);

        let snap1 = probe_spend(
            &fs_adapter,
            &runner,
            &clock,
            0,
            30,
            Some(&cache_root),
            false,
        );
        assert_eq!(snap1.by_provider.len(), 5);
        assert_eq!(snap1.daily.len(), 30);

        // Claude cross-file dedupe: 1000 in + 200 out + 10000 cache_read + 500 cache_write = 11700
        let claude = snap1
            .by_provider
            .iter()
            .find(|p| p.provider_id == ProviderId::ClaudePro)
            .ok_or("missing Claude")?;
        assert_eq!(claude.today_tokens, 11_700);
        assert_eq!(claude.tokens.output, 200);

        // Codex regression + fork dedupe: 31500 parent + 1000 new forked input = 32500
        let codex = snap1
            .by_provider
            .iter()
            .find(|p| p.provider_id == ProviderId::ChatGptPlus)
            .ok_or("missing Codex")?;
        assert_eq!(codex.today_tokens, 32_500);
        assert_eq!(codex.tokens.input, 9_000);
        assert_eq!(codex.tokens.cache_read, 22_000);
        assert_eq!(codex.tokens.output, 900);
        assert_eq!(codex.tokens.reasoning, 600);

        // Antigravity includes the 500-token cache-only record (52_000 + 500 = 52_500).
        let gemini = snap1
            .by_provider
            .iter()
            .find(|p| p.provider_id == ProviderId::GoogleUltra)
            .ok_or("missing Gemini")?;
        assert_eq!(gemini.period_tokens, 52_500);

        // Grok turn_completed supersedes usage_update (exact $0.0374, 105_000 tokens — no double count!).
        let grok = snap1
            .by_provider
            .iter()
            .find(|p| p.provider_id == ProviderId::GrokUltra)
            .ok_or("missing Grok")?;
        assert!((grok.period_cost_usd - 0.0374).abs() < 1e-6);
        assert_eq!(grok.period_tokens, 105_000);

        // OpenCode keys by (provider, model): 2 providers * 26_500 today = 53_000; 2 * 53_000 period = 106_000.
        // Upstream providerIDs ("prov-a", "prov-b") must NOT appear as local projects.
        let oc = snap1
            .by_provider
            .iter()
            .find(|p| p.provider_id == ProviderId::OpenCodeGo)
            .ok_or("missing OpenCode")?;
        assert_eq!(oc.today_tokens, 53_000);
        assert_eq!(oc.period_tokens, 106_000);
        assert!(oc.top_project.is_none());
        assert!(
            snap1
                .by_project
                .iter()
                .all(|p| p.project.as_str() != "prov-a" && p.project.as_str() != "prov-b")
        );

        // Incremental cache reuse produces identical snapshot even with NullCommandRunner.
        let snap2 = probe_spend(
            &fs_adapter,
            &NullCommandRunner,
            &clock,
            0,
            30,
            Some(&cache_root),
            false,
        );
        assert_eq!(snap2, snap1);

        // Running a shorter `--days 7` window must NOT evict the cached `--days 30` OpenCode entry.
        let _ = probe_spend(&fs_adapter, &runner, &clock, 0, 7, Some(&cache_root), false);
        let snap3 = probe_spend(
            &fs_adapter,
            &NullCommandRunner,
            &clock,
            0,
            30,
            Some(&cache_root),
            false,
        );
        assert_eq!(snap3, snap1);
        Ok(())
    }

    #[test]
    fn opencode_partial_and_forced_cache_rules_hold() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let home = tmp.path();
        let now = 1_797_768_000_u64;
        let fs_adapter = RealFileSystem::with_home(home.to_string_lossy().into_owned());
        let cache_root = home.join(".cache");
        let clock = VirtualClock::new(now);

        let full_oc = FakeOpenCodeRunner {
            today: Some(r#"{"activity":[{"date":"2026-12-20","steps":10}],"models":[{"model":{"id":"deepseek-v4.1-flash","providerID":"prov-a"},"tokens":{"input":1000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0}]}"#.to_owned()),
            week: Some(r#"{"activity":[{"date":"2026-12-18","steps":30},{"date":"2026-12-20","steps":10}],"models":[{"model":{"id":"deepseek-v4.1-flash","providerID":"prov-a"},"tokens":{"input":4000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0}]}"#.to_owned()),
            period: r#"{"activity":[{"date":"2026-12-18","steps":30},{"date":"2026-12-20","steps":10}],"models":[{"model":{"id":"deepseek-v4.1-flash","providerID":"prov-a"},"tokens":{"input":4000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0}]}"#.to_owned(),
        };
        let seeded = probe_spend(
            &fs_adapter,
            &full_oc,
            &clock,
            0,
            30,
            Some(&cache_root),
            false,
        );
        assert_eq!(seeded.by_provider.len(), 1);

        // Forced scan with failing OpenCode must NOT silently return stale OpenCode cache.
        let snap_forced = probe_spend(
            &fs_adapter,
            &NullCommandRunner,
            &clock,
            0,
            30,
            Some(&cache_root),
            true,
        );
        assert_eq!(snap_forced.by_provider.len(), 0);

        // OpenCode `--days 0` failure allocates across active days including today (no $0 today rewrite)
        // and does not pin the degraded result in cache.
        let partial_oc = FakeOpenCodeRunner {
            today: None,
            week: Some(r#"{"activity":[{"date":"2026-12-18","steps":30},{"date":"2026-12-20","steps":10}],"models":[{"model":{"id":"deepseek-v4.1-flash","providerID":"prov-a"},"tokens":{"input":4000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0}]}"#.to_owned()),
            period: r#"{"activity":[{"date":"2026-12-18","steps":30},{"date":"2026-12-20","steps":10}],"models":[{"model":{"id":"deepseek-v4.1-flash","providerID":"prov-a"},"tokens":{"input":4000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0}]}"#.to_owned(),
        };
        let snap_partial = probe_spend(
            &fs_adapter,
            &partial_oc,
            &clock,
            0,
            30,
            Some(&cache_root),
            true,
        );
        let oc_partial = snap_partial
            .by_provider
            .iter()
            .find(|p| p.provider_id == ProviderId::OpenCodeGo)
            .ok_or("missing OpenCode partial")?;
        assert_eq!(oc_partial.period_tokens, 4_000);
        assert_eq!(oc_partial.today_tokens, 1_000);
        Ok(())
    }

    #[test]
    fn opencode_duplicate_variants_and_last_7d_invariance_hold()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let home = tmp.path();
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let fs_adapter = RealFileSystem::with_home(home.to_string_lossy().into_owned());
        let clock = VirtualClock::new(now);

        // Two variant rows for the exact same (providerID, model.id) plus distinct 7d vs 30d bands.
        let runner = FakeOpenCodeRunner {
            today: Some(
                r#"{"activity":[{"date":"2026-12-20","steps":1}],"models":[
                    {"model":{"id":"gpt-5.4","providerID":"opencode"},"tokens":{"input":100,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":1.0},
                    {"model":{"id":"gpt-5.4","providerID":"opencode"},"tokens":{"input":100,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":1.0}
                ]}"#
                .to_owned(),
            ),
            week: Some(
                r#"{"activity":[{"date":"2026-12-18","steps":2},{"date":"2026-12-20","steps":1}],"models":[
                    {"model":{"id":"gpt-5.4","providerID":"opencode"},"tokens":{"input":300,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":3.0},
                    {"model":{"id":"gpt-5.4","providerID":"opencode"},"tokens":{"input":300,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":3.0}
                ]}"#
                .to_owned(),
            ),
            period: r#"{"activity":[{"date":"2026-12-01","steps":10},{"date":"2026-12-18","steps":2},{"date":"2026-12-20","steps":1}],"models":[
                {"model":{"id":"gpt-5.4","providerID":"opencode"},"tokens":{"input":800,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":8.0},
                {"model":{"id":"gpt-5.4","providerID":"opencode"},"tokens":{"input":800,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":8.0}
            ]}"#
            .to_owned(),
        };

        let snap_7 = probe_spend(&fs_adapter, &runner, &clock, 0, 7, None, true);
        let snap_30 = probe_spend(&fs_adapter, &runner, &clock, 0, 30, None, true);

        // Today = 200 tokens / $2.00 (variants folded, not double-subtracted).
        assert_eq!(snap_7.today.total_tokens, 200);
        assert!((snap_7.today.cost_usd - 2.0).abs() < 1e-6);
        // 7d = 600 tokens / $6.00 identically across `--days 7` and `--days 30`!
        assert_eq!(snap_7.last_7d.total_tokens, 600);
        assert!((snap_7.last_7d.cost_usd - 6.0).abs() < 1e-6);
        assert_eq!(snap_30.last_7d.total_tokens, snap_7.last_7d.total_tokens);
        assert!((snap_30.last_7d.cost_usd - snap_7.last_7d.cost_usd).abs() < 1e-6);
        // 30d = 1600 tokens / $16.00 (remaining $10 attributed strictly before 7d cutoff).
        assert_eq!(snap_30.period.total_tokens, 1_600);
        assert!((snap_30.period.cost_usd - 16.0).abs() < 1e-6);

        // Short horizon `--days 2` preserves exact 2d totals (100) AND accurate `last_7d` (1000).
        let short_runner = FakeOpenCodeRunner {
            today: Some(r#"{"activity":[],"models":[]}"#.to_owned()),
            week: Some(
                r#"{"activity":[{"date":"2026-12-14","steps":1},{"date":"2026-12-19","steps":1}],"models":[{"model":{"id":"gpt-5.4","providerID":"opencode"},"tokens":{"input":1000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":10.0}]}"#
                    .to_owned(),
            ),
            period: r#"{"activity":[{"date":"2026-12-19","steps":1}],"models":[{"model":{"id":"gpt-5.4","providerID":"opencode"},"tokens":{"input":100,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":1.0}]}"#
                .to_owned(),
        };
        let snap_2 = probe_spend(&fs_adapter, &short_runner, &clock, 0, 2, None, true);
        assert_eq!(snap_2.period.total_tokens, 100);
        assert!((snap_2.period.cost_usd - 1.0).abs() < 1e-6);
        assert_eq!(snap_2.last_7d.total_tokens, 1_000);
        assert!((snap_2.last_7d.cost_usd - 10.0).abs() < 1e-6);

        // Single-day `--days 1` returns exact today (0) AND accurate `last_7d` (1000).
        let snap_1 = probe_spend(&fs_adapter, &short_runner, &clock, 0, 1, None, true);
        assert_eq!(snap_1.period.total_tokens, 0);
        assert_eq!(snap_1.last_7d.total_tokens, 1_000);
        Ok(())
    }

    #[test]
    fn grok_cumulative_delayed_ticks_preserve_settled_days_and_never_double_charge()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let home = tmp.path();
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let grok_dir = home.join(".grok/sessions/ws-cum/sess-cum");
        fs::create_dir_all(&grok_dir)?;
        // Day 1 (2026-12-18): settled 1M tokens for $1.00.
        // Day 2 (2026-12-19): +1M tokens with 0 delayed ticks.
        // Day 3 (2026-12-20): +$3.00 ticks arrive across midnight with 0 new tokens.
        // Must preserve Day 1 = $1.00 and attribute Day 2 = $3.00 (total $4.00, never $2/$2!).
        fs::write(
            grok_dir.join("updates.jsonl"),
            concat!(
                r#"{"timestamp":1797595200,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":10000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797724790,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":2000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":10000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797724810,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":2000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":40000000000}}}}}}"#,
                "\n"
            ),
        )?;

        let fs_adapter = RealFileSystem::with_home(home.to_string_lossy().into_owned());
        let clock = VirtualClock::new(now);
        let snap = probe_spend(&fs_adapter, &NullCommandRunner, &clock, 0, 7, None, true);
        assert_eq!(snap.period.total_tokens, 2_000_000);
        assert!(
            (snap.period.cost_usd - 4.0).abs() < 1e-6,
            "expected $4.00 total, got {}",
            snap.period.cost_usd
        );
        let d18 = snap
            .daily
            .iter()
            .find(|d| d.date == "2026-12-18")
            .ok_or("missing 2026-12-18")?;
        let d19 = snap
            .daily
            .iter()
            .find(|d| d.date == "2026-12-19")
            .ok_or("missing 2026-12-19")?;
        assert!(
            (d18.cost_usd - 1.0).abs() < 1e-6,
            "settled day rewritten: {}",
            d18.cost_usd
        );
        assert!(
            (d19.cost_usd - 3.0).abs() < 1e-6,
            "delayed tick day wrong: {}",
            d19.cost_usd
        );
        Ok(())
    }

    #[test]
    fn codex_same_second_fractional_fork_and_claude_1h_order_independence()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let home = tmp.path();
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z

        // Codex fork at 10:00:00.010Z: replay at .005Z is absorbed, new turn at .990Z IS counted.
        let codex_dir = home.join(".codex/sessions/2026/12/20");
        fs::create_dir_all(&codex_dir)?;
        fs::write(
            codex_dir.join("rollout-2026-12-20T10-00-00.jsonl"),
            concat!(
                r#"{"type":"session_meta","timestamp":"2026-12-20T10:00:00.010Z","payload":{"cwd":"/home/user/repos/pace","model":"gpt-5.4","forked_from_id":"parent-frac","timestamp":"2026-12-20T10:00:00.010Z"}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-12-20T10:00:00.005Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":10000,"cached_input_tokens":0,"cache_write_input_tokens":0,"output_tokens":0,"reasoning_output_tokens":0}}}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-12-20T10:00:00.990Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":12500,"cached_input_tokens":0,"cache_write_input_tokens":0,"output_tokens":0,"reasoning_output_tokens":0}}}}"#,
                "\n"
            ),
        )?;

        // Claude higher-ranked duplicate (output=10, no 1h metadata) arrives BEFORE lower-ranked
        // duplicate (output=2, carrying 1M 1h cache write) -> must STILL preserve $6.00 1h rate!
        let claude_dir = home.join(".claude/projects/-home-matt-repos-pace");
        fs::create_dir_all(&claude_dir)?;
        fs::write(
            claude_dir.join("sess.jsonl"),
            concat!(
                r#"{"timestamp":"2026-12-20T10:00:01Z","cwd":"/home/user/repos/pace","message":{"id":"msg_1h","model":"claude-sonnet-4-6","usage":{"input_tokens":0,"output_tokens":10,"cache_read_input_tokens":0,"cache_creation_input_tokens":1000000}}}"#,
                "\n",
                r#"{"timestamp":"2026-12-20T10:00:00Z","cwd":"/home/user/repos/pace","message":{"id":"msg_1h","model":"claude-sonnet-4-6","usage":{"input_tokens":0,"output_tokens":2,"cache_read_input_tokens":0,"cache_creation_input_tokens":1000000,"cache_creation":{"ephemeral_1h_input_tokens":1000000}}}}"#,
                "\n"
            ),
        )?;

        let fs_adapter = RealFileSystem::with_home(home.to_string_lossy().into_owned());
        let clock = VirtualClock::new(now);
        let snap = probe_spend(&fs_adapter, &NullCommandRunner, &clock, 0, 7, None, true);

        let codex = snap
            .by_provider
            .iter()
            .find(|p| p.provider_id == ProviderId::ChatGptPlus)
            .ok_or("missing Codex")?;
        assert_eq!(codex.today_tokens, 2_500);

        // 1M 1h cache write ($6.00) + 10 output ($0.00015) = $6.00015 (not $3.75015 5m rate!).
        let claude = snap
            .by_provider
            .iter()
            .find(|p| p.provider_id == ProviderId::ClaudePro)
            .ok_or("missing Claude")?;
        assert!(
            (claude.period_cost_usd - 6.00015).abs() < 1e-6,
            "expected $6.00015 1h cache rate regardless of rank order, got {}",
            claude.period_cost_usd
        );
        Ok(())
    }

    struct RecordingRunner {
        calls: std::sync::Mutex<Vec<String>>,
        responses: std::collections::BTreeMap<String, String>,
    }

    impl CommandRunner for RecordingRunner {
        fn run(
            &self,
            program: &str,
            args: &[&str],
            _timeout_ms: u64,
        ) -> Result<CommandOutput, CommandError> {
            if program != "opencode" {
                return Err(CommandError::NotFound(program.to_owned()));
            }
            let day_arg = args
                .windows(2)
                .find(|w| w[0] == "--days")
                .map_or("missing", |w| w[1]);
            if let Ok(mut calls) = self.calls.lock() {
                calls.push(day_arg.to_owned());
            }
            let stdout = self.responses.get(day_arg).cloned().ok_or_else(|| {
                CommandError::ExecutionFailed {
                    program: "opencode".to_owned(),
                    reason: format!("no fixture for --days {day_arg}"),
                }
            })?;
            Ok(CommandOutput {
                exit_code: 0,
                stdout,
                stderr: String::new(),
            })
        }
    }

    #[test]
    fn opencode_shortest_first_cost_invariance_and_provider_project_isolation()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let clock = VirtualClock::new(1_797_768_000_u64); // 2026-12-20T12:00:00Z

        // Shortest-first ordering + mixed zero-cost 2d (500k) and reported $1.00 7d (1M)
        // must keep last_7d == $1.00 identically across --days 1, 2, 7, and 30.
        let mut responses = std::collections::BTreeMap::new();
        responses.insert("0".to_owned(), r#"{"activity":[],"models":[]}"#.to_owned());
        responses.insert(
            "2".to_owned(),
            r#"{"activity":[{"date":"2026-12-19","steps":1}],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":500000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0}]}"#
                .to_owned(),
        );
        responses.insert(
            "7".to_owned(),
            r#"{"activity":[{"date":"2026-12-15","steps":1},{"date":"2026-12-19","steps":1}],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":1000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":1.0}]}"#
                .to_owned(),
        );
        responses.insert(
            "30".to_owned(),
            r#"{"activity":[{"date":"2026-12-01","steps":1},{"date":"2026-12-15","steps":1},{"date":"2026-12-19","steps":1}],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":1500000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":2.0}]}"#
                .to_owned(),
        );
        let runner = RecordingRunner {
            calls: std::sync::Mutex::new(Vec::new()),
            responses,
        };
        for days in [1_u16, 2, 7, 30] {
            let snap = probe_spend(&fs_adapter, &runner, &clock, 0, days, None, true);
            assert_eq!(snap.last_7d.total_tokens, 1_000_000, "days={days}");
            assert!(
                (snap.last_7d.cost_usd - 1.0).abs() < 1e-6,
                "days={days} got {}",
                snap.last_7d.cost_usd
            );
            assert!(
                snap.by_project
                    .iter()
                    .all(|p| p.project.as_str() != "openai"),
                "providerID leaked into by_project for days={days}"
            );
        }
        let recorded = runner
            .calls
            .lock()
            .map_err(|_| "calls mutex poisoned")?
            .clone();
        assert_eq!(
            recorded,
            vec!["0", "7", "0", "2", "7", "0", "7", "0", "7", "30"]
        );

        // Concurrent increase where inner `0` exceeds outer `2` must never double-count.
        let mut skew_responses = std::collections::BTreeMap::new();
        skew_responses.insert(
            "0".to_owned(),
            r#"{"activity":[{"date":"2026-12-20","steps":1}],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":200000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0.5}]}"#
                .to_owned(),
        );
        skew_responses.insert(
            "2".to_owned(),
            r#"{"activity":[{"date":"2026-12-19","steps":1}],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":100000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0.25}]}"#
                .to_owned(),
        );
        skew_responses.insert(
            "7".to_owned(),
            r#"{"activity":[{"date":"2026-12-15","steps":1}],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":200000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0.5}]}"#
                .to_owned(),
        );
        let skew_runner = RecordingRunner {
            calls: std::sync::Mutex::new(Vec::new()),
            responses: skew_responses,
        };
        let skew_snap = probe_spend(&fs_adapter, &skew_runner, &clock, 0, 2, None, true);
        // `0` (200k) exceeds lagged `2` (100k) yet matches `7` (200k): preserve today without double-counting to 300k.
        assert_eq!(skew_snap.today.total_tokens, 200_000);
        assert_eq!(skew_snap.period.total_tokens, 200_000);
        assert_eq!(skew_snap.last_7d.total_tokens, 200_000);
        Ok(())
    }

    #[test]
    fn claude_three_duplicate_order_independence_and_grok_mixed_empty_completions()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64;
        let clock = VirtualClock::new(now);

        let lines = [
            r#"{"timestamp":"2026-12-20T10:00:00Z","cwd":"/home/user/repos/pace","message":{"id":"msg_3","model":"claude-sonnet-4-6","usage":{"input_tokens":0,"output_tokens":1,"cache_read_input_tokens":0,"cache_creation_input_tokens":1000000,"cache_creation":{"ephemeral_1h_input_tokens":1000000}}}}"#,
            r#"{"timestamp":"2026-12-20T10:00:01Z","cwd":"/home/user/repos/pace","message":{"id":"msg_3","model":"claude-sonnet-4-6","usage":{"input_tokens":0,"output_tokens":2,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#,
            r#"{"timestamp":"2026-12-20T10:00:02Z","cwd":"/home/user/repos/pace","message":{"id":"msg_3","model":"claude-sonnet-4-6","usage":{"input_tokens":0,"output_tokens":3,"cache_read_input_tokens":0,"cache_creation_input_tokens":1000000}}}"#,
        ];
        for perm in [[0, 1, 2], [1, 0, 2], [2, 1, 0], [0, 2, 1]] {
            let tmp = TempDir::new()?;
            let cdir = tmp.path().join(".claude/projects/p");
            fs::create_dir_all(&cdir)?;
            let body = perm.map(|i| lines[i]).join("\n");
            fs::write(cdir.join("sess.jsonl"), body)?;
            let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
            let snap = probe_spend(&fs_adapter, &NullCommandRunner, &clock, 0, 7, None, true);
            // 1M 1h cache write ($6.00) + 3 output ($0.000045) = $6.000045 across every permutation.
            assert!(
                (snap.period.cost_usd - 6.000_045).abs() < 1e-6,
                "perm={perm:?} got {}",
                snap.period.cost_usd
            );
        }

        // Grok: empty completion must not poison `prompt_id`; mixed session retains unmatched
        // cumulative `usage_update` delta after `turn_completed`.
        let tmp = TempDir::new()?;
        let gdir = tmp.path().join(".grok/sessions/ws/s1");
        fs::create_dir_all(&gdir)?;
        fs::write(
            gdir.join("updates.jsonl"),
            concat!(
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":0}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":100,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":0}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768002,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":250,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":0}}}}}}"#,
                "\n"
            ),
        )?;
        let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let snap = probe_spend(&fs_adapter, &NullCommandRunner, &clock, 0, 7, None, true);
        assert_eq!(snap.period.total_tokens, 250);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn spend_rejects_symlink_summary_and_fifo_or_symlink_ledger_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let home = tmp.path();
        let now = 1_797_768_000_u64;
        let clock = VirtualClock::new(now);

        let decoy = home.join("secret-summary.json");
        fs::write(&decoy, r#"{"info":{"cwd":"/tmp/leaked-project-name"}}"#)?;
        let gdir = home.join(".grok/sessions/ws/s1");
        fs::create_dir_all(&gdir)?;
        std::os::unix::fs::symlink(&decoy, gdir.join("summary.json"))?;
        fs::write(
            gdir.join("updates.jsonl"),
            r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":100,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":0}}}}}}"#,
        )?;

        let cache_root = home.join(".cache");
        let cache_dir = cache_root.join("pace");
        fs::create_dir_all(&cache_dir)?;
        let cache_path = cache_dir.join(super::LEDGER_CACHE_FILE);
        let mkfifo = std::process::Command::new("mkfifo")
            .arg(&cache_path)
            .status()?;
        assert!(mkfifo.success());

        let fs_adapter = RealFileSystem::with_home(home.to_string_lossy().into_owned());
        let snap = probe_spend(
            &fs_adapter,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache_root),
            true,
        );
        assert_eq!(snap.period.total_tokens, 100);
        assert!(
            !snap.has_partial_coverage,
            "symlinked summary.json must be ignored without flagging partial coverage: {:?}",
            snap.partial_providers
        );
        assert_eq!(snap.partial_providers, Vec::<ProviderId>::new());
        assert!(
            snap.by_project
                .iter()
                .all(|p| p.project.as_str() != "leaked-project-name")
        );
        assert_eq!(snap.by_provider[0].top_project, None);
        Ok(())
    }

    #[test]
    fn grok_reconciliation_prevents_double_charge_date_shift_and_pending_loss()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);

        // 1. Grok tickless completion covered by cumulative $3 cost -> $3 (NOT $6 double-charge).
        let t1 = TempDir::new()?;
        let g1 = t1.path().join(".grok/sessions/w/s");
        fs::create_dir_all(&g1)?;
        fs::write(
            g1.join("updates.jsonl"),
            concat!(
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":0}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                "\n"
            ),
        )?;
        let s1 = probe_spend(
            &RealFileSystem::with_home(t1.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        assert_eq!(s1.period.total_tokens, 1_000_000);
        assert!((s1.period.cost_usd - 3.0).abs() < 1e-6);

        // 2. Grok cumulative yesterday (100) + today (200) + today completion (100) -> 100 each day.
        let t2 = TempDir::new()?;
        let g2 = t2.path().join(".grok/sessions/w/s");
        fs::create_dir_all(&g2)?;
        fs::write(
            g2.join("updates.jsonl"),
            concat!(
                r#"{"timestamp":1797681600,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":100,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":0}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":200,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":0}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":100,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":0}}}}}}"#,
                "\n"
            ),
        )?;
        let s2 = probe_spend(
            &RealFileSystem::with_home(t2.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        let yday = s2
            .daily
            .iter()
            .find(|d| d.date == "2026-12-19")
            .ok_or("missing 2026-12-19")?;
        let today = s2
            .daily
            .iter()
            .find(|d| d.date == "2026-12-20")
            .ok_or("missing 2026-12-20")?;
        assert_eq!(yday.total_tokens, 100);
        assert_eq!(today.total_tokens, 100);

        // 3. Grok same-day settled ($3) + pending 1M (+$3 catalog) -> 2M tokens, $6 (NOT $3).
        let t3 = TempDir::new()?;
        let g3 = t3.path().join(".grok/sessions/w/s");
        fs::create_dir_all(&g3)?;
        fs::write(
            g3.join("updates.jsonl"),
            concat!(
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":2000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                "\n"
            ),
        )?;
        let s3 = probe_spend(
            &RealFileSystem::with_home(t3.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        assert_eq!(s3.period.total_tokens, 2_000_000);
        assert!((s3.period.cost_usd - 6.0).abs() < 1e-6);
        Ok(())
    }

    #[test]
    fn claude_zero_cw_and_opencode_rounding_and_incompatible_boundary_hold()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);

        // 1. Claude 3-duplicate where early frame carries 1M 1h metadata with 0 aggregate cache_write.
        let t4 = TempDir::new()?;
        let c4 = t4.path().join(".claude/projects/p");
        fs::create_dir_all(&c4)?;
        fs::write(
            c4.join("sess.jsonl"),
            concat!(
                r#"{"timestamp":"2026-12-20T10:00:00Z","cwd":"/home/user/repos/pace","message":{"id":"msg_cw0","model":"claude-sonnet-4-6","usage":{"input_tokens":0,"output_tokens":1,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"cache_creation":{"ephemeral_1h_input_tokens":1000000}}}}"#,
                "\n",
                r#"{"timestamp":"2026-12-20T10:00:01Z","cwd":"/home/user/repos/pace","message":{"id":"msg_cw0","model":"claude-sonnet-4-6","usage":{"input_tokens":0,"output_tokens":2,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#,
                "\n",
                r#"{"timestamp":"2026-12-20T10:00:02Z","cwd":"/home/user/repos/pace","message":{"id":"msg_cw0","model":"claude-sonnet-4-6","usage":{"input_tokens":0,"output_tokens":3,"cache_read_input_tokens":0,"cache_creation_input_tokens":1000000}}}"#,
                "\n"
            ),
        )?;
        let s4 = probe_spend(
            &RealFileSystem::with_home(t4.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        assert!((s4.period.cost_usd - 6.000_045).abs() < 1e-6);

        // 2. OpenCode cumulative catalog boundary rounding stays identical across --days 1, 2, 7, 30.
        let mut resp = std::collections::BTreeMap::new();
        resp.insert("0".to_owned(), r#"{"activity":[],"models":[]}"#.to_owned());
        resp.insert(
            "2".to_owned(),
            r#"{"activity":[{"date":"2026-12-19","steps":1}],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":1,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0}]}"#
                .to_owned(),
        );
        resp.insert(
            "7".to_owned(),
            r#"{"activity":[{"date":"2026-12-15","steps":1},{"date":"2026-12-19","steps":1}],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":2,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0}]}"#
                .to_owned(),
        );
        resp.insert(
            "30".to_owned(),
            r#"{"activity":[{"date":"2026-12-15","steps":1},{"date":"2026-12-19","steps":1}],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":2,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0}]}"#
                .to_owned(),
        );
        let oc_runner = RecordingRunner {
            calls: std::sync::Mutex::new(Vec::new()),
            responses: resp,
        };
        let t5 = TempDir::new()?;
        let fs5 = RealFileSystem::with_home(t5.path().to_string_lossy().into_owned());
        for days in [1_u16, 2, 7, 30] {
            let s = probe_spend(&fs5, &oc_runner, &clock, 0, days, None, true);
            assert!(
                (s.last_7d.cost_usd - 0.000_005).abs() < 1e-9,
                "days={days} got {}",
                s.last_7d.cost_usd
            );
        }
        Ok(())
    }

    #[test]
    fn opencode_incompatible_boundary_preserves_tokens_and_skips_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        // OpenCode incompatible inner catalog estimate ($2.50) vs outer reported ($1.00) must NOT be cached.
        let mut bad_resp = std::collections::BTreeMap::new();
        bad_resp.insert("0".to_owned(), r#"{"activity":[],"models":[]}"#.to_owned());
        bad_resp.insert(
            "7".to_owned(),
            r#"{"activity":[{"date":"2026-12-15","steps":1}],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":1000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0}]}"#
                .to_owned(),
        );
        bad_resp.insert(
            "30".to_owned(),
            r#"{"activity":[{"date":"2026-12-01","steps":1},{"date":"2026-12-15","steps":1}],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":1500000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":1.0}]}"#
                .to_owned(),
        );
        let bad_runner = RecordingRunner {
            calls: std::sync::Mutex::new(Vec::new()),
            responses: bad_resp,
        };
        let t6 = TempDir::new()?;
        let cache_root = t6.path().join(".cache");
        let fs6 = RealFileSystem::with_home(t6.path().to_string_lossy().into_owned());
        let bad_snap = probe_spend(&fs6, &bad_runner, &clock, 0, 30, Some(&cache_root), true);
        assert_eq!(bad_snap.last_7d.total_tokens, 1_000_000);
        assert_eq!(bad_snap.period.total_tokens, 1_500_000);
        assert!(
            (bad_snap.period.cost_usd - 1.0).abs() < 1e-6,
            "got {}",
            bad_snap.period.cost_usd
        );
        assert!(
            bad_snap.last_7d.cost_usd <= bad_snap.period.cost_usd + 1e-9,
            "7d={} > 30d={}",
            bad_snap.last_7d.cost_usd,
            bad_snap.period.cost_usd
        );
        let cached_after = probe_spend(
            &fs6,
            &NullCommandRunner,
            &clock,
            0,
            30,
            Some(&cache_root),
            false,
        );
        assert_eq!(cached_after.by_provider.len(), 0);
        Ok(())
    }

    #[test]
    fn grok_settled_cumulative_row_with_zero_remaining_ticks_avoids_catalog_fallback()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let g = tmp.path().join(".grok/sessions/w/s");
        fs::create_dir_all(&g)?;
        fs::write(
            g.join("updates.jsonl"),
            concat!(
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p2","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":0}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768002,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":2000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                "\n"
            ),
        )?;
        let snap = probe_spend(
            &RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        assert_eq!(snap.period.total_tokens, 2_000_000);
        assert!(
            (snap.period.cost_usd - 3.0).abs() < 1e-6,
            "got {}",
            snap.period.cost_usd
        );
        Ok(())
    }

    #[test]
    fn grok_pass2_prefers_subsequent_delta_and_dedupes_cost_only_turn()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);

        // 1. Subsequent cumulative delta covers Dec 19 completion; Dec 18 stays untouched.
        let t1 = TempDir::new()?;
        let g1 = t1.path().join(".grok/sessions/w/s");
        fs::create_dir_all(&g1)?;
        fs::write(
            g1.join("updates.jsonl"),
            concat!(
                r#"{"timestamp":1797595200,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797681600,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":2000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":0}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":3000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":90000000000}}}}}}"#,
                "\n"
            ),
        )?;
        let s1 = probe_spend(
            &RealFileSystem::with_home(t1.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        let day_tok = |d: &str| {
            s1.daily
                .iter()
                .find(|x| x.date == d)
                .map_or(0, |x| x.total_tokens)
        };
        assert_eq!(day_tok("2026-12-18"), 1_000_000);
        assert_eq!(day_tok("2026-12-19"), 2_000_000);
        assert_eq!(day_tok("2026-12-20"), 0);

        // 2. Cost-only completion (0 tokens, $3) reconciles against cumulative (1M tokens, $3).
        let t2 = TempDir::new()?;
        let g2 = t2.path().join(".grok/sessions/w/s");
        fs::create_dir_all(&g2)?;
        fs::write(
            g2.join("updates.jsonl"),
            concat!(
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                "\n"
            ),
        )?;
        let s2 = probe_spend(
            &RealFileSystem::with_home(t2.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        assert_eq!(s2.period.total_tokens, 1_000_000);
        assert!((s2.period.cost_usd - 3.0).abs() < 1e-6);
        Ok(())
    }

    #[test]
    fn claude_metadata_only_1h_frame_and_opencode_cache_eviction_hold()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);

        // 1. Claude metadata-only frame (0 aggregate tokens, 1M 1h write) merges with real frame.
        let t1 = TempDir::new()?;
        let c1 = t1.path().join(".claude/projects/p");
        fs::create_dir_all(&c1)?;
        fs::write(
            c1.join("sess.jsonl"),
            concat!(
                r#"{"timestamp":"2026-12-20T10:00:00Z","cwd":"/home/user/repos/pace","message":{"id":"msg_meta","model":"claude-sonnet-4-6","usage":{"input_tokens":0,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"cache_creation":{"ephemeral_1h_input_tokens":1000000}}}}"#,
                "\n",
                r#"{"timestamp":"2026-12-20T10:00:01Z","cwd":"/home/user/repos/pace","message":{"id":"msg_meta","model":"claude-sonnet-4-6","usage":{"input_tokens":0,"output_tokens":3,"cache_read_input_tokens":0,"cache_creation_input_tokens":1000000}}}"#,
                "\n"
            ),
        )?;
        let s1 = probe_spend(
            &RealFileSystem::with_home(t1.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        assert!((s1.period.cost_usd - 6.000_045).abs() < 1e-6);

        // 2. Forced incompatible OpenCode refresh evicts superseded cached $4 entry.
        let t2 = TempDir::new()?;
        let cache_root = t2.path().join(".cache");
        let fs2 = RealFileSystem::with_home(t2.path().to_string_lossy().into_owned());
        let mut good_resp = std::collections::BTreeMap::new();
        good_resp.insert("0".to_owned(), r#"{"activity":[],"models":[]}"#.to_owned());
        good_resp.insert(
            "7".to_owned(),
            r#"{"activity":[{"date":"2026-12-15","steps":1}],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":1000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":2.0}]}"#
                .to_owned(),
        );
        good_resp.insert(
            "30".to_owned(),
            r#"{"activity":[{"date":"2026-12-01","steps":1},{"date":"2026-12-15","steps":1}],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":1500000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":4.0}]}"#
                .to_owned(),
        );
        let good_runner = RecordingRunner {
            calls: std::sync::Mutex::new(Vec::new()),
            responses: good_resp,
        };
        let seeded = probe_spend(&fs2, &good_runner, &clock, 0, 30, Some(&cache_root), true);
        assert!((seeded.period.cost_usd - 4.0).abs() < 1e-6);

        let mut bad_resp = std::collections::BTreeMap::new();
        bad_resp.insert("0".to_owned(), r#"{"activity":[],"models":[]}"#.to_owned());
        bad_resp.insert(
            "7".to_owned(),
            r#"{"activity":[{"date":"2026-12-15","steps":1}],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":1000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0}]}"#
                .to_owned(),
        );
        bad_resp.insert(
            "30".to_owned(),
            r#"{"activity":[{"date":"2026-12-01","steps":1},{"date":"2026-12-15","steps":1}],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":1500000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":1.0}]}"#
                .to_owned(),
        );
        let bad_runner = RecordingRunner {
            calls: std::sync::Mutex::new(Vec::new()),
            responses: bad_resp,
        };
        let refreshed = probe_spend(&fs2, &bad_runner, &clock, 0, 30, Some(&cache_root), true);
        assert!((refreshed.period.cost_usd - 1.0).abs() < 1e-6);
        let after = probe_spend(
            &fs2,
            &NullCommandRunner,
            &clock,
            0,
            30,
            Some(&cache_root),
            false,
        );
        assert_eq!(after.by_provider.len(), 0);
        Ok(())
    }

    #[test]
    fn grok_explicit_costs_reconcile_across_dates_before_tickless_turns()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);

        // 1. Yesterday cost-only $3 + today tickless 1M + today cum 1M/$6 => 1M, $6.
        let t1 = TempDir::new()?;
        let g1 = t1.path().join(".grok/sessions/w/s");
        fs::create_dir_all(&g1)?;
        fs::write(
            g1.join("updates.jsonl"),
            concat!(
                r#"{"timestamp":1797681600,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p2","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":0}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":60000000000}}}}}}"#,
                "\n"
            ),
        )?;
        let s1 = probe_spend(
            &RealFileSystem::with_home(t1.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        assert_eq!(s1.period.total_tokens, 1_000_000);
        assert!((s1.period.cost_usd - 6.0).abs() < 1e-6);

        // 2. Yesterday priced 1M/$5 + today tickless 1M + today cum 2M/$8 => 2M, $8 ($5 / $3).
        let t2 = TempDir::new()?;
        let g2 = t2.path().join(".grok/sessions/w/s");
        fs::create_dir_all(&g2)?;
        fs::write(
            g2.join("updates.jsonl"),
            concat!(
                r#"{"timestamp":1797681600,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p2","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":0}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":2000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":80000000000}}}}}}"#,
                "\n"
            ),
        )?;
        let s2 = probe_spend(
            &RealFileSystem::with_home(t2.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        let day_cost = |d: &str| {
            s2.daily
                .iter()
                .find(|x| x.date == d)
                .map_or(0.0, |x| x.cost_usd)
        };
        assert_eq!(s2.period.total_tokens, 2_000_000);
        assert!((s2.period.cost_usd - 8.0).abs() < 1e-6);
        assert!((day_cost("2026-12-19") - 5.0).abs() < 1e-6);
        assert!((day_cost("2026-12-20") - 3.0).abs() < 1e-6);
        Ok(())
    }

    #[test]
    fn claude_modelless_1h_frame_merges_and_opencode_propagates_equal_outer_cost()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);

        // 1. Modelless metadata-only 1h frame merges onto billable frame; lone one emits nothing.
        let t1 = TempDir::new()?;
        let c1 = t1.path().join(".claude/projects/p");
        fs::create_dir_all(&c1)?;
        fs::write(
            c1.join("sess.jsonl"),
            concat!(
                r#"{"timestamp":"2026-12-20T10:00:00Z","cwd":"/home/user/repos/pace","message":{"id":"msg_nomodel","usage":{"input_tokens":0,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"cache_creation":{"ephemeral_1h_input_tokens":1000000}}}}"#,
                "\n",
                r#"{"timestamp":"2026-12-20T10:00:01Z","cwd":"/home/user/repos/pace","message":{"id":"msg_nomodel","model":"claude-sonnet-4-6","usage":{"input_tokens":0,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":1000000}}}"#,
                "\n",
                r#"{"timestamp":"2026-12-20T10:00:02Z","cwd":"/home/user/repos/pace","message":{"id":"msg_orphan","usage":{"input_tokens":0,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"cache_creation":{"ephemeral_1h_input_tokens":500000}}}}"#,
                "\n"
            ),
        )?;
        let s1 = probe_spend(
            &RealFileSystem::with_home(t1.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        assert_eq!(s1.period.total_tokens, 1_000_000);
        assert!((s1.period.cost_usd - 6.0).abs() < 1e-6);

        // 2. OpenCode equal-token bands propagate outer reported cost down to populated inner day.
        let t2 = TempDir::new()?;
        let fs2 = RealFileSystem::with_home(t2.path().to_string_lossy().into_owned());
        let mut resp = std::collections::BTreeMap::new();
        resp.insert(
            "0".to_owned(),
            r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":1000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0}]}"#
                .to_owned(),
        );
        resp.insert(
            "7".to_owned(),
            r#"{"activity":[{"date":"2026-12-20","steps":1}],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":1000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":2.0}]}"#
                .to_owned(),
        );
        let r7 = RecordingRunner {
            calls: std::sync::Mutex::new(Vec::new()),
            responses: resp.clone(),
        };
        let s7 = probe_spend(&fs2, &r7, &clock, 0, 7, None, true);
        assert_eq!(s7.today.total_tokens, 1_000_000);
        assert!((s7.today.cost_usd - 2.0).abs() < 1e-6);
        assert!(
            s7.daily
                .iter()
                .filter(|d| d.date != "2026-12-20")
                .all(|d| d.cost_usd == 0.0)
        );

        // 3. Three-horizon chain: today 1M/$0, 7d 1M/$0, 30d 1M/$2 => today 1M/$2.
        resp.insert(
            "7".to_owned(),
            r#"{"activity":[{"date":"2026-12-20","steps":1}],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":1000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0}]}"#
                .to_owned(),
        );
        resp.insert(
            "30".to_owned(),
            r#"{"activity":[{"date":"2026-12-20","steps":1}],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":1000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":2.0}]}"#
                .to_owned(),
        );
        let r30 = RecordingRunner {
            calls: std::sync::Mutex::new(Vec::new()),
            responses: resp,
        };
        let s30 = probe_spend(&fs2, &r30, &clock, 0, 30, None, true);
        assert_eq!(s30.today.total_tokens, 1_000_000);
        assert!((s30.today.cost_usd - 2.0).abs() < 1e-6);
        assert!(
            s30.daily
                .iter()
                .filter(|d| d.date != "2026-12-20")
                .all(|d| d.cost_usd == 0.0)
        );
        Ok(())
    }

    #[test]
    fn grok_delayed_split_settlement_and_opencode_short_window_propagation()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);

        // 1. Delayed $8 split into two $4 rows reconciles yesterday's $5 explicit turn (NOT $9).
        let t1 = TempDir::new()?;
        let g1 = t1.path().join(".grok/sessions/w/s");
        fs::create_dir_all(&g1)?;
        fs::write(
            g1.join("updates.jsonl"),
            concat!(
                r#"{"timestamp":1797681600,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797681601,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":0}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p2","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":0}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":2000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":80000000000}}}}}}"#,
                "\n"
            ),
        )?;
        let s1 = probe_spend(
            &RealFileSystem::with_home(t1.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        let day_cost = |d: &str| {
            s1.daily
                .iter()
                .find(|x| x.date == d)
                .map_or(0.0, |x| x.cost_usd)
        };
        assert_eq!(s1.period.total_tokens, 2_000_000);
        assert!((s1.period.cost_usd - 8.0).abs() < 1e-6);
        assert!((day_cost("2026-12-19") - 5.0).abs() < 1e-6);
        assert!((day_cost("2026-12-20") - 3.0).abs() < 1e-6);

        // 2. OpenCode --days 2 evaluates today_ok after week->period cost propagation.
        let t2 = TempDir::new()?;
        let fs2 = RealFileSystem::with_home(t2.path().to_string_lossy().into_owned());
        let mut resp = std::collections::BTreeMap::new();
        resp.insert(
            "0".to_owned(),
            r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":1000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":2.0}]}"#
                .to_owned(),
        );
        resp.insert(
            "2".to_owned(),
            r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":2000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0}]}"#
                .to_owned(),
        );
        resp.insert(
            "7".to_owned(),
            r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":2000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":4.0}]}"#
                .to_owned(),
        );
        let r2 = RecordingRunner {
            calls: std::sync::Mutex::new(Vec::new()),
            responses: resp,
        };
        let s2 = probe_spend(&fs2, &r2, &clock, 0, 2, None, true);
        assert_eq!(s2.today.total_tokens, 1_000_000);
        assert!((s2.today.cost_usd - 2.0).abs() < 1e-6);
        assert_eq!(s2.last_7d.total_tokens, 2_000_000);
        assert!((s2.last_7d.cost_usd - 4.0).abs() < 1e-6);
        Ok(())
    }

    #[test]
    fn grok_cross_category_delayed_settlement_and_opencode_missing_mid_cost()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);

        // 1. Day 1 cum 1M input/$0, Day 1 turn 1M output/$5, Day 2 cum 1M in + 1M out/$8 => $8.
        let t1 = TempDir::new()?;
        let g1 = t1.path().join(".grok/sessions/w/s");
        fs::create_dir_all(&g1)?;
        fs::write(
            g1.join("updates.jsonl"),
            concat!(
                r#"{"timestamp":1797681600,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":0}}}}}}"#,
                "\n",
                r#"{"timestamp":1797681601,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":1000000,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":1000000,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":80000000000}}}}}}"#,
                "\n"
            ),
        )?;
        let s1 = probe_spend(
            &RealFileSystem::with_home(t1.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        assert_eq!(s1.period.total_tokens, 2_000_000);
        assert!((s1.period.cost_usd - 8.0).abs() < 1e-6);

        // 2. OpenCode --days 2 missing mid cost: today 1M/$2, 2d 2M/$0, 7d 3M/$6 => uncached.
        let t2 = TempDir::new()?;
        let cache_root = t2.path().join(".cache");
        let fs2 = RealFileSystem::with_home(t2.path().to_string_lossy().into_owned());
        let mut resp = std::collections::BTreeMap::new();
        resp.insert(
            "0".to_owned(),
            r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":1000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":2.0}]}"#
                .to_owned(),
        );
        resp.insert(
            "2".to_owned(),
            r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":2000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0}]}"#
                .to_owned(),
        );
        resp.insert(
            "7".to_owned(),
            r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":3000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":6.0}]}"#
                .to_owned(),
        );
        let r2 = RecordingRunner {
            calls: std::sync::Mutex::new(Vec::new()),
            responses: resp,
        };
        let s2 = probe_spend(&fs2, &r2, &clock, 0, 2, Some(&cache_root), true);
        assert_eq!(s2.today.total_tokens, 1_000_000);
        assert!((s2.today.cost_usd - 2.0).abs() < 1e-6);
        assert_eq!(s2.last_7d.total_tokens, 3_000_000);
        assert!((s2.last_7d.cost_usd - 6.0).abs() < 1e-6);
        let cached = probe_spend(
            &fs2,
            &NullCommandRunner,
            &clock,
            0,
            2,
            Some(&cache_root),
            false,
        );
        assert_eq!(cached.by_provider.len(), 0);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn grok_transient_summary_error_skips_cache_and_dir_symlink_is_ignored()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);

        // 1. Unreadable summary.json is not cached as permanently unattributed.
        let t1 = TempDir::new()?;
        let cache_root = t1.path().join(".cache");
        let g1 = t1.path().join(".grok/sessions/w/s1");
        fs::create_dir_all(&g1)?;
        let summary_path = g1.join("summary.json");
        fs::write(&summary_path, r#"{"info":{"cwd":"/src/pace"}}"#)?;
        fs::write(
            g1.join("updates.jsonl"),
            r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
        )?;
        let fs1 = RealFileSystem::with_home(t1.path().to_string_lossy().into_owned());
        let mut denied = fs::metadata(&summary_path)?.permissions();
        denied.set_mode(0o000);
        fs::set_permissions(&summary_path, denied)?;
        let blocked = probe_spend(
            &fs1,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache_root),
            false,
        );
        let mut restored = fs::metadata(&summary_path)?.permissions();
        restored.set_mode(0o644);
        fs::set_permissions(&summary_path, restored)?;
        if blocked
            .by_provider
            .first()
            .and_then(|p| p.top_project.as_ref().map(pace_core::NonEmptyLabel::as_str))
            .is_none()
        {
            let after = probe_spend(
                &fs1,
                &NullCommandRunner,
                &clock,
                0,
                7,
                Some(&cache_root),
                false,
            );
            assert_eq!(
                after
                    .by_provider
                    .first()
                    .and_then(|p| p.top_project.as_ref().map(pace_core::NonEmptyLabel::as_str)),
                Some("pace")
            );
        }

        // 2. Sibling directory symlink inside .grok/sessions/w/ does not duplicate session usage.
        let t2 = TempDir::new()?;
        let g2 = t2.path().join(".grok/sessions/w/real");
        fs::create_dir_all(&g2)?;
        fs::write(
            g2.join("updates.jsonl"),
            r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
        )?;
        symlink(&g2, t2.path().join(".grok/sessions/w/link"))?;
        let s2 = probe_spend(
            &RealFileSystem::with_home(t2.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        assert_eq!(s2.period.total_tokens, 1_000_000);
        assert!((s2.period.cost_usd - 3.0).abs() < 1e-6);
        Ok(())
    }

    #[test]
    fn grok_pending_turn_isolation_and_delayed_cache_reclass()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);

        // 1. Day 1 settled $3 + Day 2 pending 1M out + Day 2 explicit 1M out/$5 => $8 (Day 1 stays $3).
        let t1 = TempDir::new()?;
        let g1 = t1.path().join(".grok/sessions/w/s");
        fs::create_dir_all(&g1)?;
        fs::write(
            g1.join("updates.jsonl"),
            concat!(
                r#"{"timestamp":1797681600,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":1000000,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":1000000,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                "\n"
            ),
        )?;
        let s1 = probe_spend(
            &RealFileSystem::with_home(t1.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        let day_cost = |d: &str| {
            s1.daily
                .iter()
                .find(|x| x.date == d)
                .map_or(0.0, |x| x.cost_usd)
        };
        assert_eq!(s1.period.total_tokens, 2_000_000);
        assert!((s1.period.cost_usd - 8.0).abs() < 1e-6);
        assert!((day_cost("2026-12-19") - 3.0).abs() < 1e-6);
        assert!((day_cost("2026-12-20") - 5.0).abs() < 1e-6);

        // 2. Delayed cache + reasoning reclassification never doubles tokens or spend.
        let t2 = TempDir::new()?;
        let g2 = t2.path().join(".grok/sessions/w/s");
        fs::create_dir_all(&g2)?;
        fs::write(
            g2.join("updates.jsonl"),
            concat!(
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":1000,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":0}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":1000,"cachedReadTokens":1000000,"cacheCreationTokens":0,"reasoningTokens":1000,"costUsdTicks":30000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768002,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":1000,"cachedReadTokens":1000000,"cacheCreationTokens":0,"reasoningTokens":1000,"costUsdTicks":30000000000}}}}}}"#,
                "\n"
            ),
        )?;
        let s2 = probe_spend(
            &RealFileSystem::with_home(t2.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        assert_eq!(s2.period.total_tokens, 1_001_000);
        assert!((s2.period.cost_usd - 3.0).abs() < 1e-6);
        Ok(())
    }

    #[test]
    fn opencode_missing_7d_cost_reconstructs_across_1d_7d_30d()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let mut resp = std::collections::BTreeMap::new();
        resp.insert(
            "0".to_owned(),
            r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":1000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":2.0}]}"#
                .to_owned(),
        );
        resp.insert(
            "7".to_owned(),
            r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":2000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0}]}"#
                .to_owned(),
        );
        resp.insert(
            "30".to_owned(),
            r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":3000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":6.0}]}"#
                .to_owned(),
        );
        let runner = RecordingRunner {
            calls: std::sync::Mutex::new(Vec::new()),
            responses: resp,
        };
        for days in [1_u16, 7, 30] {
            let s = probe_spend(&fs, &runner, &clock, 0, days, Some(&cache_root), true);
            assert_eq!(s.today.total_tokens, 1_000_000, "days={days}");
            assert!((s.today.cost_usd - 2.0).abs() < 1e-6, "days={days}");
            assert_eq!(s.last_7d.total_tokens, 2_000_000, "days={days}");
            assert!(
                (s.last_7d.cost_usd - 4.5).abs() < 1e-6,
                "days={days} got {}",
                s.last_7d.cost_usd
            );
            let cached = probe_spend(
                &fs,
                &NullCommandRunner,
                &clock,
                0,
                days,
                Some(&cache_root),
                false,
            );
            assert_eq!(
                cached.by_provider.len(),
                0,
                "days={days} should stay uncached"
            );
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn spend_follows_symlinked_provider_roots_and_marks_broken_symlinks_partial()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::symlink;
        let now = 1_797_768_000_u64;
        let clock = VirtualClock::new(now);
        let ext = TempDir::new()?;
        let ext_claude = ext.path().join("claude/projects/p");
        fs::create_dir_all(&ext_claude)?;
        fs::write(
            ext_claude.join("s.jsonl"),
            r#"{"timestamp":"2026-12-20T10:00:00Z","cwd":"/src/pace","message":{"id":"m1","model":"claude-sonnet-4-6","usage":{"input_tokens":1000,"output_tokens":100,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#,
        )?;
        let ext_grok = ext.path().join("grok/sessions/w/s");
        fs::create_dir_all(&ext_grok)?;
        fs::write(
            ext_grok.join("updates.jsonl"),
            r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000}}}}}}"#,
        )?;
        let home = TempDir::new()?;
        symlink(ext.path().join("claude"), home.path().join(".claude"))?;
        symlink(ext.path().join("grok"), home.path().join(".grok"))?;
        let snap = probe_spend(
            &RealFileSystem::with_home(home.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        assert_eq!(snap.by_provider.len(), 2);
        assert_eq!(snap.period.total_tokens, 2_100);
        assert!(!snap.has_partial_coverage);

        // Broken symlinked `~/.claude` must mark Claude partial rather than silently returning 0.
        let broken_home = TempDir::new()?;
        symlink(
            broken_home.path().join("missing-target"),
            broken_home.path().join(".claude"),
        )?;
        let broken_snap = probe_spend(
            &RealFileSystem::with_home(broken_home.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        assert!(broken_snap.has_partial_coverage);
        assert!(
            broken_snap
                .partial_providers
                .contains(&ProviderId::ClaudePro)
        );
        Ok(())
    }

    #[test]
    fn claude_workflow_subagents_and_null_token_counters_are_counted()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64;
        let clock = VirtualClock::new(now);
        let home = TempDir::new()?;
        let wf_dir = home
            .path()
            .join(".claude/projects/-src-pace/sess-1/subagents/workflows/wf-42");
        fs::create_dir_all(&wf_dir)?;
        fs::write(
            home.path().join(".claude/projects/-src-pace/sess-1.jsonl"),
            r#"{"timestamp":"2026-12-20T10:00:00Z","cwd":"/src/pace","message":{"id":"m-root","model":"claude-sonnet-4-6","usage":{"input_tokens":5000,"output_tokens":0,"cache_read_input_tokens":null,"cache_creation_input_tokens":null,"cache_creation":{"ephemeral_1h_input_tokens":null}}}}"#,
        )?;
        fs::write(
            wf_dir.join("agent-sub.jsonl"),
            r#"{"timestamp":"2026-12-20T10:05:00Z","cwd":"/src/pace","message":{"id":"m-sub","model":"claude-sonnet-4-6","usage":{"input_tokens":1000000,"output_tokens":2000000,"cache_read_input_tokens":null,"cache_creation_input_tokens":0}}}"#,
        )?;
        let snap = probe_spend(
            &RealFileSystem::with_home(home.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        assert_eq!(snap.period.total_tokens, 3_005_000);
        assert!(!snap.has_partial_coverage);
        Ok(())
    }

    #[test]
    fn grok_same_day_chronological_match_and_explicit_reclass_conserve_spend()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);

        // 1. Same-day settled (1M, $2), pending (+1M, $0), explicit completion (1M, $5) => $7.
        let t1 = TempDir::new()?;
        let g1 = t1.path().join(".grok/sessions/w/s");
        fs::create_dir_all(&g1)?;
        fs::write(
            g1.join("updates.jsonl"),
            concat!(
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":2000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768002,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                "\n"
            ),
        )?;
        let s1 = probe_spend(
            &RealFileSystem::with_home(t1.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        assert_eq!(s1.period.total_tokens, 2_000_000);
        assert!(
            (s1.period.cost_usd - 7.0).abs() < 1e-6,
            "got {}",
            s1.period.cost_usd
        );

        // 2. Explicit completion before cumulative cache reclassification => 1M, $3 (NOT 2M, $6).
        let t2 = TempDir::new()?;
        let g2 = t2.path().join(".grok/sessions/w/s");
        fs::create_dir_all(&g2)?;
        fs::write(
            g2.join("updates.jsonl"),
            concat!(
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":0}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768002,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":1000000,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                "\n"
            ),
        )?;
        let s2 = probe_spend(
            &RealFileSystem::with_home(t2.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        assert_eq!(s2.period.total_tokens, 1_000_000);
        assert!(
            (s2.period.cost_usd - 3.0).abs() < 1e-6,
            "got {}",
            s2.period.cost_usd
        );
        Ok(())
    }

    #[test]
    fn opencode_short_window_missing_7d_cost_preserves_tokens_uncached()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let mut resp = std::collections::BTreeMap::new();
        resp.insert(
            "0".to_owned(),
            r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":1000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":2.0}]}"#
                .to_owned(),
        );
        resp.insert(
            "2".to_owned(),
            r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":2000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":4.0}]}"#
                .to_owned(),
        );
        resp.insert(
            "7".to_owned(),
            r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":3000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0}]}"#
                .to_owned(),
        );
        let runner = RecordingRunner {
            calls: std::sync::Mutex::new(Vec::new()),
            responses: resp,
        };
        let s = probe_spend(&fs, &runner, &clock, 0, 2, Some(&cache_root), true);
        assert_eq!(s.today.total_tokens, 1_000_000);
        assert!((s.today.cost_usd - 2.0).abs() < 1e-6);
        assert_eq!(s.last_7d.total_tokens, 3_000_000);
        let cached = probe_spend(
            &fs,
            &NullCommandRunner,
            &clock,
            0,
            2,
            Some(&cache_root),
            false,
        );
        assert_eq!(cached.by_provider.len(), 0);
        Ok(())
    }

    #[test]
    fn grok_tickless_reclass_and_opencode_long_missing_30d_cost_hold()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);

        // 1. Tickless completion before cumulative cache reclassification => 1M, $3 (NOT 2M, $6).
        let t1 = TempDir::new()?;
        let g1 = t1.path().join(".grok/sessions/w/s");
        fs::create_dir_all(&g1)?;
        fs::write(
            g1.join("updates.jsonl"),
            concat!(
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":0}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":0}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768002,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":1000000,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                "\n"
            ),
        )?;
        let s1 = probe_spend(
            &RealFileSystem::with_home(t1.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        assert_eq!(s1.period.total_tokens, 1_000_000);
        assert!((s1.period.cost_usd - 3.0).abs() < 1e-6);

        // 2. OpenCode --days 30 missing 30d cost: today 1M/$2, 7d 2M/$4, 30d 3M/$0 => uncached.
        let t2 = TempDir::new()?;
        let cache_root = t2.path().join(".cache");
        let fs2 = RealFileSystem::with_home(t2.path().to_string_lossy().into_owned());
        let mut resp = std::collections::BTreeMap::new();
        resp.insert(
            "0".to_owned(),
            r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":1000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":2.0}]}"#
                .to_owned(),
        );
        resp.insert(
            "7".to_owned(),
            r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":2000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":4.0}]}"#
                .to_owned(),
        );
        resp.insert(
            "30".to_owned(),
            r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":3000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0}]}"#
                .to_owned(),
        );
        let runner = RecordingRunner {
            calls: std::sync::Mutex::new(Vec::new()),
            responses: resp,
        };
        let s2 = probe_spend(&fs2, &runner, &clock, 0, 30, Some(&cache_root), true);
        assert_eq!(s2.last_7d.total_tokens, 2_000_000);
        assert!((s2.last_7d.cost_usd - 4.0).abs() < 1e-6);
        assert_eq!(s2.period.total_tokens, 3_000_000);
        let cached = probe_spend(
            &fs2,
            &NullCommandRunner,
            &clock,
            0,
            30,
            Some(&cache_root),
            false,
        );
        assert_eq!(cached.by_provider.len(), 0);
        Ok(())
    }

    #[test]
    fn grok_pending_conserved_delayed_and_reclass_cache_savings_hold()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);

        // 1. Same-day settled 1M in/$2, pending 1M cache/$0, explicit 1M in/$5 => $7.
        let t1 = TempDir::new()?;
        let g1 = t1.path().join(".grok/sessions/w/s");
        fs::create_dir_all(&g1)?;
        fs::write(
            g1.join("updates.jsonl"),
            concat!(
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":2000000,"outputTokens":0,"cachedReadTokens":1000000,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768002,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                "\n"
            ),
        )?;
        let s1 = probe_spend(
            &RealFileSystem::with_home(t1.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        assert!(
            (s1.period.cost_usd - 7.0).abs() < 1e-6,
            "got {}",
            s1.period.cost_usd
        );

        // 2. Settled 1M/$2, completion 1M/$5, delayed pending +1M/$0 => $7 (NOT $8).
        let t2 = TempDir::new()?;
        let g2 = t2.path().join(".grok/sessions/w/s");
        fs::create_dir_all(&g2)?;
        fs::write(
            g2.join("updates.jsonl"),
            concat!(
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768002,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":2000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
                "\n"
            ),
        )?;
        let s2 = probe_spend(
            &RealFileSystem::with_home(t2.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        assert!(
            (s2.period.cost_usd - 7.0).abs() < 1e-6,
            "got {}",
            s2.period.cost_usd
        );

        // 3. Delayed cache reclassification preserves cache_read classification and $2.25 savings.
        let t3 = TempDir::new()?;
        let g3 = t3.path().join(".grok/sessions/w/s");
        fs::create_dir_all(&g3)?;
        fs::write(
            g3.join("updates.jsonl"),
            concat!(
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":0}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768002,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":1000000,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                "\n"
            ),
        )?;
        let s3 = probe_spend(
            &RealFileSystem::with_home(t3.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        assert_eq!(s3.period.tokens.cache_read, 1_000_000);
        assert!(
            (s3.period.cache_savings_usd - 2.25).abs() < 1e-6,
            "got {}",
            s3.period.cache_savings_usd
        );
        Ok(())
    }

    #[test]
    fn opencode_mixed_provider_missing_costs_and_failed_week_probe_hold()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());

        // 1. Mixed missing costs on --days 30: A (2,4,0) + B (2,0,6) => B stays $6 (NOT $10.50).
        let mut r30 = std::collections::BTreeMap::new();
        r30.insert("0".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"a"},"tokens":{"input":1000000},"cost":2.0},{"model":{"id":"gpt-5.4","providerID":"b"},"tokens":{"input":1000000},"cost":2.0}]}"#.to_owned());
        r30.insert("7".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"a"},"tokens":{"input":2000000},"cost":4.0},{"model":{"id":"gpt-5.4","providerID":"b"},"tokens":{"input":2000000},"cost":0}]}"#.to_owned());
        r30.insert("30".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"a"},"tokens":{"input":3000000},"cost":0},{"model":{"id":"gpt-5.4","providerID":"b"},"tokens":{"input":3000000},"cost":6.0}]}"#.to_owned());
        let s30 = probe_spend(
            &fs,
            &RecordingRunner {
                calls: std::sync::Mutex::new(Vec::new()),
                responses: r30,
            },
            &clock,
            0,
            30,
            None,
            true,
        );
        assert!(
            (s30.period.cost_usd - 12.5).abs() < 1e-6,
            "got {}",
            s30.period.cost_usd
        );

        // 2. Mixed missing costs on --days 2: A (2,0,6 => 2d $4.50) + B (2,3,0 => 2d $3.00) = $7.50.
        let mut r2 = std::collections::BTreeMap::new();
        r2.insert("0".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"a"},"tokens":{"input":1000000},"cost":2.0},{"model":{"id":"gpt-5.4","providerID":"b"},"tokens":{"input":1000000},"cost":2.0}]}"#.to_owned());
        r2.insert("2".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"a"},"tokens":{"input":2000000},"cost":0},{"model":{"id":"gpt-5.4","providerID":"b"},"tokens":{"input":2000000},"cost":3.0}]}"#.to_owned());
        r2.insert("7".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"a"},"tokens":{"input":3000000},"cost":6.0},{"model":{"id":"gpt-5.4","providerID":"b"},"tokens":{"input":3000000},"cost":0}]}"#.to_owned());
        let s2 = probe_spend(
            &fs,
            &RecordingRunner {
                calls: std::sync::Mutex::new(Vec::new()),
                responses: r2,
            },
            &clock,
            0,
            2,
            None,
            true,
        );
        let d2_cost = s2.today.cost_usd
            + s2.daily
                .iter()
                .find(|d| d.date == "2026-12-19")
                .map_or(0.0, |d| d.cost_usd);
        assert!((d2_cost - 7.5).abs() < 1e-6, "got {d2_cost}");

        // 3. Failed week probe on --days 2 preserves today 1M/$2 when 2d cost is missing.
        let mut rw = std::collections::BTreeMap::new();
        rw.insert("0".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"a"},"tokens":{"input":1000000},"cost":2.0}]}"#.to_owned());
        rw.insert("2".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"a"},"tokens":{"input":2000000},"cost":0}]}"#.to_owned());
        let sw = probe_spend(
            &fs,
            &RecordingRunner {
                calls: std::sync::Mutex::new(Vec::new()),
                responses: rw,
            },
            &clock,
            0,
            2,
            None,
            true,
        );
        assert_eq!(sw.today.total_tokens, 1_000_000);
        assert!((sw.today.cost_usd - 2.0).abs() < 1e-6);
        Ok(())
    }

    #[test]
    fn grok_consecutive_completions_and_codex_delayed_reclass_hold()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);

        // 1. Grok consecutive priced completions: cum 1M/$5, A 1M/$5, cum 2M/$5 (+1M pending), B 1M/$2 => 2M/$7.
        let tg = TempDir::new()?;
        let gg = tg.path().join(".grok/sessions/w/s");
        fs::create_dir_all(&gg)?;
        fs::write(
            gg.join("updates.jsonl"),
            concat!(
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768002,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":2000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768003,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p2","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
                "\n"
            ),
        )?;
        let sg = probe_spend(
            &RealFileSystem::with_home(tg.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        assert_eq!(sg.period.total_tokens, 2_000_000);
        assert!(
            (sg.period.cost_usd - 7.0).abs() < 1e-6,
            "got {}",
            sg.period.cost_usd
        );

        // 2. Codex delayed cache & reasoning reclassification on zero incremental total tokens.
        let tc = TempDir::new()?;
        let cd = tc.path().join(".codex/sessions/2026/12/20");
        fs::create_dir_all(&cd)?;
        fs::write(
            cd.join("rollout-reclass.jsonl"),
            concat!(
                r#"{"timestamp":"2026-12-20T10:00:00Z","type":"turn_context","payload":{"cwd":"/src/pace","model":"gpt-5.4"}}"#,
                "\n",
                r#"{"timestamp":"2026-12-20T10:00:01Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000000,"cached_input_tokens":0,"output_tokens":100000,"reasoning_output_tokens":0}}}}"#,
                "\n",
                r#"{"timestamp":"2026-12-20T10:00:02Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000000,"cached_input_tokens":800000,"output_tokens":100000,"reasoning_output_tokens":40000}}}}"#,
                "\n"
            ),
        )?;
        let sc = probe_spend(
            &RealFileSystem::with_home(tc.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        assert_eq!(sc.today.tokens.input, 200_000);
        assert_eq!(sc.today.tokens.cache_read, 800_000);
        assert_eq!(sc.today.tokens.output, 60_000);
        assert_eq!(sc.today.tokens.reasoning, 40_000);
        assert!(
            (sc.today.cache_savings_usd - 1.8).abs() < 1e-6,
            "got {}",
            sc.today.cache_savings_usd
        );
        Ok(())
    }

    #[test]
    fn opencode_inconsistent_outer_zero_band_and_per_key_today_hold()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());

        // 1. --days 2 inconsistent outer (7d=150 < 2d=200) preserves 2d/today uncached.
        let mut r_outer = std::collections::BTreeMap::new();
        r_outer.insert("0".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"a"},"tokens":{"input":100},"cost":1.0}]}"#.to_owned());
        r_outer.insert("2".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"a"},"tokens":{"input":200},"cost":2.0}]}"#.to_owned());
        r_outer.insert("7".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"a"},"tokens":{"input":150},"cost":1.5}]}"#.to_owned());
        let cache_root = tmp.path().join(".cache");
        let s_outer = probe_spend(
            &fs,
            &RecordingRunner {
                calls: std::sync::Mutex::new(Vec::new()),
                responses: r_outer,
            },
            &clock,
            0,
            2,
            Some(&cache_root),
            true,
        );
        assert_eq!(s_outer.today.total_tokens, 100);
        assert!((s_outer.today.cost_usd - 1.0).abs() < 1e-6);
        let d2_tokens = s_outer.today.total_tokens
            + s_outer
                .daily
                .iter()
                .find(|d| d.date == "2026-12-19")
                .map_or(0, |d| d.total_tokens);
        assert_eq!(d2_tokens, 200);
        let cached = probe_spend(
            &fs,
            &NullCommandRunner,
            &clock,
            0,
            2,
            Some(&cache_root),
            false,
        );
        assert_eq!(cached.by_provider.len(), 0);

        // 2. Equal missing today/7d boundaries assign reconstructed $2.50 to today, $0 to empty 7d gap.
        let mut r_zero = std::collections::BTreeMap::new();
        r_zero.insert("0".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"a"},"tokens":{"input":1000000},"cost":0}]}"#.to_owned());
        r_zero.insert("7".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"a"},"tokens":{"input":1000000},"cost":0}]}"#.to_owned());
        r_zero.insert("30".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"a"},"tokens":{"input":2000000},"cost":5.0}]}"#.to_owned());
        let s_zero = probe_spend(
            &fs,
            &RecordingRunner {
                calls: std::sync::Mutex::new(Vec::new()),
                responses: r_zero,
            },
            &clock,
            0,
            30,
            None,
            true,
        );
        assert!((s_zero.today.cost_usd - 2.5).abs() < 1e-6);
        let yday_cost = s_zero
            .daily
            .iter()
            .find(|d| d.date == "2026-12-19")
            .map_or(0.0, |d| d.cost_usd);
        assert!(yday_cost.abs() < 1e-6, "got yday_cost={yday_cost}");
        assert!((s_zero.period.cost_usd - 5.0).abs() < 1e-6);

        // 3. Per-key today exclusion: inconsistent Model B must not skew Model A's today attribution.
        let mut r_key = std::collections::BTreeMap::new();
        r_key.insert("0".to_owned(), r#"{"activity":[{"date":"2026-12-20","steps":1},{"date":"2026-12-19","steps":1}],"models":[{"model":{"id":"m-a","providerID":"a"},"tokens":{"input":100},"cost":1.0},{"model":{"id":"m-b","providerID":"b"},"tokens":{"input":100},"cost":1.0}]}"#.to_owned());
        r_key.insert("7".to_owned(), r#"{"activity":[{"date":"2026-12-20","steps":1},{"date":"2026-12-19","steps":1}],"models":[{"model":{"id":"m-a","providerID":"a"},"tokens":{"input":300},"cost":3.0},{"model":{"id":"m-b","providerID":"b"},"tokens":{"input":50},"cost":0.5}]}"#.to_owned());
        r_key.insert("30".to_owned(), r#"{"activity":[{"date":"2026-12-20","steps":1},{"date":"2026-12-19","steps":1}],"models":[{"model":{"id":"m-a","providerID":"a"},"tokens":{"input":500},"cost":5.0},{"model":{"id":"m-b","providerID":"b"},"tokens":{"input":50},"cost":0.5}]}"#.to_owned());
        let s_key = probe_spend(
            &fs,
            &RecordingRunner {
                calls: std::sync::Mutex::new(Vec::new()),
                responses: r_key,
            },
            &clock,
            0,
            30,
            None,
            true,
        );
        // Model A must contribute exactly 100/$1 today; Model B's 50/$0.50 splits across 2 days (25/$0.25 today).
        assert_eq!(s_key.today.total_tokens, 125);
        assert!((s_key.today.cost_usd - 1.25).abs() < 1e-6);
        Ok(())
    }

    #[test]
    fn grok_delayed_pending_after_both_completions_preserves_settled_match()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);

        // Grok: cum 1M/$5, A 1M/$5, B 1M/$2, delayed cum 2M/$5 => 2M/$7 (NOT $10).
        let tg = TempDir::new()?;
        let gg = tg.path().join(".grok/sessions/w/s");
        fs::create_dir_all(&gg)?;
        fs::write(
            gg.join("updates.jsonl"),
            concat!(
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768002,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p2","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768003,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":2000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                "\n"
            ),
        )?;
        let sg = probe_spend(
            &RealFileSystem::with_home(tg.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        assert_eq!(sg.period.total_tokens, 2_000_000);
        assert!(
            (sg.period.cost_usd - 7.0).abs() < 1e-6,
            "got {}",
            sg.period.cost_usd
        );
        Ok(())
    }

    #[test]
    fn opencode_unified_two_band_and_omitted_mid_horizon_hold()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let cache_root = tmp.path().join(".cache");

        // 2. OpenCode missing today cost is invariant ($2.50 today, uncached) across 1d/7d/30d.
        let mut r_miss = std::collections::BTreeMap::new();
        r_miss.insert("0".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":1000000},"cost":0}]}"#.to_owned());
        r_miss.insert("7".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":2000000},"cost":5.0}]}"#.to_owned());
        r_miss.insert("30".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":3000000},"cost":7.5}]}"#.to_owned());
        let runner_miss = RecordingRunner {
            calls: std::sync::Mutex::new(Vec::new()),
            responses: r_miss,
        };
        for days in [1_u16, 7, 30] {
            let s = probe_spend(&fs, &runner_miss, &clock, 0, days, Some(&cache_root), true);
            assert!(
                (s.today.cost_usd - 2.5).abs() < 1e-6,
                "days={days} got {}",
                s.today.cost_usd
            );
            let cached = probe_spend(
                &fs,
                &NullCommandRunner,
                &clock,
                0,
                days,
                Some(&cache_root),
                false,
            );
            assert_eq!(
                cached.by_provider.len(),
                0,
                "days={days} must stay uncached"
            );
        }

        // 3. OpenCode per-key isolation holds on --days 7 (125/$1.25 today, NOT 175/$1.75).
        let mut r_7d = std::collections::BTreeMap::new();
        r_7d.insert("0".to_owned(), r#"{"activity":[{"date":"2026-12-20","steps":1},{"date":"2026-12-19","steps":1}],"models":[{"model":{"id":"m-a","providerID":"a"},"tokens":{"input":100},"cost":1.0},{"model":{"id":"m-b","providerID":"b"},"tokens":{"input":100},"cost":1.0}]}"#.to_owned());
        r_7d.insert("7".to_owned(), r#"{"activity":[{"date":"2026-12-20","steps":1},{"date":"2026-12-19","steps":1}],"models":[{"model":{"id":"m-a","providerID":"a"},"tokens":{"input":300},"cost":3.0},{"model":{"id":"m-b","providerID":"b"},"tokens":{"input":50},"cost":0.5}]}"#.to_owned());
        let s_7d = probe_spend(
            &fs,
            &RecordingRunner {
                calls: std::sync::Mutex::new(Vec::new()),
                responses: r_7d,
            },
            &clock,
            0,
            7,
            None,
            true,
        );
        assert_eq!(s_7d.today.total_tokens, 125);
        assert!((s_7d.today.cost_usd - 1.25).abs() < 1e-6);

        // 4. OpenCode omitted intermediate 7d key preserves valid today uncached across 1d/7d/30d.
        let mut r_omit = std::collections::BTreeMap::new();
        r_omit.insert("0".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"m-a","providerID":"a"},"tokens":{"input":1000000},"cost":2.0}]}"#.to_owned());
        r_omit.insert("7".to_owned(), r#"{"activity":[],"models":[]}"#.to_owned());
        r_omit.insert("30".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"m-a","providerID":"a"},"tokens":{"input":1000000},"cost":2.0}]}"#.to_owned());
        let runner_omit = RecordingRunner {
            calls: std::sync::Mutex::new(Vec::new()),
            responses: r_omit,
        };
        for days in [1_u16, 7, 30] {
            let s_omit = probe_spend(&fs, &runner_omit, &clock, 0, days, Some(&cache_root), true);
            assert_eq!(s_omit.today.total_tokens, 1_000_000, "days={days}");
            assert!(
                (s_omit.today.cost_usd - 2.0).abs() < 1e-6,
                "days={days} got {}",
                s_omit.today.cost_usd
            );
            assert_eq!(s_omit.last_7d.total_tokens, 1_000_000, "days={days}");
            let cached_omit = probe_spend(
                &fs,
                &NullCommandRunner,
                &clock,
                0,
                days,
                Some(&cache_root),
                false,
            );
            assert_eq!(
                cached_omit.by_provider.len(),
                0,
                "days={days} must stay uncached"
            );
        }
        Ok(())
    }

    #[test]
    fn grok_delayed_settlement_reservations_and_opencode_nonmonotonic_mid_hold()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);

        let grok_cases = [
            // Exact delayed settlement after consecutive completions: A $5, B $2, cum $5, cum 2M/$5 => $7.
            concat!(
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p2","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768002,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768003,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":2000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                "\n"
            ),
            // Non-exact unequal ticks: A $5, B $2, cum $4, cum 2M/$4 => $7 (B takes pending, A absorbs $4).
            concat!(
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p2","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768002,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":40000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768003,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":2000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":40000000000}}}}}}"#,
                "\n"
            ),
            // Cross-day delayed exact settlement: day-1 A $5, B $2; day-2 cum $5, cum 2M/$5 => $7.
            concat!(
                r#"{"timestamp":1797681600,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797681601,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p2","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":2000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                "\n"
            ),
        ];
        for (i, body) in grok_cases.into_iter().enumerate() {
            let tg = TempDir::new()?;
            let gg = tg.path().join(".grok/sessions/w/s");
            fs::create_dir_all(&gg)?;
            fs::write(gg.join("updates.jsonl"), body)?;
            let sg = probe_spend(
                &RealFileSystem::with_home(tg.path().to_string_lossy().into_owned()),
                &NullCommandRunner,
                &clock,
                0,
                7,
                None,
                true,
            );
            assert_eq!(sg.period.total_tokens, 2_000_000, "case={i}");
            assert!(
                (sg.period.cost_usd - 7.0).abs() < 1e-6,
                "case={i} got {}",
                sg.period.cost_usd
            );
        }

        // OpenCode non-monotonic intermediate cost (1M/$5, 2M/$2, 3M/$9) preserves today $5 & 7d $9.
        let tmp = TempDir::new()?;
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let cache_root = tmp.path().join(".cache");
        let mut r_mid = std::collections::BTreeMap::new();
        r_mid.insert("0".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"m-a","providerID":"a"},"tokens":{"input":1000000},"cost":5.0}]}"#.to_owned());
        r_mid.insert("2".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"m-a","providerID":"a"},"tokens":{"input":2000000},"cost":2.0}]}"#.to_owned());
        r_mid.insert("7".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"m-a","providerID":"a"},"tokens":{"input":3000000},"cost":9.0}]}"#.to_owned());
        let runner_mid = RecordingRunner {
            calls: std::sync::Mutex::new(Vec::new()),
            responses: r_mid,
        };
        for days in [1_u16, 2, 7] {
            let sm = probe_spend(&fs, &runner_mid, &clock, 0, days, Some(&cache_root), true);
            assert!(
                (sm.today.cost_usd - 5.0).abs() < 1e-6,
                "days={days} got today={}",
                sm.today.cost_usd
            );
            assert!(
                (sm.last_7d.cost_usd - 9.0).abs() < 1e-6,
                "days={days} got 7d={}",
                sm.last_7d.cost_usd
            );
        }
        let cached = probe_spend(
            &fs,
            &NullCommandRunner,
            &clock,
            0,
            2,
            Some(&cache_root),
            false,
        );
        assert_eq!(cached.by_provider.len(), 0);
        Ok(())
    }

    #[test]
    fn grok_cross_day_reversed_nonexact_and_two_settled_pairing_hold()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);

        let cases = [
            // Cross-day reversed-cost non-exact delayed settlement: day-1 A $2, B $5; day-2 cum $4, cum 2M/$4 => $7.
            concat!(
                r#"{"timestamp":1797681600,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797681601,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p2","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":40000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":2000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":40000000000}}}}}}"#,
                "\n"
            ),
            // Two non-exact settled rows: A $2, B $5, settled $1, settled $4 => $7 ($5 absorbs $4, $2 absorbs $1).
            concat!(
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p2","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768002,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":10000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768003,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":2000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                "\n"
            ),
            // Mixed-day delayed settlement: yesterday A $2, today B $5, today cum $4 & 2M/$4 => $7 (NOT $9).
            concat!(
                r#"{"timestamp":1797681600,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p2","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":40000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768002,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":2000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":40000000000}}}}}}"#,
                "\n"
            ),
        ];
        for (i, body) in cases.into_iter().enumerate() {
            let tg = TempDir::new()?;
            let gg = tg.path().join(".grok/sessions/w/s");
            fs::create_dir_all(&gg)?;
            fs::write(gg.join("updates.jsonl"), body)?;
            let sg = probe_spend(
                &RealFileSystem::with_home(tg.path().to_string_lossy().into_owned()),
                &NullCommandRunner,
                &clock,
                0,
                7,
                None,
                true,
            );
            assert_eq!(sg.period.total_tokens, 2_000_000, "case={i}");
            assert!(
                (sg.period.cost_usd - 7.0).abs() < 1e-6,
                "case={i} got {}",
                sg.period.cost_usd
            );
        }
        Ok(())
    }

    #[test]
    fn opencode_explicit_zero_keys_and_incompat_week_cost_hold()
    -> Result<(), Box<dyn std::error::Error>> {
        let noon = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock_noon = VirtualClock::new(noon);
        let tmp = TempDir::new()?;
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let cache_root = tmp.path().join(".cache");

        // 1. Explicitly present zero-valued keys in 7d/30d are incompatible, NOT omitted.
        let mut r_zero = std::collections::BTreeMap::new();
        r_zero.insert("0".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"m-a","providerID":"a"},"tokens":{"input":1000000},"cost":2.0}]}"#.to_owned());
        r_zero.insert("7".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"m-a","providerID":"a"},"tokens":{"input":0},"cost":0}]}"#.to_owned());
        r_zero.insert("30".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"m-a","providerID":"a"},"tokens":{"input":0},"cost":0}]}"#.to_owned());
        let runner_zero = RecordingRunner {
            calls: std::sync::Mutex::new(Vec::new()),
            responses: r_zero,
        };
        for days in [1_u16, 7, 30] {
            let s = probe_spend(
                &fs,
                &runner_zero,
                &clock_noon,
                0,
                days,
                Some(&cache_root),
                true,
            );
            assert_eq!(s.today.total_tokens, 0, "days={days}");
            let cached = probe_spend(
                &fs,
                &NullCommandRunner,
                &clock_noon,
                0,
                days,
                Some(&cache_root),
                false,
            );
            assert_eq!(cached.by_provider.len(), 0, "days={days}");
        }

        // 2. Incompatible 7d cost (1M/$5, 2M/$2, 3M/$9) keeps today $5 uncached across 1d/7d/30d.
        let mut r_wk = std::collections::BTreeMap::new();
        r_wk.insert("0".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"m-a","providerID":"a"},"tokens":{"input":1000000},"cost":5.0}]}"#.to_owned());
        r_wk.insert("7".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"m-a","providerID":"a"},"tokens":{"input":2000000},"cost":2.0}]}"#.to_owned());
        r_wk.insert("30".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"m-a","providerID":"a"},"tokens":{"input":3000000},"cost":9.0}]}"#.to_owned());
        let runner_wk = RecordingRunner {
            calls: std::sync::Mutex::new(Vec::new()),
            responses: r_wk,
        };
        for days in [1_u16, 7, 30] {
            let s = probe_spend(
                &fs,
                &runner_wk,
                &clock_noon,
                0,
                days,
                Some(&cache_root),
                true,
            );
            assert!(
                (s.today.cost_usd - 5.0).abs() < 1e-6,
                "days={days} got {}",
                s.today.cost_usd
            );
            if days == 30 {
                assert!((s.period.cost_usd - 9.0).abs() < 1e-6);
            }
            let cached = probe_spend(
                &fs,
                &NullCommandRunner,
                &clock_noon,
                0,
                days,
                Some(&cache_root),
                false,
            );
            assert_eq!(cached.by_provider.len(), 0, "days={days}");
        }
        Ok(())
    }

    #[test]
    fn opencode_clock_rollback_rejects_future_cache() -> Result<(), Box<dyn std::error::Error>> {
        let noon = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock_noon = VirtualClock::new(noon);
        let tmp = TempDir::new()?;
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let cache_root = tmp.path().join(".cache");

        // Clock rollback rejects future-dated OpenCode cache across freshness, fallback, and retention.
        let mut r_noon = std::collections::BTreeMap::new();
        r_noon.insert("0".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"m-a","providerID":"a"},"tokens":{"input":1000000},"cost":4.0}]}"#.to_owned());
        r_noon.insert("7".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"m-a","providerID":"a"},"tokens":{"input":1000000},"cost":4.0}]}"#.to_owned());
        let _ = probe_spend(
            &fs,
            &RecordingRunner {
                calls: std::sync::Mutex::new(Vec::new()),
                responses: r_noon,
            },
            &clock_noon,
            0,
            7,
            Some(&cache_root),
            true,
        );
        let clock_10am = VirtualClock::new(noon - 7_200);
        let mut r_fresh = std::collections::BTreeMap::new();
        r_fresh.insert("0".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"m-a","providerID":"a"},"tokens":{"input":500000},"cost":1.0}]}"#.to_owned());
        r_fresh.insert("7".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"m-a","providerID":"a"},"tokens":{"input":500000},"cost":1.0}]}"#.to_owned());
        let runner_fresh = RecordingRunner {
            calls: std::sync::Mutex::new(Vec::new()),
            responses: r_fresh,
        };
        let s_fresh = probe_spend(
            &fs,
            &runner_fresh,
            &clock_10am,
            0,
            7,
            Some(&cache_root),
            false,
        );
        assert!((s_fresh.today.cost_usd - 1.0).abs() < 1e-6);

        // Re-populate at noon, roll back to 10:00 with failing runner: fallback empty & entry evicted.
        let mut r_noon2 = std::collections::BTreeMap::new();
        r_noon2.insert("0".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"m-a","providerID":"a"},"tokens":{"input":1000000},"cost":4.0}]}"#.to_owned());
        r_noon2.insert("7".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"m-a","providerID":"a"},"tokens":{"input":1000000},"cost":4.0}]}"#.to_owned());
        let _ = probe_spend(
            &fs,
            &RecordingRunner {
                calls: std::sync::Mutex::new(Vec::new()),
                responses: r_noon2,
            },
            &clock_noon,
            0,
            7,
            Some(&cache_root),
            true,
        );
        let s_fallback = probe_spend(
            &fs,
            &NullCommandRunner,
            &clock_10am,
            0,
            7,
            Some(&cache_root),
            false,
        );
        assert_eq!(s_fallback.by_provider.len(), 0);
        let clock_1201 = VirtualClock::new(noon + 60);
        let s_after = probe_spend(
            &fs,
            &NullCommandRunner,
            &clock_1201,
            0,
            7,
            Some(&cache_root),
            false,
        );
        assert_eq!(s_after.by_provider.len(), 0);
        Ok(())
    }

    #[test]
    fn opencode_conflicting_equal_tokens_and_zero_weight_costs_hold()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let cache_root = tmp.path().join(".cache");

        // 1. Equal 1M tokens with conflicting positive costs ($5, $2, $9) keep today $5 and stay uncached.
        let mut r_eq = std::collections::BTreeMap::new();
        r_eq.insert("0".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"m-a","providerID":"a"},"tokens":{"input":1000000},"cost":5.0}]}"#.to_owned());
        r_eq.insert("7".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"m-a","providerID":"a"},"tokens":{"input":1000000},"cost":2.0}]}"#.to_owned());
        r_eq.insert("30".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"m-a","providerID":"a"},"tokens":{"input":1000000},"cost":9.0}]}"#.to_owned());
        let runner_eq = RecordingRunner {
            calls: std::sync::Mutex::new(Vec::new()),
            responses: r_eq,
        };
        for days in [1_u16, 7, 30] {
            let s = probe_spend(&fs, &runner_eq, &clock, 0, days, Some(&cache_root), true);
            assert!(
                (s.today.cost_usd - 5.0).abs() < 1e-6,
                "eq days={days} got today={}",
                s.today.cost_usd
            );
            if days == 30 {
                assert!(
                    (s.period.cost_usd - 9.0).abs() < 1e-6,
                    "eq 30d got {}",
                    s.period.cost_usd
                );
            }
            let cached = probe_spend(
                &fs,
                &NullCommandRunner,
                &clock,
                0,
                days,
                Some(&cache_root),
                false,
            );
            assert_eq!(
                cached.by_provider.len(),
                0,
                "eq days={days} must stay uncached"
            );
        }

        // 2. Omitted token counts with conflicting positive costs ($5, $2, $9) preserve $9 outer uncached.
        let mut r_notok = std::collections::BTreeMap::new();
        r_notok.insert(
            "0".to_owned(),
            r#"{"activity":[],"models":[{"model":{"id":"m-a","providerID":"a"},"cost":5.0}]}"#
                .to_owned(),
        );
        r_notok.insert(
            "7".to_owned(),
            r#"{"activity":[],"models":[{"model":{"id":"m-a","providerID":"a"},"cost":2.0}]}"#
                .to_owned(),
        );
        r_notok.insert(
            "30".to_owned(),
            r#"{"activity":[],"models":[{"model":{"id":"m-a","providerID":"a"},"cost":9.0}]}"#
                .to_owned(),
        );
        let runner_notok = RecordingRunner {
            calls: std::sync::Mutex::new(Vec::new()),
            responses: r_notok,
        };
        for days in [1_u16, 7, 30] {
            let s = probe_spend(&fs, &runner_notok, &clock, 0, days, Some(&cache_root), true);
            assert!(
                (s.today.cost_usd - 5.0).abs() < 1e-6,
                "notok days={days} got today={}",
                s.today.cost_usd
            );
            if days == 30 {
                assert!(
                    (s.period.cost_usd - 9.0).abs() < 1e-6,
                    "notok 30d got {}",
                    s.period.cost_usd
                );
            }
            let cached = probe_spend(
                &fs,
                &NullCommandRunner,
                &clock,
                0,
                days,
                Some(&cache_root),
                false,
            );
            assert_eq!(
                cached.by_provider.len(),
                0,
                "notok days={days} must stay uncached"
            );
        }
        Ok(())
    }

    #[test]
    fn grok_same_day_settled_preference_and_mixed_split_settlement_hold()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);

        // 1. Yesterday 2M/$6, today 3M/$10 (+1M/$4), today completion 1M/$3 => keep yesterday 2M/$6, today 1M/$4.
        let t1 = TempDir::new()?;
        let g1 = t1.path().join(".grok/sessions/w/s");
        fs::create_dir_all(&g1)?;
        fs::write(
            g1.join("updates.jsonl"),
            concat!(
                r#"{"timestamp":1797681600,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":2000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":60000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":3000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":100000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                "\n"
            ),
        )?;
        let s1 = probe_spend(
            &RealFileSystem::with_home(t1.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        let yday = s1.daily.iter().find(|d| d.date == "2026-12-19");
        assert_eq!(yday.map(|d| d.total_tokens), Some(2_000_000));
        assert!((yday.map_or(0.0, |d| d.cost_usd) - 6.0).abs() < 1e-6);
        assert_eq!(s1.today.total_tokens, 1_000_000);
        assert!((s1.today.cost_usd - 4.0).abs() < 1e-6);

        // 2. Mixed pending+settled completion reconciles remaining $1 cost-only delta => 3M/$7 (NOT $8).
        let t2 = TempDir::new()?;
        let g2 = t2.path().join(".grok/sessions/w/s");
        fs::create_dir_all(&g2)?;
        fs::write(
            g2.join("updates.jsonl"),
            concat!(
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p2","usage":{"modelUsage":{"grok-4":{"inputTokens":2000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768002,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":40000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768003,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768004,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":3000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                "\n"
            ),
        )?;
        let s2 = probe_spend(
            &RealFileSystem::with_home(t2.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        assert_eq!(s2.period.total_tokens, 3_000_000);
        assert!(
            (s2.period.cost_usd - 7.0).abs() < 1e-6,
            "got {}",
            s2.period.cost_usd
        );
        Ok(())
    }

    #[test]
    fn opencode_equal_tokens_missing_mid_preserves_inner_cost_across_windows()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let cache_root = tmp.path().join(".cache");
        let mut resp = std::collections::BTreeMap::new();
        resp.insert("0".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"m-a","providerID":"a"},"tokens":{"input":1000000},"cost":5.0}]}"#.to_owned());
        resp.insert("7".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"m-a","providerID":"a"},"tokens":{"input":1000000},"cost":0}]}"#.to_owned());
        resp.insert("30".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"m-a","providerID":"a"},"tokens":{"input":1000000},"cost":9.0}]}"#.to_owned());
        let runner = RecordingRunner {
            calls: std::sync::Mutex::new(Vec::new()),
            responses: resp,
        };
        for days in [1_u16, 7, 30] {
            let s = probe_spend(&fs, &runner, &clock, 0, days, Some(&cache_root), true);
            assert!(
                (s.today.cost_usd - 5.0).abs() < 1e-6,
                "days={days} got today={}",
                s.today.cost_usd
            );
            assert!(
                (s.last_7d.cost_usd - 5.0).abs() < 1e-6,
                "days={days} got 7d={}",
                s.last_7d.cost_usd
            );
            if days == 30 {
                assert!(
                    (s.period.cost_usd - 9.0).abs() < 1e-6,
                    "30d got {}",
                    s.period.cost_usd
                );
            }
            let cached = probe_spend(
                &fs,
                &NullCommandRunner,
                &clock,
                0,
                days,
                Some(&cache_root),
                false,
            );
            assert_eq!(
                cached.by_provider.len(),
                0,
                "days={days} must stay uncached"
            );
        }
        Ok(())
    }

    #[test]
    fn grok_depleted_history_isolation_and_ticks_before_tokens_hold()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);

        let cases = [
            // 1. Depleted historical row (yesterday 1M out/$6 minus $5 => 0/$1) must not be drained by today's mixed turn => $11.
            (
                concat!(
                    r#"{"timestamp":1797681600,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":1000000,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":60000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797681601,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":1000000,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":1000000,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":100000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":2000000,"outputTokens":1000000,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":100000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768002,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p2","usage":{"modelUsage":{"grok-4":{"inputTokens":2000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                    "\n"
                ),
                3_000_000_u64,
                11.0_f64,
                Some((6.0_f64, 5.0_f64)),
            ),
            // 2. Ticks before tokens: cum 0/$3, cum 1M/$3, completion 1M/$3 => 1M/$3 (NOT $6).
            (
                concat!(
                    r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768002,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                    "\n"
                ),
                1_000_000,
                3.0,
                None,
            ),
            // 3. Unrelated earlier-day cost-only $3 with different ticks stays protected => $8.
            (
                concat!(
                    r#"{"timestamp":1797681600,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                    "\n"
                ),
                1_000_000,
                8.0,
                Some((3.0, 5.0)),
            ),
        ];
        for (i, (body, exp_tok, exp_cost, split)) in cases.into_iter().enumerate() {
            let tmp = TempDir::new()?;
            let g = tmp.path().join(".grok/sessions/w/s");
            fs::create_dir_all(&g)?;
            fs::write(g.join("updates.jsonl"), body)?;
            let snap = probe_spend(
                &RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned()),
                &NullCommandRunner,
                &clock,
                0,
                7,
                None,
                true,
            );
            assert_eq!(snap.period.total_tokens, exp_tok, "case={i}");
            assert!(
                (snap.period.cost_usd - exp_cost).abs() < 1e-6,
                "case={i} got {}",
                snap.period.cost_usd
            );
            if let Some((y_cost, t_cost)) = split {
                let yday = snap
                    .daily
                    .iter()
                    .find(|d| d.date == "2026-12-19")
                    .map_or(0.0, |d| d.cost_usd);
                assert!((yday - y_cost).abs() < 1e-6, "case={i} yday={yday}");
                assert!(
                    (snap.today.cost_usd - t_cost).abs() < 1e-6,
                    "case={i} today={}",
                    snap.today.cost_usd
                );
            }
        }
        Ok(())
    }

    #[test]
    fn opencode_failed_outer_keeps_inner_and_bounded_ledger_evicts_oldest()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let cache_root = tmp.path().join(".cache");

        // 1. --days 30 --fresh with failing outer "30" retains successful "0" (1M/$2) and "7" (3M/$6) uncached.
        let mut r_part = std::collections::BTreeMap::new();
        r_part.insert("0".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"m-a","providerID":"a"},"tokens":{"input":1000000},"cost":2.0}]}"#.to_owned());
        r_part.insert("7".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"m-a","providerID":"a"},"tokens":{"input":3000000},"cost":6.0}]}"#.to_owned());
        let s_part = probe_spend(
            &fs,
            &RecordingRunner {
                calls: std::sync::Mutex::new(Vec::new()),
                responses: r_part,
            },
            &clock,
            0,
            30,
            Some(&cache_root),
            true,
        );
        assert_eq!(s_part.today.total_tokens, 1_000_000);
        assert!((s_part.today.cost_usd - 2.0).abs() < 1e-6);
        assert_eq!(s_part.last_7d.total_tokens, 3_000_000);
        assert!((s_part.last_7d.cost_usd - 6.0).abs() < 1e-6);
        assert_eq!(
            probe_spend(
                &fs,
                &NullCommandRunner,
                &clock,
                0,
                30,
                Some(&cache_root),
                false
            )
            .by_provider
            .len(),
            0
        );

        // 2. --days 30 --fresh with ONLY "0" succeeding retains today 1M/$2 uncached.
        let mut r_only0 = std::collections::BTreeMap::new();
        r_only0.insert("0".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"m-a","providerID":"a"},"tokens":{"input":1000000},"cost":2.0}]}"#.to_owned());
        let s_only0 = probe_spend(
            &fs,
            &RecordingRunner {
                calls: std::sync::Mutex::new(Vec::new()),
                responses: r_only0,
            },
            &clock,
            0,
            30,
            Some(&cache_root),
            true,
        );
        assert_eq!(s_only0.today.total_tokens, 1_000_000);
        assert!((s_only0.today.cost_usd - 2.0).abs() < 1e-6);

        // 3. Bounded ledger serializer enforces max_bytes by evicting oldest entries first.
        let mut ledger = super::TokenLedgerCacheFile::empty("UTC".to_owned());
        for i in 0_u128..40 {
            ledger.files.insert(
                format!("/tmp/file-{i:02}.jsonl"),
                super::CachedFileRollup {
                    mtime_nanos: 1_000 + i,
                    file_size_bytes: 128,
                    file_id: None,
                    head_hash: None,
                    aux_mtime_nanos: 0,
                    aux_size_bytes: 0,
                    zone_key: "UTC".to_owned(),
                    parser_rev: super::CURRENT_PARSER_REV,
                    session_id: None,
                    has_session_meta: false,
                    fork_cutoff_nanos: None,
                    codex_items: Vec::new(),
                    agy_events: Vec::new(),
                    grok_project: None,
                    grok_events: Vec::new(),
                    copilot_project: None,
                    copilot_events: Vec::new(),
                    extra_events: Vec::new(),
                    entries: Vec::new(),
                },
            );
        }
        let encoded =
            super::encode_bounded_ledger(&mut ledger, 2_048).ok_or("expected bounded ledger")?;
        assert!(encoded.len() <= 2_048, "len={}", encoded.len());
        let parsed: super::TokenLedgerCacheFile = serde_json::from_slice(&encoded)?;
        assert!(parsed.files.contains_key("/tmp/file-39.jsonl"));
        assert!(!parsed.files.contains_key("/tmp/file-00.jsonl"));
        Ok(())
    }

    #[test]
    fn grok_cost_only_isolation_and_unmatched_exact_tick_hold()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);

        // 1. Mixed turn must not drain unrelated earlier-day cost-only $3 row => $8 (yday $3, today $5).
        let t1 = TempDir::new()?;
        let g1 = t1.path().join(".grok/sessions/w/s");
        fs::create_dir_all(&g1)?;
        fs::write(
            g1.join("updates.jsonl"),
            concat!(
                r#"{"timestamp":1797681600,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":70000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":2000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":70000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768002,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":2000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                "\n"
            ),
        )?;
        let s1 = probe_spend(
            &RealFileSystem::with_home(t1.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        let y1 = s1
            .daily
            .iter()
            .find(|d| d.date == "2026-12-19")
            .map_or(0.0, |d| d.cost_usd);
        assert!((y1 - 3.0).abs() < 1e-6, "got yday={y1}");
        assert!((s1.today.cost_usd - 5.0).abs() < 1e-6);
        assert!((s1.period.cost_usd - 8.0).abs() < 1e-6);

        // 2. Cost-only update $3 followed by priced completion 1M/$3 => 1M/$3 (NOT $6).
        let t2 = TempDir::new()?;
        let g2 = t2.path().join(".grok/sessions/w/s");
        fs::create_dir_all(&g2)?;
        fs::write(
            g2.join("updates.jsonl"),
            concat!(
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                "\n"
            ),
        )?;
        let s2 = probe_spend(
            &RealFileSystem::with_home(t2.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        assert_eq!(s2.period.total_tokens, 1_000_000);
        assert!((s2.period.cost_usd - 3.0).abs() < 1e-6);
        Ok(())
    }

    #[test]
    fn opencode_one_day_week_fallback_prefers_live_week() -> Result<(), Box<dyn std::error::Error>>
    {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        // OpenCode --days 1 with failing "0" and live "7" (4k tokens, 3:1 yday:today) keeps live week uncached.
        let tmp = TempDir::new()?;
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let cache_root = tmp.path().join(".cache");
        let mut r_seed = std::collections::BTreeMap::new();
        r_seed.insert("0".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"m-a","providerID":"a"},"tokens":{"input":100},"cost":1.0}]}"#.to_owned());
        r_seed.insert("7".to_owned(), r#"{"activity":[],"models":[{"model":{"id":"m-a","providerID":"a"},"tokens":{"input":100},"cost":1.0}]}"#.to_owned());
        let seed_runner = RecordingRunner {
            calls: std::sync::Mutex::new(Vec::new()),
            responses: r_seed,
        };
        let mut r_wk = std::collections::BTreeMap::new();
        r_wk.insert("7".to_owned(), r#"{"activity":[{"date":"2026-12-19","steps":3},{"date":"2026-12-20","steps":1}],"models":[{"model":{"id":"m-a","providerID":"a"},"tokens":{"input":4000},"cost":4.0}]}"#.to_owned());
        let runner_wk = RecordingRunner {
            calls: std::sync::Mutex::new(Vec::new()),
            responses: r_wk,
        };
        for (force, probe_clock) in [
            (true, VirtualClock::new(now)),
            (false, VirtualClock::new(now + 301)),
        ] {
            let _ = probe_spend(&fs, &seed_runner, &clock, 0, 1, Some(&cache_root), true);
            let sw = probe_spend(
                &fs,
                &runner_wk,
                &probe_clock,
                0,
                1,
                Some(&cache_root),
                force,
            );
            assert_eq!(sw.last_7d.total_tokens, 4_000, "force={force}");
            assert_eq!(sw.today.total_tokens, 1_000, "force={force}");
            assert_eq!(
                probe_spend(
                    &fs,
                    &NullCommandRunner,
                    &probe_clock,
                    0,
                    1,
                    Some(&cache_root),
                    false
                )
                .by_provider
                .len(),
                0,
                "force={force} must stay uncached"
            );
        }
        // When both "0" and "7" fail past TTL (<=900s) and !force, stale fallback still applies.
        let _ = probe_spend(&fs, &seed_runner, &clock, 0, 1, Some(&cache_root), true);
        let stale_clock = VirtualClock::new(now + 301);
        let s_stale = probe_spend(
            &fs,
            &NullCommandRunner,
            &stale_clock,
            0,
            1,
            Some(&cache_root),
            false,
        );
        assert_eq!(s_stale.today.total_tokens, 100);
        Ok(())
    }

    #[test]
    fn grok_settlement_provenance_exact_a2_and_pre_token_cost_hold()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);

        let cases = [
            // 1. Unrelated earlier-day token-bearing settled row must not be drained: yday $6, today $5 => $11.
            (
                concat!(
                    r#"{"timestamp":1797681600,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":1000000,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":60000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":1000000,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":100000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                    "\n"
                ),
                2_000_000_u64,
                11.0_f64,
                Some((6.0_f64, 5.0_f64)),
            ),
            // 2. Phase A2a reserves exact-tick cost-only $3 row for priced A before cost-only B $2 => $5 (NOT $8).
            (
                concat!(
                    r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768002,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768003,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p2","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
                    "\n"
                ),
                1_000_000,
                5.0,
                None,
            ),
            // 3a. Ticks precede tokens with no completion: cum 0/$3, cum 1M/$3 => 1M/$3 (NOT $6).
            (
                concat!(
                    r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                    "\n"
                ),
                1_000_000,
                3.0,
                None,
            ),
            // 3b. Ticks precede tokens with tickless completion: cum 0/$3, cum 1M/$3, turn 1M/$0 => 1M/$3 (NOT $6).
            (
                concat!(
                    r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768002,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":0}}}}}}"#,
                    "\n"
                ),
                1_000_000,
                3.0,
                None,
            ),
        ];
        for (i, (body, exp_tok, exp_cost, split)) in cases.into_iter().enumerate() {
            let tmp = TempDir::new()?;
            let g = tmp.path().join(".grok/sessions/w/s");
            fs::create_dir_all(&g)?;
            fs::write(g.join("updates.jsonl"), body)?;
            let snap = probe_spend(
                &RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned()),
                &NullCommandRunner,
                &clock,
                0,
                7,
                None,
                true,
            );
            assert_eq!(snap.period.total_tokens, exp_tok, "case={i}");
            assert!(
                (snap.period.cost_usd - exp_cost).abs() < 1e-6,
                "case={i} got {}",
                snap.period.cost_usd
            );
            if let Some((y_cost, t_cost)) = split {
                let yday = snap
                    .daily
                    .iter()
                    .find(|d| d.date == "2026-12-19")
                    .map_or(0.0, |d| d.cost_usd);
                assert!((yday - y_cost).abs() < 1e-6, "case={i} yday={yday}");
                assert!(
                    (snap.today.cost_usd - t_cost).abs() < 1e-6,
                    "case={i} today={}",
                    snap.today.cost_usd
                );
            }
        }
        Ok(())
    }

    #[test]
    fn opencode_partially_priced_variants_preserve_catalog_cost_uncached()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let cache_root = tmp.path().join(".cache");
        let both = r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":1000000},"cost":2.5},{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":1000000},"cost":0}]}"#;
        let custom = r#"{"activity":[],"models":[{"model":{"id":"local-custom-7b","providerID":"local"},"tokens":{"input":1000000},"cost":2.5},{"model":{"id":"local-custom-7b","providerID":"local"},"tokens":{"input":1000000},"cost":0}]}"#;
        let merged = r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":2000000},"cost":5.0}]}"#;
        // 1. Equal gpt-5.4 split => 2M/$5; 2. Unpriced custom => $2.5 + unrecognized note; 3. Shifted split => 2M/$5.
        for (i, (r0, r7, exp_cost, expect_unpriced)) in [
            (both, both, 5.0_f64, false),
            (custom, custom, 2.5, true),
            (both, merged, 5.0, false),
        ]
        .into_iter()
        .enumerate()
        {
            let mut responses = std::collections::BTreeMap::new();
            responses.insert("0".to_owned(), r0.to_owned());
            responses.insert("7".to_owned(), r7.to_owned());
            let runner = RecordingRunner {
                calls: std::sync::Mutex::new(Vec::new()),
                responses,
            };
            let snap = probe_spend(&fs, &runner, &clock, 0, 7, Some(&cache_root), true);
            assert_eq!(snap.today.total_tokens, 2_000_000, "case={i}");
            assert!(
                (snap.today.cost_usd - exp_cost).abs() < 1e-6,
                "case={i} today={}",
                snap.today.cost_usd
            );
            assert!(
                (snap.last_7d.cost_usd - exp_cost).abs() < 1e-6,
                "case={i} 7d={}",
                snap.last_7d.cost_usd
            );
            assert_eq!(
                snap.pricing_note.contains("unrecognized models"),
                expect_unpriced,
                "case={i}"
            );
            let cached = probe_spend(
                &fs,
                &NullCommandRunner,
                &clock,
                0,
                7,
                Some(&cache_root),
                false,
            );
            assert_eq!(cached.by_provider.len(), 0, "case={i} must stay uncached");
        }
        Ok(())
    }

    #[test]
    fn grok_loop22_cost_only_reservation_and_coverage_hold()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let cases = [
            // 1. Exact cost-only reservation: cum 0/$2, cum 0/$5, cum 1M in/$5, turns 1M in/$2 & 1M out/$3 => $5 (NOT $8).
            (
                concat!(
                    r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768002,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768003,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768004,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p2","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":1000000,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                    "\n"
                ),
                2_000_000_u64,
                5.0_f64,
            ),
            // 2a. Cost-only completion covering pre-token ticks: cum 0/$3, cum 1M in/$3, turn 0/$3 => 1M/$3 (NOT $6).
            (
                concat!(
                    r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768002,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                    "\n"
                ),
                1_000_000,
                3.0,
            ),
            // 2b. Same with an extra tickless completion 1M in/$0 => still 1M/$3 (NOT $6).
            (
                concat!(
                    r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768002,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768003,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p2","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":0}}}}}}"#,
                    "\n"
                ),
                1_000_000,
                3.0,
            ),
        ];
        for (i, (body, exp_tok, exp_cost)) in cases.into_iter().enumerate() {
            let tmp = TempDir::new()?;
            let g = tmp.path().join(".grok/sessions/w/s");
            fs::create_dir_all(&g)?;
            fs::write(g.join("updates.jsonl"), body)?;
            let snap = probe_spend(
                &RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned()),
                &NullCommandRunner,
                &clock,
                0,
                7,
                None,
                true,
            );
            assert_eq!(snap.period.total_tokens, exp_tok, "case={i}");
            assert!(
                (snap.period.cost_usd - exp_cost).abs() < 1e-6,
                "case={i} got {}",
                snap.period.cost_usd
            );
        }
        Ok(())
    }

    #[test]
    fn opencode_loop22_nonmonotonic_partial_unpriced_warns_uncached()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let cache_root = tmp.path().join(".cache");
        let mut responses = std::collections::BTreeMap::new();
        responses.insert(
            "0".to_owned(),
            r#"{"activity":[],"models":[{"model":{"id":"local-custom-7b","providerID":"local"},"tokens":{"input":2000000},"cost":2.0}]}"#.to_owned(),
        );
        responses.insert(
            "7".to_owned(),
            r#"{"activity":[],"models":[{"model":{"id":"local-custom-7b","providerID":"local"},"tokens":{"input":1000000},"cost":3.0},{"model":{"id":"local-custom-7b","providerID":"local"},"tokens":{"input":2000000},"cost":0}]}"#.to_owned(),
        );
        let runner = RecordingRunner {
            calls: std::sync::Mutex::new(Vec::new()),
            responses,
        };
        let snap = probe_spend(&fs, &runner, &clock, 0, 7, Some(&cache_root), true);
        assert_eq!(snap.today.total_tokens, 2_000_000);
        assert!((snap.today.cost_usd - 2.0).abs() < 1e-6);
        assert_eq!(snap.last_7d.total_tokens, 3_000_000);
        assert!((snap.last_7d.cost_usd - 3.0).abs() < 1e-6);
        assert!(snap.has_unpriced_models);
        assert!(snap.pricing_note.contains("unrecognized models"));
        assert!((snap.by_model[0].cost_usd - 3.0).abs() < 1e-6);
        let cached = probe_spend(
            &fs,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache_root),
            false,
        );
        assert_eq!(cached.by_provider.len(), 0, "must stay uncached");
        Ok(())
    }

    #[test]
    fn grok_loop23_cost_preceding_tokens_and_split_cost_only_hold()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let cases = [
            // 1. Costs preceding tokens: cum (0,0,$2), (1M,0,$5), (1M,1M,$5); turns (1M,0,$2), (0,1M,$3) => 2M/$5 (NOT $6).
            (
                concat!(
                    r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768002,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":1000000,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768003,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768004,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p2","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":1000000,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                    "\n"
                ),
                2_000_000_u64,
                5.0_f64,
            ),
            // 2a. Split cost-only updates with unmatched completion: cum (0,0,$2), (0,0,$5); turn (1M,1M,$5) => 2M/$5 (NOT $10).
            (
                concat!(
                    r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768002,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":1000000,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                    "\n"
                ),
                2_000_000,
                5.0,
            ),
            // 2b. Split cost-only updates with partially matched completion: cum (0,0,$2), (0,0,$5), (1M,0,$5); turn (1M,1M,$5) => 2M/$5 (NOT $10).
            (
                concat!(
                    r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768002,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768003,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":1000000,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                    "\n"
                ),
                2_000_000,
                5.0,
            ),
            // 2c. Cost-only $3 row with later unmatched same-day pending 1M in must NOT be stolen by unmatched (0,1M,$5) => 2M/$8.
            (
                concat!(
                    r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-experimental-unknown":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-experimental-unknown":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768002,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-experimental-unknown":{"inputTokens":0,"outputTokens":1000000,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                    "\n"
                ),
                2_000_000,
                8.0,
            ),
        ];
        for (i, (body, exp_tok, exp_cost)) in cases.into_iter().enumerate() {
            let tmp = TempDir::new()?;
            let g = tmp.path().join(".grok/sessions/w/s");
            fs::create_dir_all(&g)?;
            fs::write(g.join("updates.jsonl"), body)?;
            let snap = probe_spend(
                &RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned()),
                &NullCommandRunner,
                &clock,
                0,
                7,
                None,
                true,
            );
            assert_eq!(snap.period.total_tokens, exp_tok, "case={i}");
            assert!(
                (snap.period.cost_usd - exp_cost).abs() < 1e-6,
                "case={i} got {}",
                snap.period.cost_usd
            );
        }
        Ok(())
    }

    #[test]
    fn claude_project_fallback_ignores_ancestor_projects_dir()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let body = r#"{"timestamp":"2026-12-20T10:00:00Z","message":{"id":"m1","model":"claude-sonnet-4-6","usage":{"input_tokens":1000,"output_tokens":100,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#;
        let root = TempDir::new()?;
        for rel in ["example", "example/projects/matt"] {
            let home = root.path().join(rel);
            let dir = home.join(".claude/projects/-home-matt-pace");
            fs::create_dir_all(&dir)?;
            fs::write(dir.join("s.jsonl"), body)?;
            let snap = probe_spend(
                &RealFileSystem::with_home(home.to_string_lossy().into_owned()),
                &NullCommandRunner,
                &clock,
                0,
                7,
                None,
                true,
            );
            assert_eq!(snap.by_project[0].project.as_str(), "pace", "rel={rel}");
        }
        assert_eq!(
            super::claude_project_from_path("/tmp/projects/u/.claude/projects/projects/s.jsonl"),
            "projects"
        );
        Ok(())
    }

    #[test]
    fn grok_loop24_tickless_preceding_priced_shifted_cost_holds()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let cases = [
            // 1. Pre-token cost shift with tickless completion before priced completion => 2M/$5 (NOT $6).
            (
                concat!(
                    r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768002,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":1000000,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768003,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":0}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768004,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p2","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":1000000,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                    "\n"
                ),
                2_000_000_u64,
                5.0_f64,
            ),
            // 2. Without pre-token cost-only row, isolation keeps settled $3 + priced $5 => 2M/$8.
            (
                concat!(
                    r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":0}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768002,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":1000000,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                    "\n",
                    r#"{"timestamp":1797768003,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p2","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":1000000,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                    "\n"
                ),
                2_000_000,
                8.0,
            ),
        ];
        for (i, (body, exp_tok, exp_cost)) in cases.into_iter().enumerate() {
            let tmp = TempDir::new()?;
            let g = tmp.path().join(".grok/sessions/w/s");
            fs::create_dir_all(&g)?;
            fs::write(g.join("updates.jsonl"), body)?;
            let snap = probe_spend(
                &RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned()),
                &NullCommandRunner,
                &clock,
                0,
                7,
                None,
                true,
            );
            assert_eq!(snap.period.total_tokens, exp_tok, "case={i}");
            assert!(
                (snap.period.cost_usd - exp_cost).abs() < 1e-6,
                "case={i} got {}",
                snap.period.cost_usd
            );
        }
        Ok(())
    }

    #[test]
    fn codex_active_and_archived_duplicate_session_dedupes_across_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let rollout = |tok: u64| {
            format!(
                concat!(
                    r#"{{"type":"session_meta","timestamp":"2026-12-20T10:00:00Z","payload":{{"id":"sess-dup-1","cwd":"/src/pace"}}}}"#,
                    "\n",
                    r#"{{"type":"turn_context","timestamp":"2026-12-20T10:00:01Z","payload":{{"cwd":"/src/pace","model":"gpt-5"}}}}"#,
                    "\n",
                    r#"{{"type":"event_msg","timestamp":"2026-12-20T10:00:02Z","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":{tok},"output_tokens":0}}}}}}}}"#,
                    "\n"
                ),
                tok = tok,
            )
        };
        for (i, (active_tok, archived_tok)) in
            [(1_000_000_u64, 1_000_000_u64), (1_000_000, 500_000)]
                .into_iter()
                .enumerate()
        {
            let tmp = TempDir::new()?;
            let cache_root = tmp.path().join(".cache");
            let active_dir = tmp.path().join(".codex/sessions/2026/12/20");
            let archived_dir = tmp.path().join(".codex/archived_sessions");
            fs::create_dir_all(&active_dir)?;
            fs::create_dir_all(&archived_dir)?;
            let name = "rollout-2026-12-20T10-00-00-sess-dup-1.jsonl";
            fs::write(active_dir.join(name), rollout(active_tok))?;
            fs::write(archived_dir.join(name), rollout(archived_tok))?;
            let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
            for force in [true, false] {
                let snap = probe_spend(
                    &fs_adapter,
                    &NullCommandRunner,
                    &clock,
                    0,
                    7,
                    Some(&cache_root),
                    force,
                );
                assert_eq!(snap.today.total_tokens, 1_000_000, "case={i} force={force}");
                assert!(
                    (snap.today.cost_usd - 1.25).abs() < 1e-6,
                    "case={i} force={force} got {}",
                    snap.today.cost_usd
                );
            }
        }
        Ok(())
    }

    #[test]
    fn claude_equal_rank_duplicate_prefers_cache_read_independent_of_order()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let uncached = r#"{"timestamp":"2026-12-20T10:00:00Z","cwd":"/src/pace","message":{"id":"m-eq","model":"claude-sonnet-4-6","usage":{"input_tokens":1000000,"output_tokens":10,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#;
        let cached = r#"{"timestamp":"2026-12-20T10:00:00Z","cwd":"/src/pace","message":{"id":"m-eq","model":"claude-sonnet-4-6","usage":{"input_tokens":0,"output_tokens":10,"cache_read_input_tokens":1000000,"cache_creation_input_tokens":0}}}"#;
        for (i, body) in [
            format!("{uncached}\n{cached}\n"),
            format!("{cached}\n{uncached}\n"),
        ]
        .into_iter()
        .enumerate()
        {
            let tmp = TempDir::new()?;
            let dir = tmp.path().join(".claude/projects/-src-pace");
            fs::create_dir_all(&dir)?;
            fs::write(dir.join("s.jsonl"), body)?;
            let snap = probe_spend(
                &RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned()),
                &NullCommandRunner,
                &clock,
                0,
                7,
                None,
                true,
            );
            assert_eq!(snap.today.tokens.cache_read, 1_000_000, "order={i}");
            assert!(
                (snap.today.cost_usd - 0.30015).abs() < 1e-5,
                "order={i} got {}",
                snap.today.cost_usd
            );
        }
        Ok(())
    }

    #[test]
    fn grok_loop25_reconciled_cost_only_does_not_enable_shifted_cost_drain()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let body = concat!(
            r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
            "\n",
            r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
            "\n",
            r#"{"timestamp":1797768002,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
            "\n",
            r#"{"timestamp":1797768003,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p2","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":0}}}}}}"#,
            "\n",
            r#"{"timestamp":1797768004,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":1000000,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
            "\n",
            r#"{"timestamp":1797768005,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p3","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":1000000,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
            "\n"
        );
        let tmp = TempDir::new()?;
        let g = tmp.path().join(".grok/sessions/w/s");
        fs::create_dir_all(&g)?;
        fs::write(g.join("updates.jsonl"), body)?;
        let snap = probe_spend(
            &RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        assert_eq!(snap.period.total_tokens, 2_000_000);
        assert!(
            (snap.period.cost_usd - 10.0).abs() < 1e-6,
            "got {}",
            snap.period.cost_usd
        );
        Ok(())
    }

    #[test]
    fn codex_active_archived_one_sided_session_id_dedupes_across_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let with_meta = concat!(
            r#"{"type":"session_meta","timestamp":"2026-12-20T10:00:00Z","payload":{"id":"sess-one-side","cwd":"/src/pace"}}"#,
            "\n",
            r#"{"type":"turn_context","timestamp":"2026-12-20T10:00:01Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T10:00:02Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000000,"output_tokens":0}}}}"#,
            "\n"
        );
        let without_meta = concat!(
            r#"{"type":"turn_context","timestamp":"2026-12-20T10:00:01Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T10:00:02Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000000,"output_tokens":0}}}}"#,
            "\n"
        );
        for (i, (active_body, archived_body)) in
            [(with_meta, without_meta), (without_meta, with_meta)]
                .into_iter()
                .enumerate()
        {
            let tmp = TempDir::new()?;
            let cache_root = tmp.path().join(".cache");
            let active_dir = tmp.path().join(".codex/sessions/2026/12/20");
            let archived_dir = tmp.path().join(".codex/archived_sessions");
            fs::create_dir_all(&active_dir)?;
            fs::create_dir_all(&archived_dir)?;
            let name = "rollout-2026-12-20T10-00-00-sess-one-side.jsonl";
            fs::write(active_dir.join(name), active_body)?;
            fs::write(archived_dir.join(name), archived_body)?;
            let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
            for force in [true, false] {
                let snap = probe_spend(
                    &fs_adapter,
                    &NullCommandRunner,
                    &clock,
                    0,
                    7,
                    Some(&cache_root),
                    force,
                );
                assert_eq!(snap.today.total_tokens, 1_000_000, "case={i} force={force}");
                assert!(
                    (snap.today.cost_usd - 1.25).abs() < 1e-6,
                    "case={i} force={force} got {}",
                    snap.today.cost_usd
                );
            }
        }
        Ok(())
    }

    #[test]
    fn grok_loop26_coincident_cost_only_and_pending_charge_holds()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let cases = [
            // 1. Coincident $2 cost-only p1 and $2 priced pending p3 => 2M/$7 (NOT $5).
            concat!(
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768002,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768003,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p2","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":0}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768004,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":1000000,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768005,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p3","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":1000000,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
                "\n"
            ),
            // 2. Non-exact cost-only p1 ($3) still takes priority over coincident $2 priced p3 => 2M/$7.
            concat!(
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768002,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768003,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p2","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":0}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768004,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":1000000,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768005,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p3","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":1000000,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
                "\n"
            ),
            // 3. Split cost-only p1a ($1) + p1b ($1) matches $2 row ahead of $2 priced p3 => 2M/$7.
            concat!(
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1a","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":10000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768002,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1b","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":10000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768003,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768004,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p2","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":0}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768005,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":1000000,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768006,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p3","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":1000000,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
                "\n"
            ),
        ];
        for (i, body) in cases.into_iter().enumerate() {
            let tmp = TempDir::new()?;
            let g = tmp.path().join(".grok/sessions/w/s");
            fs::create_dir_all(&g)?;
            fs::write(g.join("updates.jsonl"), body)?;
            let snap = probe_spend(
                &RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned()),
                &NullCommandRunner,
                &clock,
                0,
                7,
                None,
                true,
            );
            assert_eq!(snap.period.total_tokens, 2_000_000, "case={i}");
            assert!(
                (snap.period.cost_usd - 7.0).abs() < 1e-6,
                "case={i} got {}",
                snap.period.cost_usd
            );
        }
        Ok(())
    }

    #[test]
    fn codex_fork_with_session_meta_beats_metadata_less_duplicate_across_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let parent = concat!(
            r#"{"type":"session_meta","timestamp":"2026-12-20T09:00:00Z","payload":{"id":"parent-1","cwd":"/src/pace"}}"#,
            "\n",
            r#"{"type":"turn_context","timestamp":"2026-12-20T09:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T09:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000000,"output_tokens":0}}}}"#,
            "\n"
        );
        let fork_with_meta = concat!(
            r#"{"type":"session_meta","timestamp":"2026-12-20T10:00:00Z","payload":{"id":"fork-1","forked_from_id":"parent-1","timestamp":"2026-12-20T10:00:00Z","cwd":"/src/pace"}}"#,
            "\n",
            r#"{"type":"turn_context","timestamp":"2026-12-20T10:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T09:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000000,"output_tokens":0}}}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T10:00:05Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1200000,"output_tokens":0}}}}"#,
            "\n"
        );
        let fork_no_meta = concat!(
            r#"{"type":"turn_context","timestamp":"2026-12-20T10:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T09:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000000,"output_tokens":0}}}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T10:00:05Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1200000,"output_tokens":0}}}}"#,
            "\n"
        );
        for (i, (active_body, archived_body)) in [
            (fork_with_meta, fork_no_meta),
            (fork_no_meta, fork_with_meta),
        ]
        .into_iter()
        .enumerate()
        {
            let tmp = TempDir::new()?;
            let cache_root = tmp.path().join(".cache");
            let active_dir = tmp.path().join(".codex/sessions/2026/12/20");
            let archived_dir = tmp.path().join(".codex/archived_sessions");
            fs::create_dir_all(&active_dir)?;
            fs::create_dir_all(&archived_dir)?;
            fs::write(
                active_dir.join("rollout-2026-12-20T09-00-00-parent.jsonl"),
                parent,
            )?;
            let name = "rollout-2026-12-20T10-00-00-fork-1.jsonl";
            fs::write(active_dir.join(name), active_body)?;
            fs::write(archived_dir.join(name), archived_body)?;
            let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
            for force in [true, false] {
                let snap = probe_spend(
                    &fs_adapter,
                    &NullCommandRunner,
                    &clock,
                    0,
                    7,
                    Some(&cache_root),
                    force,
                );
                assert_eq!(snap.today.total_tokens, 1_200_000, "case={i} force={force}");
                assert!(
                    (snap.today.cost_usd - 1.5).abs() < 1e-6,
                    "case={i} force={force} got {}",
                    snap.today.cost_usd
                );
            }
        }
        Ok(())
    }

    #[test]
    fn codex_same_tree_fork_duplicate_keeps_session_meta_copy()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let fork_with_id = concat!(
            r#"{"type":"session_meta","timestamp":"2026-12-20T10:00:00Z","payload":{"id":"fork-1","forked_from_id":"parent-1","timestamp":"2026-12-20T10:00:00Z","cwd":"/src/pace"}}"#,
            "\n",
            r#"{"type":"turn_context","timestamp":"2026-12-20T10:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T09:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000000,"output_tokens":0}}}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T10:00:05Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1200000,"output_tokens":0}}}}"#,
            "\n"
        );
        let fork_no_id = concat!(
            r#"{"type":"session_meta","timestamp":"2026-12-20T10:00:00Z","payload":{"forked_from_id":"parent-1","timestamp":"2026-12-20T10:00:00Z","cwd":"/src/pace"}}"#,
            "\n",
            r#"{"type":"turn_context","timestamp":"2026-12-20T10:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T09:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000000,"output_tokens":0}}}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T10:00:05Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1200000,"output_tokens":0}}}}"#,
            "\n"
        );
        let fork_no_meta = concat!(
            r#"{"type":"turn_context","timestamp":"2026-12-20T10:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T09:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000000,"output_tokens":0}}}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T10:00:05Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1200000,"output_tokens":0}}}}"#,
            "\n"
        );
        for (i, meta_body) in [fork_with_id, fork_no_id].into_iter().enumerate() {
            let tmp = TempDir::new()?;
            let cache_root = tmp.path().join(".cache");
            let sessions_root = tmp.path().join(".codex/sessions");
            let nested = sessions_root.join("2026/12/20");
            fs::create_dir_all(&nested)?;
            let name = "rollout-2026-12-20T10-00-00-fork.jsonl";
            fs::write(nested.join(name), meta_body)?;
            fs::write(sessions_root.join(name), fork_no_meta)?;
            let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
            for force in [true, false] {
                let snap = probe_spend(
                    &fs_adapter,
                    &NullCommandRunner,
                    &clock,
                    0,
                    7,
                    Some(&cache_root),
                    force,
                );
                assert_eq!(snap.today.total_tokens, 200_000, "case={i} force={force}");
                assert!(
                    (snap.today.cost_usd - 0.25).abs() < 1e-6,
                    "case={i} force={force} got {}",
                    snap.today.cost_usd
                );
            }
        }
        Ok(())
    }

    #[test]
    fn grok_duplicate_prompt_id_merges_cost_only_and_token_bearing_records()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let cost_only = r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#;
        let priced = r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#;
        let tickless = r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":0}}}}}}"#;
        for (i, body) in [
            format!("{cost_only}\n{priced}\n"),
            format!("{priced}\n{cost_only}\n"),
            format!("{cost_only}\n{tickless}\n"),
        ]
        .into_iter()
        .enumerate()
        {
            let tmp = TempDir::new()?;
            let g = tmp.path().join(".grok/sessions/w/s");
            fs::create_dir_all(&g)?;
            fs::write(g.join("updates.jsonl"), body)?;
            let snap = probe_spend(
                &RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned()),
                &NullCommandRunner,
                &clock,
                0,
                7,
                None,
                true,
            );
            assert_eq!(snap.period.total_tokens, 1_000_000, "case={i}");
            assert!(
                (snap.period.cost_usd - 2.0).abs() < 1e-6,
                "case={i} got {}",
                snap.period.cost_usd
            );
        }
        Ok(())
    }

    #[test]
    fn codex_fork_cutoff_beats_incomplete_session_meta_duplicate_across_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let with_fork = concat!(
            r#"{"type":"session_meta","timestamp":"2026-12-20T10:00:00Z","payload":{"id":"fork-meta-1","forked_from_id":"parent-1","timestamp":"2026-12-20T10:00:00Z","cwd":"/src/pace"}}"#,
            "\n",
            r#"{"type":"turn_context","timestamp":"2026-12-20T10:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T09:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000000,"output_tokens":0}}}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T10:00:05Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1200000,"output_tokens":0}}}}"#,
            "\n"
        );
        let incomplete_meta = concat!(
            r#"{"type":"session_meta","timestamp":"2026-12-20T10:00:00Z","payload":{"id":"fork-meta-1","cwd":"/src/pace"}}"#,
            "\n",
            r#"{"type":"turn_context","timestamp":"2026-12-20T10:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T09:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000000,"output_tokens":0}}}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T10:00:05Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1200000,"output_tokens":0}}}}"#,
            "\n"
        );
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let active_dir = tmp.path().join(".codex/sessions/2026/12/20");
        let archived_dir = tmp.path().join(".codex/archived_sessions");
        fs::create_dir_all(&active_dir)?;
        fs::create_dir_all(&archived_dir)?;
        fs::write(active_dir.join("rollout-fork-a.jsonl"), with_fork)?;
        fs::write(archived_dir.join("rollout-fork-b.jsonl"), incomplete_meta)?;
        let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        for force in [true, false] {
            let snap = probe_spend(
                &fs_adapter,
                &NullCommandRunner,
                &clock,
                0,
                7,
                Some(&cache_root),
                force,
            );
            assert_eq!(snap.today.total_tokens, 200_000, "force={force}");
            assert!(
                (snap.today.cost_usd - 0.25).abs() < 1e-6,
                "force={force} got {}",
                snap.today.cost_usd
            );
        }
        Ok(())
    }

    #[test]
    fn grok_split_settlement_rounding_conserves_exact_microusd()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let cases = [
            // 1. Same-day split: (1, 0) + (2, 10000) => $0.000001 (NOT $0.000002).
            concat!(
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":0}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":2,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":10000}}}}}}"#,
                "\n"
            ),
            // 2. Cross-day split: yesterday (1, 0) + today (2, 10000) => $0.000001 (NOT $0.000002).
            concat!(
                r#"{"timestamp":1797681600,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":0}}}}}}"#,
                "\n",
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":2,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":10000}}}}}}"#,
                "\n"
            ),
        ];
        for (i, body) in cases.into_iter().enumerate() {
            let tmp = TempDir::new()?;
            let g = tmp.path().join(".grok/sessions/w/s");
            fs::create_dir_all(&g)?;
            fs::write(g.join("updates.jsonl"), body)?;
            let snap = probe_spend(
                &RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned()),
                &NullCommandRunner,
                &clock,
                0,
                7,
                None,
                true,
            );
            assert_eq!(snap.last_7d.total_tokens, 2, "case={i}");
            assert!(
                (snap.last_7d.cost_usd - 0.000_001).abs() < 1e-9,
                "case={i} got {}",
                snap.last_7d.cost_usd
            );
        }
        Ok(())
    }

    #[test]
    fn grok_shifted_pre_token_cost_reconciles_across_midnight()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let body = concat!(
            r#"{"timestamp":1797681600,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
            "\n",
            r#"{"timestamp":1797681601,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
            "\n",
            r#"{"timestamp":1797681602,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
            "\n",
            r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":1000000,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
            "\n",
            r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p2","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":1000000,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
            "\n"
        );
        let tmp = TempDir::new()?;
        let g = tmp.path().join(".grok/sessions/w/s");
        fs::create_dir_all(&g)?;
        fs::write(g.join("updates.jsonl"), body)?;
        let snap = probe_spend(
            &RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        let yday = snap
            .daily
            .iter()
            .find(|d| d.date == "2026-12-19")
            .map_or(0.0, |d| d.cost_usd);
        assert_eq!(snap.period.total_tokens, 2_000_000);
        assert!((snap.period.cost_usd - 5.0).abs() < 1e-6);
        assert!((yday - 2.0).abs() < 1e-6, "yday={yday}");
        assert!((snap.today.cost_usd - 3.0).abs() < 1e-6);

        // Consecutive same-date cost-only rows ($1 then $2 = $2) before a depleted row reconcile => $5.
        let split_body = concat!(
            r#"{"timestamp":1797681600,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":10000000000}}}}}}"#,
            "\n",
            r#"{"timestamp":1797681601,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
            "\n",
            r#"{"timestamp":1797681602,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
            "\n",
            r#"{"timestamp":1797681603,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
            "\n",
            r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":1000000,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
            "\n",
            r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p2","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":1000000,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000000}}}}}}"#,
            "\n"
        );
        let t_split = TempDir::new()?;
        let g_split = t_split.path().join(".grok/sessions/w/s");
        fs::create_dir_all(&g_split)?;
        fs::write(g_split.join("updates.jsonl"), split_body)?;
        let s_split = probe_spend(
            &RealFileSystem::with_home(t_split.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        let y_split = s_split
            .daily
            .iter()
            .find(|d| d.date == "2026-12-19")
            .map_or(0.0, |d| d.cost_usd);
        assert_eq!(s_split.period.total_tokens, 2_000_000);
        assert!((s_split.period.cost_usd - 5.0).abs() < 1e-6);
        assert!((y_split - 2.0).abs() < 1e-6, "y_split={y_split}");
        assert!((s_split.today.cost_usd - 3.0).abs() < 1e-6);
        Ok(())
    }

    #[test]
    fn grok_shifted_pre_token_cost_preserves_historical_cost_only_isolation()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        // Historical cost-only rows (both cross-date and same-date pairs) stay isolated => $10.
        let cross_date_iso = concat!(
            r#"{"timestamp":1797595200,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
            "\n",
            r#"{"timestamp":1797681600,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
            "\n",
            r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
            "\n",
            r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
            "\n"
        );
        let same_date_iso = concat!(
            r#"{"timestamp":1797681600,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":20000000000}}}}}}"#,
            "\n",
            r#"{"timestamp":1797681601,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
            "\n",
            r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
            "\n",
            r#"{"timestamp":1797768001,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":1000000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000000}}}}}}"#,
            "\n"
        );
        for (i, iso_body) in [cross_date_iso, same_date_iso].into_iter().enumerate() {
            let t_iso = TempDir::new()?;
            let g_iso = t_iso.path().join(".grok/sessions/w/s");
            fs::create_dir_all(&g_iso)?;
            fs::write(g_iso.join("updates.jsonl"), iso_body)?;
            let s_iso = probe_spend(
                &RealFileSystem::with_home(t_iso.path().to_string_lossy().into_owned()),
                &NullCommandRunner,
                &clock,
                0,
                7,
                None,
                true,
            );
            assert_eq!(s_iso.period.total_tokens, 1_000_000, "iso={i}");
            assert!(
                (s_iso.period.cost_usd - 10.0).abs() < 1e-6,
                "iso={i} got {}",
                s_iso.period.cost_usd
            );
        }
        Ok(())
    }

    #[test]
    fn codex_truncated_fork_meta_propagates_cutoff_to_fuller_continuation_across_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let truncated_fork = concat!(
            r#"{"type":"session_meta","timestamp":"2026-12-20T10:00:00Z","payload":{"id":"x","forked_from_id":"parent-1","timestamp":"2026-12-20T10:00:00Z","cwd":"/src/pace"}}"#,
            "\n",
            r#"{"type":"turn_context","timestamp":"2026-12-20T10:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T09:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000000,"output_tokens":0}}}}"#,
            "\n"
        );
        let cont_with_id = concat!(
            r#"{"type":"session_meta","timestamp":"2026-12-20T10:00:00Z","payload":{"id":"x","cwd":"/src/pace"}}"#,
            "\n",
            r#"{"type":"turn_context","timestamp":"2026-12-20T10:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T09:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000000,"output_tokens":0}}}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T11:00:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1200000,"output_tokens":0}}}}"#,
            "\n"
        );
        let cont_no_meta = concat!(
            r#"{"type":"turn_context","timestamp":"2026-12-20T10:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T09:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000000,"output_tokens":0}}}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T11:00:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1200000,"output_tokens":0}}}}"#,
            "\n"
        );
        let cont_with_id_no_baseline = concat!(
            r#"{"type":"session_meta","timestamp":"2026-12-20T10:00:00Z","payload":{"id":"x","cwd":"/src/pace"}}"#,
            "\n",
            r#"{"type":"turn_context","timestamp":"2026-12-20T10:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T11:00:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1200000,"output_tokens":0}}}}"#,
            "\n"
        );
        let cont_no_meta_no_baseline = concat!(
            r#"{"type":"turn_context","timestamp":"2026-12-20T10:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T11:00:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1200000,"output_tokens":0}}}}"#,
            "\n"
        );
        for (i, active_body) in [
            cont_with_id,
            cont_no_meta,
            cont_with_id_no_baseline,
            cont_no_meta_no_baseline,
        ]
        .into_iter()
        .enumerate()
        {
            let tmp = TempDir::new()?;
            let cache_root = tmp.path().join(".cache");
            let active_dir = tmp.path().join(".codex/sessions/2026/12/20");
            let archived_dir = tmp.path().join(".codex/archived_sessions");
            fs::create_dir_all(&active_dir)?;
            fs::create_dir_all(&archived_dir)?;
            let name = "rollout-x.jsonl";
            fs::write(archived_dir.join(name), truncated_fork)?;
            fs::write(active_dir.join(name), active_body)?;
            let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
            for force in [true, false] {
                let snap = probe_spend(
                    &fs_adapter,
                    &NullCommandRunner,
                    &clock,
                    0,
                    7,
                    Some(&cache_root),
                    force,
                );
                assert_eq!(snap.today.total_tokens, 200_000, "case={i} force={force}");
                assert!(
                    (snap.today.cost_usd - 0.25).abs() < 1e-6,
                    "case={i} force={force} got {}",
                    snap.today.cost_usd
                );
            }
        }
        Ok(())
    }

    #[test]
    fn codex_fork_two_pass_converges_when_active_supplies_baseline()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        // Two-pass convergence: fork-meta copy lacks parent counter, active copy carries it.
        let fork_no_parent = concat!(
            r#"{"type":"session_meta","timestamp":"2026-12-20T10:00:00Z","payload":{"id":"x","forked_from_id":"parent-1","timestamp":"2026-12-20T10:00:00Z","cwd":"/src/pace"}}"#,
            "\n",
            r#"{"type":"turn_context","timestamp":"2026-12-20T10:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T11:00:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1200000,"output_tokens":0}}}}"#,
            "\n"
        );
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let active_dir = tmp.path().join(".codex/sessions/2026/12/20");
        let archived_dir = tmp.path().join(".codex/archived_sessions");
        fs::create_dir_all(&active_dir)?;
        fs::create_dir_all(&archived_dir)?;
        let active_with_parent = concat!(
            r#"{"type":"session_meta","timestamp":"2026-12-20T10:00:00Z","payload":{"id":"x","cwd":"/src/pace"}}"#,
            "\n",
            r#"{"type":"turn_context","timestamp":"2026-12-20T10:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T09:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000000,"output_tokens":0}}}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T11:00:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1200000,"output_tokens":0}}}}"#,
            "\n"
        );
        fs::write(archived_dir.join("rollout-fork.jsonl"), fork_no_parent)?;
        fs::write(active_dir.join("rollout-active.jsonl"), active_with_parent)?;
        let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        for force in [true, false, true] {
            let snap = probe_spend(
                &fs_adapter,
                &NullCommandRunner,
                &clock,
                0,
                7,
                Some(&cache_root),
                force,
            );
            assert_eq!(snap.today.total_tokens, 200_000, "two-pass force={force}");
            assert!(
                (snap.today.cost_usd - 0.25).abs() < 1e-6,
                "two-pass force={force} got {}",
                snap.today.cost_usd
            );
        }
        Ok(())
    }

    #[test]
    fn opencode_aggregates_cost_before_rounding_and_preserves_sub_microusd_reported()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        // 1. Two identical keys with cost 0.0000006 sum to 0.0000012 -> $0.000001 (not $0.000002).
        let dup = r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":1},"cost":0.0000006},{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":1},"cost":0.0000006}]}"#;
        let mut r_dup = std::collections::BTreeMap::new();
        r_dup.insert("0".to_owned(), dup.to_owned());
        r_dup.insert("7".to_owned(), dup.to_owned());
        let s_dup = probe_spend(
            &fs,
            &RecordingRunner {
                calls: std::sync::Mutex::new(Vec::new()),
                responses: r_dup,
            },
            &clock,
            0,
            7,
            None,
            true,
        );
        assert_eq!(s_dup.today.total_tokens, 2);
        assert!((s_dup.today.cost_usd - 0.000_001).abs() < 1e-9);

        // 2. Single gpt-5.4 entry with positive cost 0.0000004 stays reported $0 (no catalog fallback).
        let sub = r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":1},"cost":0.0000004}]}"#;
        let mut r_sub = std::collections::BTreeMap::new();
        r_sub.insert("0".to_owned(), sub.to_owned());
        r_sub.insert("7".to_owned(), sub.to_owned());
        let s_sub = probe_spend(
            &fs,
            &RecordingRunner {
                calls: std::sync::Mutex::new(Vec::new()),
                responses: r_sub,
            },
            &clock,
            0,
            7,
            None,
            true,
        );
        assert_eq!(s_sub.today.total_tokens, 1);
        assert!(
            s_sub.today.cost_usd.abs() < 1e-9,
            "got {}",
            s_sub.today.cost_usd
        );
        assert!(!s_sub.has_unpriced_models);

        // 3. Exact decimal half-tie: 0.0000003 + 0.0000042 == 0.0000045 -> 5 µUSD (not 4 µUSD).
        let tie_split = r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":1},"cost":0.0000003},{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":1},"cost":0.0000042}]}"#;
        let tie_single = r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":2},"cost":0.0000045}]}"#;
        for (i, body) in [tie_split, tie_single].into_iter().enumerate() {
            let mut r_tie = std::collections::BTreeMap::new();
            r_tie.insert("0".to_owned(), body.to_owned());
            r_tie.insert("7".to_owned(), body.to_owned());
            let s_tie = probe_spend(
                &fs,
                &RecordingRunner {
                    calls: std::sync::Mutex::new(Vec::new()),
                    responses: r_tie,
                },
                &clock,
                0,
                7,
                None,
                true,
            );
            assert_eq!(s_tie.today.total_tokens, 2, "tie={i}");
            assert!(
                (s_tie.today.cost_usd - 0.000_005).abs() < 1e-9,
                "tie={i} got {}",
                s_tie.today.cost_usd
            );
        }
        Ok(())
    }

    #[test]
    fn opencode_exact_decimal_ties_underflow_and_saturation()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        // Raw decimal JSON half-tie beyond f64 precision, underflow positive cost, and overflow saturation.
        let deep_split = r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":1},"cost":1.2345678901234673},{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":1},"cost":0.7654326098765327}]}"#;
        let deep_single = r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":2},"cost":2.0000005}]}"#;
        for (i, body) in [deep_split, deep_single].into_iter().enumerate() {
            let mut r_deep = std::collections::BTreeMap::new();
            r_deep.insert("0".to_owned(), body.to_owned());
            r_deep.insert("7".to_owned(), body.to_owned());
            let s_deep = probe_spend(
                &fs,
                &RecordingRunner {
                    calls: std::sync::Mutex::new(Vec::new()),
                    responses: r_deep,
                },
                &clock,
                0,
                7,
                None,
                true,
            );
            assert_eq!(s_deep.today.total_tokens, 2, "deep={i}");
            assert!(
                (s_deep.today.cost_usd - 2.000_001).abs() < 1e-9,
                "deep={i} got {}",
                s_deep.today.cost_usd
            );
        }
        let tiny = r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":1},"cost":1e-2000}]}"#;
        let mut r_tiny = std::collections::BTreeMap::new();
        r_tiny.insert("0".to_owned(), tiny.to_owned());
        r_tiny.insert("7".to_owned(), tiny.to_owned());
        let s_tiny = probe_spend(
            &fs,
            &RecordingRunner {
                calls: std::sync::Mutex::new(Vec::new()),
                responses: r_tiny,
            },
            &clock,
            0,
            7,
            None,
            true,
        );
        assert!(s_tiny.today.cost_usd.abs() < 1e-9);
        assert!(!s_tiny.has_unpriced_models);
        let huge = r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":1},"cost":1e50}]}"#;
        let mut r_huge = std::collections::BTreeMap::new();
        r_huge.insert("0".to_owned(), huge.to_owned());
        r_huge.insert("7".to_owned(), huge.to_owned());
        let s_huge = probe_spend(
            &fs,
            &RecordingRunner {
                calls: std::sync::Mutex::new(Vec::new()),
                responses: r_huge,
            },
            &clock,
            0,
            7,
            None,
            true,
        );
        assert!((s_huge.today.cost_usd - 9_000_000_000.0).abs() < 1.0);
        Ok(())
    }

    #[test]
    fn opencode_sparse_decimal_carry_beyond_1024_digits() -> Result<(), Box<dyn std::error::Error>>
    {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        // Deep sparse decimal carry beyond 1024 fractional digits: 0.0000004(9x1024) + 1e-1031 == $0.000001.
        let nines = "9".repeat(1024);
        let deep_carry = format!(
            r#"{{"activity":[],"models":[{{"model":{{"id":"gpt-5.4","providerID":"openai"}},"tokens":{{"input":1}},"cost":0.0000004{nines}}},{{"model":{{"id":"gpt-5.4","providerID":"openai"}},"tokens":{{"input":1}},"cost":1e-1031}}]}}"#
        );
        let mut r_carry = std::collections::BTreeMap::new();
        r_carry.insert("0".to_owned(), deep_carry.clone());
        r_carry.insert("7".to_owned(), deep_carry);
        let s_carry = probe_spend(
            &fs,
            &RecordingRunner {
                calls: std::sync::Mutex::new(Vec::new()),
                responses: r_carry,
            },
            &clock,
            0,
            7,
            None,
            true,
        );
        assert!(
            (s_carry.today.cost_usd - 0.000_001).abs() < 1e-9,
            "got {}",
            s_carry.today.cost_usd
        );
        let ultra_tiny = r#"{"activity":[],"models":[{"model":{"id":"gpt-5.4","providerID":"openai"},"tokens":{"input":1},"cost":1e-1000000000}]}"#;
        let mut r_ultra = std::collections::BTreeMap::new();
        r_ultra.insert("0".to_owned(), ultra_tiny.to_owned());
        r_ultra.insert("7".to_owned(), ultra_tiny.to_owned());
        let s_ultra = probe_spend(
            &fs,
            &RecordingRunner {
                calls: std::sync::Mutex::new(Vec::new()),
                responses: r_ultra,
            },
            &clock,
            0,
            7,
            None,
            true,
        );
        assert!(s_ultra.today.cost_usd.abs() < 1e-9);
        assert!(!s_ultra.has_unpriced_models);
        Ok(())
    }

    #[test]
    fn codex_old_archived_fork_sibling_keeps_last_7d_consistent_across_windows()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let active_dir = tmp.path().join(".codex/sessions/2026/12/20");
        let archived_dir = tmp.path().join(".codex/archived_sessions");
        fs::create_dir_all(&active_dir)?;
        fs::create_dir_all(&archived_dir)?;
        let old_path = archived_dir.join("rollout-old-fork.jsonl");
        let old_body = concat!(
            r#"{"type":"session_meta","timestamp":"2026-12-10T10:00:00Z","payload":{"id":"x","forked_from_id":"parent-1","timestamp":"2026-12-10T10:00:00Z","cwd":"/src/pace"}}"#,
            "\n",
            r#"{"type":"turn_context","timestamp":"2026-12-10T10:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-10T09:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000000,"output_tokens":0}}}}"#,
            "\n"
        );
        fs::write(&old_path, old_body)?;
        let old_time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(now - 10 * 86_400);
        fs::OpenOptions::new()
            .write(true)
            .open(&old_path)?
            .set_modified(old_time)?;
        let cont_body = concat!(
            r#"{"type":"session_meta","timestamp":"2026-12-20T11:00:00Z","payload":{"id":"x","cwd":"/src/pace"}}"#,
            "\n",
            r#"{"type":"turn_context","timestamp":"2026-12-20T11:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T11:00:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1200000,"output_tokens":0}}}}"#,
            "\n"
        );
        fs::write(active_dir.join("rollout-cont.jsonl"), cont_body)?;
        let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        for (window, force) in [
            (30, true),
            (7, false),
            (1, false),
            (30, false),
            (7, true),
            (1, true),
        ] {
            let snap = probe_spend(
                &fs_adapter,
                &NullCommandRunner,
                &clock,
                0,
                window,
                Some(&cache_root),
                force,
            );
            assert_eq!(
                snap.last_7d.total_tokens, 200_000,
                "window={window} force={force}"
            );
            assert!(
                (snap.last_7d.cost_usd - 0.25).abs() < 1e-6,
                "window={window} force={force} got {}",
                snap.last_7d.cost_usd
            );
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn spend_refuses_symlinked_cache_dir_for_ledger_reads_and_writes()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64;
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&outside)?;
        let sentinel = outside.join(super::LEDGER_CACHE_FILE);
        fs::write(&sentinel, "sentinel")?;
        let cache_root = tmp.path().join(".cache");
        fs::create_dir_all(&cache_root)?;
        std::os::unix::fs::symlink(&outside, cache_root.join("pace"))?;
        let gdir = tmp.path().join(".grok/sessions/ws/s1");
        fs::create_dir_all(&gdir)?;
        fs::write(
            gdir.join("updates.jsonl"),
            r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{"modelUsage":{"grok-4":{"inputTokens":100,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":0}}}}}}"#,
        )?;
        let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        for force in [false, true] {
            let snap = probe_spend(
                &fs_adapter,
                &NullCommandRunner,
                &clock,
                0,
                7,
                Some(&cache_root),
                force,
            );
            assert_eq!(snap.period.total_tokens, 100);
            assert_eq!(fs::read_to_string(&sentinel)?, "sentinel");
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn spend_refuses_symlinked_cache_root_with_trailing_slash()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let real_cache = tmp.path().join("real-cache");
        let pace_dir = real_cache.join("pace");
        fs::create_dir_all(&pace_dir)?;
        let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let oc_key_json = serde_json::to_string(&super::opencode_cache_key(&fs_adapter, 7))?;
        let seeded = format!(
            r#"{{"version":{},"zone_key":"UTC","claude_files":{{}},"files":{{}},"opencode_caches":{{{oc_key_json}:{{"captured_at_unix_secs":{now},"entries":[{{"date":"2026-12-20","provider":"open_code_go","model":"gpt-5.4","project":"(unattributed)","tokens":{{"input":2,"output":0,"cache_read":0,"cache_write":0,"reasoning":0}},"cache_write_1h_tokens":0,"reported_cost_microusd":2000001}}]}}}}}}"#,
            super::LEDGER_CACHE_VERSION
        );
        let ledger_path = pace_dir.join(super::LEDGER_CACHE_FILE);
        fs::write(&ledger_path, &seeded)?;
        let link_root = tmp.path().join("link-cache");
        std::os::unix::fs::symlink(&real_cache, &link_root)?;
        let trailing_root = std::path::PathBuf::from(format!("{}/", link_root.display()));
        for force in [false, true] {
            let snap = probe_spend(
                &fs_adapter,
                &NullCommandRunner,
                &clock,
                0,
                7,
                Some(&trailing_root),
                force,
            );
            assert!(snap.today.cost_usd.abs() < 1e-9, "force={force}");
            assert_eq!(fs::read_to_string(&ledger_path)?, seeded, "force={force}");
        }
        Ok(())
    }

    #[test]
    fn codex_transitive_siblings_keep_last_7d_consistent_across_windows()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let active_dir = tmp.path().join(".codex/sessions/2026/12/20");
        let archived_dir = tmp.path().join(".codex/archived_sessions");
        fs::create_dir_all(&active_dir)?;
        fs::create_dir_all(&archived_dir)?;
        let old_time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(now - 10 * 86_400);
        let old_fork = archived_dir.join("rollout-old.jsonl");
        let old_no_meta = active_dir.join("rollout-old.jsonl");
        fs::write(
            &old_fork,
            concat!(
                r#"{"type":"session_meta","timestamp":"2026-12-10T10:00:00Z","payload":{"id":"x","forked_from_id":"parent-1","timestamp":"2026-12-10T10:00:00Z","cwd":"/src/pace"}}"#,
                "\n",
                r#"{"type":"turn_context","timestamp":"2026-12-10T10:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
                "\n",
            ),
        )?;
        fs::write(
            &old_no_meta,
            concat!(
                r#"{"type":"turn_context","timestamp":"2026-12-10T09:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-12-10T09:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000000,"output_tokens":0}}}}"#,
                "\n",
            ),
        )?;
        for p in [&old_fork, &old_no_meta] {
            fs::OpenOptions::new()
                .write(true)
                .open(p)?
                .set_modified(old_time)?;
        }
        fs::write(
            active_dir.join("rollout-new.jsonl"),
            concat!(
                r#"{"type":"session_meta","timestamp":"2026-12-20T11:00:00Z","payload":{"id":"x","cwd":"/src/pace"}}"#,
                "\n",
                r#"{"type":"turn_context","timestamp":"2026-12-20T11:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-12-20T11:00:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1200000,"output_tokens":0}}}}"#,
                "\n",
            ),
        )?;
        let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        for (window, force) in [(1, true), (7, false), (30, false), (1, false), (7, true)] {
            let snap = probe_spend(
                &fs_adapter,
                &NullCommandRunner,
                &clock,
                0,
                window,
                Some(&cache_root),
                force,
            );
            assert_eq!(
                snap.last_7d.total_tokens, 200_000,
                "window={window} force={force}"
            );
            assert!((snap.last_7d.cost_usd - 0.25).abs() < 1e-6);
        }
        Ok(())
    }

    #[test]
    fn codex_non_fork_multi_file_continuation_attributes_only_increment_to_today()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let old_dir = tmp.path().join(".codex/sessions/2026/12/10");
        let new_dir = tmp.path().join(".codex/sessions/2026/12/20");
        fs::create_dir_all(&old_dir)?;
        fs::create_dir_all(&new_dir)?;
        let old_path = old_dir.join("rollout-part1.jsonl");
        fs::write(
            &old_path,
            concat!(
                r#"{"type":"session_meta","timestamp":"2026-12-10T09:00:00Z","payload":{"id":"x","cwd":"/src/pace"}}"#,
                "\n",
                r#"{"type":"turn_context","timestamp":"2026-12-10T09:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-12-10T09:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000000,"output_tokens":0}}}}"#,
                "\n",
            ),
        )?;
        let old_time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(now - 10 * 86_400);
        fs::OpenOptions::new()
            .write(true)
            .open(&old_path)?
            .set_modified(old_time)?;
        fs::write(
            new_dir.join("rollout-part2.jsonl"),
            concat!(
                r#"{"type":"session_meta","timestamp":"2026-12-20T11:00:00Z","payload":{"id":"x","cwd":"/src/pace"}}"#,
                "\n",
                r#"{"type":"turn_context","timestamp":"2026-12-20T11:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-12-20T11:00:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1200000,"output_tokens":0}}}}"#,
                "\n",
            ),
        )?;
        let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        for (window, force) in [(1, true), (7, false), (30, false), (30, true)] {
            let snap = probe_spend(
                &fs_adapter,
                &NullCommandRunner,
                &clock,
                0,
                window,
                Some(&cache_root),
                force,
            );
            assert_eq!(
                snap.today.total_tokens, 200_000,
                "window={window} force={force}"
            );
            assert!((snap.today.cost_usd - 0.25).abs() < 1e-6);
            assert_eq!(snap.last_7d.total_tokens, 200_000);
            if window == 30 {
                assert_eq!(snap.period.total_tokens, 1_200_000);
                assert!((snap.period.cost_usd - 1.5).abs() < 1e-6);
            }
        }
        Ok(())
    }

    #[test]
    fn codex_multi_session_meta_sibling_matches_last_id_across_windows()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let old_dir = tmp.path().join(".codex/sessions/2026/12/10");
        let new_dir = tmp.path().join(".codex/sessions/2026/12/20");
        fs::create_dir_all(&old_dir)?;
        fs::create_dir_all(&new_dir)?;
        let old_path = old_dir.join("rollout-multi-meta.jsonl");
        fs::write(
            &old_path,
            concat!(
                r#"{"type":"session_meta","timestamp":"2026-12-10T09:00:00Z","payload":{"id":"parent","cwd":"/src/pace"}}"#,
                "\n",
                r#"{"type":"session_meta","timestamp":"2026-12-10T09:00:01Z","payload":{"id":"x","cwd":"/src/pace"}}"#,
                "\n",
                r#"{"type":"turn_context","timestamp":"2026-12-10T09:00:01Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-12-10T09:00:02Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000000,"output_tokens":0}}}}"#,
                "\n",
            ),
        )?;
        let old_time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(now - 10 * 86_400);
        fs::OpenOptions::new()
            .write(true)
            .open(&old_path)?
            .set_modified(old_time)?;
        fs::write(
            new_dir.join("rollout-renamed.jsonl"),
            concat!(
                r#"{"type":"session_meta","timestamp":"2026-12-20T11:00:00Z","payload":{"id":"x","cwd":"/src/pace"}}"#,
                "\n",
                r#"{"type":"turn_context","timestamp":"2026-12-20T11:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-12-20T11:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1200000,"output_tokens":0}}}}"#,
                "\n",
            ),
        )?;
        let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        for (window, force) in [(1, true), (7, true), (30, true), (1, false), (1, true)] {
            let snap = probe_spend(
                &fs_adapter,
                &NullCommandRunner,
                &clock,
                0,
                window,
                Some(&cache_root),
                force,
            );
            assert_eq!(
                snap.today.total_tokens, 200_000,
                "window={window} force={force}"
            );
            assert!((snap.today.cost_usd - 0.25).abs() < 1e-6);
            assert_eq!(snap.last_7d.total_tokens, 200_000);
        }
        Ok(())
    }

    #[test]
    fn codex_timeline_merge_does_not_apply_future_model_retroactively()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let old_dir = tmp.path().join(".codex/sessions/2026/12/10");
        let new_dir = tmp.path().join(".codex/sessions/2026/12/20");
        fs::create_dir_all(&old_dir)?;
        fs::create_dir_all(&new_dir)?;
        let old_path = old_dir.join("rollout-a.jsonl");
        fs::write(
            &old_path,
            concat!(
                r#"{"type":"session_meta","timestamp":"2026-12-10T09:00:00Z","payload":{"id":"x","cwd":"/src/pace"}}"#,
                "\n",
                r#"{"type":"turn_context","timestamp":"2026-12-10T09:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-12-10T09:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000000,"output_tokens":0}}}}"#,
                "\n",
            ),
        )?;
        let old_time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(now - 10 * 86_400);
        fs::OpenOptions::new()
            .write(true)
            .open(&old_path)?
            .set_modified(old_time)?;
        fs::write(
            new_dir.join("rollout-b.jsonl"),
            concat!(
                r#"{"type":"session_meta","timestamp":"2026-12-20T11:00:00Z","payload":{"id":"x","cwd":"/src/pace"}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-12-20T11:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":2000000,"output_tokens":0}}}}"#,
                "\n",
                r#"{"type":"turn_context","timestamp":"2026-12-20T11:00:02Z","payload":{"cwd":"/src/pace","model":"gpt-5-pro"}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-12-20T11:00:03Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":3000000,"output_tokens":0}}}}"#,
                "\n",
            ),
        )?;
        let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        for (window, force) in [(1, true), (7, false), (30, false), (30, true)] {
            let snap = probe_spend(
                &fs_adapter,
                &NullCommandRunner,
                &clock,
                0,
                window,
                Some(&cache_root),
                force,
            );
            assert_eq!(
                snap.today.total_tokens, 2_000_000,
                "window={window} force={force}"
            );
            assert!(
                (snap.today.cost_usd - 16.25).abs() < 1e-6,
                "today={} window={window} force={force}",
                snap.today.cost_usd
            );
            if window == 30 {
                assert_eq!(snap.period.total_tokens, 3_000_000);
                assert!(
                    (snap.period.cost_usd - 17.5).abs() < 1e-6,
                    "last_30d={} force={force}",
                    snap.period.cost_usd
                );
            }
        }
        Ok(())
    }

    #[test]
    fn opencode_catalog_pricing_is_partition_invariant_across_providers()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let single_json = r#"{"models":[{"model":{"id":"gpt-4.1-mini","providerID":"openai"},"tokens":{"input":2,"output":0,"reasoning":0,"cache":{"read":0,"write":0}}}],"activity":[{"date":"2026-12-20","steps":1}]}"#;
        let split_json = r#"{"models":[{"model":{"id":"gpt-4.1-mini","providerID":"openai"},"tokens":{"input":1,"output":0,"reasoning":0,"cache":{"read":0,"write":0}}},{"model":{"id":"gpt-4.1-mini","providerID":"azure"},"tokens":{"input":1,"output":0,"reasoning":0,"cache":{"read":0,"write":0}}}],"activity":[{"date":"2026-12-20","steps":1}]}"#;
        let single = FakeOpenCodeRunner {
            period: single_json.to_owned(),
            week: Some(single_json.to_owned()),
            today: Some(single_json.to_owned()),
        };
        let split = FakeOpenCodeRunner {
            period: split_json.to_owned(),
            week: Some(split_json.to_owned()),
            today: Some(split_json.to_owned()),
        };
        let snap_single = probe_spend(&fs_adapter, &single, &clock, 0, 7, None, true);
        let snap_split = probe_spend(&fs_adapter, &split, &clock, 0, 7, None, true);
        assert_eq!(snap_single.today.total_tokens, 2);
        assert_eq!(snap_split.today.total_tokens, 2);
        assert!(
            (snap_single.today.cost_usd - 0.000_001).abs() < 1e-9,
            "single={}",
            snap_single.today.cost_usd
        );
        assert!(
            (snap_split.today.cost_usd - 0.000_001).abs() < 1e-9,
            "split={}",
            snap_split.today.cost_usd
        );
        Ok(())
    }

    #[test]
    fn opencode_cache_isolates_distinct_profiles_sharing_cache_dir()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let shared_cache = tmp.path().join("shared-cache");
        let profile_a = tmp.path().join("profile-a");
        let profile_b = tmp.path().join("profile-b");
        fs::create_dir_all(&profile_a)?;
        fs::create_dir_all(&profile_b)?;
        let fs_a = RealFileSystem::with_home(profile_a.to_string_lossy().into_owned());
        let fs_b = RealFileSystem::with_home(profile_b.to_string_lossy().into_owned());
        let json_a = r#"{"models":[{"model":{"id":"gpt-5","providerID":"openai"},"tokens":{"input":1000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}}}],"activity":[{"date":"2026-12-20","steps":1}]}"#;
        let json_b = r#"{"models":[{"model":{"id":"gpt-5","providerID":"openai"},"tokens":{"input":2000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}}}],"activity":[{"date":"2026-12-20","steps":1}]}"#;
        let runner_a = FakeOpenCodeRunner {
            period: json_a.to_owned(),
            week: Some(json_a.to_owned()),
            today: Some(json_a.to_owned()),
        };
        let runner_b = FakeOpenCodeRunner {
            period: json_b.to_owned(),
            week: Some(json_b.to_owned()),
            today: Some(json_b.to_owned()),
        };
        let snap_a = probe_spend(&fs_a, &runner_a, &clock, 0, 7, Some(&shared_cache), true);
        let snap_b = probe_spend(&fs_b, &runner_b, &clock, 0, 7, Some(&shared_cache), false);
        let snap_a_cached = probe_spend(
            &fs_a,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&shared_cache),
            false,
        );
        assert_eq!(snap_a.today.total_tokens, 1_000_000);
        assert_eq!(snap_b.today.total_tokens, 2_000_000);
        assert_eq!(snap_a_cached.today.total_tokens, 1_000_000);
        Ok(())
    }

    #[test]
    fn codex_single_file_fork_cutoff_matches_duplicated_child()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let parent_body = concat!(
            r#"{"type":"session_meta","timestamp":"2026-12-20T10:00:00Z","payload":{"id":"parent","cwd":"/src/pace"}}"#,
            "\n",
            r#"{"type":"turn_context","timestamp":"2026-12-20T10:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T10:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"output_tokens":0}}}}"#,
            "\n",
        );
        let child_body = concat!(
            r#"{"type":"turn_context","timestamp":"2026-12-20T10:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T10:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"output_tokens":0}}}}"#,
            "\n",
            r#"{"type":"session_meta","timestamp":"2026-12-20T10:00:02Z","payload":{"id":"child","forked_from_id":"parent","timestamp":"2026-12-20T10:00:01Z","cwd":"/src/pace"}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T10:00:03Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":150,"output_tokens":0}}}}"#,
            "\n",
        );
        for dup in [false, true] {
            let tmp = TempDir::new()?;
            let dir = tmp.path().join(".codex/sessions/2026/12/20");
            fs::create_dir_all(&dir)?;
            fs::write(dir.join("rollout-parent.jsonl"), parent_body)?;
            fs::write(dir.join("rollout-child.jsonl"), child_body)?;
            if dup {
                fs::write(dir.join("rollout-child-copy.jsonl"), child_body)?;
            }
            let snap = probe_spend(
                &RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned()),
                &NullCommandRunner,
                &clock,
                0,
                7,
                None,
                true,
            );
            assert_eq!(snap.today.total_tokens, 150, "dup={dup}");
        }
        Ok(())
    }

    #[test]
    fn codex_equal_timestamp_context_does_not_apply_retroactively()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let body = concat!(
            r#"{"type":"session_meta","timestamp":"2026-12-20T10:00:00Z","payload":{"id":"eq-1","cwd":"/src/first"}}"#,
            "\n",
            r#"{"type":"turn_context","timestamp":"2026-12-20T10:00:01Z","payload":{"cwd":"/src/first","model":"gpt-5"}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T10:00:02Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000000,"output_tokens":0}}}}"#,
            "\n",
            r#"{"type":"turn_context","timestamp":"2026-12-20T10:00:02Z","payload":{"cwd":"/src/second","model":"gpt-5-pro"}}"#,
            "\n",
        );
        let body_follow = format!(
            "{body}{}\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T10:00:02Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":2000000,"output_tokens":0}}}}"#
        );
        for (with_follow, expected_cost) in [(false, 1.25_f64), (true, 16.25_f64)] {
            for dup in [false, true] {
                let tmp = TempDir::new()?;
                let dir = tmp.path().join(".codex/sessions/2026/12/20");
                fs::create_dir_all(&dir)?;
                let content = if with_follow { &body_follow } else { body };
                fs::write(dir.join("rollout-a.jsonl"), content)?;
                if dup {
                    fs::write(dir.join("rollout-b.jsonl"), content)?;
                }
                let snap = probe_spend(
                    &RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned()),
                    &NullCommandRunner,
                    &clock,
                    0,
                    7,
                    None,
                    true,
                );
                assert!(
                    (snap.today.cost_usd - expected_cost).abs() < 1e-6,
                    "follow={with_follow} dup={dup} got {}",
                    snap.today.cost_usd
                );
                let first = snap
                    .by_project
                    .iter()
                    .find(|p| p.project.as_str() == "first")
                    .ok_or("missing project first")?;
                assert_eq!(first.total_tokens, 1_000_000);
                if with_follow {
                    let second = snap
                        .by_project
                        .iter()
                        .find(|p| p.project.as_str() == "second")
                        .ok_or("missing project second")?;
                    assert_eq!(second.total_tokens, 1_000_000);
                }
            }
        }
        Ok(())
    }

    #[test]
    fn codex_untimestamped_context_preserved_across_merged_replay()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let body = concat!(
            r#"{"type":"session_meta","timestamp":"2026-12-20T10:00:00Z","payload":{"id":"nt-1"}}"#,
            "\n",
            r#"{"type":"turn_context","payload":{"cwd":"/src/first","model":"gpt-5"}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T10:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000000,"output_tokens":0}}}}"#,
            "\n",
        );
        for dup in [false, true] {
            let tmp = TempDir::new()?;
            let dir = tmp.path().join(".codex/sessions/2026/12/20");
            fs::create_dir_all(&dir)?;
            fs::write(dir.join("rollout-a.jsonl"), body)?;
            if dup {
                fs::write(dir.join("rollout-b.jsonl"), body)?;
            }
            let snap = probe_spend(
                &RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned()),
                &NullCommandRunner,
                &clock,
                0,
                7,
                None,
                true,
            );
            assert_eq!(snap.today.total_tokens, 1_000_000, "dup={dup}");
            assert!((snap.today.cost_usd - 1.25).abs() < 1e-6, "dup={dup}");
            assert_eq!(snap.by_model[0].model.as_str(), "gpt-5", "dup={dup}");
            assert_eq!(snap.by_project[0].project.as_str(), "first", "dup={dup}");
        }
        Ok(())
    }

    #[test]
    fn opencode_reported_cost_is_partition_invariant_and_sparse_sub_safe()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let nines: String = std::iter::repeat_n('9', 1024).collect();
        let carry_b = format!("0.0000000{nines}");
        let cases = [
            // Single provider vs split providers (0.4 µUSD + 0.4 µUSD = 0.8 µUSD -> $0.000001).
            (
                r#"{"models":[{"model":{"id":"gpt-4.1-mini","providerID":"openai"},"tokens":{"input":2,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0.0000008}],"activity":[{"date":"2026-12-20","steps":1}]}"#.to_owned(),
                0.000_001_f64,
            ),
            (
                r#"{"models":[{"model":{"id":"gpt-4.1-mini","providerID":"openai"},"tokens":{"input":1,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0.0000004},{"model":{"id":"gpt-4.1-mini","providerID":"azure"},"tokens":{"input":1,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0.0000004}],"activity":[{"date":"2026-12-20","steps":1}]}"#.to_owned(),
                0.000_001_f64,
            ),
            // Distinct models (0.4 µUSD + 0.4 µUSD -> $0.000001).
            (
                r#"{"models":[{"model":{"id":"gpt-4.1-mini","providerID":"openai"},"tokens":{"input":1,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0.0000004},{"model":{"id":"gpt-5","providerID":"openai"},"tokens":{"input":1,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0.0000004}],"activity":[{"date":"2026-12-20","steps":1}]}"#.to_owned(),
                0.000_001_f64,
            ),
            // Cross-provider sparse carry beyond 1024 digits (0.4 µUSD + (0.1 µUSD - 1e-1031) + 1e-1031 == 0.5 µUSD).
            (
                format!(
                    r#"{{"models":[{{"model":{{"id":"gpt-4.1-mini","providerID":"openai"}},"tokens":{{"input":1,"output":0,"reasoning":0,"cache":{{"read":0,"write":0}}}},"cost":0.0000004}},{{"model":{{"id":"gpt-4.1-mini","providerID":"azure"}},"tokens":{{"input":1,"output":0,"reasoning":0,"cache":{{"read":0,"write":0}}}},"cost":{carry_b}}},{{"model":{{"id":"gpt-4.1-mini","providerID":"anthropic"}},"tokens":{{"input":1,"output":0,"reasoning":0,"cache":{{"read":0,"write":0}}}},"cost":1e-1031}}],"activity":[{{"date":"2026-12-20","steps":1}}]}}"#
                ),
                0.000_001_f64,
            ),
        ];
        for (idx, (json, expected)) in cases.into_iter().enumerate() {
            let runner = FakeOpenCodeRunner {
                period: json.clone(),
                week: Some(json.clone()),
                today: Some(json),
            };
            let snap = probe_spend(&fs_adapter, &runner, &clock, 0, 7, None, true);
            assert!(
                (snap.today.cost_usd - expected).abs() < 1e-12,
                "case={idx} got {}",
                snap.today.cost_usd
            );
        }
        // Extreme sparse subtraction (week = 1.0, today = 1e-1000000000) must not OOM and sums to $1.00.
        let extreme_today = r#"{"models":[{"model":{"id":"gpt-4.1-mini","providerID":"openai"},"tokens":{"input":1,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":1e-1000000000}],"activity":[{"date":"2026-12-20","steps":1}]}"#;
        let extreme_week = r#"{"models":[{"model":{"id":"gpt-4.1-mini","providerID":"openai"},"tokens":{"input":2,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":1.0}],"activity":[{"date":"2026-12-19","steps":1},{"date":"2026-12-20","steps":1}]}"#;
        let extreme_runner = FakeOpenCodeRunner {
            period: extreme_week.to_owned(),
            week: Some(extreme_week.to_owned()),
            today: Some(extreme_today.to_owned()),
        };
        let extreme_snap = probe_spend(&fs_adapter, &extreme_runner, &clock, 0, 7, None, true);
        assert!(
            (extreme_snap.last_7d.cost_usd - 1.0).abs() < 1e-9,
            "extreme={}",
            extreme_snap.last_7d.cost_usd
        );
        // Two Grok sessions each with 4_000 ticks (0.4 µUSD) must sum to $0.000001.
        let grok_tmp = TempDir::new()?;
        for s in ["s1", "s2"] {
            let g = grok_tmp.path().join(format!(".grok/sessions/w/{s}"));
            fs::create_dir_all(&g)?;
            fs::write(
                g.join("updates.jsonl"),
                r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":4000}}}}}}"#,
            )?;
        }
        let grok_snap = probe_spend(
            &RealFileSystem::with_home(grok_tmp.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        assert!(
            (grok_snap.today.cost_usd - 0.000_001).abs() < 1e-12,
            "grok={}",
            grok_snap.today.cost_usd
        );
        Ok(())
    }

    #[test]
    fn codex_out_of_order_equal_timestamp_context_does_not_apply_retroactively()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let out_of_order = concat!(
            r#"{"type":"session_meta","timestamp":"2026-12-20T10:00:00Z","payload":{"id":"ooo-1","cwd":"/src/first"}}"#,
            "\n",
            r#"{"type":"turn_context","timestamp":"2026-12-20T10:00:00Z","payload":{"cwd":"/src/first","model":"gpt-5"}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T10:00:02Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000000,"output_tokens":0}}}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T10:00:03Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":2000000,"output_tokens":0}}}}"#,
            "\n",
            r#"{"type":"turn_context","timestamp":"2026-12-20T10:00:02Z","payload":{"cwd":"/src/second","model":"gpt-5-pro"}}"#,
            "\n",
        );
        for dup in [false, true] {
            let tmp = TempDir::new()?;
            let dir = tmp.path().join(".codex/sessions/2026/12/20");
            fs::create_dir_all(&dir)?;
            fs::write(dir.join("rollout-a.jsonl"), out_of_order)?;
            if dup {
                fs::write(dir.join("rollout-b.jsonl"), out_of_order)?;
            }
            let snap = probe_spend(
                &RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned()),
                &NullCommandRunner,
                &clock,
                0,
                7,
                None,
                true,
            );
            assert!(
                (snap.today.cost_usd - 16.25).abs() < 1e-6,
                "dup={dup} got {}",
                snap.today.cost_usd
            );
        }
        Ok(())
    }

    #[test]
    fn codex_untimestamped_context_splits_cleanly_and_yields_to_newer_sibling()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        // (a) Split files: File A holds untimestamped context, File B holds timestamped tokens.
        let tmp_split = TempDir::new()?;
        let dir_split = tmp_split.path().join(".codex/sessions/2026/12/20");
        fs::create_dir_all(&dir_split)?;
        fs::write(
            dir_split.join("rollout-a.jsonl"),
            concat!(
                r#"{"type":"session_meta","timestamp":"2026-12-20T10:00:00Z","payload":{"id":"nt-split"}}"#,
                "\n",
                r#"{"type":"turn_context","payload":{"cwd":"/src/first","model":"gpt-5"}}"#,
                "\n",
            ),
        )?;
        fs::write(
            dir_split.join("rollout-b.jsonl"),
            concat!(
                r#"{"type":"session_meta","timestamp":"2026-12-20T10:00:00Z","payload":{"id":"nt-split"}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-12-20T10:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000000,"output_tokens":0}}}}"#,
                "\n",
            ),
        )?;
        let snap_split = probe_spend(
            &RealFileSystem::with_home(tmp_split.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        assert_eq!(snap_split.today.total_tokens, 1_000_000);
        assert!((snap_split.today.cost_usd - 1.25).abs() < 1e-6);
        assert_eq!(snap_split.by_model[0].model.as_str(), "gpt-5");
        assert_eq!(snap_split.by_project[0].project.as_str(), "first");

        // (b) Stale untimestamped context yields to newer timestamped sibling context ($16.25, not $2.50).
        let tmp_stale = TempDir::new()?;
        let dir_stale = tmp_stale.path().join(".codex/sessions/2026/12/20");
        fs::create_dir_all(&dir_stale)?;
        fs::write(
            dir_stale.join("rollout-a.jsonl"),
            concat!(
                r#"{"type":"session_meta","timestamp":"2026-12-20T10:00:00Z","payload":{"id":"nt-stale"}}"#,
                "\n",
                r#"{"type":"turn_context","payload":{"cwd":"/src/first","model":"gpt-5"}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-12-20T10:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000000,"output_tokens":0}}}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-12-20T10:00:05Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":2000000,"output_tokens":0}}}}"#,
                "\n",
            ),
        )?;
        fs::write(
            dir_stale.join("rollout-b.jsonl"),
            concat!(
                r#"{"type":"session_meta","timestamp":"2026-12-20T10:00:00Z","payload":{"id":"nt-stale"}}"#,
                "\n",
                r#"{"type":"turn_context","timestamp":"2026-12-20T10:00:03Z","payload":{"cwd":"/src/second","model":"gpt-5-pro"}}"#,
                "\n",
            ),
        )?;
        let snap_stale = probe_spend(
            &RealFileSystem::with_home(tmp_stale.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        assert!(
            (snap_stale.today.cost_usd - 16.25).abs() < 1e-6,
            "got {}",
            snap_stale.today.cost_usd
        );
        Ok(())
    }

    #[test]
    fn opencode_sub_picodollar_cost_is_partition_invariant_across_models_and_days()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let single = r#"{"models":[{"model":{"id":"gpt-4.1-mini","providerID":"openai"},"tokens":{"input":2,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0.0000005}],"activity":[{"date":"2026-12-20","steps":1}]}"#;
        let split_models = r#"{"models":[{"model":{"id":"gpt-4.1-mini","providerID":"openai"},"tokens":{"input":1,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0.0000002500005},{"model":{"id":"gpt-5","providerID":"openai"},"tokens":{"input":1,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0.0000002499995}],"activity":[{"date":"2026-12-20","steps":1}]}"#;
        for (i, body) in [single, split_models].into_iter().enumerate() {
            let runner = FakeOpenCodeRunner {
                period: body.to_owned(),
                week: Some(body.to_owned()),
                today: Some(body.to_owned()),
            };
            let snap = probe_spend(&fs_adapter, &runner, &clock, 0, 7, None, true);
            assert!(
                (snap.today.cost_usd - 0.000_001).abs() < 1e-12,
                "case={i} got {}",
                snap.today.cost_usd
            );
        }
        // Across days: today 0.0000002500005, week 0.0000005 -> last_7d == $0.000001.
        let day_today = r#"{"models":[{"model":{"id":"gpt-4.1-mini","providerID":"openai"},"tokens":{"input":1,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0.0000002500005}],"activity":[{"date":"2026-12-20","steps":1}]}"#;
        let day_week = r#"{"models":[{"model":{"id":"gpt-4.1-mini","providerID":"openai"},"tokens":{"input":2,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0.0000005}],"activity":[{"date":"2026-12-19","steps":1},{"date":"2026-12-20","steps":1}]}"#;
        let day_runner = FakeOpenCodeRunner {
            period: day_week.to_owned(),
            week: Some(day_week.to_owned()),
            today: Some(day_today.to_owned()),
        };
        let day_snap = probe_spend(&fs_adapter, &day_runner, &clock, 0, 7, None, true);
        assert!(
            (day_snap.last_7d.cost_usd - 0.000_001).abs() < 1e-12,
            "day_last_7d={}",
            day_snap.last_7d.cost_usd
        );
        // Extreme sparse across days: today 1e-1000000000, week 0.0000005 -> today=$0, yday=$0, last_7d=$0.000001.
        let tiny_today = r#"{"models":[{"model":{"id":"gpt-4.1-mini","providerID":"openai"},"tokens":{"input":1,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":1e-1000000000}],"activity":[{"date":"2026-12-20","steps":1}]}"#;
        let tiny_runner = FakeOpenCodeRunner {
            period: day_week.to_owned(),
            week: Some(day_week.to_owned()),
            today: Some(tiny_today.to_owned()),
        };
        let tiny_snap = probe_spend(&fs_adapter, &tiny_runner, &clock, 0, 7, None, true);
        let yday_cost = tiny_snap
            .daily
            .iter()
            .find(|d| d.date == "2026-12-19")
            .map_or(0.0, |d| d.cost_usd);
        assert!(tiny_snap.today.cost_usd.abs() < 1e-12);
        assert!(yday_cost.abs() < 1e-12);
        assert!(
            (tiny_snap.last_7d.cost_usd - 0.000_001).abs() < 1e-12,
            "tiny_last_7d={}",
            tiny_snap.last_7d.cost_usd
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn spend_refuses_symlinked_cache_root_ancestor() -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let other = tmp.path().join("other");
        fs::create_dir_all(&other)?;
        let alias = tmp.path().join("alias");
        std::os::unix::fs::symlink(&other, &alias)?;
        let cache_root = alias.join("cache");
        let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        // Write refusal: `other/cache` must not be created.
        for force in [false, true] {
            let _ = probe_spend(
                &fs_adapter,
                &NullCommandRunner,
                &clock,
                0,
                7,
                Some(&cache_root),
                force,
            );
            assert!(!other.join("cache").exists(), "force={force}");
        }
        // Read refusal: pre-seeded ledger behind symlinked ancestor must not be read.
        let pace_dir = other.join("cache/pace");
        fs::create_dir_all(&pace_dir)?;
        let oc_key_json = serde_json::to_string(&super::opencode_cache_key(&fs_adapter, 7))?;
        let seeded = format!(
            r#"{{"version":{},"zone_key":"fixed:0","claude_files":{{}},"files":{{}},"opencode_caches":{{{oc_key_json}:{{"captured_at_unix_secs":{now},"entries":[{{"date":"2026-12-20","provider":"open_code_go","model":"gpt-5.4","project":"(unattributed)","tokens":{{"input":2,"output":0,"cache_read":0,"cache_write":0,"reasoning":0}},"cache_write_1h_tokens":0,"reported_cost_microusd":2000001}}]}}}}}}"#,
            super::LEDGER_CACHE_VERSION
        );
        let ledger_path = pace_dir.join(super::LEDGER_CACHE_FILE);
        fs::write(&ledger_path, &seeded)?;
        for force in [false, true] {
            let snap = probe_spend(
                &fs_adapter,
                &NullCommandRunner,
                &clock,
                0,
                7,
                Some(&cache_root),
                force,
            );
            assert!(snap.today.cost_usd.abs() < 1e-9, "force={force}");
            assert_eq!(fs::read_to_string(&ledger_path)?, seeded, "force={force}");
        }
        Ok(())
    }

    #[test]
    fn codex_future_local_context_does_not_reprice_earlier_tokens()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let body = concat!(
            r#"{"type":"session_meta","timestamp":"2026-12-20T10:00:00Z","payload":{"id":"fut-1","cwd":"/src/first"}}"#,
            "\n",
            r#"{"type":"turn_context","timestamp":"2026-12-20T10:00:00Z","payload":{"cwd":"/src/first","model":"gpt-5"}}"#,
            "\n",
            r#"{"type":"turn_context","timestamp":"2026-12-20T10:00:03Z","payload":{"cwd":"/src/second","model":"gpt-5-pro"}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T10:00:02Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000000,"output_tokens":0}}}}"#,
            "\n",
            r#"{"type":"event_msg","timestamp":"2026-12-20T10:00:04Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":2000000,"output_tokens":0}}}}"#,
            "\n",
        );
        let tmp = TempDir::new()?;
        let dir = tmp.path().join(".codex/sessions/2026/12/20");
        fs::create_dir_all(&dir)?;
        let path = dir.join("rollout-future.jsonl");
        let nested = body.replace(
            r#""timestamp":"2026-12-20T10:00:02Z","payload":{"#,
            r#""payload":{"timestamp":"2026-12-20T10:00:02Z","#,
        );
        for log in [body, nested.as_str()] {
            fs::write(&path, log)?;
            // File modification follows both events and must not determine their order.
            fs::File::options().write(true).open(&path)?.set_modified(
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(now - 7200 + 5),
            )?;
            let snap = probe_spend(
                &RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned()),
                &NullCommandRunner,
                &clock,
                0,
                7,
                None,
                true,
            );
            assert!(
                (snap.today.cost_usd - 16.25).abs() < 1e-6,
                "got {}",
                snap.today.cost_usd
            );
        }
        Ok(())
    }

    #[test]
    fn codex_untimestamped_context_anchors_to_intervening_events()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let dir = tmp.path().join(".codex/sessions/2026/12/20");
        fs::create_dir_all(&dir)?;
        fs::write(
            dir.join("rollout-a.jsonl"),
            concat!(
                r#"{"type":"session_meta","timestamp":"2026-12-20T10:00:00Z","payload":{"id":"iv-1"}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-12-20T10:00:03Z","payload":{"type":"task_started"}}"#,
                "\n",
                r#"{"type":"turn_context","payload":{"cwd":"/src/second","model":"gpt-5-pro"}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-12-20T10:00:04Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000000,"output_tokens":0}}}}"#,
                "\n",
            ),
        )?;
        fs::write(
            dir.join("rollout-b.jsonl"),
            concat!(
                r#"{"type":"session_meta","timestamp":"2026-12-20T10:00:00Z","payload":{"id":"iv-1"}}"#,
                "\n",
                r#"{"type":"turn_context","timestamp":"2026-12-20T10:00:01Z","payload":{"cwd":"/src/first","model":"gpt-5"}}"#,
                "\n",
            ),
        )?;
        let snap = probe_spend(
            &RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned()),
            &NullCommandRunner,
            &clock,
            0,
            7,
            None,
            true,
        );
        assert!(
            (snap.today.cost_usd - 15.0).abs() < 1e-6,
            "got {}",
            snap.today.cost_usd
        );
        Ok(())
    }

    #[test]
    fn opencode_daily_allocation_is_partition_invariant() -> Result<(), Box<dyn std::error::Error>>
    {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let empty_today = r#"{"models":[],"activity":[]}"#.to_owned();
        let single = r#"{"models":[{"model":{"id":"gpt-4.1-mini","providerID":"openai"},"tokens":{"input":2,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0.000001}],"activity":[{"date":"2026-12-18","steps":1},{"date":"2026-12-19","steps":1}]}"#;
        let split = r#"{"models":[{"model":{"id":"gpt-4.1-mini","providerID":"openai"},"tokens":{"input":1,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0.0000005000005},{"model":{"id":"gpt-5","providerID":"openai"},"tokens":{"input":1,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0.0000004999995}],"activity":[{"date":"2026-12-18","steps":1},{"date":"2026-12-19","steps":1}]}"#;
        for (i, body) in [single, split].into_iter().enumerate() {
            let runner = FakeOpenCodeRunner {
                period: body.to_owned(),
                week: Some(body.to_owned()),
                today: Some(empty_today.clone()),
            };
            let snap = probe_spend(&fs_adapter, &runner, &clock, 0, 7, None, true);
            let d18 = snap
                .daily
                .iter()
                .find(|d| d.date == "2026-12-18")
                .ok_or("missing 2026-12-18")?;
            let d19 = snap
                .daily
                .iter()
                .find(|d| d.date == "2026-12-19")
                .ok_or("missing 2026-12-19")?;
            assert_eq!(d18.total_tokens, 1, "case={i}");
            assert_eq!(d19.total_tokens, 1, "case={i}");
            assert!((d18.cost_usd - 0.000_001).abs() < 1e-12, "case={i}");
            assert!((d19.cost_usd - 0.000_001).abs() < 1e-12, "case={i}");
            assert_eq!(snap.last_7d.total_tokens, 2, "case={i}");
            assert!(
                (snap.last_7d.cost_usd - 0.000_001).abs() < 1e-12,
                "case={i}"
            );
        }
        // Extreme negative exponent `1e-9223372036854775808` keeps yesterday at $0.
        let week_half = r#"{"models":[{"model":{"id":"gpt-4.1-mini","providerID":"openai"},"tokens":{"input":2,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0.0000005}],"activity":[{"date":"2026-12-19","steps":1},{"date":"2026-12-20","steps":1}]}"#;
        let today_min_exp = r#"{"models":[{"model":{"id":"gpt-4.1-mini","providerID":"openai"},"tokens":{"input":1,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":1e-9223372036854775808}],"activity":[{"date":"2026-12-20","steps":1}]}"#;
        let min_runner = FakeOpenCodeRunner {
            period: week_half.to_owned(),
            week: Some(week_half.to_owned()),
            today: Some(today_min_exp.to_owned()),
        };
        let min_snap = probe_spend(&fs_adapter, &min_runner, &clock, 0, 7, None, true);
        let yday = min_snap
            .daily
            .iter()
            .find(|d| d.date == "2026-12-19")
            .ok_or("missing 2026-12-19")?;
        assert!(yday.cost_usd.abs() < 1e-12, "yday={}", yday.cost_usd);
        assert!(
            (min_snap.last_7d.cost_usd - 0.000_001).abs() < 1e-12,
            "last_7d={}",
            min_snap.last_7d.cost_usd
        );
        Ok(())
    }

    #[test]
    fn claude_modelless_usage_update_and_oversized_16mib_line_preserve_tokens()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let with_model = r#"{"timestamp":"2026-12-20T10:00:00Z","cwd":"/src/pace","message":{"id":"m","model":"claude-sonnet-4-6","usage":{"input_tokens":100,"output_tokens":1}}}"#;
        let no_model = r#"{"timestamp":"2026-12-20T10:00:01Z","cwd":"/src/pace","message":{"id":"m","usage":{"input_tokens":100,"output_tokens":200}}}"#;
        for (idx, body) in [
            format!("{with_model}\n{no_model}\n"),
            format!("{no_model}\n{with_model}\n"),
        ]
        .into_iter()
        .enumerate()
        {
            let tmp = TempDir::new()?;
            let cache_root = tmp.path().join(".cache");
            let proj = tmp.path().join(".claude/projects/-src-pace");
            fs::create_dir_all(&proj)?;
            fs::write(proj.join("sess.jsonl"), body)?;
            let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
            for force in [true, false] {
                let snap = probe_spend(
                    &fs_adapter,
                    &NullCommandRunner,
                    &clock,
                    0,
                    7,
                    Some(&cache_root),
                    force,
                );
                assert_eq!(snap.today.total_tokens, 300, "order={idx} force={force}");
            }
        }
        // Oversized 16 MiB message.content still preserves real usage fresh and cached.
        let tmp_huge = TempDir::new()?;
        let cache_huge = tmp_huge.path().join(".cache");
        let proj_huge = tmp_huge.path().join(".claude/projects/-src-pace");
        fs::create_dir_all(&proj_huge)?;
        let blob = "x".repeat(16 * 1024 * 1024);
        fs::write(
            proj_huge.join("huge.jsonl"),
            format!(
                r#"{{"timestamp":"2026-12-20T10:00:00Z","cwd":"/src/pace","message":{{"id":"h1","model":"claude-sonnet-4-6","content":"{blob}","usage":{{"input_tokens":1000,"output_tokens":0}}}}}}"#
            ),
        )?;
        let fs_huge = RealFileSystem::with_home(tmp_huge.path().to_string_lossy().into_owned());
        for force in [true, false] {
            let snap = probe_spend(
                &fs_huge,
                &NullCommandRunner,
                &clock,
                0,
                7,
                Some(&cache_huge),
                force,
            );
            assert_eq!(snap.today.total_tokens, 1_000, "huge force={force}");
        }
        Ok(())
    }

    struct PartialOpenCodeRunner {
        today: String,
        week: String,
    }
    impl CommandRunner for PartialOpenCodeRunner {
        fn run(
            &self,
            program: &str,
            args: &[&str],
            _timeout_ms: u64,
        ) -> Result<pace_core::CommandOutput, pace_core::CommandError> {
            if program != "opencode" {
                return Err(pace_core::CommandError::NotFound(program.to_owned()));
            }
            let days = args
                .windows(2)
                .find(|w| w[0] == "--days")
                .map_or("", |w| w[1]);
            match days {
                "0" => Ok(pace_core::CommandOutput {
                    exit_code: 0,
                    stdout: self.today.clone(),
                    stderr: String::new(),
                }),
                "7" => Ok(pace_core::CommandOutput {
                    exit_code: 0,
                    stdout: self.week.clone(),
                    stderr: String::new(),
                }),
                _ => Err(pace_core::CommandError::TimedOut {
                    program: program.to_owned(),
                    timeout_ms: 100,
                }),
            }
        }
    }

    fn normalize_test_path(path: &str) -> String {
        path.replace('\\', "/")
    }

    struct CountingFs {
        inner: RealFileSystem,
        visits: std::sync::Mutex<BTreeMap<String, usize>>,
    }
    impl CountingFs {
        fn reset(&self) {
            if let Ok(mut g) = self.visits.lock() {
                g.clear();
            }
        }
        fn visits_for(&self, path: &Path) -> usize {
            let key = normalize_test_path(&path.to_string_lossy());
            self.visits
                .lock()
                .ok()
                .and_then(|g| g.get(&key).copied())
                .unwrap_or(0)
        }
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
        fn visit_lines_matching(
            &self,
            path: &str,
            needles: &[&str],
            visit: &mut dyn FnMut(&str),
        ) -> Result<(), FsError> {
            if let Ok(mut g) = self.visits.lock() {
                *g.entry(normalize_test_path(path)).or_insert(0) += 1;
            }
            self.inner.visit_lines_matching(path, needles, visit)
        }
        fn list_dir(&self, dir_path: &str) -> Result<Vec<String>, FsError> {
            self.inner.list_dir(dir_path)
        }
    }

    fn seed_four_provider_logs(
        root: &Path,
    ) -> Result<
        (
            std::path::PathBuf,
            std::path::PathBuf,
            std::path::PathBuf,
            std::path::PathBuf,
        ),
        Box<dyn std::error::Error>,
    > {
        let claude_dir = root.join(".claude/projects/-src-pace");
        fs::create_dir_all(&claude_dir)?;
        let claude_path = claude_dir.join("sess-1.jsonl");
        fs::write(
            &claude_path,
            r#"{"timestamp":"2026-12-20T10:00:00Z","cwd":"/src/pace","message":{"id":"msg-prune-1","model":"claude-sonnet-4-6","usage":{"input_tokens":1000,"output_tokens":200,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#,
        )?;
        let codex_dir = root.join(".codex/sessions/2026/12/20");
        fs::create_dir_all(&codex_dir)?;
        let codex_active = codex_dir.join("rollout-1.jsonl");
        fs::write(
            &codex_active,
            concat!(
                r#"{"type":"session_meta","timestamp":"2026-12-20T09:00:00Z","payload":{"id":"codex-prune-1","cwd":"/src/pace"}}"#,
                "\n",
                r#"{"type":"turn_context","timestamp":"2026-12-20T09:00:01Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-12-20T09:00:02Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":2000,"output_tokens":300}}}}"#,
                "\n",
            ),
        )?;
        let agy_dir = root.join(".gemini/antigravity-cli/brain/conv-prune/.system_generated/logs");
        fs::create_dir_all(&agy_dir)?;
        let agy_path = agy_dir.join("transcript.jsonl");
        fs::write(
            &agy_path,
            r#"{"created_at":"2026-12-20T10:15:00Z","model":"gemini-4-neon","input_tokens":500,"cache_read_tokens":100,"output_tokens":100}"#,
        )?;
        let grok_dir = root.join(".grok/sessions/w1/s1");
        fs::create_dir_all(&grok_dir)?;
        let grok_path = grok_dir.join("updates.jsonl");
        fs::write(
            &grok_path,
            r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":400,"outputTokens":100,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":50000000}}}}}}"#,
        )?;
        Ok((claude_path, codex_active, agy_path, grok_path))
    }

    #[test]
    fn pruned_upstream_sessions_survive_in_local_ledger_without_double_counting()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let (claude_path, codex_active, agy_path, grok_path) = seed_four_provider_logs(tmp.path())?;

        let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let baseline = probe_spend(
            &fs_adapter,
            &NullCommandRunner,
            &clock,
            0,
            30,
            Some(&cache_root),
            false,
        );
        assert_eq!(baseline.today.total_tokens, 4_700);
        assert_eq!(baseline.by_provider.len(), 4);

        let archived_dir = tmp.path().join(".codex/archived_sessions");
        fs::create_dir_all(&archived_dir)?;
        let codex_archived = archived_dir.join("rollout-1.jsonl");
        fs::rename(&codex_active, &codex_archived)?;
        fs::remove_file(&claude_path)?;
        fs::remove_file(&agy_path)?;
        fs::remove_file(&grok_path)?;

        let after_prune = probe_spend(
            &fs_adapter,
            &NullCommandRunner,
            &clock,
            0,
            30,
            Some(&cache_root),
            false,
        );
        assert_eq!(after_prune.today.total_tokens, baseline.today.total_tokens);
        assert!((after_prune.today.cost_usd - baseline.today.cost_usd).abs() < 1e-6);

        fs::remove_file(&codex_archived)?;
        let after_all_pruned = probe_spend(
            &fs_adapter,
            &NullCommandRunner,
            &clock,
            0,
            30,
            Some(&cache_root),
            true,
        );
        assert_eq!(
            after_all_pruned.today.total_tokens,
            baseline.today.total_tokens
        );

        let other_home = TempDir::new()?;
        let other_fs = RealFileSystem::with_home(other_home.path().to_string_lossy().into_owned());
        assert_eq!(
            probe_spend(
                &other_fs,
                &NullCommandRunner,
                &clock,
                0,
                30,
                Some(&cache_root),
                false
            )
            .today
            .total_tokens,
            0
        );
        assert_eq!(
            probe_spend(
                &fs_adapter,
                &NullCommandRunner,
                &clock,
                0,
                30,
                Some(&cache_root),
                false
            )
            .today
            .total_tokens,
            baseline.today.total_tokens
        );

        #[cfg(unix)]
        {
            let decoy = tmp.path().join("decoy.jsonl");
            fs::write(
                &decoy,
                r#"{"created_at":"2026-12-20T10:15:00Z","model":"gemini-4-neon","input_tokens":99999,"cache_read_tokens":0,"output_tokens":0}"#,
            )?;
            std::os::unix::fs::symlink(&decoy, &agy_path)?;
            let symlinked = probe_spend(
                &fs_adapter,
                &NullCommandRunner,
                &clock,
                0,
                30,
                Some(&cache_root),
                false,
            );
            assert_eq!(symlinked.today.total_tokens, 4_000);
        }
        Ok(())
    }

    #[test]
    fn opencode_compaction_residual_tokens_and_cost_are_included()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());

        let priced_payload = r#"{
            "tokens":{"input":1500,"output":300,"reasoning":0,"cache":{"read":200,"write":0}},
            "cost":0.75,
            "models":[{"model":{"id":"gpt-5","providerID":"openai"},"tokens":{"input":1000,"output":200,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0.50}],
            "activity":[{"date":"2026-12-20","steps":2}]
        }"#;
        let runner = FakeOpenCodeRunner {
            period: priced_payload.to_owned(),
            week: Some(priced_payload.to_owned()),
            today: Some(priced_payload.to_owned()),
        };
        let snap = probe_spend(&fs_adapter, &runner, &clock, 0, 7, None, true);
        assert_eq!(snap.today.total_tokens, 2_000);
        assert!((snap.today.cost_usd - 0.75).abs() < 1e-6);
        assert!(
            snap.by_model
                .iter()
                .any(|m| m.model.as_str() == "(compaction/other)" && m.total_tokens == 800)
        );
        assert!(!snap.has_unpriced_models);

        let unpriced_payload = r#"{
            "tokens":{"input":1500,"output":300,"reasoning":0,"cache":{"read":0,"write":0}},
            "cost":0.50,
            "models":[{"model":{"id":"gpt-5","providerID":"openai"},"tokens":{"input":1000,"output":200,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0.50}],
            "activity":[{"date":"2026-12-20","steps":2}]
        }"#;
        let unpriced_runner = FakeOpenCodeRunner {
            period: unpriced_payload.to_owned(),
            week: Some(unpriced_payload.to_owned()),
            today: Some(unpriced_payload.to_owned()),
        };
        let snap2 = probe_spend(&fs_adapter, &unpriced_runner, &clock, 0, 7, None, true);
        assert_eq!(snap2.today.total_tokens, 1_800);
        assert!((snap2.today.cost_usd - 0.50).abs() < 1e-6);
        assert!(snap2.has_unpriced_models);
        assert!(snap2.by_provider[0].has_unpriced);
        assert!(snap2.by_provider[0].today_has_unpriced);
        Ok(())
    }

    #[test]
    fn opencode_partial_probe_flags_partial_coverage_and_step_weighted_days_mark_estimated()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());

        let today_json = r#"{"models":[{"model":{"id":"gpt-5","providerID":"openai"},"tokens":{"input":1000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":1.0}],"activity":[{"date":"2026-12-20","steps":1}]}"#;
        let week_json = r#"{"models":[{"model":{"id":"gpt-5","providerID":"openai"},"tokens":{"input":3000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":3.0}],"activity":[{"date":"2026-12-18","steps":1},{"date":"2026-12-19","steps":1},{"date":"2026-12-20","steps":1}]}"#;

        let partial_runner = PartialOpenCodeRunner {
            today: today_json.to_owned(),
            week: week_json.to_owned(),
        };
        let partial_snap = probe_spend(&fs_adapter, &partial_runner, &clock, 0, 30, None, true);
        assert!(partial_snap.has_partial_coverage);
        assert_eq!(partial_snap.partial_providers, vec![ProviderId::OpenCodeGo]);
        assert!(partial_snap.by_provider[0].has_partial_coverage);
        assert!(partial_snap.has_estimated_daily);
        assert!(
            partial_snap
                .pricing_note
                .contains("incomplete provider coverage")
        );
        assert!(partial_snap.pricing_note.contains("step-weighted"));

        let day_today = partial_snap
            .daily
            .iter()
            .find(|d| d.date == "2026-12-20")
            .ok_or("missing today")?;
        let day_19 = partial_snap
            .daily
            .iter()
            .find(|d| d.date == "2026-12-19")
            .ok_or("missing dec 19")?;
        let day_18 = partial_snap
            .daily
            .iter()
            .find(|d| d.date == "2026-12-18")
            .ok_or("missing dec 18")?;
        assert!(!day_today.has_estimated_allocation);
        assert!(day_19.has_estimated_allocation);
        assert!(day_18.has_estimated_allocation);

        let full_runner = FakeOpenCodeRunner {
            period: today_json.to_owned(),
            week: Some(today_json.to_owned()),
            today: Some(today_json.to_owned()),
        };
        let full_snap = probe_spend(&fs_adapter, &full_runner, &clock, 0, 30, None, true);
        assert!(!full_snap.has_partial_coverage);
        assert!(!full_snap.has_estimated_daily);
        assert!(full_snap.daily.iter().all(|d| !d.has_estimated_allocation));
        Ok(())
    }

    #[test]
    fn warm_codex_scan_caches_unmatched_older_session_ids_without_rereading()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let recent_dir = tmp.path().join(".codex/sessions/2026/12/20");
        let old_dir = tmp.path().join(".codex/sessions/2026/11/01");
        fs::create_dir_all(&recent_dir)?;
        fs::create_dir_all(&old_dir)?;

        let recent_path = recent_dir.join("rollout-recent.jsonl");
        fs::write(
            &recent_path,
            concat!(
                r#"{"type":"session_meta","timestamp":"2026-12-20T10:00:00Z","payload":{"id":"recent-sid","cwd":"/src/pace"}}"#,
                "\n",
                r#"{"type":"turn_context","timestamp":"2026-12-20T10:00:01Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-12-20T10:00:02Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000,"output_tokens":0}}}}"#,
                "\n",
            ),
        )?;

        let old_mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(now - 40 * 86_400);
        let mut old_paths = Vec::new();
        for idx in 0..3 {
            let p = old_dir.join(format!("rollout-old-{idx}.jsonl"));
            fs::write(
                &p,
                format!(
                    r#"{{"type":"session_meta","timestamp":"2026-11-01T10:00:00Z","payload":{{"id":"old-sid-{idx}","cwd":"/src/old"}}}}"#
                ),
            )?;
            fs::File::options()
                .write(true)
                .open(&p)?
                .set_modified(old_mtime)?;
            old_paths.push(p);
        }

        let cfs = CountingFs {
            inner: RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned()),
            visits: std::sync::Mutex::new(BTreeMap::new()),
        };

        let snap1 = probe_spend(
            &cfs,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache_root),
            false,
        );
        assert_eq!(snap1.today.total_tokens, 1_000);
        assert_eq!(cfs.visits_for(&recent_path), 1);
        for p in &old_paths {
            assert_eq!(cfs.visits_for(p), 1);
        }

        cfs.reset();
        let snap2 = probe_spend(
            &cfs,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache_root),
            false,
        );
        assert_eq!(snap2.today.total_tokens, 1_000);
        assert_eq!(cfs.visits_for(&recent_path), 0);
        for p in &old_paths {
            assert_eq!(cfs.visits_for(p), 0);
        }

        fs::write(
            &old_paths[0],
            concat!(
                r#"{"type":"session_meta","timestamp":"2026-11-01T10:00:00Z","payload":{"id":"recent-sid","cwd":"/src/pace"}}"#,
                "\n",
                r#"{"type":"turn_context","timestamp":"2026-11-01T10:00:01Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-12-20T10:00:05Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1500,"output_tokens":0}}}}"#,
                "\n",
            ),
        )?;
        fs::File::options()
            .write(true)
            .open(&old_paths[0])?
            .set_modified(old_mtime)?;

        cfs.reset();
        let snap3 = probe_spend(
            &cfs,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache_root),
            false,
        );
        assert_eq!(snap3.today.total_tokens, 1_500);
        assert!(cfs.visits_for(&old_paths[0]) >= 1);
        assert_eq!(cfs.visits_for(&old_paths[1]), 0);
        assert_eq!(cfs.visits_for(&old_paths[2]), 0);
        Ok(())
    }

    #[test]
    fn codex_pruned_continuation_file_preserves_daily_attribution()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let old_dir = tmp.path().join(".codex/sessions/2026/12/10");
        let new_dir = tmp.path().join(".codex/sessions/2026/12/20");
        fs::create_dir_all(&old_dir)?;
        fs::create_dir_all(&new_dir)?;
        let part1 = old_dir.join("rollout-part1.jsonl");
        let part2 = new_dir.join("rollout-part2.jsonl");
        fs::write(
            &part1,
            concat!(
                r#"{"type":"session_meta","timestamp":"2026-12-10T09:00:00Z","payload":{"id":"cont-1","cwd":"/src/pace"}}"#,
                "\n",
                r#"{"type":"turn_context","timestamp":"2026-12-10T09:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-12-10T09:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000000,"output_tokens":0}}}}"#,
                "\n",
            ),
        )?;
        let old_time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(now - 10 * 86_400);
        fs::OpenOptions::new()
            .write(true)
            .open(&part1)?
            .set_modified(old_time)?;
        fs::write(
            &part2,
            concat!(
                r#"{"type":"session_meta","timestamp":"2026-12-20T11:00:00Z","payload":{"id":"cont-1","cwd":"/src/pace"}}"#,
                "\n",
                r#"{"type":"turn_context","timestamp":"2026-12-20T11:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-12-20T11:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1200000,"output_tokens":0}}}}"#,
                "\n",
            ),
        )?;
        let cfs = CountingFs {
            inner: RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned()),
            visits: std::sync::Mutex::new(BTreeMap::new()),
        };

        // Initial scan caches timeline items for both parts.
        let s0 = probe_spend(
            &cfs,
            &NullCommandRunner,
            &clock,
            0,
            30,
            Some(&cache_root),
            false,
        );
        assert_eq!(s0.today.total_tokens, 200_000);
        assert!((s0.today.cost_usd - 0.25).abs() < 1e-6);
        assert_eq!(s0.period.total_tokens, 1_200_000);

        // Warm scan with both files present replays cached timeline items without disk re-reads.
        cfs.reset();
        let s_warm = probe_spend(
            &cfs,
            &NullCommandRunner,
            &clock,
            0,
            30,
            Some(&cache_root),
            false,
        );
        assert_eq!(s_warm.today.total_tokens, 200_000);
        assert_eq!(cfs.visits_for(&part1), 0);
        assert_eq!(cfs.visits_for(&part2), 0);

        // Pruning part1 preserves Dec 10 baseline so today remains 200K / $0.25 across normal and forced scans.
        fs::remove_file(&part1)?;
        for force in [false, true] {
            let s = probe_spend(
                &cfs,
                &NullCommandRunner,
                &clock,
                0,
                30,
                Some(&cache_root),
                force,
            );
            assert_eq!(s.today.total_tokens, 200_000, "part1 pruned force={force}");
            assert!((s.today.cost_usd - 0.25).abs() < 1e-6, "force={force}");
            assert_eq!(s.period.total_tokens, 1_200_000, "force={force}");
            assert!((s.period.cost_usd - 1.5).abs() < 1e-6, "force={force}");
        }

        // Pruning part2 as well still preserves full merged attribution.
        fs::remove_file(&part2)?;
        let s_both = probe_spend(
            &cfs,
            &NullCommandRunner,
            &clock,
            0,
            30,
            Some(&cache_root),
            true,
        );
        assert_eq!(s_both.today.total_tokens, 200_000);
        assert!((s_both.today.cost_usd - 0.25).abs() < 1e-6);
        assert_eq!(s_both.period.total_tokens, 1_200_000);
        assert!((s_both.period.cost_usd - 1.5).abs() < 1e-6);
        Ok(())
    }

    #[test]
    fn opencode_mixed_compaction_residuals_preserve_per_band_pricing()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());

        // Case A: Today residual 100 unpriced ($0), 7d residual 200 ($1.00) -> today stays $0 unpriced, yday gets $1.00.
        let today_a = r#"{"tokens":{"input":100,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0,"models":[],"activity":[{"date":"2026-12-20","steps":1}]}"#;
        let week_a = r#"{"tokens":{"input":200,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":1.0,"models":[],"activity":[{"date":"2026-12-19","steps":1},{"date":"2026-12-20","steps":1}]}"#;
        let snap_a = probe_spend(
            &fs_adapter,
            &FakeOpenCodeRunner {
                period: week_a.to_owned(),
                week: Some(week_a.to_owned()),
                today: Some(today_a.to_owned()),
            },
            &clock,
            0,
            7,
            None,
            true,
        );
        assert_eq!(snap_a.today.total_tokens, 100);
        assert!(
            snap_a.today.cost_usd.abs() < 1e-9,
            "got {}",
            snap_a.today.cost_usd
        );
        let d_today_a = snap_a
            .daily
            .iter()
            .find(|d| d.date == "2026-12-20")
            .ok_or("today")?;
        let d_yday_a = snap_a
            .daily
            .iter()
            .find(|d| d.date == "2026-12-19")
            .ok_or("yday")?;
        assert!(d_today_a.has_unpriced);
        assert!(d_today_a.by_provider[0].has_unpriced);
        assert!(!d_yday_a.has_unpriced);
        assert!((d_yday_a.cost_usd - 1.0).abs() < 1e-6);
        assert!(snap_a.by_model[0].priced && snap_a.by_model[0].has_unpriced);

        // Case B: Today residual 100 ($1.00), 7d residual 200 ($1.00) -> today gets $1.00, yday stays $0 unpriced.
        let today_b = r#"{"tokens":{"input":100,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":1.0,"models":[],"activity":[{"date":"2026-12-20","steps":1}]}"#;
        let snap_b = probe_spend(
            &fs_adapter,
            &FakeOpenCodeRunner {
                period: week_a.to_owned(),
                week: Some(week_a.to_owned()),
                today: Some(today_b.to_owned()),
            },
            &clock,
            0,
            7,
            None,
            true,
        );
        assert_eq!(snap_b.today.total_tokens, 100);
        assert!((snap_b.today.cost_usd - 1.0).abs() < 1e-6);
        let d_today_b = snap_b
            .daily
            .iter()
            .find(|d| d.date == "2026-12-20")
            .ok_or("today")?;
        let d_yday_b = snap_b
            .daily
            .iter()
            .find(|d| d.date == "2026-12-19")
            .ok_or("yday")?;
        assert!(!d_today_b.has_unpriced);
        assert!(d_yday_b.has_unpriced);
        assert!(d_yday_b.cost_usd.abs() < 1e-9);
        assert!(snap_b.has_unpriced_models);
        assert!(snap_b.by_model[0].priced && snap_b.by_model[0].has_unpriced);
        Ok(())
    }

    #[test]
    fn timezone_change_preserves_pruned_history_and_reprojects_timestamps()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_739_200_u64; // 2026-12-20T04:00:00Z (2026-12-19T18:00:00-10:00)
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");

        let claude_dir = tmp.path().join(".claude/projects/-src-pace");
        fs::create_dir_all(&claude_dir)?;
        let claude_path = claude_dir.join("tz-pruned.jsonl");
        fs::write(
            &claude_path,
            r#"{"timestamp":"2026-12-20T02:00:00Z","cwd":"/src/pace","message":{"id":"tz-c1","model":"claude-sonnet-4-6","usage":{"input_tokens":1000,"output_tokens":0}}}"#,
        )?;
        let codex_dir = tmp.path().join(".codex/sessions/2026/12/20");
        fs::create_dir_all(&codex_dir)?;
        let codex_path = codex_dir.join("rollout-tz.jsonl");
        fs::write(
            &codex_path,
            concat!(
                r#"{"type":"session_meta","timestamp":"2026-12-20T02:00:00Z","payload":{"id":"tz-x1","cwd":"/src/pace"}}"#,
                "\n",
                r#"{"type":"turn_context","timestamp":"2026-12-20T02:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-12-20T02:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":2000,"output_tokens":0}}}}"#,
                "\n",
            ),
        )?;

        let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let utc_snap = probe_spend(
            &fs_adapter,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache_root),
            false,
        );
        assert_eq!(utc_snap.today_date, "2026-12-20");
        assert_eq!(utc_snap.today.total_tokens, 3_000);

        // Delete both upstream logs and switch timezone to UTC-10 (where 02:00Z is 2026-12-19).
        fs::remove_file(&claude_path)?;
        fs::remove_file(&codex_path)?;
        let hst_snap = probe_spend(
            &fs_adapter,
            &NullCommandRunner,
            &clock,
            -36_000,
            7,
            Some(&cache_root),
            false,
        );
        assert_eq!(hst_snap.today_date, "2026-12-19");
        assert_eq!(hst_snap.today.total_tokens, 3_000);
        assert_eq!(hst_snap.period.total_tokens, 3_000);
        Ok(())
    }

    #[test]
    fn concurrent_ledger_save_merges_without_erasing_sibling_window_records()
    -> Result<(), Box<dyn std::error::Error>> {
        struct InterleavedNinetyDayRunner {
            home: String,
            cache_root: std::path::PathBuf,
            now: u64,
            ran: std::sync::atomic::AtomicBool,
        }
        impl CommandRunner for InterleavedNinetyDayRunner {
            fn run(
                &self,
                program: &str,
                _args: &[&str],
                _timeout_ms: u64,
            ) -> Result<CommandOutput, CommandError> {
                if !self.ran.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    // Runs while outer 30d scan already loaded the pre-existing empty ledger.
                    let fs_90 = RealFileSystem::with_home(self.home.clone());
                    let clock = VirtualClock::new(self.now);
                    let snap90 = probe_spend(
                        &fs_90,
                        &NullCommandRunner,
                        &clock,
                        0,
                        90,
                        Some(&self.cache_root),
                        false,
                    );
                    assert_eq!(snap90.period.total_tokens, 6_000);
                }
                Err(CommandError::NotFound(program.to_owned()))
            }
        }

        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let claude_dir = tmp.path().join(".claude/projects/-src-pace");
        fs::create_dir_all(&claude_dir)?;
        let old_log = claude_dir.join("older-60d.jsonl");
        let new_log = claude_dir.join("today.jsonl");
        fs::write(
            &old_log,
            r#"{"timestamp":"2026-10-21T10:00:00Z","cwd":"/src/pace","message":{"id":"m-60d","model":"claude-sonnet-4-6","usage":{"input_tokens":5000,"output_tokens":0}}}"#,
        )?;
        let old_mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(now - 60 * 86_400);
        fs::OpenOptions::new()
            .write(true)
            .open(&old_log)?
            .set_modified(old_mtime)?;
        fs::write(
            &new_log,
            r#"{"timestamp":"2026-12-20T10:00:00Z","cwd":"/src/pace","message":{"id":"m-today","model":"claude-sonnet-4-6","usage":{"input_tokens":1000,"output_tokens":0}}}"#,
        )?;

        let home_str = tmp.path().to_string_lossy().into_owned();
        let fs_adapter = RealFileSystem::with_home(home_str.clone());
        let interleaved = InterleavedNinetyDayRunner {
            home: home_str,
            cache_root: cache_root.clone(),
            now,
            ran: std::sync::atomic::AtomicBool::new(false),
        };
        // Outer 30d scan starts on an empty ledger, inner 90d scan finishes and writes the 60d
        // record mid-flight, then outer 30d scan saves: merged locked save preserves the 60d entry.
        let snap30 = probe_spend(
            &fs_adapter,
            &interleaved,
            &clock,
            0,
            30,
            Some(&cache_root),
            false,
        );
        assert_eq!(snap30.period.total_tokens, 1_000);

        fs::remove_file(&old_log)?;
        let after_90 = probe_spend(
            &fs_adapter,
            &NullCommandRunner,
            &clock,
            0,
            90,
            Some(&cache_root),
            false,
        );
        assert_eq!(after_90.period.total_tokens, 6_000);
        Ok(())
    }

    #[test]
    fn opencode_complete_failure_marks_partial_while_not_installed_stays_clean()
    -> Result<(), Box<dyn std::error::Error>> {
        struct AlwaysTimeoutOpenCode;
        impl CommandRunner for AlwaysTimeoutOpenCode {
            fn run(
                &self,
                program: &str,
                _args: &[&str],
                _timeout_ms: u64,
            ) -> Result<CommandOutput, CommandError> {
                Err(CommandError::TimedOut {
                    program: program.to_owned(),
                    timeout_ms: 100,
                })
            }
        }

        let now = 1_797_768_000_u64;
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());

        // Absent binary with no cache -> clean (not partial).
        let absent = probe_spend(
            &fs_adapter,
            &NullCommandRunner,
            &VirtualClock::new(now),
            0,
            30,
            Some(&cache_root),
            false,
        );
        assert!(!absent.has_partial_coverage);
        assert_eq!(absent.partial_providers, Vec::<ProviderId>::new());

        // Complete probe failure (timeout) with `--fresh` -> explicitly partial even when empty.
        let failed_fresh = probe_spend(
            &fs_adapter,
            &AlwaysTimeoutOpenCode,
            &VirtualClock::new(now),
            0,
            30,
            Some(&cache_root),
            true,
        );
        assert!(failed_fresh.has_partial_coverage);
        assert_eq!(failed_fresh.partial_providers, vec![ProviderId::OpenCodeGo]);

        // Seed cache at T0, then fail after TTL (301s): stale fallback still reports partial coverage.
        let ok_json = r#"{"models":[{"model":{"id":"gpt-5","providerID":"openai"},"tokens":{"input":1000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":1.0}],"activity":[{"date":"2026-12-20","steps":1}]}"#;
        let seeded = probe_spend(
            &fs_adapter,
            &FakeOpenCodeRunner {
                period: ok_json.to_owned(),
                week: Some(ok_json.to_owned()),
                today: Some(ok_json.to_owned()),
            },
            &VirtualClock::new(now),
            0,
            30,
            Some(&cache_root),
            true,
        );
        assert!(!seeded.has_partial_coverage);

        let stale = probe_spend(
            &fs_adapter,
            &AlwaysTimeoutOpenCode,
            &VirtualClock::new(now + 301),
            0,
            30,
            Some(&cache_root),
            false,
        );
        assert_eq!(stale.today.total_tokens, 1_000);
        assert!(stale.has_partial_coverage);
        assert_eq!(stale.partial_providers, vec![ProviderId::OpenCodeGo]);
        assert!(stale.by_provider[0].has_partial_coverage);
        Ok(())
    }

    #[test]
    fn codex_pruned_newer_continuation_and_over_92d_baseline_hold()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);

        // Case A: part1 (Dec 10, on disk outside 7d cutoff) survives while part2 (Dec 20) is pruned first.
        let t1 = TempDir::new()?;
        let cache1 = t1.path().join(".cache");
        let old_dir = t1.path().join(".codex/sessions/2026/12/10");
        let new_dir = t1.path().join(".codex/sessions/2026/12/20");
        fs::create_dir_all(&old_dir)?;
        fs::create_dir_all(&new_dir)?;
        let part1 = old_dir.join("rollout-part1.jsonl");
        let part2 = new_dir.join("rollout-part2.jsonl");
        fs::write(
            &part1,
            concat!(
                r#"{"type":"session_meta","timestamp":"2026-12-10T09:00:00Z","payload":{"id":"cont-a","cwd":"/src/pace"}}"#,
                "\n",
                r#"{"type":"turn_context","timestamp":"2026-12-10T09:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-12-10T09:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000000,"output_tokens":0}}}}"#,
                "\n",
            ),
        )?;
        let dec10_mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(now - 10 * 86_400);
        fs::OpenOptions::new()
            .write(true)
            .open(&part1)?
            .set_modified(dec10_mtime)?;
        fs::write(
            &part2,
            concat!(
                r#"{"type":"session_meta","timestamp":"2026-12-20T11:00:00Z","payload":{"id":"cont-a","cwd":"/src/pace"}}"#,
                "\n",
                r#"{"type":"turn_context","timestamp":"2026-12-20T11:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-12-20T11:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1200000,"output_tokens":0}}}}"#,
                "\n",
            ),
        )?;
        let fs1 = RealFileSystem::with_home(t1.path().to_string_lossy().into_owned());
        let seeded = probe_spend(&fs1, &NullCommandRunner, &clock, 0, 7, Some(&cache1), false);
        assert_eq!(seeded.today.total_tokens, 200_000);

        fs::remove_file(&part2)?;
        for force in [false, true] {
            let s = probe_spend(&fs1, &NullCommandRunner, &clock, 0, 7, Some(&cache1), force);
            assert_eq!(s.today.total_tokens, 200_000, "part2 pruned force={force}");
            assert!((s.today.cost_usd - 0.25).abs() < 1e-6, "force={force}");
        }

        // Case B: part1 (>92d old) and part2 (<92d old) are both pruned; >92d baseline stays retained.
        let t2 = TempDir::new()?;
        let cache2 = t2.path().join(".cache");
        let ancient_dir = t2.path().join(".codex/sessions/2026/09/01");
        let recent_dir = t2.path().join(".codex/sessions/2026/12/20");
        fs::create_dir_all(&ancient_dir)?;
        fs::create_dir_all(&recent_dir)?;
        let ancient = ancient_dir.join("rollout-ancient.jsonl");
        let recent = recent_dir.join("rollout-recent.jsonl");
        fs::write(
            &ancient,
            concat!(
                r#"{"type":"session_meta","timestamp":"2026-09-01T09:00:00Z","payload":{"id":"cont-b","cwd":"/src/pace"}}"#,
                "\n",
                r#"{"type":"turn_context","timestamp":"2026-09-01T09:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-09-01T09:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000000,"output_tokens":0}}}}"#,
                "\n",
            ),
        )?;
        let ancient_mtime =
            std::time::UNIX_EPOCH + std::time::Duration::from_secs(now - 110 * 86_400);
        fs::OpenOptions::new()
            .write(true)
            .open(&ancient)?
            .set_modified(ancient_mtime)?;
        fs::write(
            &recent,
            concat!(
                r#"{"type":"session_meta","timestamp":"2026-12-20T11:00:00Z","payload":{"id":"cont-b","cwd":"/src/pace"}}"#,
                "\n",
                r#"{"type":"turn_context","timestamp":"2026-12-20T11:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-12-20T11:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1200000,"output_tokens":0}}}}"#,
                "\n",
            ),
        )?;
        let fs2 = RealFileSystem::with_home(t2.path().to_string_lossy().into_owned());
        let seeded2 = probe_spend(&fs2, &NullCommandRunner, &clock, 0, 7, Some(&cache2), false);
        assert_eq!(seeded2.today.total_tokens, 200_000);

        fs::remove_file(&ancient)?;
        fs::remove_file(&recent)?;
        for round in 0..2 {
            let s = probe_spend(&fs2, &NullCommandRunner, &clock, 0, 7, Some(&cache2), false);
            assert_eq!(
                s.today.total_tokens, 200_000,
                "both pruned round={round} must retain >92d baseline"
            );
            assert!((s.today.cost_usd - 0.25).abs() < 1e-6);
        }
        Ok(())
    }

    #[test]
    fn opencode_aggregate_residual_accounts_for_catalog_priced_models()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64;
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());

        // Top-level 1.1M tokens / $1.50 with 1.0M unreported gpt-5 ($1.25 catalog) -> $0.25 residual ($1.50 total).
        let payload = r#"{
            "tokens":{"input":1100000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},
            "cost":1.50,
            "models":[{"model":{"id":"gpt-5","providerID":"openai"},"tokens":{"input":1000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0}],
            "activity":[{"date":"2026-12-20","steps":1}]
        }"#;
        let snap = probe_spend(
            &fs_adapter,
            &FakeOpenCodeRunner {
                period: payload.to_owned(),
                week: Some(payload.to_owned()),
                today: Some(payload.to_owned()),
            },
            &clock,
            0,
            7,
            None,
            true,
        );
        assert_eq!(snap.today.total_tokens, 1_100_000);
        assert!(
            (snap.today.cost_usd - 1.50).abs() < 1e-6,
            "got {}",
            snap.today.cost_usd
        );

        // Partially priced model variant (200K reported $0.25 + 1.0M unreported $1.25 catalog) with top $1.50 -> no double-count.
        let partial_variant = r#"{
            "tokens":{"input":1200000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},
            "cost":1.50,
            "models":[
                {"model":{"id":"gpt-5","providerID":"openai"},"tokens":{"input":200000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0.25},
                {"model":{"id":"gpt-5","providerID":"openai"},"tokens":{"input":1000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0}
            ],
            "activity":[{"date":"2026-12-20","steps":1}]
        }"#;
        let snap2 = probe_spend(
            &fs_adapter,
            &FakeOpenCodeRunner {
                period: partial_variant.to_owned(),
                week: Some(partial_variant.to_owned()),
                today: Some(partial_variant.to_owned()),
            },
            &clock,
            0,
            7,
            None,
            true,
        );
        assert_eq!(snap2.today.total_tokens, 1_200_000);
        assert!(
            (snap2.today.cost_usd - 1.50).abs() < 1e-6,
            "got {}",
            snap2.today.cost_usd
        );
        Ok(())
    }

    #[test]
    fn opencode_residual_preserves_today_when_outer_cost_is_missing_or_lower()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64;
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());

        let today_json = r#"{"tokens":{"input":100,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":1.0,"models":[],"activity":[{"date":"2026-12-20","steps":1}]}"#;
        let week_json = r#"{"tokens":{"input":200,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0,"models":[],"activity":[{"date":"2026-12-19","steps":1},{"date":"2026-12-20","steps":1}]}"#;
        let snap = probe_spend(
            &fs_adapter,
            &FakeOpenCodeRunner {
                period: week_json.to_owned(),
                week: Some(week_json.to_owned()),
                today: Some(today_json.to_owned()),
            },
            &clock,
            0,
            7,
            None,
            true,
        );
        assert_eq!(snap.today.total_tokens, 100);
        assert!(
            (snap.today.cost_usd - 1.0).abs() < 1e-6,
            "got {}",
            snap.today.cost_usd
        );
        assert_eq!(snap.last_7d.total_tokens, 200);
        assert!((snap.last_7d.cost_usd - 1.0).abs() < 1e-6);
        assert!(snap.has_partial_coverage);
        assert_eq!(snap.partial_providers, vec![ProviderId::OpenCodeGo]);
        Ok(())
    }

    #[test]
    fn timezone_change_reprojects_pruned_antigravity_and_grok_history()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_739_200_u64; // 2026-12-20T04:00:00Z (2026-12-19T18:00:00-10:00)
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");

        let agy_dir = tmp
            .path()
            .join(".gemini/antigravity-cli/brain/conv-tz/.system_generated/logs");
        fs::create_dir_all(&agy_dir)?;
        let agy_path = agy_dir.join("transcript.jsonl");
        fs::write(
            &agy_path,
            r#"{"created_at":"2026-12-20T02:00:00Z","model":"gemini-2.5-pro","input_tokens":1000,"cache_read_tokens":0,"output_tokens":0}"#,
        )?;

        let grok_dir = tmp.path().join(".grok/sessions/w/s-tz");
        fs::create_dir_all(&grok_dir)?;
        fs::write(
            grok_dir.join("summary.json"),
            r#"{"info":{"cwd":"/src/pace"}}"#,
        )?;
        let grok_path = grok_dir.join("updates.jsonl");
        let ts_0200z = now - 7_200; // 2026-12-20T02:00:00Z
        fs::write(
            &grok_path,
            format!(
                r#"{{"timestamp":{ts_0200z},"method":"_x.ai/session/update","params":{{"update":{{"sessionUpdate":"usage_update","usage":{{"modelUsage":{{"grok-4":{{"inputTokens":2000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":500000000}}}}}}}}}}}}"#
            ),
        )?;

        let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let utc_snap = probe_spend(
            &fs_adapter,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache_root),
            false,
        );
        assert_eq!(utc_snap.today_date, "2026-12-20");
        assert_eq!(utc_snap.today.total_tokens, 3_000);

        fs::remove_file(&agy_path)?;
        fs::remove_file(&grok_path)?;

        let hst_snap = probe_spend(
            &fs_adapter,
            &NullCommandRunner,
            &clock,
            -36_000,
            7,
            Some(&cache_root),
            false,
        );
        assert_eq!(hst_snap.today_date, "2026-12-19");
        assert_eq!(hst_snap.today.total_tokens, 3_000);
        assert_eq!(hst_snap.period.total_tokens, 3_000);
        assert!(hst_snap.by_provider.iter().any(|p| {
            p.provider_id == ProviderId::GrokUltra
                && p.top_project.as_ref().map(pace_core::NonEmptyLabel::as_str) == Some("pace")
        }));
        Ok(())
    }

    struct InterleavedNewerOpenCodeRunner {
        home: String,
        cache_root: std::path::PathBuf,
        newer_now: u64,
        inner_window_days: u16,
        outer_partial_failure: bool,
        ran: std::sync::atomic::AtomicBool,
    }

    impl CommandRunner for InterleavedNewerOpenCodeRunner {
        fn run(
            &self,
            program: &str,
            args: &[&str],
            _timeout_ms: u64,
        ) -> Result<CommandOutput, CommandError> {
            if program != "opencode" {
                return Err(CommandError::NotFound(program.to_owned()));
            }
            if !self.ran.swap(true, std::sync::atomic::Ordering::SeqCst) {
                let ok_json = r#"{"models":[{"model":{"id":"gpt-5","providerID":"openai"},"tokens":{"input":4000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":2.0}],"activity":[{"date":"2026-12-20","steps":1}]}"#;
                let fs_inner = RealFileSystem::with_home(self.home.clone());
                let inner_snap = probe_spend(
                    &fs_inner,
                    &FakeOpenCodeRunner {
                        period: ok_json.to_owned(),
                        week: Some(ok_json.to_owned()),
                        today: Some(ok_json.to_owned()),
                    },
                    &VirtualClock::new(self.newer_now),
                    0,
                    self.inner_window_days,
                    Some(&self.cache_root),
                    true,
                );
                assert_eq!(inner_snap.today.total_tokens, 4_000);
            }
            if self.outer_partial_failure && args.contains(&"7") {
                return Err(CommandError::ExecutionFailed {
                    program: "opencode".to_owned(),
                    reason: "simulated partial outer failure".to_owned(),
                });
            }
            let outer_json = r#"{"models":[{"model":{"id":"gpt-5","providerID":"openai"},"tokens":{"input":1000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":1.0}],"activity":[{"date":"2026-12-20","steps":1}]}"#;
            Ok(CommandOutput {
                stdout: outer_json.to_owned(),
                stderr: String::new(),
                exit_code: 0,
            })
        }
    }

    #[test]
    fn concurrent_ledger_save_preserves_newer_opencode_sibling_and_same_key_entries()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64;
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let home_str = tmp.path().to_string_lossy().into_owned();
        let fs_adapter = RealFileSystem::with_home(home_str.clone());

        // Part A: Scan A (30d at T) finishes after sibling Scan B (90d at T+1) -> 90d cache survives.
        let sibling_runner = InterleavedNewerOpenCodeRunner {
            home: home_str,
            cache_root: cache_root.clone(),
            newer_now: now + 1,
            inner_window_days: 90,
            outer_partial_failure: false,
            ran: std::sync::atomic::AtomicBool::new(false),
        };
        let _ = probe_spend(
            &fs_adapter,
            &sibling_runner,
            &VirtualClock::new(now),
            0,
            30,
            Some(&cache_root),
            false,
        );
        let warm_90 = probe_spend(
            &fs_adapter,
            &NullCommandRunner,
            &VirtualClock::new(now + 2),
            0,
            90,
            Some(&cache_root),
            false,
        );
        assert_eq!(warm_90.today.total_tokens, 4_000);

        // Part B: Scan A (30d at T) fails partially (opencode_remove) after Scan B (30d at T+1) saved -> T+1 survives.
        let tmp2 = TempDir::new()?;
        let cache_root2 = tmp2.path().join(".cache");
        let home_str2 = tmp2.path().to_string_lossy().into_owned();
        let fs_adapter2 = RealFileSystem::with_home(home_str2.clone());
        let same_key_runner = InterleavedNewerOpenCodeRunner {
            home: home_str2,
            cache_root: cache_root2.clone(),
            newer_now: now + 1,
            inner_window_days: 30,
            outer_partial_failure: true,
            ran: std::sync::atomic::AtomicBool::new(false),
        };
        let _ = probe_spend(
            &fs_adapter2,
            &same_key_runner,
            &VirtualClock::new(now),
            0,
            30,
            Some(&cache_root2),
            false,
        );
        let warm_30 = probe_spend(
            &fs_adapter2,
            &NullCommandRunner,
            &VirtualClock::new(now + 2),
            0,
            30,
            Some(&cache_root2),
            false,
        );
        assert_eq!(warm_30.today.total_tokens, 4_000);
        Ok(())
    }

    #[derive(Clone, Copy)]
    enum WarmProbeFail {
        NotFound,
        NonRegular,
    }

    struct FailingFileFs {
        inner: RealFileSystem,
        fail_path: String,
        fail_probe: Option<WarmProbeFail>,
    }

    impl FileSystem for FailingFileFs {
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
            if let Some(kind) = self.fail_probe
                && normalize_test_path(path) == normalize_test_path(&self.fail_path)
            {
                return Err(match kind {
                    WarmProbeFail::NotFound => FsError::NotFound(path.to_owned()),
                    WarmProbeFail::NonRegular => FsError::ReadFailed {
                        path: path.to_owned(),
                        reason: "not a regular file".to_owned(),
                    },
                });
            }
            self.inner.read_regular_bytes_bounded(path, max_bytes)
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
        fn visit_lines_matching(
            &self,
            path: &str,
            needles: &[&str],
            visit: &mut dyn FnMut(&str),
        ) -> Result<(), FsError> {
            if self.fail_probe.is_none()
                && normalize_test_path(path) == normalize_test_path(&self.fail_path)
            {
                return Err(FsError::ReadFailed {
                    path: path.to_owned(),
                    reason: "permission denied".to_owned(),
                });
            }
            self.inner.visit_lines_matching(path, needles, visit)
        }
        fn list_dir(&self, path: &str) -> Result<Vec<String>, FsError> {
            self.inner.list_dir(path)
        }
    }

    #[test]
    fn unreadable_local_session_file_flags_only_affected_provider_partial()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64;
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let claude_dir = tmp.path().join(".claude/projects/-src-pace");
        let codex_dir = tmp.path().join(".codex/sessions/2026/12/20");
        fs::create_dir_all(&claude_dir)?;
        fs::create_dir_all(&codex_dir)?;
        let good_claude = claude_dir.join("good.jsonl");
        let bad_claude = claude_dir.join("locked.jsonl");
        fs::write(
            &good_claude,
            r#"{"timestamp":"2026-12-20T10:00:00Z","cwd":"/src/pace","message":{"id":"ok-1","model":"claude-sonnet-4-6","usage":{"input_tokens":1000,"output_tokens":0}}}"#,
        )?;
        fs::write(
            &bad_claude,
            r#"{"timestamp":"2026-12-20T10:05:00Z","cwd":"/src/pace","message":{"id":"bad-1","model":"claude-sonnet-4-6","usage":{"input_tokens":5000,"output_tokens":0}}}"#,
        )?;
        fs::write(
            codex_dir.join("rollout-ok.jsonl"),
            concat!(
                r#"{"type":"session_meta","timestamp":"2026-12-20T10:00:00Z","payload":{"id":"ok-x","cwd":"/src/pace"}}"#,
                "\n",
                r#"{"type":"turn_context","timestamp":"2026-12-20T10:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-12-20T10:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":2000,"output_tokens":0}}}}"#,
                "\n",
            ),
        )?;

        let failing_fs = FailingFileFs {
            inner: RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned()),
            fail_path: bad_claude.to_string_lossy().into_owned(),
            fail_probe: None,
        };
        let snap = probe_spend(&failing_fs, &NullCommandRunner, &clock, 0, 7, None, true);
        assert!(snap.has_partial_coverage);
        assert_eq!(snap.partial_providers, vec![ProviderId::ClaudePro]);
        let claude = snap
            .by_provider
            .iter()
            .find(|p| p.provider_id == ProviderId::ClaudePro)
            .ok_or("missing claude")?;
        let codex = snap
            .by_provider
            .iter()
            .find(|p| p.provider_id == ProviderId::ChatGptPlus)
            .ok_or("missing codex")?;
        assert!(claude.has_partial_coverage);
        assert!(!codex.has_partial_coverage);
        assert_eq!(snap.today.total_tokens, 3_000);
        Ok(())
    }

    #[test]
    fn codex_window_switch_preserves_over_92d_baseline_for_surviving_continuation()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let ancient_dir = tmp.path().join(".codex/sessions/2026/09/01");
        let cont_dir = tmp.path().join(".codex/sessions/2026/12/10");
        fs::create_dir_all(&ancient_dir)?;
        fs::create_dir_all(&cont_dir)?;
        let baseline = ancient_dir.join("rollout-baseline.jsonl");
        let continuation = cont_dir.join("rollout-continuation.jsonl");
        fs::write(
            &baseline,
            concat!(
                r#"{"type":"session_meta","timestamp":"2026-09-01T09:00:00Z","payload":{"id":"win-switch-1","cwd":"/src/pace"}}"#,
                "\n",
                r#"{"type":"turn_context","timestamp":"2026-09-01T09:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-09-01T09:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000000,"output_tokens":0}}}}"#,
                "\n",
            ),
        )?;
        let ancient_mtime =
            std::time::UNIX_EPOCH + std::time::Duration::from_secs(now - 110 * 86_400);
        fs::OpenOptions::new()
            .write(true)
            .open(&baseline)?
            .set_modified(ancient_mtime)?;
        fs::write(
            &continuation,
            concat!(
                r#"{"type":"session_meta","timestamp":"2026-12-10T09:00:00Z","payload":{"id":"win-switch-1","cwd":"/src/pace"}}"#,
                "\n",
                r#"{"type":"turn_context","timestamp":"2026-12-10T09:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-12-10T09:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1200000,"output_tokens":0}}}}"#,
                "\n",
            ),
        )?;
        let cont_mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(now - 10 * 86_400);
        fs::OpenOptions::new()
            .write(true)
            .open(&continuation)?
            .set_modified(cont_mtime)?;

        let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        // 1. 30d scan caches both baseline (110d) and continuation (10d) -> 200K in 30d window.
        let s30_a = probe_spend(
            &fs_adapter,
            &NullCommandRunner,
            &clock,
            0,
            30,
            Some(&cache_root),
            false,
        );
        assert_eq!(s30_a.period.total_tokens, 200_000);

        // 2. Delete baseline from disk and run a 7d scan (where 10d continuation is outside 7d cutoff).
        fs::remove_file(&baseline)?;
        let s7 = probe_spend(
            &fs_adapter,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache_root),
            false,
        );
        assert_eq!(s7.period.total_tokens, 0);

        // 3. Subsequent 30d scan must still pair surviving 10d continuation with retained 110d baseline.
        let s30_b = probe_spend(
            &fs_adapter,
            &NullCommandRunner,
            &clock,
            0,
            30,
            Some(&cache_root),
            false,
        );
        assert_eq!(s30_b.period.total_tokens, 200_000);
        assert!((s30_b.period.cost_usd - 0.25).abs() < 1e-6);
        Ok(())
    }

    #[test]
    fn opencode_cross_horizon_model_cost_and_omitted_residual_hold()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64;
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());

        // Cross-horizon equal-token propagation: today has gpt-5 $2.00 + top $2.25; 7d omits
        // gpt-5 cost with top $2.25 -> propagated $2.00 + $0.25 residual = $2.25 total (NOT $3.00).
        let today_prop = r#"{
            "tokens":{"input":1100000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},
            "cost":2.25,
            "models":[{"model":{"id":"gpt-5","providerID":"openai"},"tokens":{"input":1000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":2.00}],
            "activity":[{"date":"2026-12-20","steps":1}]
        }"#;
        let week_prop = r#"{
            "tokens":{"input":1100000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},
            "cost":2.25,
            "models":[{"model":{"id":"gpt-5","providerID":"openai"},"tokens":{"input":1000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0}],
            "activity":[{"date":"2026-12-20","steps":1}]
        }"#;
        let snap_prop = probe_spend(
            &fs_adapter,
            &FakeOpenCodeRunner {
                period: week_prop.to_owned(),
                week: Some(week_prop.to_owned()),
                today: Some(today_prop.to_owned()),
            },
            &clock,
            0,
            7,
            None,
            true,
        );
        assert_eq!(snap_prop.today.total_tokens, 1_100_000);
        assert_eq!(snap_prop.last_7d.total_tokens, 1_100_000);
        assert!(
            (snap_prop.today.cost_usd - 2.25).abs() < 1e-6,
            "got today={}",
            snap_prop.today.cost_usd
        );
        assert!(
            (snap_prop.last_7d.cost_usd - 2.25).abs() < 1e-6,
            "got 7d={}",
            snap_prop.last_7d.cost_usd
        );

        // Omitted outer residual: today has 100K / $0.25 residual while 7d omits it ->
        // today retained uncached AND explicitly marked partial coverage.
        let today_only_res = r#"{
            "tokens":{"input":100000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},
            "cost":0.25,
            "models":[],
            "activity":[{"date":"2026-12-20","steps":1}]
        }"#;
        let empty_week = r#"{"tokens":{"input":0,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0,"models":[],"activity":[]}"#;
        let snap_omitted = probe_spend(
            &fs_adapter,
            &FakeOpenCodeRunner {
                period: empty_week.to_owned(),
                week: Some(empty_week.to_owned()),
                today: Some(today_only_res.to_owned()),
            },
            &clock,
            0,
            7,
            None,
            true,
        );
        assert_eq!(snap_omitted.today.total_tokens, 100_000);
        assert!((snap_omitted.today.cost_usd - 0.25).abs() < 1e-6);
        assert!(snap_omitted.has_partial_coverage);
        assert_eq!(snap_omitted.partial_providers, vec![ProviderId::OpenCodeGo]);
        Ok(())
    }

    #[test]
    fn opencode_below_catalog_model_cost_propagation_preserves_residual()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64;
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());

        // Cross-horizon propagation BELOW catalog price ($1.00 reported vs $1.25 catalog):
        // 7d residual must subtract reconciled $1.00 (leaving $0.75 residual -> $1.75 total, NOT $1.50).
        let today_below = r#"{
            "tokens":{"input":1100000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},
            "cost":1.25,
            "models":[{"model":{"id":"gpt-5","providerID":"openai"},"tokens":{"input":1000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":1.00}],
            "activity":[{"date":"2026-12-20","steps":1}]
        }"#;
        let week_below = r#"{
            "tokens":{"input":1200000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},
            "cost":1.75,
            "models":[{"model":{"id":"gpt-5","providerID":"openai"},"tokens":{"input":1000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":0}],
            "activity":[{"date":"2026-12-19","steps":1},{"date":"2026-12-20","steps":1}]
        }"#;
        let snap_below = probe_spend(
            &fs_adapter,
            &FakeOpenCodeRunner {
                period: week_below.to_owned(),
                week: Some(week_below.to_owned()),
                today: Some(today_below.to_owned()),
            },
            &clock,
            0,
            7,
            None,
            true,
        );
        assert_eq!(snap_below.today.total_tokens, 1_100_000);
        assert_eq!(snap_below.last_7d.total_tokens, 1_200_000);
        assert!(
            (snap_below.today.cost_usd - 1.25).abs() < 1e-6,
            "got today={}",
            snap_below.today.cost_usd
        );
        assert!(
            (snap_below.last_7d.cost_usd - 1.75).abs() < 1e-6,
            "got 7d={}",
            snap_below.last_7d.cost_usd
        );
        assert!(!snap_below.has_partial_coverage);
        Ok(())
    }

    #[test]
    fn opencode_omitted_model_breakdown_with_aggregate_does_not_double_count_in_either_direction()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64;
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());

        let with_model = r#"{
            "tokens":{"input":1000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},
            "cost":1.00,
            "models":[{"model":{"id":"gpt-5","providerID":"openai"},"tokens":{"input":1000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":1.00}],
            "activity":[{"date":"2026-12-20","steps":1}]
        }"#;
        let aggregate_only = r#"{
            "tokens":{"input":1000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},
            "cost":1.00,
            "models":[],
            "activity":[{"date":"2026-12-20","steps":1}]
        }"#;

        // Direction 1: Today has gpt-5 breakdown, 7d has only matching aggregate -> 1M / $1.00 (NOT 2M).
        let snap_d1 = probe_spend(
            &fs_adapter,
            &FakeOpenCodeRunner {
                period: aggregate_only.to_owned(),
                week: Some(aggregate_only.to_owned()),
                today: Some(with_model.to_owned()),
            },
            &clock,
            0,
            7,
            None,
            true,
        );
        assert_eq!(snap_d1.today.total_tokens, 1_000_000);
        assert!((snap_d1.today.cost_usd - 1.00).abs() < 1e-6);
        assert_eq!(snap_d1.last_7d.total_tokens, 1_000_000);
        assert!((snap_d1.last_7d.cost_usd - 1.00).abs() < 1e-6);
        assert!(!snap_d1.has_unpriced_models);

        // Direction 2: Today has only aggregate, 7d has matching gpt-5 breakdown ->
        // preserves BOTH today (1M / $1.00) and 7d (1M / $1.00) without double-counting, flagged partial.
        let snap_d2 = probe_spend(
            &fs_adapter,
            &FakeOpenCodeRunner {
                period: with_model.to_owned(),
                week: Some(with_model.to_owned()),
                today: Some(aggregate_only.to_owned()),
            },
            &clock,
            0,
            7,
            None,
            true,
        );
        assert_eq!(snap_d2.today.total_tokens, 1_000_000);
        assert!(
            (snap_d2.today.cost_usd - 1.00).abs() < 1e-6,
            "got today={}",
            snap_d2.today.cost_usd
        );
        assert_eq!(snap_d2.last_7d.total_tokens, 1_000_000);
        assert!(
            (snap_d2.last_7d.cost_usd - 1.00).abs() < 1e-6,
            "got 7d={}",
            snap_d2.last_7d.cost_usd
        );
        assert!(snap_d2.has_partial_coverage);
        assert_eq!(snap_d2.partial_providers, vec![ProviderId::OpenCodeGo]);

        // Three-horizon: today & 7d report aggregate-only 1M/$1, 30d reports matching gpt-5 ->
        // today, 7d, and 30d all report 1M / $1.00 (NOT 2M / $2.00), flagged partial.
        let snap_3h = probe_spend(
            &fs_adapter,
            &FakeOpenCodeRunner {
                period: with_model.to_owned(),
                week: Some(aggregate_only.to_owned()),
                today: Some(aggregate_only.to_owned()),
            },
            &clock,
            0,
            30,
            None,
            true,
        );
        assert_eq!(snap_3h.today.total_tokens, 1_000_000);
        assert!((snap_3h.today.cost_usd - 1.00).abs() < 1e-6);
        assert_eq!(snap_3h.last_7d.total_tokens, 1_000_000);
        assert!((snap_3h.last_7d.cost_usd - 1.00).abs() < 1e-6);
        assert_eq!(snap_3h.period.total_tokens, 1_000_000);
        assert!(
            (snap_3h.period.cost_usd - 1.00).abs() < 1e-6,
            "got 30d={}",
            snap_3h.period.cost_usd
        );
        assert!(snap_3h.has_partial_coverage);
        assert_eq!(snap_3h.partial_providers, vec![ProviderId::OpenCodeGo]);
        Ok(())
    }

    #[test]
    fn opencode_aggregate_fallback_preserves_reconciled_model_cost_over_catalog()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64;
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());

        // Today aggregate-only $1.00, 7d gpt-5 with costs omitted, 30d gpt-5 reported $1.00 ->
        // aggregate fallback must preserve reconciled $1.00 instead of inflating to $1.25 catalog.
        let today_agg = r#"{
            "tokens":{"input":1000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},
            "cost":1.00,
            "models":[],
            "activity":[{"date":"2026-12-20","steps":1}]
        }"#;
        let week_no_cost = r#"{
            "tokens":{"input":1000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},
            "models":[{"model":{"id":"gpt-5","providerID":"openai"},"tokens":{"input":1000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}}}],
            "activity":[{"date":"2026-12-20","steps":1}]
        }"#;
        let period_reported = r#"{
            "tokens":{"input":1000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},
            "cost":1.00,
            "models":[{"model":{"id":"gpt-5","providerID":"openai"},"tokens":{"input":1000000,"output":0,"reasoning":0,"cache":{"read":0,"write":0}},"cost":1.00}],
            "activity":[{"date":"2026-12-20","steps":1}]
        }"#;
        let snap = probe_spend(
            &fs_adapter,
            &FakeOpenCodeRunner {
                period: period_reported.to_owned(),
                week: Some(week_no_cost.to_owned()),
                today: Some(today_agg.to_owned()),
            },
            &clock,
            0,
            30,
            None,
            true,
        );
        assert_eq!(snap.today.total_tokens, 1_000_000);
        assert!((snap.today.cost_usd - 1.00).abs() < 1e-6);
        assert_eq!(snap.last_7d.total_tokens, 1_000_000);
        assert!(
            (snap.last_7d.cost_usd - 1.00).abs() < 1e-6,
            "got 7d={}",
            snap.last_7d.cost_usd
        );
        assert_eq!(snap.period.total_tokens, 1_000_000);
        assert!(
            (snap.period.cost_usd - 1.00).abs() < 1e-6,
            "got 30d={}",
            snap.period.cost_usd
        );
        assert!(snap.has_partial_coverage);
        assert_eq!(snap.partial_providers, vec![ProviderId::OpenCodeGo]);
        Ok(())
    }

    struct InaccessibleDirFs {
        inner: RealFileSystem,
        blocked_dir: String,
    }

    impl FileSystem for InaccessibleDirFs {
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
        fn is_real_dir(&self, path: &str) -> bool {
            self.check_real_dir(path).unwrap_or(false)
        }
        fn check_real_dir(&self, path: &str) -> Result<bool, FsError> {
            if normalize_test_path(path) == normalize_test_path(&self.blocked_dir) {
                return Err(FsError::ReadFailed {
                    path: path.to_owned(),
                    reason: "permission denied".to_owned(),
                });
            }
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
            if path.ends_with("summary.json") {
                return Err(FsError::ReadFailed {
                    path: path.to_owned(),
                    reason: "permission denied".to_owned(),
                });
            }
            self.inner.read_regular_bytes_bounded(path, max_bytes)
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
        fn visit_lines_matching(
            &self,
            path: &str,
            needles: &[&str],
            visit: &mut dyn FnMut(&str),
        ) -> Result<(), FsError> {
            self.inner.visit_lines_matching(path, needles, visit)
        }
        fn list_dir(&self, path: &str) -> Result<Vec<String>, FsError> {
            self.inner.list_dir(path)
        }
    }

    #[test]
    fn inaccessible_provider_dir_and_unreadable_grok_summary_flag_partial()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64;
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let claude_root = tmp.path().join(".claude/projects");
        fs::create_dir_all(&claude_root)?;
        let grok_dir = tmp.path().join(".grok/sessions/w/s1");
        fs::create_dir_all(&grok_dir)?;
        fs::write(
            grok_dir.join("summary.json"),
            r#"{"info":{"cwd":"/src/pace"}}"#,
        )?;
        fs::write(
            grok_dir.join("updates.jsonl"),
            r#"{"timestamp":1797768000,"method":"_x.ai/session/update","params":{"update":{"sessionUpdate":"usage_update","usage":{"modelUsage":{"grok-4":{"inputTokens":1000,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":30000000}}}}}}"#,
        )?;

        let blocked_fs = InaccessibleDirFs {
            inner: RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned()),
            blocked_dir: claude_root.to_string_lossy().into_owned(),
        };
        let snap = probe_spend(&blocked_fs, &NullCommandRunner, &clock, 0, 7, None, true);
        assert!(snap.has_partial_coverage);
        assert_eq!(
            snap.partial_providers,
            vec![ProviderId::ClaudePro, ProviderId::GrokUltra]
        );
        assert!(snap.by_provider[0].has_partial_coverage);
        Ok(())
    }

    #[test]
    fn copilot_session_events_workspace_yaml_shutdown_reconciliation_and_zero_usage_work()
    -> Result<(), Box<dyn std::error::Error>> {
        // 2026-12-23T18:00:00Z
        let now = 1_798_048_800_u64;
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;

        // Session 1: workspace.yaml + session.start + assistant.usage + session.shutdown with extra residual.
        let s1 = tmp.path().join(".copilot/session-state/sess-1");
        fs::create_dir_all(&s1)?;
        fs::write(
            s1.join("workspace.yaml"),
            "id: sess-1\ncwd: /home/demo/repos/pace\nclient_name: copilot-cli\n",
        )?;
        fs::write(
            s1.join("events.jsonl"),
            concat!(
                r#"{"type":"session.start","timestamp":"2026-12-23T17:00:00.000Z","data":{"sessionId":"sess-1","startTime":"2026-12-23T17:00:00.000Z","selectedModel":"gpt-6.2-sol"}}"#,
                "\n",
                r#"{"type":"assistant.usage","timestamp":"2026-12-23T17:05:00.000Z","data":{"model":"gpt-6.2-sol","inputTokens":10000,"outputTokens":500,"cacheReadTokens":6000,"cacheWriteTokens":0}}"#,
                "\n",
                r#"{"type":"session.shutdown","timestamp":"2026-12-23T17:10:00.000Z","data":{"shutdownType":"routine","totalPremiumRequests":2,"totalNanoAiu":1500,"sessionStartTime":1798045200000,"modelMetrics":{"gpt-6.2-sol":{"requests":{"count":2,"cost":2},"usage":{"inputTokens":15000,"outputTokens":800,"cacheReadTokens":9000,"cacheWriteTokens":0}}}}}"#,
                "\n"
            ),
        )?;

        // Session 2: zero-usage session (exact shape seen on idle Copilot runs) must not crash.
        let s2 = tmp.path().join(".copilot/session-state/sess-empty");
        fs::create_dir_all(&s2)?;
        fs::write(
            s2.join("events.jsonl"),
            concat!(
                r#"{"type":"session.start","timestamp":"2026-12-23T17:20:00.000Z","data":{"sessionId":"sess-empty","startTime":"2026-12-23T17:20:00.000Z","selectedModel":"gpt-6.2-sol"}}"#,
                "\n",
                r#"{"type":"session.shutdown","timestamp":"2026-12-23T17:20:02.000Z","data":{"shutdownType":"routine","totalPremiumRequests":0,"totalNanoAiu":0,"modelMetrics":{}}}"#,
                "\n"
            ),
        )?;

        // Optional OTel JSONL: one duplicate span for `sess-1` (must be skipped!) and one span for `sess-otel-only`.
        let otel_dir = tmp.path().join(".copilot/otel/2026/12");
        fs::create_dir_all(&otel_dir)?;
        fs::write(
            otel_dir.join("traces.jsonl"),
            concat!(
                r#"{"spanId":"dup-s1","startTime":[1798045500,0],"attributes":{"gen_ai.conversation.id":"sess-1","gen_ai.response.model":"gpt-6.2-sol","gen_ai.usage.input_tokens":10000,"gen_ai.usage.output_tokens":500,"gen_ai.usage.cache_read.input_tokens":6000}}"#,
                "\n",
                r#"{"resourceSpans":[{"scopeSpans":[{"spans":[{"spanId":"otel-2","startTimeUnixNano":"1798046000000000000","attributes":[{"key":"gen_ai.conversation.id","value":{"stringValue":"sess-otel-only"}},{"key":"gen_ai.response.model","value":{"stringValue":"claude-sonnet-4-6"}},{"key":"gen_ai.usage.input_tokens","value":{"intValue":"2000"}},{"key":"gen_ai.usage.output_tokens","value":{"intValue":"400"}},{"key":"gen_ai.usage.cache_read.input_tokens","value":{"intValue":"500"}},{"key":"cwd","value":{"stringValue":"/work/other-app"}}]}]}]}]}"#,
                "\n"
            ),
        )?;

        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let cache_dir = tmp.path().join(".cache");
        let snap = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache_dir),
            false,
        );

        assert!(!snap.has_partial_coverage);
        let copilot = snap
            .by_provider
            .iter()
            .find(|p| p.provider_id == ProviderId::GitHubCopilot)
            .ok_or("missing GitHubCopilot spend summary")?;
        // sess-1 total: 15_000 input (6_000 uncached + 9_000 cache_read) + 800 output = 15_800
        // otel-2 total: 2_000 input (1_500 uncached + 500 cache_read) + 400 output = 2_400
        // Combined = 18_200 (dup-s1 skipped, zero double-count of assistant.usage + shutdown!)
        assert_eq!(copilot.period_tokens, 18_200);
        assert_eq!(copilot.today_tokens, 18_200);
        assert_eq!(snap.today.tokens.input, 7_500);
        assert_eq!(snap.today.tokens.cache_read, 9_500);
        assert_eq!(snap.today.tokens.output, 1_200);

        let proj_names: Vec<&str> = snap.by_project.iter().map(|p| p.project.as_str()).collect();
        assert!(proj_names.contains(&"pace"));
        assert!(proj_names.contains(&"other-app"));

        // Second warm call hits ledger cache cleanly and returns identical totals.
        let warm = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache_dir),
            false,
        );
        assert_eq!(warm.today.total_tokens, 18_200);
        Ok(())
    }

    #[test]
    fn migrates_v21_ledger_preserving_pruned_claude_and_codex_alongside_copilot()
    -> Result<(), Box<dyn std::error::Error>> {
        // 2026-12-23T18:00:00Z
        let now = 1_798_048_800_u64;
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cache_dir = tmp.path().join(".cache");
        let ledger_path = cache_dir.join("pace").join(super::LEDGER_CACHE_FILE);

        // 1. Seed real Claude and Codex logs and build a real ledger file on disk.
        let claude_dir = tmp.path().join(".claude/projects/-src-pace");
        let codex_dir = tmp.path().join(".codex/sessions/2026/12/23");
        fs::create_dir_all(&claude_dir)?;
        fs::create_dir_all(&codex_dir)?;
        let claude_log = claude_dir.join("pruned.jsonl");
        let codex_log = codex_dir.join("rollout-pruned.jsonl");
        fs::write(
            &claude_log,
            r#"{"timestamp":"2026-12-23T17:00:00Z","cwd":"/src/pace","message":{"id":"msg-v21-1","model":"claude-sonnet-4-6","usage":{"input_tokens":8000,"output_tokens":2000}}}"#,
        )?;
        fs::write(
            &codex_log,
            concat!(
                r#"{"type":"session_meta","timestamp":"2026-12-23T17:00:00Z","payload":{"id":"codex-v21-1","cwd":"/src/pace"}}"#,
                "\n",
                r#"{"type":"turn_context","timestamp":"2026-12-23T17:00:00Z","payload":{"cwd":"/src/pace","model":"gpt-5"}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-12-23T17:00:01Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":15000,"output_tokens":5000}}}}"#,
                "\n",
            ),
        )?;

        let fs_handle = RealFileSystem::with_home(home);
        let seeded = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache_dir),
            false,
        );
        assert_eq!(seeded.today.total_tokens, 30_000);

        // 2. Rewrite the persisted ledger to exact v21 format (version 21, zero Copilot fields)
        // and prune the original Claude & Codex source logs from disk.
        let mut ledger_val: serde_json::Value = serde_json::from_slice(&fs::read(&ledger_path)?)?;
        let obj = ledger_val.as_object_mut().ok_or("ledger root")?;
        obj.insert(
            "version".to_owned(),
            serde_json::Value::from(super::LEDGER_CACHE_MIGRATABLE_VERSION),
        );
        if let Some(files) = obj
            .get_mut("files")
            .and_then(serde_json::Value::as_object_mut)
        {
            for entry in files
                .values_mut()
                .filter_map(serde_json::Value::as_object_mut)
            {
                entry.remove("copilot_project");
                entry.remove("copilot_events");
            }
        }
        fs::write(&ledger_path, serde_json::to_vec(&ledger_val)?)?;
        fs::remove_file(&claude_log)?;
        fs::remove_file(&codex_log)?;

        // 3. Add a live Copilot session alongside the migrated v21 pruned history.
        let sess = tmp.path().join(".copilot/session-state/sess-mig");
        fs::create_dir_all(&sess)?;
        fs::write(
            sess.join("events.jsonl"),
            r#"{"type":"assistant.usage","timestamp":"2026-12-23T17:30:00Z","data":{"model":"gpt-5","inputTokens":4000,"outputTokens":1000}}"#,
        )?;

        let snap = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache_dir),
            false,
        );
        assert_eq!(snap.today.total_tokens, 35_000);
        let provider_tokens = |id: ProviderId| {
            snap.by_provider
                .iter()
                .find(|p| p.provider_id == id)
                .map_or(0, |p| p.today_tokens)
        };
        assert_eq!(provider_tokens(ProviderId::ClaudePro), 10_000);
        assert_eq!(provider_tokens(ProviderId::ChatGptPlus), 20_000);
        assert_eq!(provider_tokens(ProviderId::GitHubCopilot), 5_000);

        // 4. Persisted ledger is upgraded cleanly to current version with all retained entries intact.
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(&ledger_path)?)?;
        assert_eq!(
            saved.get("version").and_then(serde_json::Value::as_u64),
            Some(u64::from(super::LEDGER_CACHE_VERSION))
        );
        let warm = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache_dir),
            false,
        );
        assert_eq!(warm.today.total_tokens, 35_000);
        Ok(())
    }

    #[test]
    fn copilot_resumed_multiday_session_reconciles_each_run_independently()
    -> Result<(), Box<dyn std::error::Error>> {
        // 2026-12-23T18:00:00Z (Wednesday)
        let now = 1_798_048_800_u64;
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;

        // Session A: Monday shutdown-only 1,000 + Tuesday resumed active `assistant.usage` 500
        // (explicit `session.resume`) -> must total 1,500 across 2026-12-21 and 2026-12-22.
        let sess_a = tmp
            .path()
            .join(".copilot/session-state/sess-resumed-explicit");
        fs::create_dir_all(&sess_a)?;
        fs::write(
            sess_a.join("events.jsonl"),
            concat!(
                r#"{"type":"session.start","timestamp":"2026-12-21T10:00:00Z","data":{"sessionId":"sess-resumed-explicit","startTime":"2026-12-21T10:00:00Z","selectedModel":"gpt-5"}}"#,
                "\n",
                r#"{"type":"session.shutdown","timestamp":"2026-12-21T10:30:00Z","data":{"sessionStartTime":1797847200000,"modelMetrics":{"gpt-5":{"usage":{"inputTokens":800,"outputTokens":200}}}}}"#,
                "\n",
                r#"{"type":"session.resume","timestamp":"2026-12-22T14:00:00Z","data":{"sessionId":"sess-resumed-explicit","resumeTime":"2026-12-22T14:00:00Z","selectedModel":"gpt-5"}}"#,
                "\n",
                r#"{"type":"assistant.usage","timestamp":"2026-12-22T14:05:00Z","data":{"model":"gpt-5","inputTokens":400,"outputTokens":100}}"#,
                "\n"
            ),
        )?;

        // Session B: Monday shutdown-only 1,000 + Tuesday implicit-resume active `assistant.usage` 500
        // (no `session.resume`) + Wednesday resumed run (`assistant.usage` 400 + `session.shutdown` 700).
        let sess_b = tmp
            .path()
            .join(".copilot/session-state/sess-resumed-implicit");
        fs::create_dir_all(&sess_b)?;
        fs::write(
            sess_b.join("events.jsonl"),
            concat!(
                r#"{"type":"session.start","timestamp":"2026-12-21T09:00:00Z","data":{"sessionId":"sess-resumed-implicit","startTime":"2026-12-21T09:00:00Z","selectedModel":"gpt-5"}}"#,
                "\n",
                r#"{"type":"session.shutdown","timestamp":"2026-12-21T09:20:00Z","data":{"sessionStartTime":1797843600000,"modelMetrics":{"gpt-5":{"usage":{"inputTokens":750,"outputTokens":250}}}}}"#,
                "\n",
                r#"{"type":"assistant.usage","timestamp":"2026-12-22T11:00:00Z","data":{"model":"gpt-5","inputTokens":350,"outputTokens":150}}"#,
                "\n",
                r#"{"type":"session.resume","timestamp":"2026-12-23T12:00:00Z","data":{"sessionId":"sess-resumed-implicit","resumeTime":"2026-12-23T12:00:00Z","selectedModel":"gpt-5"}}"#,
                "\n",
                r#"{"type":"assistant.usage","timestamp":"2026-12-23T12:05:00Z","data":{"model":"gpt-5","inputTokens":300,"outputTokens":100}}"#,
                "\n",
                r#"{"type":"session.shutdown","timestamp":"2026-12-23T12:15:00Z","data":{"sessionStartTime":1798027200000,"modelMetrics":{"gpt-5":{"usage":{"inputTokens":500,"outputTokens":200}}}}}"#,
                "\n"
            ),
        )?;

        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let snap = probe_spend(&fs_handle, &NullCommandRunner, &clock, 0, 7, None, true);
        let day_tokens = |ymd: &str| {
            snap.daily
                .iter()
                .find(|d| d.date.as_str() == ymd)
                .map_or(0, |d| d.total_tokens)
        };
        assert_eq!(day_tokens("2026-12-21"), 2_000);
        assert_eq!(day_tokens("2026-12-22"), 1_000);
        assert_eq!(day_tokens("2026-12-23"), 700);
        assert_eq!(snap.period.total_tokens, 3_700);
        Ok(())
    }

    #[test]
    fn copilot_otel_rotation_preserves_span_identity_across_live_and_retained_files()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_798_048_800_u64;
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let cache_dir = tmp.path().join(".cache");
        let otel_dir = tmp.path().join(".copilot/otel");
        fs::create_dir_all(&otel_dir)?;

        let span1 = r#"{"traceId":"trace-1","spanId":"span-rot-1","endTimeUnixNano":"1798045500000000000","attributes":{"gen_ai.conversation.id":"sess-otel-rot","gen_ai.response.model":"gpt-5","gen_ai.usage.input_tokens":800,"gen_ai.usage.output_tokens":200}}"#;
        let span2 = r#"{"traceId":"trace-1","spanId":"span-rot-2","endTimeUnixNano":"1798046000000000000","attributes":{"gen_ai.conversation.id":"sess-otel-rot","gen_ai.response.model":"gpt-5","gen_ai.usage.input_tokens":400,"gen_ai.usage.output_tokens":100}}"#;
        let active_path = otel_dir.join("traces.jsonl");
        let rotated_path = otel_dir.join("traces-1.jsonl");
        fs::write(&active_path, format!("{span1}\n"))?;

        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let first = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache_dir),
            false,
        );
        assert_eq!(first.today.total_tokens, 1_000);

        // Rotate `traces.jsonl` -> `traces-1.jsonl`: `traces.jsonl` is now retained in cache
        // while `traces-1.jsonl` is live on disk; span-rot-1 must still be counted once.
        fs::rename(&active_path, &rotated_path)?;
        let after_rotate = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache_dir),
            false,
        );
        assert_eq!(after_rotate.today.total_tokens, 1_000);

        // Recreate live `traces.jsonl` with both overlapping `span-rot-1` and new `span-rot-2`.
        fs::write(&active_path, format!("{span1}\n{span2}\n"))?;
        let with_new_live = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache_dir),
            false,
        );
        assert_eq!(with_new_live.today.total_tokens, 1_500);
        Ok(())
    }

    #[test]
    fn copilot_partial_session_state_does_not_suppress_additional_otel_spans()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_798_048_800_u64; // 2026-12-23T18:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;

        // Partial session-state: only one turn logged on 2026-12-22 for gpt-5 (1,000 tokens).
        let sess = tmp.path().join(".copilot/session-state/sess-partial");
        fs::create_dir_all(&sess)?;
        fs::write(sess.join("workspace.yaml"), "cwd: /home/demo/repos/pace\n")?;
        fs::write(
            sess.join("events.jsonl"),
            concat!(
                r#"{"type":"session.start","timestamp":"2026-12-22T10:00:00Z","data":{"sessionId":"sess-partial","startTime":"2026-12-22T10:00:00Z","selectedModel":"gpt-5"}}"#,
                "\n",
                r#"{"type":"assistant.usage","timestamp":"2026-12-22T10:05:00Z","data":{"model":"gpt-5","inputTokens":800,"outputTokens":200}}"#,
                "\n"
            ),
        )?;

        // OTel contains: overlapping turn (1,000), extra same-day/same-model turn (1,500),
        // another model in the same session (800), and a next-day turn (600).
        let otel_dir = tmp.path().join(".copilot/otel");
        fs::create_dir_all(&otel_dir)?;
        fs::write(
            otel_dir.join("traces.jsonl"),
            concat!(
                r#"{"spanId":"sp-1","endTimeUnixNano":"1797933900000000000","attributes":{"gen_ai.conversation.id":"sess-partial","gen_ai.response.model":"gpt-5","gen_ai.usage.input_tokens":800,"gen_ai.usage.output_tokens":200}}"#,
                "\n",
                r#"{"spanId":"sp-2","endTimeUnixNano":"1797934200000000000","attributes":{"gen_ai.conversation.id":"sess-partial","gen_ai.response.model":"gpt-5","gen_ai.usage.input_tokens":1200,"gen_ai.usage.output_tokens":300}}"#,
                "\n",
                r#"{"spanId":"sp-3","endTimeUnixNano":"1797934500000000000","attributes":{"gen_ai.conversation.id":"sess-partial","gen_ai.response.model":"claude-sonnet-4-6","gen_ai.usage.input_tokens":600,"gen_ai.usage.output_tokens":200}}"#,
                "\n",
                r#"{"spanId":"sp-4","endTimeUnixNano":"1798027200000000000","attributes":{"gen_ai.conversation.id":"sess-partial","gen_ai.response.model":"gpt-5","gen_ai.usage.input_tokens":500,"gen_ai.usage.output_tokens":100}}"#,
                "\n"
            ),
        )?;

        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let snap = probe_spend(&fs_handle, &NullCommandRunner, &clock, 0, 7, None, true);
        let day_tokens = |ymd: &str| {
            snap.daily
                .iter()
                .find(|d| d.date.as_str() == ymd)
                .map_or(0, |d| d.total_tokens)
        };
        assert_eq!(day_tokens("2026-12-22"), 3_300);
        assert_eq!(day_tokens("2026-12-23"), 600);
        assert_eq!(snap.period.total_tokens, 3_900);
        assert_eq!(snap.by_project.len(), 1);
        assert_eq!(snap.by_project[0].project.as_str(), "pace");
        Ok(())
    }

    #[test]
    fn copilot_otel_sorts_by_mtime_before_cap_and_marks_partial_coverage()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_798_048_800_u64;
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let otel_dir = tmp.path().join(".copilot/otel");
        fs::create_dir_all(&otel_dir)?;

        let older_mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(now - 3_600);
        for i in 0..super::COPILOT_OTEL_MAX_FILES {
            let p = otel_dir.join(format!("a-old-{i:03}.jsonl"));
            fs::write(
                &p,
                format!(
                    r#"{{"spanId":"old-{i}","endTimeUnixNano":"1798045200000000000","attributes":{{"gen_ai.response.model":"gpt-5","gen_ai.usage.input_tokens":100,"gen_ai.usage.output_tokens":0}}}}"#
                ),
            )?;
            fs::OpenOptions::new()
                .write(true)
                .open(&p)?
                .set_modified(older_mtime)?;
        }

        let newer_mtime = std::time::UNIX_EPOCH + std::time::Duration::from_secs(now - 60);
        for i in 0..4_usize {
            let p = otel_dir.join(format!("z-newest-{i}.jsonl"));
            fs::write(
                &p,
                format!(
                    r#"{{"spanId":"new-{i}","endTimeUnixNano":"1798048700000000000","attributes":{{"gen_ai.response.model":"gpt-5","gen_ai.usage.input_tokens":10000,"gen_ai.usage.output_tokens":0}}}}"#
                ),
            )?;
            fs::OpenOptions::new()
                .write(true)
                .open(&p)?
                .set_modified(newer_mtime)?;
        }

        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let snap = probe_spend(&fs_handle, &NullCommandRunner, &clock, 0, 7, None, true);
        assert!(snap.has_partial_coverage);
        assert_eq!(snap.partial_providers, vec![ProviderId::GitHubCopilot]);
        // Newest 4 files (40,000) + 252 of the older files (25,200) = 65,200 (not 25,600).
        assert_eq!(snap.today.total_tokens, 65_200);
        Ok(())
    }

    #[test]
    fn copilot_mismatched_cache_and_reasoning_detail_does_not_double_count()
    -> Result<(), Box<dyn std::error::Error>> {
        // 2026-12-23T18:00:00Z
        let now = 1_798_048_800_u64;
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;

        // Case 1 (shutdown reconciliation): assistant.usage has unsplit input/output (10,000 / 1,000),
        // while session.shutdown splits cache_read (4,000 + 6,000) and reasoning (400 + 600) with the
        // exact same inclusive totals, followed by a second shutdown record with 5,000 extra input
        // (15,000 total: 6,000 uncached + 9,000 cache_read).
        let s_shut = tmp.path().join(".copilot/session-state/sess-shut-detail");
        fs::create_dir_all(&s_shut)?;
        fs::write(
            s_shut.join("events.jsonl"),
            concat!(
                r#"{"type":"session.start","timestamp":"2026-12-23T15:00:00Z","data":{"sessionId":"sess-shut-detail","startTime":"2026-12-23T15:00:00Z","selectedModel":"gpt-5"}}"#,
                "\n",
                r#"{"type":"assistant.usage","timestamp":"2026-12-23T15:05:00Z","data":{"model":"gpt-5","inputTokens":10000,"outputTokens":1000}}"#,
                "\n",
                r#"{"type":"session.shutdown","timestamp":"2026-12-23T15:06:00Z","data":{"sessionStartTime":1798038000000,"modelMetrics":{"gpt-5":{"usage":{"inputTokens":10000,"cacheReadTokens":6000,"outputTokens":1000,"reasoningTokens":600}}}}}"#,
                "\n",
                r#"{"type":"session.shutdown","timestamp":"2026-12-23T15:10:00Z","data":{"sessionStartTime":1798038000000,"modelMetrics":{"gpt-5":{"usage":{"inputTokens":15000,"cacheReadTokens":9000,"outputTokens":1500,"reasoningTokens":900}}}}}"#,
                "\n"
            ),
        )?;

        // Case 2 (session-state <-> OTel reconciliation, unsplit session vs split OTel):
        // session-state logs 10,000 unsplit input + 1,000 unsplit output; OTel logs 4,000 uncached +
        // 6,000 cache_read (10,000 inclusive) and 400 output + 600 reasoning (1,000 inclusive),
        // plus a second genuine turn of 2,000 uncached + 3,000 cache_read + 500 output.
        let s_otel_a = tmp.path().join(".copilot/session-state/sess-otel-unsplit");
        fs::create_dir_all(&s_otel_a)?;
        fs::write(
            s_otel_a.join("events.jsonl"),
            concat!(
                r#"{"type":"session.start","timestamp":"2026-12-23T16:00:00Z","data":{"sessionId":"sess-otel-unsplit","startTime":"2026-12-23T16:00:00Z","selectedModel":"claude-sonnet-4-6"}}"#,
                "\n",
                r#"{"type":"assistant.usage","timestamp":"2026-12-23T16:05:00Z","data":{"model":"claude-sonnet-4-6","inputTokens":10000,"outputTokens":1000}}"#,
                "\n"
            ),
        )?;

        // Case 3 (reverse direction: split session-state vs unsplit OTel):
        // session-state logs 4,000 uncached + 6,000 cache_read + 400 output + 600 reasoning (11,000 total);
        // OTel logs 10,000 unsplit input + 1,000 unsplit output (same 11,000 total).
        let s_otel_b = tmp.path().join(".copilot/session-state/sess-otel-split");
        fs::create_dir_all(&s_otel_b)?;
        fs::write(
            s_otel_b.join("events.jsonl"),
            concat!(
                r#"{"type":"session.start","timestamp":"2026-12-23T17:00:00Z","data":{"sessionId":"sess-otel-split","startTime":"2026-12-23T17:00:00Z","selectedModel":"gpt-6.2-sol"}}"#,
                "\n",
                r#"{"type":"assistant.usage","timestamp":"2026-12-23T17:05:00Z","data":{"model":"gpt-6.2-sol","inputTokens":10000,"cacheReadTokens":6000,"outputTokens":1000,"reasoningTokens":600}}"#,
                "\n"
            ),
        )?;

        let otel_dir = tmp.path().join(".copilot/otel");
        fs::create_dir_all(&otel_dir)?;
        fs::write(
            otel_dir.join("traces.jsonl"),
            concat!(
                r#"{"spanId":"sp-a1","endTimeUnixNano":"1798041900000000000","attributes":{"gen_ai.conversation.id":"sess-otel-unsplit","gen_ai.response.model":"claude-sonnet-4-6","gen_ai.usage.input_tokens":10000,"gen_ai.usage.cache_read.input_tokens":6000,"gen_ai.usage.output_tokens":1000,"gen_ai.usage.reasoning_tokens":600}}"#,
                "\n",
                r#"{"spanId":"sp-a2","endTimeUnixNano":"1798042000000000000","attributes":{"gen_ai.conversation.id":"sess-otel-unsplit","gen_ai.response.model":"claude-sonnet-4-6","gen_ai.usage.input_tokens":5000,"gen_ai.usage.cache_read.input_tokens":3000,"gen_ai.usage.output_tokens":500}}"#,
                "\n",
                r#"{"spanId":"sp-b1","endTimeUnixNano":"1798045500000000000","attributes":{"gen_ai.conversation.id":"sess-otel-split","gen_ai.response.model":"gpt-6.2-sol","gen_ai.usage.input_tokens":10000,"gen_ai.usage.output_tokens":1000}}"#,
                "\n"
            ),
        )?;

        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let snap = probe_spend(&fs_handle, &NullCommandRunner, &clock, 0, 7, None, true);
        let model_tokens = |model: &str| {
            snap.by_model
                .iter()
                .find(|m| m.model.as_str() == model)
                .map_or(0, |m| m.total_tokens)
        };
        // Case 1: 15,000 input + 1,500 output = 16,500 (not 26,400).
        assert_eq!(model_tokens("gpt-5"), 16_500);
        // Case 2: 11,000 (first turn) + 5,500 (second OTel turn) = 16,500 (not 23,100).
        assert_eq!(model_tokens("claude-sonnet-4-6"), 16_500);
        // Case 3: 11,000 (not 17,600).
        assert_eq!(model_tokens("gpt-6.2-sol"), 11_000);
        assert_eq!(snap.today.total_tokens, 44_000);
        Ok(())
    }

    #[test]
    fn copilot_overnight_shutdown_only_reconciles_against_otel_across_run_interval()
    -> Result<(), Box<dyn std::error::Error>> {
        // 2026-12-23T18:00:00Z
        let now = 1_798_048_800_u64;
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let cache_dir = tmp.path().join(".cache");

        // Run A (full OTel coverage across midnight):
        // session.start 2026-12-22T23:50:00Z (1797983400), shutdown 2026-12-23T00:10:00Z (1797984600),
        // shutdown-only total = 12,000 input + 3,000 output = 15,000.
        // OTel has turn 1 on 2026-12-22 (10,000) and turn 2 on 2026-12-23 (5,000).
        let s_full = tmp
            .path()
            .join(".copilot/session-state/sess-overnight-full");
        fs::create_dir_all(&s_full)?;
        fs::write(
            s_full.join("workspace.yaml"),
            "cwd: /home/demo/repos/pace\n",
        )?;
        fs::write(
            s_full.join("events.jsonl"),
            concat!(
                r#"{"type":"session.start","timestamp":"2026-12-22T23:50:00Z","data":{"sessionId":"sess-overnight-full","startTime":"2026-12-22T23:50:00Z","selectedModel":"gpt-5"}}"#,
                "\n",
                r#"{"type":"session.shutdown","timestamp":"2026-12-23T00:10:00Z","data":{"sessionStartTime":1797983400000,"modelMetrics":{"gpt-5":{"usage":{"inputTokens":12000,"outputTokens":3000}}}}}"#,
                "\n"
            ),
        )?;

        // Run B (partial OTel coverage across midnight + unrelated later resumed run on 2026-12-23):
        // Overnight run: 2026-12-22T23:40:00Z (1797982800) -> 2026-12-23T00:20:00Z (1797985200),
        // shutdown-only total = 15,000 (12,000 input + 3,000 output).
        // OTel only captured pre-midnight span (10,000 on 2026-12-22); remaining 5,000 must stay on 2026-12-23.
        // Later OTel span at 2026-12-23T14:00:00Z (4,000) is outside `[23:40, 00:20]` and must NOT cancel the 5,000 residual.
        let s_part = tmp
            .path()
            .join(".copilot/session-state/sess-overnight-partial");
        fs::create_dir_all(&s_part)?;
        fs::write(
            s_part.join("workspace.yaml"),
            "cwd: /home/demo/repos/pace\n",
        )?;
        fs::write(
            s_part.join("events.jsonl"),
            concat!(
                r#"{"type":"session.start","timestamp":"2026-12-22T23:40:00Z","data":{"sessionId":"sess-overnight-partial","startTime":"2026-12-22T23:40:00Z","selectedModel":"claude-sonnet-4-6"}}"#,
                "\n",
                r#"{"type":"session.shutdown","timestamp":"2026-12-23T00:20:00Z","data":{"sessionStartTime":1797982800000,"modelMetrics":{"claude-sonnet-4-6":{"usage":{"inputTokens":12000,"outputTokens":3000}}}}}"#,
                "\n"
            ),
        )?;

        let otel_dir = tmp.path().join(".copilot/otel");
        fs::create_dir_all(&otel_dir)?;
        fs::write(
            otel_dir.join("traces.jsonl"),
            concat!(
                // Full-coverage session: pre-midnight 10,000 (23:55Z) + post-midnight 5,000 (00:05Z)
                r#"{"spanId":"ov-full-1","endTimeUnixNano":"1797983700000000000","attributes":{"gen_ai.conversation.id":"sess-overnight-full","gen_ai.response.model":"gpt-5","gen_ai.usage.input_tokens":8000,"gen_ai.usage.cache_read.input_tokens":5000,"gen_ai.usage.output_tokens":2000}}"#,
                "\n",
                r#"{"spanId":"ov-full-2","endTimeUnixNano":"1797984300000000000","attributes":{"gen_ai.conversation.id":"sess-overnight-full","gen_ai.response.model":"gpt-5","gen_ai.usage.input_tokens":4000,"gen_ai.usage.output_tokens":1000}}"#,
                "\n",
                // Partial-coverage session: pre-midnight 10,000 (23:50Z) + outside-run-window 4,000 (14:00Z)
                r#"{"spanId":"ov-part-1","endTimeUnixNano":"1797983400000000000","attributes":{"gen_ai.conversation.id":"sess-overnight-partial","gen_ai.response.model":"claude-sonnet-4-6","gen_ai.usage.input_tokens":8000,"gen_ai.usage.output_tokens":2000}}"#,
                "\n",
                r#"{"spanId":"ov-part-later","endTimeUnixNano":"1798034400000000000","attributes":{"gen_ai.conversation.id":"sess-overnight-partial","gen_ai.response.model":"claude-sonnet-4-6","gen_ai.usage.input_tokens":3200,"gen_ai.usage.output_tokens":800}}"#,
                "\n"
            ),
        )?;

        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let snap = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache_dir),
            false,
        );
        let day_tokens = |ymd: &str| {
            snap.daily
                .iter()
                .find(|d| d.date.as_str() == ymd)
                .map_or(0, |d| d.total_tokens)
        };
        let model_tokens = |model: &str| {
            snap.by_model
                .iter()
                .find(|m| m.model.as_str() == model)
                .map_or(0, |m| m.total_tokens)
        };
        // 2026-12-22: 10,000 (full pre-midnight) + 10,000 (partial pre-midnight) = 20,000
        assert_eq!(day_tokens("2026-12-22"), 20_000);
        // 2026-12-23: 5,000 (full post-midnight OTel) + 5,000 (partial shutdown residual) + 4,000 (later run OTel) = 14,000
        assert_eq!(day_tokens("2026-12-23"), 14_000);
        assert_eq!(model_tokens("gpt-5"), 15_000);
        assert_eq!(model_tokens("claude-sonnet-4-6"), 19_000);
        assert_eq!(snap.period.total_tokens, 34_000);
        assert_eq!(snap.by_project.len(), 1);
        assert_eq!(snap.by_project[0].project.as_str(), "pace");

        // Warm ledger cache hit must produce identical daily and period totals.
        let warm = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache_dir),
            false,
        );
        assert_eq!(warm.period.total_tokens, 34_000);
        assert_eq!(warm.today.total_tokens, 14_000);
        Ok(())
    }

    #[test]
    fn copilot_otel_skips_parent_invoke_agent_totals_and_counts_chat_children_once()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::TempDir::new()?;
        let cache_dir = tmp.path().join("cache");
        let now = 1_798_034_400;
        let clock = VirtualClock::new(now);
        let otel_dir = tmp.path().join(".copilot/otel");
        fs::create_dir_all(&otel_dir)?;
        fs::write(
            otel_dir.join("traces.jsonl"),
            concat!(
                // Parent invoke_agent span holding summed totals of both child chat spans (must be skipped).
                r#"{"spanId":"parent-1","name":"invoke_agent copilot","endTimeUnixNano":"1798034390000000000","attributes":{"gen_ai.operation.name":"invoke_agent","gen_ai.conversation.id":"sess-agent","gen_ai.response.model":"gpt-5","gen_ai.usage.input_tokens":15000,"gen_ai.usage.output_tokens":3500}}"#,
                "\n",
                // Tool execution span (must be skipped).
                r#"{"spanId":"tool-1","name":"execute_tool read_file","endTimeUnixNano":"1798034385000000000","attributes":{"gen_ai.operation.name":"execute_tool","gen_ai.conversation.id":"sess-agent","gen_ai.response.model":"gpt-5","gen_ai.usage.input_tokens":999,"gen_ai.usage.output_tokens":1}}"#,
                "\n",
                // Child chat span 1 with cache_write and reasoning aliases.
                r#"{"spanId":"child-1","name":"chat gpt-5","endTimeUnixNano":"1798034380000000000","attributes":{"gen_ai.operation.name":"chat","gen_ai.conversation.id":"sess-agent","gen_ai.response.model":"gpt-5","gen_ai.usage.input_tokens":10000,"gen_ai.usage.cache_write.input_tokens":2000,"gen_ai.usage.output_tokens":2000,"gen_ai.usage.reasoning.output_tokens":500}}"#,
                "\n",
                // Child chat span 2.
                r#"{"spanId":"child-2","name":"chat gpt-5","endTimeUnixNano":"1798034382000000000","attributes":{"gen_ai.operation.name":"chat","gen_ai.conversation.id":"sess-agent","gen_ai.response.model":"gpt-5","gen_ai.usage.input_tokens":5000,"gen_ai.usage.output_tokens":1500}}"#,
                "\n",
                // Bare span without operation name (must still be counted).
                r#"{"spanId":"bare-1","endTimeUnixNano":"1798034383000000000","attributes":{"gen_ai.conversation.id":"sess-bare","gen_ai.response.model":"gpt-5","gen_ai.usage.input_tokens":1000,"gen_ai.usage.output_tokens":200}}"#,
                "\n"
            ),
        )?;

        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let snap = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache_dir),
            false,
        );
        // child-1: 10,000 input (includes 2,000 cache_write) + 2,000 output (includes 500 reasoning) = 12,000
        // child-2: 5,000 input + 1,500 output = 6,500
        // bare-1:  1,000 input + 200 output = 1,200
        // Total = 19,700 (parent 18,500 and execute_tool 1,000 excluded).
        assert_eq!(snap.period.total_tokens, 19_700);
        assert_eq!(snap.period.tokens.cache_write, 2_000);
        assert_eq!(snap.period.tokens.reasoning, 500);
        Ok(())
    }

    #[test]
    fn copilot_recent_tokens_per_min_reconciles_sessions_and_otel_across_cache_and_idle()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_798_048_800_u64; // 2026-12-23T18:00:00Z
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let cache_dir = tmp.path().join(".cache");

        // assistant.usage at 17:58Z (10,000) + shutdown residual at 17:59Z (15,000 total -> 5,000 residual)
        // + older run at 17:45Z (20,000, outside 5m window).
        let sess = tmp.path().join(".copilot/session-state/sess-rate");
        fs::create_dir_all(&sess)?;
        fs::write(
            sess.join("events.jsonl"),
            concat!(
                r#"{"type":"session.start","timestamp":"2026-12-23T17:44:00Z","data":{"sessionId":"sess-rate","startTime":"2026-12-23T17:44:00Z","selectedModel":"gpt-5"}}"#,
                "\n",
                r#"{"type":"assistant.usage","timestamp":"2026-12-23T17:45:00Z","data":{"model":"gpt-5","inputTokens":16000,"outputTokens":4000}}"#,
                "\n",
                r#"{"type":"session.shutdown","timestamp":"2026-12-23T17:46:00Z","data":{"sessionStartTime":1798047840000,"modelMetrics":{"gpt-5":{"usage":{"inputTokens":16000,"outputTokens":4000}}}}}"#,
                "\n",
                r#"{"type":"session.resume","timestamp":"2026-12-23T17:57:00Z","data":{"sessionId":"sess-rate","resumeTime":"2026-12-23T17:57:00Z","selectedModel":"gpt-5"}}"#,
                "\n",
                r#"{"type":"assistant.usage","timestamp":"2026-12-23T17:58:00Z","data":{"model":"gpt-5","inputTokens":8000,"outputTokens":2000}}"#,
                "\n",
                r#"{"type":"session.shutdown","timestamp":"2026-12-23T17:59:00Z","data":{"sessionStartTime":1798048620000,"modelMetrics":{"gpt-5":{"usage":{"inputTokens":12000,"outputTokens":3000}}}}}"#,
                "\n"
            ),
        )?;

        // OTel has: duplicate of 17:58Z turn (10,000 -> reconciled to 0), extra turn inside
        // the resumed run window (3,000 -> deducted from the 5,000 shutdown residual), and
        // an independent recent span on another session (5,000).
        // Net trailing 5m tokens = 10,000 + 3,000 + 2,000 + 5,000 = 20,000 -> 4,000 tok/min.
        let otel_dir = tmp.path().join(".copilot/otel");
        fs::create_dir_all(&otel_dir)?;
        fs::write(
            otel_dir.join("traces.jsonl"),
            concat!(
                r#"{"spanId":"dup-rate","endTimeUnixNano":"1798048680000000000","attributes":{"gen_ai.conversation.id":"sess-rate","gen_ai.response.model":"gpt-5","gen_ai.usage.input_tokens":8000,"gen_ai.usage.output_tokens":2000}}"#,
                "\n",
                r#"{"spanId":"extra-rate","endTimeUnixNano":"1798048710000000000","attributes":{"gen_ai.conversation.id":"sess-rate","gen_ai.response.model":"gpt-5","gen_ai.usage.input_tokens":2400,"gen_ai.usage.output_tokens":600}}"#,
                "\n",
                r#"{"spanId":"other-rate","endTimeUnixNano":"1798048750000000000","attributes":{"gen_ai.conversation.id":"sess-other","gen_ai.response.model":"gpt-5","gen_ai.usage.input_tokens":4000,"gen_ai.usage.output_tokens":1000}}"#,
                "\n"
            ),
        )?;

        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let cold = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache_dir),
            false,
        );
        assert_eq!(cold.today.total_tokens, 40_000);
        assert_eq!(cold.recent_tokens_per_min, Some(4_000));

        let warm = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache_dir),
            false,
        );
        assert_eq!(warm.recent_tokens_per_min, Some(4_000));

        let idle_clock = VirtualClock::new(now + 360);
        let idle = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &idle_clock,
            0,
            7,
            Some(&cache_dir),
            false,
        );
        assert_eq!(idle.recent_tokens_per_min, None);
        Ok(())
    }

    fn seed_recent_rate_fixture(root: &Path, now: u64) -> Result<(), Box<dyn std::error::Error>> {
        let claude_dir = root.join(".claude/projects/-src-pace");
        fs::create_dir_all(&claude_dir)?;
        fs::write(
            claude_dir.join("sess.jsonl"),
            concat!(
                r#"{"timestamp":"2026-12-20T11:50:00Z","cwd":"/src/pace","message":{"id":"m_old","model":"claude-sonnet-4-6","usage":{"input_tokens":50000,"output_tokens":5000,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}"#,
                "\n",
                r#"{"timestamp":"2026-12-20T11:58:00Z","cwd":"/src/pace","message":{"id":"m_recent","model":"claude-sonnet-4-6","usage":{"input_tokens":6000,"output_tokens":1000,"cache_read_input_tokens":2000,"cache_creation_input_tokens":1000}}}"#,
                "\n"
            ),
        )?;

        let codex_dir = root.join(".codex/sessions/2026/12/20");
        fs::create_dir_all(&codex_dir)?;
        fs::write(
            codex_dir.join("rollout-rate.jsonl"),
            concat!(
                r#"{"type":"session_meta","timestamp":"2026-12-20T11:49:00Z","payload":{"id":"codex-rate-1","cwd":"/src/pace"}}"#,
                "\n",
                r#"{"type":"turn_context","timestamp":"2026-12-20T11:49:05Z","payload":{"model":"gpt-5.4"}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-12-20T11:50:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":800,"cached_input_tokens":0,"output_tokens":200,"reasoning_output_tokens":0}}}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-12-20T11:59:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":4800,"cached_input_tokens":2000,"output_tokens":1200,"reasoning_output_tokens":400}}}}"#,
                "\n"
            ),
        )?;

        let agy_dir = root.join(".gemini/antigravity-cli/brain/conv-rate/.system_generated/logs");
        fs::create_dir_all(&agy_dir)?;
        fs::write(
            agy_dir.join("transcript.jsonl"),
            concat!(
                r#"{"created_at":"2026-12-20T11:57:00Z","model":"gemini-4-neon","input_tokens":10000,"cache_read_tokens":4000,"output_tokens":1000}"#,
                "\n"
            ),
        )?;

        let grok_dir = root.join(".grok/sessions/ws/sess-rate");
        fs::create_dir_all(&grok_dir)?;
        fs::write(
            grok_dir.join("summary.json"),
            r#"{"info":{"cwd":"/src/pace"}}"#,
        )?;
        fs::write(
            grok_dir.join("updates.jsonl"),
            format!(
                concat!(
                    r#"{{"timestamp":{t_old},"params":{{"update":{{"sessionUpdate":"turn_completed","prompt_id":"p1","usage":{{"modelUsage":{{"grok-4.7-build":{{"inputTokens":1500,"outputTokens":500,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":200000}}}}}}}}}}}}"#,
                    "\n",
                    r#"{{"timestamp":{t_delay},"params":{{"update":{{"sessionUpdate":"usage_update","usage":{{"modelUsage":{{"grok-4.7-build":{{"inputTokens":1500,"outputTokens":500,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":200000}}}}}}}}}}}}"#,
                    "\n",
                    r#"{{"timestamp":{t_rec},"params":{{"update":{{"sessionUpdate":"turn_completed","prompt_id":"p2","usage":{{"modelUsage":{{"grok-4.7-build":{{"inputTokens":4000,"outputTokens":1000,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":500000}}}}}}}}}}}}"#,
                    "\n",
                    r#"{{"timestamp":{t_rec},"params":{{"update":{{"sessionUpdate":"usage_update","usage":{{"modelUsage":{{"grok-4.7-build":{{"inputTokens":5500,"outputTokens":1500,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"costUsdTicks":700000}}}}}}}}}}}}"#,
                    "\n"
                ),
                t_old = now - 600,
                t_delay = now - 120,
                t_rec = now - 60,
            ),
        )?;
        Ok(())
    }

    #[test]
    fn recent_tokens_per_min_tracks_trailing_5m_across_providers_and_warm_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000_u64; // 2026-12-20T12:00:00Z
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        seed_recent_rate_fixture(tmp.path(), now)?;

        let fs_adapter = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let clock = VirtualClock::new(now);
        // Cold scan: recent = 10_000 (Claude) + 5_000 (Codex) + 15_000 (Agy) + 5_000 (Grok) = 35_000 -> 7_000 tok/min
        let cold = probe_spend(
            &fs_adapter,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache_root),
            false,
        );
        assert_eq!(cold.recent_tokens_per_min, Some(7_000));
        let today_bucket = cold.daily.last().ok_or("missing today bucket")?;
        assert_eq!(today_bucket.tokens.total(), today_bucket.total_tokens);
        assert_eq!(today_bucket.tokens, cold.today.tokens);
        assert_eq!(today_bucket.tokens.reasoning, 400);
        assert_eq!(today_bucket.tokens.cache_write, 1_000);

        let warm = probe_spend(
            &fs_adapter,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache_root),
            false,
        );
        assert_eq!(warm.recent_tokens_per_min, Some(7_000));

        let idle_clock = VirtualClock::new(now + 360);
        let idle = probe_spend(
            &fs_adapter,
            &NullCommandRunner,
            &idle_clock,
            0,
            7,
            Some(&cache_root),
            false,
        );
        assert_eq!(idle.recent_tokens_per_min, None);
        Ok(())
    }

    #[test]
    fn copilot_shutdown_only_recent_rate_prorates_long_runs_and_skips_unknown_start()
    -> Result<(), Box<dyn std::error::Error>> {
        // 2026-12-23T18:00:00Z
        let now = 1_798_048_800_u64;
        let tmp = TempDir::new()?;
        let cache_dir = tmp.path().join(".cache");

        // 60-minute shutdown-only session (17:00Z -> 18:00Z) with 60,000 total tokens.
        let sess = tmp.path().join(".copilot/session-state/sess-long-shutdown");
        fs::create_dir_all(&sess)?;
        fs::write(
            sess.join("events.jsonl"),
            concat!(
                r#"{"type":"session.start","timestamp":"2026-12-23T17:00:00Z","data":{"sessionId":"sess-long-shutdown","startTime":"2026-12-23T17:00:00Z","selectedModel":"gpt-5"}}"#,
                "\n",
                r#"{"type":"session.shutdown","timestamp":"2026-12-23T18:00:00Z","data":{"sessionStartTime":1798045200000,"modelMetrics":{"gpt-5":{"usage":{"inputTokens":48000,"outputTokens":12000}}}}}"#,
                "\n"
            ),
        )?;

        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let cold = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &VirtualClock::new(now),
            0,
            7,
            Some(&cache_dir),
            false,
        );
        assert_eq!(cold.today.total_tokens, 60_000);
        // 5m overlap / 60m duration = 5,000 tokens -> 1,000 tok/min (not 12,000).
        assert_eq!(cold.recent_tokens_per_min, Some(1_000));

        let warm = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &VirtualClock::new(now),
            0,
            7,
            Some(&cache_dir),
            false,
        );
        assert_eq!(warm.recent_tokens_per_min, Some(1_000));

        // 2m after shutdown: 3m overlap / 60m duration = 3,000 tokens -> 600 tok/min.
        let later = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &VirtualClock::new(now + 120),
            0,
            7,
            Some(&cache_dir),
            false,
        );
        assert_eq!(later.recent_tokens_per_min, Some(600));

        // 5m after shutdown: 0m overlap -> idle.
        let idle = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &VirtualClock::new(now + 300),
            0,
            7,
            Some(&cache_dir),
            false,
        );
        assert_eq!(idle.recent_tokens_per_min, None);

        // Shutdown-only session with unknown start time keeps daily totals but skips 5m rate.
        let unknown_tmp = TempDir::new()?;
        let unknown_sess = unknown_tmp
            .path()
            .join(".copilot/session-state/sess-no-start");
        fs::create_dir_all(&unknown_sess)?;
        fs::write(
            unknown_sess.join("events.jsonl"),
            concat!(
                r#"{"type":"session.shutdown","timestamp":"2026-12-23T17:59:00Z","data":{"modelMetrics":{"gpt-5":{"usage":{"inputTokens":20000,"outputTokens":5000}}}}}"#,
                "\n"
            ),
        )?;
        let unknown_fs =
            RealFileSystem::with_home(unknown_tmp.path().to_string_lossy().into_owned());
        let unknown_snap = probe_spend(
            &unknown_fs,
            &NullCommandRunner,
            &VirtualClock::new(now),
            0,
            7,
            None,
            true,
        );
        assert_eq!(unknown_snap.today.total_tokens, 25_000);
        assert_eq!(unknown_snap.recent_tokens_per_min, None);
        Ok(())
    }

    fn seed_sessionless_otel_fixture(root: &Path) -> Result<(), Box<dyn std::error::Error>> {
        // Case A: session with assistant.usage at 17:05:00Z (10,000 gpt-5, cwd /src/pace).
        let sess_usage = root.join(".copilot/session-state/sess-usage");
        fs::create_dir_all(&sess_usage)?;
        fs::write(sess_usage.join("workspace.yaml"), "cwd: /src/pace\n")?;
        fs::write(
            sess_usage.join("events.jsonl"),
            concat!(
                r#"{"type":"session.start","timestamp":"2026-12-23T17:00:00Z","data":{"sessionId":"sess-usage","startTime":"2026-12-23T17:00:00Z","selectedModel":"gpt-5"}}"#,
                "\n",
                r#"{"type":"assistant.usage","timestamp":"2026-12-23T17:05:00Z","data":{"model":"gpt-5","inputTokens":8000,"outputTokens":2000}}"#,
                "\n"
            ),
        )?;

        // Case B: overnight shutdown-only session [2026-12-22T23:50Z, 2026-12-23T00:10Z] (12,000 claude-sonnet-4-6, cwd /src/alpha).
        let sess_shut = root.join(".copilot/session-state/sess-alpha-shut");
        fs::create_dir_all(&sess_shut)?;
        fs::write(sess_shut.join("workspace.yaml"), "cwd: /src/alpha\n")?;
        fs::write(
            sess_shut.join("events.jsonl"),
            concat!(
                r#"{"type":"session.start","timestamp":"2026-12-22T23:50:00Z","data":{"sessionId":"sess-alpha-shut","startTime":"2026-12-22T23:50:00Z","selectedModel":"claude-sonnet-4-6"}}"#,
                "\n",
                r#"{"type":"session.shutdown","timestamp":"2026-12-23T00:10:00Z","data":{"sessionStartTime":1797983400000,"modelMetrics":{"claude-sonnet-4-6":{"usage":{"inputTokens":9600,"outputTokens":2400}}}}}"#,
                "\n"
            ),
        )?;

        // Case C: session matched via OTLP resource.attributes (no span-level session ID or cwd).
        let sess_res = root.join(".copilot/session-state/sess-resource");
        fs::create_dir_all(&sess_res)?;
        fs::write(
            sess_res.join("events.jsonl"),
            concat!(
                r#"{"type":"session.start","timestamp":"2026-12-23T16:00:00Z","data":{"sessionId":"sess-resource","startTime":"2026-12-23T16:00:00Z","selectedModel":"gpt-6.2-sol"}}"#,
                "\n",
                r#"{"type":"assistant.usage","timestamp":"2026-12-23T16:05:00Z","data":{"model":"gpt-6.2-sol","inputTokens":4000,"outputTokens":1000}}"#,
                "\n"
            ),
        )?;

        let otel_dir = root.join(".copilot/otel");
        fs::create_dir_all(&otel_dir)?;
        fs::write(
            otel_dir.join("traces.jsonl"),
            concat!(
                // Case A duplicate (sessionless, +5s from 17:05:00Z = 1798045505).
                r#"{"spanId":"anon-dup-a","endTimeUnixNano":"1798045505000000000","attributes":{"gen_ai.response.model":"gpt-5","gen_ai.usage.input_tokens":8000,"gen_ai.usage.output_tokens":2000}}"#,
                "\n",
                // Case A unrelated project at +10s (must be preserved).
                r#"{"spanId":"anon-other-proj","endTimeUnixNano":"1798045510000000000","attributes":{"cwd":"/src/other-app","gen_ai.response.model":"gpt-5","gen_ai.usage.input_tokens":2400,"gen_ai.usage.output_tokens":600}}"#,
                "\n",
                // Case A unrelated timestamp outside 120s window (17:30:00Z = 1798047000, must be preserved).
                r#"{"spanId":"anon-outside","endTimeUnixNano":"1798047000000000000","attributes":{"gen_ai.response.model":"gpt-5","gen_ai.usage.input_tokens":1600,"gen_ai.usage.output_tokens":400}}"#,
                "\n",
                // Case B sessionless span inside overnight shutdown run (2026-12-22T23:55Z = 1797983700).
                r#"{"spanId":"anon-overnight-b","endTimeUnixNano":"1797983700000000000","attributes":{"gen_ai.response.model":"claude-sonnet-4-6","gen_ai.usage.input_tokens":6400,"gen_ai.usage.output_tokens":1600}}"#,
                "\n",
                // Case C OTLP resourceSpans with session ID + cwd only in resource.attributes.
                r#"{"resourceSpans":[{"resource":{"attributes":[{"key":"gen_ai.conversation.id","value":{"stringValue":"sess-resource"}},{"key":"cwd","value":{"stringValue":"/src/res-proj"}}]},"scopeSpans":[{"spans":[{"spanId":"res-dup-c","endTimeUnixNano":"1798041900000000000","attributes":[{"key":"gen_ai.response.model","value":{"stringValue":"gpt-6.2-sol"}},{"key":"gen_ai.usage.input_tokens","value":{"intValue":"4000"}},{"key":"gen_ai.usage.output_tokens","value":{"intValue":"1000"}}]},{"spanId":"res-extra-c","endTimeUnixNano":"1798041960000000000","attributes":[{"key":"gen_ai.response.model","value":{"stringValue":"gpt-6.2-sol"}},{"key":"gen_ai.usage.input_tokens","value":{"intValue":"800"}},{"key":"gen_ai.usage.output_tokens","value":{"intValue":"200"}}]}]}]}]}"#,
                "\n"
            ),
        )?;
        Ok(())
    }

    #[test]
    fn copilot_sessionless_otel_reconciles_against_session_usage_shutdown_and_resource_attrs()
    -> Result<(), Box<dyn std::error::Error>> {
        // 2026-12-23T18:00:00Z
        let now = 1_798_048_800_u64;
        let clock = VirtualClock::new(now);
        let tmp = TempDir::new()?;
        let cache_dir = tmp.path().join(".cache");
        seed_sessionless_otel_fixture(tmp.path())?;

        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let cold = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache_dir),
            false,
        );
        let day_tokens = |snap: &pace_core::SpendSnapshot, ymd: &str| {
            snap.daily
                .iter()
                .find(|d| d.date.as_str() == ymd)
                .map_or(0, |d| d.total_tokens)
        };
        let proj_tokens = |snap: &pace_core::SpendSnapshot, name: &str| {
            snap.by_project
                .iter()
                .find(|p| p.project.as_str() == name)
                .map_or(0, |p| p.total_tokens)
        };
        let model_tokens = |snap: &pace_core::SpendSnapshot, name: &str| {
            snap.by_model
                .iter()
                .find(|m| m.model.as_str() == name)
                .map_or(0, |m| m.total_tokens)
        };

        // Case A: 10,000 + 3,000 + 2,000 = 15,000 (anon-dup-a reconciled to 0).
        assert_eq!(model_tokens(&cold, "gpt-5"), 15_000);
        // Case B: Dec 22 = 8,000 (inherited alpha), Dec 23 = 4,000 residual -> 12,000 total.
        assert_eq!(model_tokens(&cold, "claude-sonnet-4-6"), 12_000);
        assert_eq!(day_tokens(&cold, "2026-12-22"), 8_000);
        assert_eq!(proj_tokens(&cold, "alpha"), 12_000);
        // Case C: 5,000 + 1,000 extra = 6,000 (res-dup-c reconciled to 0, res-extra-c attributed to res-proj).
        assert_eq!(model_tokens(&cold, "gpt-6.2-sol"), 6_000);
        assert_eq!(proj_tokens(&cold, "res-proj"), 1_000);
        assert_eq!(cold.period.total_tokens, 33_000);
        assert_eq!(day_tokens(&cold, "2026-12-23"), 25_000);

        // Warm ledger cache returns identical totals.
        let warm = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache_dir),
            false,
        );
        assert_eq!(warm.period.total_tokens, 33_000);
        assert_eq!(day_tokens(&warm, "2026-12-22"), 8_000);
        assert_eq!(proj_tokens(&warm, "alpha"), 12_000);
        Ok(())
    }

    #[test]
    fn tier_a_helpers_migration_tz_reprojection_and_burn_expiry_hold()
    -> Result<(), Box<dyn std::error::Error>> {
        // N1: implausible integer/ms timestamps are rejected; N2: `-0.0` normalizes to zero.
        assert_eq!(
            super::parse_json_timestamp_unix(&serde_json::json!(1_765_000_000_000_u64)),
            None
        );
        assert_eq!(
            super::parse_json_timestamp_unix(&serde_json::json!(4_102_444_800_u64)),
            Some(4_102_444_800)
        );
        assert_eq!(
            super::parse_json_timestamp_unix(&serde_json::json!(4_102_444_801_u64)),
            None
        );
        assert!(super::parse_nonneg_cost_raw("-0.0").is_some_and(|d| d.is_zero()));
        assert!(super::parse_nonneg_cost_raw("-0").is_some_and(|d| d.is_zero()));
        assert!(super::parse_nonneg_cost_raw("-0.01").is_none());

        // v22 -> v23 migration preserves existing ledger entries and defaults new fields.
        let tmp = TempDir::new()?;
        let home = tmp.path();
        let cache_dir = home.join(".cache");
        let ledger_path = cache_dir.join("pace").join(super::LEDGER_CACHE_FILE);
        let export_dir = home.join(".aider");
        fs::create_dir_all(&export_dir)?;
        let ts = 1_765_065_000_u64; // 2025-12-06T23:50:00Z
        fs::write(
            export_dir.join("analytics.jsonl"),
            format!(
                r#"{{"event":"message_send","time":{ts},"properties":{{"main_model":"gpt-4o","prompt_tokens":1000,"completion_tokens":500,"cost":0.5}}}}"#
            ),
        )?;
        let fs_handle = RealFileSystem::with_home(home.to_string_lossy().into_owned());
        let clock_active = VirtualClock::new(ts + 60);
        let active = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock_active,
            0,
            7,
            Some(&cache_dir),
            false,
        );
        assert_eq!(active.recent_tokens_per_min, Some(300));

        // Genuine retained-cache v22 migration: prune live file, strip `extra_events`,
        // rewrite version to 22, and confirm retained `entries` survive upgrade to v24.
        let mut ledger_val: serde_json::Value = serde_json::from_slice(&fs::read(&ledger_path)?)?;
        let obj = ledger_val.as_object_mut().ok_or("ledger obj")?;
        obj.insert("version".to_owned(), serde_json::Value::from(22));
        if let Some(files) = obj
            .get_mut("files")
            .and_then(serde_json::Value::as_object_mut)
        {
            for entry in files
                .values_mut()
                .filter_map(serde_json::Value::as_object_mut)
            {
                entry.remove("extra_events");
            }
        }
        fs::remove_file(export_dir.join("analytics.jsonl"))?;
        fs::write(&ledger_path, serde_json::to_vec(&ledger_val)?)?;
        let clock_expired = VirtualClock::new(ts + 301);
        let migrated = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock_expired,
            0,
            7,
            Some(&cache_dir),
            false,
        );
        assert_eq!(migrated.today.total_tokens, 1_500);
        assert_eq!(migrated.recent_tokens_per_min, None);
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(&ledger_path)?)?;
        assert_eq!(
            saved.get("version").and_then(serde_json::Value::as_u64),
            Some(u64::from(super::LEDGER_CACHE_VERSION))
        );
        Ok(())
    }

    #[test]
    fn tier_a_retained_tz_v23_rebuild_and_live_secondary_precedence_hold()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let home = tmp.path();
        let cache_dir = home.join(".cache");
        let ledger_path = cache_dir.join("pace").join(super::LEDGER_CACHE_FILE);
        let export_dir = home.join(".aider");
        fs::create_dir_all(&export_dir)?;
        let ts = 1_765_065_000_u64; // 2025-12-06T23:50:00Z
        let fs_handle = RealFileSystem::with_home(home.to_string_lossy().into_owned());
        let clock_active = VirtualClock::new(ts + 60);
        let clock_expired = VirtualClock::new(ts + 301);

        // Genuine retained-cache Tier A timezone reprojection (live file deleted after v24 seed).
        fs::write(
            export_dir.join("analytics.jsonl"),
            format!(
                r#"{{"event":"message_send","time":{ts},"properties":{{"main_model":"gpt-4o","prompt_tokens":1000,"completion_tokens":500,"cost":0.5}}}}"#
            ),
        )?;
        let _ = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock_active,
            0,
            7,
            Some(&cache_dir),
            false,
        );
        fs::remove_file(export_dir.join("analytics.jsonl"))?;
        let tz_plus2 = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock_expired,
            7_200,
            7,
            Some(&cache_dir),
            false,
        );
        assert_eq!(tz_plus2.recent_tokens_per_min, None);
        assert_eq!(tz_plus2.today_date, "2025-12-07");
        assert_eq!(tz_plus2.today.total_tokens, 1_500);

        // Stale v23 cache MUST rebuild from disk (even when mtime+size match cached Cursor entry).
        let cursor_dir = cache_dir.join("pace");
        fs::create_dir_all(&cursor_dir)?;
        let cursor_file = cursor_dir.join("cursor-usage.jsonl");
        fs::write(
            &cursor_file,
            format!(r#"{{"timestamp":{ts},"model":"claude-sonnet-4","cache_read_tokens":4000}}"#),
        )?;
        let _ = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock_expired,
            7_200,
            7,
            Some(&cache_dir),
            false,
        );
        let mut stale_v23: serde_json::Value = serde_json::from_slice(&fs::read(&ledger_path)?)?;
        let stale_obj = stale_v23.as_object_mut().ok_or("v23 obj")?;
        stale_obj.insert("version".to_owned(), serde_json::Value::from(23));
        if let Some(files) = stale_obj
            .get_mut("files")
            .and_then(serde_json::Value::as_object_mut)
        {
            for (k, entry) in files {
                if k.ends_with("cursor-usage.jsonl")
                    && let Some(evs) = entry
                        .get_mut("extra_events")
                        .and_then(serde_json::Value::as_array_mut)
                    && let Some(toks) = evs
                        .first_mut()
                        .and_then(|e| e.get_mut("tokens"))
                        .and_then(serde_json::Value::as_object_mut)
                {
                    toks.insert("cache_read".to_owned(), serde_json::Value::from(999_999));
                }
            }
        }
        fs::write(&ledger_path, serde_json::to_vec(&stale_v23)?)?;
        let rebuilt = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock_expired,
            7_200,
            7,
            Some(&cache_dir),
            false,
        );
        let cursor_rebuilt = rebuilt
            .by_provider
            .iter()
            .find(|p| p.provider_id == ProviderId::Cursor)
            .ok_or("missing rebuilt cursor")?;
        assert_eq!(cursor_rebuilt.today_tokens, 4_000);
        Ok(())
    }

    #[test]
    fn tier_a_live_secondary_beats_pruned_primary_cache() -> Result<(), Box<dyn std::error::Error>>
    {
        let tmp = TempDir::new()?;
        let home = tmp.path();
        let cache_dir = home.join(".cache");
        let export_dir = home.join(".aider");
        let secondary_dir = home.join(".config/aider");
        fs::create_dir_all(&export_dir)?;
        fs::create_dir_all(&secondary_dir)?;
        let ts = 1_765_065_000_u64;
        fs::write(
            export_dir.join("analytics.jsonl"),
            format!(
                r#"{{"event":"message_send","time":{ts},"properties":{{"main_model":"gpt-4o","prompt_tokens":1000,"completion_tokens":500,"cost":0.5}}}}"#
            ),
        )?;
        let fs_handle = RealFileSystem::with_home(home.to_string_lossy().into_owned());
        let clock = VirtualClock::new(ts + 301);
        let _ = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache_dir),
            false,
        );
        fs::remove_file(export_dir.join("analytics.jsonl"))?;
        fs::write(
            secondary_dir.join("analytics.jsonl"),
            format!(
                r#"{{"event":"message_send","time":{ts},"properties":{{"main_model":"gpt-4o","prompt_tokens":200,"completion_tokens":50,"cost":0.05}}}}"#
            ),
        )?;
        let live_secondary = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache_dir),
            false,
        );
        let aider_sec = live_secondary
            .by_provider
            .iter()
            .find(|p| p.provider_id == ProviderId::Aider)
            .ok_or("missing live secondary aider")?;
        assert_eq!(aider_sec.today_tokens, 250);
        Ok(())
    }

    #[test]
    fn tier_a_warm_cache_probe_not_found_and_nonregular_mark_partial()
    -> Result<(), Box<dyn std::error::Error>> {
        for kind in [WarmProbeFail::NotFound, WarmProbeFail::NonRegular] {
            let tmp = TempDir::new()?;
            let home = tmp.path();
            let cache_dir = home.join(".cache");
            let aider_dir = home.join(".aider");
            fs::create_dir_all(&aider_dir)?;
            let log_path = aider_dir.join("analytics.jsonl");
            let ts = 1_765_065_000_u64;
            fs::write(
                &log_path,
                format!(
                    r#"{{"event":"message_send","time":{ts},"properties":{{"main_model":"gpt-4o","prompt_tokens":1000,"completion_tokens":500,"cost":0.5}}}}"#
                ),
            )?;
            let real_fs = RealFileSystem::with_home(home.to_string_lossy().into_owned());
            let clock = VirtualClock::new(ts + 301);
            let seeded = probe_spend(
                &real_fs,
                &NullCommandRunner,
                &clock,
                0,
                7,
                Some(&cache_dir),
                false,
            );
            assert!(!seeded.partial_providers.contains(&ProviderId::Aider));
            let race_fs = FailingFileFs {
                inner: real_fs,
                fail_path: log_path.to_string_lossy().into_owned(),
                fail_probe: Some(kind),
            };
            let probed = probe_spend(
                &race_fs,
                &NullCommandRunner,
                &clock,
                0,
                7,
                Some(&cache_dir),
                false,
            );
            assert!(
                probed.partial_providers.contains(&ProviderId::Aider),
                "expected partial coverage when warm-cache readability probe fails"
            );
            assert!(probed.has_partial_coverage);
            assert!(
                !probed
                    .by_provider
                    .iter()
                    .any(|p| p.provider_id == ProviderId::Aider),
                "dropped warm-cache events must not report complete zero spend"
            );
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn hardlinked_logs_without_ids_are_counted_once() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let home = tmp.path();
        let cache_dir = home.join(".cache");
        let agy_a = home.join(".gemini/antigravity-cli/brain/conv-a/.system_generated/logs");
        let agy_b = home.join(".gemini/antigravity-cli/brain/conv-b/.system_generated/logs");
        fs::create_dir_all(&agy_a)?;
        fs::create_dir_all(&agy_b)?;
        let agy_src = agy_a.join("transcript.jsonl");
        let agy_dst = agy_b.join("transcript.jsonl");
        fs::write(
            &agy_src,
            r#"{"created_at":"2026-12-20T10:00:00Z","model":"gemini-4-neon","input_tokens":100,"output_tokens":50,"cache_read_tokens":0}"#,
        )?;
        fs::hard_link(&agy_src, &agy_dst)?;

        let claude_a = home.join(".claude/projects/-h-a");
        let claude_b = home.join(".claude/projects/-h-b");
        fs::create_dir_all(&claude_a)?;
        fs::create_dir_all(&claude_b)?;
        let claude_src = claude_a.join("s1.jsonl");
        let claude_dst = claude_b.join("s2.jsonl");
        fs::write(
            &claude_src,
            r#"{"timestamp":"2026-12-20T10:00:00Z","message":{"model":"claude-sonnet-4-6","usage":{"input_tokens":200,"output_tokens":40}}}"#,
        )?;
        fs::hard_link(&claude_src, &claude_dst)?;

        let fs_handle = RealFileSystem::with_home(home.to_string_lossy().into_owned());
        let clock = VirtualClock::new(1_797_760_860);
        let snap = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache_dir),
            false,
        );
        let agy = snap
            .by_provider
            .iter()
            .find(|p| p.provider_id == ProviderId::GoogleUltra)
            .ok_or("missing GoogleUltra")?;
        let claude = snap
            .by_provider
            .iter()
            .find(|p| p.provider_id == ProviderId::ClaudePro)
            .ok_or("missing ClaudePro")?;
        assert_eq!(agy.today_tokens, 150);
        assert_eq!(claude.today_tokens, 240);
        Ok(())
    }

    fn assert_inferred_mtime_provider(
        id: ProviderId,
        rel_path: &str,
        content: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let home = tmp.path();
        let cache_dir = home.join(".cache");
        let full = home.join(rel_path);
        let parent = full.parent().ok_or("missing parent")?;
        fs::create_dir_all(parent)?;
        fs::write(&full, content)?;
        let mtime = RealFileSystem::with_home(home.to_string_lossy().into_owned())
            .mtime_unix_secs(&full.to_string_lossy())?;
        let fs_handle = RealFileSystem::with_home(home.to_string_lossy().into_owned());
        let clock = VirtualClock::new(mtime.saturating_add(60));
        let dates = super::DateMapper::FixedOffset(0);
        let probe = super::probe_spend_inner(
            &fs_handle,
            &NullCommandRunner,
            &clock,
            &dates,
            7,
            Some(&cache_dir),
            false,
            false,
        );
        assert!(probe.snapshot.has_estimated_daily, "provider {id:?}");
        assert_eq!(
            probe.snapshot.recent_tokens_per_min, None,
            "provider {id:?}"
        );
        assert!(probe.undated_providers.contains(&id), "provider {id:?}");
        assert!(
            probe.snapshot.pricing_note.contains("inferred file dates"),
            "provider {id:?}: {}",
            probe.snapshot.pricing_note
        );
        Ok(())
    }

    #[test]
    fn mtime_fallback_sets_ts_inferred_across_all_core_scanners()
    -> Result<(), Box<dyn std::error::Error>> {
        let cases = [
            (
                ProviderId::ClaudePro,
                ".claude/projects/-h-p/s.jsonl",
                r#"{"message":{"id":"msg-no-ts","model":"claude-sonnet-4-6","usage":{"input_tokens":100,"output_tokens":20}}}"#,
            ),
            (
                ProviderId::ChatGptPlus,
                ".codex/sessions/2026/12/20/rollout-no-ts.jsonl",
                r#"{"type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":120,"output_tokens":30}}}}"#,
            ),
            (
                ProviderId::GoogleUltra,
                ".gemini/antigravity-cli/brain/c1/.system_generated/logs/transcript.jsonl",
                r#"{"model":"gemini-4-neon","input_tokens":90,"output_tokens":10}"#,
            ),
            (
                ProviderId::GrokUltra,
                ".grok/sessions/ws/s1/updates.jsonl",
                r#"{"params":{"update":{"sessionUpdate":"turn_completed","usage":{"modelUsage":{"grok-3":{"inputTokens":80,"outputTokens":20}}}}}}"#,
            ),
            (
                ProviderId::GitHubCopilot,
                ".copilot/session-state/s1/events.jsonl",
                r#"{"type":"assistant.usage","data":{"model":"gpt-4o","inputTokens":70,"outputTokens":30}}"#,
            ),
        ];
        for (id, rel, body) in cases {
            assert_inferred_mtime_provider(id, rel, body)?;
        }
        Ok(())
    }

    #[test]
    fn codex_parent_thread_id_variants_absorb_prefix_and_keep_cli_source()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let home = tmp.path();
        let cache_dir = home.join(".cache");
        let dir = home.join(".codex/sessions/2026/12/20");
        fs::create_dir_all(&dir)?;
        let lines = [
            (
                "rollout-top.jsonl",
                r#"{"type":"session_meta","timestamp":"2026-12-20T10:00:00Z","payload":{"id":"child-top","parent_thread_id":"p1","cwd":"/src/pace","timestamp":"2026-12-20T10:00:00Z"}}
{"type":"event_msg","timestamp":"2026-12-20T09:59:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":500,"output_tokens":100}}}}
{"type":"event_msg","timestamp":"2026-12-20T10:00:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":600,"output_tokens":120}}}}
{"type":"event_msg","timestamp":"2026-12-20T10:01:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":700,"output_tokens":150}}}}"#,
            ),
            (
                "rollout-nested.jsonl",
                r#"{"type":"session_meta","timestamp":"2026-12-20T10:00:00Z","payload":{"id":"child-nested","source":{"subagent":{"thread_spawn":{"parent_thread_id":"p2"}}},"cwd":"/src/pace","timestamp":"2026-12-20T10:00:00Z"}}
{"type":"event_msg","timestamp":"2026-12-20T09:59:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":400,"output_tokens":50}}}}
{"type":"event_msg","timestamp":"2026-12-20T10:01:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":450,"output_tokens":75}}}}"#,
            ),
            (
                "rollout-cli.jsonl",
                r#"{"type":"session_meta","timestamp":"2026-12-20T10:00:00Z","payload":{"id":"cli-root","source":"cli","cwd":"/src/pace","timestamp":"2026-12-20T10:00:00Z"}}
{"type":"event_msg","timestamp":"2026-12-20T10:00:30Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"output_tokens":20}}}}"#,
            ),
        ];
        for (name, body) in lines {
            fs::write(dir.join(name), body)?;
        }
        let fs_handle = RealFileSystem::with_home(home.to_string_lossy().into_owned());
        let clock = VirtualClock::new(1_797_760_900);
        let snap = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache_dir),
            false,
        );
        // top: (700-600)+(150-120)=130; nested: (450-400)+(75-50)=75; cli: 120 => total 325.
        let codex = snap
            .by_provider
            .iter()
            .find(|p| p.provider_id == ProviderId::ChatGptPlus)
            .ok_or("missing ChatGptPlus")?;
        assert_eq!(codex.today_tokens, 325);
        Ok(())
    }

    #[test]
    fn claude_merge_prefers_explicit_timestamp_over_inferred()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut map = std::collections::HashMap::new();
        let inferred = super::ClaudeMessageRollup {
            message_id: Some("msg-1".to_owned()),
            date: "2026-12-21".to_owned(),
            ts_unix_secs: Some(1_797_850_000),
            ts_inferred: true,
            model: "claude-sonnet-4-6".to_owned(),
            project: "pace".to_owned(),
            tokens: pace_core::TokenCounts {
                input: 100,
                output: 50,
                cache_read: 0,
                cache_write: 0,
                reasoning: 0,
            },
            cache_write_1h_tokens: 0,
        };
        let explicit = super::ClaudeMessageRollup {
            date: "2026-12-20".to_owned(),
            ts_unix_secs: Some(1_797_760_800),
            ts_inferred: false,
            ..inferred.clone()
        };
        super::merge_claude_message(&mut map, "msg-1".to_owned(), inferred.clone());
        super::merge_claude_message(&mut map, "msg-1".to_owned(), explicit.clone());
        let merged = map.get("msg-1").ok_or("missing merged")?;
        assert!(!merged.ts_inferred);
        assert_eq!(merged.date, "2026-12-20");
        assert_eq!(merged.ts_unix_secs, Some(1_797_760_800));

        // Reverse order: explicit first, then higher-token-rank inferred record.
        let higher_inferred = super::ClaudeMessageRollup {
            message_id: Some("msg-2".to_owned()),
            tokens: pace_core::TokenCounts {
                input: 300,
                output: 90,
                cache_read: 0,
                cache_write: 0,
                reasoning: 0,
            },
            ..inferred
        };
        let explicit_first = super::ClaudeMessageRollup {
            message_id: Some("msg-2".to_owned()),
            ..explicit
        };
        super::merge_claude_message(&mut map, "msg-2".to_owned(), explicit_first);
        super::merge_claude_message(&mut map, "msg-2".to_owned(), higher_inferred);
        let merged_rev = map.get("msg-2").ok_or("missing merged rev")?;
        assert!(!merged_rev.ts_inferred);
        assert_eq!(merged_rev.date, "2026-12-20");
        assert_eq!(merged_rev.ts_unix_secs, Some(1_797_760_800));
        assert_eq!(merged_rev.tokens.input, 300);
        assert_eq!(merged_rev.tokens.output, 90);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn warm_cache_hardlink_unlink_and_prepend_never_double_count()
    -> Result<(), Box<dyn std::error::Error>> {
        let log_line = r#"{"created_at":"2026-12-20T10:00:00Z","model":"gemini-4-neon","input_tokens":100,"output_tokens":50,"cache_read_tokens":0}"#;
        let clock = VirtualClock::new(1_797_760_860);
        let run = |home: &Path, cache: &Path| {
            let fs_handle = RealFileSystem::with_home(home.to_string_lossy().into_owned());
            probe_spend(
                &fs_handle,
                &NullCommandRunner,
                &clock,
                0,
                7,
                Some(cache),
                false,
            )
        };
        let agy_tok = |snap: &pace_core::SpendSnapshot| {
            snap.by_provider
                .iter()
                .find(|p| p.provider_id == ProviderId::GoogleUltra)
                .map_or(0, |p| p.today_tokens)
        };

        // Sequence 1: cache hardlinked A+B (A wins), unlink A, second probe counts B once.
        let tmp1 = TempDir::new()?;
        let (h1, c1) = (tmp1.path(), tmp1.path().join(".cache"));
        let dir_a = h1.join(".gemini/antigravity-cli/brain/conv-a/.system_generated/logs");
        let dir_b = h1.join(".gemini/antigravity-cli/brain/conv-b/.system_generated/logs");
        fs::create_dir_all(&dir_a)?;
        fs::create_dir_all(&dir_b)?;
        let (a1, b1) = (
            dir_a.join("transcript.jsonl"),
            dir_b.join("transcript.jsonl"),
        );
        fs::write(&a1, log_line)?;
        fs::hard_link(&a1, &b1)?;
        assert_eq!(agy_tok(&run(h1, &c1)), 150);
        // Append to surviving link B while unlinking A: head_hash still proves shared identity.
        let extra_line = "\n{\"created_at\":\"2026-12-20T10:01:00Z\",\"model\":\"gemini-4-neon\",\"input_tokens\":160,\"output_tokens\":40,\"cache_read_tokens\":0}\n";
        let mut updated_body = log_line.to_owned();
        updated_body.push_str(extra_line);
        fs::write(&b1, updated_body)?;
        fs::remove_file(&a1)?;
        assert_eq!(agy_tok(&run(h1, &c1)), 350);

        // Sequence 2: cache B alone, hardlink A (< B), second probe counts once.
        let tmp2 = TempDir::new()?;
        let (h2, c2) = (tmp2.path(), tmp2.path().join(".cache"));
        let first_dir = h2.join(".gemini/antigravity-cli/brain/conv-a/.system_generated/logs");
        let second_dir = h2.join(".gemini/antigravity-cli/brain/conv-b/.system_generated/logs");
        fs::create_dir_all(&first_dir)?;
        fs::create_dir_all(&second_dir)?;
        let (first_log, second_log) = (
            first_dir.join("transcript.jsonl"),
            second_dir.join("transcript.jsonl"),
        );
        fs::write(&second_log, log_line)?;
        assert_eq!(agy_tok(&run(h2, &c2)), 150);
        fs::hard_link(&second_log, &first_log)?;
        assert_eq!(agy_tok(&run(h2, &c2)), 150);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn kimi_cross_root_hardlinked_wire_logs_count_once() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let home = tmp.path();
        let cache = home.join(".cache");
        let root_a = home.join(".kimi/sessions/h1/s1");
        let root_b = home.join(".kimi-code/sessions/h1/s1");
        fs::create_dir_all(&root_a)?;
        fs::create_dir_all(&root_b)?;
        let wire_a = root_a.join("wire.jsonl");
        let wire_b = root_b.join("wire.jsonl");
        fs::write(
            &wire_a,
            r#"{"type":"StatusUpdate","timestamp":"2026-12-20T10:00:00Z","model":"kimi-k2","token_usage":{"input_other":200,"output":40}}"#,
        )?;
        fs::hard_link(&wire_a, &wire_b)?;
        let fs_handle = RealFileSystem::with_home(home.to_string_lossy().into_owned());
        let clock = VirtualClock::new(1_797_760_860);
        let snap = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache),
            false,
        );
        let kimi = snap
            .by_provider
            .iter()
            .find(|p| p.provider_id == ProviderId::Kimi)
            .ok_or("missing Kimi")?;
        assert_eq!(kimi.today_tokens, 240);
        Ok(())
    }

    #[test]
    fn copilot_shutdown_explicit_timestamp_beats_higher_inferred_mtime()
    -> Result<(), Box<dyn std::error::Error>> {
        let explicit_ts = 1_797_760_800_u64;
        let explicit_line = r#"{"type":"session.shutdown","timestamp":"2026-12-20T10:00:00Z","data":{"modelMetrics":{"gpt-4o":{"usage":{"inputTokens":100,"outputTokens":20}}}}}"#;
        let inferred_line = r#"{"type":"session.shutdown","data":{"modelMetrics":{"gpt-4o":{"usage":{"inputTokens":100,"outputTokens":20}}}}}"#;
        let dates = super::DateMapper::FixedOffset(0);
        for (label, body) in [
            (
                "explicit-then-inferred",
                format!("{explicit_line}\n{inferred_line}\n"),
            ),
            (
                "inferred-then-explicit",
                format!("{inferred_line}\n{explicit_line}\n"),
            ),
        ] {
            let tmp = TempDir::new()?;
            let sess = tmp.path().join(".copilot/session-state/s1");
            fs::create_dir_all(&sess)?;
            let ev_path = sess.join("events.jsonl");
            fs::write(&ev_path, body)?;
            let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
            let parsed =
                super::parse_copilot_session_file(&fs_handle, &ev_path.to_string_lossy(), &dates)?;
            let ev = parsed
                .copilot_events
                .first()
                .ok_or("missing copilot event")?;
            assert!(!ev.ts_inferred, "{label}");
            assert_eq!(ev.ts_unix_secs, explicit_ts, "{label}");
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn recycled_inode_never_drops_or_evicts_pruned_history()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let home = tmp.path();
        let cache = home.join(".cache");
        let agy_old_dir = home.join(".gemini/antigravity-cli/brain/old/.system_generated/logs");
        let agy_new_dir = home.join(".gemini/antigravity-cli/brain/new/.system_generated/logs");
        let claude_old_dir = home.join(".claude/projects/-src-old");
        let codex_new_dir = home.join(".codex/sessions/2026/12/20");
        fs::create_dir_all(&agy_old_dir)?;
        fs::create_dir_all(&agy_new_dir)?;
        fs::create_dir_all(&claude_old_dir)?;
        fs::create_dir_all(&codex_new_dir)?;
        let agy_old = agy_old_dir.join("transcript.jsonl");
        let agy_new = agy_new_dir.join("transcript.jsonl");
        let claude_old = claude_old_dir.join("old.jsonl");
        let codex_new = codex_new_dir.join("rollout-new.jsonl");
        fs::write(
            &agy_old,
            r#"{"created_at":"2026-12-20T09:00:00Z","model":"gemini-4-neon","input_tokens":100,"output_tokens":50,"cache_read_tokens":0}"#,
        )?;
        fs::write(
            &claude_old,
            r#"{"timestamp":"2026-12-20T09:00:00Z","message":{"id":"mc-1","model":"claude-sonnet-4-6","usage":{"input_tokens":100,"output_tokens":20}}}"#,
        )?;
        let fs_handle = RealFileSystem::with_home(home.to_string_lossy().into_owned());
        let clock = VirtualClock::new(1_797_760_860);
        let run = || {
            probe_spend(
                &fs_handle,
                &NullCommandRunner,
                &clock,
                0,
                7,
                Some(&cache),
                false,
            )
        };
        let prov_tok = |snap: &pace_core::SpendSnapshot, id: ProviderId| {
            snap.by_provider
                .iter()
                .find(|p| p.provider_id == id)
                .map_or(0, |p| p.today_tokens)
        };
        let s1 = run();
        assert_eq!(prov_tok(&s1, ProviderId::GoogleUltra), 150);
        assert_eq!(prov_tok(&s1, ProviderId::ClaudePro), 120);

        // Delete old logs, create unrelated new logs, and simulate inode reuse in the ledger.
        fs::remove_file(&agy_old)?;
        fs::remove_file(&claude_old)?;
        fs::write(
            &agy_new,
            r#"{"created_at":"2026-12-20T10:00:00Z","model":"gemini-4-neon","input_tokens":140,"output_tokens":60,"cache_read_tokens":0}"#,
        )?;
        fs::write(
            &codex_new,
            r#"{"type":"event_msg","timestamp":"2026-12-20T10:00:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":250,"output_tokens":50}}}}"#,
        )?;
        let new_agy_id = fs_handle
            .file_identity(&agy_new.to_string_lossy())
            .ok_or("missing agy file_id")?;
        let new_codex_id = fs_handle
            .file_identity(&codex_new.to_string_lossy())
            .ok_or("missing codex file_id")?;
        let ledger_path = cache.join("pace").join(super::LEDGER_CACHE_FILE);
        let mut val: serde_json::Value = serde_json::from_slice(&fs::read(&ledger_path)?)?;
        let agy_key = agy_old.to_string_lossy().into_owned();
        let claude_key = claude_old.to_string_lossy().into_owned();
        val["files"][&agy_key]["file_id"] = serde_json::json!([new_agy_id.0, new_agy_id.1]);
        val["claude_files"][&claude_key]["file_id"] =
            serde_json::json!([new_codex_id.0, new_codex_id.1]);
        fs::write(&ledger_path, serde_json::to_vec(&val)?)?;

        for probe in [run(), run()] {
            assert_eq!(prov_tok(&probe, ProviderId::GoogleUltra), 350);
            assert_eq!(prov_tok(&probe, ProviderId::ClaudePro), 120);
            assert_eq!(prov_tok(&probe, ProviderId::ChatGptPlus), 300);
        }
        Ok(())
    }

    #[test]
    fn v25_ledger_migration_reparses_live_null_counter_files_while_preserving_pruned()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_760_860_u64;
        let tmp = TempDir::new()?;
        let home = tmp.path();
        let cache = home.join(".cache");
        let proj = home.join(".claude/projects/demo");
        fs::create_dir_all(&proj)?;
        let live_path = proj.join("live-null.jsonl");
        let pruned_path = proj.join("pruned.jsonl");
        fs::write(
            &live_path,
            r#"{"timestamp":"2026-12-20T09:00:00Z","message":{"id":"m-live","model":"claude-sonnet-4-6","usage":{"input_tokens":1000,"output_tokens":500,"cache_read_input_tokens":null}}}"#,
        )?;
        fs::write(
            &pruned_path,
            r#"{"timestamp":"2026-12-20T09:05:00Z","message":{"id":"m-pruned","model":"claude-sonnet-4-6","usage":{"input_tokens":200,"output_tokens":100}}}"#,
        )?;
        let fs_handle = RealFileSystem::with_home(home.to_string_lossy().into_owned());
        let clock = VirtualClock::new(now);
        let initial = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache),
            false,
        );
        assert_eq!(initial.today.total_tokens, 1_800);

        // Simulate a v25 ledger written before the null-counter fix (live file undercounted,
        // pruned file already deleted from disk, no `parser_rev` field).
        let ledger_path = cache.join("pace").join(super::LEDGER_CACHE_FILE);
        let mut ledger_val: serde_json::Value = serde_json::from_slice(&fs::read(&ledger_path)?)?;
        let obj = ledger_val.as_object_mut().ok_or("ledger obj")?;
        obj.insert("version".to_owned(), serde_json::Value::from(25));
        let claude_map = obj
            .get_mut("claude_files")
            .and_then(serde_json::Value::as_object_mut)
            .ok_or("claude_files map")?;
        for (k, entry) in claude_map {
            let entry_obj = entry.as_object_mut().ok_or("entry obj")?;
            entry_obj.remove("parser_rev");
            if k.ends_with("live-null.jsonl") {
                entry_obj.insert("messages".to_owned(), serde_json::json!([]));
            }
        }
        fs::remove_file(&pruned_path)?;
        fs::write(&ledger_path, serde_json::to_vec(&ledger_val)?)?;

        let upgraded = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache),
            false,
        );
        assert_eq!(upgraded.today.total_tokens, 1_800);
        let saved: serde_json::Value = serde_json::from_slice(&fs::read(&ledger_path)?)?;
        assert_eq!(
            saved.get("version").and_then(serde_json::Value::as_u64),
            Some(u64::from(super::LEDGER_CACHE_VERSION))
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_codex_and_kimi_retain_spend_after_log_pruning()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::symlink;

        let now = 1_797_760_860_u64;
        let home = TempDir::new()?;
        let ext = TempDir::new()?;
        let cache = home.path().join(".cache");
        let ext_codex = ext.path().join("codex/sessions/2026/12/20");
        let ext_kimi = ext.path().join("kimi/sessions/proj/s1");
        fs::create_dir_all(&ext_codex)?;
        fs::create_dir_all(&ext_kimi)?;
        let codex_file = ext_codex.join("rollout-sym.jsonl");
        let kimi_file = ext_kimi.join("wire.jsonl");
        fs::write(
            &codex_file,
            r#"{"type":"event_msg","timestamp":"2026-12-20T09:00:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":300,"output_tokens":100}}}}"#,
        )?;
        fs::write(
            &kimi_file,
            format!(
                r#"{{"timestamp":{},"type":"StatusUpdate","message_id":"k1","model":"kimi-k2","token_usage":{{"input_other":400,"output":200,"input_cache_read":0,"input_cache_creation":0}}}}"#,
                now - 60
            ),
        )?;
        symlink(ext.path().join("codex"), home.path().join(".codex"))?;
        symlink(ext.path().join("kimi"), home.path().join(".kimi"))?;

        let fs_handle = RealFileSystem::with_home(home.path().to_string_lossy().into_owned());
        let clock = VirtualClock::new(now);
        let live = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache),
            false,
        );
        assert_eq!(live.today.total_tokens, 1_000);

        fs::remove_file(&codex_file)?;
        fs::remove_file(&kimi_file)?;
        let retained = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache),
            false,
        );
        assert_eq!(retained.today.total_tokens, 1_000);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_codex_inside_cache_dir_never_double_counts_after_pruning()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::symlink;

        let now = 1_797_760_860_u64;
        let home = TempDir::new()?;
        let cache = home.path().join(".cache");
        let codex_target = cache.join("codex/sessions/2026/12/20");
        fs::create_dir_all(&codex_target)?;
        let codex_file = codex_target.join("rollout-in-cache.jsonl");
        fs::write(
            &codex_file,
            concat!(
                r#"{"type":"turn_context","timestamp":"2026-12-20T08:59:59Z","payload":{"model":"gpt-5"}}"#,
                "\n",
                r#"{"type":"event_msg","timestamp":"2026-12-20T09:00:00Z","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100000,"output_tokens":20000}}}}"#,
            ),
        )?;
        symlink(cache.join("codex"), home.path().join(".codex"))?;

        let fs_handle = RealFileSystem::with_home(home.path().to_string_lossy().into_owned());
        let clock = VirtualClock::new(now);
        let live = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache),
            false,
        );
        assert_eq!(live.today.total_tokens, 120_000);
        assert!(
            live.today.cost_usd > 0.0,
            "expected positive priced Codex cost"
        );
        assert_eq!(live.by_provider.len(), 1);
        assert_eq!(live.by_provider[0].provider_id, ProviderId::ChatGptPlus);

        fs::remove_file(&codex_file)?;
        let pruned = probe_spend(
            &fs_handle,
            &NullCommandRunner,
            &clock,
            0,
            7,
            Some(&cache),
            false,
        );
        assert_eq!(pruned.today.total_tokens, 120_000);
        assert!(pruned.today.cost_usd > 0.0);
        assert!((pruned.today.cost_usd - live.today.cost_usd).abs() < 1e-9);
        assert_eq!(pruned.by_provider.len(), 1);
        assert_eq!(pruned.by_provider[0].provider_id, ProviderId::ChatGptPlus);
        Ok(())
    }

    #[test]
    fn claude_subagent_depth_limit_marks_coverage_partial() -> Result<(), Box<dyn std::error::Error>>
    {
        let now = 1_797_760_860_u64;
        let tmp = TempDir::new()?;
        let mut deep = tmp.path().join(".claude/projects/demo/sess/subagents");
        for i in 0..=super::MAX_CLAUDE_SUBAGENT_DEPTH {
            deep = deep.join(format!("d{i}"));
        }
        fs::create_dir_all(&deep)?;
        fs::write(
            deep.join("deep.jsonl"),
            r#"{"timestamp":"2026-12-20T09:00:00Z","message":{"id":"m-deep","model":"claude-sonnet-4-6","usage":{"input_tokens":500,"output_tokens":100}}}"#,
        )?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let clock = VirtualClock::new(now);
        let probe = super::probe_spend_for_budgets(
            &fs_handle,
            &NullCommandRunner,
            &clock,
            &super::SpendTimeZone::FixedOffset(0),
            7,
            None,
        );
        assert!(probe.snapshot.has_partial_coverage);
        assert!(
            probe
                .snapshot
                .partial_providers
                .contains(&ProviderId::ClaudePro)
        );
        Ok(())
    }
}
