use crate::cache::{
    CacheLoad, find_cached_entry, join_path, load_usage_cache, make_degraded, make_unconfigured,
    snapshot_from_cached_account,
};
use crate::fs_adapter::{NullCommandRunner, RealCommandRunner, RealFileSystem, SystemClock};
use crate::{
    aider, chatgpt_plus, claude_pro, cursor, github_copilot, google_ultra, grok_ultra, kimi_local,
    opencode_go,
};
use pace_core::{
    Clock, CommandRunner, DashboardSnapshot, FileSystem, ObservedWarning, ProviderDescriptor,
    ProviderId, ProviderSnapshot, ProviderState, QuotaModel, QuotaWindow, Ratio, SourceHealth,
    VirtualClock, build_dashboard, extract_observed_warning, pacing::make_quota_window,
};
use serde::{Deserialize, Serialize};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::thread;
use tempfile::NamedTempFile;

const SNAPSHOT_INSTANT_MAX_AGE_SECS: u64 = 86_400;
/// Warm cache TTL in seconds for ambient CLI status reads (`pace status` without `--fresh`).
pub const AMBIENT_WARM_TTL_SECS: u64 = 30;
/// Maximum age in seconds for serving a stale-but-usable cached snapshot on ambient CLI reads.
pub const AMBIENT_STALE_MAX_AGE_SECS: u64 = SNAPSHOT_INSTANT_MAX_AGE_SECS;
/// Minimum cooldown in seconds between detached background refresh triggers for ambient CLI reads.
pub const BACKGROUND_REFRESH_COOLDOWN_SECS: u64 = 30;
/// Environment variable that disables detached background refreshes on stale ambient cache hits.
pub const BACKGROUND_REFRESH_DISABLE_ENV: &str = "PACE_NO_BACKGROUND_REFRESH";
/// Grace window in seconds for retaining recent active telemetry across transient CLI timeouts.
pub const RECENT_LIVE_GRACE_SECS: u64 = 600;
pub(crate) const MAX_SNAPSHOT_FILE_BYTES: usize = 2 * 1024 * 1024;
const AMBIENT_REFRESH_LOCK_FILE: &str = "ambient-refresh.lock";
const MAX_REFRESH_LOCK_BYTES: usize = 128;
const BACKGROUND_REFRESH_LOCK_WAIT_MS: u64 = 250;
const BACKGROUND_REFRESH_LOCK_POLL_MS: u64 = 10;
const MAX_RETAINED_OBSERVATIONS: usize = 32;
const MAX_OBSERVATIONS_FILE_BYTES: usize = 256 * 1024;
const OBSERVATIONS_SCHEMA_VERSION: u32 = 1;

/// Cache path taken by an ambient CLI status read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AmbientCacheOutcome {
    /// Returned from warm cache (`<= 30s`) with zero provider probes spawned.
    WarmHit,
    /// Returned immediately from a cached snapshot past the warm TTL (`> 30s` and `<= 24h`) with
    /// clocks advanced and a deduplicated background refresh scheduled when enabled. Healthy
    /// readings stay unflagged while observation age is under `STALE_OBSERVATION_SECS` (`600s`);
    /// live sources are demoted to `SnapshotCache` with stale metadata once a window expires or
    /// observation age reaches `600s`.
    StaleHit,
    /// Cache was missing, expired (`> 24h`), corrupt, or failed auth/web fingerprint validation;
    /// ran a bounded live probe and persisted the fresh snapshot.
    ColdMiss,
}

/// Result of an ambient cache-first status probe.
#[derive(Debug, Clone)]
pub struct AmbientProbeResult {
    /// Snapshot ready to render for the caller.
    pub snapshot: DashboardSnapshot,
    /// Which cache path produced `snapshot`.
    pub outcome: AmbientCacheOutcome,
    /// `true` when this call launched a deduplicated detached background refresh.
    pub background_refresh_triggered: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AdvanceLivePolicy {
    /// Keep live source health unchanged (used while normalizing parallel in-flight probes).
    PreserveLive,
    /// Demote live sources (`LiveLocal`, `WebSession`, `BrowserExtension`) when a window expired
    /// or observation age reached `STALE_OBSERVATION_SECS` (`600s`).
    DemoteIfExpiredOrAged,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RetainedObservationsFile {
    schema_version: u32,
    #[serde(default)]
    observations: Vec<ObservedWarning>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedSnapshotFile {
    #[serde(flatten)]
    snapshot: DashboardSnapshot,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    claude_auth: Option<claude_pro::ClaudeSnapshotAuth>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    claude_statusline_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    web_state_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    budgets_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plugins_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auth_index_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tier_b_slot_gens: Vec<crate::tier_b_balance::CachedTierBSlotGen>,
}

/// Shared runtime inputs supplied to each provider adapter during a probe sweep.
pub struct ProviderProbeContext<'a> {
    /// Filesystem boundary.
    pub fs: &'a dyn FileSystem,
    /// Subprocess execution boundary.
    pub cmd: &'a dyn CommandRunner,
    /// Clock boundary.
    pub clock: &'a dyn Clock,
    /// Preloaded `usage.json` cache state shared across adapters.
    pub cache: &'a CacheLoad,
    /// Optional cache root where adapters may persist provider-specific caches.
    pub persist_cache_root: Option<&'a Path>,
    /// Whether macOS Keychain access is permitted during this probe.
    pub allow_macos_keychain: bool,
    /// Whether per-provider fresh caches should be bypassed.
    pub force_live: bool,
    /// OS or fixture secret store for opt-in Tier B API-key adapters.
    pub secret_store: &'a dyn pace_core::SecretStore,
    /// Preloaded non-secret slot index from `auth-index.json`.
    pub auth_index: &'a crate::secret_store::AuthIndex,
}

/// Exact Tier B slot identity resolved during a sweep for mid-sweep pruning and conflict checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TierBProbedSlot {
    pub(crate) provider: ProviderId,
    pub(crate) account_label: String,
    pub(crate) region: Option<crate::secret_store::ApiRegion>,
    pub(crate) key_scope: Option<crate::secret_store::AuthKeyScope>,
    pub(crate) revision: u64,
    pub(crate) cred_fingerprint: Option<String>,
    pub(crate) slot_epoch: Option<u64>,
    pub(crate) balance_observed_at: Option<u64>,
    pub(crate) balance_publish_seq: Option<u64>,
    pub(crate) pre_unauth_seq: Option<u64>,
    pub(crate) pre_publish_floor: u64,
    pub(crate) pre_slot_publish_seq: Option<u64>,
    pub(crate) aborted_mid_sweep: bool,
}

/// Raw probe output produced by a [`ProviderAdapter`] before web-telemetry merging.
pub struct ProviderProbeOutcome {
    /// Primary provider snapshot.
    pub snapshot: ProviderSnapshot,
    /// Additional named-account snapshots emitted by multi-slot adapters.
    pub extra_snapshots: Vec<ProviderSnapshot>,
    /// Optional Claude OAuth auth metadata for snapshot cache validation.
    pub(crate) claude_auth: Option<claude_pro::ClaudeSnapshotAuth>,
    /// Observed Claude statusline content fingerprint from the same read as the probe.
    pub(crate) claude_statusline_fp: Option<String>,
    /// Whether the primary snapshot originated from `claude-statusline.json`.
    pub(crate) claude_statusline_source: claude_pro::ClaudeStatuslineSource,
    /// Typed timeout override (`Some(true)` only on execution timeout; `None` keeps built-in heuristic).
    pub(crate) execution_timed_out: Option<bool>,
    /// Exact Tier B slot `(region, revision)` pairs probed during this adapter call.
    pub(crate) tier_b_slots: Vec<TierBProbedSlot>,
}

impl ProviderProbeOutcome {
    /// Constructs a probe outcome with no Claude OAuth cache-key metadata or extra accounts.
    #[must_use]
    pub const fn new(snapshot: ProviderSnapshot) -> Self {
        Self {
            snapshot,
            extra_snapshots: Vec::new(),
            claude_auth: None,
            claude_statusline_fp: None,
            claude_statusline_source: claude_pro::ClaudeStatuslineSource::None,
            execution_timed_out: None,
            tier_b_slots: Vec::new(),
        }
    }

    /// Attaches an explicit execution-timeout flag overriding substring matching on `Degraded`.
    #[must_use]
    pub const fn with_execution_timed_out(mut self, timed_out: bool) -> Self {
        self.execution_timed_out = Some(timed_out);
        self
    }

    /// Attaches additional named-account snapshots produced by a multi-slot adapter.
    #[must_use]
    pub fn with_extra_snapshots(mut self, extra_snapshots: Vec<ProviderSnapshot>) -> Self {
        self.extra_snapshots = extra_snapshots;
        self
    }

    /// Attaches exact Tier B slot identities probed during this adapter call.
    #[must_use]
    pub(crate) fn with_tier_b_slots(mut self, tier_b_slots: Vec<TierBProbedSlot>) -> Self {
        self.tier_b_slots = tier_b_slots;
        self
    }
}

/// Typed probe contract implemented by each built-in Tier-1 provider adapter.
pub trait ProviderAdapter: Send + Sync {
    /// Static metadata descriptor for this provider.
    fn descriptor(&self) -> ProviderDescriptor;

    /// Fast presence path used on cold-miss placeholders (may inspect bounded config index metadata).
    fn detect_presence(&self, fs: &dyn FileSystem) -> Option<String>;

    /// Executes the provider probe against `ctx`.
    fn probe(&self, ctx: &ProviderProbeContext<'_>) -> ProviderProbeOutcome;
}

/// Ordered registry of built-in provider adapters executed in parallel during sweeps.
pub struct ProviderRegistry {
    adapters: Vec<Box<dyn ProviderAdapter>>,
}

struct ClaudeAdapter;
struct GoogleAdapter;
struct ChatGptAdapter;
struct OpenCodeAdapter;
struct GrokAdapter;
struct CopilotAdapter;

struct CustomPluginAdapter {
    entry: crate::custom_plugins::CustomPluginEntry,
    config_path: PathBuf,
}

impl ProviderAdapter for CustomPluginAdapter {
    fn descriptor(&self) -> ProviderDescriptor {
        let mut desc = self.entry.provider_id().descriptor();
        desc.display_name = std::borrow::Cow::Owned(self.entry.display_name.to_string());
        desc.short_code = std::borrow::Cow::Owned(self.entry.short_code.to_string());
        desc
    }
    fn detect_presence(&self, _fs: &dyn FileSystem) -> Option<String> {
        Some(self.config_path.to_string_lossy().into_owned())
    }
    fn probe(&self, ctx: &ProviderProbeContext<'_>) -> ProviderProbeOutcome {
        let (snapshot, timed_out) = crate::custom_plugins::execute_custom_plugin_with_timeout_flag(
            &self.entry,
            Some(&self.config_path),
            ctx.cmd,
            ctx.clock,
        );
        ProviderProbeOutcome::new(snapshot).with_execution_timed_out(timed_out)
    }
}

fn detect_home_subdir(fs: &dyn FileSystem, rel: &[&str]) -> Option<String> {
    fs.home_dir()
        .map(|h| join_path(h, rel))
        .filter(|path| fs.is_dir(path))
}

impl ProviderAdapter for ClaudeAdapter {
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderId::ClaudePro.descriptor()
    }
    fn detect_presence(&self, fs: &dyn FileSystem) -> Option<String> {
        detect_home_subdir(fs, &[".claude"])
    }
    fn probe(&self, ctx: &ProviderProbeContext<'_>) -> ProviderProbeOutcome {
        let out = claude_pro::probe_with_auth_statusline_and_options(
            ctx.fs,
            ctx.cmd,
            ctx.clock,
            ctx.cache,
            ctx.persist_cache_root,
            ctx.allow_macos_keychain,
        );
        ProviderProbeOutcome {
            snapshot: out.snapshot,
            extra_snapshots: Vec::new(),
            claude_auth: Some(out.auth),
            claude_statusline_fp: out.statusline_fp,
            claude_statusline_source: out.statusline_source,
            execution_timed_out: None,
            tier_b_slots: Vec::new(),
        }
    }
}

impl ProviderAdapter for GoogleAdapter {
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderId::GoogleUltra.descriptor()
    }
    fn detect_presence(&self, fs: &dyn FileSystem) -> Option<String> {
        detect_home_subdir(fs, &[".gemini"])
    }
    fn probe(&self, ctx: &ProviderProbeContext<'_>) -> ProviderProbeOutcome {
        ProviderProbeOutcome::new(google_ultra::probe_with_cache(
            ctx.fs, ctx.cmd, ctx.clock, ctx.cache,
        ))
    }
}

impl ProviderAdapter for ChatGptAdapter {
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderId::ChatGptPlus.descriptor()
    }
    fn detect_presence(&self, fs: &dyn FileSystem) -> Option<String> {
        detect_home_subdir(fs, &[".codex"])
    }
    fn probe(&self, ctx: &ProviderProbeContext<'_>) -> ProviderProbeOutcome {
        ProviderProbeOutcome::new(chatgpt_plus::probe_with_cache(
            ctx.fs, ctx.cmd, ctx.clock, ctx.cache,
        ))
    }
}

impl ProviderAdapter for OpenCodeAdapter {
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderId::OpenCodeGo.descriptor()
    }
    fn detect_presence(&self, fs: &dyn FileSystem) -> Option<String> {
        detect_home_subdir(fs, &[".config", "opencode"])
    }
    fn probe(&self, ctx: &ProviderProbeContext<'_>) -> ProviderProbeOutcome {
        ProviderProbeOutcome::new(opencode_go::probe_with_cache(
            ctx.fs, ctx.cmd, ctx.clock, ctx.cache,
        ))
    }
}

impl ProviderAdapter for GrokAdapter {
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderId::GrokUltra.descriptor()
    }
    fn detect_presence(&self, fs: &dyn FileSystem) -> Option<String> {
        detect_home_subdir(fs, &[".grok"])
    }
    fn probe(&self, ctx: &ProviderProbeContext<'_>) -> ProviderProbeOutcome {
        ProviderProbeOutcome::new(grok_ultra::probe_with_cache(
            ctx.fs, ctx.cmd, ctx.clock, ctx.cache,
        ))
    }
}

impl ProviderAdapter for CopilotAdapter {
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderId::GitHubCopilot.descriptor()
    }
    fn detect_presence(&self, fs: &dyn FileSystem) -> Option<String> {
        github_copilot::detect_local_copilot_path(fs)
    }
    fn probe(&self, ctx: &ProviderProbeContext<'_>) -> ProviderProbeOutcome {
        ProviderProbeOutcome::new(github_copilot::probe_with_cache_and_options(
            ctx.fs,
            ctx.cmd,
            ctx.clock,
            ctx.cache,
            ctx.persist_cache_root,
            ctx.force_live,
        ))
    }
}

struct KimiAdapter;
struct CursorAdapter;
struct AiderAdapter;
struct OpenRouterAdapter;
struct DeepSeekAdapter;

impl ProviderAdapter for KimiAdapter {
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderId::Kimi.descriptor()
    }
    fn detect_presence(&self, fs: &dyn FileSystem) -> Option<String> {
        kimi_local::detect_local_kimi_path(fs)
    }
    fn probe(&self, ctx: &ProviderProbeContext<'_>) -> ProviderProbeOutcome {
        crate::moonshot_api::probe_slots(ctx)
    }
}

impl ProviderAdapter for CursorAdapter {
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderId::Cursor.descriptor()
    }
    fn detect_presence(&self, fs: &dyn FileSystem) -> Option<String> {
        cursor::detect_local_cursor_path(fs)
    }
    fn probe(&self, ctx: &ProviderProbeContext<'_>) -> ProviderProbeOutcome {
        ProviderProbeOutcome::new(cursor::probe_with_cache(
            ctx.fs, ctx.cmd, ctx.clock, ctx.cache,
        ))
    }
}

impl ProviderAdapter for AiderAdapter {
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderId::Aider.descriptor()
    }
    fn detect_presence(&self, fs: &dyn FileSystem) -> Option<String> {
        aider::detect_local_aider_path(fs)
    }
    fn probe(&self, ctx: &ProviderProbeContext<'_>) -> ProviderProbeOutcome {
        ProviderProbeOutcome::new(aider::probe_with_cache(
            ctx.fs, ctx.cmd, ctx.clock, ctx.cache,
        ))
    }
}

impl ProviderAdapter for OpenRouterAdapter {
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderId::OpenRouter.descriptor()
    }
    fn detect_presence(&self, _fs: &dyn FileSystem) -> Option<String> {
        None
    }
    fn probe(&self, ctx: &ProviderProbeContext<'_>) -> ProviderProbeOutcome {
        crate::openrouter::probe_slots(ctx)
    }
}

impl ProviderAdapter for DeepSeekAdapter {
    fn descriptor(&self) -> ProviderDescriptor {
        ProviderId::DeepSeek.descriptor()
    }
    fn detect_presence(&self, _fs: &dyn FileSystem) -> Option<String> {
        None
    }
    fn probe(&self, ctx: &ProviderProbeContext<'_>) -> ProviderProbeOutcome {
        crate::deepseek::probe_slots(ctx)
    }
}

impl ProviderRegistry {
    /// Creates a registry from an ordered list of adapters.
    #[must_use]
    pub const fn new(adapters: Vec<Box<dyn ProviderAdapter>>) -> Self {
        Self { adapters }
    }

    /// Returns the default registry containing the 6 core providers, 3 optional Tier A local
    /// adapters, and 2 optional Tier B balance adapters (`Kimi` handles both tiers).
    #[must_use]
    pub fn default_builtin() -> Self {
        Self::new(vec![
            Box::new(ClaudeAdapter),
            Box::new(GoogleAdapter),
            Box::new(ChatGptAdapter),
            Box::new(OpenCodeAdapter),
            Box::new(GrokAdapter),
            Box::new(CopilotAdapter),
            Box::new(KimiAdapter),
            Box::new(CursorAdapter),
            Box::new(AiderAdapter),
            Box::new(OpenRouterAdapter),
            Box::new(DeepSeekAdapter),
        ])
    }

    /// Returns registered adapters in execution order.
    #[must_use]
    pub fn adapters(&self) -> &[Box<dyn ProviderAdapter>] {
        &self.adapters
    }

    /// Number of registered adapters.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.adapters.len()
    }

    /// Returns `true` when no adapters are registered.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.adapters.is_empty()
    }
}

fn panicked_provider_result(
    fs: &dyn FileSystem,
    clock: &dyn Clock,
    id: ProviderId,
) -> (
    ProviderSnapshot,
    Vec<ProviderSnapshot>,
    u64,
    Option<claude_pro::ClaudeSnapshotAuth>,
) {
    tracing::error!(provider = id.cli_slug(), "provider probe thread panicked");
    let merged = crate::web_telemetry::merge_with_web_telemetry(
        fs,
        clock,
        make_degraded(id, None, "provider probe thread panicked"),
    );
    (merged, Vec::new(), clock.now_unix_secs(), None)
}

fn assign_quota_models(providers: &mut [ProviderSnapshot]) {
    for provider in providers {
        if let ProviderState::Active { windows, .. } = &provider.state {
            if provider.quota_model.is_some() {
                continue;
            }
            let all_budgeted =
                !windows.is_empty() && windows.iter().all(|w| w.budget_usd.is_some());
            provider.quota_model = Some(if all_budgeted {
                QuotaModel::CreditBalance
            } else {
                provider.id.capabilities().quota_model
            });
        }
    }
}

fn retain_visible_providers(providers: &mut Vec<ProviderSnapshot>) {
    providers.retain(|p| {
        p.id.capabilities().always_present
            || !matches!(p.state, ProviderState::Unconfigured { .. })
            || (matches!(p.id, ProviderId::Custom(_))
                && p.source_health == SourceHealth::DetectedNoApi)
            || (p.source_health == SourceHealth::DetectedNoApi
                && p.detected_path.is_some()
                && p.last_attempt.is_none())
    });
}

type ConfiguredAccountSet = std::collections::BTreeSet<(ProviderId, String)>;

fn configured_accounts_from_index(fs: &dyn FileSystem) -> ConfiguredAccountSet {
    load_auth_index_or_empty(fs)
        .entries
        .into_iter()
        .map(|e| (e.provider_id, e.account_label))
        .collect()
}

fn configured_accounts_from_slots(probed_slots: &TierBSlotMap) -> ConfiguredAccountSet {
    probed_slots.keys().cloned().collect()
}

fn normalize_account_active_with_configured(
    providers: &mut [ProviderSnapshot],
    configured_set: &ConfiguredAccountSet,
) {
    let mut groups: std::collections::BTreeMap<ProviderId, Vec<usize>> =
        std::collections::BTreeMap::new();
    for (idx, p) in providers.iter().enumerate() {
        groups.entry(p.id).or_default().push(idx);
    }
    for (id, indices) in groups {
        if indices.len() == 1 {
            if let Some(&idx) = indices.first()
                && let Some(p) = providers.get_mut(idx)
            {
                p.account_active = None;
            }
            continue;
        }
        let configured: Vec<usize> = indices
            .iter()
            .copied()
            .filter(|&idx| {
                providers
                    .get(idx)
                    .and_then(|p| p.account_label.as_ref())
                    .is_some_and(|acct| configured_set.contains(&(id, acct.as_str().to_owned())))
            })
            .collect();
        let promote = if configured.is_empty() {
            indices
                .iter()
                .copied()
                .find(|&idx| {
                    providers
                        .get(idx)
                        .is_some_and(|p| p.account_active == Some(true))
                })
                .or_else(|| {
                    indices.iter().copied().find(|&idx| {
                        providers
                            .get(idx)
                            .is_some_and(|p| matches!(p.state, ProviderState::Active { .. }))
                    })
                })
                .or_else(|| indices.first().copied())
        } else {
            configured
                .iter()
                .copied()
                .find(|&idx| {
                    providers.get(idx).is_some_and(|p| {
                        p.account_active == Some(true)
                            && matches!(p.state, ProviderState::Active { .. })
                    })
                })
                .or_else(|| {
                    configured.iter().copied().find(|&idx| {
                        providers
                            .get(idx)
                            .is_some_and(|p| matches!(p.state, ProviderState::Active { .. }))
                    })
                })
                .or_else(|| {
                    configured.iter().copied().find(|&idx| {
                        providers
                            .get(idx)
                            .is_some_and(|p| p.account_active == Some(true))
                    })
                })
                .or_else(|| configured.first().copied())
        };
        for idx in indices {
            if let Some(p) = providers.get_mut(idx) {
                p.account_active = Some(promote == Some(idx));
            }
        }
    }
}

#[cfg(test)]
fn normalize_account_active(providers: &mut [ProviderSnapshot]) {
    normalize_account_active_with_configured(providers, &ConfiguredAccountSet::new());
}

struct CollectedSecondary {
    snapshot: ProviderSnapshot,
    active: bool,
}

fn collect_secondary_accounts(
    primary: &ProviderSnapshot,
    extras: &[ProviderSnapshot],
    cache: &CacheLoad,
    dashboard_now: u64,
) -> Vec<CollectedSecondary> {
    let mut secondary_accounts = Vec::new();
    let CacheLoad::Loaded(cache_file) = cache else {
        return secondary_accounts;
    };
    let Some(entry) = find_cached_entry(cache_file, primary.id) else {
        return secondary_accounts;
    };
    if entry.accounts.is_empty() {
        return secondary_accounts;
    }
    let mut seen_labels: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    if let Some(primary_label) = primary.account_label.as_ref() {
        seen_labels.insert(primary_label.as_str().to_owned());
    }
    for extra in extras {
        if let Some(lbl) = extra.account_label.as_ref() {
            seen_labels.insert(lbl.as_str().to_owned());
        }
    }
    for acct in &entry.accounts {
        let Some(secondary) = snapshot_from_cached_account(
            primary.id,
            entry,
            acct,
            cache_file.file_mtime_unix,
            primary.detected_path.clone(),
            dashboard_now,
        ) else {
            continue;
        };
        let Some(label_key) = secondary
            .account_label
            .as_ref()
            .map(|l| l.as_str().to_owned())
        else {
            continue;
        };
        if seen_labels.insert(label_key) {
            secondary_accounts.push(CollectedSecondary {
                snapshot: secondary,
                active: acct.active,
            });
        }
    }
    secondary_accounts
}

fn push_provider_with_cached_accounts(
    normalized: &mut Vec<ProviderSnapshot>,
    primary: ProviderSnapshot,
    extras: Vec<ProviderSnapshot>,
    cache: &CacheLoad,
    dashboard_now: u64,
) {
    let mut secondary_accounts =
        collect_secondary_accounts(&primary, &extras, cache, dashboard_now);
    if matches!(primary.id, ProviderId::Custom(_)) {
        for item in &mut secondary_accounts {
            item.snapshot.display_name = primary.display_name.clone();
            item.snapshot.short_code = primary.short_code.clone();
        }
    }
    let keep_custom_detected = matches!(primary.id, ProviderId::Custom(_))
        && primary.source_health == SourceHealth::DetectedNoApi;
    let is_anonymous_placeholder = primary.account_label.is_none()
        && extras.is_empty()
        && matches!(primary.state, ProviderState::Unconfigured { .. })
        && primary.last_attempt.is_none()
        && !keep_custom_detected;
    if is_anonymous_placeholder && !secondary_accounts.is_empty() {
        if secondary_accounts.len() == 1 {
            if let Some(only) = secondary_accounts.into_iter().next() {
                normalized.push(only.snapshot.with_account_active(None));
            }
        } else {
            let active_idx = secondary_accounts
                .iter()
                .position(|item| item.active)
                .unwrap_or(0);
            for (idx, item) in secondary_accounts.into_iter().enumerate() {
                normalized.push(item.snapshot.with_account_active(Some(idx == active_idx)));
            }
        }
        return;
    }
    let has_multiple = !extras.is_empty() || !secondary_accounts.is_empty();
    let mut configured = Vec::with_capacity(1 + extras.len());
    configured.push(primary);
    configured.extend(extras);
    if has_multiple {
        let active_idx = configured
            .iter()
            .position(|p| matches!(p.state, ProviderState::Active { .. }))
            .unwrap_or(0);
        for (idx, snap) in configured.into_iter().enumerate() {
            normalized.push(snap.with_account_active(Some(idx == active_idx)));
        }
        normalized.extend(
            secondary_accounts
                .into_iter()
                .map(|item| item.snapshot.with_account_active(Some(false))),
        );
    } else {
        normalized.extend(configured);
    }
}

struct ProbeSweepOpts<'a> {
    persist_cache_root: Option<&'a Path>,
    allow_macos_keychain: bool,
    force_live: bool,
    budget_tz: &'a crate::spend::SpendTimeZone,
    secret_store: &'a dyn pace_core::SecretStore,
    extra_snapshots: &'a [ProviderSnapshot],
}

fn load_auth_index_or_empty(fs: &dyn FileSystem) -> crate::secret_store::AuthIndex {
    match crate::secret_store::load_auth_index(fs) {
        crate::secret_store::AuthIndexLoad::Loaded(idx) => idx,
        crate::secret_store::AuthIndexLoad::Corrupt(_) => {
            tracing::warn!(
                file = crate::secret_store::AUTH_INDEX_FILE_NAME,
                "ignoring corrupt auth-index.json"
            );
            crate::secret_store::AuthIndex::default()
        }
        crate::secret_store::AuthIndexLoad::Missing => crate::secret_store::AuthIndex::default(),
    }
}

type TierBSlotMap = std::collections::BTreeMap<(ProviderId, String), TierBProbedSlot>;
type PreWebLocalAttempts = std::collections::BTreeMap<ProviderId, pace_core::RefreshAttempt>;

#[derive(Debug, Clone, PartialEq, Eq)]
struct ClaudeStatuslineOwner {
    instance_key: String,
    is_active_reading: bool,
}

struct ProbeSweepResult {
    snapshot: DashboardSnapshot,
    claude_auth: claude_pro::ClaudeSnapshotAuth,
    claude_statusline_fp: Option<String>,
    claude_statusline_owner: Option<ClaudeStatuslineOwner>,
    tier_b_slots: TierBSlotMap,
    attached_budgets: crate::budgets::AttachedBudgetsMap,
    pre_web_local_attempts: PreWebLocalAttempts,
    timeout_overrides: std::collections::BTreeMap<String, bool>,
}

struct ParallelProbeOutput {
    snapshots: Vec<(ProviderSnapshot, Vec<ProviderSnapshot>, u64)>,
    claude_auth: claude_pro::ClaudeSnapshotAuth,
    claude_statusline_fp: Option<String>,
    claude_statusline_owner: Option<ClaudeStatuslineOwner>,
    tier_b_slots: TierBSlotMap,
    pre_web_local_attempts: PreWebLocalAttempts,
    timeout_overrides: std::collections::BTreeMap<String, bool>,
}

fn resolve_claude_statusline_owner(
    is_web_merged: bool,
    source: claude_pro::ClaudeStatuslineSource,
    merged: &ProviderSnapshot,
) -> Option<ClaudeStatuslineOwner> {
    if is_web_merged {
        return None;
    }
    match source {
        claude_pro::ClaudeStatuslineSource::Reading => Some(ClaudeStatuslineOwner {
            instance_key: merged.instance_key(),
            is_active_reading: true,
        }),
        claude_pro::ClaudeStatuslineSource::Error => Some(ClaudeStatuslineOwner {
            instance_key: merged.instance_key(),
            is_active_reading: false,
        }),
        claude_pro::ClaudeStatuslineSource::None => None,
    }
}

struct SingleAdapterProbe {
    snap: ProviderSnapshot,
    extras: Vec<ProviderSnapshot>,
    ts: u64,
    auth: Option<claude_pro::ClaudeSnapshotAuth>,
    claude_statusline_fp: Option<String>,
    claude_statusline_owner: Option<ClaudeStatuslineOwner>,
    tier_b_slots: Vec<TierBProbedSlot>,
    pre_web_attempt: Option<pace_core::RefreshAttempt>,
    execution_timed_out: Option<bool>,
}

fn probe_single_adapter(
    adapter: &dyn ProviderAdapter,
    ctx_ref: &ProviderProbeContext<'_>,
) -> SingleAdapterProbe {
    let outcome = adapter.probe(ctx_ref);
    let raw_local_attempt = outcome.snapshot.last_attempt.clone();
    let merged =
        crate::web_telemetry::merge_with_web_telemetry(ctx_ref.fs, ctx_ref.clock, outcome.snapshot);
    let is_web_merged = matches!(
        merged.source_health,
        SourceHealth::WebSession | SourceHealth::BrowserExtension
    );
    let pre_web_attempt = is_web_merged.then_some(raw_local_attempt).flatten();
    let auth = outcome.claude_auth.map(|a| {
        if is_web_merged {
            claude_pro::ClaudeSnapshotAuth::NonOauth
        } else {
            a
        }
    });
    let claude_statusline_owner =
        resolve_claude_statusline_owner(is_web_merged, outcome.claude_statusline_source, &merged);
    SingleAdapterProbe {
        snap: merged,
        extras: outcome.extra_snapshots,
        ts: ctx_ref.clock.now_unix_secs(),
        auth,
        claude_statusline_fp: outcome.claude_statusline_fp,
        claude_statusline_owner,
        tier_b_slots: outcome.tier_b_slots,
        pre_web_attempt,
        execution_timed_out: outcome.execution_timed_out,
    }
}

fn run_adapters_parallel(
    registry: &ProviderRegistry,
    ctx_ref: &ProviderProbeContext<'_>,
) -> ParallelProbeOutput {
    let (fs, clock) = (ctx_ref.fs, ctx_ref.clock);
    thread::scope(|s| {
        let handles: Vec<_> = registry
            .adapters()
            .iter()
            .map(|adapter| {
                let id = adapter.descriptor().id;
                let adapter_ref = adapter.as_ref();
                (
                    id,
                    s.spawn(move || probe_single_adapter(adapter_ref, ctx_ref)),
                )
            })
            .collect();

        let mut results = Vec::with_capacity(handles.len());
        let mut claude_auth = claude_pro::ClaudeSnapshotAuth::NonOauth;
        let mut claude_statusline_fp = None;
        let mut claude_statusline_owner = None;
        let mut tier_b_slots = TierBSlotMap::new();
        let mut pre_web_local_attempts = PreWebLocalAttempts::new();
        let mut timeout_overrides = std::collections::BTreeMap::new();
        for (id, handle) in handles {
            let item = handle.join().unwrap_or_else(|_| {
                let (snap, extras, ts, auth) = panicked_provider_result(fs, clock, id);
                SingleAdapterProbe {
                    snap,
                    extras,
                    ts,
                    auth,
                    claude_statusline_fp: None,
                    claude_statusline_owner: None,
                    tier_b_slots: Vec::new(),
                    pre_web_attempt: None,
                    execution_timed_out: Some(false),
                }
            });
            if let Some(flag) = item.execution_timed_out {
                timeout_overrides.insert(item.snap.instance_key(), flag);
            }
            if let Some(a) = item.auth {
                claude_auth = a;
            }
            if let Some(fp) = item.claude_statusline_fp {
                claude_statusline_fp = Some(fp);
            }
            if let Some(owner) = item.claude_statusline_owner {
                claude_statusline_owner = Some(owner);
            }
            if let Some(att) = item.pre_web_attempt {
                pre_web_local_attempts.insert(id, att);
            }
            for slot in item.tier_b_slots {
                tier_b_slots.insert((slot.provider, slot.account_label.clone()), slot);
            }
            results.push((item.snap, item.extras, item.ts));
        }
        ParallelProbeOutput {
            snapshots: results,
            claude_auth,
            claude_statusline_fp,
            claude_statusline_owner,
            tier_b_slots,
            pre_web_local_attempts,
            timeout_overrides,
        }
    })
}

fn probe_all_with_registry_detailed(
    registry: &ProviderRegistry,
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    opts: &ProbeSweepOpts<'_>,
    preloaded_budgets: Option<&crate::budgets::BudgetsLoad>,
) -> ProbeSweepResult {
    let cache = load_usage_cache(fs);
    let auth_index = load_auth_index_or_empty(fs);
    let ctx = ProviderProbeContext {
        fs,
        cmd,
        clock,
        cache: &cache,
        persist_cache_root: opts.persist_cache_root,
        allow_macos_keychain: opts.allow_macos_keychain,
        force_live: opts.force_live,
        secret_store: opts.secret_store,
        auth_index: &auth_index,
    };
    let ParallelProbeOutput {
        snapshots,
        mut claude_auth,
        claude_statusline_fp,
        claude_statusline_owner,
        tier_b_slots,
        pre_web_local_attempts,
        timeout_overrides,
    } = run_adapters_parallel(registry, &ctx);

    let dashboard_now = clock.now_unix_secs();
    let mut normalized: Vec<ProviderSnapshot> = Vec::with_capacity(snapshots.len());
    for (snap, raw_extras, provider_now) in snapshots {
        let primary = advance_provider_to_now(
            snap,
            provider_now,
            dashboard_now,
            AdvanceLivePolicy::PreserveLive,
            "Quota window just reset; refreshing…",
        );
        let extras: Vec<ProviderSnapshot> = raw_extras
            .into_iter()
            .map(|extra| {
                advance_provider_to_now(
                    extra,
                    provider_now,
                    dashboard_now,
                    AdvanceLivePolicy::PreserveLive,
                    "Quota window just reset; refreshing…",
                )
            })
            .collect();
        push_provider_with_cached_accounts(&mut normalized, primary, extras, &cache, dashboard_now);
    }
    normalized.extend(opts.extra_snapshots.iter().cloned());
    let configured_set = configured_accounts_from_slots(&tier_b_slots);
    normalize_account_active_with_configured(&mut normalized, &configured_set);
    let loaded_owned = preloaded_budgets
        .is_none()
        .then(|| crate::budgets::load_budgets(fs));
    let budgets_ref = preloaded_budgets
        .or(loaded_owned.as_ref())
        .unwrap_or(&crate::budgets::BudgetsLoad::Missing);
    let attached_budgets = match budgets_ref {
        crate::budgets::BudgetsLoad::Loaded(cfg) => {
            let anchor_clock = VirtualClock::new(dashboard_now);
            crate::budgets::attach_local_budgets_with_tz(
                fs,
                cmd,
                &anchor_clock,
                opts.budget_tz,
                opts.persist_cache_root,
                cfg,
                &mut normalized,
            )
        }
        crate::budgets::BudgetsLoad::Corrupt(err) => {
            tracing::warn!(reason = %err, "surfacing corrupt budgets.json diagnostic");
            let cfg_path = crate::budgets::budgets_config_path_for_fs(fs);
            normalized.push(crate::budgets::make_budgets_config_error_snapshot(
                cfg_path.as_deref(),
                err,
                dashboard_now,
            ));
            crate::budgets::AttachedBudgetsMap::new()
        }
        crate::budgets::BudgetsLoad::Missing => crate::budgets::AttachedBudgetsMap::new(),
    };
    retain_visible_providers(&mut normalized);
    normalize_account_active_with_configured(&mut normalized, &configured_set);
    assign_quota_models(&mut normalized);
    if !normalized
        .iter()
        .any(|p| p.id == ProviderId::ClaudePro && matches!(p.state, ProviderState::Active { .. }))
    {
        claude_auth = claude_pro::ClaudeSnapshotAuth::NonOauth;
    }

    ProbeSweepResult {
        snapshot: build_dashboard(dashboard_now, normalized),
        claude_auth,
        claude_statusline_fp,
        claude_statusline_owner,
        tier_b_slots,
        attached_budgets,
        pre_web_local_attempts,
        timeout_overrides,
    }
}

#[cfg(test)]
fn probe_all_with_registry(
    registry: &ProviderRegistry,
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    opts: &ProbeSweepOpts<'_>,
) -> (DashboardSnapshot, claude_pro::ClaudeSnapshotAuth) {
    let res = probe_all_with_registry_detailed(registry, fs, cmd, clock, opts, None);
    (res.snapshot, res.claude_auth)
}

fn probe_all_internal_detailed_with_configs(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    opts: &ProbeSweepOpts<'_>,
    plugins_load: crate::custom_plugins::PluginsConfigLoad,
    budgets_load: &crate::budgets::BudgetsLoad,
) -> ProbeSweepResult {
    let mut registry = ProviderRegistry::default_builtin();
    let mut extra_snapshots = opts.extra_snapshots.to_vec();
    match plugins_load {
        crate::custom_plugins::PluginsConfigLoad::Missing => {}
        crate::custom_plugins::PluginsConfigLoad::Loaded(cfg) => {
            let config_path = cfg.config_path;
            for entry in cfg.providers.into_iter().filter(|e| e.enabled) {
                registry.adapters.push(Box::new(CustomPluginAdapter {
                    entry,
                    config_path: config_path.clone(),
                }));
            }
        }
        crate::custom_plugins::PluginsConfigLoad::Error {
            config_path,
            reason,
        } => {
            extra_snapshots.push(crate::custom_plugins::make_config_error_snapshot(
                config_path.as_deref(),
                &reason,
            ));
        }
    }
    let sweep_opts = ProbeSweepOpts {
        persist_cache_root: opts.persist_cache_root,
        allow_macos_keychain: opts.allow_macos_keychain,
        force_live: opts.force_live,
        budget_tz: opts.budget_tz,
        secret_store: opts.secret_store,
        extra_snapshots: &extra_snapshots,
    };
    probe_all_with_registry_detailed(&registry, fs, cmd, clock, &sweep_opts, Some(budgets_load))
}

fn probe_all_internal_detailed(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    opts: &ProbeSweepOpts<'_>,
) -> ProbeSweepResult {
    let (plugins_load, _) = crate::custom_plugins::load_providers_config_with_fingerprint(fs);
    let (budgets_load, _) = crate::budgets::load_budgets_with_fingerprint(fs);
    probe_all_internal_detailed_with_configs(fs, cmd, clock, opts, plugins_load, &budgets_load)
}

fn probe_all_internal(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    opts: &ProbeSweepOpts<'_>,
) -> (DashboardSnapshot, claude_pro::ClaudeSnapshotAuth) {
    let res = probe_all_internal_detailed(fs, cmd, clock, opts);
    (res.snapshot, res.claude_auth)
}

/// Probes all registered providers in parallel using the injected boundaries and a caller-supplied
/// [`pace_core::SecretStore`].
#[must_use]
pub fn probe_all_with_secret_store(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    secret_store: &dyn pace_core::SecretStore,
) -> DashboardSnapshot {
    let tz = crate::spend::SpendTimeZone::FixedOffset(0);
    let opts = ProbeSweepOpts {
        persist_cache_root: None,
        allow_macos_keychain: false,
        force_live: false,
        budget_tz: &tz,
        secret_store,
        extra_snapshots: &[],
    };
    probe_all_internal(fs, cmd, clock, &opts).0
}

/// Probes all registered providers in parallel using [`crate::secret_store::NullSecretStore`].
#[must_use]
pub fn probe_all(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
) -> DashboardSnapshot {
    probe_all_with_secret_store(fs, cmd, clock, &crate::secret_store::NullSecretStore)
}

/// Probes the real host user environment (`$HOME` / XDG + real CLI subprocess probes).
#[must_use]
pub fn probe_local_system() -> DashboardSnapshot {
    let fs = RealFileSystem::from_env();
    let cmd = RealCommandRunner;
    let secret_store = crate::secret_store::OsSecretStore::new(&cmd);
    let clock = SystemClock;
    let persist_cache = fs.cache_dir().map(std::path::PathBuf::from);
    if let Some(ref cache_dir) = persist_cache {
        crate::watchdog::maybe_sweep_once_for_cache_root(cache_dir);
    }
    let pre_web_by_provider = crate::web_telemetry::web_telemetry_provider_fingerprints(&fs);
    let pre_web_fp = crate::web_telemetry::aggregate_web_state_fingerprint(&pre_web_by_provider);
    let pre_auth_index_fp = crate::secret_store::auth_index_state_fingerprint(&fs);
    let (budgets_load, pre_budgets_fp) = crate::budgets::load_budgets_with_fingerprint(&fs);
    let (plugins_load, pre_plugins_fp) =
        crate::custom_plugins::load_providers_config_with_fingerprint(&fs);
    let tz = crate::spend::SpendTimeZone::SystemLocal;
    let opts = ProbeSweepOpts {
        persist_cache_root: persist_cache.as_deref(),
        allow_macos_keychain: cfg!(target_os = "macos"),
        force_live: true,
        budget_tz: &tz,
        secret_store: &secret_store,
        extra_snapshots: &[],
    };
    let sweep = probe_all_internal_detailed_with_configs(
        &fs,
        &cmd,
        &clock,
        &opts,
        plugins_load,
        &budgets_load,
    );
    let post_web_by_provider = crate::web_telemetry::web_telemetry_provider_fingerprints(&fs);
    let post_web_fp = crate::web_telemetry::aggregate_web_state_fingerprint(&post_web_by_provider);
    let post_auth_index_fp = crate::secret_store::auth_index_state_fingerprint(&fs);
    let post_budgets_fp = crate::budgets::budgets_state_fingerprint(&fs);
    let post_plugins_fp = crate::custom_plugins::providers_config_state_fingerprint(&fs);
    let post_claude_sl_fp = crate::claude_pro::statusline_state_fingerprint(&fs);
    let (mut snapshot, unauth_conflict) = reconcile_pre_lock_sweep(
        &fs,
        &clock,
        sweep.snapshot,
        &sweep.tier_b_slots,
        &sweep.attached_budgets,
        post_auth_index_fp != pre_auth_index_fp,
        post_budgets_fp != pre_budgets_fp,
    );
    if let Some(ref cache_dir) = persist_cache {
        let fps = SweepFingerprints {
            pre_web: &pre_web_fp,
            post_web: &post_web_fp,
            pre_web_by_provider: &pre_web_by_provider,
            post_web_by_provider: &post_web_by_provider,
            pre_auth: &pre_auth_index_fp,
            post_auth: &post_auth_index_fp,
            pre_budgets: &pre_budgets_fp,
            post_budgets: &post_budgets_fp,
            pre_plugins: &pre_plugins_fp,
            post_plugins: &post_plugins_fp,
            observed_claude_sl: &sweep.claude_statusline_fp,
            post_claude_sl: &post_claude_sl_fp,
            claude_statusline_owner: sweep.claude_statusline_owner.as_ref(),
            attached_budgets: &sweep.attached_budgets,
            pre_web_local_attempts: &sweep.pre_web_local_attempts,
        };
        let outcome = recheck_history_and_unauth_conflicts(
            &fs,
            &clock,
            cache_dir,
            &mut snapshot,
            &sweep.tier_b_slots,
            &fps,
            unauth_conflict,
            |_, _, _| {},
        );
        snapshot = reconcile_post_lock_outcome(
            &fs,
            &clock,
            Some(cache_dir.as_path()),
            snapshot,
            &sweep.tier_b_slots,
            &fps,
            &outcome,
        );
    } else if post_claude_sl_fp != sweep.claude_statusline_fp
        && let Some(owner) = sweep.claude_statusline_owner.as_ref()
    {
        snapshot = strip_superseded_claude_statusline(
            snapshot,
            &owner.instance_key,
            &sweep.tier_b_slots,
            &sweep.attached_budgets,
        );
        snapshot = reconcile_budgets_diagnostics(&fs, &clock, snapshot);
    }
    snapshot
}

struct LoadedCachedSnapshot {
    snapshot: DashboardSnapshot,
    claude_auth: claude_pro::ClaudeSnapshotAuth,
    claude_statusline_fingerprint: Option<String>,
    budgets_fingerprint: Option<String>,
    plugins_fingerprint: Option<String>,
}

fn load_cached_snapshot_with_fps(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    max_age_secs: u64,
    allow_macos_keychain: bool,
    precomputed_fps: Option<(&Option<String>, &Option<String>)>,
) -> Option<LoadedCachedSnapshot> {
    let now = clock.now_unix_secs();
    let cache_dir = fs.cache_dir()?;
    let pace_dir = crate::cache::check_real_parent_dir(fs, &cache_dir, &["pace"]).ok()??;
    let cache_path = join_path(&pace_dir, &["last-snapshot.json"]);

    if let Ok((raw, false)) = fs.read_regular_bytes_bounded(&cache_path, MAX_SNAPSHOT_FILE_BYTES)
        && let Ok(cached) = serde_json::from_slice::<CachedSnapshotFile>(&raw)
        && cached.snapshot.schema_version == pace_core::domain::SNAPSHOT_SCHEMA_VERSION
        && cached.snapshot.captured_at_unix_secs <= now
        && (now - cached.snapshot.captured_at_unix_secs) <= max_age_secs
    {
        let current_web_fp = crate::web_telemetry::web_telemetry_state_fingerprint(fs);
        if cached.web_state_fingerprint.as_deref() != Some(current_web_fp.as_str()) {
            return None;
        }
        let budgets_match = precomputed_fps.map_or_else(
            || cached.budgets_fingerprint == crate::budgets::budgets_state_fingerprint(fs),
            |(_, bud_fp)| cached.budgets_fingerprint == *bud_fp,
        );
        if !budgets_match {
            return None;
        }
        let plugins_match = precomputed_fps.map_or_else(
            || {
                cached.plugins_fingerprint
                    == crate::custom_plugins::providers_config_state_fingerprint(fs)
            },
            |(plug_fp, _)| cached.plugins_fingerprint == *plug_fp,
        );
        if !plugins_match {
            return None;
        }
        let current_auth_index_fp = crate::secret_store::auth_index_state_fingerprint(fs);
        if cached.auth_index_fingerprint != current_auth_index_fp {
            return None;
        }
        let current_claude_sl_fp = crate::claude_pro::statusline_state_fingerprint(fs);
        if cached.claude_statusline_fingerprint != current_claude_sl_fp {
            return None;
        }
        if crate::tier_b_balance::has_slot_epoch_mismatch_for_snapshot(fs, &cached.tier_b_slot_gens)
        {
            return None;
        }
        if crate::tier_b_balance::has_invalidated_tier_b_slot_for_snapshot(
            fs,
            &cached.snapshot,
            &cached.tier_b_slot_gens,
            now,
        ) {
            return None;
        }
        let claude_is_active = cached.snapshot.providers.iter().any(|p| {
            p.id == ProviderId::ClaudePro && matches!(p.state, ProviderState::Active { .. })
        });
        let auth = match (claude_is_active, cached.claude_auth) {
            (false, _) => claude_pro::ClaudeSnapshotAuth::NonOauth,
            (true, Some(claude_pro::ClaudeSnapshotAuth::NonOauth)) => {
                claude_pro::ClaudeSnapshotAuth::NonOauth
            }
            (true, Some(claude_pro::ClaudeSnapshotAuth::OauthKeyed { fingerprint })) => {
                let current = claude_pro::current_oauth_fingerprint(fs, cmd, allow_macos_keychain);
                if current.as_deref() != Some(fingerprint.as_str()) {
                    return None;
                }
                claude_pro::ClaudeSnapshotAuth::OauthKeyed { fingerprint }
            }
            (true, Some(claude_pro::ClaudeSnapshotAuth::OauthUnkeyed) | None) => {
                return None;
            }
        };
        return Some(LoadedCachedSnapshot {
            snapshot: cached.snapshot,
            claude_auth: auth,
            claude_statusline_fingerprint: cached.claude_statusline_fingerprint,
            budgets_fingerprint: cached.budgets_fingerprint,
            plugins_fingerprint: cached.plugins_fingerprint,
        });
    }

    None
}

fn load_cached_snapshot_at(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    max_age_secs: u64,
    allow_macos_keychain: bool,
) -> Option<LoadedCachedSnapshot> {
    load_cached_snapshot_with_fps(fs, cmd, clock, max_age_secs, allow_macos_keychain, None)
}

/// Loads the persisted snapshot from `~/.cache/pace/last-snapshot.json` when younger than `max_age_secs`.
#[must_use]
pub fn load_cached_snapshot(max_age_secs: u64) -> Option<DashboardSnapshot> {
    let fs = RealFileSystem::from_env();
    let cmd = RealCommandRunner;
    let clock = SystemClock;
    let now = clock.now_unix_secs();
    let cache_root = fs.cache_dir().map(PathBuf::from);
    let configured = configured_accounts_from_index(&fs);
    let snap = load_cached_snapshot_at(&fs, &cmd, &clock, max_age_secs, cfg!(target_os = "macos"))
        .map(|loaded| {
            let advanced = advance_cached_snapshot_with_history(
                loaded.snapshot,
                now,
                cache_root.as_deref(),
                &configured,
            );
            reconcile_budgets_diagnostics(&fs, &clock, advanced)
        })?;
    if let Some(ref cache) = cache_root {
        record_observation_in_cache(cache, &snap);
    }
    Some(snap)
}

/// Fast directory-only presence check used on true cold cache misses (`<1ms`, zero history I/O).
#[must_use]
pub fn probe_local_presence() -> DashboardSnapshot {
    let fs = RealFileSystem::from_env();
    let clock = SystemClock;
    probe_presence_with_fs(&fs, &clock)
}

fn probe_presence_with_fs(fs: &dyn FileSystem, clock: &dyn Clock) -> DashboardSnapshot {
    let registry = ProviderRegistry::default_builtin();
    probe_presence_with_registry(&registry, fs, clock)
}

fn probe_presence_with_registry(
    registry: &ProviderRegistry,
    fs: &dyn FileSystem,
    clock: &dyn Clock,
) -> DashboardSnapshot {
    let now = clock.now_unix_secs();
    let auth_path = crate::tier_b_balance::auth_index_detected_path(fs);
    let auth_index = if auth_path.is_some() {
        load_auth_index_or_empty(fs)
    } else {
        crate::secret_store::AuthIndex::default()
    };
    let mut providers = Vec::with_capacity(registry.len());
    for adapter in registry.adapters() {
        let id = adapter.descriptor().id;
        let detected_path = adapter.detect_presence(fs).or_else(|| {
            matches!(
                id,
                ProviderId::Kimi | ProviderId::OpenRouter | ProviderId::DeepSeek
            )
            .then(|| {
                auth_index
                    .entries
                    .iter()
                    .any(|e| e.provider_id == id)
                    .then(|| auth_path.clone())
                    .flatten()
            })
            .flatten()
        });
        let (source_health, hint) = if detected_path.is_some() {
            (SourceHealth::DetectedNoApi, "Checking local telemetry…")
        } else {
            (SourceHealth::Missing, "Checking available providers…")
        };
        providers.push(make_unconfigured(id, source_health, detected_path, hint));
    }
    retain_visible_providers(&mut providers);
    build_dashboard(now, providers)
}

/// Returns a recent cached snapshot instantly, falling back to zero-scan local presence detection.
#[must_use]
pub fn probe_local_instant() -> DashboardSnapshot {
    load_cached_snapshot(SNAPSHOT_INSTANT_MAX_AGE_SECS).unwrap_or_else(probe_local_presence)
}

fn provider_observed_at(provider: &ProviderSnapshot, fallback: u64) -> Option<u64> {
    let ProviderState::Active { windows, .. } = &provider.state else {
        return None;
    };
    pace_core::windows_and_balances_min_observed_ts(windows, &provider.credit_balances).or_else(
        || {
            matches!(
                provider.source_health,
                SourceHealth::LiveLocal | SourceHealth::LiveApi
            )
            .then_some(fallback)
        },
    )
}

fn advance_window_clock(
    w: &QuotaWindow,
    snapshot_captured_at: u64,
    now_secs: u64,
) -> Option<QuotaWindow> {
    if now_secs <= snapshot_captured_at {
        if w.resets_at_unix_secs.is_some_and(|ra| ra <= now_secs) {
            return None;
        }
        return Some(w.clone());
    }
    let rem_opt = w.resets_in_secs.or_else(|| {
        w.elapsed
            .map(|e| pace_core::pacing::remaining_secs(e, w.window_secs))
    });
    let resets_at = w
        .resets_at_unix_secs
        .or_else(|| rem_opt.map(|rem| snapshot_captured_at.saturating_add(rem)));
    let observed_at = w.observed_at_unix_secs.or(Some(snapshot_captured_at));

    let new_elapsed = if let Some(ra) = resets_at {
        if ra <= now_secs {
            return None;
        }
        if w.kind == pace_core::WindowKind::Balance {
            None
        } else {
            let new_rem = ra - now_secs;
            let total_secs = w.window_secs.as_secs();
            if new_rem > total_secs {
                // Preserve unknown elapsed for future resets beyond the nominal duration (e.g. 31d month).
                None
            } else {
                let elapsed_secs = total_secs - new_rem;
                Some(Ratio::from_parts(elapsed_secs, total_secs).unwrap_or(Ratio::ONE))
            }
        }
    } else {
        None
    };

    Some(
        make_quota_window(
            w.kind,
            w.pool_label.clone(),
            w.used,
            new_elapsed,
            w.window_secs,
            // Keep the original observation and reset timestamps anchored across retries.
            observed_at,
            w.cost_usd,
            w.budget_usd,
        )
        .with_resets_at(resets_at)
        .with_local_budget(w.is_local_budget)
        .with_local_budget_live(w.local_budget_live),
    )
}

fn provider_age_cap_reason(
    source_health: SourceHealth,
    state: &ProviderState,
    credit_balances: &[pace_core::CreditBalanceEntry],
    base_ts: u64,
    now_secs: u64,
    demote_if_aged: bool,
) -> Option<&'static str> {
    let ProviderState::Active { windows, .. } = state else {
        return None;
    };
    let obs_ts = pace_core::windows_and_balances_min_observed_ts(windows, credit_balances)
        .unwrap_or(base_ts);
    match source_health {
        SourceHealth::WebSession | SourceHealth::BrowserExtension
            if crate::web_telemetry::is_web_telemetry_stale_or_future(obs_ts, now_secs) =>
        {
            Some("Web telemetry is stale (>24h) or ahead of clock — sync or sign in again")
        }
        SourceHealth::SnapshotCache | SourceHealth::LiveLocal | SourceHealth::LiveApi
            if (source_health == SourceHealth::SnapshotCache
                || (demote_if_aged
                    && now_secs.saturating_sub(obs_ts) >= pace_core::STALE_OBSERVATION_SECS))
                && crate::cache::is_telemetry_stale_or_future(obs_ts, now_secs) =>
        {
            Some("Cached telemetry is stale (>7d) or ahead of clock")
        }
        _ => None,
    }
}

fn active_reset_tokens_at(
    rt: Option<pace_core::ResetTokensSummary>,
    now_secs: u64,
) -> Option<pace_core::ResetTokensSummary> {
    rt.filter(|tokens| tokens.is_active_at(now_secs))
}

fn preserve_failure_or_stale(
    last_attempt: Option<pace_core::RefreshAttempt>,
    now_secs: u64,
    stale_detail: &str,
) -> pace_core::RefreshAttempt {
    match last_attempt {
        Some(att) if att.is_failure() => att,
        _ => crate::cache::make_stale_attempt(now_secs, stale_detail),
    }
}

const fn resolve_advanced_source_health(
    source_health: SourceHealth,
    policy: AdvanceLivePolicy,
    dropped_any: bool,
    is_aged: bool,
) -> SourceHealth {
    match policy {
        AdvanceLivePolicy::PreserveLive => source_health,
        AdvanceLivePolicy::DemoteIfExpiredOrAged => {
            if matches!(
                source_health,
                SourceHealth::LiveLocal
                    | SourceHealth::LiveApi
                    | SourceHealth::WebSession
                    | SourceHealth::BrowserExtension
            ) && (dropped_any || is_aged)
            {
                SourceHealth::SnapshotCache
            } else {
                source_health
            }
        }
    }
}

fn resolve_advanced_last_attempt(
    source_health: SourceHealth,
    last_attempt: Option<pace_core::RefreshAttempt>,
    policy: AdvanceLivePolicy,
    dropped_any: bool,
    is_aged: bool,
    now_secs: u64,
) -> Option<pace_core::RefreshAttempt> {
    let is_web = matches!(
        source_health,
        SourceHealth::WebSession | SourceHealth::BrowserExtension
    );
    if dropped_any {
        let msg = if is_web {
            "Shorter window reset since last web sync"
        } else {
            "Shorter window reset since last cached observation"
        };
        Some(preserve_failure_or_stale(last_attempt, now_secs, msg))
    } else if policy == AdvanceLivePolicy::DemoteIfExpiredOrAged && is_aged {
        let msg = if is_web {
            "Web telemetry observation is older than 10m"
        } else {
            "Cached observation is older than 10m"
        };
        Some(preserve_failure_or_stale(last_attempt, now_secs, msg))
    } else {
        last_attempt
    }
}

fn demote_expired_provider(
    p: ProviderSnapshot,
    now_secs: u64,
    expired_hint: &str,
) -> ProviderSnapshot {
    let mut unconf = make_unconfigured(
        p.id,
        SourceHealth::DetectedNoApi,
        p.detected_path,
        expired_hint,
    )
    .with_account_active(p.account_active)
    .with_last_attempt(Some(preserve_failure_or_stale(
        p.last_attempt,
        now_secs,
        expired_hint,
    )));
    unconf.display_name = p.display_name;
    unconf.short_code = p.short_code;
    unconf.account_label = p.account_label;
    unconf.credit_balances = Vec::new();
    unconf
}

fn degraded_for_age_cap(p: ProviderSnapshot, msg: &str, now_secs: u64) -> ProviderSnapshot {
    let mut degraded = crate::cache::make_degraded(p.id, p.detected_path, msg)
        .with_account_active(p.account_active)
        .with_last_attempt(Some(preserve_failure_or_stale(
            p.last_attempt,
            now_secs,
            msg,
        )));
    degraded.display_name = p.display_name;
    degraded.short_code = p.short_code;
    degraded.account_label = p.account_label;
    degraded
}

#[derive(Clone, Copy)]
struct AdvanceWindowTiming {
    base_ts: u64,
    now_secs: u64,
    dropped_any: bool,
    is_aged: bool,
}

fn finalize_advanced_health_and_attempt(
    orig_health: SourceHealth,
    last_attempt: Option<pace_core::RefreshAttempt>,
    policy: AdvanceLivePolicy,
    timing: AdvanceWindowTiming,
    remaining: &mut [QuotaWindow],
) -> (SourceHealth, Option<pace_core::RefreshAttempt>) {
    let source_health =
        resolve_advanced_source_health(orig_health, policy, timing.dropped_any, timing.is_aged);
    clear_local_budget_live_if_demoted(policy, timing.base_ts, timing.now_secs, remaining);
    let attempt = resolve_advanced_last_attempt(
        orig_health,
        last_attempt,
        policy,
        timing.dropped_any,
        timing.is_aged,
        timing.now_secs,
    );
    (source_health, attempt)
}

fn clear_local_budget_live_if_demoted(
    policy: AdvanceLivePolicy,
    base_ts: u64,
    now_secs: u64,
    windows: &mut [QuotaWindow],
) {
    if policy != AdvanceLivePolicy::DemoteIfExpiredOrAged {
        return;
    }
    for w in windows {
        let win_obs = w.observed_at_unix_secs.unwrap_or(base_ts);
        if now_secs.saturating_sub(win_obs) >= pace_core::STALE_OBSERVATION_SECS {
            w.local_budget_live = false;
        }
    }
}

fn keep_credit_only_on_empty_windows(
    id: ProviderId,
    credit_balances: &[pace_core::CreditBalanceEntry],
    windows: &[QuotaWindow],
) -> bool {
    !credit_balances.is_empty()
        && !windows.is_empty()
        && windows
            .iter()
            .all(|w| pace_core::is_attached_local_budget_window(id, w))
}

fn advance_provider_to_now(
    p: ProviderSnapshot,
    base_ts: u64,
    now_secs: u64,
    policy: AdvanceLivePolicy,
    expired_hint: &str,
) -> ProviderSnapshot {
    let age_cap_reason = provider_age_cap_reason(
        p.source_health,
        &p.state,
        &p.credit_balances,
        base_ts,
        now_secs,
        policy == AdvanceLivePolicy::DemoteIfExpiredOrAged,
    );
    let has_expired_anchor = matches!(
        &p.state,
        ProviderState::Active { windows, .. }
            if windows.iter().any(|w| w.resets_at_unix_secs.is_some_and(|ra| ra <= now_secs))
    );
    let has_expired_reset_tokens = p
        .reset_tokens
        .as_ref()
        .is_some_and(|rt| !rt.is_active_at(now_secs));
    if now_secs <= base_ts
        && !has_expired_anchor
        && !has_expired_reset_tokens
        && age_cap_reason.is_none()
    {
        return p;
    }
    if let Some(msg) = age_cap_reason {
        return degraded_for_age_cap(p, msg, now_secs);
    }
    let reset_tokens = active_reset_tokens_at(p.reset_tokens, now_secs);
    let ProviderState::Active {
        plan_label,
        windows,
        sparkline,
        allowance_history,
        top_attribution,
    } = p.state
    else {
        return ProviderSnapshot {
            reset_tokens: None,
            ..p
        };
    };
    let orig_len = windows.len();
    let keep_credit_only = keep_credit_only_on_empty_windows(p.id, &p.credit_balances, &windows);
    let prev_primary = crate::history::primary_history_window_identity(&windows);
    let mut remaining: Vec<QuotaWindow> = windows
        .into_iter()
        .filter_map(|w| advance_window_clock(&w, base_ts, now_secs))
        .collect();
    let next_primary = crate::history::primary_history_window_identity(&remaining);
    let dropped_any = remaining.len() < orig_len;
    if orig_len > 0 && remaining.is_empty() && !keep_credit_only {
        return demote_expired_provider(
            ProviderSnapshot {
                state: ProviderState::Active {
                    plan_label,
                    windows: remaining,
                    sparkline,
                    allowance_history,
                    top_attribution,
                },
                reset_tokens,
                ..p
            },
            now_secs,
            expired_hint,
        );
    }
    let obs_ts = pace_core::windows_and_balances_min_observed_ts(&remaining, &p.credit_balances)
        .unwrap_or(base_ts);
    let is_aged = now_secs.saturating_sub(obs_ts) >= pace_core::STALE_OBSERVATION_SECS;
    let (source_health, last_attempt) = finalize_advanced_health_and_attempt(
        p.source_health,
        p.last_attempt,
        policy,
        AdvanceWindowTiming {
            base_ts,
            now_secs,
            dropped_any,
            is_aged,
        },
        &mut remaining,
    );
    let allowance_history = if prev_primary == next_primary {
        allowance_history
    } else {
        Vec::new()
    };
    ProviderSnapshot {
        source_health,
        state: ProviderState::Active {
            plan_label,
            windows: remaining,
            sparkline,
            allowance_history,
            top_attribution,
        },
        last_attempt,
        reset_tokens,
        ..p
    }
}

fn advance_cached_snapshot_with_history(
    cached: DashboardSnapshot,
    now_secs: u64,
    cache_root: Option<&Path>,
    configured: &ConfiguredAccountSet,
) -> DashboardSnapshot {
    let origin_sources: std::collections::BTreeMap<String, SourceHealth> = cached
        .providers
        .iter()
        .map(|p| (p.instance_key(), p.source_health))
        .collect();
    let mut advanced = advance_cached_snapshot_with_configured(cached, now_secs, configured);
    if let Some(root) = cache_root {
        crate::history::attach_allowance_history_with_origin(root, &mut advanced, &origin_sources);
    }
    advanced
}

pub(crate) fn advance_cached_snapshot_with_configured(
    cached: DashboardSnapshot,
    now_secs: u64,
    configured: &ConfiguredAccountSet,
) -> DashboardSnapshot {
    let orig_captured = cached.captured_at_unix_secs;
    let eval_base = cached.evaluated_at_unix_secs.unwrap_or(orig_captured);
    if now_secs <= eval_base {
        return cached;
    }

    let mut updated_providers: Vec<ProviderSnapshot> = cached
        .providers
        .into_iter()
        .map(|p| {
            advance_provider_to_now(
                p,
                eval_base,
                now_secs,
                AdvanceLivePolicy::DemoteIfExpiredOrAged,
                "Cached quota window expired; refreshing…",
            )
        })
        .collect();
    retain_visible_providers(&mut updated_providers);
    normalize_account_active_with_configured(&mut updated_providers, configured);

    pace_core::build_dashboard_evaluated_at(orig_captured, Some(now_secs), updated_providers)
}

#[cfg(test)]
pub(crate) fn advance_cached_snapshot(
    cached: DashboardSnapshot,
    now_secs: u64,
) -> DashboardSnapshot {
    advance_cached_snapshot_with_configured(cached, now_secs, &ConfiguredAccountSet::new())
}

fn find_matching_prev_for_timeout<'a>(
    prev: &'a DashboardSnapshot,
    snap: &ProviderSnapshot,
    fresh_claimed_labels: &std::collections::BTreeSet<(ProviderId, String)>,
) -> Option<&'a ProviderSnapshot> {
    prev.providers
        .iter()
        .find(|p| p.id == snap.id && p.account_label == snap.account_label)
        .or_else(|| {
            if snap.account_label.is_some() {
                return None;
            }
            let mut candidates = prev.providers.iter().filter(|p| {
                p.id == snap.id
                    && p.account_active != Some(false)
                    && p.account_label.as_ref().is_none_or(|l| {
                        !fresh_claimed_labels.contains(&(p.id, l.as_str().to_owned()))
                    })
            });
            let first = candidates.next()?;
            candidates.next().is_none().then_some(first)
        })
}

fn carry_forward_timeout_attempt(
    snap: &ProviderSnapshot,
    prev_provider: &ProviderSnapshot,
    now_secs: u64,
) -> Option<pace_core::RefreshAttempt> {
    let is_disc = |att: &pace_core::RefreshAttempt| {
        att.kind == pace_core::RefreshAttemptKind::DisconnectIncomplete
    };
    if snap.last_attempt.as_ref().is_some_and(is_disc) {
        return snap.last_attempt.clone();
    }
    if prev_provider.last_attempt.as_ref().is_some_and(is_disc) {
        return prev_provider.last_attempt.clone();
    }
    let timeout_reason = match &snap.state {
        ProviderState::Degraded { reason } => reason.clone(),
        _ => crate::cache::static_label("Refresh timed out"),
    };
    Some(pace_core::RefreshAttempt {
        kind: pace_core::RefreshAttemptKind::TransientError,
        attempted_at_unix_secs: now_secs,
        detail: Some(timeout_reason),
        retry_after_unix_secs: None,
    })
}

/// Preserves recently-observed active telemetry as `SnapshotCache` across transient CLI timeouts.
#[must_use]
pub fn preserve_recent_live_on_timeout(
    previous: Option<&DashboardSnapshot>,
    fresh: DashboardSnapshot,
    now_secs: u64,
    grace_secs: u64,
) -> DashboardSnapshot {
    preserve_recent_live_on_timeout_inner(previous, fresh, now_secs, grace_secs, false, None).0
}

fn is_snapshot_timed_out(
    snap: &ProviderSnapshot,
    timeout_overrides: Option<&std::collections::BTreeMap<String, bool>>,
) -> bool {
    timeout_overrides
        .and_then(|map| map.get(&snap.instance_key()).copied())
        .unwrap_or_else(|| {
            matches!(
                &snap.state,
                ProviderState::Degraded { reason } if reason.as_str().contains("timed out")
            )
        })
}

fn carry_forward_provider_snapshot(
    prev_provider: &ProviderSnapshot,
    snap: &ProviderSnapshot,
    advanced_windows: Vec<QuotaWindow>,
    carried_history: Vec<pace_core::AllowanceHistoryPoint>,
    now_secs: u64,
) -> Option<ProviderSnapshot> {
    let ProviderState::Active {
        plan_label,
        sparkline,
        top_attribution,
        ..
    } = &prev_provider.state
    else {
        return None;
    };
    let last_attempt = carry_forward_timeout_attempt(snap, prev_provider, now_secs);
    Some(ProviderSnapshot {
        id: prev_provider.id,
        display_name: prev_provider.display_name.clone(),
        short_code: prev_provider.short_code.clone(),
        account_label: prev_provider.account_label.clone(),
        account_active: snap.account_active.or(prev_provider.account_active),
        source_health: SourceHealth::SnapshotCache,
        detected_path: prev_provider.detected_path.clone(),
        state: ProviderState::Active {
            plan_label: plan_label.clone(),
            windows: advanced_windows,
            sparkline: sparkline.clone(),
            allowance_history: carried_history,
            top_attribution: top_attribution.clone(),
        },
        last_attempt,
        reset_tokens: prev_provider
            .reset_tokens
            .clone()
            .filter(|rt| rt.is_active_at(now_secs)),
        quota_model: prev_provider.quota_model,
        credit_balances: prev_provider.credit_balances.clone(),
    })
}

fn advance_carried_window(
    w: &QuotaWindow,
    prev_captured: u64,
    now_secs: u64,
) -> Option<QuotaWindow> {
    advance_window_clock(w, prev_captured, now_secs).map(|aw| aw.with_local_budget_live(false))
}

fn preserve_recent_live_on_timeout_inner(
    previous: Option<&DashboardSnapshot>,
    fresh: DashboardSnapshot,
    now_secs: u64,
    grace_secs: u64,
    strip_prev_local_budgets: bool,
    timeout_overrides: Option<&std::collections::BTreeMap<String, bool>>,
) -> (DashboardSnapshot, bool) {
    let Some(prev) = previous else {
        return (fresh, false);
    };
    if prev.captured_at_unix_secs > now_secs {
        return (fresh, false);
    }

    let captured_at = now_secs;
    let mut changed = false;
    let mut claude_restored = false;
    let fresh_claimed_labels: std::collections::BTreeSet<(ProviderId, String)> = fresh
        .providers
        .iter()
        .filter_map(|p| {
            p.account_label
                .as_ref()
                .map(|l| (p.id, l.as_str().to_owned()))
        })
        .collect();
    let mut merged = Vec::with_capacity(fresh.providers.len());
    for snap in fresh.providers {
        let is_timeout = is_snapshot_timed_out(&snap, timeout_overrides);
        let matched_prev = is_timeout
            .then(|| find_matching_prev_for_timeout(prev, &snap, &fresh_claimed_labels))
            .flatten();
        if is_timeout
            && let Some(prev_provider) = matched_prev
            && matches!(
                prev_provider.source_health,
                SourceHealth::LiveLocal | SourceHealth::LiveApi | SourceHealth::SnapshotCache
            )
            && let ProviderState::Active {
                windows,
                allowance_history,
                ..
            } = &prev_provider.state
            && let Some(observed_at) =
                provider_observed_at(prev_provider, prev.captured_at_unix_secs)
            && observed_at <= now_secs
            && now_secs.saturating_sub(observed_at) <= grace_secs
        {
            let kept_windows: Vec<&QuotaWindow> = windows
                .iter()
                .filter(|w| !strip_prev_local_budgets || !w.is_local_budget)
                .collect();
            let had_windows = !windows.is_empty();
            let had_only_stripped =
                had_windows && kept_windows.is_empty() && prev_provider.credit_balances.is_empty();
            let prev_primary = crate::history::primary_history_window_identity(windows);
            let advanced_windows: Vec<QuotaWindow> = kept_windows
                .into_iter()
                .filter_map(|w| advance_carried_window(w, prev.captured_at_unix_secs, now_secs))
                .collect();
            let next_primary = crate::history::primary_history_window_identity(&advanced_windows);
            if !had_only_stripped
                && (!had_windows || !advanced_windows.is_empty())
                && let Some(mut carried) = carry_forward_provider_snapshot(
                    prev_provider,
                    &snap,
                    advanced_windows,
                    if prev_primary == next_primary {
                        allowance_history.clone()
                    } else {
                        Vec::new()
                    },
                    now_secs,
                )
            {
                if strip_prev_local_budgets
                    && carried.last_attempt.as_ref().is_some_and(|a| {
                        a.detail.as_ref().is_some_and(|d| {
                            crate::budgets::is_local_budget_withheld_message(d.as_str())
                        })
                    })
                {
                    carried.last_attempt = None;
                }
                changed = true;
                if prev_provider.id == ProviderId::ClaudePro {
                    claude_restored = true;
                }
                merged.push(carried);
                continue;
            }
        }
        merged.push(snap);
    }

    if !changed {
        return (
            DashboardSnapshot {
                providers: merged,
                ..fresh
            },
            false,
        );
    }
    (build_dashboard(captured_at, merged), claude_restored)
}

#[cfg(target_os = "macos")]
const NOFOLLOW_NONBLOCK: i32 = 0x0100 | 0x0004;
#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "x86")))]
const NOFOLLOW_NONBLOCK: i32 = 0x20000 | 0x0800;
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const NOFOLLOW_NONBLOCK: i32 = 0x8000 | 0x0800;

pub(crate) fn open_regular_file_nofollow(
    path: &Path,
    write: bool,
) -> Option<(std::fs::File, std::fs::Metadata)> {
    if let Ok(sym_meta) = std::fs::symlink_metadata(path) {
        if !sym_meta.file_type().is_file() {
            return None;
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.read(true).write(write);
        #[cfg(any(
            target_os = "macos",
            all(
                target_os = "linux",
                any(target_arch = "x86_64", target_arch = "x86", target_arch = "aarch64")
            )
        ))]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.custom_flags(NOFOLLOW_NONBLOCK);
        }
        let file = opts.open(path).ok()?;
        let opened_meta = file.metadata().ok()?;
        if !opened_meta.file_type().is_file() {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            if (opened_meta.dev(), opened_meta.ino()) != (sym_meta.dev(), sym_meta.ino()) {
                return None;
            }
        }
        return Some((file, opened_meta));
    }
    if !write {
        return None;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let file = opts.open(path).ok()?;
    let opened_meta = file.metadata().ok()?;
    opened_meta
        .file_type()
        .is_file()
        .then_some((file, opened_meta))
}

fn read_observations_file_nofollow(path: &Path) -> Option<Vec<ObservedWarning>> {
    let (file, _) = open_regular_file_nofollow(path, false)?;
    let mut raw = Vec::new();
    std::io::Read::read_to_end(
        &mut std::io::Read::take(file, (MAX_OBSERVATIONS_FILE_BYTES as u64) + 1),
        &mut raw,
    )
    .ok()?;
    if raw.len() > MAX_OBSERVATIONS_FILE_BYTES {
        return None;
    }
    let parsed: RetainedObservationsFile = serde_json::from_slice(&raw).ok()?;
    (parsed.schema_version == OBSERVATIONS_SCHEMA_VERSION).then_some(parsed.observations)
}

fn acquire_observations_lock(dir: &Path) -> Option<std::fs::File> {
    let lock_path = dir.join("observations.lock");
    // Retry if simultaneous first-time writers race on `create_new` creation of the sidecar lock file.
    let (file, _) = (0..4).find_map(|_| open_regular_file_nofollow(&lock_path, true))?;
    file.lock().ok()?;
    Some(file)
}

/// Appends `warning` into `<cache_root>/pace/observations.json` without overwriting existing
/// observation payloads and keeping the newest 32 records within the byte cap.
pub fn record_warning_in_cache(cache_root: &Path, warning: ObservedWarning) {
    let dir = cache_root.join("pace");
    if crate::fs_adapter::path_has_symlink_component(&dir) {
        return;
    }
    if let Ok(meta) = std::fs::symlink_metadata(&dir)
        && !meta.file_type().is_dir()
    {
        return;
    }
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    if !crate::fs_adapter::check_real_dir_no_symlink_ancestors(&dir).unwrap_or(false) {
        return;
    }
    let Some(_lock) = acquire_observations_lock(&dir) else {
        return;
    };
    let path = dir.join("observations.json");
    if let Ok(meta) = std::fs::symlink_metadata(&path)
        && !meta.file_type().is_file()
    {
        return;
    }
    let mut entries = read_observations_file_nofollow(&path).unwrap_or_default();
    if let Some(existing_idx) = entries
        .iter()
        .position(|obs| obs.observation_id == warning.observation_id)
    {
        // Keep the original observation payload immutable once recorded.
        let existing = entries.remove(existing_idx);
        entries.push(existing);
    } else {
        entries.push(warning);
    }
    if entries.len() > MAX_RETAINED_OBSERVATIONS {
        let drop_count = entries.len() - MAX_RETAINED_OBSERVATIONS;
        entries.drain(0..drop_count);
    }
    let json = loop {
        let envelope = RetainedObservationsFile {
            schema_version: OBSERVATIONS_SCHEMA_VERSION,
            observations: entries.clone(),
        };
        let Ok(serialized) = serde_json::to_string(&envelope) else {
            return;
        };
        if serialized.len() <= MAX_OBSERVATIONS_FILE_BYTES {
            break serialized;
        }
        if entries.len() <= 1 {
            // Never persist an unreadable file that breaks the retained observation ring.
            return;
        }
        entries.remove(0);
    };
    if let Ok(mut tmp) = NamedTempFile::new_in(&dir) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = tmp
                .as_file()
                .set_permissions(std::fs::Permissions::from_mode(0o600));
        }
        if tmp.write_all(json.as_bytes()).is_ok() {
            let _ = tmp.persist(&path);
        }
    }
}

/// Appends the limiting warning from `snapshot` into `<cache_root>/pace/observations.json`
/// without overwriting existing observation payloads and keeping the newest 32 records.
pub fn record_observation_in_cache(cache_root: &Path, snapshot: &DashboardSnapshot) {
    if let Some(warning) = extract_observed_warning(snapshot) {
        record_warning_in_cache(cache_root, warning);
    }
}

/// Records `warning` into the local cache directory.
pub fn record_local_warning(warning: ObservedWarning) {
    let fs = RealFileSystem::from_env();
    if let Some(cache) = fs.cache_dir() {
        record_warning_in_cache(Path::new(&cache), warning);
    }
}

/// Records the limiting warning observation from `snapshot` into the local cache directory.
pub fn record_local_observation(snapshot: &DashboardSnapshot) {
    let fs = RealFileSystem::from_env();
    if let Some(cache) = fs.cache_dir() {
        record_observation_in_cache(Path::new(&cache), snapshot);
    }
}

/// Looks up a previously retained warning observation by opaque `observation_id` without probing live.
#[must_use]
pub fn load_retained_observation(
    fs: &dyn FileSystem,
    observation_id: &str,
) -> Option<ObservedWarning> {
    let needle = observation_id.trim();
    if needle.is_empty() {
        return None;
    }
    let mut candidates = Vec::new();
    if let Some(cache) = fs.cache_dir() {
        crate::cache::push_unique_path(
            &mut candidates,
            join_path(&cache, &["pace", "observations.json"]),
        );
    }
    if let Some(home) = fs.home_dir() {
        crate::cache::push_unique_path(
            &mut candidates,
            join_path(home, &[".cache", "pace", "observations.json"]),
        );
    }
    for path in candidates {
        let path_buf = Path::new(&path);
        if path_buf
            .parent()
            .is_some_and(crate::fs_adapter::path_has_symlink_component)
        {
            continue;
        }
        let Some(observations) = read_observations_file_nofollow(path_buf) else {
            continue;
        };
        if let Some(found) = observations
            .into_iter()
            .rev()
            .find(|obs| obs.observation_id.as_str() == needle)
        {
            return Some(found);
        }
    }
    None
}

/// Looks up a retained warning observation from the host's local cache without triggering any probe.
#[must_use]
pub fn load_local_retained_observation(observation_id: &str) -> Option<ObservedWarning> {
    let fs = RealFileSystem::from_env();
    load_retained_observation(&fs, observation_id)
}

/// Resolves `<cache_root>/pace`, refusing symlinked or non-directory paths as a defense-in-depth
/// security control against symlink-redirection writes outside the cache root.
fn ensure_real_pace_cache_dir(cache_root: &Path) -> Option<PathBuf> {
    let dir = cache_root.join("pace");
    if crate::fs_adapter::path_has_symlink_component(&dir) {
        tracing::warn!(
            dir = %dir.display(),
            "refusing to use symlinked or non-directory pace cache path; caching disabled"
        );
        return None;
    }
    if let Ok(meta) = std::fs::symlink_metadata(&dir)
        && !meta.file_type().is_dir()
    {
        tracing::warn!(
            dir = %dir.display(),
            "refusing to use symlinked or non-directory pace cache path; caching disabled"
        );
        return None;
    }
    std::fs::create_dir_all(&dir).ok()?;
    if !crate::fs_adapter::check_real_dir_no_symlink_ancestors(&dir).unwrap_or(false) {
        tracing::warn!(
            dir = %dir.display(),
            "refusing to use symlinked or non-directory pace cache path; caching disabled"
        );
        return None;
    }
    Some(dir)
}

fn read_refresh_timestamp(file: &mut std::fs::File) -> Option<u64> {
    file.seek(SeekFrom::Start(0)).ok()?;
    let mut raw = Vec::new();
    let limit = u64::try_from(MAX_REFRESH_LOCK_BYTES.saturating_add(1)).unwrap_or(u64::MAX);
    std::io::Read::by_ref(file)
        .take(limit)
        .read_to_end(&mut raw)
        .ok()?;
    if raw.is_empty() || raw.len() > MAX_REFRESH_LOCK_BYTES {
        return None;
    }
    std::str::from_utf8(&raw).ok()?.trim().parse::<u64>().ok()
}

fn write_refresh_timestamp(file: &mut std::fs::File, ts: u64) {
    if file.seek(SeekFrom::Start(0)).is_ok()
        && file.set_len(0).is_ok()
        && writeln!(file, "{ts}").is_ok()
    {
        let _ = file.flush();
    }
}

/// Returns `true` when `PACE_NO_BACKGROUND_REFRESH` disables detached background refreshes.
#[must_use]
pub fn is_background_refresh_disabled() -> bool {
    crate::update::is_truthy_env(
        std::env::var(BACKGROUND_REFRESH_DISABLE_ENV)
            .ok()
            .as_deref(),
    )
}

/// Triggers at most one deduplicated background refresh guarded by
/// `<cache_root>/pace/ambient-refresh.lock` with symlink/regular-file protection and a
/// `cooldown_secs` window.
///
/// Returns `true` only when no refresh currently holds the lock, the cooldown has elapsed,
/// and `spawn` reports a successful background launch.
#[must_use]
pub fn try_trigger_background_refresh<F>(
    cache_root: &Path,
    now_secs: u64,
    cooldown_secs: u64,
    spawn: F,
) -> bool
where
    F: FnOnce() -> bool,
{
    let Some(dir) = ensure_real_pace_cache_dir(cache_root) else {
        return false;
    };
    let lock_path = dir.join(AMBIENT_REFRESH_LOCK_FILE);
    let Ok(mut file) = crate::fs_adapter::open_lock_file_nofollow(&lock_path) else {
        return false;
    };
    if file.try_lock().is_err() {
        return false;
    }
    if let Some(last_triggered) = read_refresh_timestamp(&mut file)
        && last_triggered <= now_secs
        && now_secs.saturating_sub(last_triggered) < cooldown_secs
    {
        return false;
    }
    if !spawn() {
        return false;
    }
    write_refresh_timestamp(&mut file, now_secs);
    true
}

/// Spawns `<exe> __refresh` as a detached background process with null stdio so ambient
/// statusbar callers never block waiting on pipe EOF or slow provider probes.
#[must_use]
pub fn spawn_detached_refresh_executable(exe: &Path) -> bool {
    use std::process::{Command, Stdio};

    let mut cmd = Command::new(exe);
    cmd.arg("__refresh")
        .env(BACKGROUND_REFRESH_DISABLE_ENV, "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }
    match cmd.spawn() {
        Ok(child) => {
            tracing::debug!(
                pid = child.id(),
                exe = %exe.display(),
                "spawned detached ambient background refresh"
            );
            true
        }
        Err(err) => {
            tracing::warn!(
                exe = %exe.display(),
                reason = %err,
                "failed to spawn detached ambient background refresh"
            );
            false
        }
    }
}

fn resolve_default_pace_executable() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && exe
            .file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(|stem| stem.eq_ignore_ascii_case("pace"))
    {
        return exe;
    }
    let path_var = std::env::var_os("PATH");
    let fs = RealFileSystem::from_env();
    crate::fs_adapter::resolve_program_path(
        "pace",
        path_var.as_deref(),
        fs.home_dir(),
        std::env::consts::OS,
    )
}

fn spawn_default_pace_refresh() -> bool {
    let exe = resolve_default_pace_executable();
    spawn_detached_refresh_executable(&exe)
}

fn acquire_background_refresh_run_lock(cache_root: &Path) -> Option<std::fs::File> {
    let dir = ensure_real_pace_cache_dir(cache_root)?;
    let lock_path = dir.join(AMBIENT_REFRESH_LOCK_FILE);
    let file = crate::fs_adapter::open_lock_file_nofollow(&lock_path).ok()?;
    let deadline = std::time::Instant::now()
        + std::time::Duration::from_millis(BACKGROUND_REFRESH_LOCK_WAIT_MS);
    loop {
        match file.try_lock() {
            Ok(()) => return Some(file),
            Err(std::fs::TryLockError::WouldBlock) => {
                if std::time::Instant::now() >= deadline {
                    return None;
                }
                thread::sleep(std::time::Duration::from_millis(
                    BACKGROUND_REFRESH_LOCK_POLL_MS,
                ));
            }
            Err(std::fs::TryLockError::Error(_)) => return None,
        }
    }
}

/// Runs one deduplicated background snapshot refresh while holding
/// `<cache_root>/pace/ambient-refresh.lock`, updating `last-snapshot.json` atomically.
///
/// Returns `None` without probing if another refresh holds the lock, no cache root is
/// available, or the lock path fails symlink/regular-file protection.
#[must_use]
pub fn run_locked_background_refresh() -> Option<DashboardSnapshot> {
    let fs = RealFileSystem::from_env();
    let cache_root = fs.cache_dir().map(PathBuf::from)?;
    let lock = acquire_background_refresh_run_lock(&cache_root)?;
    let cmd = RealCommandRunner;
    let secret_store = crate::secret_store::OsSecretStore::new(&cmd);
    let clock = SystemClock;
    crate::watchdog::maybe_sweep_once_for_cache_root(&cache_root);
    let snapshot = probe_system_cached_with(
        &fs,
        &cmd,
        &clock,
        ProbeCacheOpts {
            ttl_secs: 0,
            persist_cache_root: Some(&cache_root),
            allow_macos_keychain: cfg!(target_os = "macos"),
            force_live: false,
            budget_tz: crate::spend::SpendTimeZone::SystemLocal,
            secret_store: &secret_store,
        },
    );
    drop(lock);
    Some(snapshot)
}

#[derive(Clone)]
struct SnapshotCacheMeta {
    claude_auth: claude_pro::ClaudeSnapshotAuth,
    web_state_fingerprint: String,
    budgets_fingerprint: Option<String>,
    plugins_fingerprint: Option<String>,
    auth_index_fingerprint: Option<String>,
    tier_b_slot_gens: Vec<crate::tier_b_balance::CachedTierBSlotGen>,
}

fn write_cached_snapshot_file(
    cache_path: &str,
    snapshot: &DashboardSnapshot,
    meta: SnapshotCacheMeta,
    claude_statusline_fingerprint: Option<String>,
) {
    let target = Path::new(cache_path);
    if let Ok(m) = std::fs::symlink_metadata(target)
        && !m.file_type().is_file()
    {
        return;
    }
    let Some(parent) = target.parent() else {
        return;
    };
    // Security control: reject symlinked ancestors or non-directory cache parents so atomic temp
    // writes never redirect outside `<cache_root>/pace`.
    if crate::fs_adapter::path_has_symlink_component(parent) {
        tracing::warn!(
            dir = %parent.display(),
            "refusing to persist snapshot under symlinked or non-directory cache path"
        );
        return;
    }
    let envelope = CachedSnapshotFile {
        snapshot: snapshot.clone(),
        claude_auth: Some(meta.claude_auth),
        claude_statusline_fingerprint,
        web_state_fingerprint: Some(meta.web_state_fingerprint),
        budgets_fingerprint: meta.budgets_fingerprint,
        plugins_fingerprint: meta.plugins_fingerprint,
        auth_index_fingerprint: meta.auth_index_fingerprint,
        tier_b_slot_gens: meta.tier_b_slot_gens,
    };
    if std::fs::create_dir_all(parent).is_ok()
        && !crate::fs_adapter::path_has_symlink_component(parent)
        && std::fs::symlink_metadata(parent).is_ok_and(|meta| meta.file_type().is_dir())
        && let Ok(json) = serde_json::to_string(&envelope)
        && let Ok(mut tmp) = NamedTempFile::new_in(parent)
    {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = tmp
                .as_file()
                .set_permissions(std::fs::Permissions::from_mode(0o600));
        }
        if tmp.write_all(json.as_bytes()).is_ok() {
            let _ = tmp.persist(target);
        }
    }
}

#[cfg(test)]
fn persist_cached_snapshot_file(
    cache_path: &str,
    snapshot: &DashboardSnapshot,
    meta: SnapshotCacheMeta,
) {
    write_cached_snapshot_file(cache_path, snapshot, meta, None);
}

#[derive(Clone)]
struct LiveProbeOpts<'a> {
    persist_cache_root: Option<&'a Path>,
    allow_macos_keychain: bool,
    force_live: bool,
    budget_tz: crate::spend::SpendTimeZone,
    secret_store: &'a dyn pace_core::SecretStore,
}

fn prune_changed_tier_b_slots(
    fs: &dyn FileSystem,
    snapshot: DashboardSnapshot,
    probed_slots: &TierBSlotMap,
) -> DashboardSnapshot {
    if probed_slots.is_empty() {
        return snapshot;
    }
    let live_idx = load_auth_index_or_empty(fs);
    let orig_captured = snapshot.captured_at_unix_secs;
    let orig_eval = snapshot.evaluated_at_unix_secs;
    let mut providers: Vec<ProviderSnapshot> = snapshot
        .providers
        .into_iter()
        .filter_map(|p| {
            let Some(acct) = p.account_label.clone() else {
                return Some(p);
            };
            let Some(slot) = probed_slots.get(&(p.id, acct.as_str().to_owned())) else {
                return Some(p);
            };
            let idx_matches = live_idx.entries.iter().any(|e| {
                e.provider_id == p.id
                    && e.account_label == acct.as_str()
                    && e.region == slot.region
                    && e.key_scope == slot.key_scope
                    && e.revision == slot.revision
            });
            if !idx_matches {
                return None;
            }
            if let Some(expected_epoch) = slot.slot_epoch
                && !crate::tier_b_balance::slot_epoch_matches_fs(
                    fs,
                    p.id,
                    acct.as_str(),
                    slot.region,
                    expected_epoch,
                )
            {
                let mut deg = make_degraded(
                    p.id,
                    p.detected_path,
                    "API key slot changed during refresh; retry",
                )
                .with_account_active(p.account_active);
                deg.account_label = Some(acct);
                deg.quota_model = p.quota_model;
                return Some(deg);
            }
            Some(p)
        })
        .collect();
    retain_visible_providers(&mut providers);
    normalize_account_active_with_configured(
        &mut providers,
        &configured_accounts_from_slots(probed_slots),
    );
    pace_core::build_dashboard_evaluated_at(orig_captured, orig_eval, providers)
}

fn restore_provider_after_local_budget_strip(
    p: ProviderSnapshot,
    kept_attempt: Option<pace_core::RefreshAttempt>,
) -> Option<ProviderSnapshot> {
    if p.id.capabilities().always_present {
        let health = if p.detected_path.is_some() {
            SourceHealth::DetectedNoApi
        } else {
            SourceHealth::Missing
        };
        let mut unconf = make_unconfigured(
            p.id,
            health,
            p.detected_path,
            "Local budget configuration changed; refreshing",
        )
        .with_account_active(p.account_active)
        .with_last_attempt(kept_attempt);
        unconf.account_label = p.account_label;
        return Some(unconf);
    }
    if p.detected_path.is_some() {
        let mut unconf = make_unconfigured(
            p.id,
            SourceHealth::DetectedNoApi,
            p.detected_path,
            "Local budget configuration changed; refreshing",
        )
        .with_account_active(p.account_active)
        .with_last_attempt(kept_attempt);
        unconf.display_name = p.display_name;
        unconf.short_code = p.short_code;
        unconf.account_label = p.account_label;
        unconf.quota_model = Some(pace_core::QuotaModel::LocalSessionOnly);
        return Some(unconf);
    }
    None
}

fn strip_single_local_budget_provider(
    mut p: ProviderSnapshot,
    attached_budgets: &crate::budgets::AttachedBudgetsMap,
) -> Option<ProviderSnapshot> {
    if p.id == ProviderId::Custom(pace_core::CustomProviderId::BUDGETS_CONFIG_ERROR) {
        return None;
    }
    let clear_withheld = |att: Option<pace_core::RefreshAttempt>| {
        att.filter(|a| {
            a.detail
                .as_ref()
                .is_none_or(|d| !crate::budgets::is_local_budget_withheld_message(d.as_str()))
        })
    };
    let acct_key = p.account_label.as_ref().map(|l| l.as_str().to_owned());
    let rec = attached_budgets.get(&(p.id, acct_key));
    let clear_carried_withheld =
        rec.is_some_and(|r| r.attached_withheld) || p.source_health == SourceHealth::SnapshotCache;
    let kept_attempt = if clear_carried_withheld {
        clear_withheld(p.last_attempt.take())
    } else {
        p.last_attempt.take()
    };
    if !matches!(p.state, ProviderState::Active { .. }) {
        if let ProviderState::Degraded { ref reason } = p.state
            && rec.is_some_and(|r| {
                r.promoted_or_degraded_from_unconfigured
                    || (r.attached_withheld
                        && crate::budgets::is_local_budget_withheld_message(reason.as_str()))
            })
        {
            return restore_provider_after_local_budget_strip(p, kept_attempt);
        }
        return Some(ProviderSnapshot {
            last_attempt: kept_attempt,
            ..p
        });
    }
    if let ProviderState::Active {
        windows,
        allowance_history,
        ..
    } = &mut p.state
    {
        let prev_primary = crate::history::primary_history_window_identity(windows);
        let before = windows.len();
        windows.retain(|w| !w.is_local_budget);
        if windows.len() != before {
            if windows.is_empty() && p.credit_balances.is_empty() {
                return restore_provider_after_local_budget_strip(p, kept_attempt);
            }
            if crate::history::primary_history_window_identity(windows) != prev_primary {
                allowance_history.clear();
            }
        }
    }
    Some(ProviderSnapshot {
        last_attempt: kept_attempt,
        ..p
    })
}

fn strip_superseded_local_budgets(
    snapshot: DashboardSnapshot,
    probed_slots: &TierBSlotMap,
    attached_budgets: &crate::budgets::AttachedBudgetsMap,
) -> DashboardSnapshot {
    let orig_captured = snapshot.captured_at_unix_secs;
    let orig_eval = snapshot.evaluated_at_unix_secs;
    let mut providers: Vec<ProviderSnapshot> = snapshot
        .providers
        .into_iter()
        .filter_map(|p| strip_single_local_budget_provider(p, attached_budgets))
        .collect();
    retain_visible_providers(&mut providers);
    normalize_account_active_with_configured(
        &mut providers,
        &configured_accounts_from_slots(probed_slots),
    );
    pace_core::build_dashboard_evaluated_at(orig_captured, orig_eval, providers)
}

fn collect_cached_tier_b_slot_gens(
    snapshot: &DashboardSnapshot,
    probed_slots: &TierBSlotMap,
) -> Vec<crate::tier_b_balance::CachedTierBSlotGen> {
    snapshot
        .providers
        .iter()
        .filter_map(|p| {
            if !matches!(p.state, ProviderState::Active { .. }) {
                return None;
            }
            let acct = p.account_label.as_ref()?.as_str();
            let slot = probed_slots.get(&(p.id, acct.to_owned()))?;
            let fp = slot.cred_fingerprint.as_ref()?;
            Some(crate::tier_b_balance::CachedTierBSlotGen {
                provider_id: p.id,
                account_label: acct.to_owned(),
                region: slot.region,
                cred_fingerprint: fp.clone(),
                slot_epoch: slot.slot_epoch.unwrap_or(0),
                fetched_at_unix_secs: slot.balance_observed_at,
                publish_seq: slot.balance_publish_seq,
                unauth_seq: slot.pre_unauth_seq,
                balance_cache_schema: crate::tier_b_balance::TIER_B_BALANCE_CACHE_SCHEMA_VERSION,
            })
        })
        .collect()
}

fn collect_active_probed_tier_b(
    snapshot: &DashboardSnapshot,
    probed_slots: &TierBSlotMap,
) -> Vec<(ProviderId, String, Option<u64>)> {
    snapshot
        .providers
        .iter()
        .filter_map(|p| {
            if !matches!(p.state, ProviderState::Active { .. }) {
                return None;
            }
            let acct = p.account_label.as_ref()?.as_str().to_owned();
            if !probed_slots.contains_key(&(p.id, acct.clone())) {
                return None;
            }
            let obs_ts = Some(pace_core::provider_min_observed_ts(
                p,
                snapshot.captured_at_unix_secs,
            ));
            Some((p.id, acct, obs_ts))
        })
        .collect()
}

#[derive(Clone, Copy)]
struct TierBRecheckFlags {
    has_rejection: bool,
    has_superseded: bool,
}

fn evaluate_active_probed_tier_b(
    fs: &dyn FileSystem,
    active_probed: &[(ProviderId, String, Option<u64>)],
    probed_slots: &TierBSlotMap,
    now_secs: u64,
) -> TierBRecheckFlags {
    let mut has_rejection = false;
    let mut has_superseded = false;
    for (id, acct, obs_ts) in active_probed {
        let Some(slot) = probed_slots.get(&(*id, acct.clone())) else {
            continue;
        };
        let check = crate::tier_b_balance::TierBSlotCheck {
            provider: *id,
            account_label: acct,
            region: slot.region,
            expected_fp: slot.cred_fingerprint.as_deref(),
            balance_observed_at: slot.balance_observed_at,
            balance_publish_seq: slot.balance_publish_seq,
            pre_unauth_seq: slot.pre_unauth_seq,
            fallback_obs_ts: obs_ts.unwrap_or(0),
            now_secs,
        };
        match crate::tier_b_balance::validate_tier_b_slot_state(fs, &check) {
            crate::tier_b_balance::TierBSlotValidity::Valid => {}
            crate::tier_b_balance::TierBSlotValidity::ActiveUnauth(_, _)
            | crate::tier_b_balance::TierBSlotValidity::PurgedOrRejected(_) => {
                has_rejection = true;
            }
            crate::tier_b_balance::TierBSlotValidity::SupersededByNewer => {
                has_superseded = true;
            }
        }
    }
    TierBRecheckFlags {
        has_rejection,
        has_superseded,
    }
}

fn tier_b_slots_have_epoch_change(fs: &dyn FileSystem, probed_slots: &TierBSlotMap) -> bool {
    probed_slots.values().any(|slot| {
        slot.slot_epoch.is_some_and(|expected| {
            !crate::tier_b_balance::slot_epoch_matches_fs(
                fs,
                slot.provider,
                &slot.account_label,
                slot.region,
                expected,
            )
        })
    })
}

fn make_degraded_tier_b_slot(
    p: ProviderSnapshot,
    acct: pace_core::NonEmptyLabel,
    attempt: pace_core::RefreshAttempt,
    reason: &str,
) -> ProviderSnapshot {
    let mut deg = make_degraded(p.id, p.detected_path, reason)
        .with_account_active(p.account_active)
        .with_last_attempt(Some(attempt));
    deg.account_label = Some(acct);
    deg.quota_model = p.quota_model;
    deg
}

fn apply_active_unauth_conflicts(
    fs: &dyn FileSystem,
    snapshot: DashboardSnapshot,
    probed_slots: &TierBSlotMap,
    now_secs: u64,
    reconcile_superseded: bool,
) -> (DashboardSnapshot, bool) {
    let orig_captured = snapshot.captured_at_unix_secs;
    let orig_eval = snapshot.evaluated_at_unix_secs;
    let mut had_conflict = false;
    let mut mutated = false;
    let mut providers: Vec<ProviderSnapshot> = snapshot
        .providers
        .into_iter()
        .map(|p| {
            if matches!(p.state, ProviderState::Active { .. })
                && let Some(acct) = p.account_label.clone()
                && let Some(slot) = probed_slots.get(&(p.id, acct.as_str().to_owned()))
            {
                let check = crate::tier_b_balance::TierBSlotCheck {
                    provider: p.id,
                    account_label: acct.as_str(),
                    region: slot.region,
                    expected_fp: slot.cred_fingerprint.as_deref(),
                    balance_observed_at: slot.balance_observed_at,
                    balance_publish_seq: slot.balance_publish_seq,
                    pre_unauth_seq: slot.pre_unauth_seq,
                    fallback_obs_ts: pace_core::provider_min_observed_ts(&p, orig_captured),
                    now_secs,
                };
                match crate::tier_b_balance::validate_tier_b_slot_state(fs, &check) {
                    crate::tier_b_balance::TierBSlotValidity::ActiveUnauth(attempt, reason)
                    | crate::tier_b_balance::TierBSlotValidity::PurgedOrRejected(Some((
                        attempt,
                        reason,
                    ))) => {
                        had_conflict = true;
                        mutated = true;
                        return make_degraded_tier_b_slot(p, acct, attempt, &reason);
                    }
                    crate::tier_b_balance::TierBSlotValidity::PurgedOrRejected(None) => {
                        had_conflict = true;
                        mutated = true;
                        let msg = "Balance reading was invalidated during refresh; retry";
                        let attempt = crate::cache::make_attempt_failure(
                            pace_core::RefreshAttemptKind::TransientError,
                            now_secs,
                            msg,
                        );
                        return make_degraded_tier_b_slot(p, acct, attempt, msg);
                    }
                    crate::tier_b_balance::TierBSlotValidity::SupersededByNewer
                        if reconcile_superseded =>
                    {
                        mutated = true;
                        let msg = "Newer balance reading arrived during refresh; retry";
                        let attempt = crate::cache::make_attempt_failure(
                            pace_core::RefreshAttemptKind::TransientError,
                            now_secs,
                            msg,
                        );
                        return make_degraded_tier_b_slot(p, acct, attempt, msg);
                    }
                    crate::tier_b_balance::TierBSlotValidity::Valid
                    | crate::tier_b_balance::TierBSlotValidity::SupersededByNewer => {}
                }
            }
            p
        })
        .collect();
    if !mutated {
        return (
            DashboardSnapshot {
                providers,
                ..snapshot
            },
            false,
        );
    }
    normalize_account_active_with_configured(
        &mut providers,
        &configured_accounts_from_slots(probed_slots),
    );
    (
        pace_core::build_dashboard_evaluated_at(orig_captured, orig_eval, providers),
        had_conflict,
    )
}

fn degrade_unverified_tier_b_slots(
    snapshot: DashboardSnapshot,
    probed_slots: &TierBSlotMap,
    now_secs: u64,
) -> DashboardSnapshot {
    let orig_captured = snapshot.captured_at_unix_secs;
    let orig_eval = snapshot.evaluated_at_unix_secs;
    let mut mutated = false;
    let msg = "Could not verify API balance cache lock; retry";
    let mut providers: Vec<ProviderSnapshot> = snapshot
        .providers
        .into_iter()
        .map(|p| {
            if matches!(p.state, ProviderState::Active { .. })
                && let Some(acct) = p.account_label.clone()
                && probed_slots.contains_key(&(p.id, acct.as_str().to_owned()))
            {
                mutated = true;
                let attempt = crate::cache::make_attempt_failure(
                    pace_core::RefreshAttemptKind::TransientError,
                    now_secs,
                    msg,
                );
                return make_degraded_tier_b_slot(p, acct, attempt, msg);
            }
            p
        })
        .collect();
    if !mutated {
        return DashboardSnapshot {
            providers,
            ..snapshot
        };
    }
    normalize_account_active_with_configured(
        &mut providers,
        &configured_accounts_from_slots(probed_slots),
    );
    pace_core::build_dashboard_evaluated_at(orig_captured, orig_eval, providers)
}

struct SweepFingerprints<'a> {
    pre_web: &'a str,
    post_web: &'a str,
    pre_web_by_provider: &'a std::collections::BTreeMap<ProviderId, String>,
    post_web_by_provider: &'a std::collections::BTreeMap<ProviderId, String>,
    pre_auth: &'a Option<String>,
    post_auth: &'a Option<String>,
    pre_budgets: &'a Option<String>,
    post_budgets: &'a Option<String>,
    pre_plugins: &'a Option<String>,
    post_plugins: &'a Option<String>,
    observed_claude_sl: &'a Option<String>,
    post_claude_sl: &'a Option<String>,
    claude_statusline_owner: Option<&'a ClaudeStatuslineOwner>,
    attached_budgets: &'a crate::budgets::AttachedBudgetsMap,
    pre_web_local_attempts: &'a PreWebLocalAttempts,
}

fn account_scoped_budget_window_set(
    attached_budgets: &crate::budgets::AttachedBudgetsMap,
) -> std::collections::BTreeSet<crate::history::ScopedBudgetWindowKey> {
    let mut set = std::collections::BTreeSet::new();
    for ((id, acct), rec) in attached_budgets {
        for (kind, pool) in &rec.account_scoped_windows {
            set.insert((
                *id,
                acct.clone(),
                *kind,
                pool.as_ref().map(|l| l.as_str().to_owned()),
            ));
        }
    }
    set
}

fn is_web_derived_attempt(attempt: &pace_core::RefreshAttempt) -> bool {
    matches!(
        attempt.kind,
        pace_core::RefreshAttemptKind::NeedsAttention
            | pace_core::RefreshAttemptKind::DisconnectIncomplete
    ) || (attempt.kind == pace_core::RefreshAttemptKind::Stale
        && attempt.detail.as_ref().is_some_and(|d| {
            let lower = d.as_str().to_ascii_lowercase();
            lower.contains("web sync") || lower.contains("web telemetry")
        }))
}

#[derive(Clone)]
struct LockedRecheckOutcome {
    recheck: crate::history::HistoryRecheck,
    auth_changed: bool,
    budgets_changed: bool,
    unauth_conflict: bool,
}

fn unchanged_web_provider_set(
    pre: &std::collections::BTreeMap<ProviderId, String>,
    post: &std::collections::BTreeMap<ProviderId, String>,
    cur: Option<&std::collections::BTreeMap<ProviderId, String>>,
) -> std::collections::BTreeSet<ProviderId> {
    pre.iter()
        .filter_map(|(id, pre_fp)| {
            let post_ok = post.get(id) == Some(pre_fp);
            let cur_ok = cur.is_none_or(|m| m.get(id) == Some(pre_fp));
            (post_ok && cur_ok).then_some(*id)
        })
        .collect()
}

fn should_record_reconciled_observation(
    snapshot: &DashboardSnapshot,
    outcome: &LockedRecheckOutcome,
) -> bool {
    let Some(b) = snapshot.bottleneck.as_ref() else {
        return false;
    };
    let Some(p) = pace_core::find_bottleneck_provider_idx(&snapshot.providers, b)
        .and_then(|idx| snapshot.providers.get(idx))
    else {
        return false;
    };
    if !outcome.recheck.plugins_ok() && matches!(p.id, ProviderId::Custom(_)) {
        return false;
    }
    if outcome
        .recheck
        .claude_statusline_changed_owner()
        .is_some_and(|owner| p.instance_key() == owner)
    {
        let is_web = matches!(
            b.source_health.unwrap_or(p.source_health),
            SourceHealth::WebSession | SourceHealth::BrowserExtension
        );
        let only_local_budgets = matches!(
            &p.state,
            ProviderState::Active { windows, .. }
                if !windows.is_empty() && windows.iter().all(|w| w.is_local_budget)
        );
        if !is_web && !only_local_budgets {
            return false;
        }
    }
    let eff_source = b.source_health.unwrap_or(p.source_health);
    outcome.recheck.web_ok_for(p.id)
        || !matches!(
            eff_source,
            SourceHealth::WebSession | SourceHealth::BrowserExtension
        )
}

fn reconcile_budgets_diagnostics_with_load(
    fs: &dyn FileSystem,
    budgets_load: &crate::budgets::BudgetsLoad,
    now_secs: u64,
    snapshot: DashboardSnapshot,
) -> DashboardSnapshot {
    let diag = match budgets_load {
        crate::budgets::BudgetsLoad::Corrupt(err) => {
            let cfg_path = crate::budgets::budgets_config_path_for_fs(fs);
            Some(crate::budgets::make_budgets_config_error_snapshot(
                cfg_path.as_deref(),
                err,
                now_secs,
            ))
        }
        crate::budgets::BudgetsLoad::Loaded(cfg) => {
            crate::budgets::build_unmatched_account_budgets_snapshot(
                fs,
                cfg,
                &snapshot.providers,
                now_secs,
            )
        }
        crate::budgets::BudgetsLoad::Missing => None,
    };
    let had_existing = snapshot
        .providers
        .iter()
        .any(|p| p.id == ProviderId::Custom(pace_core::CustomProviderId::BUDGETS_CONFIG_ERROR));
    if diag.is_none() && !had_existing {
        return snapshot;
    }
    let orig_captured = snapshot.captured_at_unix_secs;
    let orig_eval = snapshot.evaluated_at_unix_secs;
    let mut providers = snapshot.providers;
    providers
        .retain(|p| p.id != ProviderId::Custom(pace_core::CustomProviderId::BUDGETS_CONFIG_ERROR));
    if let Some(d) = diag {
        providers.push(d);
    }
    pace_core::build_dashboard_evaluated_at(orig_captured, orig_eval, providers)
}

fn reconcile_budgets_diagnostics(
    fs: &dyn FileSystem,
    clock: &dyn Clock,
    snapshot: DashboardSnapshot,
) -> DashboardSnapshot {
    let budgets_load = crate::budgets::load_budgets(fs);
    reconcile_budgets_diagnostics_with_load(fs, &budgets_load, clock.now_unix_secs(), snapshot)
}

fn reconcile_pre_lock_sweep(
    fs: &dyn FileSystem,
    clock: &dyn Clock,
    mut snapshot: DashboardSnapshot,
    tier_b_slots: &TierBSlotMap,
    attached_budgets: &crate::budgets::AttachedBudgetsMap,
    auth_changed: bool,
    budgets_changed: bool,
) -> (DashboardSnapshot, bool) {
    let epoch_changed =
        !tier_b_slots.is_empty() && tier_b_slots_have_epoch_change(fs, tier_b_slots);
    if auth_changed || epoch_changed {
        snapshot = prune_changed_tier_b_slots(fs, snapshot, tier_b_slots);
    }
    if budgets_changed {
        snapshot = strip_superseded_local_budgets(snapshot, tier_b_slots, attached_budgets);
    }
    let (mut snapshot, unauth_conflict) = if tier_b_slots.is_empty() {
        (snapshot, false)
    } else {
        apply_active_unauth_conflicts(fs, snapshot, tier_b_slots, clock.now_unix_secs(), false)
    };
    if auth_changed || epoch_changed || budgets_changed || unauth_conflict {
        snapshot = reconcile_budgets_diagnostics(fs, clock, snapshot);
    }
    (snapshot, unauth_conflict)
}

fn strip_superseded_web_providers(
    snapshot: DashboardSnapshot,
    probed_slots: &TierBSlotMap,
    attached_budgets: &crate::budgets::AttachedBudgetsMap,
    recheck: &crate::history::HistoryRecheck,
    pre_web_local_attempts: &PreWebLocalAttempts,
) -> DashboardSnapshot {
    let orig_captured = snapshot.captured_at_unix_secs;
    let orig_eval = snapshot.evaluated_at_unix_secs;
    let mut providers: Vec<ProviderSnapshot> = snapshot
        .providers
        .into_iter()
        .filter_map(|mut p| {
            let is_web = matches!(
                p.source_health,
                SourceHealth::WebSession | SourceHealth::BrowserExtension
            );
            if !is_web || recheck.web_ok_for(p.id) {
                return Some(p);
            }
            let acct_key = p.account_label.as_ref().map(|l| l.as_str().to_owned());
            let acct_scoped = attached_budgets
                .get(&(p.id, acct_key))
                .map_or(&[][..], |r| r.account_scoped_windows.as_slice());
            let kept_attempt = p
                .last_attempt
                .take()
                .filter(|a| !is_web_derived_attempt(a))
                .or_else(|| pre_web_local_attempts.get(&p.id).cloned());
            if let ProviderState::Active {
                plan_label,
                windows,
                sparkline,
                allowance_history,
                top_attribution,
            } = &mut p.state
            {
                windows.retain(|w| {
                    w.is_local_budget
                        && !acct_scoped
                            .iter()
                            .any(|(k, lbl)| *k == w.kind && lbl == &w.pool_label)
                });
                if !windows.is_empty() {
                    p.source_health = SourceHealth::LiveLocal;
                    p.quota_model = Some(pace_core::QuotaModel::CreditBalance);
                    p.account_label = None;
                    p.account_active = None;
                    p.reset_tokens = None;
                    if p.detected_path
                        .as_deref()
                        .is_some_and(|s| s.contains("web-telemetry"))
                    {
                        p.detected_path = None;
                    }
                    p.last_attempt = kept_attempt;
                    *plan_label = crate::cache::static_label("Local budget");
                    sparkline.clear();
                    allowance_history.clear();
                    *top_attribution = None;
                    return Some(p);
                }
            }
            if p.id.capabilities().always_present || p.detected_path.is_some() {
                let health = if p.detected_path.is_some() {
                    SourceHealth::DetectedNoApi
                } else {
                    SourceHealth::Missing
                };
                Some(
                    make_unconfigured(
                        p.id,
                        health,
                        p.detected_path,
                        "Web session changed; refreshing",
                    )
                    .with_last_attempt(kept_attempt),
                )
            } else {
                None
            }
        })
        .collect();
    retain_visible_providers(&mut providers);
    normalize_account_active_with_configured(
        &mut providers,
        &configured_accounts_from_slots(probed_slots),
    );
    pace_core::build_dashboard_evaluated_at(orig_captured, orig_eval, providers)
}

fn strip_single_claude_statusline_provider(
    mut p: ProviderSnapshot,
    owner_instance_key: &str,
    attached_budgets: &crate::budgets::AttachedBudgetsMap,
) -> ProviderSnapshot {
    if p.instance_key() != owner_instance_key
        || matches!(
            p.source_health,
            SourceHealth::WebSession | SourceHealth::BrowserExtension
        )
    {
        return p;
    }
    let acct_key = p.account_label.as_ref().map(|l| l.as_str().to_owned());
    let rec = attached_budgets.get(&(p.id, acct_key));
    let fallback_health = if p.detected_path.is_some() {
        SourceHealth::DetectedNoApi
    } else {
        SourceHealth::Missing
    };
    let make_unconf =
        |label: Option<pace_core::NonEmptyLabel>, active: Option<bool>, path: Option<String>| {
            let mut out = make_unconfigured(
                p.id,
                fallback_health,
                path,
                "Claude statusline changed; refreshing",
            )
            .with_account_active(active);
            out.account_label = label;
            out
        };
    match &mut p.state {
        ProviderState::Unconfigured { .. } => p,
        ProviderState::Degraded { reason } => {
            let is_budget_degraded = rec.is_some_and(|r| {
                r.promoted_or_degraded_from_unconfigured
                    || (r.attached_withheld
                        && crate::budgets::is_local_budget_withheld_message(reason.as_str()))
            });
            if is_budget_degraded {
                p
            } else {
                make_unconf(p.account_label, p.account_active, p.detected_path)
            }
        }
        ProviderState::Active {
            plan_label,
            windows,
            sparkline,
            allowance_history,
            top_attribution,
        } => {
            let before = windows.len();
            windows.retain(|w| w.is_local_budget);
            if windows.len() == before {
                return p;
            }
            let kept_budget_attempt = p.last_attempt.take().filter(|a| {
                a.detail
                    .as_ref()
                    .is_some_and(|d| crate::budgets::is_local_budget_withheld_message(d.as_str()))
            });
            if !windows.is_empty() {
                p.source_health = SourceHealth::LiveLocal;
                p.quota_model = Some(pace_core::QuotaModel::CreditBalance);
                p.reset_tokens = None;
                p.last_attempt = kept_budget_attempt;
                *plan_label = crate::cache::static_label("Local budget");
                sparkline.clear();
                allowance_history.clear();
                *top_attribution = None;
                return p;
            }
            if let Some(att) = kept_budget_attempt
                && let Some(detail) = att.detail.as_ref()
            {
                let mut deg = make_degraded(p.id, p.detected_path, detail.as_str())
                    .with_account_active(p.account_active)
                    .with_last_attempt(Some(att));
                deg.account_label = p.account_label;
                return deg;
            }
            make_unconf(p.account_label, p.account_active, p.detected_path)
        }
    }
}

fn strip_superseded_claude_statusline(
    snapshot: DashboardSnapshot,
    owner_instance_key: &str,
    probed_slots: &TierBSlotMap,
    attached_budgets: &crate::budgets::AttachedBudgetsMap,
) -> DashboardSnapshot {
    let orig_captured = snapshot.captured_at_unix_secs;
    let orig_eval = snapshot.evaluated_at_unix_secs;
    let mut providers: Vec<ProviderSnapshot> = snapshot
        .providers
        .into_iter()
        .map(|p| strip_single_claude_statusline_provider(p, owner_instance_key, attached_budgets))
        .collect();
    retain_visible_providers(&mut providers);
    normalize_account_active_with_configured(
        &mut providers,
        &configured_accounts_from_slots(probed_slots),
    );
    pace_core::build_dashboard_evaluated_at(orig_captured, orig_eval, providers)
}

fn classify_claude_statusline_recheck(
    ok: bool,
    observed_present: bool,
    owner: Option<&ClaudeStatuslineOwner>,
) -> crate::history::ClaudeStatuslineRecheckState {
    if !ok {
        crate::history::ClaudeStatuslineRecheckState::Changed {
            owner_instance_key: owner.map(|o| o.instance_key.clone()),
        }
    } else if observed_present
        && let Some(o) = owner
        && o.is_active_reading
    {
        crate::history::ClaudeStatuslineRecheckState::ValidatedReading {
            instance_key: o.instance_key.clone(),
        }
    } else {
        crate::history::ClaudeStatuslineRecheckState::Ok {
            owner_instance_key: owner.map(|o| o.instance_key.clone()),
        }
    }
}

fn reconcile_post_lock_outcome(
    fs: &dyn FileSystem,
    clock: &dyn Clock,
    cache_root: Option<&Path>,
    mut snapshot: DashboardSnapshot,
    tier_b_slots: &TierBSlotMap,
    fps: &SweepFingerprints<'_>,
    outcome: &LockedRecheckOutcome,
) -> DashboardSnapshot {
    let claude_stripped =
        !outcome.recheck.claude_statusline_ok() && fps.claude_statusline_owner.is_some();
    if !outcome.recheck.web_ok {
        snapshot = strip_superseded_web_providers(
            snapshot,
            tier_b_slots,
            fps.attached_budgets,
            &outcome.recheck,
            fps.pre_web_local_attempts,
        );
    }
    if let Some(owner) = fps
        .claude_statusline_owner
        .filter(|_| !outcome.recheck.claude_statusline_ok())
    {
        snapshot = strip_superseded_claude_statusline(
            snapshot,
            &owner.instance_key,
            tier_b_slots,
            fps.attached_budgets,
        );
    }
    if outcome.auth_changed {
        snapshot = prune_changed_tier_b_slots(fs, snapshot, tier_b_slots);
    }
    if outcome.budgets_changed {
        snapshot = strip_superseded_local_budgets(snapshot, tier_b_slots, fps.attached_budgets);
    }
    if let Some(root) = cache_root
        && (!outcome.recheck.web_ok || claude_stripped || outcome.budgets_changed)
    {
        crate::history::attach_allowance_history(root, &mut snapshot);
    }
    if outcome.unauth_conflict || !outcome.recheck.auth_ok() {
        let (reconciled2, _) =
            apply_active_unauth_conflicts(fs, snapshot, tier_b_slots, clock.now_unix_secs(), true);
        snapshot = reconciled2;
        if outcome.recheck.auth_invalidated() && !outcome.auth_changed && !outcome.unauth_conflict {
            snapshot =
                degrade_unverified_tier_b_slots(snapshot, tier_b_slots, clock.now_unix_secs());
        }
    }
    if !outcome.recheck.web_ok
        || claude_stripped
        || outcome.auth_changed
        || outcome.budgets_changed
        || outcome.unauth_conflict
        || !outcome.recheck.auth_ok()
    {
        snapshot = reconcile_budgets_diagnostics(fs, clock, snapshot);
    }
    snapshot
}

struct LockedDiskState {
    web_fp: String,
    budgets_fp: Option<String>,
    plugins_fp: Option<String>,
    auth_fp: Option<String>,
    claude_statusline_fp: Option<String>,
    now_secs: u64,
    lock_failed: bool,
}

struct InactiveTierBSlot {
    id: ProviderId,
    acct: String,
    region: Option<crate::secret_store::ApiRegion>,
    pre_floor: u64,
    pre_slot_seq: Option<u64>,
}

fn collect_inactive_probed_tier_b(
    snapshot: &DashboardSnapshot,
    tier_b_slots: &TierBSlotMap,
) -> Vec<InactiveTierBSlot> {
    snapshot
        .providers
        .iter()
        .filter_map(|p| {
            if matches!(p.state, ProviderState::Active { .. }) {
                return None;
            }
            let acct = p.account_label.as_ref()?.as_str().to_owned();
            let slot = tier_b_slots.get(&(p.id, acct.clone()))?;
            Some(InactiveTierBSlot {
                id: p.id,
                acct,
                region: slot.region,
                pre_floor: slot.pre_publish_floor,
                pre_slot_seq: slot.pre_slot_publish_seq,
            })
        })
        .collect()
}

fn any_inactive_tier_b_superseded(
    fs: &dyn FileSystem,
    inactive_probed: &[InactiveTierBSlot],
    now_secs: u64,
) -> bool {
    inactive_probed.iter().any(|slot| {
        crate::tier_b_balance::has_newer_valid_balance_published_since(
            fs,
            slot.id,
            &slot.acct,
            slot.region,
            slot.pre_floor,
            slot.pre_slot_seq,
            now_secs,
        )
    })
}

fn fallback_locked_disk_state(fps: &SweepFingerprints<'_>, now_secs: u64) -> LockedDiskState {
    LockedDiskState {
        web_fp: fps.post_web.to_owned(),
        budgets_fp: fps.post_budgets.clone(),
        plugins_fp: fps.post_plugins.clone(),
        auth_fp: fps.post_auth.clone(),
        claude_statusline_fp: fps.post_claude_sl.clone(),
        now_secs,
        lock_failed: true,
    }
}

#[allow(
    clippy::too_many_arguments,
    reason = "2026-12-29: lock-ordered history recheck and atomic snapshot commit"
)]
fn recheck_history_and_unauth_conflicts<FCommit>(
    fs: &dyn FileSystem,
    clock: &dyn Clock,
    cache_root: &Path,
    snapshot: &mut DashboardSnapshot,
    tier_b_slots: &TierBSlotMap,
    fps: &SweepFingerprints<'_>,
    initial_unauth: bool,
    commit_fn: FCommit,
) -> LockedRecheckOutcome
where
    FCommit: FnOnce(&DashboardSnapshot, crate::history::HistoryRecheck, &LockedDiskState),
{
    let active_probed = collect_active_probed_tier_b(snapshot, tier_b_slots);
    let inactive_probed = collect_inactive_probed_tier_b(snapshot, tier_b_slots);
    let mut locked_unauth = false;
    let mut superseded_tier_b = false;
    let mut auth_changed = fps.post_auth != fps.pre_auth;
    let mut budgets_changed = fps.post_budgets != fps.pre_budgets;
    let locked_disk = std::cell::RefCell::new(None);
    let recheck = crate::history::record_history_and_commit_locked(
        cache_root,
        snapshot,
        !tier_b_slots.is_empty(),
        || {
            let now_secs = clock.now_unix_secs();
            if !active_probed.is_empty() {
                let flags =
                    evaluate_active_probed_tier_b(fs, &active_probed, tier_b_slots, now_secs);
                locked_unauth = flags.has_rejection;
                superseded_tier_b = flags.has_superseded;
            }
            if !superseded_tier_b {
                superseded_tier_b = any_inactive_tier_b_superseded(fs, &inactive_probed, now_secs);
            }
            let cur = sample_post_sweep_fingerprints(fs);
            let unchanged_web = unchanged_web_provider_set(
                fps.pre_web_by_provider,
                fps.post_web_by_provider,
                Some(&cur.web_by_provider),
            );
            let epoch_changed =
                !tier_b_slots.is_empty() && tier_b_slots_have_epoch_change(fs, tier_b_slots);
            auth_changed =
                fps.post_auth != fps.pre_auth || &cur.auth_fp != fps.pre_auth || epoch_changed;
            budgets_changed =
                fps.post_budgets != fps.pre_budgets || &cur.budgets_fp != fps.pre_budgets;
            let plugins_changed =
                fps.post_plugins != fps.pre_plugins || &cur.plugins_fp != fps.pre_plugins;
            let claude_statusline_ok = fps.post_claude_sl == fps.observed_claude_sl
                && &cur.claude_sl_fp == fps.observed_claude_sl;
            let web_ok = fps.post_web == fps.pre_web && cur.web_fp.as_str() == fps.pre_web;
            *locked_disk.borrow_mut() = Some(LockedDiskState {
                web_fp: cur.web_fp,
                budgets_fp: cur.budgets_fp,
                plugins_fp: cur.plugins_fp,
                auth_fp: cur.auth_fp,
                claude_statusline_fp: cur.claude_sl_fp,
                now_secs,
                lock_failed: false,
            });
            let has_aborted_tier_b = tier_b_slots.values().any(|s| s.aborted_mid_sweep);
            let auth_state = if auth_changed || initial_unauth || locked_unauth {
                crate::history::AuthRecheckState::Invalidated
            } else if superseded_tier_b || has_aborted_tier_b {
                crate::history::AuthRecheckState::SupersededOnly
            } else {
                crate::history::AuthRecheckState::Ok
            };
            let account_scoped_budget_windows = if web_ok {
                std::collections::BTreeSet::new()
            } else {
                account_scoped_budget_window_set(fps.attached_budgets)
            };
            crate::history::HistoryRecheck {
                web_ok,
                unchanged_web_providers: Some(unchanged_web),
                account_scoped_budget_windows,
                auth_state,
                budgets_ok: !budgets_changed,
                plugins_state: if plugins_changed {
                    crate::history::PluginsRecheckState::Changed
                } else {
                    crate::history::PluginsRecheckState::Ok
                },
                claude_statusline_state: classify_claude_statusline_recheck(
                    claude_statusline_ok,
                    fps.observed_claude_sl.is_some(),
                    fps.claude_statusline_owner,
                ),
                lock_failed: false,
            }
        },
        |snap_ref, recheck| {
            let mut disk = locked_disk
                .borrow_mut()
                .take()
                .unwrap_or_else(|| fallback_locked_disk_state(fps, clock.now_unix_secs()));
            disk.lock_failed = disk.lock_failed || recheck.lock_failed;
            commit_fn(snap_ref, recheck, &disk);
        },
    );
    LockedRecheckOutcome {
        recheck,
        auth_changed,
        budgets_changed,
        unauth_conflict: initial_unauth || locked_unauth,
    }
}

fn read_existing_cached_snapshot(path: &str) -> Option<CachedSnapshotFile> {
    let target = Path::new(path);
    let (file, _) = open_regular_file_nofollow(target, false)?;
    let mut raw = Vec::new();
    std::io::Read::read_to_end(
        &mut std::io::Read::take(file, (MAX_SNAPSHOT_FILE_BYTES as u64) + 1),
        &mut raw,
    )
    .ok()?;
    if raw.len() > MAX_SNAPSHOT_FILE_BYTES {
        return None;
    }
    serde_json::from_slice::<CachedSnapshotFile>(&raw).ok()
}

fn existing_snapshot_is_currently_valid(
    fs: &dyn FileSystem,
    existing: &CachedSnapshotFile,
    disk: &LockedDiskState,
) -> bool {
    existing.snapshot.schema_version == pace_core::domain::SNAPSHOT_SCHEMA_VERSION
        && existing.snapshot.captured_at_unix_secs <= disk.now_secs
        && existing.web_state_fingerprint.as_deref() == Some(disk.web_fp.as_str())
        && existing.budgets_fingerprint == disk.budgets_fp
        && existing.plugins_fingerprint == disk.plugins_fp
        && existing.auth_index_fingerprint == disk.auth_fp
        && existing.claude_statusline_fingerprint == disk.claude_statusline_fp
        && !crate::tier_b_balance::has_slot_epoch_mismatch_for_snapshot(
            fs,
            &existing.tier_b_slot_gens,
        )
        && !crate::tier_b_balance::has_invalidated_tier_b_slot_for_snapshot(
            fs,
            &existing.snapshot,
            &existing.tier_b_slot_gens,
            disk.now_secs,
        )
}

#[allow(
    clippy::too_many_arguments,
    reason = "2026-12-29: encapsulates locked snapshot commit vs valid-existing preservation"
)]
fn commit_snapshot_cache_decision(
    fs: &dyn FileSystem,
    cache_path: Option<&str>,
    snapshot: &DashboardSnapshot,
    tier_b_slots: &TierBSlotMap,
    persisted_auth: claude_pro::ClaudeSnapshotAuth,
    fps: &SweepFingerprints<'_>,
    disk: &LockedDiskState,
    all_ok: bool,
) {
    if disk.lock_failed {
        return;
    }
    let Some(path) = cache_path else {
        return;
    };
    let existing = read_existing_cached_snapshot(path);
    let existing_valid = existing
        .as_ref()
        .is_some_and(|ex| existing_snapshot_is_currently_valid(fs, ex, disk));
    if all_ok {
        if existing_valid
            && existing.as_ref().is_some_and(|ex| {
                ex.snapshot.captured_at_unix_secs > snapshot.captured_at_unix_secs
            })
        {
            return;
        }
        write_cached_snapshot_file(
            path,
            snapshot,
            SnapshotCacheMeta {
                claude_auth: persisted_auth,
                web_state_fingerprint: fps.post_web.to_owned(),
                budgets_fingerprint: fps.pre_budgets.clone(),
                plugins_fingerprint: fps.pre_plugins.clone(),
                auth_index_fingerprint: fps.pre_auth.clone(),
                tier_b_slot_gens: collect_cached_tier_b_slot_gens(snapshot, tier_b_slots),
            },
            fps.observed_claude_sl.clone(),
        );
    } else if !existing_valid
        && Path::new(path).parent().is_some_and(|p| {
            !crate::fs_adapter::path_has_symlink_component(p)
                && std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_dir())
        })
    {
        let _ = std::fs::remove_file(path);
    }
}

fn resolve_persisted_claude_auth(
    snap: &DashboardSnapshot,
    claude_restored: bool,
    prev_auth: Option<&claude_pro::ClaudeSnapshotAuth>,
    fresh_claude_auth: &claude_pro::ClaudeSnapshotAuth,
) -> claude_pro::ClaudeSnapshotAuth {
    let active = snap
        .providers
        .iter()
        .any(|p| p.id == ProviderId::ClaudePro && matches!(p.state, ProviderState::Active { .. }));
    match (claude_restored, active, prev_auth) {
        (_, false, _) => claude_pro::ClaudeSnapshotAuth::NonOauth,
        (true, true, Some(a)) => a.clone(),
        _ => fresh_claude_auth.clone(),
    }
}

fn commit_and_outcome_without_cache_root(
    fs: &dyn FileSystem,
    tier_b_slots: &TierBSlotMap,
    fps: &SweepFingerprints<'_>,
    unauth_conflict: bool,
) -> LockedRecheckOutcome {
    let epoch_changed =
        !tier_b_slots.is_empty() && tier_b_slots_have_epoch_change(fs, tier_b_slots);
    let auth_changed = fps.post_auth != fps.pre_auth || epoch_changed;
    let budgets_changed = fps.post_budgets != fps.pre_budgets;
    let plugins_changed = fps.post_plugins != fps.pre_plugins;
    let web_ok = fps.post_web == fps.pre_web;
    let unchanged_web =
        unchanged_web_provider_set(fps.pre_web_by_provider, fps.post_web_by_provider, None);
    let has_aborted_tier_b = tier_b_slots.values().any(|s| s.aborted_mid_sweep);
    let auth_state = if auth_changed || unauth_conflict {
        crate::history::AuthRecheckState::Invalidated
    } else if has_aborted_tier_b {
        crate::history::AuthRecheckState::SupersededOnly
    } else {
        crate::history::AuthRecheckState::Ok
    };
    let account_scoped_budget_windows = if web_ok {
        std::collections::BTreeSet::new()
    } else {
        account_scoped_budget_window_set(fps.attached_budgets)
    };
    let recheck = crate::history::HistoryRecheck {
        web_ok,
        unchanged_web_providers: Some(unchanged_web),
        account_scoped_budget_windows,
        auth_state,
        budgets_ok: !budgets_changed,
        plugins_state: if plugins_changed {
            crate::history::PluginsRecheckState::Changed
        } else {
            crate::history::PluginsRecheckState::Ok
        },
        claude_statusline_state: classify_claude_statusline_recheck(
            fps.post_claude_sl == fps.observed_claude_sl,
            fps.observed_claude_sl.is_some(),
            fps.claude_statusline_owner,
        ),
        lock_failed: false,
    };
    LockedRecheckOutcome {
        recheck,
        auth_changed,
        budgets_changed,
        unauth_conflict,
    }
}

struct PreloadedSweepConfigs {
    plugins: (crate::custom_plugins::PluginsConfigLoad, Option<String>),
    budgets: (crate::budgets::BudgetsLoad, Option<String>),
}

struct PostSweepFingerprints {
    web_by_provider: std::collections::BTreeMap<ProviderId, String>,
    web_fp: String,
    budgets_fp: Option<String>,
    auth_fp: Option<String>,
    plugins_fp: Option<String>,
    claude_sl_fp: Option<String>,
}

fn sample_post_sweep_fingerprints(fs: &dyn FileSystem) -> PostSweepFingerprints {
    let web_by_provider = crate::web_telemetry::web_telemetry_provider_fingerprints(fs);
    let web_fp = crate::web_telemetry::aggregate_web_state_fingerprint(&web_by_provider);
    PostSweepFingerprints {
        web_by_provider,
        web_fp,
        budgets_fp: crate::budgets::budgets_state_fingerprint(fs),
        auth_fp: crate::secret_store::auth_index_state_fingerprint(fs),
        plugins_fp: crate::custom_plugins::providers_config_state_fingerprint(fs),
        claude_sl_fp: crate::claude_pro::statusline_state_fingerprint(fs),
    }
}

fn resolve_observed_claude_statusline(
    claude_restored: bool,
    previous: Option<&LoadedCachedSnapshot>,
    preserved: &DashboardSnapshot,
    sweep_fp: Option<String>,
    sweep_owner: Option<ClaudeStatuslineOwner>,
) -> (Option<String>, Option<ClaudeStatuslineOwner>) {
    if !claude_restored {
        return (sweep_fp, sweep_owner);
    }
    let prev_fp = previous.and_then(|p| p.claude_statusline_fingerprint.clone());
    let owner = prev_fp.as_ref().and_then(|_| {
        preserved
            .providers
            .iter()
            .find(|p| p.id == ProviderId::ClaudePro && p.account_label.is_none())
            .map(|p| ClaudeStatuslineOwner {
                instance_key: p.instance_key(),
                is_active_reading: false,
            })
    });
    (prev_fp, owner)
}

fn probe_live_and_persist_with_configs(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    cache_path: Option<&str>,
    previous: Option<&LoadedCachedSnapshot>,
    configs: PreloadedSweepConfigs,
    opts: &LiveProbeOpts<'_>,
) -> DashboardSnapshot {
    let pre_web_by_provider = crate::web_telemetry::web_telemetry_provider_fingerprints(fs);
    let pre_web_fp = crate::web_telemetry::aggregate_web_state_fingerprint(&pre_web_by_provider);
    let pre_auth_index_fp = crate::secret_store::auth_index_state_fingerprint(fs);
    let (plugins_load, pre_plugins_fp) = configs.plugins;
    let (budgets_load, pre_budgets_fp) = configs.budgets;
    let sweep_opts = ProbeSweepOpts {
        persist_cache_root: opts.persist_cache_root,
        allow_macos_keychain: opts.allow_macos_keychain,
        force_live: opts.force_live,
        budget_tz: &opts.budget_tz,
        secret_store: opts.secret_store,
        extra_snapshots: &[],
    };
    let sweep = probe_all_internal_detailed_with_configs(
        fs,
        cmd,
        clock,
        &sweep_opts,
        plugins_load,
        &budgets_load,
    );
    let (fresh_claude_auth, snapshot_now) =
        (sweep.claude_auth, sweep.snapshot.captured_at_unix_secs);
    let post = sample_post_sweep_fingerprints(fs);
    // Only retain prior snapshots across timeouts when they belong to the same plugins config.
    let prev_matching = previous.filter(|p| p.plugins_fingerprint == pre_plugins_fp);
    let prev_auth = prev_matching.map(|p| &p.claude_auth);
    let strip_prev_local_budgets =
        previous.is_some_and(|p| p.budgets_fingerprint != pre_budgets_fp);
    let (preserved, claude_restored) = preserve_recent_live_on_timeout_inner(
        prev_matching.map(|p| &p.snapshot),
        sweep.snapshot,
        snapshot_now,
        RECENT_LIVE_GRACE_SECS,
        strip_prev_local_budgets,
        Some(&sweep.timeout_overrides),
    );
    let (observed_claude_sl_fp, claude_statusline_owner) = resolve_observed_claude_statusline(
        claude_restored,
        previous,
        &preserved,
        sweep.claude_statusline_fp,
        sweep.claude_statusline_owner,
    );
    let (mut snapshot, unauth_conflict) = reconcile_pre_lock_sweep(
        fs,
        clock,
        preserved,
        &sweep.tier_b_slots,
        &sweep.attached_budgets,
        post.auth_fp != pre_auth_index_fp,
        post.budgets_fp != pre_budgets_fp,
    );
    let fps = SweepFingerprints {
        pre_web: &pre_web_fp,
        post_web: &post.web_fp,
        pre_web_by_provider: &pre_web_by_provider,
        post_web_by_provider: &post.web_by_provider,
        pre_auth: &pre_auth_index_fp,
        post_auth: &post.auth_fp,
        pre_budgets: &pre_budgets_fp,
        post_budgets: &post.budgets_fp,
        pre_plugins: &pre_plugins_fp,
        post_plugins: &post.plugins_fp,
        observed_claude_sl: &observed_claude_sl_fp,
        post_claude_sl: &post.claude_sl_fp,
        claude_statusline_owner: claude_statusline_owner.as_ref(),
        attached_budgets: &sweep.attached_budgets,
        pre_web_local_attempts: &sweep.pre_web_local_attempts,
    };
    let outcome = commit_live_probe_outcome(
        fs,
        clock,
        opts.persist_cache_root,
        cache_path,
        &mut snapshot,
        &sweep.tier_b_slots,
        &fps,
        claude_restored,
        prev_auth,
        &fresh_claude_auth,
        unauth_conflict,
    );
    snapshot = reconcile_post_lock_outcome(
        fs,
        clock,
        opts.persist_cache_root,
        snapshot,
        &sweep.tier_b_slots,
        &fps,
        &outcome,
    );
    if let Some(root) = opts.persist_cache_root
        && should_record_reconciled_observation(&snapshot, &outcome)
    {
        record_observation_in_cache(root, &snapshot);
    }
    snapshot
}

#[cfg(test)]
fn probe_live_and_persist_with_plugins(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    cache_path: Option<&str>,
    previous: Option<&LoadedCachedSnapshot>,
    plugins_state: (crate::custom_plugins::PluginsConfigLoad, Option<String>),
    opts: &LiveProbeOpts<'_>,
) -> DashboardSnapshot {
    let budgets_state = crate::budgets::load_budgets_with_fingerprint(fs);
    probe_live_and_persist_with_configs(
        fs,
        cmd,
        clock,
        cache_path,
        previous,
        PreloadedSweepConfigs {
            plugins: plugins_state,
            budgets: budgets_state,
        },
        opts,
    )
}

#[cfg(test)]
fn probe_live_and_persist(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    cache_path: Option<&str>,
    previous: Option<&LoadedCachedSnapshot>,
    opts: &LiveProbeOpts<'_>,
) -> DashboardSnapshot {
    let plugins_state = crate::custom_plugins::load_providers_config_with_fingerprint(fs);
    probe_live_and_persist_with_plugins(fs, cmd, clock, cache_path, previous, plugins_state, opts)
}

#[allow(
    clippy::too_many_arguments,
    reason = "2026-12-29: delegates locked vs unlocked snapshot commit decision out of probe_live_and_persist"
)]
fn commit_live_probe_outcome(
    fs: &dyn FileSystem,
    clock: &dyn Clock,
    persist_cache_root: Option<&Path>,
    cache_path: Option<&str>,
    snapshot: &mut DashboardSnapshot,
    tier_b_slots: &TierBSlotMap,
    fps: &SweepFingerprints<'_>,
    claude_restored: bool,
    prev_auth: Option<&claude_pro::ClaudeSnapshotAuth>,
    fresh_claude_auth: &claude_pro::ClaudeSnapshotAuth,
    unauth_conflict: bool,
) -> LockedRecheckOutcome {
    let Some(root) = persist_cache_root else {
        return commit_and_outcome_without_cache_root(fs, tier_b_slots, fps, unauth_conflict);
    };
    let expected_parent = root.join("pace");
    let locked_cache_path =
        cache_path.filter(|p| Path::new(p).parent() == Some(expected_parent.as_path()));
    recheck_history_and_unauth_conflicts(
        fs,
        clock,
        root,
        snapshot,
        tier_b_slots,
        fps,
        unauth_conflict,
        |snap_ref, recheck, disk| {
            let ok = recheck.web_ok
                && recheck.auth_ok()
                && recheck.budgets_ok
                && recheck.plugins_ok()
                && recheck.claude_statusline_ok();
            let auth = resolve_persisted_claude_auth(
                snap_ref,
                claude_restored,
                prev_auth,
                fresh_claude_auth,
            );
            commit_snapshot_cache_decision(
                fs,
                locked_cache_path,
                snap_ref,
                tier_b_slots,
                auth,
                fps,
                disk,
                ok,
            );
        },
    )
}

#[derive(Clone)]
struct ProbeCacheOpts<'a> {
    ttl_secs: u64,
    persist_cache_root: Option<&'a Path>,
    allow_macos_keychain: bool,
    force_live: bool,
    budget_tz: crate::spend::SpendTimeZone,
    secret_store: &'a dyn pace_core::SecretStore,
}

fn probe_system_cached_with(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    opts: ProbeCacheOpts<'_>,
) -> DashboardSnapshot {
    let now = clock.now_unix_secs();
    let persist_snap_path = opts
        .persist_cache_root
        .map(|root| root.join("pace").join("last-snapshot.json"));
    let plugins_state = crate::custom_plugins::load_providers_config_with_fingerprint(fs);
    let budgets_state = crate::budgets::load_budgets_with_fingerprint(fs);
    let previous = load_cached_snapshot_with_fps(
        fs,
        cmd,
        clock,
        RECENT_LIVE_GRACE_SECS,
        opts.allow_macos_keychain,
        Some((&plugins_state.1, &budgets_state.1)),
    );

    if !opts.force_live
        && opts.ttl_secs > 0
        && let Some(ref prev) = previous
        && (now.saturating_sub(prev.snapshot.captured_at_unix_secs)) <= opts.ttl_secs
    {
        tracing::debug!(
            age_secs = now - prev.snapshot.captured_at_unix_secs,
            "returning cached snapshot"
        );
        let configured = configured_accounts_from_index(fs);
        let advanced = advance_cached_snapshot_with_history(
            prev.snapshot.clone(),
            now,
            opts.persist_cache_root,
            &configured,
        );
        let advanced = reconcile_budgets_diagnostics_with_load(fs, &budgets_state.0, now, advanced);
        if let Some(root) = opts.persist_cache_root {
            record_observation_in_cache(root, &advanced);
        }
        return advanced;
    }

    tracing::debug!(
        ttl_secs = opts.ttl_secs,
        force_live = opts.force_live,
        "probing live local providers"
    );
    probe_live_and_persist_with_configs(
        fs,
        cmd,
        clock,
        persist_snap_path.as_deref().and_then(Path::to_str),
        previous.as_ref(),
        PreloadedSweepConfigs {
            plugins: plugins_state,
            budgets: budgets_state,
        },
        &LiveProbeOpts {
            persist_cache_root: opts.persist_cache_root,
            allow_macos_keychain: opts.allow_macos_keychain,
            force_live: opts.force_live,
            budget_tz: opts.budget_tz,
            secret_store: opts.secret_store,
        },
    )
}

#[derive(Clone)]
struct AmbientProbeOpts<'a> {
    warm_ttl_secs: u64,
    stale_max_age_secs: u64,
    refresh_cooldown_secs: u64,
    persist_cache_root: Option<&'a Path>,
    allow_macos_keychain: bool,
    allow_background_refresh: bool,
    sweep_orphans_on_cold_miss: bool,
    budget_tz: crate::spend::SpendTimeZone,
    secret_store: &'a dyn pace_core::SecretStore,
}

fn probe_system_ambient_with<F>(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    opts: AmbientProbeOpts<'_>,
    spawn_refresh: F,
) -> AmbientProbeResult
where
    F: FnOnce() -> bool,
{
    let now = clock.now_unix_secs();
    let persist_snap_path = opts
        .persist_cache_root
        .map(|root| root.join("pace").join("last-snapshot.json"));
    let plugins_state = crate::custom_plugins::load_providers_config_with_fingerprint(fs);
    let budgets_state = crate::budgets::load_budgets_with_fingerprint(fs);
    let cached = load_cached_snapshot_with_fps(
        fs,
        cmd,
        clock,
        opts.stale_max_age_secs,
        opts.allow_macos_keychain,
        Some((&plugins_state.1, &budgets_state.1)),
    );
    if let Some(loaded) = cached {
        let snap = loaded.snapshot;
        let age_secs = now.saturating_sub(snap.captured_at_unix_secs);
        let configured = configured_accounts_from_index(fs);
        if age_secs <= opts.warm_ttl_secs {
            tracing::debug!(age_secs, "returning warm cached ambient snapshot");
            let advanced = advance_cached_snapshot_with_history(
                snap,
                now,
                opts.persist_cache_root,
                &configured,
            );
            let advanced =
                reconcile_budgets_diagnostics_with_load(fs, &budgets_state.0, now, advanced);
            if let Some(root) = opts.persist_cache_root {
                record_observation_in_cache(root, &advanced);
            }
            return AmbientProbeResult {
                snapshot: advanced,
                outcome: AmbientCacheOutcome::WarmHit,
                background_refresh_triggered: false,
            };
        }

        tracing::debug!(
            age_secs,
            "returning stale cached ambient snapshot without blocking"
        );
        let advanced =
            advance_cached_snapshot_with_history(snap, now, opts.persist_cache_root, &configured);
        let advanced = reconcile_budgets_diagnostics_with_load(fs, &budgets_state.0, now, advanced);
        if let Some(root) = opts.persist_cache_root {
            record_observation_in_cache(root, &advanced);
        }
        let background_refresh_triggered = if opts.allow_background_refresh
            && let Some(root) = opts.persist_cache_root
        {
            try_trigger_background_refresh(root, now, opts.refresh_cooldown_secs, spawn_refresh)
        } else {
            false
        };
        return AmbientProbeResult {
            snapshot: advanced,
            outcome: AmbientCacheOutcome::StaleHit,
            background_refresh_triggered,
        };
    }

    tracing::debug!("cold miss on ambient snapshot cache; probing live local providers");
    if opts.sweep_orphans_on_cold_miss
        && let Some(root) = opts.persist_cache_root
    {
        crate::watchdog::maybe_sweep_once_for_cache_root(root);
    }
    let snapshot = probe_live_and_persist_with_configs(
        fs,
        cmd,
        clock,
        persist_snap_path.as_deref().and_then(Path::to_str),
        None,
        PreloadedSweepConfigs {
            plugins: plugins_state,
            budgets: budgets_state,
        },
        &LiveProbeOpts {
            persist_cache_root: opts.persist_cache_root,
            allow_macos_keychain: opts.allow_macos_keychain,
            force_live: false,
            budget_tz: opts.budget_tz,
            secret_store: opts.secret_store,
        },
    );
    AmbientProbeResult {
        snapshot,
        outcome: AmbientCacheOutcome::ColdMiss,
        background_refresh_triggered: false,
    }
}

/// Cache-first ambient probe using injected filesystem, command runner, and clock boundaries.
///
/// - Warm cache (`<= 30s`, valid schema + auth/web fingerprint): returns immediately with zero probes.
/// - Past warm TTL (`> 30s` and `<= 24h`, valid schema + auth/web fingerprint): advances clocks,
///   keeps healthy readings unflagged while observation age is under `STALE_OBSERVATION_SECS` (`600s`),
///   demotes live sources to `SnapshotCache` with `RefreshAttemptKind::Stale` once aged `>= 600s`
///   or a window expired (preserving any failing `last_attempt`), returns immediately, and invokes
///   `spawn_refresh` at most once per cooldown when `allow_background_refresh` is `true` and
///   `persist_cache_root` is `Some`.
/// - Cold miss or invalidated fingerprint: runs a bounded live probe and persists or unlinks
///   `<root>/pace/last-snapshot.json` under `<root>`'s lock only when `persist_cache_root` is
///   `Some(root)` (never writing or unlinking `fs.cache_dir()` when it differs from `root`).
#[must_use]
pub fn probe_ambient_with<F>(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    persist_cache_root: Option<&Path>,
    allow_background_refresh: bool,
    spawn_refresh: F,
) -> AmbientProbeResult
where
    F: FnOnce() -> bool,
{
    probe_system_ambient_with(
        fs,
        cmd,
        clock,
        AmbientProbeOpts {
            warm_ttl_secs: AMBIENT_WARM_TTL_SECS,
            stale_max_age_secs: AMBIENT_STALE_MAX_AGE_SECS,
            refresh_cooldown_secs: BACKGROUND_REFRESH_COOLDOWN_SECS,
            persist_cache_root,
            allow_macos_keychain: false,
            allow_background_refresh,
            sweep_orphans_on_cold_miss: false,
            budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
            secret_store: &crate::secret_store::NullSecretStore,
        },
        spawn_refresh,
    )
}

/// Runs the cache-first ambient fast path on the host environment, delegating detached
/// background refreshes on stale hits to `spawn_refresh` unless `PACE_NO_BACKGROUND_REFRESH` is set.
#[must_use]
pub fn probe_local_system_ambient_with_refresh<F>(spawn_refresh: F) -> AmbientProbeResult
where
    F: FnOnce() -> bool,
{
    let fs = RealFileSystem::from_env();
    let cmd = RealCommandRunner;
    let secret_store = crate::secret_store::OsSecretStore::new(&cmd);
    let clock = SystemClock;
    let persist_cache = fs.cache_dir().map(PathBuf::from);
    probe_system_ambient_with(
        &fs,
        &cmd,
        &clock,
        AmbientProbeOpts {
            warm_ttl_secs: AMBIENT_WARM_TTL_SECS,
            stale_max_age_secs: AMBIENT_STALE_MAX_AGE_SECS,
            refresh_cooldown_secs: BACKGROUND_REFRESH_COOLDOWN_SECS,
            persist_cache_root: persist_cache.as_deref(),
            allow_macos_keychain: cfg!(target_os = "macos"),
            allow_background_refresh: !is_background_refresh_disabled(),
            sweep_orphans_on_cold_miss: true,
            budget_tz: crate::spend::SpendTimeZone::SystemLocal,
            secret_store: &secret_store,
        },
        spawn_refresh,
    )
}

/// Runs the cache-first ambient fast path on the host environment, spawning a detached `pace`
/// background refresh on stale cache hits unless `PACE_NO_BACKGROUND_REFRESH` is set.
#[must_use]
pub fn probe_local_system_ambient() -> DashboardSnapshot {
    probe_local_system_ambient_with_refresh(spawn_default_pace_refresh).snapshot
}

/// Returns a cached snapshot when younger than `ttl_secs`, otherwise probes live and writes atomically.
#[must_use]
pub fn probe_local_system_cached(ttl_secs: u64) -> DashboardSnapshot {
    let fs = RealFileSystem::from_env();
    let cmd = RealCommandRunner;
    let secret_store = crate::secret_store::OsSecretStore::new(&cmd);
    let clock = SystemClock;
    let persist_cache = fs.cache_dir().map(std::path::PathBuf::from);
    if let Some(ref cache_dir) = persist_cache {
        crate::watchdog::maybe_sweep_once_for_cache_root(cache_dir);
    }
    probe_system_cached_with(
        &fs,
        &cmd,
        &clock,
        ProbeCacheOpts {
            ttl_secs,
            persist_cache_root: persist_cache.as_deref(),
            allow_macos_keychain: cfg!(target_os = "macos"),
            force_live: false,
            budget_tz: crate::spend::SpendTimeZone::SystemLocal,
            secret_store: &secret_store,
        },
    )
}

/// Forces a live probe bypassing both `last-snapshot.json` and per-provider fresh caches
/// (such as GitHub Copilot's 5-minute cache), then updates the local snapshot cache atomically.
#[must_use]
pub fn probe_local_system_fresh() -> DashboardSnapshot {
    let fs = RealFileSystem::from_env();
    let cmd = RealCommandRunner;
    let secret_store = crate::secret_store::OsSecretStore::new(&cmd);
    let clock = SystemClock;
    let persist_cache = fs.cache_dir().map(std::path::PathBuf::from);
    if let Some(ref cache_dir) = persist_cache {
        crate::watchdog::maybe_sweep_once_for_cache_root(cache_dir);
    }
    probe_system_cached_with(
        &fs,
        &cmd,
        &clock,
        ProbeCacheOpts {
            ttl_secs: 0,
            persist_cache_root: persist_cache.as_deref(),
            allow_macos_keychain: cfg!(target_os = "macos"),
            force_live: true,
            budget_tz: crate::spend::SpendTimeZone::SystemLocal,
            secret_store: &secret_store,
        },
    )
}

/// Probes a synthetic fixture home directory with [`NullCommandRunner`] and deterministic clock.
#[must_use]
pub fn probe_fixture_dir(fixture_home: &str, now_unix_secs: u64) -> DashboardSnapshot {
    let fs = RealFileSystem::with_home(fixture_home);
    let cmd = NullCommandRunner;
    let clock = VirtualClock::new(now_unix_secs);
    probe_all(&fs, &cmd, &clock)
}

/// Probes a synthetic fixture home directory with a caller-supplied [`CommandRunner`] (for contract tests).
#[must_use]
pub fn probe_fixture_with_cmd(
    fixture_home: &str,
    cmd: &dyn CommandRunner,
    now_unix_secs: u64,
) -> DashboardSnapshot {
    let fs = RealFileSystem::with_home(fixture_home);
    let clock = VirtualClock::new(now_unix_secs);
    probe_all(&fs, cmd, &clock)
}

#[cfg(test)]
mod tests {
    use super::preserve_recent_live_on_timeout;
    use pace_core::{
        NonEmptyLabel, ProviderId, ProviderSnapshot, ProviderState, Ratio, SourceHealth,
        WindowDuration, WindowKind, build_dashboard, make_quota_window,
    };

    fn label(s: &str) -> NonEmptyLabel {
        NonEmptyLabel::new(s).unwrap_or_else(|_| NonEmptyLabel::fallback())
    }

    fn timed_out_grok_at(t: u64) -> pace_core::DashboardSnapshot {
        build_dashboard(
            t,
            vec![ProviderSnapshot {
                id: ProviderId::GrokUltra,
                display_name: label("Grok Ultra"),
                short_code: label("Grok"),
                account_label: None,
                account_active: None,
                source_health: SourceHealth::DetectedNoApi,
                detected_path: Some("/Users/user/.grok".to_owned()),
                state: ProviderState::Degraded {
                    reason: label("command `grok` timed out after 15000ms"),
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            }],
        )
    }

    #[test]
    fn preserve_recent_live_on_timeout_anchors_observation_and_demotes_to_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        let obs = 1_765_000_000;
        let win = make_quota_window(
            WindowKind::Weekly7d,
            None,
            Ratio::new(0.27).unwrap_or(Ratio::ZERO),
            Some(Ratio::new(0.20).unwrap_or(Ratio::ZERO)),
            WindowDuration::WEEKLY_7D,
            Some(obs),
            None,
            None,
        );
        let initial_rem = win.resets_in_secs.ok_or("missing initial reset")?;
        let initial_elapsed = win.elapsed.ok_or("missing initial elapsed")?.to_ppm();
        assert!(initial_rem > 1_000);

        let initial_live = build_dashboard(
            obs,
            vec![ProviderSnapshot {
                id: ProviderId::GrokUltra,
                display_name: label("Grok Ultra"),
                short_code: label("Grok"),
                account_label: None,
                account_active: None,
                source_health: SourceHealth::LiveLocal,
                detected_path: Some("/Users/user/.grok".to_owned()),
                state: ProviderState::Active {
                    plan_label: label("Grok Ultra"),
                    windows: vec![win],
                    sparkline: vec![27],
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            }],
        );

        let retry_1 = preserve_recent_live_on_timeout(
            Some(&initial_live),
            timed_out_grok_at(obs + 120),
            obs + 120,
            600,
        );
        assert_eq!(retry_1.active_count, 1);
        assert_eq!(
            retry_1.providers[0].source_health,
            SourceHealth::SnapshotCache
        );
        let ProviderState::Active { windows: w1, .. } = &retry_1.providers[0].state else {
            return Err("retry_1 should remain active".into());
        };
        let rem_1 = w1[0].resets_in_secs.ok_or("missing retry_1 reset")?;
        let elapsed_1 = w1[0].elapsed.ok_or("missing retry_1 elapsed")?.to_ppm();
        assert!(rem_1.abs_diff(initial_rem - 120) <= 2);
        assert!(elapsed_1 > initial_elapsed);

        let retry_2 = preserve_recent_live_on_timeout(
            Some(&retry_1),
            timed_out_grok_at(obs + 450),
            obs + 450,
            600,
        );
        assert_eq!(retry_2.active_count, 1);
        assert_eq!(
            retry_2.providers[0].source_health,
            SourceHealth::SnapshotCache
        );
        let ProviderState::Active { windows: w2, .. } = &retry_2.providers[0].state else {
            return Err("retry_2 should remain active".into());
        };
        let rem_2 = w2[0].resets_in_secs.ok_or("missing retry_2 reset")?;
        let elapsed_2 = w2[0].elapsed.ok_or("missing retry_2 elapsed")?.to_ppm();
        // Verify countdown tracks obs+450 (not obs+120+450 double-subtraction) and preserves observation_id.
        assert!(rem_2.abs_diff(initial_rem - 450) <= 2);
        assert!(elapsed_2 > elapsed_1);
        assert_eq!(
            bottleneck_obs_id(&initial_live)?,
            bottleneck_obs_id(&retry_1)?
        );
        assert_eq!(
            bottleneck_obs_id(&initial_live)?,
            bottleneck_obs_id(&retry_2)?
        );

        let expired = preserve_recent_live_on_timeout(
            Some(&retry_2),
            timed_out_grok_at(obs + 700),
            obs + 700,
            600,
        );
        assert_eq!(expired.active_count, 0);
        assert_eq!(expired.degraded_count, 1);
        Ok(())
    }

    #[test]
    fn preserve_recent_live_on_timeout_degrades_after_window_reset() {
        let obs = 1_765_000_000;
        let short_reset_win = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::new(0.90).unwrap_or(Ratio::ZERO),
            Some(Ratio::new(0.99).unwrap_or(Ratio::ZERO)),
            WindowDuration::ROLLING_5H,
            Some(obs),
            None,
            None,
        );
        let reset_rem = short_reset_win.resets_in_secs.unwrap_or(0);
        assert!(reset_rem <= 200);
        let near_reset_live = build_dashboard(
            obs,
            vec![ProviderSnapshot {
                id: ProviderId::GrokUltra,
                display_name: label("Grok Ultra"),
                short_code: label("Grok"),
                account_label: None,
                account_active: None,
                source_health: SourceHealth::LiveLocal,
                detected_path: None,
                state: ProviderState::Active {
                    plan_label: label("Grok Ultra"),
                    windows: vec![short_reset_win],
                    sparkline: vec![90],
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            }],
        );
        let after_reset = preserve_recent_live_on_timeout(
            Some(&near_reset_live),
            timed_out_grok_at(obs + reset_rem + 5),
            obs + reset_rem + 5,
            600,
        );
        assert_eq!(after_reset.active_count, 0);
        assert_eq!(after_reset.degraded_count, 1);
    }

    #[test]
    fn probe_presence_with_fs_checks_directories_without_reading_history()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::probe_presence_with_fs;
        use crate::fs_adapter::RealFileSystem;
        use pace_core::VirtualClock;

        let tmp = tempfile::TempDir::new()?;
        std::fs::create_dir_all(tmp.path().join(".codex/sessions/2026/12/15"))?;
        // Write invalid UTF-8 bytes in a session log; presence check must not open it.
        std::fs::write(
            tmp.path()
                .join(".codex/sessions/2026/12/15/rollout-big.jsonl"),
            [0xff, 0xfe, 0xfd],
        )?;

        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let clock = VirtualClock::new(1_765_000_000);
        let snap = probe_presence_with_fs(&fs, &clock);
        assert_eq!(snap.total_providers, 6);
        assert_eq!(snap.active_count, 0);
        let codex = snap
            .providers
            .iter()
            .find(|p| p.id == ProviderId::ChatGptPlus)
            .ok_or("missing codex")?;
        assert_eq!(codex.source_health, SourceHealth::DetectedNoApi);
        Ok(())
    }

    fn test_live_provider(
        id: ProviderId,
        name: &str,
        short: &str,
        path: &str,
        plan: &str,
        windows: Vec<pace_core::QuotaWindow>,
        sample: u8,
    ) -> ProviderSnapshot {
        ProviderSnapshot {
            id,
            display_name: label(name),
            short_code: label(short),
            account_label: None,
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: Some(path.to_owned()),
            state: ProviderState::Active {
                plan_label: label(plan),
                windows,
                sparkline: vec![sample],
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        }
    }

    #[test]
    fn advance_cached_snapshot_updates_countdown_and_clears_reset_windows()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::advance_cached_snapshot;

        let captured = 1_765_000_000;
        let mk_win = |kind, used, elapsed, dur| {
            make_quota_window(
                kind,
                None,
                Ratio::new(used).unwrap_or(Ratio::ZERO),
                Some(Ratio::new(elapsed).unwrap_or(Ratio::ZERO)),
                dur,
                Some(captured),
                None,
                None,
            )
        };
        let short_5h = mk_win(
            WindowKind::Rolling5h,
            0.95,
            0.99,
            WindowDuration::ROLLING_5H,
        );
        let rolling_reset_rem = short_5h.resets_in_secs.ok_or("missing 5h reset")?;
        assert!(rolling_reset_rem <= 200);
        let live_7d = mk_win(WindowKind::Weekly7d, 0.30, 0.20, WindowDuration::WEEKLY_7D);
        let weekly_reset_rem = live_7d.resets_in_secs.ok_or("missing 7d reset")?;
        let solo_5h = mk_win(
            WindowKind::Rolling5h,
            0.80,
            0.99,
            WindowDuration::ROLLING_5H,
        );

        let cached = build_dashboard(
            captured,
            vec![
                test_live_provider(
                    ProviderId::ChatGptPlus,
                    "ChatGPT Plus",
                    "Codex",
                    "/Users/user/.codex",
                    "ChatGPT Plus",
                    vec![short_5h, live_7d],
                    30,
                ),
                test_live_provider(
                    ProviderId::GrokUltra,
                    "Grok Ultra",
                    "Grok",
                    "/Users/user/.grok",
                    "Grok Ultra",
                    vec![solo_5h],
                    80,
                ),
            ],
        );

        // Advance 300s later so both 5h windows have reset while 7d continues cleanly.
        let advanced = advance_cached_snapshot(cached, captured + 300);
        assert_eq!(advanced.captured_at_unix_secs, captured);
        assert_eq!(advanced.active_count, 1);

        let codex = advanced
            .providers
            .iter()
            .find(|p| p.id == ProviderId::ChatGptPlus)
            .ok_or("missing codex")?;
        assert_eq!(codex.source_health, SourceHealth::SnapshotCache);
        let ProviderState::Active { windows, .. } = &codex.state else {
            return Err("codex should keep live 7d window".into());
        };
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].kind, WindowKind::Weekly7d);
        let updated_weekly_rem = windows[0]
            .resets_in_secs
            .ok_or("missing updated 7d reset")?;
        assert!(updated_weekly_rem.abs_diff(weekly_reset_rem - 300) <= 2);

        let grok = advanced
            .providers
            .iter()
            .find(|p| p.id == ProviderId::GrokUltra)
            .ok_or("missing grok")?;
        assert!(matches!(grok.state, ProviderState::Unconfigured { .. }));
        assert_eq!(grok.source_health, SourceHealth::DetectedNoApi);
        let bottleneck = advanced.bottleneck.ok_or("expected 7d bottleneck")?;
        assert_eq!(bottleneck.provider_id, ProviderId::ChatGptPlus);
        assert_eq!(bottleneck.window_kind, WindowKind::Weekly7d);
        Ok(())
    }

    #[test]
    fn advance_cached_snapshot_all_expired_clears_bottleneck() {
        use super::advance_cached_snapshot;

        let captured = 1_765_000_000;
        let solo_5h = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::new(1.0).unwrap_or(Ratio::ONE),
            Some(Ratio::new(0.99).unwrap_or(Ratio::ZERO)),
            WindowDuration::ROLLING_5H,
            Some(captured),
            None,
            None,
        );
        let cached = build_dashboard(
            captured,
            vec![ProviderSnapshot {
                id: ProviderId::GrokUltra,
                display_name: label("Grok Ultra"),
                short_code: label("Grok"),
                account_label: None,
                account_active: None,
                source_health: SourceHealth::LiveLocal,
                detected_path: Some("/Users/user/.grok".to_owned()),
                state: ProviderState::Active {
                    plan_label: label("Grok Ultra"),
                    windows: vec![solo_5h],
                    sparkline: vec![100],
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            }],
        );
        let advanced = advance_cached_snapshot(cached, captured + 300);
        assert_eq!(advanced.active_count, 0);
        assert!(advanced.bottleneck.is_none());
    }

    #[test]
    fn preserve_recent_live_on_timeout_keeps_live_windows_when_short_window_resets()
    -> Result<(), Box<dyn std::error::Error>> {
        let obs = 1_765_000_000;
        let short_5h = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::new(0.90).unwrap_or(Ratio::ZERO),
            Some(Ratio::new(0.99).unwrap_or(Ratio::ZERO)),
            WindowDuration::ROLLING_5H,
            Some(obs),
            None,
            None,
        );
        let reset_rem_5h = short_5h.resets_in_secs.ok_or("missing 5h reset")?;
        let live_7d = make_quota_window(
            WindowKind::Weekly7d,
            None,
            Ratio::new(0.40).unwrap_or(Ratio::ZERO),
            Some(Ratio::new(0.50).unwrap_or(Ratio::ZERO)),
            WindowDuration::WEEKLY_7D,
            Some(obs),
            None,
            None,
        );
        let orig_rem_7d = live_7d.resets_in_secs.ok_or("missing 7d reset")?;

        let live = build_dashboard(
            obs,
            vec![ProviderSnapshot {
                id: ProviderId::GrokUltra,
                display_name: label("Grok Ultra"),
                short_code: label("Grok"),
                account_label: None,
                account_active: None,
                source_health: SourceHealth::LiveLocal,
                detected_path: Some("/Users/user/.grok".to_owned()),
                state: ProviderState::Active {
                    plan_label: label("Grok Ultra"),
                    windows: vec![short_5h, live_7d],
                    sparkline: vec![90, 40],
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            }],
        );

        let dt = reset_rem_5h + 5;
        let retry = preserve_recent_live_on_timeout(
            Some(&live),
            timed_out_grok_at(obs + dt),
            obs + dt,
            600,
        );
        assert_eq!(retry.active_count, 1);
        assert_eq!(retry.degraded_count, 0);
        assert_eq!(
            retry.providers[0].source_health,
            SourceHealth::SnapshotCache
        );
        assert_eq!(
            retry.providers[0].last_attempt.as_ref().map(|a| a.kind),
            Some(pace_core::RefreshAttemptKind::TransientError)
        );
        assert!(
            retry.providers[0]
                .last_attempt
                .as_ref()
                .and_then(|a| a.detail.as_ref())
                .is_some_and(|d| d.as_str().contains("timed out"))
        );
        let ProviderState::Active { windows, .. } = &retry.providers[0].state else {
            return Err("expected weekly window to survive 5h reset".into());
        };
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].kind, WindowKind::Weekly7d);
        let rem_after = windows[0].resets_in_secs.ok_or("missing 7d reset")?;
        assert!(rem_after.abs_diff(orig_rem_7d - dt) <= 2);
        Ok(())
    }

    #[test]
    fn probe_all_normalizes_fast_provider_reset_while_waiting_for_slow_provider()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::fs_adapter::RealFileSystem;
        use crate::probe_all;
        use pace_core::{Clock, CommandError, CommandOutput, CommandRunner};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        use std::time::{Duration, Instant};

        struct AdvancingClock {
            now: Arc<AtomicU64>,
        }
        impl Clock for AdvancingClock {
            fn now_unix_secs(&self) -> u64 {
                self.now.load(Ordering::Acquire)
            }
        }

        struct SkewRunner {
            now: Arc<AtomicU64>,
            agy_returned: Arc<AtomicBool>,
        }
        impl CommandRunner for SkewRunner {
            fn run(
                &self,
                program: &str,
                _args: &[&str],
                _timeout_ms: u64,
            ) -> Result<CommandOutput, CommandError> {
                if program == "agy" {
                    self.agy_returned.store(true, Ordering::Release);
                    return Ok(CommandOutput {
                        exit_code: 0,
                        stdout: r#"{
                          "status": "SUCCESS",
                          "command": {
                            "data": {
                              "groups": [{
                                "name": "Gemini",
                                "buckets": [
                                  {"window": "5h", "disabled": false, "remaining_fraction": 0.1, "reset_time": "2025-12-06T05:46:42Z"},
                                  {"window": "weekly", "disabled": false, "remaining_fraction": 0.7, "reset_time": "2025-12-07T09:33:20Z"}
                                ]
                              }]
                            }
                          }
                        }"#.to_owned(),
                        stderr: String::new(),
                    });
                }
                if program == "grok" {
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while !self.agy_returned.load(Ordering::Acquire) && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    // Allow google_ultra thread to capture its completion timestamp before advancing the shared clock.
                    std::thread::sleep(Duration::from_millis(20));
                    self.now.store(1_765_000_015, Ordering::Release);
                    return Err(CommandError::TimedOut {
                        program: "grok".to_owned(),
                        timeout_ms: 15_000,
                    });
                }
                Err(CommandError::NotFound(program.to_owned()))
            }
        }

        let tmp = tempfile::TempDir::new()?;
        std::fs::create_dir_all(tmp.path().join(".gemini"))?;
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let shared_now = Arc::new(AtomicU64::new(1_765_000_000));
        let agy_returned = Arc::new(AtomicBool::new(false));
        let clock = AdvancingClock {
            now: Arc::clone(&shared_now),
        };
        let cmd = SkewRunner {
            now: shared_now,
            agy_returned,
        };

        let dashboard = probe_all(&fs, &cmd, &clock);
        assert_eq!(dashboard.captured_at_unix_secs, 1_765_000_015);
        let google = dashboard
            .providers
            .iter()
            .find(|p| p.id == ProviderId::GoogleUltra)
            .ok_or("missing google")?;
        let ProviderState::Active { windows, .. } = &google.state else {
            return Err("google weekly window should remain active".into());
        };
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].kind, WindowKind::Weekly7d);
        let rem = windows[0].resets_in_secs.ok_or("missing weekly reset")?;
        assert!(rem.abs_diff(100_000 - 15) <= 2);
        Ok(())
    }

    struct OauthUsageRunner {
        pct: f64,
        curl_calls: std::sync::atomic::AtomicUsize,
    }

    impl pace_core::CommandRunner for OauthUsageRunner {
        fn run(
            &self,
            program: &str,
            _args: &[&str],
            _timeout_ms: u64,
        ) -> Result<pace_core::CommandOutput, pace_core::CommandError> {
            Err(pace_core::CommandError::NotFound(program.to_owned()))
        }

        fn run_with_stdin(
            &self,
            program: &str,
            _args: &[&str],
            _stdin: &str,
            _timeout_ms: u64,
        ) -> Result<pace_core::CommandOutput, pace_core::CommandError> {
            if program == "curl" {
                self.curl_calls
                    .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                return Ok(pace_core::CommandOutput {
                    exit_code: 0,
                    stdout: format!(
                        "{{\"five_hour\":{{\"utilization\":{:.1},\"resets_at\":\"2026-12-18T20:00:00Z\"}}}}\n__PACE_HTTP_STATUS__:200\n",
                        self.pct
                    ),
                    stderr: String::new(),
                });
            }
            Err(pace_core::CommandError::NotFound(program.to_owned()))
        }
    }

    #[test]
    fn cached_dashboard_snapshot_invalidates_immediately_on_claude_oauth_change_or_signout()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{load_cached_snapshot_at, probe_system_cached_with};
        use crate::fs_adapter::RealFileSystem;
        use pace_core::VirtualClock;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let tmp = tempfile::TempDir::new()?;
        let claude_dir = tmp.path().join(".claude");
        let cache_root = tmp.path().join(".cache");
        std::fs::create_dir_all(&claude_dir)?;
        std::fs::create_dir_all(&cache_root)?;
        let cred_file = crate::claude_pro::test_credentials_path(&claude_dir);
        std::fs::write(
            &cred_file,
            r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-account-a","expiresAt":1900000000000,"subscriptionType":"pro"}}"#,
        )?;
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let now = 1_797_600_000;

        let cmd_a = OauthUsageRunner {
            pct: 25.0,
            curl_calls: AtomicUsize::new(0),
        };
        let snap_a = probe_system_cached_with(
            &fs,
            &cmd_a,
            &VirtualClock::new(now),
            super::ProbeCacheOpts {
                ttl_secs: 30,
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: false,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &crate::secret_store::NullSecretStore,
            },
        );
        assert_eq!(cmd_a.curl_calls.load(Ordering::Acquire), 1);
        assert_eq!(snap_a.active_count, 1);

        // Same account within 30s hits `last-snapshot.json` with zero additional curl calls.
        let cached_a = probe_system_cached_with(
            &fs,
            &cmd_a,
            &VirtualClock::new(now + 10),
            super::ProbeCacheOpts {
                ttl_secs: 30,
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: false,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &crate::secret_store::NullSecretStore,
            },
        );
        assert_eq!(cmd_a.curl_calls.load(Ordering::Acquire), 1);
        assert_eq!(cached_a.active_count, 1);

        // Switching accounts within 30s invalidates `last-snapshot.json` immediately.
        std::fs::write(
            &cred_file,
            r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-account-b","expiresAt":1900000000000,"subscriptionType":"max"}}"#,
        )?;
        assert!(
            load_cached_snapshot_at(&fs, &cmd_a, &VirtualClock::new(now + 12), 30, false).is_none()
        );
        let cmd_b = OauthUsageRunner {
            pct: 71.0,
            curl_calls: AtomicUsize::new(0),
        };
        let snap_b = probe_system_cached_with(
            &fs,
            &cmd_b,
            &VirtualClock::new(now + 12),
            super::ProbeCacheOpts {
                ttl_secs: 30,
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: false,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &crate::secret_store::NullSecretStore,
            },
        );
        assert_eq!(cmd_b.curl_calls.load(Ordering::Acquire), 1);
        let claude_b = snap_b
            .providers
            .iter()
            .find(|p| p.id == ProviderId::ClaudePro)
            .ok_or("missing claude")?;
        let ProviderState::Active { windows, .. } = &claude_b.state else {
            return Err("expected Account B active snapshot".into());
        };
        assert!((windows[0].used.get() - 0.71).abs() < 1e-4);

        // Signing out invalidates `last-snapshot.json` immediately as well.
        std::fs::remove_file(&cred_file)?;
        assert!(
            load_cached_snapshot_at(&fs, &cmd_b, &VirtualClock::new(now + 15), 86_400, false)
                .is_none()
        );
        Ok(())
    }

    fn bottleneck_obs_id(
        snap: &pace_core::DashboardSnapshot,
    ) -> Result<String, Box<dyn std::error::Error>> {
        snap.bottleneck
            .as_ref()
            .and_then(|b| b.observation_id.as_ref())
            .map(|id| id.as_str().to_owned())
            .ok_or_else(|| "missing bottleneck observation_id".into())
    }

    #[test]
    fn retained_observations_preserve_original_warning_across_bottleneck_change()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{
            advance_cached_snapshot, load_retained_observation, record_observation_in_cache,
        };
        use crate::fs_adapter::RealFileSystem;

        let tmp = tempfile::TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let t1 = 1_765_000_000;
        let t2 = t1 + 120;

        let snap_1 = build_dashboard(
            t1,
            vec![ProviderSnapshot {
                id: ProviderId::ClaudePro,
                display_name: label("Claude Pro"),
                short_code: label("Claude"),
                account_label: Some(label("Personal")),
                account_active: None,
                source_health: SourceHealth::LiveLocal,
                detected_path: Some("/secret/claude".to_owned()),
                state: ProviderState::Active {
                    plan_label: label("Claude Pro"),
                    windows: vec![make_quota_window(
                        WindowKind::Rolling5h,
                        None,
                        Ratio::new(0.72)?,
                        Some(Ratio::new(0.40)?),
                        WindowDuration::ROLLING_5H,
                        Some(t1),
                        None,
                        None,
                    )],
                    sparkline: vec![10, 72],
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            }],
        );
        let obs_1 = bottleneck_obs_id(&snap_1)?;
        record_observation_in_cache(&cache_root, &snap_1);

        let snap_2 = build_dashboard(
            t2,
            vec![ProviderSnapshot {
                id: ProviderId::ChatGptPlus,
                display_name: label("ChatGPT Plus"),
                short_code: label("Codex"),
                account_label: Some(label("Work")),
                account_active: None,
                source_health: SourceHealth::SnapshotCache,
                detected_path: Some("/secret/codex".to_owned()),
                state: ProviderState::Active {
                    plan_label: label("ChatGPT Plus"),
                    windows: vec![make_quota_window(
                        WindowKind::Weekly7d,
                        None,
                        Ratio::new(0.95)?,
                        Some(Ratio::new(0.30)?),
                        WindowDuration::WEEKLY_7D,
                        Some(t2),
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
            }],
        );
        let obs_2 = bottleneck_obs_id(&snap_2)?;
        assert_ne!(obs_1, obs_2);
        record_observation_in_cache(&cache_root, &snap_2);

        let loaded_1 = load_retained_observation(&fs, &obs_1).ok_or("missing retained obs_1")?;
        assert_eq!(loaded_1.provider_id, ProviderId::ClaudePro);
        assert_eq!(
            loaded_1.account_label.as_ref().map(NonEmptyLabel::as_str),
            Some("Personal")
        );
        assert_eq!(loaded_1.window.kind, WindowKind::Rolling5h);
        assert_eq!(loaded_1.window.used.percent_rounded(), 72);
        assert_eq!(loaded_1.window.observed_at_unix_secs, Some(t1));
        assert_eq!(loaded_1.source_health, SourceHealth::LiveLocal);

        let loaded_2 = load_retained_observation(&fs, &obs_2).ok_or("missing retained obs_2")?;
        assert_eq!(loaded_2.provider_id, ProviderId::ChatGptPlus);
        assert!(load_retained_observation(&fs, "obs-000000000000").is_none());

        // Advancing a cached snapshot by 2 seconds keeps the same observation ID and remains inspectable.
        let advanced = advance_cached_snapshot(snap_1, t1 + 2);
        let advanced_id = bottleneck_obs_id(&advanced)?;
        assert_eq!(advanced_id, obs_1);
        assert!(load_retained_observation(&fs, &advanced_id).is_some());
        Ok(())
    }

    fn sample_opencode_monthly_snapshot(
        t1: u64,
    ) -> Result<pace_core::DashboardSnapshot, Box<dyn std::error::Error>> {
        Ok(build_dashboard(
            t1,
            vec![ProviderSnapshot {
                id: ProviderId::OpenCodeGo,
                display_name: label("OpenCode Go"),
                short_code: label("OpenCode"),
                account_label: Some(label("Personal")),
                account_active: None,
                source_health: SourceHealth::LiveLocal,
                detected_path: None,
                state: ProviderState::Active {
                    plan_label: label("OpenCode Go"),
                    windows: vec![make_quota_window(
                        WindowKind::Monthly,
                        None,
                        Ratio::new(0.65)?,
                        Some(Ratio::new(0.50)?),
                        WindowDuration::MONTHLY_30D,
                        Some(t1),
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
            }],
        ))
    }

    #[test]
    fn promoted_cached_bottleneck_keeps_stable_observation_id()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{
            advance_cached_snapshot, load_retained_observation, record_observation_in_cache,
        };
        use crate::fs_adapter::RealFileSystem;

        let tmp = tempfile::TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let t1 = 1_765_000_000;
        // Promoted cached bottleneck after an exhausted short window expires must also keep one ID across ticks.
        let promoted_snap = build_dashboard(
            t1,
            vec![ProviderSnapshot {
                id: ProviderId::ClaudePro,
                display_name: label("Claude Pro"),
                short_code: label("Claude"),
                account_label: Some(label("Personal")),
                account_active: None,
                source_health: SourceHealth::LiveLocal,
                detected_path: None,
                state: ProviderState::Active {
                    plan_label: label("Claude Pro"),
                    windows: vec![
                        make_quota_window(
                            WindowKind::Rolling5h,
                            None,
                            Ratio::new(1.0)?,
                            Some(Ratio::new(0.9999)?),
                            WindowDuration::ROLLING_5H,
                            Some(t1),
                            None,
                            None,
                        ),
                        make_quota_window(
                            WindowKind::Weekly7d,
                            None,
                            Ratio::new(0.85)?,
                            Some(Ratio::new(0.40)?),
                            WindowDuration::WEEKLY_7D,
                            Some(t1),
                            None,
                            None,
                        ),
                    ],
                    sparkline: Vec::new(),
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            }],
        );
        let promo_1 = advance_cached_snapshot(promoted_snap.clone(), t1 + 5);
        let promo_2 = advance_cached_snapshot(promoted_snap, t1 + 8);
        assert_eq!(
            promo_1.bottleneck.as_ref().map(|b| b.window_kind),
            Some(WindowKind::Weekly7d)
        );
        assert_eq!(
            (
                promo_1.captured_at_unix_secs,
                promo_1.evaluated_at_unix_secs,
                promo_2.evaluated_at_unix_secs
            ),
            (t1, Some(t1 + 5), Some(t1 + 8))
        );
        let promo_id = bottleneck_obs_id(&promo_1)?;
        assert_eq!(promo_id, bottleneck_obs_id(&promo_2)?);
        record_observation_in_cache(&cache_root, &promo_1);
        record_observation_in_cache(&cache_root, &promo_2);
        let retained = load_retained_observation(&fs, &promo_id).ok_or("missing promo warning")?;
        assert_eq!(
            (
                retained.captured_at_unix_secs,
                retained.evaluated_at_unix_secs,
                retained.window.observed_at_unix_secs
            ),
            (t1, Some(t1 + 5), Some(t1))
        );

        let monthly_snap = sample_opencode_monthly_snapshot(t1)?;
        let monthly_adv = advance_cached_snapshot(monthly_snap.clone(), t1 + 4);
        assert_eq!(
            bottleneck_obs_id(&monthly_snap)?,
            bottleneck_obs_id(&monthly_adv)?
        );
        Ok(())
    }

    #[test]
    fn retained_observations_survive_concurrent_writers() -> Result<(), Box<dyn std::error::Error>>
    {
        use super::{load_retained_observation, record_observation_in_cache};
        use crate::fs_adapter::RealFileSystem;

        let t2 = 1_765_000_060;
        let concurrent_dir = tempfile::TempDir::new()?;
        let concurrent_root = concurrent_dir.path().join(".cache");
        let mut expected_ids = Vec::new();
        let mut handles = Vec::new();
        for idx in 0_u64..8 {
            let root_clone = concurrent_root.clone();
            let ts = t2 + 100 + idx;
            let snap = build_dashboard(
                ts,
                vec![ProviderSnapshot {
                    id: ProviderId::GoogleUltra,
                    display_name: label("Google Ultra"),
                    short_code: label("Gemini"),
                    account_label: Some(label(&format!("Acct{idx}"))),
                    account_active: None,
                    source_health: SourceHealth::LiveLocal,
                    detected_path: None,
                    state: ProviderState::Active {
                        plan_label: label("Google AI Ultra"),
                        windows: vec![make_quota_window(
                            WindowKind::Rolling5h,
                            Some(label("Gemini")),
                            Ratio::new(0.80)?,
                            Some(Ratio::new(0.30)?),
                            WindowDuration::ROLLING_5H,
                            Some(ts),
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
                }],
            );
            let id = bottleneck_obs_id(&snap)?;
            expected_ids.push(id);
            handles.push(std::thread::spawn(move || {
                record_observation_in_cache(&root_clone, &snap);
            }));
        }
        for handle in handles {
            handle.join().map_err(|_| "writer thread panicked")?;
        }
        let concurrent_fs =
            RealFileSystem::with_home(concurrent_dir.path().to_string_lossy().as_ref());
        for id in expected_ids {
            assert!(
                load_retained_observation(&concurrent_fs, &id).is_some(),
                "lost concurrent observation {id}"
            );
        }
        Ok(())
    }

    #[test]
    fn retained_observations_cap_bytes_and_skip_fifo() -> Result<(), Box<dyn std::error::Error>> {
        use super::{
            MAX_OBSERVATIONS_FILE_BYTES, load_retained_observation, record_observation_in_cache,
        };
        use crate::fs_adapter::RealFileSystem;

        let tmp = tempfile::TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let big_plan = "P".repeat(9 * 1024);
        let mut last_id = String::new();
        for idx in 0_u64..32 {
            let ts = 1_765_000_000 + idx;
            let snap = build_dashboard(
                ts,
                vec![ProviderSnapshot {
                    id: ProviderId::ClaudePro,
                    display_name: label("Claude Pro"),
                    short_code: label("Claude"),
                    account_label: Some(label(&format!("Acct{idx}"))),
                    account_active: None,
                    source_health: SourceHealth::LiveLocal,
                    detected_path: None,
                    state: ProviderState::Active {
                        plan_label: label(&big_plan),
                        windows: vec![make_quota_window(
                            WindowKind::Rolling5h,
                            None,
                            Ratio::new(0.90)?,
                            Some(Ratio::new(0.30)?),
                            WindowDuration::ROLLING_5H,
                            Some(ts),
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
                }],
            );
            last_id = bottleneck_obs_id(&snap)?;
            record_observation_in_cache(&cache_root, &snap);
        }
        let obs_path = cache_root.join("pace").join("observations.json");
        assert!(std::fs::metadata(&obs_path)?.len() <= MAX_OBSERVATIONS_FILE_BYTES as u64);
        assert!(load_retained_observation(&fs, &last_id).is_some());

        #[cfg(unix)]
        {
            let fifo_dir = tempfile::TempDir::new()?;
            let pace_dir = fifo_dir.path().join(".cache").join("pace");
            std::fs::create_dir_all(&pace_dir)?;
            let fifo_path = pace_dir.join("observations.json");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo_path)
                .status()?;
            assert!(status.success());
            let fifo_fs = RealFileSystem::with_home(fifo_dir.path().to_string_lossy().as_ref());
            assert!(load_retained_observation(&fifo_fs, "obs-0123456789ab").is_none());
        }
        Ok(())
    }

    #[test]
    fn advance_provider_drops_expired_window_when_timestamps_match()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::advance_provider_to_now;

        let now = 1_765_000_000;
        let expired_win = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::new(1.0)?,
            Some(Ratio::new(0.99)?),
            WindowDuration::ROLLING_5H,
            Some(now - 20),
            None,
            None,
        )
        .with_resets_at(Some(now));
        let provider = ProviderSnapshot {
            id: ProviderId::ChatGptPlus,
            display_name: label("ChatGPT Plus"),
            short_code: label("Codex"),
            account_label: None,
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: Some("~/.codex".to_owned()),
            state: ProviderState::Active {
                plan_label: label("ChatGPT Plus"),
                windows: vec![expired_win],
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };
        let normalized = advance_provider_to_now(
            provider,
            now,
            now,
            super::AdvanceLivePolicy::PreserveLive,
            "Quota window expired; refreshing…",
        );
        assert!(matches!(
            normalized.state,
            ProviderState::Unconfigured { .. }
        ));
        Ok(())
    }

    #[test]
    fn advance_cached_snapshot_degrades_web_observation_past_24h_cap()
    -> Result<(), Box<dyn std::error::Error>> {
        let captured = 1_765_000_000;
        let obs_ts = captured - 23 * 3_600;
        let win = make_quota_window(
            WindowKind::Weekly7d,
            None,
            Ratio::new(0.25)?,
            Some(Ratio::new(0.40)?),
            WindowDuration::WEEKLY_7D,
            Some(obs_ts),
            None,
            None,
        )
        .with_resets_at(Some(captured + 4 * 86_400));
        let cached = build_dashboard(
            captured,
            vec![ProviderSnapshot {
                id: ProviderId::ClaudePro,
                display_name: label("Claude Pro"),
                short_code: label("Claude"),
                account_label: None,
                account_active: None,
                source_health: SourceHealth::WebSession,
                detected_path: Some("~/.claude".to_owned()),
                state: ProviderState::Active {
                    plan_label: label("Claude Pro"),
                    windows: vec![win],
                    sparkline: Vec::new(),
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            }],
        );
        let advanced = super::advance_cached_snapshot(cached, captured + 2 * 3_600);
        assert_eq!(advanced.active_count, 0);
        assert_eq!(advanced.degraded_count, 1);
        assert!(advanced.bottleneck.is_none());
        assert!(matches!(
            advanced.providers[0].state,
            ProviderState::Degraded { .. }
        ));
        assert_eq!(
            advanced.providers[0].last_attempt.as_ref().map(|a| a.kind),
            Some(pace_core::RefreshAttemptKind::Stale)
        );
        Ok(())
    }

    #[test]
    fn advance_cached_snapshot_keeps_fresh_live_local_within_5m()
    -> Result<(), Box<dyn std::error::Error>> {
        let captured = 1_765_000_000;
        let win = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::new(0.25)?,
            Some(Ratio::new(0.50)?),
            WindowDuration::ROLLING_5H,
            Some(captured),
            None,
            None,
        )
        .with_resets_at(Some(captured + 9_000));
        let cached = build_dashboard(
            captured,
            vec![ProviderSnapshot {
                id: ProviderId::ClaudePro,
                display_name: label("Claude Pro"),
                short_code: label("Claude"),
                account_label: None,
                account_active: None,
                source_health: SourceHealth::LiveLocal,
                detected_path: Some("~/.claude".to_owned()),
                state: ProviderState::Active {
                    plan_label: label("Claude Pro"),
                    windows: vec![win],
                    sparkline: Vec::new(),
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            }],
        );
        let reused = super::advance_cached_snapshot(cached, captured + 1);
        assert_eq!(reused.providers[0].source_health, SourceHealth::LiveLocal);
        assert_eq!(
            pace_core::summarize_snapshot_freshness(&reused).attention_count,
            0
        );
        Ok(())
    }

    #[test]
    fn concurrent_attention_change_skips_persisting_stale_snapshot_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::web_telemetry::{
            WebAttentionKind, WebConnectorAttention, write_web_connector_attention_atomic,
        };
        use crate::{NullCommandRunner, RealFileSystem};
        use pace_core::{
            CommandError, CommandOutput, CommandRunner, RefreshAttemptKind, VirtualClock,
        };
        use std::path::PathBuf;

        struct MutateAttentionOnGrok {
            cache_root: PathBuf,
            now: u64,
        }
        impl CommandRunner for MutateAttentionOnGrok {
            fn run(
                &self,
                program: &str,
                _args: &[&str],
                _timeout_ms: u64,
            ) -> Result<CommandOutput, CommandError> {
                if program == "grok" {
                    let _ = write_web_connector_attention_atomic(
                        &self.cache_root,
                        ProviderId::ClaudePro,
                        Some(&WebConnectorAttention {
                            kind: WebAttentionKind::SessionExpired,
                            reason: "Session expired mid-probe".to_owned(),
                            updated_at_unix_secs: self.now,
                        }),
                    );
                }
                Err(CommandError::NotFound(program.to_owned()))
            }
        }

        let now = 1_765_000_000;
        let tmp = tempfile::TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = MutateAttentionOnGrok {
            cache_root: cache_root.clone(),
            now,
        };
        let clock = VirtualClock::new(now);

        let _first = super::probe_system_cached_with(
            &fs,
            &cmd,
            &clock,
            super::ProbeCacheOpts {
                ttl_secs: 300,
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: false,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &crate::secret_store::NullSecretStore,
            },
        );
        // Because Claude's attention file changed while `grok` ran, stale cache must not be written.
        assert!(
            !cache_root.join("pace").join("last-snapshot.json").exists(),
            "stale last-snapshot.json should not be published after mid-probe attention change"
        );

        let second = super::probe_system_cached_with(
            &fs,
            &NullCommandRunner,
            &clock,
            super::ProbeCacheOpts {
                ttl_secs: 300,
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: false,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &crate::secret_store::NullSecretStore,
            },
        );
        let claude = second
            .providers
            .iter()
            .find(|p| p.id == ProviderId::ClaudePro)
            .ok_or("missing ClaudePro")?;
        assert_eq!(
            claude.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::NeedsAttention)
        );
        assert!(cache_root.join("pace").join("last-snapshot.json").exists());
        Ok(())
    }

    #[test]
    fn preserve_recent_live_on_timeout_retains_disconnect_incomplete()
    -> Result<(), Box<dyn std::error::Error>> {
        use pace_core::RefreshAttemptKind;

        let now = 1_765_000_000;
        let win = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::new(0.40)?,
            Some(Ratio::new(0.50)?),
            WindowDuration::ROLLING_5H,
            Some(now - 30),
            None,
            None,
        )
        .with_resets_at(Some(now + 9_000));
        let prev = build_dashboard(
            now - 30,
            vec![ProviderSnapshot {
                id: ProviderId::ClaudePro,
                display_name: label("Claude Pro"),
                short_code: label("Claude"),
                account_label: None,
                account_active: None,
                source_health: SourceHealth::LiveLocal,
                detected_path: Some("~/.claude".to_owned()),
                state: ProviderState::Active {
                    plan_label: label("Claude Pro"),
                    windows: vec![win],
                    sparkline: Vec::new(),
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            }],
        );
        let timed_out = build_dashboard(
            now,
            vec![ProviderSnapshot {
                id: ProviderId::ClaudePro,
                display_name: label("Claude Pro"),
                short_code: label("Claude"),
                account_label: None,
                account_active: None,
                source_health: SourceHealth::DetectedNoApi,
                detected_path: Some("~/.claude".to_owned()),
                state: ProviderState::Degraded {
                    reason: label("claude probe timed out"),
                },
                last_attempt: Some(pace_core::RefreshAttempt {
                    kind: RefreshAttemptKind::DisconnectIncomplete,
                    attempted_at_unix_secs: now - 10,
                    detail: Some(label(
                        "Session cleanup incomplete — click Disconnect to retry",
                    )),
                    retry_after_unix_secs: None,
                }),
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            }],
        );
        let merged = super::preserve_recent_live_on_timeout(Some(&prev), timed_out, now, 600);
        assert_eq!(
            merged.providers[0].last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::DisconnectIncomplete)
        );
        assert_eq!(
            merged.providers[0].source_health,
            SourceHealth::SnapshotCache
        );
        Ok(())
    }

    fn test_probe_opts(
        cache_root: &std::path::Path,
        ttl_secs: u64,
        force_live: bool,
    ) -> super::ProbeCacheOpts<'_> {
        super::ProbeCacheOpts {
            ttl_secs,
            persist_cache_root: Some(cache_root),
            allow_macos_keychain: false,
            force_live,
            budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
            secret_store: &crate::secret_store::NullSecretStore,
        }
    }

    #[test]
    fn forced_system_refresh_bypasses_copilot_five_minute_cache_for_account_switches()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::fs_adapter::RealFileSystem;
        use pace_core::{CommandError, CommandOutput, CommandRunner, VirtualClock};

        struct GhPayloadRunner {
            stdout: String,
        }

        impl CommandRunner for GhPayloadRunner {
            fn run(
                &self,
                program: &str,
                args: &[&str],
                _timeout_ms: u64,
            ) -> Result<CommandOutput, CommandError> {
                if program == "gh" && args == ["api", "copilot_internal/user"] {
                    return Ok(CommandOutput {
                        exit_code: 0,
                        stdout: self.stdout.clone(),
                        stderr: String::new(),
                    });
                }
                Err(CommandError::NotFound(program.to_owned()))
            }
        }

        let tmp = tempfile::TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let now = 1_798_027_200_u64;

        let runner_a = GhPayloadRunner {
            stdout: r#"{"copilot_plan":"individual","access_type_sku":"free_educational_quota","quota_reset_date_utc":"2027-01-01T00:00:00.000Z","quota_snapshots":{"premium_interactions":{"unlimited":false,"has_quota":true,"percent_remaining":90.0,"entitlement":200,"remaining":180}}}"#.to_owned(),
        };
        let runner_b = GhPayloadRunner {
            stdout: r#"{"copilot_plan":"enterprise","quota_reset_date_utc":"2027-01-01T00:00:00.000Z","quota_snapshots":{"premium_interactions":{"unlimited":false,"has_quota":true,"percent_remaining":40.0,"entitlement":500,"remaining":200}}}"#.to_owned(),
        };

        let snap_a = super::probe_system_cached_with(
            &fs,
            &runner_a,
            &VirtualClock::new(now),
            test_probe_opts(&cache_root, 30, false),
        );
        let cp_a = snap_a
            .providers
            .iter()
            .find(|p| p.id == ProviderId::GitHubCopilot)
            .ok_or("missing GitHubCopilot")?;
        let ProviderState::Active { plan_label, .. } = &cp_a.state else {
            return Err("expected Active Copilot Student".into());
        };
        assert_eq!(plan_label.as_str(), "Copilot Student");

        let routine = super::probe_system_cached_with(
            &fs,
            &runner_b,
            &VirtualClock::new(now + 60),
            test_probe_opts(&cache_root, 0, false),
        );
        let cp_routine = routine
            .providers
            .iter()
            .find(|p| p.id == ProviderId::GitHubCopilot)
            .ok_or("missing GitHubCopilot")?;
        let ProviderState::Active { plan_label, .. } = &cp_routine.state else {
            return Err("expected cached Copilot Student".into());
        };
        assert_eq!(plan_label.as_str(), "Copilot Student");

        let forced = super::probe_system_cached_with(
            &fs,
            &runner_b,
            &VirtualClock::new(now + 65),
            test_probe_opts(&cache_root, 0, true),
        );
        let cp_forced = forced
            .providers
            .iter()
            .find(|p| p.id == ProviderId::GitHubCopilot)
            .ok_or("missing GitHubCopilot")?;
        let ProviderState::Active {
            plan_label,
            windows,
            ..
        } = &cp_forced.state
        else {
            return Err("expected fresh Copilot Enterprise".into());
        };
        assert_eq!(plan_label.as_str(), "Copilot Enterprise");
        assert_eq!(windows[0].used.percent_rounded(), 60);
        Ok(())
    }

    #[test]
    fn advance_provider_to_now_preserves_live_and_drops_expired_reset_tokens()
    -> Result<(), Box<dyn std::error::Error>> {
        let base_ts = 1_765_000_000_u64;
        let provider = ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: pace_core::NonEmptyLabel::new("Claude Pro")?,
            short_code: pace_core::NonEmptyLabel::new("Claude")?,
            account_label: None,
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: Some("/home/demo/.claude".to_owned()),
            state: ProviderState::Active {
                plan_label: pace_core::NonEmptyLabel::new("Claude Pro")?,
                windows: vec![
                    make_quota_window(
                        pace_core::WindowKind::Rolling5h,
                        None,
                        Ratio::new(0.2)?,
                        Some(Ratio::new(0.5)?),
                        pace_core::WindowDuration::ROLLING_5H,
                        Some(base_ts),
                        None,
                        None,
                    )
                    .with_resets_at(Some(base_ts + 9_000)),
                ],
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: Some(pace_core::ResetTokensSummary {
                available_count: 1,
                usable_now: true,
                requires_limit: false,
                earliest_expires_at_unix_secs: Some(base_ts + 1_200),
                scope_label: Some(pace_core::NonEmptyLabel::new("5h & 7d")?),
                redeem_hint: None,
            }),
            quota_model: None,
            credit_balances: Vec::new(),
        };

        let still_live = super::advance_provider_to_now(
            provider.clone(),
            base_ts,
            base_ts + 60,
            super::AdvanceLivePolicy::PreserveLive,
            "expired",
        );
        assert_eq!(
            still_live
                .reset_tokens
                .as_ref()
                .map(|rt| rt.available_count),
            Some(1)
        );

        let expired_after = super::advance_provider_to_now(
            provider.clone(),
            base_ts,
            base_ts + 1_200,
            super::AdvanceLivePolicy::PreserveLive,
            "expired",
        );
        assert!(expired_after.reset_tokens.is_none());

        // Even when now_secs <= base_ts, already-expired reset_tokens must be dropped.
        let mut already_expired = provider;
        if let Some(rt) = already_expired.reset_tokens.as_mut() {
            rt.earliest_expires_at_unix_secs = Some(base_ts - 10);
        }
        let dropped_same_ts = super::advance_provider_to_now(
            already_expired,
            base_ts,
            base_ts,
            super::AdvanceLivePolicy::PreserveLive,
            "expired",
        );
        assert!(dropped_same_ts.reset_tokens.is_none());
        Ok(())
    }

    fn sample_multi_account_usage_json(now: u64) -> String {
        let r1 = now + 10_000;
        let r2 = now + 12_000;
        let exp_live = now + 3_600;
        let exp_past = now - 10;
        let r_grok = now + 100_000;
        format!(
            r#"{{
              "providers": {{
                "claude-pro": {{
                  "plan_label": "Claude Pro",
                  "account_label": "Personal",
                  "observed_at_unix": {now},
                  "windows": [{{ "kind": "rolling_5h", "used_ratio": 0.25, "resets_at_unix": {r1} }}],
                  "accounts": [
                    {{ "account_label": "   ", "windows": [{{ "kind": "rolling_5h", "used_ratio": 0.5, "resets_at_unix": {r1} }}] }},
                    {{ "account_label": "Personal", "windows": [{{ "kind": "rolling_5h", "used_ratio": 0.99, "resets_at_unix": {r1} }}] }},
                    {{
                      "account_label": "Work",
                      "plan_label": "Claude Max",
                      "active": true,
                      "observed_at_unix": {now},
                      "windows": [{{ "kind": "rolling_5h", "used_ratio": 0.85, "resets_at_unix": {r2} }}],
                      "reset_tokens": {{ "available_count": 2, "usable_now": true, "earliest_expires_at_unix": {exp_live} }}
                    }},
                    {{ "account_label": "Work", "windows": [{{ "kind": "rolling_5h", "used_ratio": 0.10, "resets_at_unix": {r2} }}] }},
                    {{
                      "account_label": "ExpiredToken",
                      "observed_at_unix": {now},
                      "windows": [{{ "kind": "rolling_5h", "used_ratio": 0.40, "resets_at_unix": {r2} }}],
                      "reset_tokens": {{ "available_count": 1, "usable_now": true, "earliest_expires_at_unix": {exp_past} }}
                    }}
                  ]
                }},
                "grok-ultra": {{
                  "plan_label": "Grok Ultra",
                  "observed_at_unix": {now},
                  "windows": [{{ "kind": "weekly_7d", "used_ratio": 0.15, "resets_at_unix": {r_grok} }}]
                }}
              }}
            }}"#
        )
    }

    #[test]
    fn usage_cache_accounts_append_read_only_siblings_and_tag_primary_active()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let home = tmp.path().join("home");
        let cache_dir = home.join(".cache");
        std::fs::create_dir_all(cache_dir.join("pace"))?;
        let now = 1_765_000_000_u64;
        std::fs::write(
            cache_dir.join("pace/usage.json"),
            sample_multi_account_usage_json(now),
        )?;

        let fs = super::RealFileSystem::with_home(home.to_string_lossy().into_owned());
        let snap = super::probe_all(
            &fs,
            &super::NullCommandRunner,
            &pace_core::VirtualClock::new(now),
        );

        let claudes: Vec<&ProviderSnapshot> = snap
            .providers
            .iter()
            .filter(|p| p.id == ProviderId::ClaudePro)
            .collect();
        assert_eq!(claudes.len(), 3);
        assert_eq!(
            claudes[0]
                .account_label
                .as_ref()
                .map(pace_core::NonEmptyLabel::as_str),
            Some("Personal")
        );
        assert_eq!(claudes[0].account_active, Some(true));
        assert_eq!(
            claudes[1]
                .account_label
                .as_ref()
                .map(pace_core::NonEmptyLabel::as_str),
            Some("Work")
        );
        assert_eq!(claudes[1].account_active, Some(false));
        assert_eq!(claudes[1].source_health, SourceHealth::SnapshotCache);
        assert_eq!(
            claudes[1]
                .reset_tokens
                .as_ref()
                .map(|rt| rt.available_count),
            Some(2)
        );
        let ProviderState::Active { plan_label, .. } = &claudes[1].state else {
            return Err("expected Active Work account".into());
        };
        assert_eq!(plan_label.as_str(), "Claude Max");
        assert_eq!(
            claudes[2]
                .account_label
                .as_ref()
                .map(pace_core::NonEmptyLabel::as_str),
            Some("ExpiredToken")
        );
        assert_eq!(claudes[2].account_active, Some(false));
        assert!(claudes[2].reset_tokens.is_none());

        let grok = snap
            .providers
            .iter()
            .find(|p| p.id == ProviderId::GrokUltra)
            .ok_or("missing GrokUltra")?;
        assert_eq!(grok.account_active, None);

        let advanced = super::advance_provider_to_now(
            claudes[1].clone(),
            now,
            now + 60,
            super::AdvanceLivePolicy::PreserveLive,
            "expired",
        );
        assert_eq!(advanced.account_active, Some(false));
        assert_eq!(
            advanced
                .account_label
                .as_ref()
                .map(pace_core::NonEmptyLabel::as_str),
            Some("Work")
        );
        Ok(())
    }

    fn make_claude_account_snap(
        account: &str,
        plan: &str,
        active: bool,
        health: SourceHealth,
        used: f64,
        obs: u64,
    ) -> Result<ProviderSnapshot, Box<dyn std::error::Error>> {
        Ok(ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: pace_core::NonEmptyLabel::new("Claude Pro")?,
            short_code: pace_core::NonEmptyLabel::new("Claude")?,
            account_label: Some(pace_core::NonEmptyLabel::new(account)?),
            account_active: Some(active),
            source_health: health,
            detected_path: Some("/h/.claude".to_owned()),
            state: ProviderState::Active {
                plan_label: pace_core::NonEmptyLabel::new(plan)?,
                windows: vec![make_quota_window(
                    WindowKind::Rolling5h,
                    None,
                    Ratio::new(used)?,
                    Some(Ratio::new(0.40)?),
                    WindowDuration::ROLLING_5H,
                    Some(obs),
                    None,
                    None,
                )],
                sparkline: vec![50],
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        })
    }

    fn make_claude_timeout_snap(
        account: &str,
    ) -> Result<ProviderSnapshot, Box<dyn std::error::Error>> {
        Ok(ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: pace_core::NonEmptyLabel::new("Claude Pro")?,
            short_code: pace_core::NonEmptyLabel::new("Claude")?,
            account_label: Some(pace_core::NonEmptyLabel::new(account)?),
            account_active: Some(false),
            source_health: SourceHealth::ParseError,
            detected_path: Some("/h/.claude".to_owned()),
            state: ProviderState::Degraded {
                reason: pace_core::NonEmptyLabel::new("CLI timed out")?,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        })
    }

    #[test]
    fn preserve_recent_live_on_timeout_matches_sibling_accounts_by_id_and_label()
    -> Result<(), Box<dyn std::error::Error>> {
        let t0 = 1_765_000_000_u64;
        let t1 = t0 + 120;
        let prev = build_dashboard(
            t0,
            vec![
                make_claude_account_snap(
                    "Personal",
                    "Claude Pro",
                    true,
                    SourceHealth::LiveLocal,
                    0.25,
                    t0,
                )?,
                make_claude_account_snap(
                    "Work",
                    "Claude Max",
                    false,
                    SourceHealth::SnapshotCache,
                    0.88,
                    t0,
                )?,
            ],
        );
        let fresh = build_dashboard(
            t1,
            vec![
                make_claude_timeout_snap("Work")?,
                make_claude_timeout_snap("Staging")?,
            ],
        );
        let merged = preserve_recent_live_on_timeout(Some(&prev), fresh, t1, 600);

        let work_after = merged
            .providers
            .iter()
            .find(|p| {
                p.account_label
                    .as_ref()
                    .map(pace_core::NonEmptyLabel::as_str)
                    == Some("Work")
            })
            .ok_or("missing Work")?;
        assert_eq!(work_after.account_active, Some(false));
        let ProviderState::Active {
            plan_label,
            windows,
            ..
        } = &work_after.state
        else {
            return Err("expected Work to preserve its own prior quota".into());
        };
        assert_eq!(plan_label.as_str(), "Claude Max");
        assert_eq!(windows[0].used.percent_rounded(), 88);

        let staging_after = merged
            .providers
            .iter()
            .find(|p| {
                p.account_label
                    .as_ref()
                    .map(pace_core::NonEmptyLabel::as_str)
                    == Some("Staging")
            })
            .ok_or("missing Staging")?;
        assert!(matches!(
            staging_after.state,
            ProviderState::Degraded { .. }
        ));
        Ok(())
    }

    fn probe_usage_json_at(
        usage_json: &str,
        now: u64,
    ) -> Result<pace_core::DashboardSnapshot, Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let home = tmp.path().join("home");
        let cache = home.join(".cache/pace");
        std::fs::create_dir_all(&cache)?;
        std::fs::write(cache.join("usage.json"), usage_json)?;
        let fs = super::RealFileSystem::with_home(home.to_string_lossy().into_owned());
        Ok(super::probe_all(
            &fs,
            &super::NullCommandRunner,
            &pace_core::VirtualClock::new(now),
        ))
    }

    #[test]
    fn accounts_only_usage_cache_drops_unconfigured_placeholder_and_promotes_accounts()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let reset = now + 10_000;

        let snap_single = probe_usage_json_at(
            &format!(
                r#"{{
                  "providers": {{
                    "claude-pro": {{
                      "plan_label": "Claude Pro",
                      "observed_at_unix": {now},
                      "accounts": [{{
                        "account_label": "Solo",
                        "active": true,
                        "windows": [{{ "kind": "rolling_5h", "used_ratio": 0.35, "resets_at_unix": {reset} }}]
                      }}]
                    }}
                  }}
                }}"#
            ),
            now,
        )?;
        let claudes_single: Vec<&ProviderSnapshot> = snap_single
            .providers
            .iter()
            .filter(|p| p.id == ProviderId::ClaudePro)
            .collect();
        assert_eq!(claudes_single.len(), 1);
        assert!(matches!(
            claudes_single[0].state,
            ProviderState::Active { .. }
        ));
        assert_eq!(
            claudes_single[0]
                .account_label
                .as_ref()
                .map(pace_core::NonEmptyLabel::as_str),
            Some("Solo")
        );
        assert_eq!(claudes_single[0].account_active, None);
        assert_eq!(
            usize::from(snap_single.total_providers),
            ProviderId::ALL.len()
        );

        let snap_pair = probe_usage_json_at(
            &format!(
                r#"{{
                  "providers": {{
                    "claude-pro": {{
                      "plan_label": "Claude Pro",
                      "observed_at_unix": {now},
                      "accounts": [
                        {{ "account_label": "Personal", "windows": [{{ "kind": "rolling_5h", "used_ratio": 0.20, "resets_at_unix": {reset} }}] }},
                        {{ "account_label": "Work", "plan_label": "Claude Max", "active": true, "windows": [{{ "kind": "rolling_5h", "used_ratio": 0.80, "resets_at_unix": {reset} }}] }}
                      ]
                    }}
                  }}
                }}"#
            ),
            now,
        )?;
        let claudes_pair: Vec<&ProviderSnapshot> = snap_pair
            .providers
            .iter()
            .filter(|p| p.id == ProviderId::ClaudePro)
            .collect();
        assert_eq!(claudes_pair.len(), 2);
        assert!(
            claudes_pair
                .iter()
                .all(|p| matches!(p.state, ProviderState::Active { .. }))
        );
        assert_eq!(
            claudes_pair[0]
                .account_label
                .as_ref()
                .map(pace_core::NonEmptyLabel::as_str),
            Some("Personal")
        );
        assert_eq!(claudes_pair[0].account_active, Some(false));
        assert_eq!(
            claudes_pair[1]
                .account_label
                .as_ref()
                .map(pace_core::NonEmptyLabel::as_str),
            Some("Work")
        );
        assert_eq!(claudes_pair[1].account_active, Some(true));
        assert_eq!(
            usize::from(snap_pair.total_providers),
            ProviderId::ALL.len() + 1
        );
        Ok(())
    }

    #[test]
    fn preserve_recent_live_on_timeout_reports_claude_restored_with_active_sibling()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_600_000_u64;
        let personal = ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: NonEmptyLabel::new("Claude Pro")?,
            short_code: NonEmptyLabel::new("Claude")?,
            account_label: Some(NonEmptyLabel::new("Personal")?),
            account_active: Some(true),
            source_health: SourceHealth::LiveLocal,
            detected_path: Some("/h/.claude".to_owned()),
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("Claude Max")?,
                windows: vec![pace_core::pacing::make_quota_window(
                    WindowKind::Rolling5h,
                    None,
                    Ratio::new(0.45)?,
                    Some(Ratio::new(0.50)?),
                    WindowDuration::ROLLING_5H,
                    Some(now - 30),
                    None,
                    None,
                )],
                sparkline: vec![45],
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };
        let work_active = ProviderSnapshot {
            account_label: Some(NonEmptyLabel::new("Work")?),
            account_active: Some(false),
            source_health: SourceHealth::SnapshotCache,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("Claude Team")?,
                windows: vec![pace_core::pacing::make_quota_window(
                    WindowKind::Weekly7d,
                    None,
                    Ratio::new(0.20)?,
                    Some(Ratio::new(0.50)?),
                    WindowDuration::WEEKLY_7D,
                    Some(now - 30),
                    None,
                    None,
                )],
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            ..personal.clone()
        };
        let prev = build_dashboard(now - 30, vec![personal.clone(), work_active.clone()]);
        let timed_out_personal = ProviderSnapshot {
            source_health: SourceHealth::ParseError,
            state: ProviderState::Degraded {
                reason: NonEmptyLabel::new("statusline read timed out")?,
            },
            ..personal
        };
        let fresh = build_dashboard(now, vec![timed_out_personal, work_active]);
        let (merged, claude_restored) = super::preserve_recent_live_on_timeout_inner(
            Some(&prev),
            fresh,
            now,
            super::RECENT_LIVE_GRACE_SECS,
            false,
            None,
        );
        assert!(
            claude_restored,
            "expected claude_restored even while sibling stayed active"
        );
        let restored_personal = merged
            .providers
            .iter()
            .find(|p| {
                p.id == ProviderId::ClaudePro
                    && p.account_label.as_ref().map(NonEmptyLabel::as_str) == Some("Personal")
            })
            .ok_or("missing Personal")?;
        assert!(matches!(
            restored_personal.state,
            ProviderState::Active { .. }
        ));
        assert_eq!(restored_personal.source_health, SourceHealth::SnapshotCache);
        Ok(())
    }

    fn mk_stale_active_provider(
        id: ProviderId,
        health: SourceHealth,
        plan: &str,
        win: pace_core::QuotaWindow,
        attempt: Option<pace_core::RefreshAttempt>,
    ) -> ProviderSnapshot {
        ProviderSnapshot {
            id,
            display_name: label(id.display_name()),
            short_code: label(id.short_code()),
            account_label: None,
            account_active: None,
            source_health: health,
            detected_path: Some(format!("/h/.{}", id.cli_slug())),
            state: ProviderState::Active {
                plan_label: label(plan),
                windows: vec![win],
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: attempt,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        }
    }

    fn build_stale_demotion_fixture(
        captured: u64,
    ) -> Result<pace_core::DashboardSnapshot, Box<dyn std::error::Error>> {
        use pace_core::{RefreshAttempt, RefreshAttemptKind};

        let mk_win = |kind,
                      used,
                      elapsed: Option<f64>,
                      dur,
                      obs,
                      reset|
         -> Result<pace_core::QuotaWindow, Box<dyn std::error::Error>> {
            let e = elapsed.map(Ratio::new).transpose()?;
            Ok(
                make_quota_window(kind, None, Ratio::new(used)?, e, dur, Some(obs), None, None)
                    .with_resets_at(reset),
            )
        };

        Ok(build_dashboard(
            captured,
            vec![
                mk_stale_active_provider(
                    ProviderId::ClaudePro,
                    SourceHealth::LiveLocal,
                    "Claude Pro",
                    mk_win(
                        WindowKind::Rolling5h,
                        0.40,
                        Some(0.20),
                        WindowDuration::ROLLING_5H,
                        captured,
                        Some(captured + 14_400),
                    )?,
                    Some(RefreshAttempt {
                        kind: RefreshAttemptKind::Ok,
                        attempted_at_unix_secs: captured,
                        detail: None,
                        retry_after_unix_secs: None,
                    }),
                ),
                mk_stale_active_provider(
                    ProviderId::GrokUltra,
                    SourceHealth::LiveLocal,
                    "Grok Ultra",
                    mk_win(
                        WindowKind::Rolling5h,
                        0.95,
                        Some(0.99),
                        WindowDuration::ROLLING_5H,
                        captured,
                        Some(captured + 60),
                    )?,
                    None,
                ),
                mk_stale_active_provider(
                    ProviderId::GoogleUltra,
                    SourceHealth::WebSession,
                    "Google AI Ultra",
                    mk_win(
                        WindowKind::Weekly7d,
                        0.25,
                        Some(0.40),
                        WindowDuration::WEEKLY_7D,
                        captured - 23 * 3_600,
                        Some(captured + 4 * 86_400),
                    )?,
                    None,
                ),
                mk_stale_active_provider(
                    ProviderId::ChatGptPlus,
                    SourceHealth::BrowserExtension,
                    "ChatGPT Plus",
                    mk_win(
                        WindowKind::Monthly,
                        0.30,
                        None,
                        WindowDuration::MONTHLY_30D,
                        captured,
                        None,
                    )?,
                    Some(RefreshAttempt {
                        kind: RefreshAttemptKind::DisconnectIncomplete,
                        attempted_at_unix_secs: captured - 10,
                        detail: Some(label("cleanup incomplete")),
                        retry_after_unix_secs: None,
                    }),
                ),
                super::make_unconfigured(
                    ProviderId::OpenCodeGo,
                    SourceHealth::Missing,
                    None,
                    "Not installed",
                ),
            ],
        ))
    }

    #[test]
    fn advance_cached_snapshot_demotes_aged_live_sources_handles_expiry_and_preserves_failures()
    -> Result<(), Box<dyn std::error::Error>> {
        use pace_core::RefreshAttemptKind;

        let captured = 1_765_000_000_u64;
        // Under STALE_OBSERVATION_SECS (600s), healthy live sources stay unflagged while clocks advance.
        let recent =
            super::advance_cached_snapshot(build_stale_demotion_fixture(captured)?, captured + 45);
        let claude_recent = recent
            .providers
            .iter()
            .find(|p| p.id == ProviderId::ClaudePro)
            .ok_or("missing recent claude")?;
        assert_eq!(claude_recent.source_health, SourceHealth::LiveLocal);
        assert_eq!(
            claude_recent.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::Ok)
        );

        let now = captured + 2 * 3_600;
        let stale = super::advance_cached_snapshot(build_stale_demotion_fixture(captured)?, now);
        assert_eq!(stale.captured_at_unix_secs, captured);
        assert_eq!(stale.evaluated_at_unix_secs, Some(now));
        assert_eq!(stale.active_count, 2);
        assert_eq!(stale.degraded_count, 1);

        let find = |id| {
            stale
                .providers
                .iter()
                .find(|p| p.id == id)
                .ok_or_else(|| format!("missing {id:?}"))
        };

        let claude = find(ProviderId::ClaudePro)?;
        assert_eq!(claude.source_health, SourceHealth::SnapshotCache);
        assert_eq!(
            claude.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::Stale)
        );
        let ProviderState::Active {
            windows: c_wins, ..
        } = &claude.state
        else {
            return Err("expected claude active".into());
        };
        assert_eq!(c_wins[0].resets_in_secs, Some(7_200));

        let grok = find(ProviderId::GrokUltra)?;
        assert_eq!(grok.source_health, SourceHealth::DetectedNoApi);
        assert!(matches!(grok.state, ProviderState::Unconfigured { .. }));
        assert_eq!(
            grok.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::Stale)
        );

        let google = find(ProviderId::GoogleUltra)?;
        assert!(matches!(google.state, ProviderState::Degraded { .. }));
        assert_eq!(
            google.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::Stale)
        );

        let codex = find(ProviderId::ChatGptPlus)?;
        assert_eq!(codex.source_health, SourceHealth::SnapshotCache);
        assert_eq!(
            codex.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::DisconnectIncomplete)
        );
        let ProviderState::Active {
            windows: x_wins, ..
        } = &codex.state
        else {
            return Err("expected codex active".into());
        };
        assert_eq!(x_wins[0].pace, pace_core::PaceStatus::Unknown);
        assert_eq!(x_wins[0].elapsed, None);

        assert!(find(ProviderId::OpenCodeGo)?.last_attempt.is_none());
        Ok(())
    }

    #[test]
    fn ambient_stale_cache_invalidates_on_claude_oauth_change_or_signout()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::fs_adapter::RealFileSystem;
        use pace_core::VirtualClock;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let tmp = tempfile::TempDir::new()?;
        let claude_dir = tmp.path().join(".claude");
        let cache_root = tmp.path().join(".cache");
        std::fs::create_dir_all(&claude_dir)?;
        std::fs::create_dir_all(&cache_root)?;
        let cred_file = crate::claude_pro::test_credentials_path(&claude_dir);
        std::fs::write(
            &cred_file,
            r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-ambient-a","expiresAt":1900000000000,"subscriptionType":"pro"}}"#,
        )?;
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let now = 1_797_600_000_u64;

        let cmd_a = OauthUsageRunner {
            pct: 22.0,
            curl_calls: AtomicUsize::new(0),
        };
        let cold = super::probe_ambient_with(
            &fs,
            &cmd_a,
            &VirtualClock::new(now),
            Some(&cache_root),
            true,
            || true,
        );
        assert_eq!(cold.outcome, super::AmbientCacheOutcome::ColdMiss);
        assert_eq!(cmd_a.curl_calls.load(Ordering::Acquire), 1);

        let stale = super::probe_ambient_with(
            &fs,
            &cmd_a,
            &VirtualClock::new(now + 120),
            Some(&cache_root),
            true,
            || true,
        );
        assert_eq!(stale.outcome, super::AmbientCacheOutcome::StaleHit);
        assert!(stale.background_refresh_triggered);
        assert_eq!(cmd_a.curl_calls.load(Ordering::Acquire), 1);
        let claude_stale = stale
            .snapshot
            .providers
            .iter()
            .find(|p| p.id == ProviderId::ClaudePro)
            .ok_or("missing claude")?;
        assert_eq!(claude_stale.source_health, SourceHealth::LiveLocal);
        assert!(claude_stale.last_attempt.is_none());

        // Switching OAuth credentials invalidates the stale cache immediately.
        std::fs::write(
            &cred_file,
            r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-ambient-b","expiresAt":1900000000000,"subscriptionType":"max"}}"#,
        )?;
        let cmd_b = OauthUsageRunner {
            pct: 77.0,
            curl_calls: AtomicUsize::new(0),
        };
        let switched = super::probe_ambient_with(
            &fs,
            &cmd_b,
            &VirtualClock::new(now + 125),
            Some(&cache_root),
            true,
            || true,
        );
        assert_eq!(switched.outcome, super::AmbientCacheOutcome::ColdMiss);
        assert_eq!(cmd_b.curl_calls.load(Ordering::Acquire), 1);
        let claude_b = switched
            .snapshot
            .providers
            .iter()
            .find(|p| p.id == ProviderId::ClaudePro)
            .ok_or("missing claude_b")?;
        let ProviderState::Active { windows, .. } = &claude_b.state else {
            return Err("expected active account B".into());
        };
        assert_eq!(windows[0].used.percent_rounded(), 77);

        // Signing out also invalidates the stale cache immediately.
        std::fs::remove_file(&cred_file)?;
        let signed_out = super::probe_ambient_with(
            &fs,
            &super::NullCommandRunner,
            &VirtualClock::new(now + 200),
            Some(&cache_root),
            true,
            || true,
        );
        assert_eq!(signed_out.outcome, super::AmbientCacheOutcome::ColdMiss);
        let claude_out = signed_out
            .snapshot
            .providers
            .iter()
            .find(|p| p.id == ProviderId::ClaudePro)
            .ok_or("missing claude_out")?;
        assert!(!matches!(claude_out.state, ProviderState::Active { .. }));
        Ok(())
    }

    #[test]
    fn probe_system_cached_persists_and_attaches_allowance_history_across_live_and_cached_reads()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{ProbeCacheOpts, probe_system_cached_with};
        use crate::fs_adapter::{NullCommandRunner, RealFileSystem};
        use pace_core::{ALLOWANCE_HISTORY_OFFLINE_GAP_SECS, VirtualClock};

        let tmp = tempfile::TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let pace_cache = cache_root.join("pace");
        std::fs::create_dir_all(&pace_cache)?;
        let usage_path = pace_cache.join("usage.json");

        let write_usage = |obs: u64, used: f64, resets_in: u64| -> Result<(), std::io::Error> {
            let resets_at = obs + resets_in;
            let body = format!(
                r#"{{
                  "providers": {{
                    "claude_pro": {{
                      "plan_label": "Claude Pro",
                      "account_label": "Personal",
                      "observed_at_unix": {obs},
                      "windows": [{{
                        "kind": "rolling_5h",
                        "used_ratio": {used},
                        "resets_at_unix": {resets_at}
                      }}]
                    }}
                  }}
                }}"#
            );
            std::fs::write(&usage_path, body)
        };

        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = NullCommandRunner;
        let opts_live = ProbeCacheOpts {
            ttl_secs: 0,
            persist_cache_root: Some(&cache_root),
            allow_macos_keychain: false,
            force_live: true,
            budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
            secret_store: &crate::secret_store::NullSecretStore,
        };

        let t0 = 1_765_000_000_u64;
        write_usage(t0, 0.42, 10_000)?;
        let s1 = probe_system_cached_with(&fs, &cmd, &VirtualClock::new(t0), opts_live.clone());
        assert!(pace_cache.join("allowance-history.json").is_file());

        // Second observation after a reset (resets_at advances, usage drops).
        let t1 = t0 + 600;
        write_usage(t1, 0.08, 17_400)?;
        let _s2 = probe_system_cached_with(&fs, &cmd, &VirtualClock::new(t1), opts_live.clone());

        // Third observation after an offline gap (> 30m).
        let t2 = t1 + ALLOWANCE_HISTORY_OFFLINE_GAP_SECS + 180;
        write_usage(t2, 0.31, 15_400)?;
        let s3 = probe_system_cached_with(&fs, &cmd, &VirtualClock::new(t2), opts_live);

        // Cached read 10 seconds later returns attached history without fabricating a 4th point.
        let opts_cached = ProbeCacheOpts {
            ttl_secs: 30,
            persist_cache_root: Some(&cache_root),
            allow_macos_keychain: false,
            force_live: false,
            budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
            secret_store: &crate::secret_store::NullSecretStore,
        };
        let cached = probe_system_cached_with(&fs, &cmd, &VirtualClock::new(t2 + 10), opts_cached);

        for snap in [&s3, &cached] {
            let claude = snap
                .providers
                .iter()
                .find(|p| p.id == ProviderId::ClaudePro)
                .ok_or("missing claude")?;
            let ProviderState::Active {
                allowance_history, ..
            } = &claude.state
            else {
                return Err("expected active claude".into());
            };
            assert_eq!(allowance_history.len(), 3);
            assert_eq!(allowance_history[0].used_percent, 42);
            assert!(!allowance_history[0].reset_boundary && !allowance_history[0].offline_gap);
            assert_eq!(allowance_history[1].used_percent, 8);
            assert!(allowance_history[1].reset_boundary && !allowance_history[1].offline_gap);
            assert_eq!(allowance_history[2].used_percent, 31);
            assert!(!allowance_history[2].reset_boundary && allowance_history[2].offline_gap);
        }

        let _ = s1;
        Ok(())
    }

    fn claude_history_test_window(
        kind: pace_core::WindowKind,
        dur: pace_core::WindowDuration,
        used: f64,
        obs: u64,
        reset: u64,
    ) -> pace_core::QuotaWindow {
        use pace_core::{Ratio, make_quota_window};
        let rem = reset.saturating_sub(obs).min(dur.as_secs());
        make_quota_window(
            kind,
            None,
            Ratio::clamped(used).unwrap_or(Ratio::ZERO),
            Ratio::from_parts(dur.as_secs().saturating_sub(rem), dur.as_secs()).ok(),
            dur,
            Some(obs),
            None,
            None,
        )
        .with_resets_at(Some(reset))
    }

    fn test_claude_history_snap(
        t0: u64,
        source_health: SourceHealth,
        windows: Vec<pace_core::QuotaWindow>,
    ) -> pace_core::DashboardSnapshot {
        let lbl = |s: &str| NonEmptyLabel::new(s).unwrap_or_else(|_| NonEmptyLabel::fallback());
        build_dashboard(
            t0,
            vec![ProviderSnapshot {
                id: ProviderId::ClaudePro,
                display_name: lbl("Claude"),
                short_code: lbl("Claude"),
                account_label: None,
                account_active: None,
                source_health,
                detected_path: None,
                state: ProviderState::Active {
                    plan_label: lbl("Claude"),
                    windows,
                    sparkline: Vec::new(),
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            }],
        )
    }

    #[test]
    fn demoted_web_cache_and_expired_5h_window_preserve_history_isolation()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::advance_cached_snapshot_with_history;
        use pace_core::{WindowDuration, WindowKind};

        let tmp = tempfile::TempDir::new()?;
        let t0 = 1_765_000_000_u64;
        let mk_claude =
            |source_health, windows| test_claude_history_snap(t0, source_health, windows);

        let mut local_snap = mk_claude(
            SourceHealth::LiveLocal,
            vec![claude_history_test_window(
                WindowKind::Rolling5h,
                WindowDuration::ROLLING_5H,
                0.12,
                t0,
                t0 + 18_000,
            )],
        );
        crate::history::record_and_attach_allowance_history(tmp.path(), &mut local_snap);

        let mut web_snap = mk_claude(
            SourceHealth::WebSession,
            vec![
                claude_history_test_window(
                    WindowKind::Rolling5h,
                    WindowDuration::ROLLING_5H,
                    0.74,
                    t0,
                    t0 + 650,
                ),
                claude_history_test_window(
                    WindowKind::Weekly7d,
                    WindowDuration::WEEKLY_7D,
                    0.33,
                    t0,
                    t0 + 604_800,
                ),
            ],
        );
        crate::history::record_and_attach_allowance_history(tmp.path(), &mut web_snap);

        let empty_cfg = super::ConfiguredAccountSet::new();
        let aged = advance_cached_snapshot_with_history(
            web_snap.clone(),
            t0 + 600,
            Some(tmp.path()),
            &empty_cfg,
        );
        assert_eq!(aged.providers[0].source_health, SourceHealth::SnapshotCache);
        let ProviderState::Active {
            allowance_history: aged_hist,
            ..
        } = &aged.providers[0].state
        else {
            return Err("expected active aged web snapshot".into());
        };
        assert_eq!(aged_hist.len(), 1);
        assert_eq!(aged_hist[0].used_percent, 74);

        let expired_5h =
            advance_cached_snapshot_with_history(web_snap, t0 + 700, Some(tmp.path()), &empty_cfg);
        assert_eq!(
            expired_5h.providers[0].source_health,
            SourceHealth::SnapshotCache
        );
        let ProviderState::Active {
            windows,
            allowance_history: surviving_hist,
            ..
        } = &expired_5h.providers[0].state
        else {
            return Err("expected active surviving 7d window".into());
        };
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].kind, WindowKind::Weekly7d);
        assert_eq!(surviving_hist.len(), 1);
        assert_eq!(surviving_hist[0].window_kind, Some(WindowKind::Weekly7d));
        assert_eq!(surviving_hist[0].used_percent, 33);
        Ok(())
    }

    #[test]
    fn default_registry_covers_core_and_tier_a_adapters_and_sets_quota_models()
    -> Result<(), Box<dyn std::error::Error>> {
        let registry = super::ProviderRegistry::default_builtin();
        assert_eq!(registry.len(), 11);
        let ids: Vec<ProviderId> = registry
            .adapters()
            .iter()
            .map(|a| a.descriptor().id)
            .collect();
        let mut expected = ProviderId::ALL.to_vec();
        expected.extend([
            ProviderId::Kimi,
            ProviderId::Cursor,
            ProviderId::Aider,
            ProviderId::OpenRouter,
            ProviderId::DeepSeek,
        ]);
        assert_eq!(ids, expected);

        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let cmd = crate::fs_adapter::NullCommandRunner;
        let clock = pace_core::VirtualClock::new(1_765_000_000);
        let mut cfg = pace_core::BudgetConfig::default();
        cfg.upsert(pace_core::BudgetRule::new(
            ProviderId::GrokUltra,
            None,
            pace_core::BudgetPeriod::Monthly,
            pace_core::UsdAmount::new(25.0)?,
        )?)?;
        crate::budgets::save_budgets_to_dir(&tmp.path().join(".config"), &cfg)?;

        let snap = super::probe_all(&fs, &cmd, &clock);
        assert_eq!(snap.total_providers, 6);
        let grok = snap
            .providers
            .iter()
            .find(|p| p.id == ProviderId::GrokUltra)
            .ok_or("missing grok")?;
        assert_eq!(grok.quota_model, Some(pace_core::QuotaModel::CreditBalance));

        // Detected Tier A directories surface as DetectedNoApi with LocalSessionOnly hints.
        std::fs::create_dir_all(tmp.path().join(".kimi"))?;
        std::fs::create_dir_all(tmp.path().join(".aider"))?;
        std::fs::create_dir_all(tmp.path().join(".cursor"))?;
        let detected_snap = super::probe_all(&fs, &cmd, &clock);
        assert_eq!(detected_snap.total_providers, 9);
        for id in [ProviderId::Kimi, ProviderId::Cursor, ProviderId::Aider] {
            let p = detected_snap
                .providers
                .iter()
                .find(|p| p.id == id)
                .ok_or_else(|| format!("missing detected {id:?}"))?;
            assert_eq!(p.source_health, SourceHealth::DetectedNoApi);
            assert_eq!(p.quota_model, Some(pace_core::QuotaModel::LocalSessionOnly));
        }
        Ok(())
    }

    #[test]
    fn budgets_fingerprint_invalidates_ambient_snapshot_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cache_root = tmp.path().join(".cache");
        let cfg_root = tmp.path().join(".config");
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let cmd = crate::fs_adapter::NullCommandRunner;
        let clock = pace_core::VirtualClock::new(1_765_000_000);

        let r1 = super::probe_ambient_with(&fs, &cmd, &clock, Some(&cache_root), false, || false);
        assert_eq!(r1.outcome, super::AmbientCacheOutcome::ColdMiss);
        let r2 = super::probe_ambient_with(&fs, &cmd, &clock, Some(&cache_root), false, || false);
        assert_eq!(r2.outcome, super::AmbientCacheOutcome::WarmHit);

        let mut cfg = pace_core::BudgetConfig::default();
        cfg.upsert(pace_core::BudgetRule::new(
            ProviderId::GrokUltra,
            None,
            pace_core::BudgetPeriod::Daily,
            pace_core::UsdAmount::new(10.0)?,
        )?)?;
        let path = crate::budgets::save_budgets_to_dir(&cfg_root, &cfg)?;

        let r3 = super::probe_ambient_with(&fs, &cmd, &clock, Some(&cache_root), false, || false);
        assert_eq!(r3.outcome, super::AmbientCacheOutcome::ColdMiss);
        let grok3 = r3
            .snapshot
            .providers
            .iter()
            .find(|p| p.id == ProviderId::GrokUltra)
            .ok_or("missing grok3")?;
        assert_eq!(
            grok3.quota_model,
            Some(pace_core::QuotaModel::CreditBalance)
        );

        cfg.upsert(pace_core::BudgetRule::new(
            ProviderId::GrokUltra,
            None,
            pace_core::BudgetPeriod::Daily,
            pace_core::UsdAmount::new(20.0)?,
        )?)?;
        crate::budgets::save_budgets_to_dir(&cfg_root, &cfg)?;
        let r4 = super::probe_ambient_with(&fs, &cmd, &clock, Some(&cache_root), false, || false);
        assert_eq!(r4.outcome, super::AmbientCacheOutcome::ColdMiss);

        std::fs::remove_file(&path)?;
        let r5 = super::probe_ambient_with(&fs, &cmd, &clock, Some(&cache_root), false, || false);
        assert_eq!(r5.outcome, super::AmbientCacheOutcome::ColdMiss);
        let grok5 = r5
            .snapshot
            .providers
            .iter()
            .find(|p| p.id == ProviderId::GrokUltra)
            .ok_or("missing grok5")?;
        assert!(matches!(grok5.state, ProviderState::Unconfigured { .. }));
        Ok(())
    }

    struct JumpAfterClock {
        before: u64,
        after: u64,
        jump_at: usize,
        calls: std::sync::atomic::AtomicUsize,
    }
    impl pace_core::Clock for JumpAfterClock {
        fn now_unix_secs(&self) -> u64 {
            if self
                .calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                < self.jump_at
            {
                self.before
            } else {
                self.after
            }
        }
    }

    struct GrokTimeoutRunner;
    impl pace_core::CommandRunner for GrokTimeoutRunner {
        fn run(
            &self,
            program: &str,
            _args: &[&str],
            _timeout_ms: u64,
        ) -> Result<pace_core::CommandOutput, pace_core::CommandError> {
            if program == "grok" {
                return Err(pace_core::CommandError::TimedOut {
                    program: program.to_owned(),
                    timeout_ms: 1_000,
                });
            }
            Err(pace_core::CommandError::NotFound(program.to_owned()))
        }
    }

    #[test]
    fn probe_live_and_persist_keeps_snapshot_anchor_across_midnight_timeout_recovery()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let grok_dir = tmp.path().join(".grok");
        std::fs::create_dir_all(&grok_dir)?;
        let mut cfg = pace_core::BudgetConfig::default();
        cfg.upsert(pace_core::BudgetRule::new(
            ProviderId::ClaudePro,
            None,
            pace_core::BudgetPeriod::Daily,
            pace_core::UsdAmount::new(10.0)?,
        )?)?;
        crate::budgets::save_budgets_to_dir(&tmp.path().join(".config"), &cfg)?;

        let may14_end =
            u64::try_from(pace_core::ymd_to_days_since_epoch("2026-05-14").ok_or("bad date")?)?
                * 86_400
                + 86_399;
        let may15_start = may14_end + 2;
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let cmd = GrokTimeoutRunner;
        let opts = super::LiveProbeOpts {
            persist_cache_root: None,
            allow_macos_keychain: false,
            force_live: true,
            budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
            secret_store: &crate::secret_store::NullSecretStore,
        };
        let prev_grok = test_live_provider(
            ProviderId::GrokUltra,
            "Grok",
            "Grok",
            &grok_dir.to_string_lossy(),
            "Grok",
            vec![make_quota_window(
                WindowKind::Rolling5h,
                None,
                Ratio::new(0.25)?,
                Some(Ratio::new(0.5)?),
                WindowDuration::ROLLING_5H,
                Some(may14_end - 60),
                None,
                None,
            )],
            25,
        );
        let prev = Some(super::LoadedCachedSnapshot {
            snapshot: build_dashboard(may14_end - 60, vec![prev_grok]),
            claude_auth: crate::claude_pro::ClaudeSnapshotAuth::NonOauth,
            claude_statusline_fingerprint: None,
            budgets_fingerprint: crate::budgets::budgets_state_fingerprint(&fs),
            plugins_fingerprint: None,
        });

        let baseline_clock = JumpAfterClock {
            before: may14_end,
            after: may15_start,
            jump_at: usize::MAX,
            calls: AtomicUsize::new(0),
        };
        let sweep_opts = super::ProbeSweepOpts {
            persist_cache_root: opts.persist_cache_root,
            allow_macos_keychain: opts.allow_macos_keychain,
            force_live: opts.force_live,
            budget_tz: &opts.budget_tz,
            secret_store: opts.secret_store,
            extra_snapshots: &[],
        };
        let _ = super::probe_all_internal(&fs, &cmd, &baseline_clock, &sweep_opts);
        let probe_calls = baseline_clock.calls.load(Ordering::Relaxed);

        let midnight_clock = JumpAfterClock {
            before: may14_end,
            after: may15_start,
            jump_at: probe_calls,
            calls: AtomicUsize::new(0),
        };
        let snap =
            super::probe_live_and_persist(&fs, &cmd, &midnight_clock, None, prev.as_ref(), &opts);
        assert_eq!(snap.captured_at_unix_secs, may14_end);
        assert_eq!(midnight_clock.calls.load(Ordering::Relaxed), probe_calls);
        let claude = snap
            .providers
            .iter()
            .find(|p| p.id == ProviderId::ClaudePro)
            .ok_or("missing claude")?;
        let ProviderState::Active { windows, .. } = &claude.state else {
            return Err("expected active claude budget".into());
        };
        assert_eq!(windows[0].observed_at_unix_secs, Some(may14_end));
        assert_eq!(windows[0].resets_at_unix_secs, Some(may14_end + 1));
        Ok(())
    }

    struct StubAdapter {
        id: ProviderId,
        mode: StubMode,
    }

    #[derive(Clone, Copy)]
    enum StubMode {
        Unconfigured,
        Active,
        Degraded,
    }

    impl super::ProviderAdapter for StubAdapter {
        fn descriptor(&self) -> pace_core::ProviderDescriptor {
            self.id.descriptor()
        }
        fn detect_presence(&self, _fs: &dyn pace_core::FileSystem) -> Option<String> {
            None
        }
        fn probe(&self, ctx: &super::ProviderProbeContext<'_>) -> super::ProviderProbeOutcome {
            let snap = match self.mode {
                StubMode::Unconfigured => {
                    crate::cache::make_unconfigured(self.id, SourceHealth::Missing, None, "missing")
                }
                StubMode::Degraded => crate::cache::make_degraded(self.id, None, "boom"),
                StubMode::Active => ProviderSnapshot {
                    id: self.id,
                    display_name: crate::cache::static_label(self.id.display_name()),
                    short_code: crate::cache::static_label(self.id.short_code()),
                    account_label: None,
                    account_active: None,
                    source_health: SourceHealth::LiveLocal,
                    detected_path: None,
                    state: ProviderState::Active {
                        plan_label: crate::cache::static_label("API"),
                        windows: vec![make_quota_window(
                            pace_core::WindowKind::Monthly,
                            None,
                            Ratio::from_parts(1, 4).unwrap_or(Ratio::ZERO),
                            None,
                            pace_core::WindowDuration::MONTHLY_30D,
                            Some(ctx.clock.now_unix_secs()),
                            None,
                            None,
                        )],
                        sparkline: Vec::new(),
                        allowance_history: Vec::new(),
                        top_attribution: None,
                    },
                    last_attempt: None,
                    reset_tokens: None,
                    quota_model: Some(self.id.descriptor().capabilities.quota_model),
                    credit_balances: Vec::new(),
                },
            };
            super::ProviderProbeOutcome::new(snap)
        }
    }

    #[test]
    fn optional_unconfigured_providers_are_omitted_while_active_and_degraded_stay()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::TempDir::new()?;
        let fs = super::RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = super::NullCommandRunner;
        let clock = pace_core::VirtualClock::new(1_765_000_000);
        let default_snap = super::probe_all(&fs, &cmd, &clock);
        assert_eq!(default_snap.total_providers, 6);
        assert_eq!(default_snap.providers.len(), 6);

        let custom_unconf = ProviderId::Custom(pace_core::CustomProviderId::new("opt-hidden")?);
        let custom_active = ProviderId::Custom(pace_core::CustomProviderId::new("opt-shown")?);
        let registry = super::ProviderRegistry::new(vec![
            Box::new(StubAdapter {
                id: ProviderId::ClaudePro,
                mode: StubMode::Unconfigured,
            }),
            Box::new(StubAdapter {
                id: ProviderId::OpenRouter,
                mode: StubMode::Unconfigured,
            }),
            Box::new(StubAdapter {
                id: ProviderId::Kimi,
                mode: StubMode::Degraded,
            }),
            Box::new(StubAdapter {
                id: ProviderId::DeepSeek,
                mode: StubMode::Active,
            }),
            Box::new(StubAdapter {
                id: custom_unconf,
                mode: StubMode::Unconfigured,
            }),
            Box::new(StubAdapter {
                id: custom_active,
                mode: StubMode::Active,
            }),
        ]);
        let tz = crate::spend::SpendTimeZone::FixedOffset(0);
        let opts = super::ProbeSweepOpts {
            persist_cache_root: None,
            allow_macos_keychain: false,
            force_live: false,
            budget_tz: &tz,
            secret_store: &crate::secret_store::NullSecretStore,
            extra_snapshots: &[],
        };
        let (snap, _) = super::probe_all_with_registry(&registry, &fs, &cmd, &clock, &opts);
        let ids: Vec<ProviderId> = snap.providers.iter().map(|p| p.id).collect();
        assert_eq!(
            ids,
            vec![
                ProviderId::ClaudePro,
                ProviderId::Kimi,
                ProviderId::DeepSeek,
                custom_active,
            ]
        );
        assert_eq!(snap.total_providers, 4);
        assert_eq!(snap.active_count, 2);
        assert_eq!(snap.degraded_count, 1);

        // Cold-presence path omits optional unconfigured adapters as well.
        let presence = super::probe_presence_with_registry(&registry, &fs, &clock);
        let presence_ids: Vec<ProviderId> = presence.providers.iter().map(|p| p.id).collect();
        assert_eq!(presence_ids, vec![ProviderId::ClaudePro]);
        Ok(())
    }

    #[test]
    fn optional_provider_omitted_on_cached_expiry_and_siblings_normalized()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000;
        let opt = ProviderId::OpenRouter;
        let expiring = ProviderSnapshot {
            id: opt,
            display_name: crate::cache::static_label(opt.display_name()),
            short_code: crate::cache::static_label(opt.short_code()),
            account_label: None,
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: crate::cache::static_label("OpenRouter"),
                windows: vec![
                    make_quota_window(
                        WindowKind::Rolling5h,
                        None,
                        Ratio::new(0.4)?,
                        Some(Ratio::new(0.5)?),
                        WindowDuration::ROLLING_5H,
                        Some(now - 60),
                        None,
                        None,
                    )
                    .with_resets_at(Some(now + 10)),
                ],
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };
        let cached = build_dashboard(now, vec![expiring]);
        let advanced = super::advance_cached_snapshot(cached, now + 20);
        assert_eq!(advanced.providers, [] as [ProviderSnapshot; 0]);
        assert_eq!(advanced.total_providers, 0);

        let r20 = Ratio::new(0.2)?;
        let r50 = Ratio::new(0.5)?;
        let mk_sibling = |label: &str, active: Option<bool>| {
            let mut s = ProviderSnapshot {
                id: opt,
                display_name: crate::cache::static_label(opt.display_name()),
                short_code: crate::cache::static_label(opt.short_code()),
                account_label: pace_core::NonEmptyLabel::new(label).ok(),
                account_active: active,
                source_health: SourceHealth::SnapshotCache,
                detected_path: None,
                state: ProviderState::Active {
                    plan_label: crate::cache::static_label("OpenRouter"),
                    windows: vec![make_quota_window(
                        WindowKind::Monthly,
                        None,
                        r20,
                        Some(r50),
                        WindowDuration::MONTHLY_30D,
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
            s.account_active = active;
            s
        };
        let mut primary = crate::cache::make_unconfigured(opt, SourceHealth::Missing, None, "miss")
            .with_account_active(Some(true))
            .with_last_attempt(Some(crate::cache::make_stale_attempt(now, "stale")));
        primary.account_label = None;

        let mut single = vec![primary.clone(), mk_sibling("Work", Some(false))];
        super::retain_visible_providers(&mut single);
        super::normalize_account_active(&mut single);
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].account_active, None);

        let mut multi = vec![
            primary,
            mk_sibling("Personal", Some(false)),
            mk_sibling("Work", Some(false)),
        ];
        super::retain_visible_providers(&mut multi);
        super::normalize_account_active(&mut multi);
        assert_eq!(multi.len(), 2);
        assert_eq!(multi[0].account_active, Some(true));
        assert_eq!(multi[1].account_active, Some(false));
        Ok(())
    }

    #[test]
    fn assign_quota_models_uses_provider_capabilities_fallback()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000;
        let r25 = Ratio::new(0.25)?;
        let mk_active = |id: ProviderId,
                         budgeted: bool,
                         explicit: Option<pace_core::QuotaModel>| {
            ProviderSnapshot {
                id,
                display_name: crate::cache::static_label(id.display_name()),
                short_code: crate::cache::static_label(id.short_code()),
                account_label: None,
                account_active: None,
                source_health: SourceHealth::LiveLocal,
                detected_path: None,
                state: ProviderState::Active {
                    plan_label: crate::cache::static_label(id.display_name()),
                    windows: vec![make_quota_window(
                        WindowKind::Monthly,
                        None,
                        r25,
                        None,
                        WindowDuration::MONTHLY_30D,
                        Some(now),
                        budgeted.then_some(
                            pace_core::UsdAmount::new(2.5).unwrap_or(pace_core::UsdAmount::ZERO),
                        ),
                        budgeted.then_some(
                            pace_core::UsdAmount::new(10.0).unwrap_or(pace_core::UsdAmount::ZERO),
                        ),
                    )],
                    sparkline: Vec::new(),
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: explicit,
                credit_balances: Vec::new(),
            }
        };
        let mut providers = vec![
            mk_active(ProviderId::Cursor, false, None),
            mk_active(ProviderId::OpenRouter, false, None),
            mk_active(ProviderId::ClaudePro, false, None),
            mk_active(ProviderId::ClaudePro, true, None),
            mk_active(
                ProviderId::Cursor,
                false,
                Some(pace_core::QuotaModel::SubscriptionWindow),
            ),
        ];
        super::assign_quota_models(&mut providers);
        assert_eq!(
            providers[0].quota_model,
            Some(pace_core::QuotaModel::LocalSessionOnly)
        );
        assert_eq!(
            providers[1].quota_model,
            Some(pace_core::QuotaModel::CreditBalance)
        );
        assert_eq!(
            providers[2].quota_model,
            Some(pace_core::QuotaModel::SubscriptionWindow)
        );
        assert_eq!(
            providers[3].quota_model,
            Some(pace_core::QuotaModel::CreditBalance)
        );
        assert_eq!(
            providers[4].quota_model,
            Some(pace_core::QuotaModel::SubscriptionWindow)
        );
        Ok(())
    }

    struct RecordingCmd {
        calls: std::sync::atomic::AtomicUsize,
        stdout: &'static str,
    }

    impl pace_core::CommandRunner for RecordingCmd {
        fn run(
            &self,
            program: &str,
            _args: &[&str],
            _timeout_ms: u64,
        ) -> Result<pace_core::CommandOutput, pace_core::CommandError> {
            if program != "/usr/bin/my-pace-plugin" {
                return Err(pace_core::CommandError::NotFound(program.to_owned()));
            }
            self.calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(pace_core::CommandOutput {
                exit_code: 0,
                stdout: self.stdout.to_owned(),
                stderr: String::new(),
            })
        }
    }

    fn write_test_providers_toml(
        home: &std::path::Path,
    ) -> Result<std::path::PathBuf, Box<dyn std::error::Error>> {
        let pace_dir = home.join(".config").join("pace");
        std::fs::create_dir_all(&pace_dir)?;
        let cfg_path = pace_dir.join(crate::custom_plugins::PROVIDERS_CONFIG_FILE_NAME);
        std::fs::write(
            &cfg_path,
            "schema_version = 1\n\n[[providers]]\nid = \"my-proxy\"\ndisplay_name = \"My Proxy\"\nshort_code = \"Proxy\"\nenabled = true\ncommand = [\"/usr/bin/my-pace-plugin\", \"--json\"]\n\n[[providers]]\nid = \"disabled-one\"\ndisplay_name = \"Disabled\"\nenabled = false\ncommand = [\"/usr/bin/disabled\"]\n",
        )?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&pace_dir, std::fs::Permissions::from_mode(0o700))?;
            std::fs::set_permissions(&cfg_path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(cfg_path)
    }

    #[test]
    fn custom_plugins_integrate_with_probe_all_and_invalidate_ambient_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let tmp = tempfile::TempDir::new()?;
        let fs = super::RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cache_root = tmp.path().join(".cache");
        let t0 = 1_765_000_000;
        let cmd_none = RecordingCmd {
            calls: AtomicUsize::new(0),
            stdout: "",
        };
        let initial = super::probe_ambient_with(
            &fs,
            &cmd_none,
            &pace_core::VirtualClock::new(t0),
            Some(&cache_root),
            false,
            || false,
        );
        assert_eq!(initial.outcome, super::AmbientCacheOutcome::ColdMiss);
        assert_eq!(initial.snapshot.total_providers, 6);

        let cfg_path = write_test_providers_toml(tmp.path())?;
        #[cfg(not(unix))]
        let _ = &cfg_path;
        let cmd_active = RecordingCmd {
            calls: AtomicUsize::new(0),
            stdout: r#"{"contract":"pace_provider_v1","status":"detected_no_api","hint":"Waiting for balance"}"#,
        };
        let added = super::probe_ambient_with(
            &fs,
            &cmd_active,
            &pace_core::VirtualClock::new(t0 + 5),
            Some(&cache_root),
            false,
            || false,
        );
        assert_eq!(added.outcome, super::AmbientCacheOutcome::ColdMiss);
        assert_eq!(cmd_active.calls.load(Ordering::Relaxed), 1);
        assert_eq!(added.snapshot.total_providers, 7);
        let custom = added
            .snapshot
            .providers
            .iter()
            .find(|p| p.id.wire_id() == "custom:my-proxy")
            .ok_or("missing custom:my-proxy")?;
        assert_eq!(custom.display_name.as_str(), "My Proxy");
        assert_eq!(custom.short_code.as_str(), "Proxy");
        assert_eq!(custom.source_health, SourceHealth::DetectedNoApi);
        assert!(
            !added
                .snapshot
                .providers
                .iter()
                .any(|p| p.id.wire_id() == "custom:disabled-one")
        );

        let warm = super::probe_ambient_with(
            &fs,
            &cmd_active,
            &pace_core::VirtualClock::new(t0 + 10),
            Some(&cache_root),
            false,
            || false,
        );
        assert_eq!(warm.outcome, super::AmbientCacheOutcome::WarmHit);
        assert_eq!(cmd_active.calls.load(Ordering::Relaxed), 1);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&cfg_path, std::fs::Permissions::from_mode(0o666))?;
            let cmd_blocked = RecordingCmd {
                calls: AtomicUsize::new(0),
                stdout: r#"{"contract":"pace_provider_v1","status":"detected_no_api"}"#,
            };
            let insecure = super::probe_ambient_with(
                &fs,
                &cmd_blocked,
                &pace_core::VirtualClock::new(t0 + 12),
                Some(&cache_root),
                false,
                || false,
            );
            assert_eq!(insecure.outcome, super::AmbientCacheOutcome::ColdMiss);
            assert_eq!(cmd_blocked.calls.load(Ordering::Relaxed), 0);
            assert_eq!(insecure.snapshot.total_providers, 7);
            assert_eq!(insecure.snapshot.degraded_count, 1);
            let err_snap = insecure
                .snapshot
                .providers
                .iter()
                .find(|p| p.id.wire_id() == "custom:plugins")
                .ok_or("missing custom:plugins diagnostic")?;
            assert!(matches!(err_snap.state, ProviderState::Degraded { .. }));
        }
        Ok(())
    }

    #[test]
    fn custom_plugin_labels_timeout_flag_and_cached_siblings_behave_honestly()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000;
        let custom_id = ProviderId::Custom(pace_core::CustomProviderId::new("my-proxy")?);

        // Configured display_name/short_code survive window expiry on advance_cached_snapshot.
        let expiring = ProviderSnapshot {
            id: custom_id,
            display_name: crate::cache::static_label("My Proxy"),
            short_code: crate::cache::static_label("Proxy"),
            account_label: None,
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: crate::cache::static_label("Proxy Plan"),
                windows: vec![
                    make_quota_window(
                        pace_core::WindowKind::Rolling5h,
                        Some(crate::cache::static_label("Credits")),
                        Ratio::new(0.25).unwrap_or(Ratio::ZERO),
                        Some(Ratio::new(0.50).unwrap_or(Ratio::ZERO)),
                        pace_core::WindowDuration::ROLLING_5H,
                        Some(now),
                        None,
                        None,
                    )
                    .with_resets_at(Some(now + 100)),
                ],
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: Some(pace_core::QuotaModel::CreditBalance),
            credit_balances: Vec::new(),
        };
        let prev = build_dashboard(now, vec![expiring.clone()]);
        let advanced = super::advance_cached_snapshot(prev.clone(), now + 200);
        assert_eq!(advanced.providers.len(), 1);
        assert_eq!(advanced.providers[0].display_name.as_str(), "My Proxy");
        assert_eq!(advanced.providers[0].short_code.as_str(), "Proxy");

        // Explicit `false` timeout override prevents `"timed out"` hint text from keeping stale data.
        let degraded_with_text = ProviderSnapshot {
            source_health: SourceHealth::ParseError,
            state: ProviderState::Degraded {
                reason: crate::cache::static_label("upstream timed out"),
            },
            ..expiring.clone()
        };
        let mut overrides = std::collections::BTreeMap::new();
        overrides.insert(degraded_with_text.instance_key(), false);
        let (not_retained, _) = super::preserve_recent_live_on_timeout_inner(
            Some(&prev),
            build_dashboard(now + 10, vec![degraded_with_text]),
            now + 10,
            600,
            false,
            Some(&overrides),
        );
        assert!(matches!(
            not_retained.providers[0].state,
            ProviderState::Degraded { .. }
        ));

        // Both active and detected_no_api custom primaries stay visible and label cached siblings.
        let cache = super::CacheLoad::Loaded(serde_json::from_str(
            r#"{"providers":{"custom:my-proxy":{"plan_label":"Cached","observed_at_unix":1765000000,"accounts":[{"account_label":"Work","active":false,"windows":[{"kind":"monthly","used_ratio":0.4}]}]}}}"#,
        )?);
        let detected_primary = ProviderSnapshot {
            source_health: SourceHealth::DetectedNoApi,
            state: ProviderState::Unconfigured {
                hint: crate::cache::static_label("Waiting"),
            },
            ..expiring.clone()
        };
        let mut out_det = Vec::new();
        super::push_provider_with_cached_accounts(
            &mut out_det,
            detected_primary,
            Vec::new(),
            &cache,
            now,
        );
        assert_eq!(out_det.len(), 2);
        assert_eq!(out_det[0].source_health, SourceHealth::DetectedNoApi);
        assert_eq!(out_det[1].display_name.as_str(), "My Proxy");
        assert_eq!(out_det[1].short_code.as_str(), "Proxy");

        let mut out_act = Vec::new();
        super::push_provider_with_cached_accounts(&mut out_act, expiring, Vec::new(), &cache, now);
        assert_eq!(out_act.len(), 2);
        assert!(matches!(out_act[0].state, ProviderState::Active { .. }));
        assert_eq!(out_act[1].display_name.as_str(), "My Proxy");
        assert_eq!(out_act[1].short_code.as_str(), "Proxy");
        Ok(())
    }

    #[test]
    fn advance_window_clock_preserves_unknown_elapsed_for_31d_reset_and_rejects_mismatched_plugin_fp()
    -> Result<(), Box<dyn std::error::Error>> {
        struct TimeoutCmd;
        impl pace_core::CommandRunner for TimeoutCmd {
            fn run(
                &self,
                program: &str,
                _args: &[&str],
                timeout_ms: u64,
            ) -> Result<pace_core::CommandOutput, pace_core::CommandError> {
                Err(pace_core::CommandError::TimedOut {
                    program: program.to_owned(),
                    timeout_ms,
                })
            }
        }

        let now = 1_765_000_000;
        let reset_31d = now + 31 * 86_400;
        let long_win = make_quota_window(
            pace_core::WindowKind::Monthly,
            Some(crate::cache::static_label("Credits")),
            Ratio::new(0.25).unwrap_or(Ratio::ZERO),
            None,
            pace_core::WindowDuration::MONTHLY_30D,
            Some(now),
            None,
            None,
        )
        .with_resets_at(Some(reset_31d));
        let advanced = super::advance_window_clock(&long_win, now, now + 60)
            .ok_or("expected surviving 31d window")?;
        assert!(advanced.elapsed.is_none());
        assert_eq!(advanced.resets_at_unix_secs, Some(reset_31d));
        assert_eq!(advanced.pace, pace_core::PaceStatus::Unknown);

        // Changing providers.toml before live probe + timeout must never retain old plugin snapshot.
        let tmp = tempfile::TempDir::new()?;
        let fs = super::RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cfg_path = write_test_providers_toml(tmp.path())?;
        let custom_id = ProviderId::Custom(pace_core::CustomProviderId::new("my-proxy")?);
        let prior_snap = build_dashboard(
            now,
            vec![ProviderSnapshot {
                id: custom_id,
                display_name: crate::cache::static_label("Old Proxy"),
                short_code: crate::cache::static_label("Old"),
                account_label: None,
                account_active: None,
                source_health: SourceHealth::LiveLocal,
                detected_path: Some(cfg_path.to_string_lossy().into_owned()),
                state: ProviderState::Active {
                    plan_label: crate::cache::static_label("Old"),
                    windows: vec![long_win],
                    sparkline: Vec::new(),
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: Some(pace_core::QuotaModel::CreditBalance),
                credit_balances: Vec::new(),
            }],
        );
        let plugins_state = crate::custom_plugins::load_providers_config_with_fingerprint(&fs);
        let prev = super::LoadedCachedSnapshot {
            snapshot: prior_snap,
            claude_auth: crate::claude_pro::ClaudeSnapshotAuth::NonOauth,
            claude_statusline_fingerprint: None,
            budgets_fingerprint: None,
            plugins_fingerprint: Some("stale-plugins-fingerprint".to_owned()),
        };
        let opts = super::LiveProbeOpts {
            persist_cache_root: None,
            allow_macos_keychain: false,
            force_live: true,
            budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
            secret_store: &crate::secret_store::NullSecretStore,
        };
        let result = super::probe_live_and_persist_with_plugins(
            &fs,
            &TimeoutCmd,
            &pace_core::VirtualClock::new(now + 10),
            None,
            Some(&prev),
            plugins_state,
            &opts,
        );
        let custom = result
            .providers
            .iter()
            .find(|p| p.id == custom_id)
            .ok_or("missing timed-out custom:my-proxy")?;
        assert!(matches!(custom.state, ProviderState::Degraded { .. }));
        Ok(())
    }

    fn make_active_custom_plugin_dashboard(
        now: u64,
        cfg_path: &std::path::Path,
    ) -> Result<pace_core::DashboardSnapshot, Box<dyn std::error::Error>> {
        let custom_id = ProviderId::Custom(pace_core::CustomProviderId::new("my-proxy")?);
        let win = make_quota_window(
            pace_core::WindowKind::Monthly,
            Some(crate::cache::static_label("Credits")),
            Ratio::new(0.25).unwrap_or(Ratio::ZERO),
            None,
            pace_core::WindowDuration::MONTHLY_30D,
            Some(now),
            None,
            None,
        )
        .with_resets_at(Some(now + 10 * 86_400));
        Ok(build_dashboard(
            now,
            vec![ProviderSnapshot {
                id: custom_id,
                display_name: crate::cache::static_label("My Proxy"),
                short_code: crate::cache::static_label("Proxy"),
                account_label: None,
                account_active: None,
                source_health: SourceHealth::LiveLocal,
                detected_path: Some(cfg_path.to_string_lossy().into_owned()),
                state: ProviderState::Active {
                    plan_label: crate::cache::static_label("Proxy Plan"),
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
    }

    #[test]
    fn custom_plugin_timeout_retains_prior_snapshot_when_fingerprint_matches()
    -> Result<(), Box<dyn std::error::Error>> {
        struct TimeoutCmd;
        impl pace_core::CommandRunner for TimeoutCmd {
            fn run(
                &self,
                program: &str,
                _args: &[&str],
                timeout_ms: u64,
            ) -> Result<pace_core::CommandOutput, pace_core::CommandError> {
                Err(pace_core::CommandError::TimedOut {
                    program: program.to_owned(),
                    timeout_ms,
                })
            }
        }

        let now = 1_765_000_000;
        let tmp = tempfile::TempDir::new()?;
        let fs = super::RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cfg_path = write_test_providers_toml(tmp.path())?;
        let custom_id = ProviderId::Custom(pace_core::CustomProviderId::new("my-proxy")?);
        let plugins_state = crate::custom_plugins::load_providers_config_with_fingerprint(&fs);
        let prev = super::LoadedCachedSnapshot {
            snapshot: make_active_custom_plugin_dashboard(now, &cfg_path)?,
            claude_auth: crate::claude_pro::ClaudeSnapshotAuth::NonOauth,
            claude_statusline_fingerprint: None,
            budgets_fingerprint: None,
            plugins_fingerprint: plugins_state.1.clone(),
        };
        let opts = super::LiveProbeOpts {
            persist_cache_root: None,
            allow_macos_keychain: false,
            force_live: true,
            budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
            secret_store: &crate::secret_store::NullSecretStore,
        };
        let result = super::probe_live_and_persist_with_plugins(
            &fs,
            &TimeoutCmd,
            &pace_core::VirtualClock::new(now + 10),
            None,
            Some(&prev),
            plugins_state,
            &opts,
        );
        let custom = result
            .providers
            .iter()
            .find(|p| p.id == custom_id)
            .ok_or("missing retained custom:my-proxy")?;
        assert!(matches!(custom.state, ProviderState::Active { .. }));
        assert_eq!(custom.short_code.as_str(), "Proxy");
        assert_eq!(custom.source_health, SourceHealth::SnapshotCache);
        assert_eq!(
            custom.last_attempt.as_ref().map(|a| a.kind),
            Some(pace_core::RefreshAttemptKind::TransientError)
        );
        Ok(())
    }

    fn persist_current_plugin_snapshot(
        fs: &super::RealFileSystem,
        snap_path: &std::path::Path,
        snapshot: &pace_core::DashboardSnapshot,
    ) {
        super::persist_cached_snapshot_file(
            snap_path.to_string_lossy().as_ref(),
            snapshot,
            super::SnapshotCacheMeta {
                claude_auth: crate::claude_pro::ClaudeSnapshotAuth::NonOauth,
                web_state_fingerprint: crate::web_telemetry::web_telemetry_state_fingerprint(fs),
                budgets_fingerprint: crate::budgets::budgets_state_fingerprint(fs),
                plugins_fingerprint: crate::custom_plugins::providers_config_state_fingerprint(fs),
                auth_index_fingerprint: crate::secret_store::auth_index_state_fingerprint(fs),
                tier_b_slot_gens: Vec::new(),
            },
        );
    }

    struct MutatePluginsCmd {
        cfg_path: std::path::PathBuf,
        snap_path: std::path::PathBuf,
        home: String,
        now: u64,
        mutated: std::sync::atomic::AtomicBool,
        written_bytes: std::sync::Mutex<Option<Vec<u8>>>,
    }

    impl pace_core::CommandRunner for MutatePluginsCmd {
        fn run(
            &self,
            program: &str,
            _args: &[&str],
            _timeout_ms: u64,
        ) -> Result<pace_core::CommandOutput, pace_core::CommandError> {
            use std::sync::atomic::Ordering;
            if program != "/usr/bin/my-pace-plugin" {
                return Err(pace_core::CommandError::NotFound(program.to_owned()));
            }
            if !self.mutated.swap(true, Ordering::AcqRel) {
                let body = "schema_version = 1\n\n[[providers]]\nid = \"my-proxy\"\ndisplay_name = \"My Proxy Updated\"\nshort_code = \"Proxy2\"\nenabled = true\ncommand = [\"/usr/bin/my-pace-plugin\", \"--v2\"]\n";
                let _ = std::fs::write(&self.cfg_path, body);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    let _ = std::fs::set_permissions(
                        &self.cfg_path,
                        std::fs::Permissions::from_mode(0o600),
                    );
                }
                let fs_inner = super::RealFileSystem::with_home(&self.home);
                if let Ok(newer) = make_active_custom_plugin_dashboard(self.now, &self.cfg_path) {
                    persist_current_plugin_snapshot(&fs_inner, &self.snap_path, &newer);
                    if let Ok(mut guard) = self.written_bytes.lock() {
                        *guard = std::fs::read(&self.snap_path).ok();
                    }
                }
            }
            Ok(pace_core::CommandOutput {
                exit_code: 0,
                stdout: r#"{"contract":"pace_provider_v1","status":"active","plan_label":"Old","windows":[{"label":"Credits","kind":"monthly","used_percent":40.0}]}"#.to_owned(),
                stderr: String::new(),
            })
        }
    }

    #[test]
    fn providers_toml_mid_sweep_change_skips_stale_history_and_preserves_valid_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::{
            Mutex,
            atomic::{AtomicBool, Ordering},
        };

        let (now, tmp) = (1_765_000_000, tempfile::TempDir::new()?);
        let home = tmp.path().to_string_lossy().into_owned();
        let (cache_root, pace_cache) = (tmp.path().join(".cache"), tmp.path().join(".cache/pace"));
        std::fs::create_dir_all(&pace_cache)?;
        let snap_path = pace_cache.join("last-snapshot.json");
        let cfg_path = write_test_providers_toml(tmp.path())?;
        let fs = super::RealFileSystem::with_home(&home);
        let cmd = MutatePluginsCmd {
            cfg_path,
            snap_path: snap_path.clone(),
            home,
            now: now + 5,
            mutated: AtomicBool::new(false),
            written_bytes: Mutex::new(None),
        };
        let opts = super::LiveProbeOpts {
            persist_cache_root: Some(&cache_root),
            allow_macos_keychain: false,
            force_live: true,
            budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
            secret_store: &crate::secret_store::NullSecretStore,
        };
        let _ = super::probe_live_and_persist(
            &fs,
            &cmd,
            &pace_core::VirtualClock::new(now + 10),
            Some(snap_path.to_string_lossy().as_ref()),
            None,
            &opts,
        );
        assert!(cmd.mutated.load(Ordering::Acquire));
        let expected_bytes = cmd
            .written_bytes
            .lock()
            .map_err(|_| "written_bytes lock poisoned")?
            .clone()
            .ok_or("expected mid-sweep snapshot write")?;
        assert_eq!(std::fs::read(&snap_path)?, expected_bytes);
        let history_path = pace_cache.join("allowance-history.json");
        if history_path.exists() {
            assert!(!std::fs::read_to_string(&history_path)?.contains("custom:my-proxy"));
        }
        // Steady-state follow-up sweep records `custom:my-proxy`, proving the skip wasn't vacuous.
        let _ = super::probe_live_and_persist(
            &fs,
            &cmd,
            &pace_core::VirtualClock::new(now + 20),
            Some(snap_path.to_string_lossy().as_ref()),
            None,
            &opts,
        );
        assert!(
            std::fs::read_to_string(&history_path)?.contains("custom:my-proxy"),
            "expected steady-state sweep to record custom:my-proxy in allowance-history.json"
        );
        Ok(())
    }

    #[test]
    fn history_lock_failure_with_active_custom_plugin_preserves_snapshot()
    -> Result<(), Box<dyn std::error::Error>> {
        let (now, tmp) = (1_765_000_000, tempfile::TempDir::new()?);
        let fs = super::RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let (cache_root, pace_cache) = (tmp.path().join(".cache"), tmp.path().join(".cache/pace"));
        std::fs::create_dir_all(&pace_cache)?;
        let snap_path = pace_cache.join("last-snapshot.json");
        let cfg_path = write_test_providers_toml(tmp.path())?;
        let valid_snap = make_active_custom_plugin_dashboard(now, &cfg_path)?;
        persist_current_plugin_snapshot(&fs, &snap_path, &valid_snap);
        let before = std::fs::read(&snap_path)?;
        std::fs::create_dir_all(pace_cache.join("allowance-history.lock"))?;
        let cmd = RecordingCmd {
            calls: std::sync::atomic::AtomicUsize::new(0),
            stdout: r#"{"contract":"pace_provider_v1","status":"active","plan_label":"Locked","windows":[{"label":"Credits","kind":"monthly","used_percent":60.0}]}"#,
        };
        let opts = super::LiveProbeOpts {
            persist_cache_root: Some(&cache_root),
            allow_macos_keychain: false,
            force_live: true,
            budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
            secret_store: &crate::secret_store::NullSecretStore,
        };
        let _ = super::probe_live_and_persist(
            &fs,
            &cmd,
            &pace_core::VirtualClock::new(now + 10),
            Some(snap_path.to_string_lossy().as_ref()),
            None,
            &opts,
        );
        assert_eq!(cmd.calls.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(std::fs::read(&snap_path)?, before);
        Ok(())
    }

    #[test]
    fn tier_b_multi_account_corrupt_auth_index_and_fingerprint_invalidation()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cache_root = tmp.path().join(".cache");
        let cfg_root = tmp.path().join(".config");
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let cmd = crate::tier_b_balance::test_support::StubCurlRunner::new();
        let clock = pace_core::VirtualClock::new(1_765_000_000);
        let store = crate::tier_b_balance::test_support::MockSecretStore::new();

        // Multi-account OpenRouter (`default` + `work`) uses distinct per-credential responses,
        // deduplicates matching `usage.json` sibling, and keeps active flags deterministic.
        let mut idx = crate::secret_store::AuthIndex::default();
        for acct in ["default", "work"] {
            idx.upsert(crate::secret_store::AuthIndexEntry {
                provider_id: ProviderId::OpenRouter,
                account_label: acct.to_owned(),
                region: None,
                key_scope: None,
                updated_at_unix_secs: 1_765_000_000,
                revision: 0,
            })?;
        }
        crate::secret_store::save_auth_index_to_dir(&cfg_root, &idx)?;
        store.insert(ProviderId::OpenRouter, "default", "sk-or-default-123");
        store.insert(ProviderId::OpenRouter, "work", "sk-or-work-456");
        std::fs::create_dir_all(cache_root.join("pace"))?;
        std::fs::write(
            cache_root.join("pace/usage.json"),
            r#"{"providers":{"openrouter":{"accounts":[{"account_label":"work","windows":[{"kind":"monthly","used_ratio":0.9}]},{"account_label":"legacy","windows":[{"kind":"monthly","used_ratio":0.5}]}]}}}"#,
        )?;
        cmd.on_url_bearer(
            crate::openrouter::OPENROUTER_KEY_URL,
            "sk-or-default-123",
            200,
            r#"{"data":{"limit":20.0,"limit_remaining":16.0}}"#,
        );
        cmd.on_url_bearer(
            crate::openrouter::OPENROUTER_KEY_URL,
            "sk-or-work-456",
            200,
            r#"{"data":{"limit":20.0,"limit_remaining":4.0}}"#,
        );
        let snap = super::probe_all_with_secret_store(&fs, &cmd, &clock, &store);
        let or_snaps: Vec<&ProviderSnapshot> = snap
            .providers
            .iter()
            .filter(|p| p.id == ProviderId::OpenRouter)
            .collect();
        // `default` + `work` from live auth index + read-only `legacy` sibling (`work` deduplicated).
        assert_eq!(or_snaps.len(), 3);
        let default_or = or_snaps
            .iter()
            .find(|p| p.account_label.as_ref().map(NonEmptyLabel::as_str) == Some("default"))
            .ok_or("missing default openrouter")?;
        let work_or = or_snaps
            .iter()
            .find(|p| p.account_label.as_ref().map(NonEmptyLabel::as_str) == Some("work"))
            .ok_or("missing work openrouter")?;
        let legacy_or = or_snaps
            .iter()
            .find(|p| p.account_label.as_ref().map(NonEmptyLabel::as_str) == Some("legacy"))
            .ok_or("missing legacy openrouter")?;
        assert_eq!(default_or.account_active, Some(true));
        assert_eq!(work_or.account_active, Some(false));
        assert_eq!(legacy_or.account_active, Some(false));
        assert_eq!(default_or.credit_balances[0].remaining, Some(16.0));
        assert_eq!(work_or.credit_balances[0].remaining, Some(4.0));
        Ok(())
    }

    #[test]
    fn tier_b_uncapped_sibling_preservation_fixture_isolation_and_invalidation()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cache_root = tmp.path().join(".cache");
        let cfg_root = tmp.path().join(".config");
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let cmd = crate::tier_b_balance::test_support::StubCurlRunner::new();
        let clock = pace_core::VirtualClock::new(1_765_000_000);
        let store = crate::tier_b_balance::test_support::MockSecretStore::new();
        let mut idx = crate::secret_store::AuthIndex::default();
        idx.upsert(crate::secret_store::AuthIndexEntry {
            provider_id: ProviderId::DeepSeek,
            account_label: "primary".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: 1_765_000_000,
            revision: 0,
        })?;
        idx.upsert(crate::secret_store::AuthIndexEntry {
            provider_id: ProviderId::OpenRouter,
            account_label: "default".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: 1_765_000_000,
            revision: 0,
        })?;
        crate::secret_store::save_auth_index_to_dir(&cfg_root, &idx)?;
        store.insert(ProviderId::DeepSeek, "primary", "sk-ds-primary-789");
        std::fs::create_dir_all(cache_root.join("pace"))?;
        std::fs::write(
            cache_root.join("pace/usage.json"),
            r#"{"providers":{"deepseek":{"accounts":[{"account_label":"cached-only","windows":[{"kind":"monthly","used_ratio":0.2}]}]}}}"#,
        )?;
        cmd.on_url(
            crate::deepseek::DEEPSEEK_BALANCE_URL,
            200,
            r#"{"is_available":true,"balance_infos":[{"currency":"USD","total_balance":"12.50"}]}"#,
        );
        let ds_all = super::probe_all_with_secret_store(&fs, &cmd, &clock, &store);
        let ds_primary = ds_all
            .providers
            .iter()
            .find(|p| {
                p.id == ProviderId::DeepSeek
                    && p.account_label.as_ref().map(NonEmptyLabel::as_str) == Some("primary")
            })
            .ok_or("configured deepseek primary was replaced by cached sibling")?;
        let ds_cached = ds_all
            .providers
            .iter()
            .find(|p| {
                p.id == ProviderId::DeepSeek
                    && p.account_label.as_ref().map(NonEmptyLabel::as_str) == Some("cached-only")
            })
            .ok_or("missing deepseek cached sibling")?;
        assert_eq!(ds_primary.account_active, Some(true));
        assert_eq!(ds_primary.credit_balances[0].remaining, Some(12.5));
        assert_eq!(ds_cached.account_active, Some(false));

        // `probe_fixture_dir` uses `NullSecretStore` even when a VALID `auth-index.json` exists.
        std::fs::remove_file(cache_root.join("pace/usage.json"))?;
        let fix_with_valid_idx = super::probe_fixture_dir(&home, 1_765_000_000);
        for p in fix_with_valid_idx
            .providers
            .iter()
            .filter(|p| matches!(p.id, ProviderId::OpenRouter | ProviderId::DeepSeek))
        {
            assert!(matches!(p.state, ProviderState::Degraded { .. }));
            assert_eq!(
                p.last_attempt.as_ref().map(|a| a.kind),
                Some(pace_core::RefreshAttemptKind::AuthExpired)
            );
        }

        // Ambient snapshot cache invalidates on same-second replacement and deletion of `auth-index.json`.
        let r1 = super::probe_ambient_with(&fs, &cmd, &clock, Some(&cache_root), false, || false);
        assert_eq!(r1.outcome, super::AmbientCacheOutcome::ColdMiss);
        let r2 = super::probe_ambient_with(&fs, &cmd, &clock, Some(&cache_root), false, || false);
        assert_eq!(r2.outcome, super::AmbientCacheOutcome::WarmHit);
        let _ = idx.remove(ProviderId::DeepSeek, "primary");
        crate::secret_store::save_auth_index_to_dir(&cfg_root, &idx)?;
        let r3 = super::probe_ambient_with(&fs, &cmd, &clock, Some(&cache_root), false, || false);
        assert_eq!(r3.outcome, super::AmbientCacheOutcome::ColdMiss);
        std::fs::remove_file(cfg_root.join("pace/auth-index.json"))?;
        let r4 = super::probe_ambient_with(&fs, &cmd, &clock, Some(&cache_root), false, || false);
        assert_eq!(r4.outcome, super::AmbientCacheOutcome::ColdMiss);

        // Corrupt `auth-index.json` falls back gracefully to empty index without panicking.
        std::fs::write(cfg_root.join("pace/auth-index.json"), "{corrupt")?;
        let corrupt_snap = super::probe_all_with_secret_store(&fs, &cmd, &clock, &store);
        assert_eq!(corrupt_snap.total_providers, 6);
        Ok(())
    }

    #[test]
    fn kimi_moonshot_balance_survives_local_budget_complete_missing_and_incomplete_spend()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cfg_root = tmp.path().join(".config");
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let cmd = crate::tier_b_balance::test_support::StubCurlRunner::new();
        let clock = pace_core::VirtualClock::new(1_765_000_000);
        let store = crate::tier_b_balance::test_support::MockSecretStore::new();

        let mut idx = crate::secret_store::AuthIndex::default();
        idx.upsert(crate::secret_store::AuthIndexEntry {
            provider_id: ProviderId::Kimi,
            account_label: "default".to_owned(),
            region: Some(crate::secret_store::ApiRegion::Global),
            key_scope: Some(crate::secret_store::AuthKeyScope::Region),
            updated_at_unix_secs: 1_765_000_000,
            revision: 0,
        })?;
        crate::secret_store::save_auth_index_to_dir(&cfg_root, &idx)?;
        store.insert(ProviderId::Kimi, "default:global", "sk-ms-budget-test");
        cmd.on_url(
            crate::moonshot_api::MOONSHOT_GLOBAL_BALANCE_URL,
            200,
            r#"{"code":0,"status":true,"data":{"available_balance":14.2,"cash_balance":10.0,"voucher_balance":4.2}}"#,
        );

        let mut budget_cfg = pace_core::BudgetConfig::default();
        budget_cfg.upsert(pace_core::BudgetRule::new(
            ProviderId::Kimi,
            None,
            pace_core::BudgetPeriod::Monthly,
            pace_core::UsdAmount::new(20.0)?,
        )?)?;
        crate::budgets::save_budgets_to_dir(&cfg_root, &budget_cfg)?;

        // 1. Missing local Kimi spend logs: balance stays Active and intact with failure attempt.
        let missing = super::probe_all_with_secret_store(&fs, &cmd, &clock, &store);
        let k_missing = missing
            .providers
            .iter()
            .find(|p| p.id == ProviderId::Kimi)
            .ok_or("missing kimi with absent spend")?;
        assert!(matches!(k_missing.state, ProviderState::Active { .. }));
        assert_eq!(k_missing.credit_balances[0].remaining, Some(14.2));
        assert_eq!(
            k_missing.last_attempt.as_ref().map(|a| a.kind),
            Some(pace_core::RefreshAttemptKind::TransientError)
        );

        // 2. Complete priced Kimi spend log: local budget window attaches without dropping balance.
        let sess_dir = tmp.path().join(".kimi/sessions/hash1/s1/agents/main");
        std::fs::create_dir_all(&sess_dir)?;
        std::fs::write(
            sess_dir.join("wire.jsonl"),
            r#"{"timestamp":1765000000,"message":{"type":"StatusUpdate","payload":{"message_id":"m1","model":"kimi-k2","token_usage":{"input_other":1000,"output":200,"input_cache_read":0,"input_cache_creation":0}}}}"#,
        )?;
        let complete = super::probe_all_with_secret_store(&fs, &cmd, &clock, &store);
        let k_complete = complete
            .providers
            .iter()
            .find(|p| p.id == ProviderId::Kimi)
            .ok_or("missing kimi with complete spend")?;
        assert_eq!(k_complete.credit_balances[0].remaining, Some(14.2));
        assert!(k_complete.last_attempt.is_none());
        let ProviderState::Active {
            windows: k_wins, ..
        } = &k_complete.state
        else {
            return Err("expected active kimi with budget window".into());
        };
        assert!(
            k_wins
                .iter()
                .any(|w| w.pool_label.as_ref().map(NonEmptyLabel::as_str) == Some("Monthly budget"))
        );
        assert_eq!(
            complete.bottleneck.as_ref().and_then(|b| b.source_health),
            Some(SourceHealth::LiveLocal)
        );

        // 3. Unpriced/incomplete spend record: balance stays Active and intact with warning attempt.
        std::fs::write(
            sess_dir.join("wire.jsonl"),
            r#"{"timestamp":1765000000,"message":{"type":"StatusUpdate","payload":{"message_id":"m2","model":"unknown-unpriced-kimi","token_usage":{"input_other":1000,"output":200,"input_cache_read":0,"input_cache_creation":0}}}}"#,
        )?;
        let incomplete = super::probe_all_with_secret_store(&fs, &cmd, &clock, &store);
        let k_inc = incomplete
            .providers
            .iter()
            .find(|p| p.id == ProviderId::Kimi)
            .ok_or("missing kimi with unpriced spend")?;
        assert!(matches!(k_inc.state, ProviderState::Active { .. }));
        assert_eq!(k_inc.credit_balances[0].remaining, Some(14.2));
        assert_eq!(
            k_inc.last_attempt.as_ref().map(|a| a.kind),
            Some(pace_core::RefreshAttemptKind::TransientError)
        );
        Ok(())
    }

    #[test]
    fn advance_balance_windows_never_fabricate_elapsed_and_drop_expired_provider_limits()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        // WindowKind::Balance with future reset advances without fabricating 30d elapsed and drops at reset.
        let bal_win = make_quota_window(
            WindowKind::Balance,
            Some(NonEmptyLabel::new("Key limit")?),
            Ratio::new(0.25)?,
            None,
            WindowDuration::MONTHLY_30D,
            Some(now),
            pace_core::UsdAmount::new(5.0).ok(),
            pace_core::UsdAmount::new(20.0).ok(),
        )
        .with_resets_at(Some(now + 86_400));
        let or_snap = build_dashboard(
            now,
            vec![ProviderSnapshot {
                id: ProviderId::OpenRouter,
                display_name: NonEmptyLabel::new("OpenRouter")?,
                short_code: NonEmptyLabel::new("OpenRouter")?,
                account_label: Some(NonEmptyLabel::new("default")?),
                account_active: None,
                source_health: SourceHealth::LiveApi,
                detected_path: Some("/h/.config/pace/auth-index.json".to_owned()),
                state: ProviderState::Active {
                    plan_label: NonEmptyLabel::new("OpenRouter")?,
                    windows: vec![bal_win],
                    sparkline: Vec::new(),
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: Some(pace_core::QuotaModel::CreditBalance),
                credit_balances: pace_core::CreditBalanceEntry::new(
                    "USD",
                    Some(15.0),
                    None,
                    None,
                    None,
                    Some(now),
                )
                .into_iter()
                .collect(),
            }],
        );
        let adv1 = super::advance_cached_snapshot(or_snap.clone(), now + 1);
        let ProviderState::Active { windows: w1, .. } = &adv1.providers[0].state else {
            return Err("expected openrouter active after 1s".into());
        };
        assert!(w1[0].elapsed.is_none());
        assert_eq!(w1[0].pace, pace_core::PaceStatus::Unknown);

        // Past reset: expired provider window drops derived credit_balances too and hides optional entry on dashboard.
        let demoted = super::advance_provider_to_now(
            or_snap.providers[0].clone(),
            now,
            now + 86_401,
            super::AdvanceLivePolicy::DemoteIfExpiredOrAged,
            "expired",
        );
        assert!(matches!(demoted.state, ProviderState::Unconfigured { .. }));
        assert_eq!(demoted.credit_balances, []);
        let adv_exp = super::advance_cached_snapshot(or_snap, now + 86_401);
        assert_eq!(adv_exp.providers, []);
        Ok(())
    }

    #[test]
    fn kimi_local_budget_expiry_preserves_moonshot_credit_balances()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let local_win = make_quota_window(
            WindowKind::DailyApi,
            Some(NonEmptyLabel::new("Daily budget")?),
            Ratio::new(0.5)?,
            Some(Ratio::new(0.5)?),
            WindowDuration::DAILY_24H,
            Some(now),
            pace_core::UsdAmount::new(5.0).ok(),
            pace_core::UsdAmount::new(10.0).ok(),
        )
        .with_resets_at(Some(now + 10))
        .with_local_budget(true);
        let kimi_snap = build_dashboard(
            now,
            vec![ProviderSnapshot {
                id: ProviderId::Kimi,
                display_name: NonEmptyLabel::new("Kimi")?,
                short_code: NonEmptyLabel::new("Kimi")?,
                account_label: Some(NonEmptyLabel::new("default")?),
                account_active: None,
                source_health: SourceHealth::LiveApi,
                detected_path: Some("/h/.config/pace/auth-index.json".to_owned()),
                state: ProviderState::Active {
                    plan_label: NonEmptyLabel::new("Moonshot (USD)")?,
                    windows: vec![local_win],
                    sparkline: Vec::new(),
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: Some(pace_core::QuotaModel::CreditBalance),
                credit_balances: pace_core::CreditBalanceEntry::new(
                    "USD",
                    Some(14.2),
                    None,
                    None,
                    None,
                    Some(now),
                )
                .into_iter()
                .collect(),
            }],
        );
        let kimi_adv = super::advance_cached_snapshot(kimi_snap, now + 20);
        assert!(matches!(
            kimi_adv.providers[0].state,
            ProviderState::Active { .. }
        ));
        assert_eq!(
            kimi_adv.providers[0].credit_balances[0].remaining,
            Some(14.2)
        );
        Ok(())
    }

    #[test]
    fn fixture_never_creates_auth_lock_mid_sweep_delete_prunes_slot_and_history_stays_api()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cfg_root = tmp.path().join(".config");
        let cache_root = tmp.path().join(".cache");
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let cmd = crate::tier_b_balance::test_support::StubCurlRunner::new();
        let clock = pace_core::VirtualClock::new(1_765_000_000);
        let store = crate::tier_b_balance::test_support::MockSecretStore::new();

        let mut idx = crate::secret_store::AuthIndex::default();
        idx.upsert(crate::secret_store::AuthIndexEntry {
            provider_id: ProviderId::OpenRouter,
            account_label: "default".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: 1_765_000_000,
            revision: 0,
        })?;
        crate::secret_store::save_auth_index_to_dir(&cfg_root, &idx)?;
        // Writable fixture with NullSecretStore must NOT create auth-index.lock.
        let _ = super::probe_fixture_dir(&home, 1_765_000_000);
        assert!(!cfg_root.join("pace/auth-index.lock").exists());

        // Routine 31s OpenRouter refresh keeps LiveApi & history continuity in `api` scope.
        store.insert(ProviderId::OpenRouter, "default", "sk-or-hist-key");
        cmd.on_url(
            crate::openrouter::OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":20.0,"limit_remaining":10.0,"limit_reset":"daily"}}"#,
        );
        let opts = super::LiveProbeOpts {
            persist_cache_root: Some(&cache_root),
            allow_macos_keychain: false,
            force_live: false,
            budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
            secret_store: &store,
        };
        let s1 = super::probe_live_and_persist(&fs, &cmd, &clock, None, None, &opts);
        let s2 = super::probe_live_and_persist(
            &fs,
            &cmd,
            &pace_core::VirtualClock::new(1_765_000_031),
            None,
            Some(&super::LoadedCachedSnapshot {
                snapshot: s1,
                claude_auth: crate::claude_pro::ClaudeSnapshotAuth::NonOauth,
                claude_statusline_fingerprint: None,
                budgets_fingerprint: crate::budgets::budgets_state_fingerprint(&fs),
                plugins_fingerprint: None,
            }),
            &opts,
        );
        let or2 = s2
            .providers
            .iter()
            .find(|p| p.id == ProviderId::OpenRouter)
            .ok_or("missing openrouter")?;
        assert_eq!(or2.source_health, SourceHealth::LiveApi);
        let hist_raw = std::fs::read_to_string(cache_root.join("pace/allowance-history.json"))?;
        assert!(
            hist_raw.contains("openrouter|api|"),
            "expected openrouter|api| scope in history: {hist_raw}"
        );
        assert!(!hist_raw.contains("openrouter|local|"));

        // Capped OpenRouter 429 grace keeps history continuity in `api` scope.
        cmd.on_url(crate::openrouter::OPENROUTER_KEY_URL, 429, "rate limited");
        let s3 = super::probe_live_and_persist(
            &fs,
            &cmd,
            &pace_core::VirtualClock::new(1_765_000_060),
            None,
            None,
            &super::LiveProbeOpts {
                force_live: true,
                ..opts.clone()
            },
        );
        let or3 = s3
            .providers
            .iter()
            .find(|p| p.id == ProviderId::OpenRouter)
            .ok_or("missing openrouter on 429")?;
        assert_eq!(or3.source_health, SourceHealth::SnapshotCache);
        assert!(matches!(
            &or3.state,
            ProviderState::Active { allowance_history, .. } if !allowance_history.is_empty()
        ));
        let hist_after_429 =
            std::fs::read_to_string(cache_root.join("pace/allowance-history.json"))?;
        assert!(
            hist_after_429.contains("openrouter|api|"),
            "expected openrouter|api| after 429: {hist_after_429}"
        );
        assert!(!hist_after_429.contains("openrouter|local|"));
        Ok(())
    }

    struct MidSweepMutator {
        action: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
        status: u16,
        body: &'static str,
    }

    impl pace_core::CommandRunner for MidSweepMutator {
        fn run(
            &self,
            p: &str,
            _a: &[&str],
            _t: u64,
        ) -> Result<pace_core::CommandOutput, pace_core::CommandError> {
            Err(pace_core::CommandError::NotFound(p.to_owned()))
        }

        fn run_with_stdin(
            &self,
            _p: &str,
            _a: &[&str],
            _s: &str,
            _t: u64,
        ) -> Result<pace_core::CommandOutput, pace_core::CommandError> {
            if let Ok(mut guard) = self.action.lock()
                && let Some(f) = guard.take()
            {
                f();
            }
            Ok(pace_core::CommandOutput {
                exit_code: 0,
                stdout: format!(
                    "{}\n{}{}\n",
                    self.body,
                    crate::http_curl::CURL_HTTP_STATUS_MARKER,
                    self.status
                ),
                stderr: String::new(),
            })
        }
    }

    #[test]
    fn mid_sweep_rotation_legacy_sibling_failed_kimi_budget_history_and_unauth_precedence()
    -> Result<(), Box<dyn std::error::Error>> {
        // Mid-sweep Kimi Global -> CN rotation drops old USD observation; unrelated auth edit keeps `legacy` usage.json sibling.
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cfg_root = tmp.path().join(".config");
        let cache_root = tmp.path().join(".cache");
        std::fs::create_dir_all(tmp.path().join(".kimi"))?;
        std::fs::create_dir_all(cache_root.join("pace"))?;
        std::fs::write(
            cache_root.join("pace/usage.json"),
            r#"{"providers":{"openrouter":{"accounts":[{"account_label":"legacy","active":false,"plan":"OpenRouter","windows":[{"kind":"balance","used_ratio":0.2}]}]}}}"#,
        )?;
        let mut idx = crate::secret_store::AuthIndex::default();
        idx.upsert(crate::secret_store::AuthIndexEntry {
            provider_id: ProviderId::Kimi,
            account_label: "work".to_owned(),
            region: Some(crate::secret_store::ApiRegion::Global),
            key_scope: Some(crate::secret_store::AuthKeyScope::Region),
            updated_at_unix_secs: 1_765_000_000,
            revision: 0,
        })?;
        crate::secret_store::save_auth_index_to_dir(&cfg_root, &idx)?;
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let clock = pace_core::VirtualClock::new(1_765_000_000);
        let store = crate::tier_b_balance::test_support::MockSecretStore::new();
        store.insert(ProviderId::Kimi, "work:global", "fake-ms-global");
        let mutator_cfg = cfg_root;
        let cmd_rot = MidSweepMutator {
            action: std::sync::Mutex::new(Some(Box::new(move || {
                let mut next = idx;
                let _ = next.upsert(crate::secret_store::AuthIndexEntry {
                    provider_id: ProviderId::Kimi,
                    account_label: "work".to_owned(),
                    region: Some(crate::secret_store::ApiRegion::Cn),
                    key_scope: Some(crate::secret_store::AuthKeyScope::Region),
                    updated_at_unix_secs: 1_765_000_001,
                    revision: 0,
                });
                let _ = crate::secret_store::save_auth_index_to_dir(&mutator_cfg, &next);
            }))),
            status: 200,
            body: r#"{"code":0,"status":true,"data":{"available_balance":12.0}}"#,
        };
        let snap_path = cache_root.join("pace/last-snapshot.json");
        let snap = super::probe_live_and_persist(
            &fs,
            &cmd_rot,
            &clock,
            Some(snap_path.to_string_lossy().as_ref()),
            None,
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &store,
            },
        );
        assert!(snap.providers.iter().all(|p| {
            !(p.id == ProviderId::Kimi
                && p.account_label
                    .as_ref()
                    .map(pace_core::NonEmptyLabel::as_str)
                    == Some("work"))
        }));
        assert!(snap.providers.iter().any(|p| {
            p.id == ProviderId::OpenRouter
                && p.account_label
                    .as_ref()
                    .map(pace_core::NonEmptyLabel::as_str)
                    == Some("legacy")
        }));
        assert!(!snap_path.exists());
        Ok(())
    }

    #[test]
    fn failed_kimi_slot_pruned_on_mid_sweep_delete() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cfg_root = tmp.path().join(".config");
        let cache_root = tmp.path().join(".cache");
        std::fs::create_dir_all(tmp.path().join(".kimi"))?;
        let mut idx = crate::secret_store::AuthIndex::default();
        idx.upsert(crate::secret_store::AuthIndexEntry {
            provider_id: ProviderId::Kimi,
            account_label: "work".to_owned(),
            region: Some(crate::secret_store::ApiRegion::Global),
            key_scope: Some(crate::secret_store::AuthKeyScope::Region),
            updated_at_unix_secs: 1_765_000_000,
            revision: 0,
        })?;
        crate::secret_store::save_auth_index_to_dir(&cfg_root, &idx)?;
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let clock = pace_core::VirtualClock::new(1_765_000_000);
        let store = crate::tier_b_balance::test_support::MockSecretStore::new();
        store.insert(ProviderId::Kimi, "work:global", "fake-ms-fail");
        let cfg_pace = cfg_root.join("pace");
        let del_snap = super::probe_live_and_persist(
            &fs,
            &MidSweepMutator {
                action: std::sync::Mutex::new(Some(Box::new(move || {
                    let _ = std::fs::remove_file(cfg_pace.join("auth-index.json"));
                }))),
                status: 500,
                body: "err",
            },
            &clock,
            None,
            None,
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &store,
            },
        );
        assert!(del_snap.providers.iter().all(|p| p.id != ProviderId::Kimi));
        Ok(())
    }

    #[test]
    fn ambient_rejects_unauth_cache_and_history_lock_blocks_api()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cfg_root = tmp.path().join(".config");
        let cache_root = tmp.path().join(".cache");
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let clock = pace_core::VirtualClock::new(1_765_000_000);
        let store = crate::tier_b_balance::test_support::MockSecretStore::new();
        let mut or_idx = crate::secret_store::AuthIndex::default();
        or_idx.upsert(crate::secret_store::AuthIndexEntry {
            provider_id: ProviderId::OpenRouter,
            account_label: "default".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: 1_765_000_000,
            revision: 0,
        })?;
        crate::secret_store::save_auth_index_to_dir(&cfg_root, &or_idx)?;
        store.insert(ProviderId::OpenRouter, "default", "fake-or-amb");
        let cmd = crate::tier_b_balance::test_support::StubCurlRunner::new();
        cmd.on_url(
            crate::openrouter::OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":20.0,"limit_remaining":10.0,"limit_reset":"daily"}}"#,
        );
        let snap_path = cache_root.join("pace/last-snapshot.json");
        let _ = super::probe_live_and_persist(
            &fs,
            &cmd,
            &clock,
            Some(snap_path.to_string_lossy().as_ref()),
            None,
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &store,
            },
        );
        // Verify ambient snapshot is readable BEFORE injecting 401 backoff.
        assert!(super::load_cached_snapshot_at(&fs, &cmd, &clock, 600, false).is_some());

        // History callback returning auth_ok=false skips API history writes on an Active API snapshot;
        // positive control auth_ok=true persists allowance-history.json.
        let mut hist_snap = super::build_dashboard(1_765_000_100, Vec::new());
        hist_snap.providers.push(
            crate::openrouter::probe_slots(&super::ProviderProbeContext {
                fs: &fs,
                cmd: &cmd,
                clock: &clock,
                cache: &crate::cache::CacheLoad::Missing,
                persist_cache_root: None,
                allow_macos_keychain: false,
                force_live: true,
                secret_store: &store,
                auth_index: &or_idx,
            })
            .snapshot,
        );
        assert!(matches!(
            hist_snap.providers[0].state,
            ProviderState::Active { .. }
        ));
        let hist_tmp = tempfile::TempDir::new()?;
        let mk_recheck = |auth_state| crate::history::HistoryRecheck {
            web_ok: true,
            unchanged_web_providers: None,
            account_scoped_budget_windows: std::collections::BTreeSet::new(),
            auth_state,
            budgets_ok: true,
            plugins_state: crate::history::PluginsRecheckState::Ok,
            claude_statusline_state: crate::history::ClaudeStatuslineRecheckState::Ok {
                owner_instance_key: None,
            },
            lock_failed: false,
        };
        let ok_false = crate::history::record_and_attach_allowance_history_if_state_unchanged(
            hist_tmp.path(),
            &mut hist_snap.clone(),
            || mk_recheck(crate::history::AuthRecheckState::Invalidated),
        );
        assert!(!ok_false);
        assert!(!hist_tmp.path().join("pace/allowance-history.json").exists());
        let ok_true = crate::history::record_and_attach_allowance_history_if_state_unchanged(
            hist_tmp.path(),
            &mut hist_snap,
            || mk_recheck(crate::history::AuthRecheckState::Ok),
        );
        assert!(ok_true);
        assert!(hist_tmp.path().join("pace/allowance-history.json").exists());

        let fp = crate::http_curl::hash_cred_generation("openrouter", b"fake-or-amb");
        crate::tier_b_balance::save_slot_backoff_for_test(
            &cache_root,
            "openrouter-backoff.json",
            "default",
            &fp,
            1_765_000_000,
            1_765_000_300,
        );
        assert!(super::load_cached_snapshot_at(&fs, &cmd, &clock, 600, false).is_none());
        Ok(())
    }

    #[test]
    fn kimi_local_budget_records_local_history_and_mid_sweep_budget_change_strips_window()
    -> Result<(), Box<dyn std::error::Error>> {
        use pace_core::{BudgetConfig, BudgetPeriod, BudgetRule, UsdAmount};
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cfg_root = tmp.path().join(".config");
        let cache_root = tmp.path().join(".cache");
        let kimi_sess = tmp.path().join(".kimi/sessions/proj/s1");
        std::fs::create_dir_all(&kimi_sess)?;
        std::fs::write(
            kimi_sess.join("wire.jsonl"),
            r#"{"timestamp":1765000000,"type":"StatusUpdate","message_id":"m1","model":"kimi-k2","token_usage":{"input_other":1000,"output":500,"input_cache_read":0,"input_cache_creation":0}}"#,
        )?;
        let mut idx = crate::secret_store::AuthIndex::default();
        idx.upsert(crate::secret_store::AuthIndexEntry {
            provider_id: ProviderId::Kimi,
            account_label: "default".to_owned(),
            region: Some(crate::secret_store::ApiRegion::Global),
            key_scope: Some(crate::secret_store::AuthKeyScope::Region),
            updated_at_unix_secs: now,
            revision: 0,
        })?;
        crate::secret_store::save_auth_index_to_dir(&cfg_root, &idx)?;
        let mut bcfg = BudgetConfig::default();
        bcfg.upsert(BudgetRule::new(
            ProviderId::Kimi,
            None,
            BudgetPeriod::Monthly,
            UsdAmount::new(10.0)?,
        )?)?;
        crate::budgets::save_budgets_to_dir(&cfg_root, &bcfg)?;

        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let cmd = crate::tier_b_balance::test_support::StubCurlRunner::new();
        cmd.on_url(
            crate::moonshot_api::MOONSHOT_GLOBAL_BALANCE_URL,
            200,
            r#"{"code":0,"status":true,"data":{"available_balance":14.2}}"#,
        );
        let store = crate::tier_b_balance::test_support::MockSecretStore::new();
        store.insert(ProviderId::Kimi, "default:global", "fake-ms-bud-hist");
        let clock = pace_core::VirtualClock::new(now);
        let opts = super::LiveProbeOpts {
            persist_cache_root: Some(&cache_root),
            allow_macos_keychain: false,
            force_live: true,
            budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
            secret_store: &store,
        };

        // 1. Kimi local budget records under `local` scope (never `api`).
        let snap = super::probe_live_and_persist(&fs, &cmd, &clock, None, None, &opts);
        let hist_raw = std::fs::read_to_string(cache_root.join("pace/allowance-history.json"))?;
        assert!(hist_raw.contains("kimi|local|"), "{hist_raw}");
        assert!(!hist_raw.contains("kimi|api|"), "{hist_raw}");

        // 2. budgets_ok = false blocks local budget history writes.
        let hist_tmp = tempfile::TempDir::new()?;
        let mut snap_copy = snap.clone();
        let ok = crate::history::record_and_attach_allowance_history_if_state_unchanged(
            hist_tmp.path(),
            &mut snap_copy,
            || crate::history::HistoryRecheck {
                web_ok: true,
                unchanged_web_providers: None,
                account_scoped_budget_windows: std::collections::BTreeSet::new(),
                auth_state: crate::history::AuthRecheckState::Ok,
                budgets_ok: false,
                plugins_state: crate::history::PluginsRecheckState::Ok,
                claude_statusline_state: crate::history::ClaudeStatuslineRecheckState::Ok {
                    owner_instance_key: None,
                },
                lock_failed: false,
            },
        );
        assert!(!ok);
        assert!(!hist_tmp.path().join("pace/allowance-history.json").exists());

        // 3. Stripping superseded local budgets drops budget window while preserving credit_balances.
        let mut attached = crate::budgets::AttachedBudgetsMap::new();
        if let Some(kp) = snap.providers.iter().find(|p| p.id == ProviderId::Kimi) {
            let acct_key = kp.account_label.as_ref().map(|l| l.as_str().to_owned());
            let mut rec = crate::budgets::AttachedBudgetRecord::default();
            if let ProviderState::Active { windows, .. } = &kp.state {
                rec.windows = windows
                    .iter()
                    .map(|w| (w.kind, w.pool_label.clone()))
                    .collect();
            }
            attached.insert((ProviderId::Kimi, acct_key), rec);
        }
        let stripped =
            super::strip_superseded_local_budgets(snap, &super::TierBSlotMap::new(), &attached);
        let kimi = stripped
            .providers
            .iter()
            .find(|p| p.id == ProviderId::Kimi)
            .ok_or("missing kimi")?;
        assert_ne!(
            kimi.credit_balances,
            [] as [pace_core::CreditBalanceEntry; 0]
        );
        assert!(matches!(
            &kimi.state,
            ProviderState::Active { windows, .. } if windows.is_empty()
        ));
        Ok(())
    }

    #[test]
    fn openrouter_500_grace_keeps_api_history_and_attaches_points()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cfg_root = tmp.path().join(".config");
        let cache_root = tmp.path().join(".cache");
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let cmd = crate::tier_b_balance::test_support::StubCurlRunner::new();
        let store = crate::tier_b_balance::test_support::MockSecretStore::new();
        let mut idx = crate::secret_store::AuthIndex::default();
        idx.upsert(crate::secret_store::AuthIndexEntry {
            provider_id: ProviderId::OpenRouter,
            account_label: "default".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: 1_765_000_000,
            revision: 0,
        })?;
        crate::secret_store::save_auth_index_to_dir(&cfg_root, &idx)?;
        store.insert(ProviderId::OpenRouter, "default", "fake-or-500-hist");
        cmd.on_url(
            crate::openrouter::OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":20.0,"limit_remaining":10.0,"limit_reset":"daily"}}"#,
        );
        let opts = super::LiveProbeOpts {
            persist_cache_root: Some(&cache_root),
            allow_macos_keychain: false,
            force_live: true,
            budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
            secret_store: &store,
        };
        let _ = super::probe_live_and_persist(
            &fs,
            &cmd,
            &pace_core::VirtualClock::new(1_765_000_000),
            None,
            None,
            &opts,
        );
        cmd.on_url(crate::openrouter::OPENROUTER_KEY_URL, 500, "boom");
        let s500 = super::probe_live_and_persist(
            &fs,
            &cmd,
            &pace_core::VirtualClock::new(1_765_000_060),
            None,
            None,
            &opts,
        );
        let or500 = s500
            .providers
            .iter()
            .find(|p| p.id == ProviderId::OpenRouter)
            .ok_or("missing openrouter on 500")?;
        assert_eq!(or500.source_health, SourceHealth::SnapshotCache);
        let ProviderState::Active {
            allowance_history, ..
        } = &or500.state
        else {
            return Err("expected active grace openrouter on 500".into());
        };
        assert_ne!(allowance_history.as_slice(), []);
        let hist_raw = std::fs::read_to_string(cache_root.join("pace/allowance-history.json"))?;
        assert!(hist_raw.contains("openrouter|api|"), "{hist_raw}");
        assert!(!hist_raw.contains("openrouter|local|"), "{hist_raw}");
        Ok(())
    }

    #[test]
    fn mid_sweep_budget_change_strips_window_and_preserves_core_provider()
    -> Result<(), Box<dyn std::error::Error>> {
        use pace_core::{BudgetConfig, BudgetPeriod, BudgetRule, UsdAmount};
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cfg_root = tmp.path().join(".config");
        let cache_root = tmp.path().join(".cache");
        let kimi_sess = tmp.path().join(".kimi/sessions/proj/s1");
        std::fs::create_dir_all(&kimi_sess)?;
        std::fs::write(
            kimi_sess.join("wire.jsonl"),
            r#"{"timestamp":1765000000,"type":"StatusUpdate","message_id":"m1","model":"kimi-k2","token_usage":{"input_other":1000,"output":500,"input_cache_read":0,"input_cache_creation":0}}"#,
        )?;
        let mut idx = crate::secret_store::AuthIndex::default();
        idx.upsert(crate::secret_store::AuthIndexEntry {
            provider_id: ProviderId::Kimi,
            account_label: "default".to_owned(),
            region: Some(crate::secret_store::ApiRegion::Global),
            key_scope: Some(crate::secret_store::AuthKeyScope::Region),
            updated_at_unix_secs: now,
            revision: 0,
        })?;
        crate::secret_store::save_auth_index_to_dir(&cfg_root, &idx)?;
        let mut bcfg = BudgetConfig::default();
        bcfg.upsert(BudgetRule::new(
            ProviderId::Kimi,
            None,
            BudgetPeriod::Monthly,
            UsdAmount::new(10.0)?,
        )?)?;
        crate::budgets::save_budgets_to_dir(&cfg_root, &bcfg)?;
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let store = crate::tier_b_balance::test_support::MockSecretStore::new();
        store.insert(ProviderId::Kimi, "default:global", "fake-ms-bud-mut");
        let mut_cfg = cfg_root;
        let cmd = MidSweepMutator {
            action: std::sync::Mutex::new(Some(Box::new(move || {
                let mut next = BudgetConfig::default();
                if let Ok(limit) = UsdAmount::new(25.0)
                    && let Ok(rule) =
                        BudgetRule::new(ProviderId::Kimi, None, BudgetPeriod::Monthly, limit)
                {
                    let _ = next.upsert(rule);
                }
                let _ = crate::budgets::save_budgets_to_dir(&mut_cfg, &next);
            }))),
            status: 200,
            body: r#"{"code":0,"status":true,"data":{"available_balance":14.2}}"#,
        };
        let snap = super::probe_live_and_persist(
            &fs,
            &cmd,
            &pace_core::VirtualClock::new(now),
            None,
            None,
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &store,
            },
        );
        let kimi = snap
            .providers
            .iter()
            .find(|p| p.id == ProviderId::Kimi)
            .ok_or("missing kimi")?;
        assert_ne!(
            kimi.credit_balances,
            [] as [pace_core::CreditBalanceEntry; 0]
        );
        assert!(matches!(
            &kimi.state,
            ProviderState::Active { windows, .. } if windows.is_empty()
        ));
        Ok(())
    }

    #[test]
    fn core_provider_withheld_local_budget_restores_to_unconfigured()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        // Always-present core provider degraded by withheld local budget message restores to Unconfigured.
        let core_deg = super::make_degraded(
            ProviderId::ClaudePro,
            None,
            "Local spend scan is incomplete and includes unpriced model usage",
        );
        let attached = crate::budgets::AttachedBudgetsMap::from([(
            (ProviderId::ClaudePro, None),
            crate::budgets::AttachedBudgetRecord {
                windows: Vec::new(),
                account_scoped_windows: Vec::new(),
                attached_withheld: true,
                promoted_or_degraded_from_unconfigured: true,
            },
        )]);
        let stripped = super::strip_superseded_local_budgets(
            build_dashboard(now, vec![core_deg]),
            &super::TierBSlotMap::new(),
            &attached,
        );
        let claude = stripped
            .providers
            .iter()
            .find(|p| p.id == ProviderId::ClaudePro)
            .ok_or("core provider must not be dropped")?;
        assert!(matches!(claude.state, ProviderState::Unconfigured { .. }));
        assert_eq!(claude.source_health, SourceHealth::Missing);
        Ok(())
    }

    #[test]
    fn kimi_slot2_rotation_during_slot1_http_preserves_cny_observation()
    -> Result<(), Box<dyn std::error::Error>> {
        struct RotateSlot2Runner {
            cfg_root: std::path::PathBuf,
            rotated: std::sync::atomic::AtomicBool,
        }
        impl pace_core::CommandRunner for RotateSlot2Runner {
            fn run(
                &self,
                p: &str,
                _a: &[&str],
                _t: u64,
            ) -> Result<pace_core::CommandOutput, pace_core::CommandError> {
                Err(pace_core::CommandError::NotFound(p.to_owned()))
            }
            fn run_with_stdin(
                &self,
                _p: &str,
                _a: &[&str],
                stdin: &str,
                _t: u64,
            ) -> Result<pace_core::CommandOutput, pace_core::CommandError> {
                if !self.rotated.swap(true, std::sync::atomic::Ordering::SeqCst)
                    && let crate::secret_store::AuthIndexLoad::Loaded(mut live) =
                        crate::secret_store::load_auth_index_from_dir(&self.cfg_root.join("pace"))
                {
                    let _ = live.upsert(crate::secret_store::AuthIndexEntry {
                        provider_id: ProviderId::Kimi,
                        account_label: "acct2".to_owned(),
                        region: Some(crate::secret_store::ApiRegion::Cn),
                        key_scope: Some(crate::secret_store::AuthKeyScope::Region),
                        updated_at_unix_secs: 1_765_000_005,
                        revision: 0,
                    });
                    let _ = crate::secret_store::save_auth_index_to_dir(&self.cfg_root, &live);
                }
                let bal = if stdin.contains(crate::moonshot_api::MOONSHOT_CN_BALANCE_URL) {
                    "88.0"
                } else {
                    "12.0"
                };
                let body =
                    format!(r#"{{"code":0,"status":true,"data":{{"available_balance":{bal}}}}}"#);
                Ok(pace_core::CommandOutput {
                    exit_code: 0,
                    stdout: format!("{body}\n{}200\n", crate::http_curl::CURL_HTTP_STATUS_MARKER),
                    stderr: String::new(),
                })
            }
        }
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cfg_root = tmp.path().join(".config");
        let cache_root = tmp.path().join(".cache");
        let mut idx = crate::secret_store::AuthIndex::default();
        for acct in ["acct1", "acct2"] {
            idx.upsert(crate::secret_store::AuthIndexEntry {
                provider_id: ProviderId::Kimi,
                account_label: acct.to_owned(),
                region: Some(crate::secret_store::ApiRegion::Global),
                key_scope: Some(crate::secret_store::AuthKeyScope::Region),
                updated_at_unix_secs: 1_765_000_000,
                revision: 0,
            })?;
        }
        crate::secret_store::save_auth_index_to_dir(&cfg_root, &idx)?;
        let store = crate::tier_b_balance::test_support::MockSecretStore::new();
        store.insert(ProviderId::Kimi, "acct1:global", "fake-ms-a1");
        store.insert(ProviderId::Kimi, "acct2:global", "fake-ms-a2-g");
        store.insert(ProviderId::Kimi, "acct2:cn", "fake-ms-a2-cn");
        let snap = super::probe_live_and_persist(
            &crate::fs_adapter::RealFileSystem::with_home(&home),
            &RotateSlot2Runner {
                cfg_root,
                rotated: std::sync::atomic::AtomicBool::new(false),
            },
            &pace_core::VirtualClock::new(1_765_000_000),
            None,
            None,
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &store,
            },
        );
        let acct2 = snap
            .providers
            .iter()
            .find(|p| {
                p.id == ProviderId::Kimi
                    && p.account_label
                        .as_ref()
                        .map(pace_core::NonEmptyLabel::as_str)
                        == Some("acct2")
            })
            .ok_or("expected rotated acct2 CNY observation preserved")?;
        assert_eq!(acct2.credit_balances[0].currency.as_str(), "CNY");
        assert_eq!(acct2.credit_balances[0].remaining, Some(88.0));
        Ok(())
    }

    #[test]
    fn kimi_global_401_does_not_degrade_cn_200_or_ambient_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cfg_root = tmp.path().join(".config");
        let cache_root = tmp.path().join(".cache");
        let mut idx = crate::secret_store::AuthIndex::default();
        idx.upsert(crate::secret_store::AuthIndexEntry {
            provider_id: ProviderId::Kimi,
            account_label: "work".to_owned(),
            region: Some(crate::secret_store::ApiRegion::Cn),
            key_scope: Some(crate::secret_store::AuthKeyScope::Region),
            updated_at_unix_secs: now,
            revision: 0,
        })?;
        crate::secret_store::save_auth_index_to_dir(&cfg_root, &idx)?;
        let fp_global = crate::http_curl::hash_cred_generation("moonshot", b"fake-global-401");
        crate::tier_b_balance::save_slot_backoff_for_test(
            &cache_root,
            "moonshot-backoff.json",
            "work:global",
            &fp_global,
            now,
            now + 300,
        );
        let store = crate::tier_b_balance::test_support::MockSecretStore::new();
        store.insert(ProviderId::Kimi, "work:cn", "fake-cn-200");
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let cmd = crate::tier_b_balance::test_support::StubCurlRunner::new();
        cmd.on_url(
            crate::moonshot_api::MOONSHOT_CN_BALANCE_URL,
            200,
            r#"{"code":0,"status":true,"data":{"available_balance":66.0}}"#,
        );
        let clock = pace_core::VirtualClock::new(now);
        let snap_path = cache_root.join("pace/last-snapshot.json");
        let snap = super::probe_live_and_persist(
            &fs,
            &cmd,
            &clock,
            Some(snap_path.to_string_lossy().as_ref()),
            None,
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &store,
            },
        );
        let kimi = snap
            .providers
            .iter()
            .find(|p| p.id == ProviderId::Kimi)
            .ok_or("missing kimi CN")?;
        assert!(matches!(kimi.state, ProviderState::Active { .. }));
        assert_eq!(kimi.credit_balances[0].currency.as_str(), "CNY");
        assert!(super::load_cached_snapshot_at(&fs, &cmd, &clock, 600, false).is_some());
        Ok(())
    }

    #[test]
    fn late_401_under_history_lock_degrades_and_blocks_publish_and_history()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cfg_root = tmp.path().join(".config");
        let cache_root = tmp.path().join(".cache");
        let mut idx = crate::secret_store::AuthIndex::default();
        idx.upsert(crate::secret_store::AuthIndexEntry {
            provider_id: ProviderId::OpenRouter,
            account_label: "default".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: now,
            revision: 0,
        })?;
        crate::secret_store::save_auth_index_to_dir(&cfg_root, &idx)?;
        let store = crate::tier_b_balance::test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-late-401");
        let cmd = crate::tier_b_balance::test_support::StubCurlRunner::new();
        cmd.on_url(
            crate::openrouter::OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":20.0,"limit_remaining":10.0,"limit_reset":"daily"}}"#,
        );
        let hook_cache = cache_root.clone();
        crate::history::set_under_history_lock_hook_for_test(move || {
            let fp = crate::http_curl::hash_cred_generation("openrouter", b"fake-or-late-401");
            crate::tier_b_balance::save_slot_backoff_for_test(
                &hook_cache,
                "openrouter-backoff.json",
                "default",
                &fp,
                now,
                now + 300,
            );
        });
        let snap_path = cache_root.join("pace/last-snapshot.json");
        let snap = super::probe_live_and_persist(
            &crate::fs_adapter::RealFileSystem::with_home(&home),
            &cmd,
            &pace_core::VirtualClock::new(now),
            Some(snap_path.to_string_lossy().as_ref()),
            None,
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &store,
            },
        );
        let or = snap
            .providers
            .iter()
            .find(|p| p.id == ProviderId::OpenRouter)
            .ok_or("missing openrouter")?;
        assert!(matches!(or.state, ProviderState::Degraded { .. }));
        assert_eq!(
            or.last_attempt.as_ref().map(|a| a.kind),
            Some(pace_core::RefreshAttemptKind::AuthExpired)
        );
        assert!(!snap_path.exists());
        let hist_path = cache_root.join("pace/allowance-history.json");
        if hist_path.exists() {
            let raw = std::fs::read_to_string(hist_path)?;
            assert!(!raw.contains("openrouter|api|"), "{raw}");
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_ancestor_blocks_history_attach_remove_obs_and_cache_dir()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::TempDir::new()?;
        let real_root = tmp.path().join("real");
        let real_pace = real_root.join("pace");
        std::fs::create_dir_all(&real_pace)?;
        let link_root = tmp.path().join("link_cache");
        std::os::unix::fs::symlink(&real_root, &link_root)?;
        let mk_dash = || {
            build_dashboard(
                1_765_000_000,
                vec![ProviderSnapshot {
                    id: ProviderId::ClaudePro,
                    display_name: NonEmptyLabel::new("Claude").unwrap_or_else(|_| unreachable!()),
                    short_code: NonEmptyLabel::new("Claude").unwrap_or_else(|_| unreachable!()),
                    account_label: Some(
                        NonEmptyLabel::new("default").unwrap_or_else(|_| unreachable!()),
                    ),
                    account_active: None,
                    source_health: SourceHealth::WebSession,
                    detected_path: None,
                    state: ProviderState::Active {
                        plan_label: NonEmptyLabel::new("Pro").unwrap_or_else(|_| unreachable!()),
                        windows: vec![make_quota_window(
                            WindowKind::Rolling5h,
                            None,
                            Ratio::new(0.5).unwrap_or(Ratio::ZERO),
                            Some(Ratio::new(0.5).unwrap_or(Ratio::ZERO)),
                            WindowDuration::ROLLING_5H,
                            Some(1_765_000_000),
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
                }],
            )
        };
        let mut seed = mk_dash();
        crate::history::record_and_attach_allowance_history(&real_root, &mut seed);
        let hist_path = real_pace.join("allowance-history.json");
        let hist_body = std::fs::read_to_string(&hist_path)?;
        let mut real_attach = mk_dash();
        crate::history::attach_allowance_history(&real_root, &mut real_attach);
        assert!(matches!(
            &real_attach.providers[0].state,
            ProviderState::Active { allowance_history, .. } if !allowance_history.is_empty()
        ));
        let mut link_attach = mk_dash();
        crate::history::attach_allowance_history(&link_root, &mut link_attach);
        assert!(matches!(
            &link_attach.providers[0].state,
            ProviderState::Active { allowance_history, .. } if allowance_history.is_empty()
        ));
        assert!(
            crate::history::remove_web_allowance_history(&link_root, ProviderId::ClaudePro)
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(&hist_path)?, hist_body);
        let real_home = tmp.path().join("h_real");
        std::fs::create_dir_all(real_home.join(".cache"))?;
        super::record_observation_in_cache(&real_home.join(".cache"), &seed);
        let obs_id = seed
            .bottleneck
            .as_ref()
            .and_then(|b| b.observation_id.as_ref())
            .ok_or("missing obs_id")?
            .as_str()
            .to_owned();
        let fs_real =
            crate::fs_adapter::RealFileSystem::with_home(real_home.to_string_lossy().as_ref());
        assert!(super::load_retained_observation(&fs_real, &obs_id).is_some());
        let link_home = tmp.path().join("h_link");
        std::fs::create_dir_all(&link_home)?;
        std::os::unix::fs::symlink(real_home.join(".cache"), link_home.join(".cache"))?;
        let fs_link =
            crate::fs_adapter::RealFileSystem::with_home(link_home.to_string_lossy().as_ref());
        assert!(super::load_retained_observation(&fs_link, &obs_id).is_none());
        assert!(super::ensure_real_pace_cache_dir(&link_root).is_none());
        Ok(())
    }

    #[test]
    fn frozen_clock_301s_late_401_under_history_lock_degrades_and_blocks_publish()
    -> Result<(), Box<dyn std::error::Error>> {
        struct ArcClock(std::sync::Arc<std::sync::atomic::AtomicU64>);
        impl pace_core::Clock for ArcClock {
            fn now_unix_secs(&self) -> u64 {
                self.0.load(std::sync::atomic::Ordering::SeqCst)
            }
        }
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cfg_root = tmp.path().join(".config");
        let cache_root = tmp.path().join(".cache");
        let mut idx = crate::secret_store::AuthIndex::default();
        idx.upsert(crate::secret_store::AuthIndexEntry {
            provider_id: ProviderId::OpenRouter,
            account_label: "default".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: now,
            revision: 0,
        })?;
        crate::secret_store::save_auth_index_to_dir(&cfg_root, &idx)?;
        let store = crate::tier_b_balance::test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-frozen-401");
        let cmd = crate::tier_b_balance::test_support::StubCurlRunner::new();
        cmd.on_url(
            crate::openrouter::OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":20.0,"limit_remaining":10.0,"limit_reset":"daily"}}"#,
        );
        let clock = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(now));
        let hook_clock = std::sync::Arc::clone(&clock);
        let hook_cache = cache_root.clone();
        crate::history::set_under_history_lock_hook_for_test(move || {
            let fp = crate::http_curl::hash_cred_generation("openrouter", b"fake-or-frozen-401");
            crate::tier_b_balance::save_slot_backoff_for_test(
                &hook_cache,
                "openrouter-backoff.json",
                "default",
                &fp,
                now + 301,
                now + 601,
            );
            hook_clock.store(now + 302, std::sync::atomic::Ordering::SeqCst);
        });
        let snap_path = cache_root.join("pace/last-snapshot.json");
        let snap = super::probe_live_and_persist(
            &crate::fs_adapter::RealFileSystem::with_home(&home),
            &cmd,
            &ArcClock(clock),
            Some(snap_path.to_string_lossy().as_ref()),
            None,
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &store,
            },
        );
        let or = snap
            .providers
            .iter()
            .find(|p| p.id == ProviderId::OpenRouter)
            .ok_or("missing openrouter")?;
        assert!(matches!(or.state, ProviderState::Degraded { .. }));
        assert!(!snap_path.exists());
        Ok(())
    }

    #[test]
    fn same_second_key_rotation_ambient_cache_checks_exact_generation()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cfg_root = tmp.path().join(".config");
        let cache_root = tmp.path().join(".cache");
        let mut idx = crate::secret_store::AuthIndex::default();
        idx.upsert(crate::secret_store::AuthIndexEntry {
            provider_id: ProviderId::OpenRouter,
            account_label: "default".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: now,
            revision: 0,
        })?;
        crate::secret_store::save_auth_index_to_dir(&cfg_root, &idx)?;
        // Old key 401 written in the exact same UNIX second as the replacement key's 200.
        let old_fp = crate::http_curl::hash_cred_generation("openrouter", b"fake-or-old-gen");
        crate::tier_b_balance::save_slot_backoff_for_test(
            &cache_root,
            "openrouter-backoff.json",
            "default",
            &old_fp,
            now,
            now + 300,
        );
        let store = crate::tier_b_balance::test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-new-gen");
        let cmd = crate::tier_b_balance::test_support::StubCurlRunner::new();
        cmd.on_url(
            crate::openrouter::OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":20.0,"limit_remaining":10.0,"limit_reset":"daily"}}"#,
        );
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let clock = pace_core::VirtualClock::new(now);
        let snap_path = cache_root.join("pace/last-snapshot.json");
        let _ = super::probe_live_and_persist(
            &fs,
            &cmd,
            &clock,
            Some(snap_path.to_string_lossy().as_ref()),
            None,
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &store,
            },
        );
        assert!(super::load_cached_snapshot_at(&fs, &cmd, &clock, 600, false).is_some());
        // Matching-generation 401 IS rejected.
        let new_fp = crate::http_curl::hash_cred_generation("openrouter", b"fake-or-new-gen");
        crate::tier_b_balance::save_slot_backoff_for_test(
            &cache_root,
            "openrouter-backoff.json",
            "default",
            &new_fp,
            now,
            now + 300,
        );
        assert!(super::load_cached_snapshot_at(&fs, &cmd, &clock, 600, false).is_none());
        Ok(())
    }

    #[test]
    fn late_auth_delete_and_budget_change_under_history_lock_reconcile_returned_dashboard()
    -> Result<(), Box<dyn std::error::Error>> {
        use pace_core::{BudgetConfig, BudgetPeriod, BudgetRule, UsdAmount};
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cfg_root = tmp.path().join(".config");
        let cache_root = tmp.path().join(".cache");
        let kimi_sess = tmp.path().join(".kimi/sessions/proj/s1");
        std::fs::create_dir_all(&kimi_sess)?;
        std::fs::write(
            kimi_sess.join("wire.jsonl"),
            r#"{"timestamp":1765000000,"type":"StatusUpdate","message_id":"m1","model":"kimi-k2","token_usage":{"input_other":1000,"output":500,"input_cache_read":0,"input_cache_creation":0}}"#,
        )?;
        let mut idx = crate::secret_store::AuthIndex::default();
        idx.upsert(crate::secret_store::AuthIndexEntry {
            provider_id: ProviderId::OpenRouter,
            account_label: "default".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: now,
            revision: 0,
        })?;
        crate::secret_store::save_auth_index_to_dir(&cfg_root, &idx)?;
        let mut bcfg = BudgetConfig::default();
        bcfg.upsert(BudgetRule::new(
            ProviderId::Kimi,
            None,
            BudgetPeriod::Monthly,
            UsdAmount::new(10.0)?,
        )?)?;
        crate::budgets::save_budgets_to_dir(&cfg_root, &bcfg)?;
        let store = crate::tier_b_balance::test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-late-del");
        let cmd = crate::tier_b_balance::test_support::StubCurlRunner::new();
        cmd.on_url(
            crate::openrouter::OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":10.0,"limit_remaining":0.0,"limit_reset":"daily"}}"#,
        );
        let hook_cfg = cfg_root;
        crate::history::set_under_history_lock_hook_for_test(move || {
            let _ = std::fs::remove_file(hook_cfg.join("pace/auth-index.json"));
            let mut next = BudgetConfig::default();
            if let Ok(lim) = UsdAmount::new(25.0)
                && let Ok(rule) =
                    BudgetRule::new(ProviderId::Kimi, None, BudgetPeriod::Monthly, lim)
            {
                let _ = next.upsert(rule);
            }
            let _ = crate::budgets::save_budgets_to_dir(&hook_cfg, &next);
        });
        let snap_path = cache_root.join("pace/last-snapshot.json");
        let snap = super::probe_live_and_persist(
            &crate::fs_adapter::RealFileSystem::with_home(&home),
            &cmd,
            &pace_core::VirtualClock::new(now),
            Some(snap_path.to_string_lossy().as_ref()),
            None,
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &store,
            },
        );
        assert!(
            snap.providers
                .iter()
                .all(|p| p.id != ProviderId::OpenRouter)
        );
        let kimi = snap
            .providers
            .iter()
            .find(|p| p.id == ProviderId::Kimi)
            .ok_or("kimi restored")?;
        assert!(matches!(kimi.state, ProviderState::Unconfigured { .. }));
        assert_eq!(kimi.source_health, SourceHealth::DetectedNoApi);
        assert_eq!(
            kimi.quota_model,
            Some(pace_core::QuotaModel::LocalSessionOnly)
        );
        assert!(!snap_path.exists());
        assert!(!cache_root.join("pace/allowance-history.json").exists());
        assert!(!cache_root.join("pace/observations.json").exists());
        Ok(())
    }

    #[test]
    fn cached_exhausted_ranking_evaluates_against_eval_now_keeping_capture_anchor()
    -> Result<(), Box<dyn std::error::Error>> {
        let t0 = 1_765_000_000_u64;
        let or_win = make_quota_window(
            WindowKind::Balance,
            Some(NonEmptyLabel::new("Key limit")?),
            Ratio::ONE,
            None,
            WindowDuration::MONTHLY_30D,
            Some(t0),
            None,
            None,
        )
        .with_resets_at(Some(t0 + 120));
        let cl_win = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::ONE,
            Some(Ratio::new(0.5)?),
            WindowDuration::ROLLING_5H,
            Some(t0),
            None,
            None,
        )
        .with_resets_at(Some(t0 + 150));
        let snap = build_dashboard(
            t0,
            vec![
                ProviderSnapshot {
                    id: ProviderId::OpenRouter,
                    display_name: NonEmptyLabel::new("OpenRouter")?,
                    short_code: NonEmptyLabel::new("OpenRouter")?,
                    account_label: Some(NonEmptyLabel::new("default")?),
                    account_active: None,
                    source_health: SourceHealth::LiveApi,
                    detected_path: None,
                    state: ProviderState::Active {
                        plan_label: NonEmptyLabel::new("OpenRouter")?,
                        windows: vec![or_win],
                        sparkline: Vec::new(),
                        allowance_history: Vec::new(),
                        top_attribution: None,
                    },
                    last_attempt: None,
                    reset_tokens: None,
                    quota_model: Some(pace_core::QuotaModel::CreditBalance),
                    credit_balances: Vec::new(),
                },
                ProviderSnapshot {
                    id: ProviderId::ClaudePro,
                    display_name: NonEmptyLabel::new("Claude")?,
                    short_code: NonEmptyLabel::new("Claude")?,
                    account_label: Some(NonEmptyLabel::new("default")?),
                    account_active: None,
                    source_health: SourceHealth::LiveApi,
                    detected_path: None,
                    state: ProviderState::Active {
                        plan_label: NonEmptyLabel::new("Pro")?,
                        windows: vec![cl_win],
                        sparkline: Vec::new(),
                        allowance_history: Vec::new(),
                        top_attribution: None,
                    },
                    last_attempt: None,
                    reset_tokens: None,
                    quota_model: None,
                    credit_balances: Vec::new(),
                },
            ],
        );
        let cl_orig_id = snap
            .bottleneck
            .as_ref()
            .and_then(|b| b.observation_id.clone());
        let adv = super::advance_cached_snapshot(snap, t0 + 60);
        let b = adv.bottleneck.as_ref().ok_or("missing bottleneck")?;
        assert_eq!(b.provider_id, ProviderId::ClaudePro);
        assert_eq!(b.observation_id, cl_orig_id);
        assert_eq!(adv.captured_at_unix_secs, t0);
        assert_eq!(adv.evaluated_at_unix_secs, Some(t0 + 60));
        Ok(())
    }

    #[test]
    fn late_401_and_delete_preserve_configured_active_account_selection()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cfg_root = tmp.path().join(".config");
        let cache_root = tmp.path().join(".cache");
        let mut idx = crate::secret_store::AuthIndex::default();
        for acct in ["a", "b"] {
            idx.upsert(crate::secret_store::AuthIndexEntry {
                provider_id: ProviderId::OpenRouter,
                account_label: acct.to_owned(),
                region: None,
                key_scope: None,
                updated_at_unix_secs: now,
                revision: 0,
            })?;
        }
        crate::secret_store::save_auth_index_to_dir(&cfg_root, &idx)?;
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let mk_active = |acct: &str, active: bool| ProviderSnapshot {
            id: ProviderId::OpenRouter,
            display_name: NonEmptyLabel::new("OpenRouter").unwrap_or_else(|_| unreachable!()),
            short_code: NonEmptyLabel::new("OpenRouter").unwrap_or_else(|_| unreachable!()),
            account_label: Some(NonEmptyLabel::new(acct).unwrap_or_else(|_| unreachable!())),
            account_active: Some(active),
            source_health: SourceHealth::LiveApi,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("OpenRouter").unwrap_or_else(|_| unreachable!()),
                windows: Vec::new(),
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: Some(pace_core::QuotaModel::CreditBalance),
            credit_balances: pace_core::CreditBalanceEntry::new(
                "USD",
                Some(5.0),
                None,
                None,
                None,
                Some(now),
            )
            .into_iter()
            .collect(),
        };
        let mut probed = super::TierBSlotMap::new();
        let fp_a = crate::http_curl::hash_cred_generation("openrouter", b"fake-a");
        let mk_slot = |acct: &str, rev: u64, fp: &str| super::TierBProbedSlot {
            provider: ProviderId::OpenRouter,
            account_label: acct.to_owned(),
            region: None,
            key_scope: None,
            revision: rev,
            cred_fingerprint: Some(fp.to_owned()),
            slot_epoch: Some(0),
            balance_observed_at: None,
            balance_publish_seq: None,
            pre_unauth_seq: None,
            pre_publish_floor: 0,
            pre_slot_publish_seq: None,
            aborted_mid_sweep: false,
        };
        probed.insert(
            (ProviderId::OpenRouter, "a".to_owned()),
            mk_slot("a", 1, &fp_a),
        );
        probed.insert(
            (ProviderId::OpenRouter, "b".to_owned()),
            mk_slot("b", 2, "fp-b"),
        );
        crate::tier_b_balance::save_slot_backoff_for_test(
            &cache_root,
            "openrouter-backoff.json",
            "a",
            &fp_a,
            now,
            now + 300,
        );
        let (reconciled, conflict) = super::apply_active_unauth_conflicts(
            &fs,
            build_dashboard(now, vec![mk_active("a", true), mk_active("b", false)]),
            &probed,
            now,
            false,
        );
        assert!(conflict);
        assert_eq!(reconciled.providers[0].account_active, Some(false));
        assert_eq!(reconciled.providers[1].account_active, Some(true));
        Ok(())
    }

    #[test]
    fn mid_sweep_delete_keeps_degraded_configured_sibling_active()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cfg_root = tmp.path().join(".config");
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let mk_active = |acct: &str, active: bool| ProviderSnapshot {
            id: ProviderId::OpenRouter,
            display_name: NonEmptyLabel::new("OpenRouter").unwrap_or_else(|_| unreachable!()),
            short_code: NonEmptyLabel::new("OpenRouter").unwrap_or_else(|_| unreachable!()),
            account_label: Some(NonEmptyLabel::new(acct).unwrap_or_else(|_| unreachable!())),
            account_active: Some(active),
            source_health: SourceHealth::LiveApi,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("OpenRouter").unwrap_or_else(|_| unreachable!()),
                windows: Vec::new(),
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: Some(pace_core::QuotaModel::CreditBalance),
            credit_balances: Vec::new(),
        };
        let mut idx_b = crate::secret_store::AuthIndex::default();
        idx_b.upsert(crate::secret_store::AuthIndexEntry {
            provider_id: ProviderId::OpenRouter,
            account_label: "b".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: now,
            revision: 0,
        })?;
        crate::secret_store::save_auth_index_to_dir(&cfg_root, &idx_b)?;
        let mut deg_b = super::make_degraded(ProviderId::OpenRouter, None, "err");
        deg_b.account_label = Some(NonEmptyLabel::new("b")?);
        let mut slot_b = super::TierBSlotMap::new();
        slot_b.insert(
            (ProviderId::OpenRouter, "a".to_owned()),
            super::TierBProbedSlot {
                provider: ProviderId::OpenRouter,
                account_label: "a".to_owned(),
                region: None,
                key_scope: None,
                revision: 1,
                cred_fingerprint: Some("fp-a".to_owned()),
                slot_epoch: Some(0),
                balance_observed_at: None,
                balance_publish_seq: None,
                pre_unauth_seq: None,
                pre_publish_floor: 0,
                pre_slot_publish_seq: None,
                aborted_mid_sweep: false,
            },
        );
        slot_b.insert(
            (ProviderId::OpenRouter, "b".to_owned()),
            super::TierBProbedSlot {
                provider: ProviderId::OpenRouter,
                account_label: "b".to_owned(),
                region: None,
                key_scope: None,
                revision: 1,
                cred_fingerprint: Some("fp-b".to_owned()),
                slot_epoch: Some(0),
                balance_observed_at: None,
                balance_publish_seq: None,
                pre_unauth_seq: None,
                pre_publish_floor: 0,
                pre_slot_publish_seq: None,
                aborted_mid_sweep: false,
            },
        );
        let pruned = super::prune_changed_tier_b_slots(
            &fs,
            build_dashboard(
                now,
                vec![mk_active("a", true), deg_b, mk_active("c", false)],
            ),
            &slot_b,
        );
        let b_out = pruned
            .providers
            .iter()
            .find(|p| p.account_label.as_ref().map(NonEmptyLabel::as_str) == Some("b"))
            .ok_or("missing b")?;
        let c_out = pruned
            .providers
            .iter()
            .find(|p| p.account_label.as_ref().map(NonEmptyLabel::as_str) == Some("c"))
            .ok_or("missing c")?;
        assert_eq!(b_out.account_active, Some(true));
        assert_eq!(c_out.account_active, Some(false));
        Ok(())
    }

    #[test]
    fn kimi_slot2_rotation_with_missing_cn_secret_keeps_degraded_slot()
    -> Result<(), Box<dyn std::error::Error>> {
        struct RotateOnlyRunner {
            cfg_root: std::path::PathBuf,
            rotated: std::sync::atomic::AtomicBool,
        }
        impl pace_core::CommandRunner for RotateOnlyRunner {
            fn run(
                &self,
                p: &str,
                _a: &[&str],
                _t: u64,
            ) -> Result<pace_core::CommandOutput, pace_core::CommandError> {
                Err(pace_core::CommandError::NotFound(p.to_owned()))
            }
            fn run_with_stdin(
                &self,
                _p: &str,
                _a: &[&str],
                _s: &str,
                _t: u64,
            ) -> Result<pace_core::CommandOutput, pace_core::CommandError> {
                if !self.rotated.swap(true, std::sync::atomic::Ordering::SeqCst)
                    && let crate::secret_store::AuthIndexLoad::Loaded(mut live) =
                        crate::secret_store::load_auth_index_from_dir(&self.cfg_root.join("pace"))
                {
                    let _ = live.upsert(crate::secret_store::AuthIndexEntry {
                        provider_id: ProviderId::Kimi,
                        account_label: "acct2".to_owned(),
                        region: Some(crate::secret_store::ApiRegion::Cn),
                        key_scope: Some(crate::secret_store::AuthKeyScope::Region),
                        updated_at_unix_secs: 1_765_000_005,
                        revision: 0,
                    });
                    let _ = crate::secret_store::save_auth_index_to_dir(&self.cfg_root, &live);
                }
                let body = r#"{"code":0,"status":true,"data":{"available_balance":12.0}}"#;
                Ok(pace_core::CommandOutput {
                    exit_code: 0,
                    stdout: format!("{body}\n{}200\n", crate::http_curl::CURL_HTTP_STATUS_MARKER),
                    stderr: String::new(),
                })
            }
        }
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cfg_root = tmp.path().join(".config");
        let cache_root = tmp.path().join(".cache");
        let mut idx = crate::secret_store::AuthIndex::default();
        for acct in ["acct1", "acct2"] {
            idx.upsert(crate::secret_store::AuthIndexEntry {
                provider_id: ProviderId::Kimi,
                account_label: acct.to_owned(),
                region: Some(crate::secret_store::ApiRegion::Global),
                key_scope: Some(crate::secret_store::AuthKeyScope::Region),
                updated_at_unix_secs: 1_765_000_000,
                revision: 0,
            })?;
        }
        crate::secret_store::save_auth_index_to_dir(&cfg_root, &idx)?;
        let store = crate::tier_b_balance::test_support::MockSecretStore::new();
        store.insert(ProviderId::Kimi, "acct1:global", "fake-ms-a1");
        store.insert(ProviderId::Kimi, "acct2:global", "fake-ms-a2-g");
        // No acct2:cn secret present -> degraded CN error must survive mid-sweep pruning.
        let snap = super::probe_live_and_persist(
            &crate::fs_adapter::RealFileSystem::with_home(&home),
            &RotateOnlyRunner {
                cfg_root,
                rotated: std::sync::atomic::AtomicBool::new(false),
            },
            &pace_core::VirtualClock::new(1_765_000_000),
            None,
            None,
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &store,
            },
        );
        let acct2 = snap
            .providers
            .iter()
            .find(|p| {
                p.id == ProviderId::Kimi
                    && p.account_label.as_ref().map(NonEmptyLabel::as_str) == Some("acct2")
            })
            .ok_or("degraded rotated acct2 CN slot must survive pruning")?;
        assert!(matches!(acct2.state, ProviderState::Degraded { .. }));
        Ok(())
    }

    #[test]
    fn mid_sweep_budget_mutation_preserves_openrouter_and_restores_kimi_and_core()
    -> Result<(), Box<dyn std::error::Error>> {
        use pace_core::{BudgetConfig, BudgetPeriod, BudgetRule, UsdAmount};
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cfg_root = tmp.path().join(".config");
        let cache_root = tmp.path().join(".cache");
        std::fs::create_dir_all(cache_root.join("pace"))?;
        std::fs::write(
            cache_root.join("pace/usage.json"),
            r#"{"providers":{"openrouter":{"observed_at_unix":1765000000,"plan":"OpenRouter","windows":[{"kind":"daily_api","pool_label":"Daily budget","used_ratio":0.2,"budget_usd":10.0,"observed_at_unix":1765000000}]}}}"#,
        )?;
        let kimi_sess = tmp.path().join(".kimi/sessions/proj/s1");
        std::fs::create_dir_all(&kimi_sess)?;
        std::fs::write(
            kimi_sess.join("wire.jsonl"),
            r#"{"timestamp":1765000000,"type":"StatusUpdate","message_id":"m1","model":"kimi-k2","token_usage":{"input_other":1000,"output":500,"input_cache_read":0,"input_cache_creation":0}}"#,
        )?;
        let mut bcfg = BudgetConfig::default();
        bcfg.upsert(BudgetRule::new(
            ProviderId::Kimi,
            None,
            BudgetPeriod::Monthly,
            UsdAmount::new(10.0)?,
        )?)?;
        bcfg.upsert(BudgetRule::new(
            ProviderId::ClaudePro,
            None,
            BudgetPeriod::Monthly,
            UsdAmount::new(10.0)?,
        )?)?;
        crate::budgets::save_budgets_to_dir(&cfg_root, &bcfg)?;
        let hook_cfg = cfg_root;
        crate::history::set_under_history_lock_hook_for_test(move || {
            let mut next = BudgetConfig::default();
            if let Ok(lim) = UsdAmount::new(30.0)
                && let Ok(rule) =
                    BudgetRule::new(ProviderId::Kimi, None, BudgetPeriod::Monthly, lim)
            {
                let _ = next.upsert(rule);
            }
            let _ = crate::budgets::save_budgets_to_dir(&hook_cfg, &next);
        });
        let snap = super::probe_live_and_persist(
            &crate::fs_adapter::RealFileSystem::with_home(&home),
            &crate::tier_b_balance::test_support::StubCurlRunner::new(),
            &pace_core::VirtualClock::new(now),
            None,
            None,
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &crate::secret_store::NullSecretStore,
            },
        );
        let or = snap
            .providers
            .iter()
            .find(|p| p.id == ProviderId::OpenRouter)
            .ok_or("openrouter usage.json window must stay intact")?;
        assert!(
            matches!(
                &or.state,
                ProviderState::Active { windows, .. } if windows.len() == 1
            ),
            "unexpected openrouter state: {or:?}"
        );
        let kimi = snap
            .providers
            .iter()
            .find(|p| p.id == ProviderId::Kimi)
            .ok_or("local kimi must restore to DetectedNoApi")?;
        assert!(matches!(kimi.state, ProviderState::Unconfigured { .. }));
        assert_eq!(kimi.source_health, SourceHealth::DetectedNoApi);
        assert_eq!(
            kimi.quota_model,
            Some(pace_core::QuotaModel::LocalSessionOnly)
        );
        let claude = snap
            .providers
            .iter()
            .find(|p| p.id == ProviderId::ClaudePro)
            .ok_or("core ClaudePro must remain present")?;
        assert!(matches!(claude.state, ProviderState::Unconfigured { .. }));
        Ok(())
    }

    #[test]
    fn deepseek_empty_balance_500_grace_keeps_api_history_scope()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cfg_root = tmp.path().join(".config");
        let cache_root = tmp.path().join(".cache");
        let mut idx = crate::secret_store::AuthIndex::default();
        idx.upsert(crate::secret_store::AuthIndexEntry {
            provider_id: ProviderId::DeepSeek,
            account_label: "default".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: 1_765_000_000,
            revision: 0,
        })?;
        crate::secret_store::save_auth_index_to_dir(&cfg_root, &idx)?;
        let store = crate::tier_b_balance::test_support::MockSecretStore::new();
        store.insert(ProviderId::DeepSeek, "default", "fake-ds-empty-500");
        let cmd = crate::tier_b_balance::test_support::StubCurlRunner::new();
        cmd.on_url(
            crate::deepseek::DEEPSEEK_BALANCE_URL,
            200,
            r#"{"is_available":false,"balance_infos":[]}"#,
        );
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let opts = super::LiveProbeOpts {
            persist_cache_root: Some(&cache_root),
            allow_macos_keychain: false,
            force_live: true,
            budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
            secret_store: &store,
        };
        let _ = super::probe_live_and_persist(
            &fs,
            &cmd,
            &pace_core::VirtualClock::new(1_765_000_000),
            None,
            None,
            &opts,
        );
        cmd.on_url(crate::deepseek::DEEPSEEK_BALANCE_URL, 500, "boom");
        let s500 = super::probe_live_and_persist(
            &fs,
            &cmd,
            &pace_core::VirtualClock::new(1_765_000_060),
            None,
            None,
            &opts,
        );
        let ds500 = s500
            .providers
            .iter()
            .find(|p| p.id == ProviderId::DeepSeek)
            .ok_or("missing deepseek on 500")?;
        assert_eq!(ds500.source_health, SourceHealth::SnapshotCache);
        assert!(matches!(
            &ds500.state,
            ProviderState::Active { allowance_history, .. } if !allowance_history.is_empty()
        ));
        let hist_raw = std::fs::read_to_string(cache_root.join("pace/allowance-history.json"))?;
        assert!(hist_raw.contains("deepseek|api|"), "{hist_raw}");
        assert!(!hist_raw.contains("deepseek|local|"), "{hist_raw}");
        Ok(())
    }

    #[test]
    fn degraded_configured_tier_b_stays_active_over_usage_json_across_probe_and_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        fn find_slot<'a>(
            s: &'a pace_core::DashboardSnapshot,
            acct: &str,
        ) -> Option<&'a ProviderSnapshot> {
            s.providers.iter().find(|p| {
                p.id == ProviderId::OpenRouter
                    && p.account_label.as_ref().map(NonEmptyLabel::as_str) == Some(acct)
            })
        }
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cfg_root = tmp.path().join(".config");
        let cache_root = tmp.path().join(".cache");
        std::fs::create_dir_all(cache_root.join("pace"))?;
        std::fs::write(
            cache_root.join("pace/usage.json"),
            r#"{"providers":{"openrouter":{"observed_at_unix":1765000000,"plan_label":"OpenRouter","accounts":[{"account_label":"c","active":true,"windows":[{"kind":"daily_api","pool_label":"Daily","used_ratio":0.2,"observed_at_unix":1765000000}]}]}}}"#,
        )?;
        let mut idx = crate::secret_store::AuthIndex::default();
        idx.upsert(crate::secret_store::AuthIndexEntry {
            provider_id: ProviderId::OpenRouter,
            account_label: "a".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: now,
            revision: 0,
        })?;
        crate::secret_store::save_auth_index_to_dir(&cfg_root, &idx)?;
        let store = crate::tier_b_balance::test_support::MockSecretStore::new();
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let snap = super::probe_live_and_persist(
            &fs,
            &crate::tier_b_balance::test_support::StubCurlRunner::new(),
            &pace_core::VirtualClock::new(now),
            None,
            None,
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &store,
            },
        );
        let a = find_slot(&snap, "a").ok_or("missing slot a")?;
        let c = find_slot(&snap, "c").ok_or("missing slot c")?;
        assert!(matches!(a.state, ProviderState::Degraded { .. }));
        assert!(matches!(c.state, ProviderState::Active { .. }));
        assert_eq!(a.account_active, Some(true));
        assert_eq!(c.account_active, Some(false));
        let adv = super::advance_cached_snapshot(snap, now + 60);
        assert_eq!(
            find_slot(&adv, "a").and_then(|p| p.account_active),
            Some(true)
        );
        assert_eq!(
            find_slot(&adv, "c").and_then(|p| p.account_active),
            Some(false)
        );
        Ok(())
    }

    #[test]
    fn late_budget_strip_clears_budget_history_from_remaining_window()
    -> Result<(), Box<dyn std::error::Error>> {
        use pace_core::{BudgetConfig, BudgetPeriod, BudgetRule, UsdAmount};
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cfg_root = tmp.path().join(".config");
        let cache_root = tmp.path().join(".cache");
        std::fs::create_dir_all(cache_root.join("pace"))?;
        std::fs::write(
            cache_root.join("pace/usage.json"),
            r#"{"providers":{"kimi":{"observed_at_unix":1764999940,"plan_label":"Kimi","windows":[{"kind":"monthly","used_ratio":0.2,"elapsed_ratio":0.3,"observed_at_unix":1764999940}]}}}"#,
        )?;
        let kimi_sess = tmp.path().join(".kimi/sessions/proj/s1");
        std::fs::create_dir_all(&kimi_sess)?;
        std::fs::write(
            kimi_sess.join("wire.jsonl"),
            r#"{"timestamp":1764999940,"type":"StatusUpdate","message_id":"m1","model":"kimi-k2","token_usage":{"input_other":1000,"output":500,"input_cache_read":0,"input_cache_creation":0}}"#,
        )?;
        let mut bcfg = BudgetConfig::default();
        bcfg.upsert(BudgetRule::new(
            ProviderId::Kimi,
            None,
            BudgetPeriod::Daily,
            UsdAmount::new(10.0)?,
        )?)?;
        crate::budgets::save_budgets_to_dir(&cfg_root, &bcfg)?;
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let cmd = crate::tier_b_balance::test_support::StubCurlRunner::new();
        let opts = super::LiveProbeOpts {
            persist_cache_root: Some(&cache_root),
            allow_macos_keychain: false,
            force_live: true,
            budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
            secret_store: &crate::secret_store::NullSecretStore,
        };
        let seed_snap = super::probe_live_and_persist(
            &fs,
            &cmd,
            &pace_core::VirtualClock::new(now - 60),
            None,
            None,
            &opts,
        );
        let seed_kimi = seed_snap
            .providers
            .iter()
            .find(|p| p.id == ProviderId::Kimi)
            .ok_or("missing seeded kimi")?;
        assert!(matches!(
            &seed_kimi.state,
            ProviderState::Active { windows, allowance_history, .. }
                if windows.len() == 2
                    && !allowance_history.is_empty()
                    && allowance_history
                        .iter()
                        .all(|pt| pt.window_kind == Some(WindowKind::DailyApi))
        ));
        let hook_cfg = cfg_root;
        crate::history::set_under_history_lock_hook_for_test(move || {
            let _ = crate::budgets::save_budgets_to_dir(&hook_cfg, &BudgetConfig::default());
        });
        let snap = super::probe_live_and_persist(
            &fs,
            &cmd,
            &pace_core::VirtualClock::new(now),
            None,
            None,
            &opts,
        );
        let kimi = snap
            .providers
            .iter()
            .find(|p| p.id == ProviderId::Kimi)
            .ok_or("missing kimi")?;
        assert!(matches!(
            &kimi.state,
            ProviderState::Active { windows, allowance_history, .. }
                if windows.len() == 1
                    && windows[0].kind == WindowKind::Monthly
                    && !allowance_history.is_empty()
                    && allowance_history
                        .iter()
                        .all(|pt| pt.window_kind == Some(WindowKind::Monthly))
        ));
        Ok(())
    }

    #[test]
    fn kimi_usage_json_daily_budget_survives_unrelated_claude_budget_mutation()
    -> Result<(), Box<dyn std::error::Error>> {
        use pace_core::{BudgetConfig, BudgetPeriod, BudgetRule, UsdAmount};
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cfg_root = tmp.path().join(".config");
        let cache_root = tmp.path().join(".cache");
        std::fs::create_dir_all(cache_root.join("pace"))?;
        std::fs::write(
            cache_root.join("pace/usage.json"),
            r#"{"providers":{"kimi":{"observed_at_unix":1765000000,"plan_label":"Kimi","windows":[{"kind":"daily_api","pool_label":"Daily budget","used_ratio":1.0,"budget_usd":10.0,"observed_at_unix":1765000000}]}}}"#,
        )?;
        let mut bcfg = BudgetConfig::default();
        bcfg.upsert(BudgetRule::new(
            ProviderId::ClaudePro,
            None,
            BudgetPeriod::Monthly,
            UsdAmount::new(10.0)?,
        )?)?;
        crate::budgets::save_budgets_to_dir(&cfg_root, &bcfg)?;
        let hook_cfg = cfg_root;
        crate::history::set_under_history_lock_hook_for_test(move || {
            let _ = crate::budgets::save_budgets_to_dir(&hook_cfg, &BudgetConfig::default());
        });
        let snap = super::probe_live_and_persist(
            &crate::fs_adapter::RealFileSystem::with_home(&home),
            &crate::tier_b_balance::test_support::StubCurlRunner::new(),
            &pace_core::VirtualClock::new(now),
            None,
            None,
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &crate::secret_store::NullSecretStore,
            },
        );
        let kimi = snap
            .providers
            .iter()
            .find(|p| p.id == ProviderId::Kimi)
            .ok_or("imported kimi exhausted window must survive unrelated claude budget edit")?;
        assert!(matches!(
            &kimi.state,
            ProviderState::Active { windows, .. } if windows.len() == 1
        ));
        let hist_raw = std::fs::read_to_string(cache_root.join("pace/allowance-history.json"))?;
        assert!(
            hist_raw.contains("kimi|local|daily_api|") && hist_raw.contains("Daily budget"),
            "imported kimi window history must not be skipped on unrelated claude budget edit: {hist_raw}"
        );
        Ok(())
    }

    #[test]
    fn ambient_expiry_promotes_degraded_configured_slot_over_usage_json()
    -> Result<(), Box<dyn std::error::Error>> {
        let t0 = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cfg_root = tmp.path().join(".config");
        let cache_root = tmp.path().join(".cache");
        std::fs::create_dir_all(cache_root.join("pace"))?;
        std::fs::write(
            cache_root.join("pace/usage.json"),
            r#"{"providers":{"openrouter":{"observed_at_unix":1765000000,"plan_label":"OpenRouter","accounts":[{"account_label":"c","active":true,"windows":[{"kind":"daily_api","pool_label":"Daily","used_ratio":0.2,"observed_at_unix":1765000000,"resets_at_unix":1765003600}]}]}}}"#,
        )?;
        let mut idx = crate::secret_store::AuthIndex::default();
        for acct in ["a", "b"] {
            idx.upsert(crate::secret_store::AuthIndexEntry {
                provider_id: ProviderId::OpenRouter,
                account_label: acct.to_owned(),
                region: None,
                key_scope: None,
                updated_at_unix_secs: t0,
                revision: 0,
            })?;
        }
        crate::secret_store::save_auth_index_to_dir(&cfg_root, &idx)?;
        let store = crate::tier_b_balance::test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "a", "fake-or-a");
        let cmd = crate::tier_b_balance::test_support::StubCurlRunner::new();
        cmd.on_url(
            crate::openrouter::OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":20.0,"limit_remaining":10.0,"limit_reset":"daily"}}"#,
        );
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let snap_path = cache_root.join("pace/last-snapshot.json");
        let mut warm = super::probe_live_and_persist(
            &fs,
            &cmd,
            &pace_core::VirtualClock::new(t0),
            Some(snap_path.to_string_lossy().as_ref()),
            None,
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &store,
            },
        );
        // Set A's reset to T+10 and persist warm snapshot so ambient probe at T+11 expires A.
        if let Some(a) = warm.providers.iter_mut().find(|p| {
            p.id == ProviderId::OpenRouter
                && p.account_label.as_ref().map(NonEmptyLabel::as_str) == Some("a")
        }) && let ProviderState::Active { windows, .. } = &mut a.state
            && let Some(w) = windows.first_mut()
        {
            w.resets_at_unix_secs = Some(t0 + 10);
            w.resets_in_secs = Some(10);
        }
        let prev_gens = super::read_existing_cached_snapshot(snap_path.to_string_lossy().as_ref())
            .map_or_default(|c| c.tier_b_slot_gens);
        super::persist_cached_snapshot_file(
            snap_path.to_string_lossy().as_ref(),
            &warm,
            super::SnapshotCacheMeta {
                claude_auth: crate::claude_pro::ClaudeSnapshotAuth::NonOauth,
                web_state_fingerprint: crate::web_telemetry::web_telemetry_state_fingerprint(&fs),
                budgets_fingerprint: crate::budgets::budgets_state_fingerprint(&fs),
                plugins_fingerprint: None,
                auth_index_fingerprint: crate::secret_store::auth_index_state_fingerprint(&fs),
                tier_b_slot_gens: prev_gens,
            },
        );
        let amb = super::probe_system_ambient_with(
            &fs,
            &cmd,
            &pace_core::VirtualClock::new(t0 + 11),
            super::AmbientProbeOpts {
                warm_ttl_secs: 60,
                stale_max_age_secs: 600,
                refresh_cooldown_secs: 60,
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                allow_background_refresh: false,
                sweep_orphans_on_cold_miss: false,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &store,
            },
            || false,
        );
        let find_active = |s: &pace_core::DashboardSnapshot, acct: &str| {
            s.providers
                .iter()
                .find(|p| p.account_label.as_ref().map(NonEmptyLabel::as_str) == Some(acct))
                .and_then(|p| p.account_active)
        };
        assert_eq!(find_active(&amb.snapshot, "a"), None);
        assert_eq!(find_active(&amb.snapshot, "b"), Some(true));
        assert_eq!(find_active(&amb.snapshot, "c"), Some(false));
        Ok(())
    }

    #[test]
    fn unrelated_budget_mutation_still_records_surviving_openrouter_warning()
    -> Result<(), Box<dyn std::error::Error>> {
        use pace_core::{BudgetConfig, BudgetPeriod, BudgetRule, UsdAmount};
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cfg_root = tmp.path().join(".config");
        let cache_root = tmp.path().join(".cache");
        let mut idx = crate::secret_store::AuthIndex::default();
        idx.upsert(crate::secret_store::AuthIndexEntry {
            provider_id: ProviderId::OpenRouter,
            account_label: "default".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: now,
            revision: 0,
        })?;
        crate::secret_store::save_auth_index_to_dir(&cfg_root, &idx)?;
        let mut bcfg = BudgetConfig::default();
        bcfg.upsert(BudgetRule::new(
            ProviderId::ClaudePro,
            None,
            BudgetPeriod::Monthly,
            UsdAmount::new(10.0)?,
        )?)?;
        crate::budgets::save_budgets_to_dir(&cfg_root, &bcfg)?;
        let store = crate::tier_b_balance::test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-survive");
        let cmd = crate::tier_b_balance::test_support::StubCurlRunner::new();
        cmd.on_url(
            crate::openrouter::OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":20.0,"limit_remaining":0.0,"limit_reset":"daily"}}"#,
        );
        let hook_cfg = cfg_root;
        crate::history::set_under_history_lock_hook_for_test(move || {
            let _ = crate::budgets::save_budgets_to_dir(&hook_cfg, &BudgetConfig::default());
        });
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let snap = super::probe_live_and_persist(
            &fs,
            &cmd,
            &pace_core::VirtualClock::new(now),
            None,
            None,
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &store,
            },
        );
        let obs_id = snap
            .bottleneck
            .as_ref()
            .and_then(|b| b.observation_id.as_ref())
            .ok_or("missing surviving openrouter observation_id")?
            .as_str()
            .to_owned();
        assert!(super::load_retained_observation(&fs, &obs_id).is_some());
        Ok(())
    }

    #[test]
    fn local_deepseek_usage_json_with_expired_window_stays_in_local_history_scope()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cache_root = tmp.path().join(".cache");
        std::fs::create_dir_all(cache_root.join("pace"))?;
        std::fs::write(
            cache_root.join("pace/usage.json"),
            r#"{"providers":{"deepseek":{"observed_at_unix":1765000000,"plan_label":"DeepSeek","account_label":"default","windows":[{"kind":"balance","pool_label":"Credit balance","used_ratio":0.25},{"kind":"balance","used_ratio":0.5,"resets_at_unix":1764999999}]}}}"#,
        )?;
        let _ = super::probe_live_and_persist(
            &crate::fs_adapter::RealFileSystem::with_home(&home),
            &crate::tier_b_balance::test_support::StubCurlRunner::new(),
            &pace_core::VirtualClock::new(now),
            None,
            None,
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &crate::secret_store::NullSecretStore,
            },
        );
        let hist_raw = std::fs::read_to_string(cache_root.join("pace/allowance-history.json"))?;
        assert!(hist_raw.contains("deepseek|local|balance|"), "{hist_raw}");
        assert!(!hist_raw.contains("deepseek|api|"), "{hist_raw}");
        Ok(())
    }

    #[test]
    fn google_webview_daily_budget_stays_in_web_history_and_clears_on_disconnect()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cache_root = tmp.path().join(".cache");
        let tel_dir = cache_root.join("pace/web-telemetry");
        std::fs::create_dir_all(&tel_dir)?;
        std::fs::write(
            tel_dir.join("google-ultra.json"),
            r#"{"schema_version":1,"provider":"google_ultra","source":"webview","plan_label":"Google AI","captured_at_unix_secs":1765000000,"windows":[{"kind":"daily_api","pool_label":"Daily budget","used_ratio":0.4,"elapsed_ratio":0.5,"window_secs":86400,"cost_usd":4.0,"budget_usd":10.0}]}"#,
        )?;
        let _ = super::probe_live_and_persist(
            &crate::fs_adapter::RealFileSystem::with_home(&home),
            &crate::tier_b_balance::test_support::StubCurlRunner::new(),
            &pace_core::VirtualClock::new(now),
            None,
            None,
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &crate::secret_store::NullSecretStore,
            },
        );
        let hist_path = cache_root.join("pace/allowance-history.json");
        let before = std::fs::read_to_string(&hist_path)?;
        assert!(before.contains("google-ultra|web|daily_api|"), "{before}");
        assert!(!before.contains("google-ultra|local|"), "{before}");
        let removed =
            crate::history::remove_web_allowance_history(&cache_root, ProviderId::GoogleUltra)?;
        assert!(removed);
        assert!(!hist_path.exists());
        Ok(())
    }

    struct UnsetGrokThenTimeoutRunner {
        cfg_root: std::path::PathBuf,
    }
    impl pace_core::CommandRunner for UnsetGrokThenTimeoutRunner {
        fn run(
            &self,
            program: &str,
            _args: &[&str],
            _timeout_ms: u64,
        ) -> Result<pace_core::CommandOutput, pace_core::CommandError> {
            if program == "grok" {
                let _ = crate::budgets::save_budgets_to_dir(
                    &self.cfg_root,
                    &pace_core::BudgetConfig::default(),
                );
                return Err(pace_core::CommandError::TimedOut {
                    program: program.to_owned(),
                    timeout_ms: 500,
                });
            }
            Err(pace_core::CommandError::NotFound(program.to_owned()))
        }
    }

    #[test]
    fn grok_timeout_recovery_strips_deleted_local_budget() -> Result<(), Box<dyn std::error::Error>>
    {
        use pace_core::{BudgetConfig, BudgetPeriod, BudgetRule, UsdAmount};
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cfg_root = tmp.path().join(".config");
        let grok_dir = tmp.path().join(".grok");
        std::fs::create_dir_all(&grok_dir)?;
        let mut bcfg = BudgetConfig::default();
        bcfg.upsert(BudgetRule::new(
            ProviderId::GrokUltra,
            None,
            BudgetPeriod::Daily,
            UsdAmount::new(10.0)?,
        )?)?;
        crate::budgets::save_budgets_to_dir(&cfg_root, &bcfg)?;
        let prev_live = test_live_provider(
            ProviderId::GrokUltra,
            "Grok",
            "Grok",
            &grok_dir.to_string_lossy(),
            "Grok",
            vec![
                pace_core::make_quota_window(
                    WindowKind::Rolling5h,
                    None,
                    pace_core::Ratio::new(0.25)?,
                    Some(pace_core::Ratio::new(0.5)?),
                    WindowDuration::ROLLING_5H,
                    Some(now - 60),
                    None,
                    None,
                )
                .with_resets_at(Some(now + 3_600)),
                pace_core::make_budget_quota_window(
                    UsdAmount::new(4.0)?,
                    UsdAmount::new(10.0)?,
                    BudgetPeriod::Daily,
                    None,
                    now - 60,
                    0,
                    Some(now - 60),
                )?,
            ],
            25,
        );
        let prev = super::LoadedCachedSnapshot {
            snapshot: build_dashboard(now - 60, vec![prev_live]),
            claude_auth: crate::claude_pro::ClaudeSnapshotAuth::NonOauth,
            claude_statusline_fingerprint: None,
            budgets_fingerprint: crate::budgets::budgets_state_fingerprint(
                &crate::fs_adapter::RealFileSystem::with_home(&home),
            ),
            plugins_fingerprint: None,
        };
        let snap = super::probe_live_and_persist(
            &crate::fs_adapter::RealFileSystem::with_home(&home),
            &UnsetGrokThenTimeoutRunner { cfg_root },
            &pace_core::VirtualClock::new(now),
            None,
            Some(&prev),
            &super::LiveProbeOpts {
                persist_cache_root: None,
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &crate::secret_store::NullSecretStore,
            },
        );
        let grok = snap
            .providers
            .iter()
            .find(|p| p.id == ProviderId::GrokUltra)
            .ok_or("missing grok")?;
        let ProviderState::Active { windows, .. } = &grok.state else {
            return Err("expected grok rolling window retained".into());
        };
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].kind, WindowKind::Rolling5h);
        assert!(!windows[0].is_local_budget);
        assert!(!windows[0].local_budget_live);
        Ok(())
    }

    #[test]
    fn openrouter_credits_exhaustion_preserves_history_continuity()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cfg_root = tmp.path().join(".config");
        let cache_root = tmp.path().join(".cache");
        let mut idx = crate::secret_store::AuthIndex::default();
        idx.upsert(crate::secret_store::AuthIndexEntry {
            provider_id: ProviderId::OpenRouter,
            account_label: "default".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: now,
            revision: 0,
        })?;
        crate::secret_store::save_auth_index_to_dir(&cfg_root, &idx)?;
        let store = crate::tier_b_balance::test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-credits-hist");
        let cmd = crate::tier_b_balance::test_support::StubCurlRunner::new();
        cmd.on_url(
            crate::openrouter::OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":null}}"#,
        );
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let opts = super::LiveProbeOpts {
            persist_cache_root: Some(&cache_root),
            allow_macos_keychain: false,
            force_live: true,
            budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
            secret_store: &store,
        };
        cmd.on_url(
            crate::openrouter::OPENROUTER_CREDITS_URL,
            200,
            r#"{"data":{"total_credits":10.0,"total_usage":9.0}}"#,
        );
        let _ = super::probe_live_and_persist(
            &fs,
            &cmd,
            &pace_core::VirtualClock::new(now),
            None,
            None,
            &opts,
        );
        cmd.on_url(
            crate::openrouter::OPENROUTER_CREDITS_URL,
            200,
            r#"{"data":{"total_credits":10.0,"total_usage":10.0}}"#,
        );
        let exhausted = super::probe_live_and_persist(
            &fs,
            &cmd,
            &pace_core::VirtualClock::new(now + 60),
            None,
            None,
            &opts,
        );
        let or_p = exhausted
            .providers
            .iter()
            .find(|p| p.id == ProviderId::OpenRouter)
            .ok_or("missing openrouter")?;
        let ProviderState::Active {
            allowance_history, ..
        } = &or_p.state
        else {
            return Err("expected active exhausted openrouter".into());
        };
        let pcts: Vec<u8> = allowance_history.iter().map(|pt| pt.used_percent).collect();
        assert_eq!(pcts, vec![90, 100]);

        cmd.on_url(
            crate::openrouter::OPENROUTER_CREDITS_URL,
            200,
            r#"{"data":{"total_credits":25.0,"total_usage":25.0}}"#,
        );
        let _ = super::probe_live_and_persist(
            &fs,
            &cmd,
            &pace_core::VirtualClock::new(now + 120),
            None,
            None,
            &opts,
        );
        let hist_raw = std::fs::read_to_string(cache_root.join("pace/allowance-history.json"))?;
        assert!(hist_raw.contains("budget:100000"), "{hist_raw}");
        assert!(hist_raw.contains("budget:250000"), "{hist_raw}");
        Ok(())
    }

    #[test]
    fn unrelated_chatgpt_web_refresh_retains_claude_web_warning_observation()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let claude_json = r#"{"schema_version":1,"provider":"claude_pro","source":"webview","plan_label":"Claude","captured_at_unix_secs":1765000000,"windows":[{"kind":"rolling_5h","used_ratio":1.0,"elapsed_ratio":0.5,"window_secs":18000}]}"#;
        let chatgpt_v1 = r#"{"schema_version":1,"provider":"chat_gpt_plus","source":"webview","plan_label":"ChatGPT","captured_at_unix_secs":1765000000,"windows":[{"kind":"rolling_5h","used_ratio":0.1,"elapsed_ratio":0.5,"window_secs":18000}]}"#;
        let chatgpt_v2 = r#"{"schema_version":1,"provider":"chat_gpt_plus","source":"webview","plan_label":"ChatGPT","captured_at_unix_secs":1765000001,"windows":[{"kind":"rolling_5h","used_ratio":0.2,"elapsed_ratio":0.5,"window_secs":18000}]}"#;
        let claude_v2 = r#"{"schema_version":1,"provider":"claude_pro","source":"webview","plan_label":"Claude","captured_at_unix_secs":1765000001,"windows":[{"kind":"rolling_5h","used_ratio":0.2,"elapsed_ratio":0.5,"window_secs":18000}]}"#;
        for (same_provider, include_chatgpt) in [(false, true), (true, true), (true, false)] {
            let tmp = tempfile::TempDir::new()?;
            let home = tmp.path().to_string_lossy().into_owned();
            let cache_root = tmp.path().join(".cache");
            let tel_dir = cache_root.join("pace/web-telemetry");
            std::fs::create_dir_all(&tel_dir)?;
            std::fs::write(tel_dir.join("claude-pro.json"), claude_json)?;
            if include_chatgpt {
                std::fs::write(tel_dir.join("chatgpt-plus.json"), chatgpt_v1)?;
            }
            crate::history::set_under_history_lock_hook_for_test(move || {
                let _ = if same_provider {
                    std::fs::write(tel_dir.join("claude-pro.json"), claude_v2)
                } else {
                    std::fs::write(tel_dir.join("chatgpt-plus.json"), chatgpt_v2)
                };
            });
            let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
            let snap = super::probe_live_and_persist(
                &fs,
                &crate::tier_b_balance::test_support::StubCurlRunner::new(),
                &pace_core::VirtualClock::new(now),
                None,
                None,
                &super::LiveProbeOpts {
                    persist_cache_root: Some(&cache_root),
                    allow_macos_keychain: false,
                    force_live: true,
                    budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                    secret_store: &crate::secret_store::NullSecretStore,
                },
            );
            if !same_provider {
                let b = snap.bottleneck.as_ref().ok_or("expected claude warning")?;
                assert_eq!(b.provider_id, ProviderId::ClaudePro);
                let id = b.observation_id.as_ref().ok_or("expected observation_id")?;
                assert!(super::load_retained_observation(&fs, id.as_str()).is_some());
            } else if include_chatgpt {
                let claude = snap
                    .providers
                    .iter()
                    .find(|p| p.id == ProviderId::ClaudePro)
                    .ok_or("missing claude")?;
                assert!(matches!(claude.state, ProviderState::Unconfigured { .. }));
                let b = snap
                    .bottleneck
                    .as_ref()
                    .ok_or("expected chatgpt runner-up")?;
                assert_eq!(b.provider_id, ProviderId::ChatGptPlus);
                assert!(matches!(b.pace, pace_core::PaceStatus::OnPace { .. }));
                let id = b
                    .observation_id
                    .as_ref()
                    .ok_or("expected chatgpt observation_id")?;
                let obs = super::load_retained_observation(&fs, id.as_str())
                    .ok_or("expected retained chatgpt observation")?;
                assert_eq!(obs.provider_id, ProviderId::ChatGptPlus);
                let obs_raw = std::fs::read_to_string(cache_root.join("pace/observations.json"))?;
                assert!(!obs_raw.contains("claude"), "{obs_raw}");
            } else {
                assert!(snap.bottleneck.is_none());
                assert!(!cache_root.join("pace/observations.json").exists());
            }
        }
        Ok(())
    }

    struct SharedMockStore(std::sync::Arc<crate::tier_b_balance::test_support::MockSecretStore>);
    impl pace_core::SecretStore for SharedMockStore {
        fn get(
            &self,
            provider: ProviderId,
            account: &str,
        ) -> Result<Option<String>, pace_core::SecretStoreError> {
            self.0.get(provider, account)
        }
        fn set(
            &self,
            provider: ProviderId,
            account: &str,
            secret: &str,
        ) -> Result<(), pace_core::SecretStoreError> {
            self.0.set(provider, account, secret)
        }
        fn delete(
            &self,
            provider: ProviderId,
            account: &str,
        ) -> Result<bool, pace_core::SecretStoreError> {
            self.0.delete(provider, account)
        }
    }

    struct DeleteThenOkCurl {
        cache_pace: std::path::PathBuf,
        store: std::sync::Arc<crate::tier_b_balance::test_support::MockSecretStore>,
    }
    impl pace_core::CommandRunner for DeleteThenOkCurl {
        fn run(
            &self,
            program: &str,
            _args: &[&str],
            _timeout_ms: u64,
        ) -> Result<pace_core::CommandOutput, pace_core::CommandError> {
            Err(pace_core::CommandError::NotFound(program.to_owned()))
        }
        fn run_with_stdin(
            &self,
            program: &str,
            _args: &[&str],
            _stdin: &str,
            _timeout_ms: u64,
        ) -> Result<pace_core::CommandOutput, pace_core::CommandError> {
            if program == "curl" {
                let _ =
                    pace_core::SecretStore::delete(&*self.store, ProviderId::OpenRouter, "work");
                let _ = crate::tier_b_balance::invalidate_tier_b_slot_caches(
                    &self.cache_pace,
                    ProviderId::OpenRouter,
                    &["work"],
                );
                return Ok(pace_core::CommandOutput {
                    exit_code: 0,
                    stdout: format!(
                        "{{\"data\":{{\"limit\":20.0,\"limit_remaining\":10.0,\"limit_reset\":\"daily\"}}}}\n{}200\n",
                        crate::http_curl::CURL_HTTP_STATUS_MARKER
                    ),
                    stderr: String::new(),
                });
            }
            Err(pace_core::CommandError::NotFound(program.to_owned()))
        }
    }

    #[test]
    fn cross_root_delete_prevents_stale_snapshot_cache_and_republish()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cfg_root = tmp.path().join(".config");
        let cache_root = tmp.path().join(".cache");
        let snap_path = cache_root.join("pace/last-snapshot.json");
        let mut idx = crate::secret_store::AuthIndex::default();
        idx.upsert(crate::secret_store::AuthIndexEntry {
            provider_id: ProviderId::OpenRouter,
            account_label: "work".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: now,
            revision: 0,
        })?;
        crate::secret_store::save_auth_index_to_dir(&cfg_root, &idx)?;
        let raw_store =
            std::sync::Arc::new(crate::tier_b_balance::test_support::MockSecretStore::new());
        raw_store.insert(ProviderId::OpenRouter, "work", "fake-or-xroot");
        let store = SharedMockStore(std::sync::Arc::clone(&raw_store));
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let cmd = DeleteThenOkCurl {
            cache_pace: cache_root.join("pace"),
            store: raw_store,
        };
        let snap = super::probe_live_and_persist(
            &fs,
            &cmd,
            &pace_core::VirtualClock::new(now),
            Some(snap_path.to_string_lossy().as_ref()),
            None,
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &store,
            },
        );
        let or_p = snap
            .providers
            .iter()
            .find(|p| p.id == ProviderId::OpenRouter)
            .ok_or("missing openrouter")?;
        assert!(matches!(or_p.state, ProviderState::Degraded { .. }));
        assert!(!snap_path.exists());
        assert!(!cache_root.join("pace/openrouter-balance.json").exists());
        let amb = super::probe_system_ambient_with(
            &fs,
            &cmd,
            &pace_core::VirtualClock::new(now + 1),
            super::AmbientProbeOpts {
                warm_ttl_secs: 60,
                stale_max_age_secs: 600,
                refresh_cooldown_secs: 60,
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                allow_background_refresh: false,
                sweep_orphans_on_cold_miss: false,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &store,
            },
            || false,
        );
        let amb_or = amb
            .snapshot
            .providers
            .iter()
            .find(|p| p.id == ProviderId::OpenRouter)
            .ok_or("missing ambient openrouter")?;
        assert!(matches!(amb_or.state, ProviderState::Degraded { .. }));
        Ok(())
    }

    fn make_exhausted_or_snapshot(
        ts: u64,
    ) -> Result<pace_core::DashboardSnapshot, Box<dyn std::error::Error>> {
        let win = pace_core::make_quota_window(
            WindowKind::DailyApi,
            Some(NonEmptyLabel::new("Key limit")?),
            pace_core::Ratio::ONE,
            None,
            WindowDuration::DAILY_24H,
            Some(ts),
            pace_core::UsdAmount::new(20.0).ok(),
            pace_core::UsdAmount::new(20.0).ok(),
        );
        Ok(build_dashboard(
            ts,
            vec![ProviderSnapshot {
                id: ProviderId::OpenRouter,
                display_name: NonEmptyLabel::new("OpenRouter")?,
                short_code: NonEmptyLabel::new("OpenRouter")?,
                account_label: Some(NonEmptyLabel::new("default")?),
                account_active: None,
                source_health: SourceHealth::LiveApi,
                detected_path: None,
                state: ProviderState::Active {
                    plan_label: NonEmptyLabel::new("OpenRouter")?,
                    windows: vec![win],
                    sparkline: Vec::new(),
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: Some(pace_core::QuotaModel::CreditBalance),
                credit_balances: pace_core::CreditBalanceEntry::new(
                    "USD",
                    Some(0.0),
                    None,
                    None,
                    None,
                    Some(ts),
                )
                .into_iter()
                .collect(),
            }],
        ))
    }

    fn test_or_slot_gen(
        fp: String,
        fetched_at: Option<u64>,
        publish_seq: Option<u64>,
        unauth_seq: Option<u64>,
    ) -> crate::tier_b_balance::CachedTierBSlotGen {
        crate::tier_b_balance::CachedTierBSlotGen {
            provider_id: ProviderId::OpenRouter,
            account_label: "default".to_owned(),
            region: None,
            cred_fingerprint: fp,
            slot_epoch: 0,
            fetched_at_unix_secs: fetched_at,
            publish_seq,
            unauth_seq,
            balance_cache_schema: crate::tier_b_balance::TIER_B_BALANCE_CACHE_SCHEMA_VERSION,
        }
    }

    #[test]
    fn delayed_sweep_does_not_overwrite_newer_snapshot_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        let (now, tmp) = (1_765_000_000_u64, tempfile::TempDir::new()?);
        let home = tmp.path().to_string_lossy().into_owned();
        let (cache_root, snap_path) = (
            tmp.path().join(".cache"),
            tmp.path().join(".cache/pace/last-snapshot.json"),
        );
        let mut idx = crate::secret_store::AuthIndex::default();
        idx.upsert(crate::secret_store::AuthIndexEntry {
            provider_id: ProviderId::OpenRouter,
            account_label: "default".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: now,
            revision: 0,
        })?;
        crate::secret_store::save_auth_index_to_dir(&tmp.path().join(".config"), &idx)?;
        let store = crate::tier_b_balance::test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-order");
        let cmd = crate::tier_b_balance::test_support::StubCurlRunner::new();
        cmd.on_url(
            crate::openrouter::OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":20.0,"limit_remaining":18.0,"limit_reset":"daily"}}"#,
        );
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let fp = crate::http_curl::hash_cred_generation("openrouter", b"fake-or-order");
        let cache_hook = cache_root.clone();
        let snap_hook = snap_path.clone();
        let newer_snap = make_exhausted_or_snapshot(now + 5)?;
        let (web_fp, bud_fp, auth_fp) = (
            crate::web_telemetry::web_telemetry_state_fingerprint(&fs),
            crate::budgets::budgets_state_fingerprint(&fs),
            crate::secret_store::auth_index_state_fingerprint(&fs),
        );
        let clock_val = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(now));
        let clock_hook = std::sync::Arc::clone(&clock_val);
        crate::history::set_under_history_lock_hook_for_test(move || {
            let _ = std::fs::write(
                cache_hook.join("pace/openrouter-balance.json"),
                format!(
                    r#"{{"schema_version":2,"slots":{{"default":{{"fetched_at_unix_secs":{},"cred_fingerprint":"{fp}","payload":{{"limit":20.0,"usage_daily":20.0,"limit_reset":"daily","is_free_tier":false}}}}}}}}"#,
                    now + 5
                ),
            );
            super::persist_cached_snapshot_file(
                snap_hook.to_string_lossy().as_ref(),
                &newer_snap,
                super::SnapshotCacheMeta {
                    claude_auth: crate::claude_pro::ClaudeSnapshotAuth::NonOauth,
                    web_state_fingerprint: web_fp,
                    budgets_fingerprint: bud_fp,
                    plugins_fingerprint: None,
                    auth_index_fingerprint: auth_fp,
                    tier_b_slot_gens: vec![test_or_slot_gen(fp, Some(now + 5), None, None)],
                },
            );
            clock_hook.store(now + 5, std::sync::atomic::Ordering::SeqCst);
        });
        let snap_a = super::probe_live_and_persist(
            &fs,
            &cmd,
            &ArcTestClock(clock_val),
            Some(snap_path.to_string_lossy().as_ref()),
            None,
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &store,
            },
        );
        let or_a = snap_a
            .providers
            .iter()
            .find(|p| p.id == ProviderId::OpenRouter)
            .ok_or("missing openrouter in snap_a")?;
        assert!(matches!(or_a.state, ProviderState::Degraded { .. }));
        assert!(snap_a.bottleneck.is_none());
        assert!(!cache_root.join("pace/observations.json").exists());
        let loaded = super::load_cached_snapshot_at(
            &fs,
            &cmd,
            &pace_core::VirtualClock::new(now + 6),
            600,
            false,
        )
        .ok_or("newer snapshot must remain intact")?;
        assert_eq!(loaded.snapshot.captured_at_unix_secs, now + 5);
        assert_eq!(
            loaded.snapshot.bottleneck.as_ref().map(|b| b.used_percent),
            Some(100)
        );
        Ok(())
    }

    struct DenyWorkStore {
        missing: bool,
    }
    impl pace_core::SecretStore for DenyWorkStore {
        fn get(
            &self,
            _provider: ProviderId,
            account: &str,
        ) -> Result<Option<String>, pace_core::SecretStoreError> {
            if account == "work" {
                return if self.missing {
                    Ok(None)
                } else {
                    Err(pace_core::SecretStoreError::PermissionDenied(
                        "denied".to_owned(),
                    ))
                };
            }
            Ok(Some("fake-or-personal".to_owned()))
        }
        fn set(
            &self,
            _p: ProviderId,
            _a: &str,
            _s: &str,
        ) -> Result<(), pace_core::SecretStoreError> {
            Ok(())
        }
        fn delete(&self, _p: ProviderId, _a: &str) -> Result<bool, pace_core::SecretStoreError> {
            Ok(false)
        }
    }

    #[test]
    fn nonzero_epoch_secret_error_keeps_diagnostic_and_sibling_history()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        for missing in [false, true] {
            let tmp = tempfile::TempDir::new()?;
            let home = tmp.path().to_string_lossy().into_owned();
            let cfg_root = tmp.path().join(".config");
            let cache_root = tmp.path().join(".cache");
            let snap_path = cache_root.join("pace/last-snapshot.json");
            let _ = crate::tier_b_balance::invalidate_tier_b_slot_caches(
                &cache_root.join("pace"),
                ProviderId::OpenRouter,
                &["work"],
            );
            let mut idx = crate::secret_store::AuthIndex::default();
            for acct in ["work", "personal"] {
                idx.upsert(crate::secret_store::AuthIndexEntry {
                    provider_id: ProviderId::OpenRouter,
                    account_label: acct.to_owned(),
                    region: None,
                    key_scope: None,
                    updated_at_unix_secs: now,
                    revision: 0,
                })?;
            }
            crate::secret_store::save_auth_index_to_dir(&cfg_root, &idx)?;
            let cmd = crate::tier_b_balance::test_support::StubCurlRunner::new();
            cmd.on_url(
                crate::openrouter::OPENROUTER_KEY_URL,
                200,
                r#"{"data":{"limit":20.0,"limit_remaining":10.0,"limit_reset":"daily"}}"#,
            );
            let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
            let store = DenyWorkStore { missing };
            let snap = super::probe_live_and_persist(
                &fs,
                &cmd,
                &pace_core::VirtualClock::new(now),
                Some(snap_path.to_string_lossy().as_ref()),
                None,
                &super::LiveProbeOpts {
                    persist_cache_root: Some(&cache_root),
                    allow_macos_keychain: false,
                    force_live: true,
                    budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                    secret_store: &store,
                },
            );
            let work = snap
                .providers
                .iter()
                .find(|p| p.account_label.as_ref().map(NonEmptyLabel::as_str) == Some("work"))
                .ok_or("missing work")?;
            let expected_kind = if missing {
                pace_core::RefreshAttemptKind::AuthExpired
            } else {
                pace_core::RefreshAttemptKind::KeychainDenied
            };
            assert_eq!(
                work.last_attempt.as_ref().map(|a| a.kind),
                Some(expected_kind)
            );
            assert!(snap_path.exists());
            let hist_raw = std::fs::read_to_string(cache_root.join("pace/allowance-history.json"))?;
            assert!(hist_raw.contains("personal"), "{hist_raw}");
        }
        Ok(())
    }

    struct ArcTestClock(std::sync::Arc<std::sync::atomic::AtomicU64>);
    impl pace_core::Clock for ArcTestClock {
        fn now_unix_secs(&self) -> u64 {
            self.0.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[test]
    fn final_recheck_rejects_expired_newer_401_and_purged_balance()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cfg_root = tmp.path().join(".config");
        let cache_root = tmp.path().join(".cache");
        let snap_path = cache_root.join("pace/last-snapshot.json");
        let mut idx = crate::secret_store::AuthIndex::default();
        idx.upsert(crate::secret_store::AuthIndexEntry {
            provider_id: ProviderId::OpenRouter,
            account_label: "default".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: now,
            revision: 0,
        })?;
        crate::secret_store::save_auth_index_to_dir(&cfg_root, &idx)?;
        let store = crate::tier_b_balance::test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-exp401");
        let cmd = crate::tier_b_balance::test_support::StubCurlRunner::new();
        cmd.on_url(
            crate::openrouter::OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":20.0,"limit_remaining":10.0,"limit_reset":"daily"}}"#,
        );
        let fp = crate::http_curl::hash_cred_generation("openrouter", b"fake-or-exp401");
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        super::persist_cached_snapshot_file(
            snap_path.to_string_lossy().as_ref(),
            &make_exhausted_or_snapshot(now - 60)?,
            super::SnapshotCacheMeta {
                claude_auth: crate::claude_pro::ClaudeSnapshotAuth::NonOauth,
                web_state_fingerprint: crate::web_telemetry::web_telemetry_state_fingerprint(&fs),
                budgets_fingerprint: crate::budgets::budgets_state_fingerprint(&fs),
                plugins_fingerprint: None,
                auth_index_fingerprint: crate::secret_store::auth_index_state_fingerprint(&fs),
                tier_b_slot_gens: Vec::new(),
            },
        );
        assert!(snap_path.exists());
        let cache_hook = cache_root.clone();
        let clock_val = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(now));
        let clock_hook = std::sync::Arc::clone(&clock_val);
        crate::history::set_under_history_lock_hook_for_test(move || {
            let _ = std::fs::remove_file(cache_hook.join("pace/openrouter-balance.json"));
            crate::tier_b_balance::save_slot_backoff_for_test(
                &cache_hook,
                "openrouter-backoff.json",
                "default",
                &fp,
                now + 1,
                now + 301,
            );
            clock_hook.store(now + 302, std::sync::atomic::Ordering::SeqCst);
        });
        let snap = super::probe_live_and_persist(
            &fs,
            &cmd,
            &ArcTestClock(clock_val),
            Some(snap_path.to_string_lossy().as_ref()),
            None,
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &store,
            },
        );
        let or_p = snap
            .providers
            .iter()
            .find(|p| p.id == ProviderId::OpenRouter)
            .ok_or("missing openrouter")?;
        assert!(matches!(or_p.state, ProviderState::Degraded { .. }));
        assert_eq!(
            or_p.last_attempt.as_ref().map(|a| a.kind),
            Some(pace_core::RefreshAttemptKind::AuthExpired)
        );
        assert!(!snap_path.exists());
        assert!(!cache_root.join("pace/allowance-history.json").exists());
        Ok(())
    }

    #[test]
    fn pre_sweep_budget_unset_strips_deleted_budget_on_timeout_recovery()
    -> Result<(), Box<dyn std::error::Error>> {
        use pace_core::{BudgetConfig, BudgetPeriod, BudgetRule, UsdAmount};
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cfg_root = tmp.path().join(".config");
        let cache_root = tmp.path().join(".cache");
        let grok_dir = tmp.path().join(".grok");
        let snap_path = cache_root.join("pace/last-snapshot.json");
        std::fs::create_dir_all(&grok_dir)?;
        let mut bcfg = BudgetConfig::default();
        bcfg.upsert(BudgetRule::new(
            ProviderId::GrokUltra,
            None,
            BudgetPeriod::Daily,
            UsdAmount::new(10.0)?,
        )?)?;
        crate::budgets::save_budgets_to_dir(&cfg_root, &bcfg)?;
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let prev_grok = test_live_provider(
            ProviderId::GrokUltra,
            "Grok",
            "Grok",
            &grok_dir.to_string_lossy(),
            "Grok",
            vec![
                pace_core::make_quota_window(
                    WindowKind::Rolling5h,
                    None,
                    pace_core::Ratio::new(0.25)?,
                    Some(pace_core::Ratio::new(0.5)?),
                    WindowDuration::ROLLING_5H,
                    Some(now - 60),
                    None,
                    None,
                )
                .with_resets_at(Some(now + 3_600)),
                pace_core::make_budget_quota_window(
                    UsdAmount::new(4.0)?,
                    UsdAmount::new(10.0)?,
                    BudgetPeriod::Daily,
                    None,
                    now - 60,
                    0,
                    Some(now - 60),
                )?,
            ],
            25,
        );
        super::persist_cached_snapshot_file(
            snap_path.to_string_lossy().as_ref(),
            &build_dashboard(now - 60, vec![prev_grok]),
            super::SnapshotCacheMeta {
                claude_auth: crate::claude_pro::ClaudeSnapshotAuth::NonOauth,
                web_state_fingerprint: crate::web_telemetry::web_telemetry_state_fingerprint(&fs),
                budgets_fingerprint: crate::budgets::budgets_state_fingerprint(&fs),
                plugins_fingerprint: None,
                auth_index_fingerprint: crate::secret_store::auth_index_state_fingerprint(&fs),
                tier_b_slot_gens: Vec::new(),
            },
        );
        let cmd = GrokTimeoutRunner;
        let clock = pace_core::VirtualClock::new(now);
        let previous = super::load_cached_snapshot_at(&fs, &cmd, &clock, 600, false)
            .ok_or("expected seeded snapshot")?;
        // Unset budget AFTER load_cached_snapshot_at returned previous, BEFORE probe_live_and_persist.
        crate::budgets::save_budgets_to_dir(&cfg_root, &BudgetConfig::default())?;
        let snap = super::probe_live_and_persist(
            &fs,
            &cmd,
            &clock,
            Some(snap_path.to_string_lossy().as_ref()),
            Some(&previous),
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &crate::secret_store::NullSecretStore,
            },
        );
        let grok = snap
            .providers
            .iter()
            .find(|p| p.id == ProviderId::GrokUltra)
            .ok_or("missing grok")?;
        let ProviderState::Active { windows, .. } = &grok.state else {
            return Err("expected rolling window retained".into());
        };
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].kind, WindowKind::Rolling5h);
        assert!(!windows[0].is_local_budget);
        assert!(!windows[0].local_budget_live);
        Ok(())
    }

    #[test]
    fn timeout_carried_local_budget_reports_snapshot_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        use pace_core::{BudgetConfig, BudgetPeriod, BudgetRule, UsdAmount};
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cfg_root = tmp.path().join(".config");
        let cache_root = tmp.path().join(".cache");
        let grok_dir = tmp.path().join(".grok");
        let snap_path = cache_root.join("pace/last-snapshot.json");
        std::fs::create_dir_all(&grok_dir)?;
        let mut bcfg = BudgetConfig::default();
        bcfg.upsert(BudgetRule::new(
            ProviderId::GrokUltra,
            None,
            BudgetPeriod::Daily,
            UsdAmount::new(10.0)?,
        )?)?;
        crate::budgets::save_budgets_to_dir(&cfg_root, &bcfg)?;
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let prev_grok = test_live_provider(
            ProviderId::GrokUltra,
            "Grok",
            "Grok",
            &grok_dir.to_string_lossy(),
            "Grok",
            vec![pace_core::make_budget_quota_window(
                UsdAmount::new(8.0)?,
                UsdAmount::new(10.0)?,
                BudgetPeriod::Daily,
                None,
                now - 60,
                0,
                Some(now - 60),
            )?],
            80,
        );
        super::persist_cached_snapshot_file(
            snap_path.to_string_lossy().as_ref(),
            &build_dashboard(now - 60, vec![prev_grok]),
            super::SnapshotCacheMeta {
                claude_auth: crate::claude_pro::ClaudeSnapshotAuth::NonOauth,
                web_state_fingerprint: crate::web_telemetry::web_telemetry_state_fingerprint(&fs),
                budgets_fingerprint: crate::budgets::budgets_state_fingerprint(&fs),
                plugins_fingerprint: None,
                auth_index_fingerprint: crate::secret_store::auth_index_state_fingerprint(&fs),
                tier_b_slot_gens: Vec::new(),
            },
        );
        let cmd = GrokTimeoutRunner;
        let clock = pace_core::VirtualClock::new(now);
        let previous = super::load_cached_snapshot_at(&fs, &cmd, &clock, 600, false)
            .ok_or("expected seeded snapshot")?;
        let snap = super::probe_live_and_persist(
            &fs,
            &cmd,
            &clock,
            Some(snap_path.to_string_lossy().as_ref()),
            Some(&previous),
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &crate::secret_store::NullSecretStore,
            },
        );
        let grok = snap
            .providers
            .iter()
            .find(|p| p.id == ProviderId::GrokUltra)
            .ok_or("missing grok")?;
        let ProviderState::Active { windows, .. } = &grok.state else {
            return Err("expected carried budget window".into());
        };
        assert!(windows[0].is_local_budget);
        assert!(!windows[0].local_budget_live);
        let b = snap.bottleneck.as_ref().ok_or("expected bottleneck")?;
        assert_eq!(b.source_health, Some(SourceHealth::SnapshotCache));
        Ok(())
    }

    #[test]
    fn same_second_delayed_sweep_does_not_overwrite_newer_snapshot_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        let (now, tmp) = (1_765_000_000_u64, tempfile::TempDir::new()?);
        let home = tmp.path().to_string_lossy().into_owned();
        let (cache_root, snap_path) = (
            tmp.path().join(".cache"),
            tmp.path().join(".cache/pace/last-snapshot.json"),
        );
        let mut idx = crate::secret_store::AuthIndex::default();
        idx.upsert(crate::secret_store::AuthIndexEntry {
            provider_id: ProviderId::OpenRouter,
            account_label: "default".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: now,
            revision: 0,
        })?;
        crate::secret_store::save_auth_index_to_dir(&tmp.path().join(".config"), &idx)?;
        let store = crate::tier_b_balance::test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-samesec");
        let cmd = crate::tier_b_balance::test_support::StubCurlRunner::new();
        cmd.on_url(
            crate::openrouter::OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":20.0,"limit_remaining":18.0,"limit_reset":"daily"}}"#,
        );
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let fp = crate::http_curl::hash_cred_generation("openrouter", b"fake-or-samesec");
        let cache_hook = cache_root.clone();
        let snap_hook = snap_path.clone();
        let newer_snap = make_exhausted_or_snapshot(now)?;
        let (web_fp, bud_fp, auth_fp) = (
            crate::web_telemetry::web_telemetry_state_fingerprint(&fs),
            crate::budgets::budgets_state_fingerprint(&fs),
            crate::secret_store::auth_index_state_fingerprint(&fs),
        );
        crate::history::set_under_history_lock_hook_for_test(move || {
            let _ = std::fs::write(
                cache_hook.join("pace/tier-b-slot-epochs.json"),
                r#"{"schema_version":1,"slots":{},"publish_seqs":{"openrouter:default":2}}"#,
            );
            let _ = std::fs::write(
                cache_hook.join("pace/openrouter-balance.json"),
                format!(
                    r#"{{"schema_version":2,"slots":{{"default":{{"fetched_at_unix_secs":{now},"publish_seq":2,"cred_fingerprint":"{fp}","payload":{{"limit":20.0,"usage_daily":20.0,"limit_reset":"daily","is_free_tier":false}}}}}}}}"#
                ),
            );
            super::persist_cached_snapshot_file(
                snap_hook.to_string_lossy().as_ref(),
                &newer_snap,
                super::SnapshotCacheMeta {
                    claude_auth: crate::claude_pro::ClaudeSnapshotAuth::NonOauth,
                    web_state_fingerprint: web_fp,
                    budgets_fingerprint: bud_fp,
                    plugins_fingerprint: None,
                    auth_index_fingerprint: auth_fp,
                    tier_b_slot_gens: vec![test_or_slot_gen(fp, Some(now), Some(2), Some(0))],
                },
            );
        });
        let snap_a = super::probe_live_and_persist(
            &fs,
            &cmd,
            &pace_core::VirtualClock::new(now),
            Some(snap_path.to_string_lossy().as_ref()),
            None,
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &store,
            },
        );
        let or_a = snap_a
            .providers
            .iter()
            .find(|p| p.id == ProviderId::OpenRouter)
            .ok_or("missing openrouter")?;
        assert!(matches!(or_a.state, ProviderState::Degraded { .. }));
        let loaded = super::load_cached_snapshot_at(
            &fs,
            &cmd,
            &pace_core::VirtualClock::new(now),
            600,
            false,
        )
        .ok_or("same-second newer snapshot must remain intact")?;
        assert_eq!(
            loaded.snapshot.bottleneck.as_ref().map(|b| b.used_percent),
            Some(100)
        );
        Ok(())
    }

    fn write_post_rotation_state(
        cfg_hook: &std::path::Path,
        cache_hook: &std::path::Path,
        snap_hook: &std::path::Path,
        new_fp: &str,
        now: u64,
        newer_snap: &pace_core::DashboardSnapshot,
        web_fp: String,
    ) {
        let mut rotated = crate::secret_store::AuthIndex::default();
        if rotated
            .upsert(crate::secret_store::AuthIndexEntry {
                provider_id: ProviderId::OpenRouter,
                account_label: "default".to_owned(),
                region: None,
                key_scope: None,
                updated_at_unix_secs: now + 5,
                revision: 1,
            })
            .is_ok()
        {
            let _ = crate::secret_store::save_auth_index_to_dir(cfg_hook, &rotated);
        }
        let _ = std::fs::write(
            cache_hook.join("pace/tier-b-slot-epochs.json"),
            r#"{"schema_version":1,"slots":{"openrouter:default":1},"publish_seqs":{"openrouter:default":2}}"#,
        );
        let _ = std::fs::write(
            cache_hook.join("pace/openrouter-balance.json"),
            format!(
                r#"{{"schema_version":2,"slots":{{"default":{{"fetched_at_unix_secs":{},"publish_seq":2,"cred_fingerprint":"{new_fp}","payload":{{"limit":20.0,"usage_daily":20.0,"limit_reset":"daily","is_free_tier":false}}}}}}}}"#,
                now + 5
            ),
        );
        let home_fs = crate::fs_adapter::RealFileSystem::with_home(
            cfg_hook
                .parent()
                .unwrap_or(cfg_hook)
                .to_string_lossy()
                .as_ref(),
        );
        super::persist_cached_snapshot_file(
            snap_hook.to_string_lossy().as_ref(),
            newer_snap,
            super::SnapshotCacheMeta {
                claude_auth: crate::claude_pro::ClaudeSnapshotAuth::NonOauth,
                web_state_fingerprint: web_fp,
                budgets_fingerprint: crate::budgets::budgets_state_fingerprint(&home_fs),
                plugins_fingerprint: None,
                auth_index_fingerprint: crate::secret_store::auth_index_state_fingerprint(&home_fs),
                tier_b_slot_gens: vec![crate::tier_b_balance::CachedTierBSlotGen {
                    provider_id: ProviderId::OpenRouter,
                    account_label: "default".to_owned(),
                    region: None,
                    cred_fingerprint: new_fp.to_owned(),
                    slot_epoch: 1,
                    fetched_at_unix_secs: Some(now + 5),
                    publish_seq: Some(2),
                    unauth_seq: Some(0),
                    balance_cache_schema:
                        crate::tier_b_balance::TIER_B_BALANCE_CACHE_SCHEMA_VERSION,
                }],
            },
        );
    }

    #[test]
    fn invalidated_older_sweep_preserves_newer_post_rotation_snapshot()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cfg_root = tmp.path().join(".config");
        let cache_root = tmp.path().join(".cache");
        let snap_path = cache_root.join("pace/last-snapshot.json");
        let mut idx = crate::secret_store::AuthIndex::default();
        idx.upsert(crate::secret_store::AuthIndexEntry {
            provider_id: ProviderId::OpenRouter,
            account_label: "default".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: now,
            revision: 0,
        })?;
        crate::secret_store::save_auth_index_to_dir(&cfg_root, &idx)?;
        let store = crate::tier_b_balance::test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-oldkey");
        let cmd = crate::tier_b_balance::test_support::StubCurlRunner::new();
        cmd.on_url(
            crate::openrouter::OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":20.0,"limit_remaining":18.0,"limit_reset":"daily"}}"#,
        );
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let new_fp = crate::http_curl::hash_cred_generation("openrouter", b"fake-or-newkey");
        let cache_hook = cache_root.clone();
        let snap_hook = snap_path.clone();
        let clock_val = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(now));
        let clock_hook = std::sync::Arc::clone(&clock_val);
        let newer_snap = make_exhausted_or_snapshot(now + 5)?;
        let web_fp = crate::web_telemetry::web_telemetry_state_fingerprint(&fs);
        crate::history::set_under_history_lock_hook_for_test(move || {
            write_post_rotation_state(
                &cfg_root,
                &cache_hook,
                &snap_hook,
                &new_fp,
                now,
                &newer_snap,
                web_fp,
            );
            clock_hook.store(now + 5, std::sync::atomic::Ordering::SeqCst);
        });
        let _ = super::probe_live_and_persist(
            &fs,
            &cmd,
            &ArcTestClock(clock_val),
            Some(snap_path.to_string_lossy().as_ref()),
            None,
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &store,
            },
        );
        let loaded = super::load_cached_snapshot_at(
            &fs,
            &cmd,
            &pace_core::VirtualClock::new(now + 6),
            600,
            false,
        )
        .ok_or("post-rotation valid dashboard must be preserved")?;
        assert_eq!(loaded.snapshot.captured_at_unix_secs, now + 5);
        assert_eq!(
            loaded.snapshot.bottleneck.as_ref().map(|b| b.used_percent),
            Some(100)
        );
        Ok(())
    }

    #[test]
    fn web_refresh_promotes_runner_up_warning() -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp_a = tempfile::TempDir::new()?;
        let home_a = tmp_a.path().to_string_lossy().into_owned();
        let cfg_a = tmp_a.path().join(".config");
        let cache_a = tmp_a.path().join(".cache");
        let tel_a = cache_a.join("pace/web-telemetry");
        std::fs::create_dir_all(&tel_a)?;
        std::fs::write(
            tel_a.join("claude-pro.json"),
            r#"{"schema_version":1,"provider":"claude_pro","source":"webview","plan_label":"Claude","captured_at_unix_secs":1765000000,"windows":[{"kind":"rolling_5h","used_ratio":1.0,"elapsed_ratio":0.5,"window_secs":18000}]}"#,
        )?;
        let mut idx = crate::secret_store::AuthIndex::default();
        idx.upsert(crate::secret_store::AuthIndexEntry {
            provider_id: ProviderId::OpenRouter,
            account_label: "default".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: now,
            revision: 0,
        })?;
        crate::secret_store::save_auth_index_to_dir(&cfg_a, &idx)?;
        let store = crate::tier_b_balance::test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-runner");
        let cmd = crate::tier_b_balance::test_support::StubCurlRunner::new();
        cmd.on_url(
            crate::openrouter::OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":20.0,"limit_remaining":0.0,"limit_reset":"daily"}}"#,
        );
        crate::history::set_under_history_lock_hook_for_test(move || {
            let _ = std::fs::write(
                tel_a.join("claude-pro.json"),
                r#"{"schema_version":1,"provider":"claude_pro","source":"webview","plan_label":"Claude","captured_at_unix_secs":1765000001,"windows":[{"kind":"rolling_5h","used_ratio":0.1,"elapsed_ratio":0.5,"window_secs":18000}]}"#,
            );
        });
        let fs_a = crate::fs_adapter::RealFileSystem::with_home(&home_a);
        let snap_a = super::probe_live_and_persist(
            &fs_a,
            &cmd,
            &pace_core::VirtualClock::new(now),
            None,
            None,
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache_a),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &store,
            },
        );
        let b_a = snap_a.bottleneck.as_ref().ok_or("expected runner-up")?;
        assert_eq!(b_a.provider_id, ProviderId::OpenRouter);
        let obs_a = b_a.observation_id.as_ref().ok_or("missing obs_id")?;
        assert!(super::load_retained_observation(&fs_a, obs_a.as_str()).is_some());
        Ok(())
    }

    #[test]
    fn local_budget_on_web_provider_stays_live_local_and_retained()
    -> Result<(), Box<dyn std::error::Error>> {
        use pace_core::{BudgetConfig, BudgetPeriod, BudgetRule, UsdAmount};
        let now = 1_765_000_000_u64;
        let tmp_b = tempfile::TempDir::new()?;
        let home_b = tmp_b.path().to_string_lossy().into_owned();
        let cfg_b = tmp_b.path().join(".config");
        let cache_b = tmp_b.path().join(".cache");
        let tel_b = cache_b.join("pace/web-telemetry");
        let proj_b = tmp_b.path().join(".claude/projects/p");
        std::fs::create_dir_all(&tel_b)?;
        std::fs::create_dir_all(&proj_b)?;
        std::fs::write(
            tel_b.join("claude-pro.json"),
            r#"{"schema_version":1,"provider":"claude_pro","source":"webview","plan_label":"Claude Web Max","account_label":"web-acct","captured_at_unix_secs":1765000000,"reset_tokens":{"available_count":2,"usable_now":true},"windows":[{"kind":"rolling_5h","used_ratio":0.1,"elapsed_ratio":0.5,"window_secs":18000},{"kind":"weekly_7d","used_ratio":0.5,"window_secs":604800,"resets_at_unix":1764999999}]}"#,
        )?;
        std::fs::write(
            proj_b.join("s.jsonl"),
            r#"{"type":"assistant","timestamp":"2025-12-06T09:00:00Z","message":{"id":"m1","model":"claude-sonnet-4-20250514","usage":{"input_tokens":1000000,"output_tokens":500000}}}"#,
        )?;
        let mut bcfg = BudgetConfig::default();
        bcfg.upsert(BudgetRule::new(
            ProviderId::ClaudePro,
            None,
            BudgetPeriod::Daily,
            UsdAmount::new(1.0)?,
        )?)?;
        crate::budgets::save_budgets_to_dir(&cfg_b, &bcfg)?;
        crate::history::set_under_history_lock_hook_for_test(move || {
            let _ = std::fs::write(
                tel_b.join("claude-pro.json"),
                r#"{"schema_version":1,"provider":"claude_pro","source":"webview","plan_label":"Claude Web Max","captured_at_unix_secs":1765000001,"windows":[{"kind":"rolling_5h","used_ratio":0.2,"elapsed_ratio":0.5,"window_secs":18000}]}"#,
            );
        });
        let fs_b = crate::fs_adapter::RealFileSystem::with_home(&home_b);
        let snap_b = super::probe_live_and_persist(
            &fs_b,
            &crate::tier_b_balance::test_support::StubCurlRunner::new(),
            &pace_core::VirtualClock::new(now),
            None,
            None,
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache_b),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &crate::secret_store::NullSecretStore,
            },
        );
        let cp = snap_b
            .providers
            .iter()
            .find(|p| p.id == ProviderId::ClaudePro)
            .ok_or("missing claude")?;
        assert_eq!(cp.source_health, SourceHealth::LiveLocal);
        assert!(cp.account_label.is_none());
        assert!(cp.reset_tokens.is_none());
        assert!(cp.last_attempt.is_none());
        assert!(
            cp.detected_path
                .as_deref()
                .is_none_or(|p| !p.contains("web-telemetry"))
        );
        let ProviderState::Active { plan_label, .. } = &cp.state else {
            return Err("expected active local budget".into());
        };
        assert_eq!(plan_label.as_str(), "Local budget");
        let b_b = snap_b.bottleneck.as_ref().ok_or("expected local budget")?;
        assert_eq!(b_b.source_health, Some(SourceHealth::LiveLocal));
        assert!(b_b.account_label.is_none());
        let obs_b = b_b.observation_id.as_ref().ok_or("missing local obs_id")?;
        let obs = super::load_retained_observation(&fs_b, obs_b.as_str())
            .ok_or("expected retained local obs")?;
        assert_eq!(obs.source_health, SourceHealth::LiveLocal);
        assert_eq!(obs.plan_label.as_str(), "Local budget");
        assert!(obs.account_label.is_none());
        assert!(obs.last_attempt.is_none());
        let hist_raw = std::fs::read_to_string(cache_b.join("pace/allowance-history.json"))?;
        assert!(hist_raw.contains("claude-pro|local|"), "{hist_raw}");
        assert!(!hist_raw.contains("web-acct"), "{hist_raw}");
        Ok(())
    }

    struct FileTriggerClock {
        trigger: std::path::PathBuf,
        before: u64,
        after: u64,
    }
    impl pace_core::Clock for FileTriggerClock {
        fn now_unix_secs(&self) -> u64 {
            if self.trigger.exists() {
                self.after
            } else {
                self.before
            }
        }
    }

    #[test]
    fn slower_superseded_sweep_preserves_earlier_captured_newer_balance_dashboard()
    -> Result<(), Box<dyn std::error::Error>> {
        let (now, tmp) = (1_765_000_000_u64, tempfile::TempDir::new()?);
        let home = tmp.path().to_string_lossy().into_owned();
        let (cache_root, snap_path) = (
            tmp.path().join(".cache"),
            tmp.path().join(".cache/pace/last-snapshot.json"),
        );
        let mut idx = crate::secret_store::AuthIndex::default();
        idx.upsert(crate::secret_store::AuthIndexEntry {
            provider_id: ProviderId::OpenRouter,
            account_label: "default".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: now,
            revision: 0,
        })?;
        crate::secret_store::save_auth_index_to_dir(&tmp.path().join(".config"), &idx)?;
        let store = crate::tier_b_balance::test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-slow");
        let cmd = crate::tier_b_balance::test_support::StubCurlRunner::new();
        cmd.on_url(
            crate::openrouter::OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":20.0,"limit_remaining":18.0,"limit_reset":"daily"}}"#,
        );
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let fp = crate::http_curl::hash_cred_generation("openrouter", b"fake-or-slow");
        let cache_hook = cache_root.clone();
        let snap_hook = snap_path.clone();
        let clock = FileTriggerClock {
            trigger: cache_root.join("pace/openrouter-balance.json"),
            before: now,
            after: now + 2,
        };
        let newer_snap = make_exhausted_or_snapshot(now + 1)?;
        let (web_fp, bud_fp, auth_fp) = (
            crate::web_telemetry::web_telemetry_state_fingerprint(&fs),
            crate::budgets::budgets_state_fingerprint(&fs),
            crate::secret_store::auth_index_state_fingerprint(&fs),
        );
        crate::history::set_under_history_lock_hook_for_test(move || {
            let _ = std::fs::write(
                cache_hook.join("pace/tier-b-slot-epochs.json"),
                r#"{"schema_version":1,"slots":{},"publish_seqs":{"openrouter:default":2}}"#,
            );
            let _ = std::fs::write(
                cache_hook.join("pace/openrouter-balance.json"),
                format!(
                    r#"{{"schema_version":2,"slots":{{"default":{{"fetched_at_unix_secs":{},"publish_seq":2,"cred_fingerprint":"{fp}","payload":{{"limit":20.0,"usage_daily":20.0,"limit_reset":"daily","is_free_tier":false}}}}}}}}"#,
                    now + 1
                ),
            );
            super::persist_cached_snapshot_file(
                snap_hook.to_string_lossy().as_ref(),
                &newer_snap,
                super::SnapshotCacheMeta {
                    claude_auth: crate::claude_pro::ClaudeSnapshotAuth::NonOauth,
                    web_state_fingerprint: web_fp,
                    budgets_fingerprint: bud_fp,
                    plugins_fingerprint: None,
                    auth_index_fingerprint: auth_fp,
                    tier_b_slot_gens: vec![test_or_slot_gen(fp, Some(now + 1), Some(2), Some(0))],
                },
            );
        });
        let snap_a = super::probe_live_and_persist(
            &fs,
            &cmd,
            &clock,
            Some(snap_path.to_string_lossy().as_ref()),
            None,
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &store,
            },
        );
        assert_eq!(snap_a.captured_at_unix_secs, now + 2);
        let loaded = super::load_cached_snapshot_at(
            &fs,
            &cmd,
            &pace_core::VirtualClock::new(now + 2),
            600,
            false,
        )
        .ok_or("valid T+1 dashboard must survive slower T+2 superseded sweep")?;
        assert_eq!(loaded.snapshot.captured_at_unix_secs, now + 1);
        assert_eq!(
            loaded.snapshot.bottleneck.as_ref().map(|b| b.used_percent),
            Some(100)
        );
        Ok(())
    }

    #[test]
    fn lock_failure_does_not_delete_existing_valid_dashboard()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cache_root = tmp.path().join(".cache");
        let pace_dir = cache_root.join("pace");
        let snap_path = pace_dir.join("last-snapshot.json");
        let mut idx = crate::secret_store::AuthIndex::default();
        idx.upsert(crate::secret_store::AuthIndexEntry {
            provider_id: ProviderId::OpenRouter,
            account_label: "default".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: now,
            revision: 0,
        })?;
        crate::secret_store::save_auth_index_to_dir(&tmp.path().join(".config"), &idx)?;
        let store = crate::tier_b_balance::test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-lockkeep");
        let cmd = crate::tier_b_balance::test_support::StubCurlRunner::new();
        cmd.on_url(
            crate::openrouter::OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":20.0,"limit_remaining":10.0,"limit_reset":"daily"}}"#,
        );
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let valid_snap = make_exhausted_or_snapshot(now)?;
        super::persist_cached_snapshot_file(
            snap_path.to_string_lossy().as_ref(),
            &valid_snap,
            super::SnapshotCacheMeta {
                claude_auth: crate::claude_pro::ClaudeSnapshotAuth::NonOauth,
                web_state_fingerprint: crate::web_telemetry::web_telemetry_state_fingerprint(&fs),
                budgets_fingerprint: crate::budgets::budgets_state_fingerprint(&fs),
                plugins_fingerprint: None,
                auth_index_fingerprint: crate::secret_store::auth_index_state_fingerprint(&fs),
                tier_b_slot_gens: Vec::new(),
            },
        );
        std::fs::create_dir_all(pace_dir.join("tier-b-cache.lock"))?;
        let snap = super::probe_live_and_persist(
            &fs,
            &cmd,
            &pace_core::VirtualClock::new(now),
            Some(snap_path.to_string_lossy().as_ref()),
            None,
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &store,
            },
        );
        let or_p = snap
            .providers
            .iter()
            .find(|p| p.id == ProviderId::OpenRouter)
            .ok_or("missing openrouter")?;
        assert!(matches!(or_p.state, ProviderState::Degraded { .. }));
        assert!(snap_path.exists());
        Ok(())
    }

    fn test_support_make_web_claude_with_budget(
        now: u64,
    ) -> Result<ProviderSnapshot, Box<dyn std::error::Error>> {
        Ok(ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: NonEmptyLabel::new("Claude Pro")?,
            short_code: NonEmptyLabel::new("Claude")?,
            account_label: Some(NonEmptyLabel::new("web-acct")?),
            account_active: None,
            source_health: SourceHealth::WebSession,
            detected_path: Some("/tmp/.cache/pace/web-telemetry/claude-pro.json".to_owned()),
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("Claude Web Max")?,
                windows: vec![pace_core::make_budget_quota_window(
                    pace_core::UsdAmount::new(2.0)?,
                    pace_core::UsdAmount::new(1.0)?,
                    pace_core::BudgetPeriod::Daily,
                    None,
                    now,
                    0,
                    Some(now),
                )?],
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: Some(pace_core::QuotaModel::SubscriptionWindow),
            credit_balances: Vec::new(),
        })
    }

    #[test]
    fn superseded_web_drops_account_scoped_budget_and_preserves_local_auth_failure()
    -> Result<(), Box<dyn std::error::Error>> {
        use pace_core::{BudgetConfig, BudgetPeriod, BudgetRule, UsdAmount};
        let (tmp, now) = (tempfile::TempDir::new()?, 1_765_000_000_u64);
        let home = tmp.path().to_string_lossy().into_owned();
        let (cfg, cache) = (tmp.path().join(".config"), tmp.path().join(".cache"));
        let (tel, proj) = (
            cache.join("pace/web-telemetry"),
            tmp.path().join(".claude/projects/p"),
        );
        std::fs::create_dir_all(&tel)?;
        std::fs::create_dir_all(&proj)?;
        std::fs::write(
            tel.join("claude-pro.json"),
            r#"{"schema_version":1,"provider":"claude_pro","source":"webview","plan_label":"Claude Web","account_label":"web-acct","captured_at_unix_secs":1765000000,"windows":[{"kind":"rolling_5h","used_ratio":0.1,"elapsed_ratio":0.5,"window_secs":18000}]}"#,
        )?;
        std::fs::write(
            proj.join("s.jsonl"),
            r#"{"type":"assistant","timestamp":"2025-12-06T09:00:00Z","message":{"id":"m1","model":"claude-sonnet-4-20250514","usage":{"input_tokens":1000000,"output_tokens":500000}}}"#,
        )?;
        let mut bcfg = BudgetConfig::default();
        bcfg.upsert(BudgetRule::new(
            ProviderId::ClaudePro,
            Some(NonEmptyLabel::new("web-acct")?),
            BudgetPeriod::Daily,
            UsdAmount::new(1.0)?,
        )?)?;
        crate::budgets::save_budgets_to_dir(&cfg, &bcfg)?;
        crate::history::set_under_history_lock_hook_for_test(move || {
            let _ = std::fs::write(
                tel.join("claude-pro.json"),
                r#"{"schema_version":1,"provider":"claude_pro","source":"webview","plan_label":"Claude Web","account_label":"other-acct","captured_at_unix_secs":1765000001,"windows":[{"kind":"rolling_5h","used_ratio":0.2,"elapsed_ratio":0.5,"window_secs":18000}]}"#,
            );
        });
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let snap = super::probe_live_and_persist(
            &fs,
            &crate::tier_b_balance::test_support::StubCurlRunner::new(),
            &pace_core::VirtualClock::new(now),
            None,
            None,
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &crate::secret_store::NullSecretStore,
            },
        );
        assert!(snap.providers.iter().any(|p| {
            p.id == ProviderId::ClaudePro && matches!(p.state, ProviderState::Unconfigured { .. })
        }));
        assert!(!cache.join("pace/allowance-history.json").exists());
        assert!(snap.providers.iter().any(|p| {
            p.id == ProviderId::Custom(pace_core::CustomProviderId::BUDGETS_CONFIG_ERROR)
                && matches!(&p.state, ProviderState::Degraded { reason } if reason.as_str().contains("web-acct"))
        }));

        // 2. Local AuthExpired diagnostic survives web sanitization on an unscoped budget provider.
        let mut web_p = test_support_make_web_claude_with_budget(now)?;
        web_p.last_attempt = Some(crate::cache::make_attempt_failure(
            pace_core::RefreshAttemptKind::AuthExpired,
            now,
            "Claude OAuth token expired",
        ));
        let recheck = crate::history::HistoryRecheck {
            web_ok: false,
            unchanged_web_providers: Some(std::collections::BTreeSet::new()),
            account_scoped_budget_windows: std::collections::BTreeSet::new(),
            auth_state: crate::history::AuthRecheckState::Ok,
            budgets_ok: true,
            plugins_state: crate::history::PluginsRecheckState::Ok,
            claude_statusline_state: crate::history::ClaudeStatuslineRecheckState::Ok {
                owner_instance_key: None,
            },
            lock_failed: false,
        };
        let sanitized = super::strip_superseded_web_providers(
            build_dashboard(now, vec![web_p]),
            &super::TierBSlotMap::new(),
            &crate::budgets::AttachedBudgetsMap::new(),
            &recheck,
            &super::PreWebLocalAttempts::new(),
        );
        let out_cp = sanitized
            .providers
            .iter()
            .find(|p| p.id == ProviderId::ClaudePro)
            .ok_or("missing sanitized claude")?;
        assert_eq!(
            out_cp.last_attempt.as_ref().map(|a| a.kind),
            Some(pace_core::RefreshAttemptKind::AuthExpired)
        );
        let warn = pace_core::extract_observed_warning(&sanitized).ok_or("expected warning")?;
        assert_eq!(
            warn.last_attempt.as_ref().map(|a| a.kind),
            Some(pace_core::RefreshAttemptKind::AuthExpired)
        );
        Ok(())
    }

    #[test]
    fn history_lock_failure_without_tier_b_slots_preserves_dashboard()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cache_root = tmp.path().join(".cache");
        let pace_dir = cache_root.join("pace");
        let snap_path = pace_dir.join("last-snapshot.json");
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let valid_snap = make_exhausted_or_snapshot(now)?;
        super::persist_cached_snapshot_file(
            snap_path.to_string_lossy().as_ref(),
            &valid_snap,
            super::SnapshotCacheMeta {
                claude_auth: crate::claude_pro::ClaudeSnapshotAuth::NonOauth,
                web_state_fingerprint: crate::web_telemetry::web_telemetry_state_fingerprint(&fs),
                budgets_fingerprint: crate::budgets::budgets_state_fingerprint(&fs),
                plugins_fingerprint: None,
                auth_index_fingerprint: crate::secret_store::auth_index_state_fingerprint(&fs),
                tier_b_slot_gens: Vec::new(),
            },
        );
        let before = std::fs::read(&snap_path)?;
        std::fs::create_dir_all(pace_dir.join("allowance-history.lock"))?;
        let _ = super::probe_live_and_persist(
            &fs,
            &crate::tier_b_balance::test_support::StubCurlRunner::new(),
            &pace_core::VirtualClock::new(now + 1),
            Some(snap_path.to_string_lossy().as_ref()),
            None,
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &crate::secret_store::NullSecretStore,
            },
        );
        assert_eq!(std::fs::read(&snap_path)?, before);
        Ok(())
    }

    #[test]
    fn clock_rollback_prevents_future_skewed_sweep_from_overwriting_corrected_dashboard()
    -> Result<(), Box<dyn std::error::Error>> {
        let (now, tmp) = (1_765_000_000_u64, tempfile::TempDir::new()?);
        let home = tmp.path().to_string_lossy().into_owned();
        let (cache_root, snap_path) = (
            tmp.path().join(".cache"),
            tmp.path().join(".cache/pace/last-snapshot.json"),
        );
        let mut idx = crate::secret_store::AuthIndex::default();
        idx.upsert(crate::secret_store::AuthIndexEntry {
            provider_id: ProviderId::OpenRouter,
            account_label: "default".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: now,
            revision: 0,
        })?;
        crate::secret_store::save_auth_index_to_dir(&tmp.path().join(".config"), &idx)?;
        let store = crate::tier_b_balance::test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-rollback-sweep");
        let cmd = crate::tier_b_balance::test_support::StubCurlRunner::new();
        cmd.on_url(
            crate::openrouter::OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":20.0,"limit_remaining":18.0,"limit_reset":"daily"}}"#,
        );
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let fp = crate::http_curl::hash_cred_generation("openrouter", b"fake-or-rollback-sweep");
        let cache_hook = cache_root.clone();
        let snap_hook = snap_path.clone();
        let clock = FileTriggerClock {
            trigger: cache_root.join("pace/openrouter-balance.json"),
            before: now + 3_600,
            after: now + 1,
        };
        let corrected = make_exhausted_or_snapshot(now)?;
        let (web_fp, bud_fp, auth_fp) = (
            crate::web_telemetry::web_telemetry_state_fingerprint(&fs),
            crate::budgets::budgets_state_fingerprint(&fs),
            crate::secret_store::auth_index_state_fingerprint(&fs),
        );
        crate::history::set_under_history_lock_hook_for_test(move || {
            let _ = std::fs::write(
                cache_hook.join("pace/tier-b-slot-epochs.json"),
                r#"{"schema_version":1,"slots":{"openrouter:default":0},"publish_seqs":{"openrouter:default":2},"unauth_seqs":{"openrouter:default":0}}"#,
            );
            let _ = std::fs::write(
                cache_hook.join("pace/openrouter-balance.json"),
                format!(
                    r#"{{"schema_version":2,"slots":{{"default":{{"fetched_at_unix_secs":{now},"publish_seq":2,"cred_fingerprint":"{fp}","payload":{{"limit":20.0,"usage_daily":20.0,"limit_reset":"daily","is_free_tier":false}}}}}}}}"#
                ),
            );
            super::persist_cached_snapshot_file(
                snap_hook.to_string_lossy().as_ref(),
                &corrected,
                super::SnapshotCacheMeta {
                    claude_auth: crate::claude_pro::ClaudeSnapshotAuth::NonOauth,
                    web_state_fingerprint: web_fp,
                    budgets_fingerprint: bud_fp,
                    plugins_fingerprint: None,
                    auth_index_fingerprint: auth_fp,
                    tier_b_slot_gens: vec![test_or_slot_gen(fp, Some(now), Some(2), Some(0))],
                },
            );
        });
        let snap_a = super::probe_live_and_persist(
            &fs,
            &cmd,
            &clock,
            Some(snap_path.to_string_lossy().as_ref()),
            None,
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &store,
            },
        );
        assert_eq!(snap_a.captured_at_unix_secs, now + 1);
        let loaded = super::load_cached_snapshot_at(
            &fs,
            &cmd,
            &pace_core::VirtualClock::new(now + 1),
            600,
            false,
        )
        .ok_or("corrected T dashboard must survive future-skewed sweep")?;
        assert_eq!(loaded.snapshot.captured_at_unix_secs, now);
        assert_eq!(
            loaded.snapshot.bottleneck.as_ref().map(|b| b.used_percent),
            Some(100)
        );
        Ok(())
    }

    #[test]
    fn superseded_web_drops_mid_sweep_window_reset_stale_warning()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let rolling_win = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::new(0.1)?,
            Some(Ratio::new(0.9)?),
            WindowDuration::ROLLING_5H,
            Some(now),
            None,
            None,
        )
        .with_resets_at(Some(now + 5));
        let weekly_win = make_quota_window(
            WindowKind::Weekly7d,
            None,
            Ratio::new(0.5)?,
            Some(Ratio::new(0.5)?),
            WindowDuration::WEEKLY_7D,
            Some(now),
            None,
            None,
        )
        .with_resets_at(Some(now + 100_000));
        let budget_win = make_quota_window(
            WindowKind::DailyApi,
            Some(NonEmptyLabel::new("Daily budget")?),
            Ratio::new(0.4)?,
            Some(Ratio::new(0.5)?),
            WindowDuration::DAILY_24H,
            Some(now),
            pace_core::UsdAmount::new(4.0).ok(),
            pace_core::UsdAmount::new(10.0).ok(),
        )
        .with_resets_at(Some(now + 43_200))
        .with_local_budget(true)
        .with_local_budget_live(true);
        let web_p = ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: NonEmptyLabel::new("Claude")?,
            short_code: NonEmptyLabel::new("Claude")?,
            account_label: Some(NonEmptyLabel::new("web-acct")?),
            account_active: None,
            source_health: SourceHealth::WebSession,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("Claude Web Max")?,
                windows: vec![rolling_win, weekly_win, budget_win],
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: Some(pace_core::QuotaModel::SubscriptionWindow),
            credit_balances: Vec::new(),
        };
        let advanced = super::advance_provider_to_now(
            web_p,
            now,
            now + 10,
            super::AdvanceLivePolicy::PreserveLive,
            "Quota window just reset; refreshing…",
        );
        assert_eq!(
            advanced
                .last_attempt
                .as_ref()
                .and_then(|a| a.detail.as_ref())
                .map(NonEmptyLabel::as_str),
            Some("Shorter window reset since last web sync")
        );
        let recheck = crate::history::HistoryRecheck {
            web_ok: false,
            unchanged_web_providers: Some(std::collections::BTreeSet::new()),
            account_scoped_budget_windows: std::collections::BTreeSet::new(),
            auth_state: crate::history::AuthRecheckState::Ok,
            budgets_ok: true,
            plugins_state: crate::history::PluginsRecheckState::Ok,
            claude_statusline_state: crate::history::ClaudeStatuslineRecheckState::Ok {
                owner_instance_key: None,
            },
            lock_failed: false,
        };
        let sanitized = super::strip_superseded_web_providers(
            build_dashboard(now + 10, vec![advanced]),
            &super::TierBSlotMap::new(),
            &crate::budgets::AttachedBudgetsMap::new(),
            &recheck,
            &super::PreWebLocalAttempts::new(),
        );
        let cp = sanitized
            .providers
            .iter()
            .find(|p| p.id == ProviderId::ClaudePro)
            .ok_or("missing claude")?;
        assert_eq!(cp.source_health, SourceHealth::LiveLocal);
        assert!(cp.last_attempt.is_none());
        let warn = pace_core::extract_observed_warning(&sanitized).ok_or("expected warning")?;
        assert!(warn.last_attempt.is_none());
        Ok(())
    }

    #[test]
    fn aged_ambient_cache_rehydration_marks_local_budget_snapshot_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let local_win = make_quota_window(
            WindowKind::DailyApi,
            Some(NonEmptyLabel::new("Daily budget")?),
            Ratio::new(0.4)?,
            Some(Ratio::new(0.5)?),
            WindowDuration::DAILY_24H,
            Some(now),
            pace_core::UsdAmount::new(4.0).ok(),
            pace_core::UsdAmount::new(10.0).ok(),
        )
        .with_resets_at(Some(now + 43_200))
        .with_local_budget(true)
        .with_local_budget_live(true);
        let snap = build_dashboard(
            now,
            vec![ProviderSnapshot {
                id: ProviderId::GrokUltra,
                display_name: NonEmptyLabel::new("Grok")?,
                short_code: NonEmptyLabel::new("Grok")?,
                account_label: None,
                account_active: None,
                source_health: SourceHealth::LiveLocal,
                detected_path: None,
                state: ProviderState::Active {
                    plan_label: NonEmptyLabel::new("Local budget")?,
                    windows: vec![local_win],
                    sparkline: Vec::new(),
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: Some(pace_core::QuotaModel::CreditBalance),
                credit_balances: Vec::new(),
            }],
        );
        let aged = super::advance_cached_snapshot_with_configured(
            snap,
            now + 660,
            &super::ConfiguredAccountSet::new(),
        );
        let p = aged
            .providers
            .iter()
            .find(|x| x.id == ProviderId::GrokUltra)
            .ok_or("missing grok")?;
        assert_eq!(p.source_health, SourceHealth::SnapshotCache);
        let ProviderState::Active { windows, .. } = &p.state else {
            return Err("expected active aged provider".into());
        };
        assert!(!windows[0].local_budget_live);
        assert_eq!(
            aged.bottleneck.as_ref().and_then(|b| b.source_health),
            Some(SourceHealth::SnapshotCache)
        );
        Ok(())
    }

    #[test]
    fn clock_rollback_before_publish_lock_preserves_corrected_dashboard()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cache_root = tmp.path().join(".cache");
        let pace_dir = cache_root.join("pace");
        let snap_path = pace_dir.join("last-snapshot.json");
        let mut idx = crate::secret_store::AuthIndex::default();
        idx.upsert(crate::secret_store::AuthIndexEntry {
            provider_id: ProviderId::OpenRouter,
            account_label: "default".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: now,
            revision: 0,
        })?;
        crate::secret_store::save_auth_index_to_dir(&tmp.path().join(".config"), &idx)?;
        let store = crate::tier_b_balance::test_support::MockSecretStore::new();
        store.insert(ProviderId::OpenRouter, "default", "fake-or-prelock");
        let inner = crate::tier_b_balance::test_support::StubCurlRunner::new();
        inner.on_url(
            crate::openrouter::OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":20.0,"limit_remaining":18.0,"limit_reset":"daily"}}"#,
        );
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let fp = crate::http_curl::hash_cred_generation("openrouter", b"fake-or-prelock");
        let high_left = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(2));
        let or_thread = std::sync::Arc::new(std::sync::Mutex::new(None));
        let rolled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let meta = super::SnapshotCacheMeta {
            claude_auth: crate::claude_pro::ClaudeSnapshotAuth::NonOauth,
            web_state_fingerprint: crate::web_telemetry::web_telemetry_state_fingerprint(&fs),
            budgets_fingerprint: crate::budgets::budgets_state_fingerprint(&fs),
            plugins_fingerprint: None,
            auth_index_fingerprint: crate::secret_store::auth_index_state_fingerprint(&fs),
            tier_b_slot_gens: vec![crate::tier_b_balance::CachedTierBSlotGen {
                provider_id: ProviderId::OpenRouter,
                account_label: "default".to_owned(),
                region: None,
                cred_fingerprint: fp.clone(),
                slot_epoch: 0,
                fetched_at_unix_secs: Some(now),
                publish_seq: Some(2),
                unauth_seq: Some(0),
                balance_cache_schema: crate::tier_b_balance::TIER_B_BALANCE_CACHE_SCHEMA_VERSION,
            }],
        };
        let clock = RollbackCountdownClock {
            high_left: std::sync::Arc::clone(&high_left),
            or_thread: std::sync::Arc::clone(&or_thread),
            high: now + 3_600,
            low: now + 1,
        };
        let cmd = RollbackOnOpenRouterCurl {
            inner,
            high_left,
            or_thread,
            rolled,
            pace_dir,
            snap_path: snap_path.clone(),
            corrected: make_exhausted_or_snapshot(now)?,
            meta,
            fp,
            now,
        };
        let snap_a = super::probe_live_and_persist(
            &fs,
            &cmd,
            &clock,
            Some(snap_path.to_string_lossy().as_ref()),
            None,
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &store,
            },
        );
        let or_a = snap_a
            .providers
            .iter()
            .find(|p| p.id == ProviderId::OpenRouter)
            .ok_or("missing openrouter")?;
        assert!(matches!(or_a.state, ProviderState::Degraded { .. }));
        assert_eq!(snap_a.captured_at_unix_secs, now + 1);
        let loaded = super::load_cached_snapshot_at(
            &fs,
            &crate::tier_b_balance::test_support::StubCurlRunner::new(),
            &pace_core::VirtualClock::new(now + 1),
            600,
            false,
        )
        .ok_or("corrected T dashboard must survive pre-lock rollback abort")?;
        assert_eq!(loaded.snapshot.captured_at_unix_secs, now);
        assert_eq!(
            loaded.snapshot.bottleneck.as_ref().map(|b| b.used_percent),
            Some(100)
        );
        Ok(())
    }

    struct RollbackCountdownClock {
        high_left: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        or_thread: std::sync::Arc<std::sync::Mutex<Option<std::thread::ThreadId>>>,
        high: u64,
        low: u64,
    }
    impl pace_core::Clock for RollbackCountdownClock {
        fn now_unix_secs(&self) -> u64 {
            let target = self.or_thread.lock().ok().and_then(|g| *g);
            let Some(tid) = target else {
                return self.high;
            };
            if std::thread::current().id() != tid {
                return self.low;
            }
            let cur = self.high_left.load(std::sync::atomic::Ordering::SeqCst);
            if cur > 0 {
                let _ = self.high_left.compare_exchange(
                    cur,
                    cur - 1,
                    std::sync::atomic::Ordering::SeqCst,
                    std::sync::atomic::Ordering::SeqCst,
                );
                self.high
            } else {
                self.low
            }
        }
    }

    struct RollbackOnOpenRouterCurl {
        inner: crate::tier_b_balance::test_support::StubCurlRunner,
        high_left: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        or_thread: std::sync::Arc<std::sync::Mutex<Option<std::thread::ThreadId>>>,
        rolled: std::sync::Arc<std::sync::atomic::AtomicBool>,
        pace_dir: std::path::PathBuf,
        snap_path: std::path::PathBuf,
        corrected: pace_core::DashboardSnapshot,
        meta: super::SnapshotCacheMeta,
        fp: String,
        now: u64,
    }
    impl pace_core::CommandRunner for RollbackOnOpenRouterCurl {
        fn run(
            &self,
            program: &str,
            args: &[&str],
            timeout_ms: u64,
        ) -> Result<pace_core::CommandOutput, pace_core::CommandError> {
            self.run_with_stdin(program, args, "", timeout_ms)
        }
        fn run_with_stdin(
            &self,
            program: &str,
            args: &[&str],
            stdin: &str,
            timeout_ms: u64,
        ) -> Result<pace_core::CommandOutput, pace_core::CommandError> {
            let out = self.inner.run_with_stdin(program, args, stdin, timeout_ms);
            if stdin.contains(crate::openrouter::OPENROUTER_KEY_URL)
                && !self.rolled.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                let _ = std::fs::create_dir_all(&self.pace_dir);
                let _ = std::fs::write(
                    self.pace_dir.join("openrouter-balance.json"),
                    format!(
                        r#"{{"schema_version":2,"slots":{{"default":{{"fetched_at_unix_secs":{},"publish_seq":2,"cred_fingerprint":"{}","payload":{{"limit":20.0,"usage_daily":20.0,"limit_reset":"daily","is_free_tier":false}}}}}}}}"#,
                        self.now, self.fp
                    ),
                );
                super::persist_cached_snapshot_file(
                    self.snap_path.to_string_lossy().as_ref(),
                    &self.corrected,
                    self.meta.clone(),
                );
                self.high_left.store(2, std::sync::atomic::Ordering::SeqCst);
                if let Ok(mut guard) = self.or_thread.lock() {
                    *guard = Some(std::thread::current().id());
                }
            }
            out
        }
    }

    fn opencode_local_stale_snapshot(
        now: u64,
        msg: &str,
    ) -> Result<ProviderSnapshot, Box<dyn std::error::Error>> {
        Ok(ProviderSnapshot {
            id: ProviderId::OpenCodeGo,
            display_name: NonEmptyLabel::new("OpenCode Go")?,
            short_code: NonEmptyLabel::new("Go")?,
            account_label: None,
            account_active: None,
            source_health: SourceHealth::SnapshotCache,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("Go")?,
                windows: vec![make_quota_window(
                    WindowKind::Weekly7d,
                    None,
                    Ratio::new(0.1)?,
                    Some(Ratio::new(0.5)?),
                    WindowDuration::WEEKLY_7D,
                    Some(now - 700),
                    None,
                    None,
                )],
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: Some(pace_core::RefreshAttempt {
                kind: pace_core::RefreshAttemptKind::Stale,
                attempted_at_unix_secs: now,
                detail: Some(NonEmptyLabel::new(msg)?),
                retry_after_unix_secs: None,
            }),
            reset_tokens: None,
            quota_model: Some(pace_core::QuotaModel::SubscriptionWindow),
            credit_balances: Vec::new(),
        })
    }

    #[test]
    fn superseded_web_preserves_local_opencode_stale_diagnostic()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let tel_dir = tmp.path().join(".cache/pace/web-telemetry");
        std::fs::create_dir_all(&tel_dir)?;
        std::fs::write(
            tel_dir.join("opencode-go.json"),
            format!(
                r#"{{"schema_version":1,"provider":"opencode_go","source":"webview","plan_label":"Go Web","account_label":"web-acct","captured_at_unix_secs":{},"windows":[{{"kind":"weekly_7d","used_ratio":0.2,"elapsed_ratio":0.5,"window_secs":604800}}]}}"#,
                now - 660
            ),
        )?;
        let budget_win = make_quota_window(
            WindowKind::DailyApi,
            Some(NonEmptyLabel::new("Daily budget")?),
            Ratio::new(0.4)?,
            Some(Ratio::new(0.5)?),
            WindowDuration::DAILY_24H,
            Some(now),
            pace_core::UsdAmount::new(4.0).ok(),
            pace_core::UsdAmount::new(10.0).ok(),
        )
        .with_resets_at(Some(now + 43_200))
        .with_local_budget(true)
        .with_local_budget_live(true);
        let msg = "Shorter window reset since last allowance observation";
        let local_p = opencode_local_stale_snapshot(now, msg)?;
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let mut merged = crate::web_telemetry::merge_with_web_telemetry(
            &fs,
            &pace_core::VirtualClock::new(now),
            local_p,
        );
        if let ProviderState::Active { windows, .. } = &mut merged.state {
            windows.push(budget_win);
        }
        let recheck = crate::history::HistoryRecheck {
            web_ok: false,
            unchanged_web_providers: Some(std::collections::BTreeSet::new()),
            account_scoped_budget_windows: std::collections::BTreeSet::new(),
            auth_state: crate::history::AuthRecheckState::Ok,
            budgets_ok: true,
            plugins_state: crate::history::PluginsRecheckState::Ok,
            claude_statusline_state: crate::history::ClaudeStatuslineRecheckState::Ok {
                owner_instance_key: None,
            },
            lock_failed: false,
        };
        let sanitized = super::strip_superseded_web_providers(
            build_dashboard(now, vec![merged]),
            &super::TierBSlotMap::new(),
            &crate::budgets::AttachedBudgetsMap::new(),
            &recheck,
            &super::PreWebLocalAttempts::new(),
        );
        let oc = sanitized
            .providers
            .iter()
            .find(|p| p.id == ProviderId::OpenCodeGo)
            .ok_or("missing opencode")?;
        assert_eq!(
            oc.last_attempt
                .as_ref()
                .and_then(|a| a.detail.as_ref())
                .map(NonEmptyLabel::as_str),
            Some(msg)
        );
        let warn = pace_core::extract_observed_warning(&sanitized).ok_or("expected warning")?;
        assert_eq!(
            warn.last_attempt.as_ref().map(|a| a.kind),
            Some(pace_core::RefreshAttemptKind::Stale)
        );
        Ok(())
    }

    #[test]
    fn superseded_web_preserves_gemini_and_usage_json_local_stale_diagnostics()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let tel_dir = tmp.path().join(".cache/pace/web-telemetry");
        std::fs::create_dir_all(&tel_dir)?;
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let recheck = crate::history::HistoryRecheck {
            web_ok: false,
            unchanged_web_providers: Some(std::collections::BTreeSet::new()),
            account_scoped_budget_windows: std::collections::BTreeSet::new(),
            auth_state: crate::history::AuthRecheckState::Ok,
            budgets_ok: true,
            plugins_state: crate::history::PluginsRecheckState::Ok,
            claude_statusline_state: crate::history::ClaudeStatuslineRecheckState::Ok {
                owner_instance_key: None,
            },
            lock_failed: false,
        };
        let cases = [
            (
                ProviderId::GoogleUltra,
                "google_ultra",
                "google-ultra.json",
                "Shorter Gemini window reset since last cached observation",
            ),
            (
                ProviderId::OpenCodeGo,
                "opencode_go",
                "opencode-go.json",
                "Shorter window reset since last cached observation",
            ),
        ];
        for (id, slug, file, msg) in cases {
            std::fs::write(
                tel_dir.join(file),
                format!(
                    r#"{{"schema_version":1,"provider":"{slug}","source":"webview","plan_label":"Web","account_label":"web-acct","captured_at_unix_secs":{},"windows":[{{"kind":"weekly_7d","used_ratio":0.2,"elapsed_ratio":0.5,"window_secs":604800}}]}}"#,
                    now - 660
                ),
            )?;
            let mut local_p = opencode_local_stale_snapshot(now, msg)?;
            local_p.id = id;
            let mut merged = crate::web_telemetry::merge_with_web_telemetry(
                &fs,
                &pace_core::VirtualClock::new(now),
                local_p,
            );
            assert_eq!(merged.source_health, SourceHealth::WebSession);
            if let ProviderState::Active { windows, .. } = &mut merged.state {
                windows.push(
                    make_quota_window(
                        WindowKind::DailyApi,
                        Some(NonEmptyLabel::new("Daily budget")?),
                        Ratio::new(0.4)?,
                        Some(Ratio::new(0.5)?),
                        WindowDuration::DAILY_24H,
                        Some(now),
                        pace_core::UsdAmount::new(4.0).ok(),
                        pace_core::UsdAmount::new(10.0).ok(),
                    )
                    .with_resets_at(Some(now + 43_200))
                    .with_local_budget(true)
                    .with_local_budget_live(true),
                );
            }
            let sanitized = super::strip_superseded_web_providers(
                build_dashboard(now, vec![merged]),
                &super::TierBSlotMap::new(),
                &crate::budgets::AttachedBudgetsMap::new(),
                &recheck,
                &super::PreWebLocalAttempts::new(),
            );
            let prov = sanitized
                .providers
                .iter()
                .find(|p| p.id == id)
                .ok_or("missing provider")?;
            assert_eq!(
                prov.last_attempt
                    .as_ref()
                    .and_then(|a| a.detail.as_ref())
                    .map(NonEmptyLabel::as_str),
                Some(msg)
            );
            let warn = pace_core::extract_observed_warning(&sanitized).ok_or("expected warning")?;
            assert_eq!(
                warn.last_attempt.as_ref().map(|a| a.kind),
                Some(pace_core::RefreshAttemptKind::Stale)
            );
        }
        Ok(())
    }

    #[test]
    fn warm_cache_preserves_fresh_local_budget_on_grace_provider_until_aged()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let local_win = make_quota_window(
            WindowKind::DailyApi,
            Some(NonEmptyLabel::new("Daily budget")?),
            Ratio::new(0.4)?,
            Some(Ratio::new(0.5)?),
            WindowDuration::DAILY_24H,
            Some(now - 30),
            pace_core::UsdAmount::new(4.0).ok(),
            pace_core::UsdAmount::new(10.0).ok(),
        )
        .with_resets_at(Some(now + 43_200))
        .with_local_budget(true)
        .with_local_budget_live(true);
        let grace_credit = pace_core::CreditBalanceEntry::new(
            "USD",
            Some(12.5),
            Some(12.5),
            Some(0.0),
            None,
            Some(now - 700),
        )
        .into_iter()
        .collect();
        let snap = build_dashboard(
            now,
            vec![ProviderSnapshot {
                id: ProviderId::Kimi,
                display_name: NonEmptyLabel::new("Kimi")?,
                short_code: NonEmptyLabel::new("Kimi")?,
                account_label: Some(NonEmptyLabel::new("default")?),
                account_active: None,
                source_health: SourceHealth::SnapshotCache,
                detected_path: None,
                state: ProviderState::Active {
                    plan_label: NonEmptyLabel::new("Moonshot (USD)")?,
                    windows: vec![local_win],
                    sparkline: Vec::new(),
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: Some(pace_core::QuotaModel::CreditBalance),
                credit_balances: grace_credit,
            }],
        );
        let warm = super::advance_cached_snapshot_with_configured(
            snap,
            now + 1,
            &super::ConfiguredAccountSet::new(),
        );
        let warm_p = warm
            .providers
            .iter()
            .find(|x| x.id == ProviderId::Kimi)
            .ok_or("missing warm kimi")?;
        let ProviderState::Active { windows: ww, .. } = &warm_p.state else {
            return Err("expected warm active provider".into());
        };
        assert!(ww[0].local_budget_live);
        assert_eq!(
            warm.bottleneck.as_ref().and_then(|b| b.source_health),
            Some(SourceHealth::LiveLocal)
        );
        let aged = super::advance_cached_snapshot_with_configured(
            warm,
            now + 660,
            &super::ConfiguredAccountSet::new(),
        );
        let aged_p = aged
            .providers
            .iter()
            .find(|x| x.id == ProviderId::Kimi)
            .ok_or("missing aged kimi")?;
        let ProviderState::Active { windows: aw, .. } = &aged_p.state else {
            return Err("expected aged active provider".into());
        };
        assert!(!aw[0].local_budget_live);
        assert_eq!(
            aged.bottleneck.as_ref().and_then(|b| b.source_health),
            Some(SourceHealth::SnapshotCache)
        );
        Ok(())
    }

    struct LockedOutSecretStore;

    impl pace_core::SecretStore for LockedOutSecretStore {
        fn get(
            &self,
            _provider: ProviderId,
            _account: &str,
        ) -> Result<Option<String>, pace_core::SecretStoreError> {
            Err(pace_core::SecretStoreError::PermissionDenied(
                "denied".to_owned(),
            ))
        }
        fn set(
            &self,
            _provider: ProviderId,
            _account: &str,
            _secret: &str,
        ) -> Result<(), pace_core::SecretStoreError> {
            Err(pace_core::SecretStoreError::PermissionDenied(
                "denied".to_owned(),
            ))
        }
        fn delete(
            &self,
            _provider: ProviderId,
            _account: &str,
        ) -> Result<bool, pace_core::SecretStoreError> {
            Err(pace_core::SecretStoreError::PermissionDenied(
                "denied".to_owned(),
            ))
        }
    }

    #[test]
    fn slower_keychain_denied_sweep_does_not_overwrite_newer_valid_dashboard()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cfg_root = tmp.path().join(".config");
        let cache_root = tmp.path().join(".cache");
        let pace_dir = cache_root.join("pace");
        let snap_path = pace_dir.join("last-snapshot.json");
        std::fs::create_dir_all(&pace_dir)?;
        let mut idx = crate::secret_store::AuthIndex::default();
        idx.upsert(crate::secret_store::AuthIndexEntry {
            provider_id: ProviderId::OpenRouter,
            account_label: "default".to_owned(),
            region: None,
            key_scope: None,
            updated_at_unix_secs: now,
            revision: 0,
        })?;
        crate::secret_store::save_auth_index_to_dir(&cfg_root, &idx)?;
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let cmd = crate::tier_b_balance::test_support::StubCurlRunner::new();
        let fp = crate::http_curl::hash_cred_generation("openrouter", b"fake-or-ok");
        let valid_snap = make_exhausted_or_snapshot(now)?;
        let (web_fp, bud_fp, auth_fp) = (
            crate::web_telemetry::web_telemetry_state_fingerprint(&fs),
            crate::budgets::budgets_state_fingerprint(&fs),
            crate::secret_store::auth_index_state_fingerprint(&fs),
        );
        let pace_hook = pace_dir;
        let snap_hook = snap_path.clone();
        crate::history::set_under_history_lock_hook_for_test(move || {
            let _ = std::fs::write(
                pace_hook.join("openrouter-balance.json"),
                format!(
                    r#"{{"schema_version":2,"slots":{{"default":{{"fetched_at_unix_secs":{now},"publish_seq":1,"unauth_seq":0,"cred_fingerprint":"{fp}","payload":{{"limit":20.0,"usage_daily":20.0,"limit_reset":"daily","is_free_tier":false}}}}}},"slot_publish_seqs":{{"default":1}}}}"#
                ),
            );
            super::persist_cached_snapshot_file(
                snap_hook.to_string_lossy().as_ref(),
                &valid_snap,
                super::SnapshotCacheMeta {
                    claude_auth: crate::claude_pro::ClaudeSnapshotAuth::NonOauth,
                    web_state_fingerprint: web_fp,
                    budgets_fingerprint: bud_fp,
                    plugins_fingerprint: None,
                    auth_index_fingerprint: auth_fp,
                    tier_b_slot_gens: vec![crate::tier_b_balance::CachedTierBSlotGen {
                        provider_id: ProviderId::OpenRouter,
                        account_label: "default".to_owned(),
                        region: None,
                        cred_fingerprint: fp,
                        slot_epoch: 0,
                        fetched_at_unix_secs: Some(now),
                        publish_seq: Some(1),
                        unauth_seq: Some(0),
                        balance_cache_schema:
                            crate::tier_b_balance::TIER_B_BALANCE_CACHE_SCHEMA_VERSION,
                    }],
                },
            );
        });
        let _ = super::probe_live_and_persist(
            &fs,
            &cmd,
            &pace_core::VirtualClock::new(now + 2),
            Some(snap_path.to_string_lossy().as_ref()),
            None,
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &LockedOutSecretStore,
            },
        );
        let loaded = super::load_cached_snapshot_at(
            &fs,
            &cmd,
            &pace_core::VirtualClock::new(now + 2),
            600,
            false,
        )
        .ok_or("valid dashboard must survive slower degraded sweep")?;
        assert_eq!(
            loaded.snapshot.bottleneck.as_ref().map(|b| b.used_percent),
            Some(100)
        );
        Ok(())
    }

    #[test]
    fn simultaneous_web_and_budget_change_preserves_local_stale_warning()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let tel_dir = tmp.path().join(".cache/pace/web-telemetry");
        std::fs::create_dir_all(&tel_dir)?;
        std::fs::write(
            tel_dir.join("opencode-go.json"),
            format!(
                r#"{{"schema_version":1,"provider":"opencode_go","source":"webview","plan_label":"Web","account_label":"web-acct","captured_at_unix_secs":{},"windows":[{{"kind":"weekly_7d","used_ratio":0.2,"elapsed_ratio":0.5,"window_secs":604800}}]}}"#,
                now - 660
            ),
        )?;
        let msg = "Shorter window reset since last cached observation";
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let mut merged = crate::web_telemetry::merge_with_web_telemetry(
            &fs,
            &pace_core::VirtualClock::new(now),
            opencode_local_stale_snapshot(now, msg)?,
        );
        assert_eq!(merged.source_health, SourceHealth::WebSession);
        if let ProviderState::Active { windows, .. } = &mut merged.state {
            windows.push(
                make_quota_window(
                    WindowKind::DailyApi,
                    Some(NonEmptyLabel::new("Daily budget")?),
                    Ratio::new(0.4)?,
                    Some(Ratio::new(0.5)?),
                    WindowDuration::DAILY_24H,
                    Some(now),
                    pace_core::UsdAmount::new(4.0).ok(),
                    pace_core::UsdAmount::new(10.0).ok(),
                )
                .with_resets_at(Some(now + 43_200))
                .with_local_budget(true)
                .with_local_budget_live(true),
            );
        }
        let recheck = crate::history::HistoryRecheck {
            web_ok: false,
            unchanged_web_providers: Some(std::collections::BTreeSet::new()),
            account_scoped_budget_windows: std::collections::BTreeSet::new(),
            auth_state: crate::history::AuthRecheckState::Ok,
            budgets_ok: false,
            plugins_state: crate::history::PluginsRecheckState::Ok,
            claude_statusline_state: crate::history::ClaudeStatuslineRecheckState::Ok {
                owner_instance_key: None,
            },
            lock_failed: false,
        };
        let after_web = super::strip_superseded_web_providers(
            build_dashboard(now, vec![merged]),
            &super::TierBSlotMap::new(),
            &crate::budgets::AttachedBudgetsMap::new(),
            &recheck,
            &super::PreWebLocalAttempts::new(),
        );
        let after_both = super::strip_superseded_local_budgets(
            after_web,
            &super::TierBSlotMap::new(),
            &crate::budgets::AttachedBudgetsMap::new(),
        );
        let oc = after_both
            .providers
            .iter()
            .find(|p| p.id == ProviderId::OpenCodeGo)
            .ok_or("missing opencode")?;
        assert_eq!(
            oc.last_attempt
                .as_ref()
                .and_then(|a| a.detail.as_ref())
                .map(NonEmptyLabel::as_str),
            Some(msg)
        );
        Ok(())
    }

    #[test]
    fn expired_sibling_budget_preserves_fresh_monthly_local_budget_live()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let daily = make_quota_window(
            WindowKind::DailyApi,
            Some(NonEmptyLabel::new("Daily budget")?),
            Ratio::new(0.2)?,
            Some(Ratio::new(0.9)?),
            WindowDuration::DAILY_24H,
            Some(now),
            pace_core::UsdAmount::new(2.0).ok(),
            pace_core::UsdAmount::new(10.0).ok(),
        )
        .with_resets_at(Some(now + 1))
        .with_local_budget(true)
        .with_local_budget_live(true);
        let monthly = make_quota_window(
            WindowKind::Monthly,
            Some(NonEmptyLabel::new("Monthly budget")?),
            Ratio::new(0.5)?,
            Some(Ratio::new(0.5)?),
            WindowDuration::MONTHLY_30D,
            Some(now),
            pace_core::UsdAmount::new(50.0).ok(),
            pace_core::UsdAmount::new(100.0).ok(),
        )
        .with_resets_at(Some(now + 1_000_000))
        .with_local_budget(true)
        .with_local_budget_live(true);
        let snap = build_dashboard(
            now,
            vec![ProviderSnapshot {
                id: ProviderId::GrokUltra,
                display_name: NonEmptyLabel::new("Grok")?,
                short_code: NonEmptyLabel::new("Grok")?,
                account_label: None,
                account_active: None,
                source_health: SourceHealth::LiveLocal,
                detected_path: None,
                state: ProviderState::Active {
                    plan_label: NonEmptyLabel::new("Local budget")?,
                    windows: vec![daily, monthly],
                    sparkline: Vec::new(),
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: Some(pace_core::QuotaModel::CreditBalance),
                credit_balances: Vec::new(),
            }],
        );
        let adv = super::advance_cached_snapshot_with_configured(
            snap,
            now + 2,
            &super::ConfiguredAccountSet::new(),
        );
        let g = adv
            .providers
            .iter()
            .find(|p| p.id == ProviderId::GrokUltra)
            .ok_or("missing grok")?;
        let ProviderState::Active { windows: aw, .. } = &g.state else {
            return Err("expected surviving monthly window".into());
        };
        assert_eq!(aw.len(), 1);
        assert_eq!(aw[0].kind, WindowKind::Monthly);
        assert!(aw[0].local_budget_live);
        assert_eq!(
            adv.bottleneck.as_ref().and_then(|b| b.source_health),
            Some(SourceHealth::LiveLocal)
        );
        Ok(())
    }

    #[test]
    fn probe_ambient_with_none_cache_root_does_not_write_or_unlink_snapshot()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let pace_dir = tmp.path().join(".cache/pace");
        let snap_path = pace_dir.join("last-snapshot.json");
        std::fs::create_dir_all(&pace_dir)?;
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let cmd = super::NullCommandRunner;
        let clock = pace_core::VirtualClock::new(now);
        let _ = super::probe_ambient_with(&fs, &cmd, &clock, None, false, || false);
        assert!(!snap_path.exists());
        std::fs::write(&snap_path, "not-json")?;
        let _ = super::probe_ambient_with(&fs, &cmd, &clock, None, false, || false);
        assert_eq!(std::fs::read_to_string(&snap_path)?, "not-json");
        Ok(())
    }

    struct SeededFingerprints {
        web: String,
        budgets: Option<String>,
        auth: Option<String>,
    }

    fn seed_recovered_or_dashboard(
        pace_dir: &std::path::Path,
        snap_path: &std::path::Path,
        fs: &crate::fs_adapter::RealFileSystem,
        fp: &str,
        now: u64,
    ) -> Result<SeededFingerprints, Box<dyn std::error::Error>> {
        std::fs::write(
            pace_dir.join("tier-b-slot-epochs.json"),
            r#"{"schema_version":1,"slots":{"openrouter:default":0},"unauth_seqs":{"openrouter:default":1}}"#,
        )?;
        std::fs::write(
            pace_dir.join("openrouter-balance.json"),
            format!(
                r#"{{"schema_version":2,"slots":{{"default":{{"fetched_at_unix_secs":{now},"publish_seq":2,"unauth_seq":1,"cred_fingerprint":"{fp}","payload":{{"limit":20.0,"usage_daily":20.0,"limit_reset":"daily","is_free_tier":false}}}}}},"slot_publish_seqs":{{"default":2}}}}"#
            ),
        )?;
        let (web_fp, bud_fp, auth_fp) = (
            crate::web_telemetry::web_telemetry_state_fingerprint(fs),
            crate::budgets::budgets_state_fingerprint(fs),
            crate::secret_store::auth_index_state_fingerprint(fs),
        );
        let recovered = make_exhausted_or_snapshot(now)?;
        super::persist_cached_snapshot_file(
            snap_path.to_string_lossy().as_ref(),
            &recovered,
            super::SnapshotCacheMeta {
                claude_auth: crate::claude_pro::ClaudeSnapshotAuth::NonOauth,
                web_state_fingerprint: web_fp.clone(),
                budgets_fingerprint: bud_fp.clone(),
                plugins_fingerprint: None,
                auth_index_fingerprint: auth_fp.clone(),
                tier_b_slot_gens: vec![crate::tier_b_balance::CachedTierBSlotGen {
                    provider_id: ProviderId::OpenRouter,
                    account_label: "default".to_owned(),
                    region: None,
                    cred_fingerprint: fp.to_owned(),
                    slot_epoch: 0,
                    fetched_at_unix_secs: Some(now),
                    publish_seq: Some(2),
                    unauth_seq: Some(1),
                    balance_cache_schema:
                        crate::tier_b_balance::TIER_B_BALANCE_CACHE_SCHEMA_VERSION,
                }],
            },
        );
        Ok(SeededFingerprints {
            web: web_fp,
            budgets: bud_fp,
            auth: auth_fp,
        })
    }

    fn make_delayed_or_auth_expired_sweep(
        fp: String,
        now: u64,
    ) -> Result<(pace_core::DashboardSnapshot, super::TierBSlotMap), Box<dyn std::error::Error>>
    {
        let mut auth_exp = super::make_degraded(
            ProviderId::OpenRouter,
            None,
            "OpenRouter API key rejected (HTTP 401)",
        )
        .with_last_attempt(Some(pace_core::RefreshAttempt {
            kind: pace_core::RefreshAttemptKind::AuthExpired,
            attempted_at_unix_secs: now - 1,
            detail: Some(NonEmptyLabel::new("HTTP 401")?),
            retry_after_unix_secs: Some(now + 299),
        }));
        auth_exp.account_label = Some(NonEmptyLabel::new("default")?);
        let sweep = build_dashboard(now + 2, vec![auth_exp]);
        let slots = super::TierBSlotMap::from([(
            (ProviderId::OpenRouter, "default".to_owned()),
            super::TierBProbedSlot {
                provider: ProviderId::OpenRouter,
                account_label: "default".to_owned(),
                region: None,
                key_scope: None,
                revision: 0,
                cred_fingerprint: Some(fp),
                slot_epoch: Some(0),
                balance_observed_at: None,
                balance_publish_seq: None,
                pre_unauth_seq: None,
                pre_publish_floor: 0,
                pre_slot_publish_seq: None,
                aborted_mid_sweep: false,
            },
        )]);
        Ok((sweep, slots))
    }

    #[test]
    fn delayed_auth_expired_sweep_does_not_overwrite_newer_recovery_dashboard()
    -> Result<(), Box<dyn std::error::Error>> {
        let (now, tmp) = (1_765_000_000_u64, tempfile::TempDir::new()?);
        let (home, cache_root) = (
            tmp.path().to_string_lossy().into_owned(),
            tmp.path().join(".cache"),
        );
        let (pace_dir, snap_path) = (
            cache_root.join("pace"),
            cache_root.join("pace/last-snapshot.json"),
        );
        std::fs::create_dir_all(&pace_dir)?;
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let cmd = crate::tier_b_balance::test_support::StubCurlRunner::new();
        let fp = crate::http_curl::hash_cred_generation("openrouter", b"fake-or-rec");
        let seeded = seed_recovered_or_dashboard(&pace_dir, &snap_path, &fs, &fp, now)?;
        let (web_fp, bud_fp, auth_fp) = (seeded.web, seeded.budgets, seeded.auth);
        let (mut sweep_a, slots) = make_delayed_or_auth_expired_sweep(fp, now)?;
        let (empty_web, empty_budgets, empty_pre) = (
            std::collections::BTreeMap::new(),
            crate::budgets::AttachedBudgetsMap::new(),
            super::PreWebLocalAttempts::new(),
        );
        let fps = super::SweepFingerprints {
            pre_web: &web_fp,
            post_web: &web_fp,
            pre_web_by_provider: &empty_web,
            post_web_by_provider: &empty_web,
            pre_auth: &auth_fp,
            post_auth: &auth_fp,
            pre_budgets: &bud_fp,
            post_budgets: &bud_fp,
            pre_plugins: &None,
            post_plugins: &None,
            observed_claude_sl: &None,
            post_claude_sl: &None,
            claude_statusline_owner: None,
            attached_budgets: &empty_budgets,
            pre_web_local_attempts: &empty_pre,
        };
        let clock_2 = pace_core::VirtualClock::new(now + 2);
        let snap_s = snap_path.to_string_lossy();
        let outcome = super::recheck_history_and_unauth_conflicts(
            &fs,
            &clock_2,
            &cache_root,
            &mut sweep_a,
            &slots,
            &fps,
            false,
            |snap_ref, r, disk| {
                let ok = r.web_ok && r.auth_ok() && r.budgets_ok && r.plugins_ok();
                super::commit_snapshot_cache_decision(
                    &fs,
                    Some(snap_s.as_ref()),
                    snap_ref,
                    &slots,
                    crate::claude_pro::ClaudeSnapshotAuth::NonOauth,
                    &fps,
                    disk,
                    ok,
                );
            },
        );
        assert_eq!(
            outcome.recheck.auth_state,
            crate::history::AuthRecheckState::SupersededOnly
        );
        let loaded = super::load_cached_snapshot_at(&fs, &cmd, &clock_2, 600, false)
            .ok_or("recovery dashboard must survive delayed AuthExpired sweep")?;
        assert_eq!(loaded.snapshot.captured_at_unix_secs, now);
        assert_eq!(
            loaded.snapshot.bottleneck.as_ref().map(|b| b.used_percent),
            Some(100)
        );
        Ok(())
    }

    struct LocalStaleOpenCodeAdapter {
        now: u64,
        msg: &'static str,
    }

    impl super::ProviderAdapter for LocalStaleOpenCodeAdapter {
        fn descriptor(&self) -> super::ProviderDescriptor {
            ProviderId::OpenCodeGo.descriptor()
        }
        fn detect_presence(&self, _fs: &dyn pace_core::FileSystem) -> Option<String> {
            None
        }
        fn probe(&self, _ctx: &super::ProviderProbeContext<'_>) -> super::ProviderProbeOutcome {
            let snap = opencode_local_stale_snapshot(self.now, self.msg)
                .unwrap_or_else(|_| super::make_degraded(ProviderId::OpenCodeGo, None, "err"));
            super::ProviderProbeOutcome::new(snap)
        }
    }

    #[test]
    fn superseded_web_with_competing_web_stale_restores_local_stale_diagnostic()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let tel_dir = tmp.path().join(".cache/pace/web-telemetry");
        std::fs::create_dir_all(&tel_dir)?;
        std::fs::write(
            tel_dir.join("opencode-go.json"),
            format!(
                r#"{{"schema_version":1,"provider":"opencode_go","source":"webview","plan_label":"Web","account_label":"web-acct","captured_at_unix_secs":{},"windows":[{{"kind":"rolling_5h","used_ratio":0.1,"resets_at_unix":{},"window_secs":18000}},{{"kind":"weekly_7d","used_ratio":0.2,"resets_at_unix":{},"window_secs":604800}}]}}"#,
                now - 60,
                now - 10,
                now + 86_400
            ),
        )?;
        let msg = "Shorter window reset since last cached observation";
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let cmd = super::NullCommandRunner;
        let clock = pace_core::VirtualClock::new(now);
        let idx = crate::secret_store::AuthIndex::default();
        let ctx = super::ProviderProbeContext {
            fs: &fs,
            cmd: &cmd,
            clock: &clock,
            cache: &crate::cache::CacheLoad::Missing,
            persist_cache_root: None,
            allow_macos_keychain: false,
            force_live: false,
            secret_store: &crate::secret_store::NullSecretStore,
            auth_index: &idx,
        };
        let reg =
            super::ProviderRegistry::new(vec![Box::new(LocalStaleOpenCodeAdapter { now, msg })]);
        let out = super::run_adapters_parallel(&reg, &ctx);
        let merged = out.snapshots[0].0.clone();
        assert_eq!(merged.source_health, SourceHealth::WebSession);
        assert!(
            merged
                .last_attempt
                .as_ref()
                .and_then(|a| a.detail.as_ref())
                .is_some_and(|d| d.as_str().contains("web sync"))
        );
        let recheck = crate::history::HistoryRecheck {
            web_ok: false,
            unchanged_web_providers: Some(std::collections::BTreeSet::new()),
            account_scoped_budget_windows: std::collections::BTreeSet::new(),
            auth_state: crate::history::AuthRecheckState::Ok,
            budgets_ok: true,
            plugins_state: crate::history::PluginsRecheckState::Ok,
            claude_statusline_state: crate::history::ClaudeStatuslineRecheckState::Ok {
                owner_instance_key: None,
            },
            lock_failed: false,
        };
        let sanitized = super::strip_superseded_web_providers(
            build_dashboard(now, vec![merged]),
            &super::TierBSlotMap::new(),
            &crate::budgets::AttachedBudgetsMap::new(),
            &recheck,
            &out.pre_web_local_attempts,
        );
        let oc = sanitized
            .providers
            .iter()
            .find(|p| p.id == ProviderId::OpenCodeGo)
            .ok_or("missing opencode")?;
        assert_eq!(
            oc.last_attempt
                .as_ref()
                .and_then(|a| a.detail.as_ref())
                .map(NonEmptyLabel::as_str),
            Some(msg)
        );
        Ok(())
    }

    struct DistinctCacheFs {
        inner: crate::fs_adapter::RealFileSystem,
        cache_dir: String,
    }

    impl pace_core::FileSystem for DistinctCacheFs {
        fn home_dir(&self) -> Option<&str> {
            self.inner.home_dir()
        }
        fn cache_dir(&self) -> Option<String> {
            Some(self.cache_dir.clone())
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
        fn check_real_dir(&self, path: &str) -> Result<bool, pace_core::FsError> {
            self.inner.check_real_dir(path)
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
        fn read_regular_bytes_bounded(
            &self,
            path: &str,
            max_bytes: usize,
        ) -> Result<(Vec<u8>, bool), pace_core::FsError> {
            self.inner.read_regular_bytes_bounded(path, max_bytes)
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
        fn list_dir(&self, dir_path: &str) -> Result<Vec<String>, pace_core::FsError> {
            self.inner.list_dir(dir_path)
        }
    }

    #[test]
    fn probe_ambient_with_distinct_persist_root_never_writes_or_unlinks_fs_cache_root()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let dir_a = tmp.path().join("cache-a");
        let dir_b = tmp.path().join("cache-b");
        let snap_a = dir_a.join("pace/last-snapshot.json");
        let snap_b = dir_b.join("pace/last-snapshot.json");
        std::fs::create_dir_all(dir_a.join("pace"))?;
        std::fs::create_dir_all(dir_b.join("pace"))?;
        let fs = DistinctCacheFs {
            inner: crate::fs_adapter::RealFileSystem::with_home(&home),
            cache_dir: dir_a.to_string_lossy().into_owned(),
        };
        let cmd = super::NullCommandRunner;
        let clock = pace_core::VirtualClock::new(now);
        let _ = super::probe_ambient_with(&fs, &cmd, &clock, Some(&dir_b), false, || false);
        assert!(!snap_a.exists());
        assert!(snap_b.exists());
        std::fs::write(&snap_a, "not-json")?;
        let _ = super::probe_ambient_with(&fs, &cmd, &clock, Some(&dir_b), false, || false);
        assert_eq!(std::fs::read_to_string(&snap_a)?, "not-json");
        Ok(())
    }

    #[test]
    fn corrupt_budgets_json_surfaces_degraded_custom_budgets_entry()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let cfg_dir = tmp.path().join(".config/pace");
        std::fs::create_dir_all(&cfg_dir)?;
        std::fs::write(cfg_dir.join("budgets.json"), "{not valid json")?;
        let fs =
            crate::fs_adapter::RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let snap = super::probe_all(
            &fs,
            &super::NullCommandRunner,
            &pace_core::VirtualClock::new(now),
        );
        assert!(snap.degraded_count >= 1);
        let entry = snap
            .providers
            .iter()
            .find(|p| p.id == ProviderId::Custom(pace_core::CustomProviderId::BUDGETS_CONFIG_ERROR))
            .ok_or("missing custom:budgets degraded entry")?;
        assert_eq!(entry.source_health, SourceHealth::ParseError);
        assert!(matches!(entry.state, ProviderState::Degraded { .. }));
        Ok(())
    }

    #[test]
    fn mid_sweep_corrupt_budgets_json_retains_custom_budgets_degraded_diagnostic()
    -> Result<(), Box<dyn std::error::Error>> {
        use pace_core::{BudgetConfig, BudgetPeriod, BudgetRule, UsdAmount};
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cfg_root = tmp.path().join(".config");
        let cache_root = tmp.path().join(".cache");
        let mut idx = crate::secret_store::AuthIndex::default();
        idx.upsert(crate::secret_store::AuthIndexEntry {
            provider_id: ProviderId::Kimi,
            account_label: "default".to_owned(),
            region: Some(crate::secret_store::ApiRegion::Global),
            key_scope: Some(crate::secret_store::AuthKeyScope::Region),
            updated_at_unix_secs: now,
            revision: 0,
        })?;
        crate::secret_store::save_auth_index_to_dir(&cfg_root, &idx)?;
        let mut bcfg = BudgetConfig::default();
        bcfg.upsert(BudgetRule::new(
            ProviderId::Kimi,
            None,
            BudgetPeriod::Monthly,
            UsdAmount::new(10.0)?,
        )?)?;
        crate::budgets::save_budgets_to_dir(&cfg_root, &bcfg)?;
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let store = crate::tier_b_balance::test_support::MockSecretStore::new();
        store.insert(ProviderId::Kimi, "default:global", "fake-corrupt-mid");
        let budgets_file = cfg_root.join("pace/budgets.json");

        // 1. Corruption during probe (between initial fingerprint and probe_all):
        let bf1 = budgets_file.clone();
        let cmd = MidSweepMutator {
            action: std::sync::Mutex::new(Some(Box::new(move || {
                let _ = std::fs::write(&bf1, "{corrupt-mid-probe");
            }))),
            status: 200,
            body: r#"{"code":0,"status":true,"data":{"available_balance":14.2}}"#,
        };
        let snap1 = super::probe_live_and_persist(
            &fs,
            &cmd,
            &pace_core::VirtualClock::new(now),
            None,
            None,
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &store,
            },
        );
        assert!(snap1.providers.iter().any(|p| {
            p.id == ProviderId::Custom(pace_core::CustomProviderId::BUDGETS_CONFIG_ERROR)
                && matches!(p.state, ProviderState::Degraded { .. })
        }));

        // 2. Restore valid budgets, then corrupt AFTER probe right before locked commit:
        crate::budgets::save_budgets_to_dir(&cfg_root, &bcfg)?;
        let bf2 = budgets_file;
        crate::history::set_under_history_lock_hook_for_test(move || {
            let _ = std::fs::write(&bf2, "{corrupt-under-lock");
        });
        let snap2 = super::probe_live_and_persist(
            &fs,
            &crate::tier_b_balance::test_support::StubCurlRunner::new(),
            &pace_core::VirtualClock::new(now + 10),
            None,
            None,
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache_root),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &crate::secret_store::NullSecretStore,
            },
        );
        assert!(snap2.providers.iter().any(|p| {
            p.id == ProviderId::Custom(pace_core::CustomProviderId::BUDGETS_CONFIG_ERROR)
                && matches!(p.state, ProviderState::Degraded { .. })
        }));
        Ok(())
    }

    #[test]
    fn legacy_unversioned_budget_fingerprint_invalidates_cached_snapshot()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cfg_dir = tmp.path().join(".config/pace");
        let cache_dir = tmp.path().join(".cache");
        let pace_cache = cache_dir.join("pace");
        std::fs::create_dir_all(&cfg_dir)?;
        std::fs::create_dir_all(&pace_cache)?;
        std::fs::write(cfg_dir.join("budgets.json"), "{corrupt-legacy-budget")?;
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        // Simulate an origin/main cache written with the legacy unversioned fingerprint and
        // without the new `custom:budgets` degraded entry.
        let legacy_fp = crate::budgets::config_state_fingerprint(
            &fs,
            crate::budgets::BUDGETS_FILE_NAME,
            crate::budgets::MAX_BUDGETS_FILE_BYTES,
        );
        assert_ne!(legacy_fp, crate::budgets::budgets_state_fingerprint(&fs));
        let legacy_snap = build_dashboard(now, Vec::new());
        let snap_path = pace_cache.join("last-snapshot.json");
        super::write_cached_snapshot_file(
            &snap_path.to_string_lossy(),
            &legacy_snap,
            super::SnapshotCacheMeta {
                claude_auth: crate::claude_pro::ClaudeSnapshotAuth::NonOauth,
                web_state_fingerprint: crate::web_telemetry::web_telemetry_state_fingerprint(&fs),
                budgets_fingerprint: legacy_fp,
                plugins_fingerprint: crate::custom_plugins::providers_config_state_fingerprint(&fs),
                auth_index_fingerprint: crate::secret_store::auth_index_state_fingerprint(&fs),
                tier_b_slot_gens: Vec::new(),
            },
            None,
        );
        assert!(
            super::load_cached_snapshot_at(
                &fs,
                &super::NullCommandRunner,
                &pace_core::VirtualClock::new(now + 5),
                300,
                false,
            )
            .is_none(),
            "legacy pre-upgrade budget cache must not bypass custom:budgets guard"
        );
        let ambient = super::probe_ambient_with(
            &fs,
            &super::NullCommandRunner,
            &pace_core::VirtualClock::new(now + 5),
            Some(&cache_dir),
            false,
            || false,
        );
        assert_eq!(ambient.outcome, super::AmbientCacheOutcome::ColdMiss);
        assert!(ambient.snapshot.providers.iter().any(|p| {
            p.id == ProviderId::Custom(pace_core::CustomProviderId::BUDGETS_CONFIG_ERROR)
                && matches!(p.state, ProviderState::Degraded { .. })
        }));
        Ok(())
    }

    struct AbaBudgetsFs {
        inner: crate::fs_adapter::RealFileSystem,
        reads: std::sync::atomic::AtomicUsize,
    }

    impl pace_core::FileSystem for AbaBudgetsFs {
        fn home_dir(&self) -> Option<&str> {
            self.inner.home_dir()
        }
        fn config_dir(&self) -> Option<String> {
            self.inner.config_dir()
        }
        fn cache_dir(&self) -> Option<String> {
            self.inner.cache_dir()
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
        fn check_real_dir(&self, path: &str) -> Result<bool, pace_core::FsError> {
            self.inner.check_real_dir(path)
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
        fn read_regular_bytes_bounded(
            &self,
            path: &str,
            max_bytes: usize,
        ) -> Result<(Vec<u8>, bool), pace_core::FsError> {
            if path.ends_with("budgets.json") {
                let n = self.reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                // Read 0 (pre-sweep) = A (corrupt); Read 1 (any duplicate probe read) = B (valid);
                // Read 2+ (post/lock) = A (corrupt again).
                if n == 1 {
                    return Ok((b"{\"schema_version\":1,\"rules\":[]}".to_vec(), false));
                }
                return Ok((b"{corrupt-a".to_vec(), false));
            }
            self.inner.read_regular_bytes_bounded(path, max_bytes)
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
        fn list_dir(&self, dir_path: &str) -> Result<Vec<String>, pace_core::FsError> {
            self.inner.list_dir(dir_path)
        }
    }

    #[test]
    fn mid_sweep_a_b_a_budget_swap_never_bypasses_corrupt_diagnostic()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let cfg_dir = tmp.path().join(".config/pace");
        let cache_dir = tmp.path().join(".cache");
        std::fs::create_dir_all(&cfg_dir)?;
        std::fs::write(cfg_dir.join("budgets.json"), "{corrupt-a")?;
        let fs = AbaBudgetsFs {
            inner: crate::fs_adapter::RealFileSystem::with_home(
                tmp.path().to_string_lossy().into_owned(),
            ),
            reads: std::sync::atomic::AtomicUsize::new(0),
        };
        let snap_path = cache_dir.join("pace/last-snapshot.json");
        let snap = super::probe_live_and_persist(
            &fs,
            &super::NullCommandRunner,
            &pace_core::VirtualClock::new(now),
            Some(&snap_path.to_string_lossy()),
            None,
            &super::LiveProbeOpts {
                persist_cache_root: Some(&cache_dir),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &crate::secret_store::NullSecretStore,
            },
        );
        assert!(snap.providers.iter().any(|p| {
            p.id == ProviderId::Custom(pace_core::CustomProviderId::BUDGETS_CONFIG_ERROR)
                && matches!(p.state, ProviderState::Degraded { .. })
        }));
        Ok(())
    }

    fn test_claude_statusline_payload(used_pct: f64, reset: u64) -> String {
        format!(
            r#"{{"rate_limits":{{"five_hour":{{"used_percentage":{used_pct:.1},"resets_at":{reset}}}}}}}"#
        )
    }

    fn assert_active_claude_pct_and_hist(
        snap: &pace_core::DashboardSnapshot,
        expected_pct: u8,
        expected_ts: u64,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let claude = snap
            .providers
            .iter()
            .find(|p| p.id == ProviderId::ClaudePro)
            .ok_or("missing claude")?;
        let ProviderState::Active {
            windows,
            allowance_history,
            ..
        } = &claude.state
        else {
            return Err("expected Active Claude snapshot".into());
        };
        assert_eq!(windows[0].used.percent_rounded(), expected_pct);
        assert_eq!(allowance_history.len(), 1);
        assert_eq!(allowance_history[0].observed_at_unix_secs, expected_ts);
        assert_eq!(allowance_history[0].used_percent, expected_pct);
        Ok(())
    }

    fn probe_test_live_at(
        fs: &crate::fs_adapter::RealFileSystem,
        cache_dir: &std::path::Path,
        snap_path: Option<&str>,
        now: u64,
    ) -> pace_core::DashboardSnapshot {
        super::probe_live_and_persist(
            fs,
            &super::NullCommandRunner,
            &pace_core::VirtualClock::new(now),
            snap_path,
            None,
            &super::LiveProbeOpts {
                persist_cache_root: Some(cache_dir),
                allow_macos_keychain: false,
                force_live: true,
                budget_tz: crate::spend::SpendTimeZone::FixedOffset(0),
                secret_store: &crate::secret_store::NullSecretStore,
            },
        )
    }

    #[test]
    fn overlapping_sweep_never_republishes_superseded_same_second_claude_statusline()
    -> Result<(), Box<dyn std::error::Error>> {
        let (now, tmp) = (1_765_000_000_u64, tempfile::TempDir::new()?);
        let reset = now + 10_000;
        let home = tmp.path().to_string_lossy().into_owned();
        let (cache_dir, pace_dir) = (tmp.path().join(".cache"), tmp.path().join(".cache/pace"));
        std::fs::create_dir_all(tmp.path().join(".claude"))?;
        assert!(
            crate::claude_pro::cache_claude_statusline_rate_limits_in_dir(
                &test_claude_statusline_payload(60.0, reset),
                &pace_dir,
                None,
                now,
            )?
        );

        let (hook_dir, payload_80) = (
            pace_dir.clone(),
            test_claude_statusline_payload(80.0, reset),
        );
        crate::history::set_under_history_lock_hook_for_test(move || {
            let _ = crate::claude_pro::cache_claude_statusline_rate_limits_in_dir(
                &payload_80,
                &hook_dir,
                None,
                now,
            );
        });
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let snap_path = pace_dir.join("last-snapshot.json");
        let snap_s = snap_path.to_string_lossy().into_owned();
        let overlapped = probe_test_live_at(&fs, &cache_dir, Some(&snap_s), now);
        assert!(!snap_path.exists() && overlapped.bottleneck.is_none());
        let claude_overlapped: Vec<_> = overlapped
            .providers
            .iter()
            .filter(|p| p.id == ProviderId::ClaudePro)
            .cloned()
            .collect();
        assert!(matches!(
            claude_overlapped.first().map(|p| &p.state),
            Some(ProviderState::Unconfigured { .. })
        ));
        // Simulate desktop finish_tray_probe and pinned-warning persistence on the returned snapshot.
        super::record_observation_in_cache(&cache_dir, &overlapped);
        assert!(
            pace_core::select_bottleneck_evaluated_at(
                overlapped.captured_at_unix_secs,
                pace_core::snapshot_ref_now(&overlapped),
                &claude_overlapped,
            )
            .is_none()
        );
        assert!(
            super::read_observations_file_nofollow(&pace_dir.join("observations.json"))
                .unwrap_or_default()
                .iter()
                .all(|w| !(w.provider_id == ProviderId::ClaudePro
                    && w.window.used.percent_rounded() == 60))
        );
        // Verify rejected 60% was NOT persisted into allowance-history.json before follow-up sweep.
        if let Ok(raw_hist) = std::fs::read_to_string(pace_dir.join("allowance-history.json")) {
            let hist: serde_json::Value = serde_json::from_str(&raw_hist)?;
            assert!(
                hist["entries"][r#"claude-pro|local|rolling_5h|18000|["",""]"#].is_null(),
                "{raw_hist}"
            );
        }

        let fresh = probe_test_live_at(&fs, &cache_dir, Some(&snap_s), now);
        assert!(snap_path.exists());
        assert_active_claude_pct_and_hist(&fresh, 80, now)?;
        let retained = super::read_observations_file_nofollow(&pace_dir.join("observations.json"))
            .ok_or("expected typed observations.json")?;
        assert!(retained.iter().any(|w| {
            w.provider_id == ProviderId::ClaudePro && w.window.used.percent_rounded() == 80
        }));
        assert!(retained.iter().all(|w| {
            !(w.provider_id == ProviderId::ClaudePro && w.window.used.percent_rounded() == 60)
        }));
        std::fs::write(
            pace_dir.join("claude-statusline.json"),
            format!(
                r#"{{"observed_at":{now},"rate_limits":{{"five_hour":{{"used_percentage":90.0,"resets_at":{reset},"observed_at":{now}}}}}}}"#
            ),
        )?;
        assert!(
            super::load_cached_snapshot_at(
                &fs,
                &super::NullCommandRunner,
                &pace_core::VirtualClock::new(now),
                300,
                false,
            )
            .is_none()
        );
        Ok(())
    }

    #[test]
    fn superseded_claude_statusline_preserves_local_budget_and_blocks_pinned_warning()
    -> Result<(), Box<dyn std::error::Error>> {
        use pace_core::{BudgetConfig, BudgetPeriod, BudgetRule, UsdAmount};
        let (now, tmp) = (1_765_000_000_u64, tempfile::TempDir::new()?);
        let reset = now + 10_000;
        let home = tmp.path().to_string_lossy().into_owned();
        let (cfg_dir, cache_dir) = (tmp.path().join(".config"), tmp.path().join(".cache"));
        let pace_dir = cache_dir.join("pace");
        let proj = tmp.path().join(".claude/projects/demo");
        std::fs::create_dir_all(&proj)?;
        std::fs::write(
            proj.join("s.jsonl"),
            r#"{"type":"assistant","timestamp":"2025-12-06T09:00:00Z","message":{"id":"m1","model":"claude-sonnet-4-20250514","usage":{"input_tokens":1000000,"output_tokens":500000}}}"#,
        )?;
        let mut bcfg = BudgetConfig::default();
        bcfg.upsert(BudgetRule::new(
            ProviderId::ClaudePro,
            None,
            BudgetPeriod::Daily,
            UsdAmount::new(100.0)?,
        )?)?;
        crate::budgets::save_budgets_to_dir(&cfg_dir, &bcfg)?;
        assert!(
            crate::claude_pro::cache_claude_statusline_rate_limits_in_dir(
                &test_claude_statusline_payload(60.0, reset),
                &pace_dir,
                None,
                now,
            )?
        );
        let (hook_dir, payload_80) = (
            pace_dir.clone(),
            test_claude_statusline_payload(80.0, reset),
        );
        crate::history::set_under_history_lock_hook_for_test(move || {
            let _ = crate::claude_pro::cache_claude_statusline_rate_limits_in_dir(
                &payload_80,
                &hook_dir,
                None,
                now,
            );
        });
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let overlapped = probe_test_live_at(&fs, &cache_dir, None, now);
        let claude = overlapped
            .providers
            .iter()
            .find(|p| p.id == ProviderId::ClaudePro)
            .ok_or("missing claude")?;
        let ProviderState::Active { windows, .. } = &claude.state else {
            return Err("expected independent local budget window preserved".into());
        };
        assert_eq!(windows.len(), 1);
        assert!(windows[0].is_local_budget && windows[0].kind == WindowKind::DailyApi);

        super::record_observation_in_cache(&cache_dir, &overlapped);
        if let Some(b) = pace_core::select_bottleneck_evaluated_at(
            overlapped.captured_at_unix_secs,
            pace_core::snapshot_ref_now(&overlapped),
            std::slice::from_ref(claude),
        ) && let Some(w) = pace_core::extract_observed_warning_for_bottleneck(&overlapped, &b)
        {
            super::record_warning_in_cache(&cache_dir, w);
        }
        let retained = super::read_observations_file_nofollow(&pace_dir.join("observations.json"))
            .unwrap_or_default();
        assert!(retained.iter().all(|w| {
            !(w.provider_id == ProviderId::ClaudePro
                && (w.window.kind == WindowKind::Rolling5h
                    || w.window.used.percent_rounded() == 60))
        }));
        Ok(())
    }

    #[test]
    fn hook_racing_after_statusline_recheck_is_serialized_by_lock()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::{
            Arc, Mutex,
            atomic::{AtomicBool, Ordering},
        };
        let (now, tmp) = (1_765_000_000_u64, tempfile::TempDir::new()?);
        let reset = now + 10_000;
        let home = tmp.path().to_string_lossy().into_owned();
        let (cache_dir, pace_dir) = (tmp.path().join(".cache"), tmp.path().join(".cache/pace"));
        std::fs::create_dir_all(tmp.path().join(".claude"))?;
        assert!(
            crate::claude_pro::cache_claude_statusline_rate_limits_in_dir(
                &test_claude_statusline_payload(20.0, reset),
                &pace_dir,
                None,
                now,
            )?
        );
        std::fs::write(
            pace_dir.join("allowance-history.json"),
            format!(
                r#"{{"schema_version":1,"entries":{{"chatgpt-plus|local|rolling_5h|18000|[\"\",\"\"]":{{"points":[{{"observed_at_unix_secs":{now},"used_percent":15,"window_kind":"rolling_5h"}}],"last_resets_at_unix_secs":{reset}}}}}}}"#
            ),
        )?;

        let hook_handle: Arc<Mutex<Option<std::thread::JoinHandle<()>>>> =
            Arc::new(Mutex::new(None));
        let (hook_done, lock_contended) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let (hook_slot, done_h, contended_h, hook_dir) = (
            Arc::clone(&hook_handle),
            Arc::clone(&hook_done),
            Arc::clone(&lock_contended),
            pace_dir.clone(),
        );
        let payload_80 = test_claude_statusline_payload(80.0, reset);
        crate::history::set_before_commit_under_statusline_lock_hook_for_test(move || {
            let (tx, rx) = std::sync::mpsc::channel();
            let done_t = Arc::clone(&done_h);
            let handle = std::thread::spawn(move || {
                let lp = hook_dir.join("claude-statusline.lock");
                let blocked = crate::fs_adapter::open_lock_file_nofollow(&lp)
                    .is_ok_and(|f| matches!(f.try_lock(), Err(std::fs::TryLockError::WouldBlock)));
                let _ = tx.send(blocked);
                let _ = crate::claude_pro::cache_claude_statusline_rate_limits_in_dir(
                    &payload_80,
                    &hook_dir,
                    None,
                    now,
                );
                done_t.store(true, Ordering::SeqCst);
            });
            contended_h.store(rx.recv().unwrap_or(false), Ordering::SeqCst);
            assert!(!done_h.load(Ordering::SeqCst));
            if let Ok(mut guard) = hook_slot.lock() {
                *guard = Some(handle);
            }
        });
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let snap_path = pace_dir.join("last-snapshot.json");
        let snap_s = snap_path.to_string_lossy().into_owned();
        let _ = probe_test_live_at(&fs, &cache_dir, Some(&snap_s), now);
        if let Ok(mut guard) = hook_handle.lock()
            && let Some(handle) = guard.take()
        {
            handle.join().map_err(|_| "hook thread panicked")?;
        }
        assert!(lock_contended.load(Ordering::SeqCst) && hook_done.load(Ordering::SeqCst));
        assert!(!snap_path.exists());

        // Subsequent sweep at the SAME second `now` upgrades history tail 20% -> 80% in place.
        let fresh = probe_test_live_at(&fs, &cache_dir, Some(&snap_s), now);
        assert!(snap_path.exists());
        assert_active_claude_pct_and_hist(&fresh, 80, now)?;
        let hist: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(
            pace_dir.join("allowance-history.json"),
        )?)?;
        assert_eq!(
            hist["entries"][r#"chatgpt-plus|local|rolling_5h|18000|["",""]"#]["points"][0]["used_percent"],
            15
        );
        Ok(())
    }

    #[test]
    fn superseded_claude_statusline_preserves_independent_named_usage_json_sibling()
    -> Result<(), Box<dyn std::error::Error>> {
        let (now, tmp) = (1_765_000_000_u64, tempfile::TempDir::new()?);
        let reset = now + 10_000;
        let home = tmp.path().to_string_lossy().into_owned();
        let (cache_dir, pace_dir) = (tmp.path().join(".cache"), tmp.path().join(".cache/pace"));
        std::fs::create_dir_all(tmp.path().join(".claude"))?;
        assert!(
            crate::claude_pro::cache_claude_statusline_rate_limits_in_dir(
                &test_claude_statusline_payload(60.0, reset),
                &pace_dir,
                None,
                now,
            )?
        );
        std::fs::write(
            pace_dir.join("usage.json"),
            format!(
                r#"{{"providers":{{"claude-pro":{{"plan_label":"Claude Pro","observed_at_unix":{now},"accounts":[{{"account_label":"Work","plan_label":"Claude Max","active":true,"observed_at_unix":{now},"windows":[{{"kind":"rolling_5h","used_ratio":0.85,"resets_at_unix":{reset}}}]}}]}}}}}}"#
            ),
        )?;
        let (hook_dir, payload_80) = (pace_dir, test_claude_statusline_payload(80.0, reset));
        crate::history::set_under_history_lock_hook_for_test(move || {
            let _ = crate::claude_pro::cache_claude_statusline_rate_limits_in_dir(
                &payload_80,
                &hook_dir,
                None,
                now,
            );
        });
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let overlapped = probe_test_live_at(&fs, &cache_dir, None, now);
        let claudes: Vec<_> = overlapped
            .providers
            .iter()
            .filter(|p| p.id == ProviderId::ClaudePro)
            .collect();
        let unique_labels: std::collections::BTreeSet<_> = claudes
            .iter()
            .map(|p| {
                p.account_label
                    .as_ref()
                    .map(pace_core::NonEmptyLabel::as_str)
            })
            .collect();
        assert_eq!(unique_labels.len(), claudes.len());
        let primary = claudes
            .iter()
            .find(|p| p.account_label.is_none())
            .ok_or("missing primary anonymous claude")?;
        assert!(matches!(primary.state, ProviderState::Unconfigured { .. }));
        assert_eq!(primary.account_active, Some(true));
        let work = claudes
            .iter()
            .find(|p| {
                p.account_label
                    .as_ref()
                    .map(pace_core::NonEmptyLabel::as_str)
                    == Some("Work")
            })
            .ok_or("missing independent Work sibling")?;
        assert_eq!(work.account_active, Some(false));
        let ProviderState::Active { windows, .. } = &work.state else {
            return Err("expected Work sibling to remain Active".into());
        };
        assert_eq!(windows[0].used.percent_rounded(), 85);
        assert!(
            overlapped.bottleneck.is_none(),
            "inactive read-only Work sibling must not become bottleneck"
        );
        Ok(())
    }

    #[test]
    fn superseded_claude_statusline_and_budgets_together_preserve_primary_active_over_sibling()
    -> Result<(), Box<dyn std::error::Error>> {
        use pace_core::{BudgetConfig, BudgetPeriod, BudgetRule, UsdAmount};
        let (now, tmp) = (1_765_000_000_u64, tempfile::TempDir::new()?);
        let reset = now + 10_000;
        let home = tmp.path().to_string_lossy().into_owned();
        let (cfg_dir, cache_dir) = (tmp.path().join(".config"), tmp.path().join(".cache"));
        let pace_dir = cache_dir.join("pace");
        let proj = tmp.path().join(".claude/projects/demo");
        std::fs::create_dir_all(&proj)?;
        std::fs::write(
            proj.join("s.jsonl"),
            r#"{"type":"assistant","timestamp":"2025-12-06T09:00:00Z","message":{"id":"m1","model":"claude-sonnet-4-20250514","usage":{"input_tokens":1000000,"output_tokens":500000}}}"#,
        )?;
        let mut bcfg = BudgetConfig::default();
        bcfg.upsert(BudgetRule::new(
            ProviderId::ClaudePro,
            None,
            BudgetPeriod::Daily,
            UsdAmount::new(100.0)?,
        )?)?;
        crate::budgets::save_budgets_to_dir(&cfg_dir, &bcfg)?;
        assert!(
            crate::claude_pro::cache_claude_statusline_rate_limits_in_dir(
                &test_claude_statusline_payload(60.0, reset),
                &pace_dir,
                None,
                now,
            )?
        );
        std::fs::write(
            pace_dir.join("usage.json"),
            format!(
                r#"{{"providers":{{"claude-pro":{{"plan_label":"Claude Pro","observed_at_unix":{now},"accounts":[{{"account_label":"Work","plan_label":"Claude Max","active":true,"observed_at_unix":{now},"windows":[{{"kind":"rolling_5h","used_ratio":0.85,"resets_at_unix":{reset}}}]}}]}}}}}}"#
            ),
        )?;
        let (hook_dir, hook_cfg, payload_80) = (
            pace_dir,
            cfg_dir,
            test_claude_statusline_payload(80.0, reset),
        );
        crate::history::set_under_history_lock_hook_for_test(move || {
            let _ = crate::claude_pro::cache_claude_statusline_rate_limits_in_dir(
                &payload_80,
                &hook_dir,
                None,
                now,
            );
            let mut next_cfg = BudgetConfig::default();
            if let Ok(limit) = UsdAmount::new(200.0)
                && let Ok(rule) =
                    BudgetRule::new(ProviderId::ClaudePro, None, BudgetPeriod::Daily, limit)
                && next_cfg.upsert(rule).is_ok()
            {
                let _ = crate::budgets::save_budgets_to_dir(&hook_cfg, &next_cfg);
            }
        });
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let overlapped = probe_test_live_at(&fs, &cache_dir, None, now);
        let claudes: Vec<_> = overlapped
            .providers
            .iter()
            .filter(|p| p.id == ProviderId::ClaudePro)
            .collect();
        let primary = claudes
            .iter()
            .find(|p| p.account_label.is_none())
            .ok_or("missing primary anonymous claude")?;
        assert!(matches!(primary.state, ProviderState::Unconfigured { .. }));
        assert_eq!(primary.account_active, Some(true));
        let work = claudes
            .iter()
            .find(|p| {
                p.account_label
                    .as_ref()
                    .map(pace_core::NonEmptyLabel::as_str)
                    == Some("Work")
            })
            .ok_or("missing independent Work sibling")?;
        assert_eq!(work.account_active, Some(false));
        assert!(matches!(work.state, ProviderState::Active { .. }));
        assert!(overlapped.bottleneck.is_none());
        Ok(())
    }

    #[test]
    fn same_second_history_upgrade_never_applies_to_named_sibling_or_expired_statusline()
    -> Result<(), Box<dyn std::error::Error>> {
        let (now, tmp) = (1_765_000_000_u64, tempfile::TempDir::new()?);
        let reset = now + 10_000;
        let home = tmp.path().to_string_lossy().into_owned();
        let (cache_dir, pace_dir) = (tmp.path().join(".cache"), tmp.path().join(".cache/pace"));
        std::fs::create_dir_all(tmp.path().join(".claude"))?;
        assert!(
            crate::claude_pro::cache_claude_statusline_rate_limits_in_dir(
                &test_claude_statusline_payload(20.0, reset),
                &pace_dir,
                None,
                now,
            )?
        );
        std::fs::write(
            pace_dir.join("usage.json"),
            format!(
                r#"{{"providers":{{"claude-pro":{{"plan_label":"Claude Pro","observed_at_unix":{now},"accounts":[{{"account_label":"Work","plan_label":"Claude Max","active":true,"observed_at_unix":{now},"windows":[{{"kind":"rolling_5h","used_ratio":0.85,"resets_at_unix":{reset}}}]}}]}}}}}}"#
            ),
        )?;
        let primary_key = r#"claude-pro|local|rolling_5h|18000|["",""]"#;
        let work_key = r#"claude-pro|local|rolling_5h|18000|["Work",""]"#;
        std::fs::write(
            pace_dir.join("allowance-history.json"),
            format!(
                r#"{{"schema_version":1,"entries":{{"{primary_esc}":{{"points":[{{"observed_at_unix_secs":{now},"used_percent":10,"window_kind":"rolling_5h"}}],"last_resets_at_unix_secs":{reset}}},"{work_esc}":{{"points":[{{"observed_at_unix_secs":{now},"used_percent":50,"window_kind":"rolling_5h"}}],"last_resets_at_unix_secs":{reset}}}}}}}"#,
                primary_esc = primary_key.replace('"', r#"\""#),
                work_esc = work_key.replace('"', r#"\""#),
            ),
        )?;
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let _ = probe_test_live_at(&fs, &cache_dir, None, now);
        let hist: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(
            pace_dir.join("allowance-history.json"),
        )?)?;
        assert_eq!(
            hist["entries"][primary_key]["points"][0]["used_percent"],
            20
        );
        assert_eq!(hist["entries"][work_key]["points"][0]["used_percent"], 50);

        // Expired statusline produces a stable fingerprint while usage.json fallback wins:
        // same-second upgrade MUST NOT trigger for the fallback reading.
        let expired_ts = now - 8 * 86_400;
        std::fs::write(
            pace_dir.join("claude-statusline.json"),
            format!(
                r#"{{"observed_at":{expired_ts},"rate_limits":{{"five_hour":{{"used_percentage":10.0,"resets_at":{expired_ts}}}}}}}"#
            ),
        )?;
        std::fs::write(
            pace_dir.join("usage.json"),
            format!(
                r#"{{"providers":{{"claude-pro":{{"plan_label":"Claude Pro","observed_at_unix":{now},"windows":[{{"kind":"rolling_5h","used_ratio":0.85,"resets_at_unix":{reset}}}]}}}}}}"#
            ),
        )?;
        let _ = probe_test_live_at(&fs, &cache_dir, None, now);
        let hist_after: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(
            pace_dir.join("allowance-history.json"),
        )?)?;
        assert_eq!(
            hist_after["entries"][primary_key]["points"][0]["used_percent"],
            20
        );
        Ok(())
    }

    #[test]
    fn cached_warm_and_stale_hits_surface_custom_budgets_after_labelled_optional_expiry()
    -> Result<(), Box<dyn std::error::Error>> {
        use pace_core::{BudgetConfig, BudgetPeriod, BudgetRule, UsdAmount};
        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cfg_root = tmp.path().join(".config");
        let cache_root = tmp.path().join(".cache");
        let pace_cache = cache_root.join("pace");
        std::fs::create_dir_all(&pace_cache)?;
        let mut bcfg = BudgetConfig::default();
        bcfg.upsert(BudgetRule::new(
            ProviderId::Kimi,
            Some(NonEmptyLabel::new("work")?),
            BudgetPeriod::Daily,
            UsdAmount::new(10.0)?,
        )?)?;
        crate::budgets::save_budgets_to_dir(&cfg_root, &bcfg)?;

        let kimi = ProviderSnapshot {
            id: ProviderId::Kimi,
            display_name: NonEmptyLabel::new("Kimi")?,
            short_code: NonEmptyLabel::new("Kimi")?,
            account_label: Some(NonEmptyLabel::new("work")?),
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("Kimi")?,
                windows: vec![
                    make_quota_window(
                        WindowKind::Rolling5h,
                        None,
                        Ratio::new(0.25)?,
                        Some(Ratio::new(0.5)?),
                        WindowDuration::ROLLING_5H,
                        Some(now),
                        None,
                        None,
                    )
                    .with_resets_at(Some(now + 10)),
                ],
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };
        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        let snap_path = pace_cache.join("last-snapshot.json");
        super::write_cached_snapshot_file(
            &snap_path.to_string_lossy(),
            &build_dashboard(now, vec![kimi]),
            super::SnapshotCacheMeta {
                claude_auth: crate::claude_pro::ClaudeSnapshotAuth::NonOauth,
                web_state_fingerprint: crate::web_telemetry::web_telemetry_state_fingerprint(&fs),
                budgets_fingerprint: crate::budgets::budgets_state_fingerprint(&fs),
                plugins_fingerprint: crate::custom_plugins::providers_config_state_fingerprint(&fs),
                auth_index_fingerprint: crate::secret_store::auth_index_state_fingerprint(&fs),
                tier_b_slot_gens: Vec::new(),
            },
            None,
        );

        // Warm cache hit (now + 15 <= 30s) and stale cache hit (now + 45 > 30s) both drop the
        // expired optional Kimi account and must reconcile `custom:budgets` degraded diagnostic.
        for (eval_ts, expected_outcome) in [
            (now + 15, super::AmbientCacheOutcome::WarmHit),
            (now + 45, super::AmbientCacheOutcome::StaleHit),
        ] {
            let res = super::probe_ambient_with(
                &fs,
                &super::NullCommandRunner,
                &pace_core::VirtualClock::new(eval_ts),
                Some(&cache_root),
                false,
                || false,
            );
            assert_eq!(res.outcome, expected_outcome);
            assert!(
                !res.snapshot
                    .providers
                    .iter()
                    .any(|p| p.id == ProviderId::Kimi),
                "expired optional Kimi should be omitted on {expected_outcome:?}"
            );
            let diag = res
                .snapshot
                .providers
                .iter()
                .find(|p| {
                    p.id == ProviderId::Custom(pace_core::CustomProviderId::BUDGETS_CONFIG_ERROR)
                })
                .ok_or("expected custom:budgets degraded diagnostic after cached expiry")?;
            assert!(matches!(
                &diag.state,
                ProviderState::Degraded { reason } if reason.as_str().contains("work")
            ));
        }
        Ok(())
    }

    #[test]
    fn legacy_unversioned_plugins_fingerprint_invalidates_legacy_budgets_plugin_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        use sha2::{Digest as _, Sha256};
        use std::fmt::Write as _;

        let now = 1_765_000_000_u64;
        let tmp = tempfile::TempDir::new()?;
        let home = tmp.path().to_string_lossy().into_owned();
        let cfg_pace = tmp.path().join(".config/pace");
        let cache_root = tmp.path().join(".cache");
        let pace_cache = cache_root.join("pace");
        std::fs::create_dir_all(&cfg_pace)?;
        std::fs::create_dir_all(&pace_cache)?;
        let toml_path = cfg_pace.join("providers.toml");
        let raw_toml = b"schema_version = 1\n\n[[providers]]\nid = \"budgets\"\ndisplay_name = \"Legacy Budgets Plugin\"\ncommand = [\"/bin/echo\", \"{}\"]\n";
        std::fs::write(&toml_path, raw_toml)?;
        #[cfg(unix)]
        let (dir_mode, file_mode) = {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&cfg_pace, std::fs::Permissions::from_mode(0o700))?;
            std::fs::set_permissions(&toml_path, std::fs::Permissions::from_mode(0o600))?;
            (0o700_u32, 0o600_u32)
        };
        #[cfg(not(unix))]
        let (dir_mode, file_mode) = (0_u32, 0_u32);

        // Build legacy pre-upgrade unversioned plugins_fingerprint with NO budgets.json present.
        let mut hasher = Sha256::new();
        hasher.update(dir_mode.to_be_bytes());
        hasher.update(file_mode.to_be_bytes());
        hasher.update(b"ok:");
        hasher.update(raw_toml.len().to_be_bytes());
        hasher.update(raw_toml);
        let mut legacy_plugins_fp = String::with_capacity(64);
        for b in hasher.finalize() {
            let _ = write!(legacy_plugins_fp, "{b:02x}");
        }

        let fs = crate::fs_adapter::RealFileSystem::with_home(&home);
        assert_eq!(crate::budgets::budgets_state_fingerprint(&fs), None);
        assert_ne!(
            Some(legacy_plugins_fp.as_str()),
            crate::custom_plugins::providers_config_state_fingerprint(&fs).as_deref()
        );
        let legacy_plugin = super::make_degraded(
            ProviderId::Custom(pace_core::CustomProviderId::BUDGETS_CONFIG_ERROR),
            None,
            "Legacy custom plugin failed",
        );
        let snap_path = pace_cache.join("last-snapshot.json");
        super::write_cached_snapshot_file(
            &snap_path.to_string_lossy(),
            &build_dashboard(now, vec![legacy_plugin]),
            super::SnapshotCacheMeta {
                claude_auth: crate::claude_pro::ClaudeSnapshotAuth::NonOauth,
                web_state_fingerprint: crate::web_telemetry::web_telemetry_state_fingerprint(&fs),
                budgets_fingerprint: None,
                plugins_fingerprint: Some(legacy_plugins_fp),
                auth_index_fingerprint: None,
                tier_b_slot_gens: Vec::new(),
            },
            None,
        );
        assert!(
            super::load_cached_snapshot_at(
                &fs,
                &super::NullCommandRunner,
                &pace_core::VirtualClock::new(now + 5),
                300,
                false,
            )
            .is_none(),
            "legacy pre-upgrade plugins cache must be invalidated when budgets slug became reserved"
        );
        let res = super::probe_ambient_with(
            &fs,
            &super::NullCommandRunner,
            &pace_core::VirtualClock::new(now + 5),
            Some(&cache_root),
            false,
            || false,
        );
        assert_eq!(res.outcome, super::AmbientCacheOutcome::ColdMiss);
        assert!(res.snapshot.providers.iter().any(|p| {
            p.id == ProviderId::Custom(pace_core::CustomProviderId::PLUGINS_CONFIG_ERROR)
                && matches!(p.state, ProviderState::Degraded { .. })
        }));
        assert!(
            !res.snapshot.providers.iter().any(|p| {
                p.id == ProviderId::Custom(pace_core::CustomProviderId::BUDGETS_CONFIG_ERROR)
            }),
            "rejected legacy budgets plugin must surface as custom:plugins, not custom:budgets"
        );
        Ok(())
    }
}
