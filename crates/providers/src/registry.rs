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
const MAX_SNAPSHOT_FILE_BYTES: usize = 2 * 1024 * 1024;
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
    web_state_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    budgets_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    auth_index_fingerprint: Option<String>,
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

/// Raw probe output produced by a [`ProviderAdapter`] before web-telemetry merging.
pub struct ProviderProbeOutcome {
    /// Primary provider snapshot.
    pub snapshot: ProviderSnapshot,
    /// Additional named-account snapshots emitted by multi-slot adapters.
    pub extra_snapshots: Vec<ProviderSnapshot>,
    /// Optional Claude OAuth auth metadata for snapshot cache validation.
    pub(crate) claude_auth: Option<claude_pro::ClaudeSnapshotAuth>,
}

impl ProviderProbeOutcome {
    /// Constructs a probe outcome with no Claude OAuth cache-key metadata or extra accounts.
    #[must_use]
    pub const fn new(snapshot: ProviderSnapshot) -> Self {
        Self {
            snapshot,
            extra_snapshots: Vec::new(),
            claude_auth: None,
        }
    }

    /// Attaches additional named-account snapshots produced by a multi-slot adapter.
    #[must_use]
    pub fn with_extra_snapshots(mut self, extra_snapshots: Vec<ProviderSnapshot>) -> Self {
        self.extra_snapshots = extra_snapshots;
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
        let (snapshot, auth) = claude_pro::probe_with_auth_and_options(
            ctx.fs,
            ctx.cmd,
            ctx.clock,
            ctx.cache,
            ctx.persist_cache_root,
            ctx.allow_macos_keychain,
        );
        ProviderProbeOutcome {
            snapshot,
            extra_snapshots: Vec::new(),
            claude_auth: Some(auth),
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
            || (p.source_health == SourceHealth::DetectedNoApi
                && p.detected_path.is_some()
                && p.last_attempt.is_none())
    });
}

fn normalize_account_active(providers: &mut [ProviderSnapshot]) {
    let mut groups: std::collections::BTreeMap<ProviderId, Vec<usize>> =
        std::collections::BTreeMap::new();
    for (idx, p) in providers.iter().enumerate() {
        groups.entry(p.id).or_default().push(idx);
    }
    for indices in groups.into_values() {
        if indices.len() == 1 {
            if let Some(&idx) = indices.first()
                && let Some(p) = providers.get_mut(idx)
            {
                p.account_active = None;
            }
            continue;
        }
        let has_active = indices
            .iter()
            .filter_map(|&idx| providers.get(idx))
            .any(|p| p.account_active == Some(true));
        if !has_active {
            let promote = indices
                .iter()
                .copied()
                .find(|&idx| {
                    providers
                        .get(idx)
                        .is_some_and(|p| matches!(p.state, ProviderState::Active { .. }))
                })
                .or_else(|| indices.first().copied());
            for idx in indices {
                if let Some(p) = providers.get_mut(idx) {
                    p.account_active = Some(promote == Some(idx));
                }
            }
        }
    }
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
    let secondary_accounts = collect_secondary_accounts(&primary, &extras, cache, dashboard_now);
    let is_anonymous_placeholder = primary.account_label.is_none()
        && extras.is_empty()
        && matches!(primary.state, ProviderState::Unconfigured { .. })
        && primary.last_attempt.is_none();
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

fn run_adapters_parallel(
    registry: &ProviderRegistry,
    ctx_ref: &ProviderProbeContext<'_>,
) -> (
    Vec<(ProviderSnapshot, Vec<ProviderSnapshot>, u64)>,
    claude_pro::ClaudeSnapshotAuth,
) {
    let fs = ctx_ref.fs;
    let clock = ctx_ref.clock;
    thread::scope(|s| {
        let handles: Vec<_> = registry
            .adapters()
            .iter()
            .map(|adapter| {
                let id = adapter.descriptor().id;
                let adapter_ref = adapter.as_ref();
                (
                    id,
                    s.spawn(move || {
                        let outcome = adapter_ref.probe(ctx_ref);
                        let merged = crate::web_telemetry::merge_with_web_telemetry(
                            fs,
                            clock,
                            outcome.snapshot,
                        );
                        let auth = outcome.claude_auth.map(|a| {
                            if matches!(
                                merged.source_health,
                                SourceHealth::WebSession | SourceHealth::BrowserExtension
                            ) {
                                claude_pro::ClaudeSnapshotAuth::NonOauth
                            } else {
                                a
                            }
                        });
                        (merged, outcome.extra_snapshots, clock.now_unix_secs(), auth)
                    }),
                )
            })
            .collect();

        let mut results = Vec::with_capacity(handles.len());
        let mut claude_auth = claude_pro::ClaudeSnapshotAuth::NonOauth;
        for (id, handle) in handles {
            let (snap, extras, ts, auth) = handle
                .join()
                .unwrap_or_else(|_| panicked_provider_result(fs, clock, id));
            if let Some(a) = auth {
                claude_auth = a;
            }
            results.push((snap, extras, ts));
        }
        (results, claude_auth)
    })
}

fn probe_all_with_registry(
    registry: &ProviderRegistry,
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    opts: &ProbeSweepOpts<'_>,
) -> (DashboardSnapshot, claude_pro::ClaudeSnapshotAuth) {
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
    let (snapshots, mut claude_auth) = run_adapters_parallel(registry, &ctx);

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
    normalize_account_active(&mut normalized);
    match crate::budgets::load_budgets(fs) {
        crate::budgets::BudgetsLoad::Loaded(ref cfg) => {
            let anchor_clock = VirtualClock::new(dashboard_now);
            crate::budgets::attach_local_budgets_with_tz(
                fs,
                cmd,
                &anchor_clock,
                opts.budget_tz,
                opts.persist_cache_root,
                cfg,
                &mut normalized,
            );
        }
        crate::budgets::BudgetsLoad::Corrupt(ref err) => {
            tracing::warn!(reason = %err, "ignoring corrupt budgets.json");
        }
        crate::budgets::BudgetsLoad::Missing => {}
    }
    retain_visible_providers(&mut normalized);
    normalize_account_active(&mut normalized);
    assign_quota_models(&mut normalized);
    if !normalized
        .iter()
        .any(|p| p.id == ProviderId::ClaudePro && matches!(p.state, ProviderState::Active { .. }))
    {
        claude_auth = claude_pro::ClaudeSnapshotAuth::NonOauth;
    }

    (build_dashboard(dashboard_now, normalized), claude_auth)
}

fn probe_all_internal(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    opts: &ProbeSweepOpts<'_>,
) -> (DashboardSnapshot, claude_pro::ClaudeSnapshotAuth) {
    let registry = ProviderRegistry::default_builtin();
    probe_all_with_registry(&registry, fs, cmd, clock, opts)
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
    let pre_web_fp = crate::web_telemetry::web_telemetry_state_fingerprint(&fs);
    let tz = crate::spend::SpendTimeZone::SystemLocal;
    let opts = ProbeSweepOpts {
        persist_cache_root: persist_cache.as_deref(),
        allow_macos_keychain: cfg!(target_os = "macos"),
        force_live: true,
        budget_tz: &tz,
        secret_store: &secret_store,
    };
    let mut snapshot = probe_all_internal(&fs, &cmd, &clock, &opts).0;
    let post_web_fp = crate::web_telemetry::web_telemetry_state_fingerprint(&fs);
    if let Some(ref cache_dir) = persist_cache {
        let _ = crate::history::record_and_attach_allowance_history_if_web_unchanged(
            cache_dir,
            &mut snapshot,
            || {
                post_web_fp == pre_web_fp
                    && crate::web_telemetry::web_telemetry_state_fingerprint(&fs) == pre_web_fp
            },
        );
    }
    snapshot
}

fn load_cached_snapshot_at(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    max_age_secs: u64,
    allow_macos_keychain: bool,
) -> Option<(String, DashboardSnapshot, claude_pro::ClaudeSnapshotAuth)> {
    let now = clock.now_unix_secs();
    let cache_path = fs
        .cache_dir()
        .map(|dir| join_path(&dir, &["pace", "last-snapshot.json"]))?;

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
        let current_budgets_fp = crate::budgets::budgets_state_fingerprint(fs);
        if cached.budgets_fingerprint != current_budgets_fp {
            return None;
        }
        let current_auth_index_fp = crate::secret_store::auth_index_state_fingerprint(fs);
        if cached.auth_index_fingerprint != current_auth_index_fp {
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
        return Some((cache_path, cached.snapshot, auth));
    }

    None
}

/// Loads the persisted snapshot from `~/.cache/pace/last-snapshot.json` when younger than `max_age_secs`.
#[must_use]
pub fn load_cached_snapshot(max_age_secs: u64) -> Option<DashboardSnapshot> {
    let fs = RealFileSystem::from_env();
    let cmd = RealCommandRunner;
    let clock = SystemClock;
    let now = clock.now_unix_secs();
    let cache_root = fs.cache_dir().map(PathBuf::from);
    let snap = load_cached_snapshot_at(&fs, &cmd, &clock, max_age_secs, cfg!(target_os = "macos"))
        .map(|(_, snap, _)| {
            advance_cached_snapshot_with_history(snap, now, cache_root.as_deref())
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
    let min_win_ts = windows
        .iter()
        .filter_map(|w| w.observed_at_unix_secs)
        .chain(
            provider
                .credit_balances
                .iter()
                .filter_map(|b| b.observed_at_unix_secs),
        )
        .min();
    min_win_ts.or_else(|| {
        matches!(
            provider.source_health,
            SourceHealth::LiveLocal | SourceHealth::LiveApi
        )
        .then_some(fallback)
    })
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
        let new_rem = ra - now_secs;
        let total_secs = w.window_secs.as_secs();
        let elapsed_secs = total_secs.saturating_sub(new_rem);
        Some(Ratio::from_parts(elapsed_secs, total_secs).unwrap_or(Ratio::ONE))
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
        .with_resets_at(resets_at),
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
    let obs_ts = windows
        .iter()
        .filter_map(|w| w.observed_at_unix_secs)
        .chain(
            credit_balances
                .iter()
                .filter_map(|b| b.observed_at_unix_secs),
        )
        .min()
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
    last_attempt: Option<pace_core::RefreshAttempt>,
    policy: AdvanceLivePolicy,
    dropped_any: bool,
    is_aged: bool,
    now_secs: u64,
) -> Option<pace_core::RefreshAttempt> {
    if dropped_any {
        Some(preserve_failure_or_stale(
            last_attempt,
            now_secs,
            "Shorter window reset since last cached observation",
        ))
    } else if policy == AdvanceLivePolicy::DemoteIfExpiredOrAged && is_aged {
        Some(preserve_failure_or_stale(
            last_attempt,
            now_secs,
            "Cached observation is older than 10m",
        ))
    } else {
        last_attempt
    }
}

fn oldest_observed_ts(
    windows: &[QuotaWindow],
    credit_balances: &[pace_core::CreditBalanceEntry],
    fallback: u64,
) -> u64 {
    windows
        .iter()
        .filter_map(|w| w.observed_at_unix_secs)
        .chain(
            credit_balances
                .iter()
                .filter_map(|b| b.observed_at_unix_secs),
        )
        .min()
        .unwrap_or(fallback)
}

fn advance_provider_to_now(
    p: ProviderSnapshot,
    base_ts: u64,
    now_secs: u64,
    policy: AdvanceLivePolicy,
    expired_hint: &str,
) -> ProviderSnapshot {
    let demote_if_aged = policy == AdvanceLivePolicy::DemoteIfExpiredOrAged;
    let age_cap_reason = provider_age_cap_reason(
        p.source_health,
        &p.state,
        &p.credit_balances,
        base_ts,
        now_secs,
        demote_if_aged,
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
    let reset_tokens = active_reset_tokens_at(p.reset_tokens, now_secs);
    if let Some(msg) = age_cap_reason {
        let mut degraded = crate::cache::make_degraded(p.id, p.detected_path, msg)
            .with_account_active(p.account_active)
            .with_last_attempt(Some(preserve_failure_or_stale(
                p.last_attempt,
                now_secs,
                msg,
            )));
        degraded.account_label = p.account_label;
        return degraded;
    }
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
    let prev_primary = crate::history::primary_history_window_identity(&windows);
    let remaining: Vec<QuotaWindow> = windows
        .into_iter()
        .filter_map(|w| advance_window_clock(&w, base_ts, now_secs))
        .collect();
    let next_primary = crate::history::primary_history_window_identity(&remaining);
    let dropped_any = remaining.len() < orig_len;
    if orig_len > 0 && remaining.is_empty() && p.credit_balances.is_empty() {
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
        unconf.account_label = p.account_label;
        return unconf;
    }
    let obs_ts = oldest_observed_ts(&remaining, &p.credit_balances, base_ts);
    let is_aged = now_secs.saturating_sub(obs_ts) >= pace_core::STALE_OBSERVATION_SECS;
    let source_health =
        resolve_advanced_source_health(p.source_health, policy, dropped_any, is_aged);
    let last_attempt =
        resolve_advanced_last_attempt(p.last_attempt, policy, dropped_any, is_aged, now_secs);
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
) -> DashboardSnapshot {
    let origin_sources: std::collections::BTreeMap<String, SourceHealth> = cached
        .providers
        .iter()
        .map(|p| (p.instance_key(), p.source_health))
        .collect();
    let mut advanced = advance_cached_snapshot(cached, now_secs);
    if let Some(root) = cache_root {
        crate::history::attach_allowance_history_with_origin(root, &mut advanced, &origin_sources);
    }
    advanced
}

fn advance_cached_snapshot(cached: DashboardSnapshot, now_secs: u64) -> DashboardSnapshot {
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
    normalize_account_active(&mut updated_providers);

    let mut advanced = build_dashboard(orig_captured, updated_providers);
    advanced.evaluated_at_unix_secs = Some(now_secs);
    advanced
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
    preserve_recent_live_on_timeout_inner(previous, fresh, now_secs, grace_secs).0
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

fn preserve_recent_live_on_timeout_inner(
    previous: Option<&DashboardSnapshot>,
    fresh: DashboardSnapshot,
    now_secs: u64,
    grace_secs: u64,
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
        let is_timeout = matches!(
            &snap.state,
            ProviderState::Degraded { reason } if reason.as_str().contains("timed out")
        );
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
            let had_windows = !windows.is_empty();
            let prev_primary = crate::history::primary_history_window_identity(windows);
            let advanced_windows: Vec<QuotaWindow> = windows
                .iter()
                .filter_map(|w| advance_window_clock(w, prev.captured_at_unix_secs, now_secs))
                .collect();
            let next_primary = crate::history::primary_history_window_identity(&advanced_windows);
            if (!had_windows || !advanced_windows.is_empty())
                && let Some(carried) = carry_forward_provider_snapshot(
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
    if let Ok(meta) = std::fs::symlink_metadata(&dir)
        && !meta.file_type().is_dir()
    {
        return;
    }
    if std::fs::create_dir_all(&dir).is_err() {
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
        let Some(observations) = read_observations_file_nofollow(Path::new(&path)) else {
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
    let meta = std::fs::symlink_metadata(&dir).ok()?;
    if !meta.file_type().is_dir() {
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

fn persist_cached_snapshot_file(
    cache_path: &str,
    snapshot: &DashboardSnapshot,
    claude_auth: claude_pro::ClaudeSnapshotAuth,
    web_state_fingerprint: String,
    budgets_fingerprint: Option<String>,
    auth_index_fingerprint: Option<String>,
) {
    let target = Path::new(cache_path);
    if let Ok(meta) = std::fs::symlink_metadata(target)
        && !meta.file_type().is_file()
    {
        return;
    }
    let Some(parent) = target.parent() else {
        return;
    };
    // Security control: reject symlinked or non-directory cache parents so atomic temp writes
    // never redirect outside `<cache_root>/pace`.
    if let Ok(meta) = std::fs::symlink_metadata(parent)
        && !meta.file_type().is_dir()
    {
        tracing::warn!(
            dir = %parent.display(),
            "refusing to persist snapshot under symlinked or non-directory cache path"
        );
        return;
    }
    let envelope = CachedSnapshotFile {
        snapshot: snapshot.clone(),
        claude_auth: Some(claude_auth),
        web_state_fingerprint: Some(web_state_fingerprint),
        budgets_fingerprint,
        auth_index_fingerprint,
    };
    if std::fs::create_dir_all(parent).is_ok()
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

#[derive(Clone)]
struct LiveProbeOpts<'a> {
    persist_cache_root: Option<&'a Path>,
    allow_macos_keychain: bool,
    force_live: bool,
    budget_tz: crate::spend::SpendTimeZone,
    secret_store: &'a dyn pace_core::SecretStore,
}

fn probe_live_and_persist(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    cache_path: Option<&str>,
    previous: Option<(String, DashboardSnapshot, claude_pro::ClaudeSnapshotAuth)>,
    opts: &LiveProbeOpts<'_>,
) -> DashboardSnapshot {
    let pre_web_fp = crate::web_telemetry::web_telemetry_state_fingerprint(fs);
    let pre_budgets_fp = crate::budgets::budgets_state_fingerprint(fs);
    let pre_auth_index_fp = crate::secret_store::auth_index_state_fingerprint(fs);
    let sweep_opts = ProbeSweepOpts {
        persist_cache_root: opts.persist_cache_root,
        allow_macos_keychain: opts.allow_macos_keychain,
        force_live: opts.force_live,
        budget_tz: &opts.budget_tz,
        secret_store: opts.secret_store,
    };
    let (raw_snapshot, fresh_claude_auth) = probe_all_internal(fs, cmd, clock, &sweep_opts);
    let snapshot_now = raw_snapshot.captured_at_unix_secs;
    let post_web_fp = crate::web_telemetry::web_telemetry_state_fingerprint(fs);
    let (mut snapshot, claude_restored) = preserve_recent_live_on_timeout_inner(
        previous.as_ref().map(|(_, s, _)| s),
        raw_snapshot,
        snapshot_now,
        RECENT_LIVE_GRACE_SECS,
    );
    let web_unchanged = opts.persist_cache_root.map_or_else(
        || post_web_fp == pre_web_fp,
        |root| {
            crate::history::record_and_attach_allowance_history_if_web_unchanged(
                root,
                &mut snapshot,
                || {
                    post_web_fp == pre_web_fp
                        && crate::web_telemetry::web_telemetry_state_fingerprint(fs) == pre_web_fp
                },
            )
        },
    );
    let final_claude_active = snapshot
        .providers
        .iter()
        .any(|p| p.id == ProviderId::ClaudePro && matches!(p.state, ProviderState::Active { .. }));
    let persisted_auth = match (claude_restored, final_claude_active, previous) {
        (_, false, _) => claude_pro::ClaudeSnapshotAuth::NonOauth,
        (true, true, Some((_, _, prev_auth))) => prev_auth,
        _ => fresh_claude_auth,
    };
    if let Some(path) = cache_path {
        if web_unchanged {
            persist_cached_snapshot_file(
                path,
                &snapshot,
                persisted_auth,
                post_web_fp,
                pre_budgets_fp,
                pre_auth_index_fp,
            );
        } else if Path::new(path)
            .parent()
            .is_some_and(|p| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_dir()))
        {
            let _ = std::fs::remove_file(path);
        }
    }
    if let Some(root) = opts.persist_cache_root {
        record_observation_in_cache(root, &snapshot);
    }
    snapshot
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
    let cache_path = fs
        .cache_dir()
        .map(|dir| join_path(&dir, &["pace", "last-snapshot.json"]));
    let previous = load_cached_snapshot_at(
        fs,
        cmd,
        clock,
        RECENT_LIVE_GRACE_SECS,
        opts.allow_macos_keychain,
    );

    if !opts.force_live
        && opts.ttl_secs > 0
        && let Some((_, ref prev_snap, _)) = previous
        && (now.saturating_sub(prev_snap.captured_at_unix_secs)) <= opts.ttl_secs
    {
        tracing::debug!(
            age_secs = now - prev_snap.captured_at_unix_secs,
            "returning cached snapshot"
        );
        let advanced =
            advance_cached_snapshot_with_history(prev_snap.clone(), now, opts.persist_cache_root);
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
    probe_live_and_persist(
        fs,
        cmd,
        clock,
        cache_path.as_deref(),
        previous,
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
    let cache_path = fs
        .cache_dir()
        .map(|dir| join_path(&dir, &["pace", "last-snapshot.json"]));
    let cached = load_cached_snapshot_at(
        fs,
        cmd,
        clock,
        opts.stale_max_age_secs,
        opts.allow_macos_keychain,
    );
    if let Some((_, snap, _)) = cached {
        let age_secs = now.saturating_sub(snap.captured_at_unix_secs);
        if age_secs <= opts.warm_ttl_secs {
            tracing::debug!(age_secs, "returning warm cached ambient snapshot");
            let advanced = advance_cached_snapshot_with_history(snap, now, opts.persist_cache_root);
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
        let advanced = advance_cached_snapshot_with_history(snap, now, opts.persist_cache_root);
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
    let snapshot = probe_live_and_persist(
        fs,
        cmd,
        clock,
        cache_path.as_deref(),
        None,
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
/// - Cold miss or invalidated fingerprint: runs a bounded live probe and persists the cache.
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
                detected_path: Some("/Users/matt/.grok".to_owned()),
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
                detected_path: Some("/Users/matt/.grok".to_owned()),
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
                    "/Users/matt/.codex",
                    "ChatGPT Plus",
                    vec![short_5h, live_7d],
                    30,
                ),
                test_live_provider(
                    ProviderId::GrokUltra,
                    "Grok Ultra",
                    "Grok",
                    "/Users/matt/.grok",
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
                detected_path: Some("/Users/matt/.grok".to_owned()),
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
                detected_path: Some("/Users/matt/.grok".to_owned()),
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

    #[test]
    fn demoted_web_cache_and_expired_5h_window_preserve_history_isolation()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::advance_cached_snapshot_with_history;
        use pace_core::{NonEmptyLabel, WindowDuration, WindowKind};

        let tmp = tempfile::TempDir::new()?;
        let t0 = 1_765_000_000_u64;
        let lbl = |s: &str| NonEmptyLabel::new(s).unwrap_or_else(|_| NonEmptyLabel::fallback());
        let mk_claude = |source_health, windows| {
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
        };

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

        let aged =
            advance_cached_snapshot_with_history(web_snap.clone(), t0 + 600, Some(tmp.path()));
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

        let expired_5h = advance_cached_snapshot_with_history(web_snap, t0 + 700, Some(tmp.path()));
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
        let prev = Some((
            String::new(),
            build_dashboard(may14_end - 60, vec![prev_grok]),
            crate::claude_pro::ClaudeSnapshotAuth::NonOauth,
        ));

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
        };
        let _ = super::probe_all_internal(&fs, &cmd, &baseline_clock, &sweep_opts);
        let probe_calls = baseline_clock.calls.load(Ordering::Relaxed);

        let midnight_clock = JumpAfterClock {
            before: may14_end,
            after: may15_start,
            jump_at: probe_calls,
            calls: AtomicUsize::new(0),
        };
        let snap = super::probe_live_and_persist(&fs, &cmd, &midnight_clock, None, prev, &opts);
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
            updated_at_unix_secs: 1_765_000_000,
            revision: 0,
        })?;
        idx.upsert(crate::secret_store::AuthIndexEntry {
            provider_id: ProviderId::OpenRouter,
            account_label: "default".to_owned(),
            region: None,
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
            updated_at_unix_secs: 1_765_000_000,
            revision: 0,
        })?;
        crate::secret_store::save_auth_index_to_dir(&cfg_root, &idx)?;
        store.insert(ProviderId::Kimi, "default", "sk-ms-budget-test");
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
        assert!(matches!(k_complete.state, ProviderState::Active { .. }));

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
}
