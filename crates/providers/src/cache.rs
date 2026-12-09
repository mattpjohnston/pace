use chrono::DateTime;
use pace_core::{
    AttributionSummary, Clock, FileSystem, NonEmptyLabel, ProviderId, ProviderSnapshot,
    ProviderState, Ratio, SourceHealth, WindowDuration, WindowKind, pacing::make_quota_window,
};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Root cache file format stored at `~/.cache/pace/usage.json` or `~/.pace/usage.json`.
#[derive(Debug, Clone, Deserialize)]
pub struct UsageCacheFile {
    /// Map keyed by `ProviderId::cli_slug()` (e.g. `claude-pro`, `google-ultra`) or `snake_case`.
    pub providers: BTreeMap<String, CachedProviderEntry>,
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
}

/// Single cached quota window.
#[derive(Debug, Clone, Deserialize)]
pub struct CachedWindow {
    /// Window cadence (`rolling_5h`, `weekly_7d`, `monthly`, `daily_api`).
    pub kind: WindowKind,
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
    /// Optional window duration override in seconds (defaults to standard duration for `kind`).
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

/// Loads `~/.cache/pace/usage.json` or `~/.pace/usage.json` if present.
///
/// # Errors
///
/// Returns an error string if the cache file exists but cannot be read or parsed as valid JSON.
pub fn load_usage_cache(fs: &dyn FileSystem) -> Result<Option<UsageCacheFile>, String> {
    let Some(home) = fs.home_dir() else {
        return Ok(None);
    };

    let candidates = [
        join_path(home, &[".cache", "pace", "usage.json"]),
        join_path(home, &[".pace", "usage.json"]),
    ];

    for path in candidates {
        if fs.exists(&path) {
            let raw = fs.read_to_string(&path).map_err(|err| err.to_string())?;
            let parsed: UsageCacheFile = serde_json::from_str(&raw)
                .map_err(|err| format!("invalid pace usage cache JSON: {err}"))?;
            return Ok(Some(parsed));
        }
    }

    Ok(None)
}

/// Looks up a cached provider entry by slug or `snake_case` ID.
#[must_use]
pub fn find_cached_entry(cache: &UsageCacheFile, id: ProviderId) -> Option<&CachedProviderEntry> {
    let snake = id.cli_slug().replace('-', "_");
    cache
        .providers
        .get(id.cli_slug())
        .or_else(|| cache.providers.get(&snake))
}

/// Converts a [`CachedProviderEntry`] into a validated [`ProviderSnapshot`].
#[must_use]
pub fn snapshot_from_cache(
    id: ProviderId,
    entry: &CachedProviderEntry,
    detected_path: Option<String>,
    clock: &dyn Clock,
    attribution_override: Option<AttributionSummary>,
) -> ProviderSnapshot {
    let mut windows = Vec::with_capacity(entry.windows.len());
    let now = clock.now_unix_secs();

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
        let elapsed = resolve_elapsed(cw, duration, now);
        windows.push(make_quota_window(
            cw.kind,
            used,
            elapsed,
            duration,
            cw.cost_usd,
            cw.budget_usd,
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

fn resolve_elapsed(cw: &CachedWindow, duration: WindowDuration, now_secs: u64) -> Ratio {
    if let Some(e) = cw.elapsed_ratio
        && let Ok(ratio) = Ratio::clamped(e)
    {
        return ratio;
    }

    let reset_ts = cw.resets_at_unix.or_else(|| {
        cw.resets_at_iso.as_deref().and_then(|iso| {
            DateTime::parse_from_rfc3339(iso)
                .ok()
                .and_then(|dt| u64::try_from(dt.timestamp()).ok())
        })
    });

    if let Some(resets_at) = reset_ts {
        let total = duration.as_secs();
        if resets_at <= now_secs {
            return Ratio::ONE;
        }
        let remaining = resets_at - now_secs;
        let elapsed_secs = total.saturating_sub(remaining);
        return Ratio::from_parts(elapsed_secs, total).unwrap_or(Ratio::ZERO);
    }

    Ratio::from_parts(1, 2).unwrap_or(Ratio::ZERO)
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
