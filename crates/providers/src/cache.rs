use jiff::Timestamp;
use pace_core::{
    AttributionSummary, Clock, FileSystem, FsError, NonEmptyLabel, ProviderId, ProviderSnapshot,
    ProviderState, Ratio, SourceHealth, UsdAmount, WindowDuration, WindowKind,
    pacing::make_quota_window,
};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::str::FromStr;

/// Result of loading `~/.cache/pace/usage.json` once per dashboard probe.
#[derive(Debug, Clone)]
pub enum CacheLoad {
    /// No cache file exists on disk.
    Missing,
    /// Valid parsed cache payload.
    Loaded(UsageCacheFile),
    /// Cache file exists but is unreadable or malformed JSON.
    Corrupt(String),
}

/// Root cache file format stored at `<cache_dir>/pace/usage.json` or `~/.pace/usage.json`.
#[derive(Debug, Clone, Deserialize)]
pub struct UsageCacheFile {
    /// Map keyed by `ProviderId` slug (`claude-pro`), serde `snake_case` (`chat_gpt_plus`), or compact (`chatgpt_plus`).
    pub providers: BTreeMap<String, CachedProviderEntry>,
    /// File modification time captured when `usage.json` was loaded.
    #[serde(skip)]
    pub file_mtime_unix: Option<u64>,
}

/// Cached non-secret usage snapshot for a single provider.
#[derive(Debug, Clone, Deserialize)]
pub struct CachedProviderEntry {
    /// Subscription label (e.g. `"Claude Pro"`, `"Google AI Ultra"`).
    pub plan_label: String,
    /// Active quota windows for this provider.
    pub windows: Vec<CachedWindow>,
    /// Optional 0..=100 recent activity samples for Layer 2 sparklines.
    #[serde(default)]
    pub sparkline: Vec<u8>,
    /// Optional top repo/model attribution.
    #[serde(default)]
    pub top_attribution: Option<CachedAttribution>,
    /// Optional UNIX observation timestamp for cache freshness.
    #[serde(default)]
    pub observed_at_unix: Option<u64>,
}

/// Single cached quota window.
#[derive(Debug, Clone, Deserialize)]
pub struct CachedWindow {
    /// Window cadence (`rolling_5h`, `weekly_7d`, `monthly`, `daily_api`).
    pub kind: WindowKind,
    /// Optional sub-pool label (e.g. `"Gemini"`, `"3P"`).
    #[serde(default)]
    pub pool_label: Option<String>,
    /// Normalized consumed ratio in `0.0..=1.0`.
    pub used_ratio: f64,
    /// Optional explicit elapsed ratio (`0.0..=1.0`). When omitted, computed from `resets_at_unix` or `resets_at_iso`.
    #[serde(default)]
    pub elapsed_ratio: Option<f64>,
    /// Optional reset timestamp in UNIX seconds.
    #[serde(default)]
    pub resets_at_unix: Option<u64>,
    /// Optional ISO-8601 reset timestamp.
    #[serde(default)]
    pub resets_at_iso: Option<String>,
    /// Optional window duration override in seconds.
    #[serde(default)]
    pub window_secs: Option<u64>,
    /// Optional USD cost consumed in this window.
    #[serde(default)]
    pub cost_usd: Option<f64>,
    /// Optional USD budget cap for pooled plans.
    #[serde(default)]
    pub budget_usd: Option<f64>,
}

/// Cached attribution hint.
#[derive(Debug, Clone, Deserialize)]
pub struct CachedAttribution {
    /// Top repository or directory name.
    pub top_project: String,
    /// Top model name.
    pub top_model: String,
    /// Prompt cache hit ratio (`0.0..=1.0`).
    #[serde(default)]
    pub cache_hit_ratio: Option<f64>,
}

/// Joins path segments onto a base directory path using OS path separators.
#[must_use]
pub fn join_path(base: &str, segments: &[&str]) -> String {
    let mut pb = PathBuf::from(base);
    for seg in segments {
        pb.push(seg);
    }
    pb.to_string_lossy().into_owned()
}

/// Parses an RFC3339 timestamp into whole UNIX seconds using `jiff`.
#[must_use]
pub fn parse_rfc3339_unix(iso: &str) -> Option<u64> {
    let ts = Timestamp::from_str(iso).ok()?;
    u64::try_from(ts.as_second()).ok()
}

/// Resolves effective `(used, elapsed)` pair, zeroing expired windows and letting active reset timestamps override stale explicit elapsed ratios.
#[must_use]
pub fn resolve_used_and_elapsed(
    raw_used: Ratio,
    reset_ts: Option<u64>,
    explicit_elapsed: Option<Ratio>,
    duration: WindowDuration,
    now_secs: u64,
) -> (Ratio, Option<Ratio>) {
    let Some(ts) = reset_ts else {
        return (raw_used, explicit_elapsed);
    };
    if ts <= now_secs {
        return (Ratio::ZERO, None);
    }
    (raw_used, elapsed_from_reset(ts, duration, now_secs))
}

/// Computes elapsed fraction in `(0.0..=1.0)` from a future `resets_at_unix` timestamp, or `None` if expired or skewed beyond `duration`.
#[must_use]
pub fn elapsed_from_reset(
    resets_at_unix: u64,
    duration: WindowDuration,
    now_secs: u64,
) -> Option<Ratio> {
    if resets_at_unix <= now_secs {
        return None;
    }
    let total = duration.as_secs();
    let remaining = resets_at_unix - now_secs;
    if remaining >= total {
        return None;
    }
    let elapsed_secs = total - remaining;
    Ratio::from_parts(elapsed_secs, total).ok()
}

/// Returns true when cached telemetry is older than 7 days or more than 5 minutes ahead of `now_secs`.
#[must_use]
pub(crate) const fn is_telemetry_stale_or_future(observed_at: u64, now_secs: u64) -> bool {
    observed_at > now_secs.saturating_add(300)
        || now_secs.saturating_sub(observed_at) > WindowDuration::WEEKLY_7D.as_secs()
}

/// Returns the default [`WindowDuration`] for a [`WindowKind`].
#[must_use]
pub const fn default_duration_for_kind(kind: WindowKind) -> WindowDuration {
    match kind {
        WindowKind::Rolling5h => WindowDuration::ROLLING_5H,
        WindowKind::Weekly7d => WindowDuration::WEEKLY_7D,
        WindowKind::Monthly => WindowDuration::MONTHLY_30D,
        WindowKind::DailyApi => WindowDuration::DAILY_24H,
    }
}

/// Appends `candidate` only if not already present in `paths`.
pub fn push_unique_path(paths: &mut Vec<String>, candidate: String) {
    if !paths.contains(&candidate) {
        paths.push(candidate);
    }
}

/// Loads `pace/usage.json` once from `<cache_dir>/pace/usage.json` or `~/.pace/usage.json`.
#[must_use]
pub fn load_usage_cache(fs: &dyn FileSystem) -> CacheLoad {
    let mut candidates = Vec::new();
    if let Some(cache) = fs.cache_dir() {
        push_unique_path(&mut candidates, join_path(&cache, &["pace", "usage.json"]));
    }
    if let Some(home) = fs.home_dir() {
        push_unique_path(
            &mut candidates,
            join_path(home, &[".cache", "pace", "usage.json"]),
        );
        push_unique_path(&mut candidates, join_path(home, &[".pace", "usage.json"]));
    }

    for path in candidates {
        match fs.read_to_string(&path) {
            Ok(raw) => {
                return match serde_json::from_str::<UsageCacheFile>(&raw) {
                    Ok(mut parsed) => {
                        parsed.file_mtime_unix = fs.mtime_unix_secs(&path).ok();
                        CacheLoad::Loaded(parsed)
                    }
                    Err(err) => CacheLoad::Corrupt(format!("invalid pace usage cache JSON: {err}")),
                };
            }
            Err(FsError::NotFound(_)) => {}
            Err(err) => return CacheLoad::Corrupt(err.to_string()),
        }
    }

    CacheLoad::Missing
}

/// Looks up a cached provider entry by slug (`chatgpt-plus`), serde `snake_case` (`chat_gpt_plus`), or compact (`chatgpt_plus`).
#[must_use]
pub fn find_cached_entry(cache: &UsageCacheFile, id: ProviderId) -> Option<&CachedProviderEntry> {
    let serde_key = serde_json::to_value(id)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned));
    let compact_snake = id.cli_slug().replace('-', "_");

    cache
        .providers
        .get(id.cli_slug())
        .or_else(|| serde_key.as_deref().and_then(|k| cache.providers.get(k)))
        .or_else(|| cache.providers.get(&compact_snake))
}

/// Resolves a provider snapshot from loaded or corrupt `usage.json` cache state, if applicable.
#[must_use]
pub fn resolve_cache_fallback(
    id: ProviderId,
    cache: &CacheLoad,
    detected_path: Option<&str>,
    clock: &dyn Clock,
    attribution_override: Option<AttributionSummary>,
) -> Option<ProviderSnapshot> {
    match cache {
        CacheLoad::Loaded(file) => find_cached_entry(file, id).map(|entry| {
            snapshot_from_cache(
                id,
                entry,
                file.file_mtime_unix,
                detected_path.map(str::to_owned),
                clock,
                attribution_override,
            )
        }),
        CacheLoad::Corrupt(err) => Some(make_degraded(id, detected_path.map(str::to_owned), err)),
        CacheLoad::Missing => None,
    }
}

/// Converts a [`CachedProviderEntry`] into a validated [`ProviderSnapshot`].
#[must_use]
pub fn snapshot_from_cache(
    id: ProviderId,
    entry: &CachedProviderEntry,
    file_mtime_unix: Option<u64>,
    detected_path: Option<String>,
    clock: &dyn Clock,
    attribution_override: Option<AttributionSummary>,
) -> ProviderSnapshot {
    if entry.windows.is_empty() {
        return make_degraded(id, detected_path, "Cached provider entry has zero windows");
    }

    let now = clock.now_unix_secs();
    let observed_at = entry.observed_at_unix.or(file_mtime_unix);
    if observed_at.is_some_and(|ts| is_telemetry_stale_or_future(ts, now)) {
        return make_degraded(
            id,
            detected_path,
            "Cached telemetry in usage.json is stale (>7d) or ahead of clock",
        );
    }
    let mut windows = Vec::with_capacity(entry.windows.len());

    for cw in &entry.windows {
        let Ok(used) = Ratio::clamped(cw.used_ratio) else {
            return make_degraded(id, detected_path, "Invalid used_ratio in pace usage cache");
        };
        let duration = match cw.window_secs {
            Some(secs) => match WindowDuration::new(secs) {
                Ok(d) => d,
                Err(_) => return make_degraded(id, detected_path, "Zero window_secs in cache"),
            },
            None => default_duration_for_kind(cw.kind),
        };

        let cost_usd = match cw.cost_usd {
            Some(v) => match UsdAmount::new(v) {
                Ok(amt) => Some(amt),
                Err(_) => return make_degraded(id, detected_path, "Invalid cost_usd in cache"),
            },
            None => None,
        };
        let budget_usd = match cw.budget_usd {
            Some(v) => match UsdAmount::new(v) {
                Ok(amt) => Some(amt),
                Err(_) => return make_degraded(id, detected_path, "Invalid budget_usd in cache"),
            },
            None => None,
        };

        let pool_label = cw
            .pool_label
            .as_deref()
            .and_then(|s| NonEmptyLabel::new(s).ok());

        let (effective_used, elapsed) = resolve_window_state(cw, used, duration, now);
        windows.push(make_quota_window(
            cw.kind,
            pool_label,
            effective_used,
            elapsed,
            duration,
            observed_at,
            cost_usd,
            budget_usd,
        ));
    }

    let plan_label =
        NonEmptyLabel::new(&entry.plan_label).unwrap_or_else(|_| static_label(id.display_name()));

    let top_attribution = attribution_override.or_else(|| {
        entry.top_attribution.as_ref().and_then(|attr| {
            let project = NonEmptyLabel::new(&attr.top_project).ok()?;
            let model = NonEmptyLabel::new(&attr.top_model).ok()?;
            let cache_hit_ratio = attr.cache_hit_ratio.and_then(|r| Ratio::clamped(r).ok());
            Some(AttributionSummary {
                top_project: project,
                top_model: model,
                cache_hit_ratio,
            })
        })
    });

    let sparkline: Vec<u8> = if entry.sparkline.is_empty() {
        windows
            .first()
            .map_or_default(|w| vec![w.used.percent_rounded()])
    } else {
        entry.sparkline.iter().map(|&v| v.min(100)).collect()
    };

    ProviderSnapshot {
        id,
        display_name: static_label(id.display_name()),
        short_code: static_label(id.short_code()),
        source_health: SourceHealth::SnapshotCache,
        detected_path,
        state: ProviderState::Active {
            plan_label,
            windows,
            sparkline,
            top_attribution,
        },
    }
}

fn resolve_window_state(
    cw: &CachedWindow,
    used: Ratio,
    duration: WindowDuration,
    now_secs: u64,
) -> (Ratio, Option<Ratio>) {
    let reset_ts = cw
        .resets_at_unix
        .or_else(|| cw.resets_at_iso.as_deref().and_then(parse_rfc3339_unix));
    let explicit_elapsed = cw.elapsed_ratio.and_then(|r| Ratio::clamped(r).ok());
    resolve_used_and_elapsed(used, reset_ts, explicit_elapsed, duration, now_secs)
}

/// Builds a standardized `Unconfigured` snapshot.
#[must_use]
pub fn make_unconfigured(
    id: ProviderId,
    source_health: SourceHealth,
    detected_path: Option<String>,
    hint: &str,
) -> ProviderSnapshot {
    ProviderSnapshot {
        id,
        display_name: static_label(id.display_name()),
        short_code: static_label(id.short_code()),
        source_health,
        detected_path,
        state: ProviderState::Unconfigured {
            hint: NonEmptyLabel::new(hint).unwrap_or_else(|_| static_label("Not configured")),
        },
    }
}

/// Builds a standardized `Degraded` snapshot.
#[must_use]
pub fn make_degraded(
    id: ProviderId,
    detected_path: Option<String>,
    reason: &str,
) -> ProviderSnapshot {
    ProviderSnapshot {
        id,
        display_name: static_label(id.display_name()),
        short_code: static_label(id.short_code()),
        source_health: SourceHealth::ParseError,
        detected_path,
        state: ProviderState::Degraded {
            reason: NonEmptyLabel::new(reason).unwrap_or_else(|_| static_label("Telemetry error")),
        },
    }
}

/// Converts a static non-empty string slice into a [`NonEmptyLabel`] without panicking.
#[must_use]
pub fn static_label(text: &'static str) -> NonEmptyLabel {
    NonEmptyLabel::new(text).unwrap_or_else(|_| NonEmptyLabel::fallback())
}
