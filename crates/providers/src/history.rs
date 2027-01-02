use crate::registry::open_regular_file_nofollow;
use pace_core::{
    AllowanceHistoryRing, AllowanceObservation, DashboardSnapshot, ProviderSnapshot, ProviderState,
    QuotaWindow, SourceHealth,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::path::Path;
use tempfile::NamedTempFile;

const ALLOWANCE_HISTORY_SCHEMA_VERSION: u32 = 1;
const MAX_ALLOWANCE_HISTORY_FILE_BYTES: usize = 512 * 1024;
const MAX_ALLOWANCE_HISTORY_SCOPES: usize = 96;
const HISTORY_FILE_NAME: &str = "allowance-history.json";
const HISTORY_LOCK_NAME: &str = "allowance-history.lock";
const CLAUDE_STATUSLINE_LOCK_NAME: &str = "claude-statusline.lock";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AllowanceHistoryFile {
    schema_version: u32,
    #[serde(default)]
    entries: BTreeMap<String, AllowanceHistoryRing>,
}

#[derive(Deserialize)]
struct RawAllowanceHistoryFile {
    schema_version: u32,
    #[serde(default)]
    entries: BTreeMap<String, Box<serde_json::value::RawValue>>,
}

#[derive(Deserialize)]
struct LenientAllowanceHistoryRing {
    #[serde(default)]
    points: Vec<Box<serde_json::value::RawValue>>,
    #[serde(default)]
    last_resets_at_unix_secs: Option<u64>,
    #[serde(default)]
    last_pool_label: Option<String>,
}

struct ParsedHistoryFile {
    entries: BTreeMap<String, AllowanceHistoryRing>,
    raw_keys: BTreeSet<String>,
    dropped_malformed: bool,
}

fn is_tier_b_api_balance_window(
    provider_id: pace_core::ProviderId,
    has_credit_balances: bool,
    quota_model: Option<pace_core::QuotaModel>,
    last_attempt: Option<&pace_core::RefreshAttempt>,
    win: &pace_core::QuotaWindow,
) -> bool {
    has_credit_balances
        || (provider_id == pace_core::ProviderId::DeepSeek
            && quota_model == Some(pace_core::QuotaModel::CreditBalance)
            && win.kind == pace_core::WindowKind::Balance
            && win.used == pace_core::Ratio::ONE
            && last_attempt.is_some_and(|a| {
                matches!(
                    a.kind,
                    pace_core::RefreshAttemptKind::TransientError
                        | pace_core::RefreshAttemptKind::RateLimited
                )
            }))
}

fn effective_history_source_class(
    provider_id: pace_core::ProviderId,
    is_tier_b_api_balance: bool,
    effective_source: SourceHealth,
    win: &pace_core::QuotaWindow,
) -> Option<&'static str> {
    if pace_core::is_attached_local_budget_window(provider_id, win) {
        return Some("local");
    }
    if effective_source == SourceHealth::SnapshotCache
        && matches!(
            provider_id,
            pace_core::ProviderId::OpenRouter
                | pace_core::ProviderId::DeepSeek
                | pace_core::ProviderId::Kimi
        )
        && is_tier_b_api_balance
    {
        return Some("api");
    }
    history_source_class(effective_source)
}

/// Auth/slot recheck disposition under `allowance-history.lock`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AuthRecheckState {
    Ok,
    SupersededOnly,
    Invalidated,
}

/// Custom plugin config recheck disposition under `allowance-history.lock`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PluginsRecheckState {
    Ok,
    Changed,
}

pub(crate) type ScopedBudgetWindowKey = (
    pace_core::ProviderId,
    Option<String>,
    pace_core::WindowKind,
    Option<String>,
);

/// Claude statusline recheck disposition under `claude-statusline.lock`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ClaudeStatuslineRecheckState {
    /// Fingerprint matched (or unvalidated helper path), not eligible for same-second tail upgrade.
    Ok { owner_instance_key: Option<String> },
    /// Live statusline reading owned by `instance_key` matched under `claude-statusline.lock`.
    ValidatedReading { instance_key: String },
    /// Statusline changed mid-sweep or lock failed; only `owner_instance_key` (if any) is skipped.
    Changed { owner_instance_key: Option<String> },
}

impl ClaudeStatuslineRecheckState {
    pub(crate) fn into_changed(self) -> Self {
        match self {
            Self::Ok { owner_instance_key } | Self::Changed { owner_instance_key } => {
                Self::Changed { owner_instance_key }
            }
            Self::ValidatedReading { instance_key } => Self::Changed {
                owner_instance_key: Some(instance_key),
            },
        }
    }
}

/// Outcome of re-checking external fingerprint state while holding `allowance-history.lock`.
#[derive(Debug, Clone)]
pub(crate) struct HistoryRecheck {
    pub(crate) web_ok: bool,
    pub(crate) unchanged_web_providers: Option<BTreeSet<pace_core::ProviderId>>,
    pub(crate) account_scoped_budget_windows: BTreeSet<ScopedBudgetWindowKey>,
    pub(crate) auth_state: AuthRecheckState,
    pub(crate) budgets_ok: bool,
    pub(crate) plugins_state: PluginsRecheckState,
    pub(crate) claude_statusline_state: ClaudeStatuslineRecheckState,
    pub(crate) lock_failed: bool,
}

impl HistoryRecheck {
    pub(crate) const fn auth_ok(&self) -> bool {
        matches!(self.auth_state, AuthRecheckState::Ok)
    }

    pub(crate) const fn auth_invalidated(&self) -> bool {
        matches!(self.auth_state, AuthRecheckState::Invalidated)
    }

    pub(crate) const fn plugins_ok(&self) -> bool {
        matches!(self.plugins_state, PluginsRecheckState::Ok)
    }

    pub(crate) const fn claude_statusline_ok(&self) -> bool {
        !matches!(
            self.claude_statusline_state,
            ClaudeStatuslineRecheckState::Changed { .. }
        )
    }

    pub(crate) fn claude_statusline_changed_owner(&self) -> Option<&str> {
        match &self.claude_statusline_state {
            ClaudeStatuslineRecheckState::Changed { owner_instance_key } => {
                owner_instance_key.as_deref()
            }
            _ => None,
        }
    }

    pub(crate) const fn claude_statusline_validated_reading_owner(&self) -> Option<&str> {
        match &self.claude_statusline_state {
            ClaudeStatuslineRecheckState::ValidatedReading { instance_key } => {
                Some(instance_key.as_str())
            }
            _ => None,
        }
    }

    const fn all_ok(&self) -> bool {
        self.web_ok
            && self.auth_ok()
            && self.budgets_ok
            && self.plugins_ok()
            && self.claude_statusline_ok()
    }

    pub(crate) fn web_ok_for(&self, id: pace_core::ProviderId) -> bool {
        self.unchanged_web_providers
            .as_ref()
            .map_or(self.web_ok, |set| set.contains(&id))
    }
}

const fn history_source_class(source_health: SourceHealth) -> Option<&'static str> {
    match source_health {
        SourceHealth::WebSession => Some("web"),
        SourceHealth::BrowserExtension => Some("ext"),
        SourceHealth::LiveApi => Some("api"),
        SourceHealth::LiveLocal | SourceHealth::SnapshotCache => Some("local"),
        SourceHealth::DetectedNoApi | SourceHealth::Missing | SourceHealth::ParseError => None,
    }
}

const fn window_kind_slug(kind: pace_core::WindowKind) -> &'static str {
    match kind {
        pace_core::WindowKind::Rolling5h => "rolling_5h",
        pace_core::WindowKind::Weekly7d => "weekly_7d",
        pace_core::WindowKind::Monthly => "monthly",
        pace_core::WindowKind::DailyApi => "daily_api",
        pace_core::WindowKind::Balance => "balance",
    }
}

pub(crate) const fn history_window_duration_key(
    window_kind: pace_core::WindowKind,
    window_secs: u64,
) -> u64 {
    match window_kind {
        // Calendar monthly windows vary across 28/29/30/31-day months (for example GitHub Copilot);
        // normalize them to one canonical duration key so monthly history stays continuous across
        // month rollovers while distinct Rolling5h/Weekly7d/DailyApi durations remain isolated.
        pace_core::WindowKind::Monthly | pace_core::WindowKind::Balance => {
            pace_core::WindowDuration::MONTHLY_30D.as_secs()
        }
        pace_core::WindowKind::Rolling5h
        | pace_core::WindowKind::Weekly7d
        | pace_core::WindowKind::DailyApi => window_secs,
    }
}

fn history_scope_key(
    id: pace_core::ProviderId,
    account_label: Option<&str>,
    source_class: &str,
    window_kind: pace_core::WindowKind,
    window_secs: u64,
    pool_label: Option<&str>,
    budget_tenth_cents: Option<u64>,
) -> String {
    let duration_key = history_window_duration_key(window_kind, window_secs);
    let tail = serde_json::to_string(&(account_label.unwrap_or(""), pool_label.unwrap_or("")))
        .unwrap_or_else(|_| "[\"\",\"\"]".to_owned());
    let base = format!(
        "{}|{source_class}|{}|{duration_key}|{tail}",
        id.cli_slug(),
        window_kind_slug(window_kind)
    );
    match budget_tenth_cents {
        Some(limit) => format!("{base}|budget:{limit}"),
        None => base,
    }
}

fn web_history_key_prefix(id: pace_core::ProviderId) -> String {
    format!("{}|web|", id.cli_slug())
}

pub(crate) fn select_primary_history_window(windows: &[QuotaWindow]) -> Option<&QuotaWindow> {
    windows.iter().min_by_key(|w| w.window_secs.as_secs())
}

pub(crate) fn primary_history_window_identity(
    windows: &[QuotaWindow],
) -> Option<(pace_core::WindowKind, u64, Option<String>, Option<u64>)> {
    let win = select_primary_history_window(windows)?;
    Some((
        win.kind,
        history_window_duration_key(win.kind, win.window_secs.as_secs()),
        win.pool_label.as_ref().map(|l| l.as_str().to_owned()),
        win.budget_usd.map(pace_core::UsdAmount::to_tenth_cents),
    ))
}

fn observation_from_window(
    provider: &ProviderSnapshot,
    win: &QuotaWindow,
    captured_at_unix_secs: u64,
) -> Option<AllowanceObservation> {
    let observed_at_unix_secs = win.observed_at_unix_secs.or_else(|| {
        matches!(
            provider.source_health,
            SourceHealth::LiveLocal | SourceHealth::WebSession | SourceHealth::BrowserExtension
        )
        .then_some(captured_at_unix_secs)
    })?;
    let resets_at_unix_secs = win.resets_at_unix_secs.or_else(|| {
        win.resets_in_secs
            .map(|rem| observed_at_unix_secs.saturating_add(rem))
    });
    Some(AllowanceObservation {
        observed_at_unix_secs,
        used_percent: win.used.percent_rounded(),
        window_kind: Some(win.kind),
        pool_label: win.pool_label.as_ref().map(|l| l.as_str().to_owned()),
        resets_at_unix_secs,
    })
}

fn parse_ring_resilient(raw_json: &str) -> (Option<AllowanceHistoryRing>, bool) {
    if let Ok(ring) = serde_json::from_str::<AllowanceHistoryRing>(raw_json) {
        return (Some(ring), false);
    }
    let Ok(lenient) = serde_json::from_str::<LenientAllowanceHistoryRing>(raw_json) else {
        return (None, true);
    };
    let valid_points: Vec<pace_core::AllowanceHistoryPoint> = lenient
        .points
        .into_iter()
        .filter_map(|raw_pt| serde_json::from_str(raw_pt.get()).ok())
        .collect();
    let ring = AllowanceHistoryRing::from_sanitized(
        valid_points,
        lenient.last_resets_at_unix_secs,
        lenient.last_pool_label,
    );
    if ring.is_empty() {
        (None, true)
    } else {
        (Some(ring), true)
    }
}

fn parse_history_file_resilient(raw: &[u8]) -> Option<ParsedHistoryFile> {
    let parsed: RawAllowanceHistoryFile = serde_json::from_slice(raw).ok()?;
    if parsed.schema_version != ALLOWANCE_HISTORY_SCHEMA_VERSION {
        return None;
    }
    let mut entries = BTreeMap::new();
    let mut raw_keys = BTreeSet::new();
    let mut dropped_malformed = false;
    for (key, raw_ring) in parsed.entries {
        raw_keys.insert(key.clone());
        let (ring_opt, dropped) = parse_ring_resilient(raw_ring.get());
        dropped_malformed |= dropped;
        if let Some(ring) = ring_opt {
            entries.insert(key, ring);
        }
    }
    Some(ParsedHistoryFile {
        entries,
        raw_keys,
        dropped_malformed,
    })
}

fn read_history_file_nofollow(path: &Path) -> Option<BTreeMap<String, AllowanceHistoryRing>> {
    let (file, _) = open_regular_file_nofollow(path, false)?;
    let mut raw = Vec::new();
    std::io::Read::read_to_end(
        &mut std::io::Read::take(file, (MAX_ALLOWANCE_HISTORY_FILE_BYTES as u64) + 1),
        &mut raw,
    )
    .ok()?;
    if raw.len() > MAX_ALLOWANCE_HISTORY_FILE_BYTES {
        return None;
    }
    parse_history_file_resilient(&raw).map(|parsed| parsed.entries)
}

#[cfg(test)]
thread_local! {
    static UNDER_HISTORY_LOCK_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
    static BEFORE_COMMIT_UNDER_STATUSLINE_LOCK_HOOK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        std::cell::RefCell::new(None);
}

#[cfg(test)]
pub(crate) fn set_under_history_lock_hook_for_test(f: impl FnOnce() + 'static) {
    UNDER_HISTORY_LOCK_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(f)));
}

#[cfg(test)]
pub(crate) fn set_before_commit_under_statusline_lock_hook_for_test(f: impl FnOnce() + 'static) {
    BEFORE_COMMIT_UNDER_STATUSLINE_LOCK_HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(f)));
}

fn acquire_history_lock(dir: &Path) -> Option<std::fs::File> {
    let lock_path = dir.join(HISTORY_LOCK_NAME);
    // Retry if simultaneous first-time writers race on `create_new` creation of the sidecar lock file.
    let (file, _) = (0..4).find_map(|_| open_regular_file_nofollow(&lock_path, true))?;
    file.lock().ok()?;
    Some(file)
}

fn evict_oldest_scope(entries: &mut BTreeMap<String, AllowanceHistoryRing>) -> bool {
    let oldest_key = entries
        .iter()
        .min_by_key(|(_, ring)| ring.latest_observed_at().unwrap_or(0))
        .map(|(k, _)| k.clone());
    oldest_key.is_some_and(|key| entries.remove(&key).is_some())
}

fn write_history_file_atomic_checked(
    dir: &Path,
    path: &Path,
    entries: &mut BTreeMap<String, AllowanceHistoryRing>,
) -> Result<(), String> {
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && !meta.file_type().is_file()
    {
        return Err(format!(
            "refusing to write non-regular history file {}",
            path.display()
        ));
    }
    while entries.len() > MAX_ALLOWANCE_HISTORY_SCOPES {
        if !evict_oldest_scope(entries) {
            break;
        }
    }
    let json = loop {
        let envelope = AllowanceHistoryFile {
            schema_version: ALLOWANCE_HISTORY_SCHEMA_VERSION,
            entries: entries.clone(),
        };
        let serialized = serde_json::to_string(&envelope)
            .map_err(|err| format!("failed to serialize allowance history: {err}"))?;
        if serialized.len() <= MAX_ALLOWANCE_HISTORY_FILE_BYTES {
            break serialized;
        }
        if entries.len() > 1 {
            if !evict_oldest_scope(entries) {
                return Err("failed to evict oldest allowance history scope".to_owned());
            }
        } else if let Some(ring) = entries.values_mut().next() {
            if ring.len() <= 1 {
                return Err("allowance history entry exceeds maximum size".to_owned());
            }
            ring.trim_oldest(ring.len() / 2);
        } else {
            return Err("allowance history exceeds maximum size".to_owned());
        }
    };
    let mut tmp = NamedTempFile::new_in(dir)
        .map_err(|err| format!("failed to create temp file in {}: {err}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = tmp
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    tmp.write_all(json.as_bytes())
        .map_err(|err| format!("failed to write allowance history: {err}"))?;
    tmp.flush()
        .map_err(|err| format!("failed to flush allowance history: {err}"))?;
    tmp.persist(path)
        .map_err(|err| format!("failed to persist {}: {}", path.display(), err.error))?;
    Ok(())
}

fn attach_entries_to_snapshot_with_origin(
    entries: &BTreeMap<String, AllowanceHistoryRing>,
    snapshot: &mut DashboardSnapshot,
    origin_sources: Option<&BTreeMap<String, SourceHealth>>,
) {
    let ref_now = pace_core::snapshot_ref_now(snapshot);
    let max_allowed = ref_now.saturating_add(pace_core::ALLOWANCE_HISTORY_FUTURE_SKEW_SECS);
    for provider in &mut snapshot.providers {
        let instance_key = provider.instance_key();
        let effective_source = if provider.source_health == SourceHealth::SnapshotCache {
            origin_sources
                .and_then(|map| map.get(&instance_key).copied())
                .unwrap_or(provider.source_health)
        } else {
            provider.source_health
        };
        let provider_id = provider.id;
        let has_credit_balances = !provider.credit_balances.is_empty();
        let account_label = provider
            .account_label
            .as_ref()
            .map(pace_core::NonEmptyLabel::as_str);
        if let ProviderState::Active {
            windows,
            allowance_history,
            ..
        } = &mut provider.state
        {
            let Some(primary) = select_primary_history_window(windows) else {
                allowance_history.clear();
                continue;
            };
            let is_tier_b_api_balance = is_tier_b_api_balance_window(
                provider_id,
                has_credit_balances,
                provider.quota_model,
                provider.last_attempt.as_ref(),
                primary,
            );
            let Some(source_class) = effective_history_source_class(
                provider_id,
                is_tier_b_api_balance,
                effective_source,
                primary,
            ) else {
                allowance_history.clear();
                continue;
            };
            let key = history_scope_key(
                provider_id,
                account_label,
                source_class,
                primary.kind,
                primary.window_secs.as_secs(),
                primary
                    .pool_label
                    .as_ref()
                    .map(pace_core::NonEmptyLabel::as_str),
                primary.budget_usd.map(pace_core::UsdAmount::to_tenth_cents),
            );
            if let Some(ring) = entries.get(&key) {
                let valid: Vec<pace_core::AllowanceHistoryPoint> = ring
                    .points()
                    .iter()
                    .copied()
                    .filter(|pt| pt.observed_at_unix_secs <= max_allowed)
                    .collect();
                *allowance_history = valid;
            } else {
                allowance_history.clear();
            }
        }
    }
}

/// Records observed active windows into `<cache_root>/pace/allowance-history.json` while rechecking
/// `web_state_matches` under `allowance-history.lock` before persisting any web/extension history
/// rings, preventing an interleaved Disconnect from having web history written back.
///
/// Returns the `web_state_matches` outcome observed under the lock (or prior to early exit).
pub(crate) fn record_and_attach_allowance_history_if_web_unchanged<F>(
    cache_root: &Path,
    snapshot: &mut DashboardSnapshot,
    web_state_matches: F,
) -> bool
where
    F: FnOnce() -> bool,
{
    record_and_attach_allowance_history_if_state_unchanged(cache_root, snapshot, || {
        let ok = web_state_matches();
        HistoryRecheck {
            web_ok: ok,
            unchanged_web_providers: None,
            account_scoped_budget_windows: BTreeSet::new(),
            auth_state: if ok {
                AuthRecheckState::Ok
            } else {
                AuthRecheckState::Invalidated
            },
            budgets_ok: ok,
            plugins_state: if ok {
                PluginsRecheckState::Ok
            } else {
                PluginsRecheckState::Changed
            },
            claude_statusline_state: if ok {
                ClaudeStatuslineRecheckState::Ok {
                    owner_instance_key: None,
                }
            } else {
                ClaudeStatuslineRecheckState::Changed {
                    owner_instance_key: None,
                }
            },
            lock_failed: false,
        }
    })
}

fn should_skip_history_window(
    provider: &ProviderSnapshot,
    source_class: &str,
    is_budget: bool,
    recheck: &HistoryRecheck,
) -> bool {
    let provider_id = provider.id;
    (!recheck.web_ok_for(provider_id) && matches!(source_class, "web" | "ext"))
        || (!recheck.auth_ok()
            && (source_class == "api"
                || matches!(
                    provider_id,
                    pace_core::ProviderId::OpenRouter
                        | pace_core::ProviderId::DeepSeek
                        | pace_core::ProviderId::Kimi
                )))
        || (!recheck.budgets_ok && is_budget)
        || (!recheck.plugins_ok() && matches!(provider_id, pace_core::ProviderId::Custom(_)))
        || (!is_budget
            && recheck
                .claude_statusline_changed_owner()
                .is_some_and(|owner| provider.instance_key() == owner))
}

fn record_history_observation(
    ring: &mut AllowanceHistoryRing,
    obs: AllowanceObservation,
    now_secs: u64,
    allow_same_second_upgrade: bool,
) -> bool {
    if allow_same_second_upgrade {
        ring.record_at_allowing_same_second_upgrade(obs, now_secs)
            .unwrap_or(false)
    } else {
        ring.record_at(obs, now_secs).unwrap_or(false)
    }
}

fn record_and_attach_under_history_lock(
    dir: &Path,
    snapshot: &mut DashboardSnapshot,
    recheck: &HistoryRecheck,
) {
    let path = dir.join(HISTORY_FILE_NAME);
    if let Ok(meta) = std::fs::symlink_metadata(&path)
        && !meta.file_type().is_file()
    {
        return;
    }
    let mut entries = read_history_file_nofollow(&path).unwrap_or_default();
    let mut dirty = false;
    for provider in &snapshot.providers {
        let ProviderState::Active { windows, .. } = &provider.state else {
            continue;
        };
        for win in windows {
            let is_tier_b_api_balance = is_tier_b_api_balance_window(
                provider.id,
                !provider.credit_balances.is_empty(),
                provider.quota_model,
                provider.last_attempt.as_ref(),
                win,
            );
            let Some(source_class) = effective_history_source_class(
                provider.id,
                is_tier_b_api_balance,
                provider.source_health,
                win,
            ) else {
                continue;
            };
            let is_budget = pace_core::is_attached_local_budget_window(provider.id, win);
            if should_skip_history_window(provider, source_class, is_budget, recheck) {
                continue;
            }
            let Some(obs) = observation_from_window(provider, win, snapshot.captured_at_unix_secs)
            else {
                continue;
            };
            let history_account = if is_budget
                && !recheck.web_ok_for(provider.id)
                && matches!(
                    provider.source_health,
                    SourceHealth::WebSession | SourceHealth::BrowserExtension
                ) {
                let scoped_key = (
                    provider.id,
                    provider
                        .account_label
                        .as_ref()
                        .map(|l| l.as_str().to_owned()),
                    win.kind,
                    win.pool_label.as_ref().map(|l| l.as_str().to_owned()),
                );
                if recheck.account_scoped_budget_windows.contains(&scoped_key) {
                    continue;
                }
                None
            } else {
                provider
                    .account_label
                    .as_ref()
                    .map(pace_core::NonEmptyLabel::as_str)
            };
            let key = history_scope_key(
                provider.id,
                history_account,
                source_class,
                win.kind,
                win.window_secs.as_secs(),
                win.pool_label
                    .as_ref()
                    .map(pace_core::NonEmptyLabel::as_str),
                win.budget_usd.map(pace_core::UsdAmount::to_tenth_cents),
            );
            let allow_same_second_upgrade = !recheck.lock_failed
                && !is_budget
                && source_class == "local"
                && recheck
                    .claude_statusline_validated_reading_owner()
                    .is_some_and(|owner| provider.instance_key() == owner);
            let ring = entries.entry(key).or_default();
            if record_history_observation(
                ring,
                obs,
                snapshot.captured_at_unix_secs,
                allow_same_second_upgrade,
            ) {
                dirty = true;
            }
        }
    }
    if dirty {
        let _ = write_history_file_atomic_checked(dir, &path, &mut entries);
    }
    attach_entries_to_snapshot_with_origin(&entries, snapshot, None);
}

/// Records allowance history and executes `commit_fn` while holding `allowance-history.lock`,
/// optional `tier-b-cache.lock`, and `claude-statusline.lock` (strict acyclic lock order:
/// `allowance-history.lock` -> `tier-b-cache.lock` -> `claude-statusline.lock`) so concurrent
/// unauthorized markers and Claude statusline hook updates cannot land between recheck and commit.
pub(crate) fn record_history_and_commit_locked<FRecheck, FCommit>(
    cache_root: &Path,
    snapshot: &mut DashboardSnapshot,
    acquire_tier_b_lock: bool,
    recheck_fn: FRecheck,
    commit_fn: FCommit,
) -> HistoryRecheck
where
    FRecheck: FnOnce() -> HistoryRecheck,
    FCommit: FnOnce(&DashboardSnapshot, HistoryRecheck),
{
    let dir = cache_root.join("pace");
    let run_fail_closed = |snapshot: &mut DashboardSnapshot, recheck: FRecheck, commit: FCommit| {
        let mut r = recheck();
        r.lock_failed = true;
        r.claude_statusline_state = r.claude_statusline_state.into_changed();
        if acquire_tier_b_lock {
            r.auth_state = AuthRecheckState::Invalidated;
        }
        commit(snapshot, r.clone());
        r
    };
    if crate::fs_adapter::path_has_symlink_component(&dir) {
        return run_fail_closed(snapshot, recheck_fn, commit_fn);
    }
    if let Ok(meta) = std::fs::symlink_metadata(&dir)
        && !meta.file_type().is_dir()
    {
        return run_fail_closed(snapshot, recheck_fn, commit_fn);
    }
    if std::fs::create_dir_all(&dir).is_err()
        || !crate::fs_adapter::check_real_dir_no_symlink_ancestors(&dir).unwrap_or(false)
    {
        return run_fail_closed(snapshot, recheck_fn, commit_fn);
    }
    let Some(_lock) = acquire_history_lock(&dir) else {
        return run_fail_closed(snapshot, recheck_fn, commit_fn);
    };
    #[cfg(test)]
    UNDER_HISTORY_LOCK_HOOK.with(|slot| {
        if let Some(hook) = slot.borrow_mut().take() {
            hook();
        }
    });
    let mut recheck_opt = Some(recheck_fn);
    let mut commit_opt = Some(commit_fn);
    let mut execute = |tier_b_ok: bool| -> HistoryRecheck {
        let mut run_body = |statusline_lock_ok: bool| -> HistoryRecheck {
            let mut recheck = recheck_opt.take().map_or(
                HistoryRecheck {
                    web_ok: false,
                    unchanged_web_providers: None,
                    account_scoped_budget_windows: BTreeSet::new(),
                    auth_state: AuthRecheckState::Invalidated,
                    budgets_ok: false,
                    plugins_state: PluginsRecheckState::Changed,
                    claude_statusline_state: ClaudeStatuslineRecheckState::Changed {
                        owner_instance_key: None,
                    },
                    lock_failed: true,
                },
                |f| f(),
            );
            if !tier_b_ok {
                recheck.auth_state = AuthRecheckState::Invalidated;
                recheck.lock_failed = true;
            }
            if !statusline_lock_ok {
                recheck.claude_statusline_state = recheck.claude_statusline_state.into_changed();
                recheck.lock_failed = true;
            }
            record_and_attach_under_history_lock(&dir, snapshot, &recheck);
            #[cfg(test)]
            BEFORE_COMMIT_UNDER_STATUSLINE_LOCK_HOOK.with(|slot| {
                if let Some(hook) = slot.borrow_mut().take() {
                    hook();
                }
            });
            if let Some(commit) = commit_opt.take() {
                commit(snapshot, recheck.clone());
            }
            recheck
        };
        crate::budgets::with_dir_lock(&dir, CLAUDE_STATUSLINE_LOCK_NAME, || Ok(run_body(true)))
            .unwrap_or_else(|_| run_body(false))
    };
    if acquire_tier_b_lock {
        let mut out = None;
        let lock_res = crate::tier_b_balance::with_tier_b_cache_lock(cache_root, |_| {
            out = Some(execute(true));
            Ok(())
        });
        match (lock_res, out) {
            (Ok(()), Some(r)) => r,
            _ => execute(false),
        }
    } else {
        execute(true)
    }
}

/// Records allowance history guarded by `allowance-history.lock`, skipping sources whose
/// underlying state changed according to `recheck`.
pub(crate) fn record_and_attach_allowance_history_if_state_unchanged<F>(
    cache_root: &Path,
    snapshot: &mut DashboardSnapshot,
    recheck_fn: F,
) -> bool
where
    F: FnOnce() -> HistoryRecheck,
{
    record_history_and_commit_locked(cache_root, snapshot, false, recheck_fn, |_, _| {}).all_ok()
}

/// Records observed active windows into `<cache_root>/pace/allowance-history.json` and attaches
/// the ring matching each active provider's primary (shortest) window.
///
/// Entries are scoped by `(ProviderId, account_label, source_class, window_kind, duration_key, pool_label)`
/// where `WindowKind::Monthly` normalizes across 28/29/30/31-day calendar months.
pub fn record_and_attach_allowance_history(cache_root: &Path, snapshot: &mut DashboardSnapshot) {
    let _ = record_and_attach_allowance_history_if_web_unchanged(cache_root, snapshot, || true);
}

/// Attaches persisted allowance history rings without writing or fabricating samples.
///
/// Uses `origin_sources` captured before staleness demotion so aged web sessions keep looking up
/// their web history ring, and clears any stale or mismatched history when no matching ring exists.
pub fn attach_allowance_history_with_origin(
    cache_root: &Path,
    snapshot: &mut DashboardSnapshot,
    origin_sources: &BTreeMap<String, SourceHealth>,
) {
    let dir = cache_root.join("pace");
    let entries = if !crate::fs_adapter::path_has_symlink_component(&dir)
        && crate::fs_adapter::check_real_dir_no_symlink_ancestors(&dir).unwrap_or(false)
    {
        read_history_file_nofollow(&dir.join(HISTORY_FILE_NAME)).unwrap_or_default()
    } else {
        BTreeMap::new()
    };
    attach_entries_to_snapshot_with_origin(&entries, snapshot, Some(origin_sources));
}

/// Attaches persisted allowance history rings from `<cache_root>/pace/allowance-history.json`
/// to active providers in `snapshot` without writing or fabricating samples.
pub fn attach_allowance_history(cache_root: &Path, snapshot: &mut DashboardSnapshot) {
    let dir = cache_root.join("pace");
    let entries = if !crate::fs_adapter::path_has_symlink_component(&dir)
        && crate::fs_adapter::check_real_dir_no_symlink_ancestors(&dir).unwrap_or(false)
    {
        read_history_file_nofollow(&dir.join(HISTORY_FILE_NAME)).unwrap_or_default()
    } else {
        BTreeMap::new()
    };
    attach_entries_to_snapshot_with_origin(&entries, snapshot, None);
}

fn remove_corrupt_history_file(path: &Path) -> Result<bool, String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(format!(
            "failed to remove corrupt allowance history {}: {err}",
            path.display()
        )),
    }
}

/// Removes persisted web-session allowance history rings for `id` from
/// `<cache_root>/pace/allowance-history.json`, leaving local CLI and extension rings intact.
///
/// # Errors
///
/// Returns an error if the history directory/file is non-regular, cannot be locked or read, or
/// updating/removing the file fails.
pub fn remove_web_allowance_history(
    cache_root: &Path,
    id: pace_core::ProviderId,
) -> Result<bool, String> {
    let dir = cache_root.join("pace");
    if crate::fs_adapter::path_has_symlink_component(&dir) {
        return Err(format!(
            "refusing to clean history path through symlink {}",
            dir.display()
        ));
    }
    match std::fs::symlink_metadata(&dir) {
        Ok(meta) if meta.file_type().is_dir() => {
            if !crate::fs_adapter::check_real_dir_no_symlink_ancestors(&dir).unwrap_or(false) {
                return Err(format!(
                    "refusing to clean history path through symlink {}",
                    dir.display()
                ));
            }
        }
        Ok(_) => {
            return Err(format!(
                "refusing to clean non-directory history path {}",
                dir.display()
            ));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(format!(
                "failed to stat history directory {}: {err}",
                dir.display()
            ));
        }
    }
    let path = dir.join(HISTORY_FILE_NAME);
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => {
            return Err(format!(
                "refusing to clean non-regular history file {}",
                path.display()
            ));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(format!(
                "failed to stat allowance history {}: {err}",
                path.display()
            ));
        }
    }
    let Some(_lock) = acquire_history_lock(&dir) else {
        return Err(format!(
            "failed to acquire lock for allowance history {}",
            path.display()
        ));
    };
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_file() => {}
        Ok(_) => {
            return Err(format!(
                "refusing to clean non-regular history file {}",
                path.display()
            ));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(format!(
                "failed to stat allowance history {}: {err}",
                path.display()
            ));
        }
    }
    let Some((file, _)) = open_regular_file_nofollow(&path, false) else {
        return Err(format!(
            "failed to open allowance history {}",
            path.display()
        ));
    };
    let mut raw = Vec::new();
    std::io::Read::read_to_end(
        &mut std::io::Read::take(file, (MAX_ALLOWANCE_HISTORY_FILE_BYTES as u64) + 1),
        &mut raw,
    )
    .map_err(|err| format!("failed to read allowance history {}: {err}", path.display()))?;
    if raw.len() > MAX_ALLOWANCE_HISTORY_FILE_BYTES {
        return remove_corrupt_history_file(&path);
    }
    let Some(mut parsed) = parse_history_file_resilient(&raw) else {
        return remove_corrupt_history_file(&path);
    };
    let prefix = web_history_key_prefix(id);
    let had_matching_key = parsed.raw_keys.iter().any(|key| key.starts_with(&prefix));
    parsed.entries.retain(|key, _| !key.starts_with(&prefix));
    if !had_matching_key && !parsed.dropped_malformed {
        return Ok(false);
    }
    if parsed.entries.is_empty() {
        let removed_file = remove_corrupt_history_file(&path)?;
        return Ok(had_matching_key && removed_file);
    }
    write_history_file_atomic_checked(&dir, &path, &mut parsed.entries)?;
    Ok(had_matching_key)
}

#[cfg(test)]
mod tests {
    use super::{
        ALLOWANCE_HISTORY_SCHEMA_VERSION, HISTORY_FILE_NAME, MAX_ALLOWANCE_HISTORY_FILE_BYTES,
        attach_allowance_history, record_and_attach_allowance_history,
    };
    use pace_core::{
        ALLOWANCE_HISTORY_OFFLINE_GAP_SECS, NonEmptyLabel, ProviderId, ProviderSnapshot,
        ProviderState, Ratio, SourceHealth, WindowDuration, WindowKind, build_dashboard,
        make_quota_window,
    };
    use std::fs;
    use tempfile::TempDir;

    fn label(s: &str) -> NonEmptyLabel {
        NonEmptyLabel::new(s).unwrap_or_else(|_| NonEmptyLabel::fallback())
    }

    fn active_provider(
        id: ProviderId,
        account: Option<&str>,
        used: f64,
        observed_at: u64,
        resets_at: Option<u64>,
    ) -> ProviderSnapshot {
        let elapsed = resets_at.and_then(|ra| {
            let dur = WindowDuration::ROLLING_5H.as_secs();
            let rem = ra.saturating_sub(observed_at).min(dur);
            Ratio::from_parts(dur.saturating_sub(rem), dur).ok()
        });
        let win = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::clamped(used).unwrap_or(Ratio::ZERO),
            elapsed,
            WindowDuration::ROLLING_5H,
            Some(observed_at),
            None,
            None,
        )
        .with_resets_at(resets_at);
        ProviderSnapshot {
            id,
            display_name: label(id.display_name()),
            short_code: label(id.short_code()),
            account_label: account.map(label),
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: Some("/tmp/provider".to_owned()),
            state: ProviderState::Active {
                plan_label: label(id.display_name()),
                windows: vec![win],
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        }
    }

    fn first_history(
        snap: &pace_core::DashboardSnapshot,
    ) -> Result<&[pace_core::AllowanceHistoryPoint], Box<dyn std::error::Error>> {
        let ProviderState::Active {
            allowance_history, ..
        } = &snap.providers[0].state
        else {
            return Err("expected active provider".into());
        };
        Ok(allowance_history)
    }

    #[test]
    fn records_scoped_multi_account_rings_with_reset_and_offline_gap()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let t0 = 1_765_000_000_u64;
        let claude = |acct, used, ts, reset| {
            active_provider(ProviderId::ClaudePro, Some(acct), used, ts, Some(reset))
        };

        let mut s1 = build_dashboard(
            t0,
            vec![
                claude("Personal", 0.40, t0, t0 + 10_000),
                claude("Work", 0.80, t0, t0 + 6_000),
            ],
        );
        record_and_attach_allowance_history(tmp.path(), &mut s1);

        // Personal climbs normally; Work resets (resets_at advances).
        let t1 = t0 + 600;
        let mut s2 = build_dashboard(
            t1,
            vec![
                claude("Personal", 0.55, t1, t0 + 10_000),
                claude("Work", 0.05, t1, t1 + 18_000),
            ],
        );
        record_and_attach_allowance_history(tmp.path(), &mut s2);

        // Personal resumes after an offline gap (> 30m).
        let t2 = t1 + ALLOWANCE_HISTORY_OFFLINE_GAP_SECS + 120;
        let mut s3 = build_dashboard(t2, vec![claude("Personal", 0.70, t2, t0 + 10_000)]);
        record_and_attach_allowance_history(tmp.path(), &mut s3);

        let personal_hist = first_history(&s3)?;
        assert_eq!(personal_hist.len(), 3);
        assert_eq!(personal_hist[0].used_percent, 40);
        assert!(!personal_hist[0].reset_boundary && !personal_hist[0].offline_gap);
        assert_eq!(personal_hist[1].used_percent, 55);
        assert!(!personal_hist[1].reset_boundary && !personal_hist[1].offline_gap);
        assert_eq!(personal_hist[2].used_percent, 70);
        assert!(!personal_hist[2].reset_boundary && personal_hist[2].offline_gap);

        // Read-only attach for Work shows isolated Work history with reset boundary and zero Personal leakage.
        let mut cached_work = build_dashboard(t2, vec![claude("Work", 0.05, t1, t1 + 18_000)]);
        attach_allowance_history(tmp.path(), &mut cached_work);
        let work_hist = first_history(&cached_work)?;
        assert_eq!(work_hist.len(), 2);
        assert_eq!(work_hist[0].used_percent, 80);
        assert_eq!(work_hist[1].used_percent, 5);
        assert!(work_hist[1].reset_boundary && !work_hist[1].offline_gap);

        // Re-recording the exact same observed_at timestamp is idempotent (no duplicate point).
        let mut dup = s3.clone();
        record_and_attach_allowance_history(tmp.path(), &mut dup);
        assert_eq!(first_history(&dup)?, personal_hist);

        // Persisted file contains no secret strings or local file paths.
        let raw = fs::read_to_string(tmp.path().join("pace").join(HISTORY_FILE_NAME))?;
        assert!(raw.contains(&format!(
            "\"schema_version\":{ALLOWANCE_HISTORY_SCHEMA_VERSION}"
        )));
        assert!(!raw.contains("/tmp/provider"));
        Ok(())
    }

    #[test]
    fn rejects_oversized_and_symlinked_history_files() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let pace_dir = tmp.path().join("pace");
        fs::create_dir_all(&pace_dir)?;
        let path = pace_dir.join(HISTORY_FILE_NAME);

        // Oversized file is ignored safely on read-only attach.
        fs::write(&path, vec![b' '; MAX_ALLOWANCE_HISTORY_FILE_BYTES + 16])?;
        let mut snap = build_dashboard(
            1_765_000_000,
            vec![active_provider(
                ProviderId::ClaudePro,
                None,
                0.50,
                1_765_000_000,
                None,
            )],
        );
        attach_allowance_history(tmp.path(), &mut snap);
        let ProviderState::Active {
            allowance_history, ..
        } = &snap.providers[0].state
        else {
            return Err("expected active".into());
        };
        assert_eq!(allowance_history.as_slice(), []);

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            fs::remove_file(&path)?;
            let target = tmp.path().join("outside-target.json");
            fs::write(&target, "untouched")?;
            symlink(&target, &path)?;

            let mut snap2 = build_dashboard(
                1_765_000_000,
                vec![active_provider(
                    ProviderId::ClaudePro,
                    None,
                    0.50,
                    1_765_000_000,
                    None,
                )],
            );
            record_and_attach_allowance_history(tmp.path(), &mut snap2);
            assert_eq!(fs::read_to_string(&target)?, "untouched");
        }
        Ok(())
    }

    fn active_with_source_and_windows(
        id: ProviderId,
        account: Option<&str>,
        source_health: SourceHealth,
        windows: Vec<pace_core::QuotaWindow>,
    ) -> ProviderSnapshot {
        ProviderSnapshot {
            id,
            display_name: label(id.display_name()),
            short_code: label(id.short_code()),
            account_label: account.map(label),
            account_active: None,
            source_health,
            detected_path: Some("/tmp/provider".to_owned()),
            state: ProviderState::Active {
                plan_label: label(id.display_name()),
                windows,
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        }
    }

    fn win_with(
        kind: WindowKind,
        pool: Option<&str>,
        duration: WindowDuration,
        used: f64,
        observed_at: u64,
        resets_at: Option<u64>,
    ) -> pace_core::QuotaWindow {
        let elapsed = resets_at.and_then(|ra| {
            let dur = duration.as_secs();
            let rem = ra.saturating_sub(observed_at).min(dur);
            Ratio::from_parts(dur.saturating_sub(rem), dur).ok()
        });
        make_quota_window(
            kind,
            pool.map(label),
            Ratio::clamped(used).unwrap_or(Ratio::ZERO),
            elapsed,
            duration,
            Some(observed_at),
            None,
            None,
        )
        .with_resets_at(resets_at)
    }

    #[test]
    fn disconnect_clears_web_history_without_touching_local_ring_or_leaking_accounts()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let t0 = 1_765_000_000_u64;
        let claude_5h = |source, used, ts, reset| {
            build_dashboard(
                ts,
                vec![active_with_source_and_windows(
                    ProviderId::ClaudePro,
                    None,
                    source,
                    vec![win_with(
                        WindowKind::Rolling5h,
                        None,
                        WindowDuration::ROLLING_5H,
                        used,
                        ts,
                        Some(reset),
                    )],
                )],
            )
        };

        // Unlabelled local CLI ring and unlabelled web account A ring stay strictly isolated.
        for (idx, (local_pct, web_pct)) in [(0.10, 0.60), (0.15, 0.70), (0.20, 0.80)]
            .into_iter()
            .enumerate()
        {
            let ts = t0 + (idx as u64) * 300;
            let mut local_snap = claude_5h(SourceHealth::LiveLocal, local_pct, ts, t0 + 18_000);
            record_and_attach_allowance_history(tmp.path(), &mut local_snap);

            let mut web_a = claude_5h(SourceHealth::WebSession, web_pct, ts, t0 + 18_000);
            record_and_attach_allowance_history(tmp.path(), &mut web_a);
            let hist_a = first_history(&web_a)?;
            assert_eq!(hist_a.len(), idx + 1);
            assert_eq!(
                hist_a.last().map(|pt| pt.used_percent),
                Some(Ratio::clamped(web_pct)?.percent_rounded())
            );
            assert!(!hist_a.iter().any(|pt| pt.used_percent <= 20));
        }

        // Disconnect web connector for ClaudePro; web history is removed while local CLI remains.
        assert!(crate::web_telemetry::remove_web_telemetry(
            tmp.path(),
            ProviderId::ClaudePro
        )?);

        let t3 = t0 + 1_200;
        let mut web_b = claude_5h(SourceHealth::WebSession, 0.05, t3, t3 + 18_000);
        record_and_attach_allowance_history(tmp.path(), &mut web_b);
        let hist_b = first_history(&web_b)?;
        assert_eq!(hist_b.len(), 1);
        assert_eq!(hist_b[0].used_percent, 5);
        assert!(!hist_b[0].reset_boundary);

        let mut local_read = claude_5h(SourceHealth::LiveLocal, 0.20, t0 + 600, t0 + 18_000);
        attach_allowance_history(tmp.path(), &mut local_read);
        let local_hist = first_history(&local_read)?;
        assert_eq!(
            local_hist
                .iter()
                .map(|pt| pt.used_percent)
                .collect::<Vec<_>>(),
            vec![10, 15, 20]
        );
        Ok(())
    }

    #[test]
    fn separates_window_kinds_and_pools_so_vanishing_5h_never_joins_with_7d()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let t0 = 1_765_000_000_u64;

        let make_google = |ts: u64, include_5h: bool, p5: f64, p7: f64| {
            let mut wins = Vec::new();
            if include_5h {
                wins.push(win_with(
                    WindowKind::Rolling5h,
                    Some("Gemini"),
                    WindowDuration::ROLLING_5H,
                    p5,
                    ts,
                    Some(t0 + 18_000),
                ));
            }
            wins.push(win_with(
                WindowKind::Weekly7d,
                Some("Claude & GPT"),
                WindowDuration::WEEKLY_7D,
                p7,
                ts,
                Some(t0 + 604_800),
            ));
            build_dashboard(
                ts,
                vec![active_with_source_and_windows(
                    ProviderId::GoogleUltra,
                    None,
                    SourceHealth::LiveLocal,
                    wins,
                )],
            )
        };

        let mut s1 = make_google(t0, true, 0.05, 0.98);
        record_and_attach_allowance_history(tmp.path(), &mut s1);
        let mut s2 = make_google(t0 + 300, true, 0.10, 0.98);
        record_and_attach_allowance_history(tmp.path(), &mut s2);
        assert_eq!(
            first_history(&s2)?
                .iter()
                .map(|pt| (pt.window_kind, pt.used_percent))
                .collect::<Vec<_>>(),
            vec![
                (Some(WindowKind::Rolling5h), 5),
                (Some(WindowKind::Rolling5h), 10)
            ]
        );

        // Once 5h disappears, 7d attaches strictly its own ring (never [5, 10, 100]).
        let mut s3 = make_google(t0 + 600, false, 0.0, 1.0);
        record_and_attach_allowance_history(tmp.path(), &mut s3);
        let hist7 = first_history(&s3)?;
        assert_eq!(
            hist7
                .iter()
                .map(|pt| (pt.window_kind, pt.used_percent))
                .collect::<Vec<_>>(),
            vec![
                (Some(WindowKind::Weekly7d), 98),
                (Some(WindowKind::Weekly7d), 98),
                (Some(WindowKind::Weekly7d), 100),
            ]
        );
        assert!(hist7.iter().all(|pt| !pt.reset_boundary));

        // First-time 7d window after 5h vanishes starts cleanly with 1 point.
        let tmp_fresh = TempDir::new()?;
        let mut f1 = build_dashboard(
            t0,
            vec![active_with_source_and_windows(
                ProviderId::GoogleUltra,
                None,
                SourceHealth::LiveLocal,
                vec![win_with(
                    WindowKind::Rolling5h,
                    Some("Gemini"),
                    WindowDuration::ROLLING_5H,
                    0.05,
                    t0,
                    Some(t0 + 18_000),
                )],
            )],
        );
        record_and_attach_allowance_history(tmp_fresh.path(), &mut f1);
        let mut f2 = make_google(t0 + 300, false, 0.0, 1.0);
        record_and_attach_allowance_history(tmp_fresh.path(), &mut f2);
        let fresh7 = first_history(&f2)?;
        assert_eq!(fresh7.len(), 1);
        assert_eq!(fresh7[0].window_kind, Some(WindowKind::Weekly7d));
        assert_eq!(fresh7[0].used_percent, 100);
        Ok(())
    }

    fn single_window_dash(
        id: ProviderId,
        kind: WindowKind,
        pool: Option<&str>,
        duration: WindowDuration,
        used: f64,
        ts: u64,
        reset: u64,
    ) -> pace_core::DashboardSnapshot {
        build_dashboard(
            ts,
            vec![active_with_source_and_windows(
                id,
                None,
                SourceHealth::LiveLocal,
                vec![win_with(kind, pool, duration, used, ts, Some(reset))],
            )],
        )
    }

    #[test]
    fn monthly_ring_stays_continuous_across_calendar_months_while_non_monthly_durations_stay_distinct()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let feb_dur = WindowDuration::new(28 * 86_400)?;
        let mar_dur = WindowDuration::new(31 * 86_400)?;
        let feb_reset = 1_772_323_200_u64; // 2026-03-01T00:00:00Z
        let mar_reset = 1_775_001_600_u64; // 2026-04-01T00:00:00Z
        let t_feb = feb_reset - 3_600;
        let t_mar = feb_reset + 3_600;

        let mut feb_snap = single_window_dash(
            ProviderId::GitHubCopilot,
            WindowKind::Monthly,
            Some("Premium"),
            feb_dur,
            0.82,
            t_feb,
            feb_reset,
        );
        record_and_attach_allowance_history(tmp.path(), &mut feb_snap);

        let mut mar_snap = single_window_dash(
            ProviderId::GitHubCopilot,
            WindowKind::Monthly,
            Some("Premium"),
            mar_dur,
            0.04,
            t_mar,
            mar_reset,
        );
        record_and_attach_allowance_history(tmp.path(), &mut mar_snap);
        let hist = first_history(&mar_snap)?;
        assert_eq!(hist.len(), 2);
        assert_eq!(hist[0].used_percent, 82);
        assert_eq!(hist[1].used_percent, 4);
        assert!(hist[1].reset_boundary);

        // Distinct Rolling5h (1h vs 5h) and DailyApi (12h vs 24h) durations remain isolated.
        let t0 = 1_765_000_000_u64;
        let mut r1h = single_window_dash(
            ProviderId::ClaudePro,
            WindowKind::Rolling5h,
            None,
            WindowDuration::new(3_600)?,
            0.65,
            t0,
            t0 + 3_600,
        );
        record_and_attach_allowance_history(tmp.path(), &mut r1h);
        let mut r5h = single_window_dash(
            ProviderId::ClaudePro,
            WindowKind::Rolling5h,
            None,
            WindowDuration::ROLLING_5H,
            0.15,
            t0 + 300,
            t0 + 18_000,
        );
        record_and_attach_allowance_history(tmp.path(), &mut r5h);
        assert_eq!(first_history(&r5h)?.len(), 1);
        assert_eq!(first_history(&r5h)?[0].used_percent, 15);

        let mut d12 = single_window_dash(
            ProviderId::OpenCodeGo,
            WindowKind::DailyApi,
            None,
            WindowDuration::new(43_200)?,
            0.70,
            t0,
            t0 + 43_200,
        );
        record_and_attach_allowance_history(tmp.path(), &mut d12);
        let mut d24 = single_window_dash(
            ProviderId::OpenCodeGo,
            WindowKind::DailyApi,
            None,
            WindowDuration::DAILY_24H,
            0.22,
            t0 + 300,
            t0 + 86_400,
        );
        record_and_attach_allowance_history(tmp.path(), &mut d24);
        assert_eq!(first_history(&d24)?.len(), 1);
        assert_eq!(first_history(&d24)?[0].used_percent, 22);
        Ok(())
    }

    #[test]
    fn resilient_history_loader_preserves_valid_scopes_and_points_when_one_entry_is_malformed()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let pace_dir = tmp.path().join("pace");
        fs::create_dir_all(&pace_dir)?;
        let path = pace_dir.join(HISTORY_FILE_NAME);
        let t0 = 1_765_000_000_u64;

        let claude_key = super::history_scope_key(
            ProviderId::ClaudePro,
            None,
            "local",
            WindowKind::Rolling5h,
            WindowDuration::ROLLING_5H.as_secs(),
            None,
            None,
        );
        let codex_key = super::history_scope_key(
            ProviderId::ChatGptPlus,
            None,
            "local",
            WindowKind::Rolling5h,
            WindowDuration::ROLLING_5H.as_secs(),
            None,
            None,
        );
        let broken_scope_key = super::history_scope_key(
            ProviderId::GrokUltra,
            None,
            "local",
            WindowKind::Rolling5h,
            WindowDuration::ROLLING_5H.as_secs(),
            None,
            None,
        );

        let payload = serde_json::json!({
            "schema_version": ALLOWANCE_HISTORY_SCHEMA_VERSION,
            "entries": {
                claude_key: {
                    "points": [
                        { "observed_at_unix_secs": t0, "used_percent": 30, "window_kind": "rolling_5h" },
                        { "observed_at_unix_secs": t0 + 300, "used_percent": 150, "window_kind": "rolling_5h" },
                        { "observed_at_unix_secs": t0 + 600, "used_percent": 45, "window_kind": "rolling_5h" }
                    ]
                },
                codex_key: {
                    "points": [
                        { "observed_at_unix_secs": t0, "used_percent": 18, "window_kind": "rolling_5h" }
                    ]
                },
                broken_scope_key: "not-a-ring-object"
            }
        });
        fs::write(&path, serde_json::to_string(&payload)?)?;

        let mut snap = build_dashboard(
            t0 + 900,
            vec![
                active_provider(ProviderId::ClaudePro, None, 0.50, t0 + 900, None),
                active_provider(ProviderId::ChatGptPlus, None, 0.20, t0 + 900, None),
            ],
        );
        attach_allowance_history(tmp.path(), &mut snap);

        let ProviderState::Active {
            allowance_history: claude_hist,
            ..
        } = &snap.providers[0].state
        else {
            return Err("expected active claude".into());
        };
        assert_eq!(
            claude_hist
                .iter()
                .map(|pt| pt.used_percent)
                .collect::<Vec<_>>(),
            vec![30, 45]
        );

        let ProviderState::Active {
            allowance_history: codex_hist,
            ..
        } = &snap.providers[1].state
        else {
            return Err("expected active codex".into());
        };
        assert_eq!(
            codex_hist
                .iter()
                .map(|pt| pt.used_percent)
                .collect::<Vec<_>>(),
            vec![18]
        );
        Ok(())
    }

    #[test]
    fn forward_clock_skew_in_persisted_history_prunes_and_resumes_recording()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let t0 = 1_765_000_000_u64;
        let t_future = t0 + 7_200;

        let mut s1 = build_dashboard(
            t0,
            vec![active_provider(ProviderId::ClaudePro, None, 0.25, t0, None)],
        );
        record_and_attach_allowance_history(tmp.path(), &mut s1);

        // Simulate a temporary forward system clock jump writing a future point.
        let mut s_future = build_dashboard(
            t_future,
            vec![active_provider(
                ProviderId::ClaudePro,
                None,
                0.88,
                t_future,
                None,
            )],
        );
        record_and_attach_allowance_history(tmp.path(), &mut s_future);
        assert_eq!(first_history(&s_future)?.len(), 2);

        // Read-only attach after clock returns hides the bogus future point.
        let mut read_back = build_dashboard(
            t0 + 180,
            vec![active_provider(
                ProviderId::ClaudePro,
                None,
                0.35,
                t0 + 180,
                None,
            )],
        );
        attach_allowance_history(tmp.path(), &mut read_back);
        assert_eq!(
            first_history(&read_back)?
                .iter()
                .map(|pt| pt.used_percent)
                .collect::<Vec<_>>(),
            vec![25]
        );

        // Recording after clock returns prunes the future point and appends cleanly.
        record_and_attach_allowance_history(tmp.path(), &mut read_back);
        let hist = first_history(&read_back)?;
        assert_eq!(
            hist.iter()
                .map(|pt| (pt.observed_at_unix_secs, pt.used_percent))
                .collect::<Vec<_>>(),
            vec![(t0, 25), (t0 + 180, 35)]
        );
        Ok(())
    }

    fn seed_claude_web_telemetry(
        cache_root: &std::path::Path,
        t0: u64,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::web_telemetry::{
            WEB_TELEMETRY_SCHEMA_VERSION, WebTelemetryFile, WebTelemetrySource, WebTelemetryWindow,
            write_web_telemetry_atomic,
        };
        write_web_telemetry_atomic(
            cache_root,
            &WebTelemetryFile {
                schema_version: WEB_TELEMETRY_SCHEMA_VERSION,
                provider: ProviderId::ClaudePro,
                source: WebTelemetrySource::Webview,
                plan_label: "Claude Pro".to_owned(),
                account_label: None,
                captured_at_unix_secs: t0,
                windows: vec![WebTelemetryWindow {
                    kind: WindowKind::Rolling5h,
                    pool_label: None,
                    used_ratio: 0.60,
                    elapsed_ratio: None,
                    window_secs: Some(WindowDuration::ROLLING_5H.as_secs()),
                    resets_at_unix: Some(t0 + 10_000),
                    resets_at_iso: None,
                    cost_usd: None,
                    budget_usd: None,
                }],
                error_note: None,
                unsupported_note: None,
                reset_tokens: None,
            },
        )?;
        Ok(())
    }

    #[test]
    fn disconnect_under_history_lock_prevents_inflight_writer_from_recreating_web_ring()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::fs_adapter::RealFileSystem;
        use crate::web_telemetry::{remove_web_telemetry, web_telemetry_state_fingerprint};
        use std::sync::mpsc;

        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let pace_dir = cache_root.join("pace");
        fs::create_dir_all(&pace_dir)?;
        let t0 = 1_765_000_000_u64;
        seed_claude_web_telemetry(&cache_root, t0)?;

        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let expected_fp = web_telemetry_state_fingerprint(&fs_handle);

        // Hold `allowance-history.lock` to simulate an interleaved Disconnect running right before
        // the in-flight writer acquires the history lock.
        let held_lock = super::acquire_history_lock(&pace_dir).ok_or("failed to acquire lock")?;
        let (started_tx, started_rx) = mpsc::channel();
        let cache_for_writer = cache_root.clone();
        let home_for_writer = tmp.path().to_string_lossy().into_owned();
        let writer = std::thread::spawn(move || {
            let writer_fs = RealFileSystem::with_home(home_for_writer);
            let mut snap = build_dashboard(
                t0 + 60,
                vec![
                    active_with_source_and_windows(
                        ProviderId::ClaudePro,
                        None,
                        SourceHealth::WebSession,
                        vec![win_with(
                            WindowKind::Rolling5h,
                            None,
                            WindowDuration::ROLLING_5H,
                            0.60,
                            t0,
                            Some(t0 + 10_000),
                        )],
                    ),
                    active_with_source_and_windows(
                        ProviderId::ChatGptPlus,
                        None,
                        SourceHealth::LiveLocal,
                        vec![win_with(
                            WindowKind::Rolling5h,
                            None,
                            WindowDuration::ROLLING_5H,
                            0.25,
                            t0 + 60,
                            Some(t0 + 18_000),
                        )],
                    ),
                ],
            );
            let _ = started_tx.send(());
            super::record_and_attach_allowance_history_if_web_unchanged(
                &cache_for_writer,
                &mut snap,
                || web_telemetry_state_fingerprint(&writer_fs) == expected_fp,
            )
        });

        started_rx.recv()?;
        fs::remove_file(crate::web_telemetry::web_telemetry_path(
            &cache_root,
            ProviderId::ClaudePro,
        ))?;
        drop(held_lock);

        let web_unchanged = writer.join().map_err(|_| "writer thread panicked")?;
        assert!(
            !web_unchanged,
            "writer must observe changed web telemetry fingerprint under allowance-history.lock"
        );
        let _ = remove_web_telemetry(&cache_root, ProviderId::ClaudePro)?;

        let entries = super::read_history_file_nofollow(&pace_dir.join(HISTORY_FILE_NAME))
            .unwrap_or_default();
        assert!(
            !entries.keys().any(|k| k.starts_with("claude-pro|web|")),
            "disconnected web ring must not be written back: {entries:?}"
        );
        assert!(
            entries.keys().any(|k| k.starts_with("chatgpt-plus|local|")),
            "unrelated local CLI ring should still persist cleanly: {entries:?}"
        );
        Ok(())
    }

    #[test]
    fn budget_limit_change_starts_fresh_history_ring_without_false_reset()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let t0 = 1_765_000_000_u64;
        let mk_budget_snap =
            |ts: u64, spent: f64, limit: f64| -> Result<_, Box<dyn std::error::Error>> {
                let win = pace_core::make_budget_quota_window(
                    pace_core::UsdAmount::new(spent)?,
                    pace_core::UsdAmount::new(limit)?,
                    pace_core::BudgetPeriod::Daily,
                    None,
                    ts,
                    0,
                    Some(ts),
                )?;
                Ok(build_dashboard(
                    ts,
                    vec![ProviderSnapshot {
                        id: ProviderId::GrokUltra,
                        display_name: label("Grok"),
                        short_code: label("Grok"),
                        account_label: None,
                        account_active: None,
                        source_health: SourceHealth::LiveLocal,
                        detected_path: None,
                        state: ProviderState::Active {
                            plan_label: label("Local budget"),
                            windows: vec![win],
                            sparkline: Vec::new(),
                            allowance_history: Vec::new(),
                            top_attribution: None,
                        },
                        last_attempt: None,
                        reset_tokens: None,
                        quota_model: Some(pace_core::QuotaModel::CreditBalance),
                        credit_balances: Vec::new(),
                    }],
                ))
            };

        let mut s1 = mk_budget_snap(t0, 8.0, 10.0)?;
        record_and_attach_allowance_history(tmp.path(), &mut s1);
        let mut s2 = mk_budget_snap(t0 + 60, 8.0, 20.0)?;
        record_and_attach_allowance_history(tmp.path(), &mut s2);

        let ProviderState::Active {
            allowance_history: h2,
            ..
        } = &s2.providers[0].state
        else {
            return Err("expected active provider".into());
        };
        assert_eq!(h2.len(), 1);
        assert_eq!(h2[0].used_percent, 40);
        assert!(!h2[0].reset_boundary);

        let mut s1_again = mk_budget_snap(t0 + 120, 8.0, 10.0)?;
        attach_allowance_history(tmp.path(), &mut s1_again);
        let ProviderState::Active {
            allowance_history: h1,
            ..
        } = &s1_again.providers[0].state
        else {
            return Err("expected active provider".into());
        };
        assert_eq!(h1.len(), 1);
        assert_eq!(h1[0].used_percent, 80);
        Ok(())
    }
}
