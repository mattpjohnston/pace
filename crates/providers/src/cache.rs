use jiff::Timestamp;
use pace_core::{
    AttributionSummary, Clock, FileSystem, FsError, NonEmptyLabel, ProviderId, ProviderSnapshot,
    ProviderState, QuotaWindow, Ratio, SourceHealth, UsdAmount, WindowDuration, WindowKind,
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
    /// Optional non-secret account or workspace scope label (e.g. `"Personal"`, `"Work"`).
    #[serde(default)]
    pub account_label: Option<String>,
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

pub(crate) struct ResolvedWindowAnchor {
    pub(crate) used: Ratio,
    pub(crate) elapsed: Option<Ratio>,
    pub(crate) anchored_reset: Option<u64>,
    pub(crate) expired: bool,
}

/// Resolves effective `(used, elapsed, anchored_reset, expired)` from an explicit reset timestamp,
/// or derives a fixed reset anchor from `observed_at + remaining_secs(explicit_elapsed)` so
/// elapsed-only observations advance with wall time and preserve their observation identity across
/// refreshes.
#[must_use]
pub(crate) fn resolve_window_with_anchor(
    raw_used: Ratio,
    reset_ts: Option<u64>,
    explicit_elapsed: Option<Ratio>,
    duration: WindowDuration,
    observed_at: Option<u64>,
    now_secs: u64,
) -> ResolvedWindowAnchor {
    let derived_reset = if reset_ts.is_none() {
        explicit_elapsed
            .zip(observed_at)
            .map(|(e, obs)| obs.saturating_add(pace_core::pacing::remaining_secs(e, duration)))
    } else {
        None
    };
    let effective_reset = reset_ts.or(derived_reset);
    if derived_reset.is_some()
        && let Some(ts) = effective_reset
        && ts == now_secs.saturating_add(duration.as_secs())
        && explicit_elapsed.is_some_and(|e| e.to_ppm() == 0)
    {
        return ResolvedWindowAnchor {
            used: raw_used,
            elapsed: Some(Ratio::ZERO),
            anchored_reset: Some(ts),
            expired: false,
        };
    }
    let expired = effective_reset.is_some_and(|ts| ts <= now_secs);
    let (effective_used, elapsed) = resolve_used_and_elapsed(
        raw_used,
        effective_reset,
        explicit_elapsed,
        duration,
        now_secs,
    );
    let anchored_reset = effective_reset.filter(|&ra| elapsed.is_some() && ra > now_secs);
    ResolvedWindowAnchor {
        used: effective_used,
        elapsed,
        anchored_reset,
        expired,
    }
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
) -> Option<ProviderSnapshot> {
    match cache {
        CacheLoad::Loaded(file) => find_cached_entry(file, id).map(|entry| {
            snapshot_from_cache(
                id,
                entry,
                file.file_mtime_unix,
                detected_path.map(str::to_owned),
                clock,
            )
        }),
        CacheLoad::Corrupt(err) => Some(make_degraded(id, detected_path.map(str::to_owned), err)),
        CacheLoad::Missing => None,
    }
}

fn build_cached_window(
    cw: &CachedWindow,
    observed_at: Option<u64>,
    now: u64,
) -> Result<QuotaWindow, &'static str> {
    let used =
        Ratio::clamped(cw.used_ratio).map_err(|_| "Invalid used_ratio in pace usage cache")?;
    let duration = match cw.window_secs {
        Some(secs) => WindowDuration::new(secs).map_err(|_| "Zero window_secs in cache")?,
        None => default_duration_for_kind(cw.kind),
    };
    let cost_usd = match cw.cost_usd {
        Some(v) => Some(UsdAmount::new(v).map_err(|_| "Invalid cost_usd in cache")?),
        None => None,
    };
    let budget_usd = match cw.budget_usd {
        Some(v) => Some(UsdAmount::new(v).map_err(|_| "Invalid budget_usd in cache")?),
        None => None,
    };
    let pool_label = cw
        .pool_label
        .as_deref()
        .and_then(|s| NonEmptyLabel::new(s).ok());
    let reset_ts = cw
        .resets_at_unix
        .or_else(|| cw.resets_at_iso.as_deref().and_then(parse_rfc3339_unix));
    let explicit_elapsed = cw.elapsed_ratio.and_then(|r| Ratio::clamped(r).ok());
    let resolved =
        resolve_window_with_anchor(used, reset_ts, explicit_elapsed, duration, observed_at, now);
    let effective_cost = if resolved.expired { None } else { cost_usd };
    Ok(make_quota_window(
        cw.kind,
        pool_label,
        resolved.used,
        resolved.elapsed,
        duration,
        observed_at,
        effective_cost,
        budget_usd,
    )
    .with_resets_at(resolved.anchored_reset))
}

/// Converts a [`CachedProviderEntry`] into a validated [`ProviderSnapshot`].
#[must_use]
pub fn snapshot_from_cache(
    id: ProviderId,
    entry: &CachedProviderEntry,
    file_mtime_unix: Option<u64>,
    detected_path: Option<String>,
    clock: &dyn Clock,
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
        match build_cached_window(cw, observed_at, now) {
            Ok(win) => windows.push(win),
            Err(reason) => return make_degraded(id, detected_path, reason),
        }
    }

    let plan_label =
        NonEmptyLabel::new(&entry.plan_label).unwrap_or_else(|_| static_label(id.display_name()));

    let account_label = entry
        .account_label
        .as_deref()
        .and_then(crate::web_telemetry::sanitize_account_label);

    // Derive attribution strictly from the cache entry so unverified local session data never leaks in.
    let top_attribution = entry.top_attribution.as_ref().and_then(|attr| {
        let project = NonEmptyLabel::new(&attr.top_project).ok()?;
        let model = NonEmptyLabel::new(&attr.top_model).ok()?;
        let cache_hit_ratio = attr.cache_hit_ratio.and_then(|r| Ratio::clamped(r).ok());
        Some(AttributionSummary {
            top_project: project,
            top_model: model,
            cache_hit_ratio,
        })
    });

    let sparkline: Vec<u8> = entry.sparkline.iter().map(|&v| v.min(100)).collect();

    ProviderSnapshot {
        id,
        display_name: static_label(id.display_name()),
        short_code: static_label(id.short_code()),
        account_label,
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
        account_label: None,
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
        account_label: None,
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

#[cfg(test)]
mod tests {
    use super::*;
    use pace_core::{VirtualClock, build_dashboard};

    #[test]
    fn snapshot_from_cache_preserves_resets_at_iso_observation_id_across_refresh()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000;
        let reset_at = 1_766_296_000;
        let entry = CachedProviderEntry {
            plan_label: "OpenCode Go".to_owned(),
            account_label: Some("Personal".to_owned()),
            observed_at_unix: Some(now),
            windows: vec![CachedWindow {
                kind: WindowKind::Monthly,
                pool_label: None,
                used_ratio: 0.65,
                elapsed_ratio: None,
                resets_at_unix: None,
                resets_at_iso: Some("2025-12-21T05:46:40Z".to_owned()),
                window_secs: Some(WindowDuration::MONTHLY_30D.as_secs()),
                cost_usd: None,
                budget_usd: None,
            }],
            sparkline: Vec::new(),
            top_attribution: None,
        };

        let s1 = build_dashboard(
            now,
            vec![snapshot_from_cache(
                ProviderId::OpenCodeGo,
                &entry,
                None,
                None,
                &VirtualClock::new(now),
            )],
        );
        let s2 = build_dashboard(
            now + 4,
            vec![snapshot_from_cache(
                ProviderId::OpenCodeGo,
                &entry,
                None,
                None,
                &VirtualClock::new(now + 4),
            )],
        );
        let b1 = s1.bottleneck.as_ref().ok_or("missing b1")?;
        let b2 = s2.bottleneck.as_ref().ok_or("missing b2")?;
        assert_eq!(b1.resets_at_unix_secs, Some(reset_at));
        assert_eq!(b2.resets_at_unix_secs, Some(reset_at));
        assert_eq!(b1.observation_id, b2.observation_id);
        Ok(())
    }

    #[test]
    fn snapshot_from_cache_uses_only_cached_attribution() -> Result<(), Box<dyn std::error::Error>>
    {
        let now = 1_765_000_000;
        let work_entry_empty = CachedProviderEntry {
            plan_label: "Claude Team".to_owned(),
            account_label: Some("Work".to_owned()),
            observed_at_unix: Some(now),
            windows: vec![CachedWindow {
                kind: WindowKind::Rolling5h,
                pool_label: None,
                used_ratio: 0.45,
                elapsed_ratio: Some(0.5),
                resets_at_unix: None,
                resets_at_iso: None,
                window_secs: None,
                cost_usd: None,
                budget_usd: None,
            }],
            sparkline: Vec::new(),
            top_attribution: None,
        };
        let snap_empty = snapshot_from_cache(
            ProviderId::ClaudePro,
            &work_entry_empty,
            None,
            None,
            &VirtualClock::new(now),
        );
        let ProviderState::Active {
            top_attribution: empty_attr,
            ..
        } = snap_empty.state
        else {
            return Err("expected Active snapshot".into());
        };
        assert!(empty_attr.is_none());

        let work_entry_with_attr = CachedProviderEntry {
            top_attribution: Some(CachedAttribution {
                top_project: "work-repo".to_owned(),
                top_model: "claude-opus-4-6".to_owned(),
                cache_hit_ratio: Some(0.5),
            }),
            ..work_entry_empty
        };
        let snap_preserved = snapshot_from_cache(
            ProviderId::ClaudePro,
            &work_entry_with_attr,
            None,
            None,
            &VirtualClock::new(now),
        );
        let ProviderState::Active {
            top_attribution: preserved_attr,
            ..
        } = snap_preserved.state
        else {
            return Err("expected Active snapshot".into());
        };
        assert_eq!(
            preserved_attr.as_ref().map(|a| a.top_project.as_str()),
            Some("work-repo")
        );

        let oversized_entry = CachedProviderEntry {
            account_label: Some("w".repeat(70)),
            ..work_entry_with_attr
        };
        let snap_oversized = snapshot_from_cache(
            ProviderId::ClaudePro,
            &oversized_entry,
            None,
            None,
            &VirtualClock::new(now),
        );
        assert!(snap_oversized.account_label.is_none());
        Ok(())
    }

    #[test]
    fn snapshot_from_cache_clears_expired_spend() -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000;
        let obs_ts = now - 86_400;
        let entry = CachedProviderEntry {
            plan_label: "OpenCode Go".to_owned(),
            account_label: None,
            observed_at_unix: Some(obs_ts),
            windows: vec![CachedWindow {
                kind: WindowKind::Monthly,
                pool_label: None,
                used_ratio: 0.90,
                elapsed_ratio: Some(0.99),
                resets_at_unix: None,
                resets_at_iso: None,
                window_secs: Some(WindowDuration::MONTHLY_30D.as_secs()),
                cost_usd: Some(9.0),
                budget_usd: Some(10.0),
            }],
            sparkline: Vec::new(),
            top_attribution: None,
        };
        let snap = snapshot_from_cache(
            ProviderId::OpenCodeGo,
            &entry,
            None,
            None,
            &VirtualClock::new(now),
        );
        let ProviderState::Active { windows, .. } = snap.state else {
            return Err("expected Active snapshot".into());
        };
        assert_eq!(windows[0].used, Ratio::ZERO);
        assert!(windows[0].elapsed.is_none());
        assert!(windows[0].cost_usd.is_none());
        assert!(windows[0].budget_usd.is_some());
        Ok(())
    }

    #[test]
    fn snapshot_from_cache_elapsed_only_anchors_reset_and_advances_across_refresh()
    -> Result<(), Box<dyn std::error::Error>> {
        let obs_ts = 1_765_000_000;
        let expected_reset = obs_ts + 9_000;
        let entry = CachedProviderEntry {
            plan_label: "Claude Pro".to_owned(),
            account_label: Some("Personal".to_owned()),
            observed_at_unix: Some(obs_ts),
            windows: vec![CachedWindow {
                kind: WindowKind::Rolling5h,
                pool_label: None,
                used_ratio: 0.72,
                elapsed_ratio: Some(0.5),
                resets_at_unix: None,
                resets_at_iso: None,
                window_secs: None,
                cost_usd: None,
                budget_usd: None,
            }],
            sparkline: Vec::new(),
            top_attribution: None,
        };

        let s1 = build_dashboard(
            obs_ts,
            vec![snapshot_from_cache(
                ProviderId::ClaudePro,
                &entry,
                None,
                None,
                &VirtualClock::new(obs_ts),
            )],
        );
        let s2 = build_dashboard(
            obs_ts + 60,
            vec![snapshot_from_cache(
                ProviderId::ClaudePro,
                &entry,
                None,
                None,
                &VirtualClock::new(obs_ts + 60),
            )],
        );
        let s3 = build_dashboard(
            obs_ts + 90,
            vec![snapshot_from_cache(
                ProviderId::ClaudePro,
                &entry,
                None,
                None,
                &VirtualClock::new(obs_ts + 90),
            )],
        );
        let b1 = s1.bottleneck.as_ref().ok_or("missing b1")?;
        let b2 = s2.bottleneck.as_ref().ok_or("missing b2")?;
        let b3 = s3.bottleneck.as_ref().ok_or("missing b3")?;
        assert_eq!(b1.resets_at_unix_secs, Some(expected_reset));
        assert_eq!(b2.resets_at_unix_secs, Some(expected_reset));
        assert_eq!(b3.resets_at_unix_secs, Some(expected_reset));
        assert_eq!(b1.observation_id, b2.observation_id);
        assert_eq!(b1.observation_id, b3.observation_id);
        assert_eq!(b1.resets_in_secs, Some(9_000));
        // Ratio::from_parts(9_060, 18_000) truncates to 503_333 ppm, yielding 8_941s remaining.
        assert_eq!(b2.resets_in_secs, Some(8_941));
        assert_eq!(b3.resets_in_secs, Some(8_910));
        Ok(())
    }
}
