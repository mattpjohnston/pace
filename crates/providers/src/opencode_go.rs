use crate::cache::{
    find_cached_entry, join_path, load_usage_cache, make_degraded, make_unconfigured,
    snapshot_from_cache, static_label,
};
use pace_core::{
    Clock, FileSystem, NonEmptyLabel, ProviderAdapter, ProviderId, ProviderSnapshot, ProviderState,
    Ratio, SourceHealth, WindowDuration, WindowKind, pacing::make_quota_window,
};
use serde::Deserialize;

/// Adapter for `OpenCode` Go (`opencode.allowance` 5h 20% / 7d 50% / monthly shared dollar pool).
#[derive(Debug, Default, Clone, Copy)]
pub struct OpenCodeGoAdapter;

#[derive(Debug, Deserialize)]
struct OpenCodeAllowanceFile {
    #[serde(default)]
    plan: Option<String>,
    #[serde(default)]
    monthly_budget_usd: Option<f64>,
    #[serde(default)]
    monthly_used_usd: Option<f64>,
    #[serde(default)]
    five_hour_used_ratio: Option<f64>,
    #[serde(default)]
    weekly_used_ratio: Option<f64>,
    #[serde(default)]
    five_hour_elapsed_ratio: Option<f64>,
    #[serde(default)]
    weekly_elapsed_ratio: Option<f64>,
}

fn build_allowance_snapshot(
    id: ProviderId,
    detected_path: Option<String>,
    parsed: OpenCodeAllowanceFile,
) -> ProviderSnapshot {
    let rolling_used =
        Ratio::clamped(parsed.five_hour_used_ratio.unwrap_or(0.0)).unwrap_or(Ratio::ZERO);
    let rolling_elapsed =
        Ratio::clamped(parsed.five_hour_elapsed_ratio.unwrap_or(0.5)).unwrap_or(Ratio::ZERO);
    let weekly_used =
        Ratio::clamped(parsed.weekly_used_ratio.unwrap_or(0.0)).unwrap_or(Ratio::ZERO);
    let weekly_elapsed =
        Ratio::clamped(parsed.weekly_elapsed_ratio.unwrap_or(0.5)).unwrap_or(Ratio::ZERO);

    let budget = parsed.monthly_budget_usd.unwrap_or(10.0).max(0.01);
    let spent = parsed.monthly_used_usd.unwrap_or(0.0).max(0.0);
    let monthly_used = Ratio::clamped(spent / budget).unwrap_or(Ratio::ZERO);
    let monthly_elapsed = Ratio::from_parts(1, 2).unwrap_or(Ratio::ZERO);

    let plan_label = parsed
        .plan
        .and_then(|s| NonEmptyLabel::new(s).ok())
        .unwrap_or_else(|| static_label("OpenCode Go"));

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
                make_quota_window(
                    WindowKind::Monthly,
                    monthly_used,
                    monthly_elapsed,
                    WindowDuration::MONTHLY_30D,
                    Some(spent),
                    Some(budget),
                ),
            ],
            sparkline: vec![
                rolling_used.percent_rounded().saturating_div(2),
                rolling_used.percent_rounded(),
            ],
            top_attribution: None,
        },
    }
}

impl ProviderAdapter for OpenCodeGoAdapter {
    fn id(&self) -> ProviderId {
        ProviderId::OpenCodeGo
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

        let cfg_dir = join_path(home, &[".config", "opencode"]);
        let data_dir = join_path(home, &[".local", "share", "opencode"]);
        let detected_path = if fs.exists(&cfg_dir) {
            Some(cfg_dir)
        } else if fs.exists(&data_dir) {
            Some(data_dir)
        } else {
            None
        };

        match load_usage_cache(fs) {
            Ok(Some(cache)) => {
                if let Some(entry) = find_cached_entry(&cache, self.id()) {
                    return snapshot_from_cache(self.id(), entry, detected_path, clock, None);
                }
            }
            Ok(None) => {}
            Err(err) => return make_degraded(self.id(), detected_path, &err),
        }

        let allowance_path = join_path(home, &[".cache", "opencode", "allowance.json"]);
        if fs.exists(&allowance_path) {
            return match fs.read_to_string(&allowance_path) {
                Ok(raw) => match serde_json::from_str::<OpenCodeAllowanceFile>(&raw) {
                    Ok(parsed) => build_allowance_snapshot(self.id(), detected_path, parsed),
                    Err(err) => make_degraded(
                        self.id(),
                        detected_path,
                        &format!("Invalid ~/.cache/opencode/allowance.json: {err}"),
                    ),
                },
                Err(err) => make_degraded(self.id(), detected_path, &err.to_string()),
            };
        }

        if detected_path.is_some() {
            return make_unconfigured(
                self.id(),
                SourceHealth::DetectedNoApi,
                detected_path,
                "OpenCode detected; OpenCode Go exposes no public /usage route yet — sync via opencode.allowance or pace cache",
            );
        }

        make_unconfigured(
            self.id(),
            SourceHealth::Missing,
            None,
            "Install OpenCode (~/.config/opencode) or add opencode-go to ~/.cache/pace/usage.json",
        )
    }
}
