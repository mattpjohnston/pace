use crate::cache::{
    find_cached_entry, join_path, load_usage_cache, make_degraded, make_unconfigured,
    snapshot_from_cache, static_label,
};
use pace_core::{
    AttributionSummary, Clock, FileSystem, NonEmptyLabel, ProviderAdapter, ProviderId,
    ProviderSnapshot, ProviderState, Ratio, SourceHealth, WindowDuration, WindowKind,
    pacing::make_quota_window,
};
use serde::Deserialize;

/// Adapter for Google AI Ultra / Antigravity / Gemini CLI.
#[derive(Debug, Default, Clone, Copy)]
pub struct GoogleUltraAdapter;

#[derive(Debug, Deserialize)]
struct GeminiUsageCache {
    #[serde(default)]
    plan_label: Option<String>,
    #[serde(default)]
    five_hour_used_pct: Option<f64>,
    #[serde(default)]
    seven_day_used_pct: Option<f64>,
    #[serde(default)]
    five_hour_elapsed_ratio: Option<f64>,
    #[serde(default)]
    seven_day_elapsed_ratio: Option<f64>,
    #[serde(default)]
    top_project: Option<String>,
    #[serde(default)]
    top_model: Option<String>,
}

fn build_gemini_snapshot(
    id: ProviderId,
    detected_path: Option<String>,
    parsed: GeminiUsageCache,
) -> ProviderSnapshot {
    let rolling_used =
        Ratio::clamped(parsed.five_hour_used_pct.unwrap_or(0.0) / 100.0).unwrap_or(Ratio::ZERO);
    let rolling_elapsed =
        Ratio::clamped(parsed.five_hour_elapsed_ratio.unwrap_or(0.5)).unwrap_or(Ratio::ZERO);
    let weekly_used =
        Ratio::clamped(parsed.seven_day_used_pct.unwrap_or(0.0) / 100.0).unwrap_or(Ratio::ZERO);
    let weekly_elapsed =
        Ratio::clamped(parsed.seven_day_elapsed_ratio.unwrap_or(0.5)).unwrap_or(Ratio::ZERO);

    let top_attribution = match (
        parsed.top_project.and_then(|s| NonEmptyLabel::new(s).ok()),
        parsed.top_model.and_then(|s| NonEmptyLabel::new(s).ok()),
    ) {
        (Some(top_project), Some(top_model)) => Some(AttributionSummary {
            top_project,
            top_model,
            cache_hit_ratio: None,
        }),
        _ => None,
    };

    let plan_label = parsed
        .plan_label
        .and_then(|s| NonEmptyLabel::new(s).ok())
        .unwrap_or_else(|| static_label("Google AI Ultra"));

    ProviderSnapshot {
        id,
        display_name: static_label(id.display_name()),
        short_code: static_label(id.short_code()),
        source_health: SourceHealth::LiveLocal,
        detected_path,
        state: ProviderState::Active {
            plan_label,
            windows: vec![
                make_quota_window(
                    WindowKind::Rolling5h,
                    rolling_used,
                    rolling_elapsed,
                    WindowDuration::ROLLING_5H,
                    None,
                    None,
                ),
                make_quota_window(
                    WindowKind::Weekly7d,
                    weekly_used,
                    weekly_elapsed,
                    WindowDuration::WEEKLY_7D,
                    None,
                    None,
                ),
            ],
            sparkline: vec![
                rolling_used.percent_rounded().saturating_div(2),
                rolling_used.percent_rounded(),
            ],
            top_attribution,
        },
    }
}

impl ProviderAdapter for GoogleUltraAdapter {
    fn id(&self) -> ProviderId {
        ProviderId::GoogleUltra
    }

    fn probe(&self, fs: &dyn FileSystem, clock: &dyn Clock) -> ProviderSnapshot {
        let Some(home) = fs.home_dir() else {
            return make_unconfigured(
                self.id(),
                SourceHealth::Missing,
                None,
                "No HOME directory available",
            );
        };

        let gemini_dir = join_path(home, &[".gemini"]);
        let exists = fs.exists(&gemini_dir);
        let detected_path = exists.then(|| gemini_dir.clone());

        match load_usage_cache(fs) {
            Ok(Some(cache)) => {
                if let Some(entry) = find_cached_entry(&cache, self.id()) {
                    return snapshot_from_cache(self.id(), entry, detected_path, clock, None);
                }
            }
            Ok(None) => {}
            Err(err) => return make_degraded(self.id(), detected_path, &err),
        }

        if exists {
            let local_cache_path = join_path(&gemini_dir, &["usage_cache.json"]);
            if fs.exists(&local_cache_path) {
                return match fs.read_to_string(&local_cache_path) {
                    Ok(raw) => match serde_json::from_str::<GeminiUsageCache>(&raw) {
                        Ok(parsed) => build_gemini_snapshot(self.id(), detected_path, parsed),
                        Err(err) => make_degraded(
                            self.id(),
                            detected_path,
                            &format!("Invalid ~/.gemini/usage_cache.json: {err}"),
                        ),
                    },
                    Err(err) => make_degraded(self.id(), detected_path, &err.to_string()),
                };
            }

            return make_unconfigured(
                self.id(),
                SourceHealth::DetectedNoApi,
                detected_path,
                "Antigravity/Gemini detected (~/.gemini); sync via agy /usage or ~/.cache/pace/usage.json",
            );
        }

        make_unconfigured(
            self.id(),
            SourceHealth::Missing,
            None,
            "Install Antigravity / Gemini CLI (~/.gemini) or add google-ultra to usage cache",
        )
    }
}
