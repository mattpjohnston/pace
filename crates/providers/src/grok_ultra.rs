use crate::cache::{
    CacheLoad, elapsed_from_reset, find_cached_entry, join_path, make_degraded, make_unconfigured,
    parse_rfc3339_unix, snapshot_from_cache, static_label,
};
use pace_core::{
    Clock, CommandRunner, FileSystem, NonEmptyLabel, ProviderId, ProviderSnapshot, ProviderState,
    Ratio, SourceHealth, WindowDuration, WindowKind, pacing::make_quota_window,
};
use serde::Deserialize;

const GROK_TIMEOUT_MS: u64 = 2_000;

/// Adapter for xAI Grok Ultra / Grok Build (shared 7-day weekly pool).
#[derive(Debug, Default, Clone, Copy)]
pub struct GrokUltraAdapter;

#[derive(Debug, Deserialize)]
struct GrokUsageJson {
    #[serde(default)]
    plan: Option<String>,
    #[serde(default)]
    used_percent: Option<f64>,
    #[serde(default)]
    used_fraction: Option<f64>,
    #[serde(default)]
    remaining_fraction: Option<f64>,
    #[serde(default)]
    resets_at: Option<String>,
    #[serde(default)]
    resets_at_unix: Option<u64>,
}

fn parse_grok_usage(
    raw: &str,
    detected_path: Option<String>,
    now_secs: u64,
) -> Option<ProviderSnapshot> {
    let parsed: GrokUsageJson = serde_json::from_str(raw).ok()?;
    let used_ratio_val = parsed
        .used_fraction
        .or_else(|| parsed.used_percent.map(|p| p / 100.0))
        .or_else(|| parsed.remaining_fraction.map(|r| 1.0 - r))?;
    let used = Ratio::clamped(used_ratio_val).ok()?;

    let resets_ts = parsed
        .resets_at_unix
        .or_else(|| parsed.resets_at.as_deref().and_then(parse_rfc3339_unix));
    let elapsed =
        resets_ts.and_then(|ts| elapsed_from_reset(ts, WindowDuration::WEEKLY_7D, now_secs));
    let plan_label = parsed
        .plan
        .and_then(|s| NonEmptyLabel::new(s).ok())
        .unwrap_or_else(|| static_label("Grok Ultra"));

    Some(ProviderSnapshot {
        id: ProviderId::GrokUltra,
        display_name: static_label(ProviderId::GrokUltra.display_name()),
        short_code: static_label(ProviderId::GrokUltra.short_code()),
        source_health: SourceHealth::LiveLocal,
        detected_path,
        state: ProviderState::Active {
            plan_label,
            windows: vec![make_quota_window(
                WindowKind::Weekly7d,
                None,
                used,
                elapsed,
                WindowDuration::WEEKLY_7D,
                Some(now_secs),
                None,
                None,
            )],
            sparkline: vec![used.percent_rounded()],
            top_attribution: None,
        },
    })
}

/// Probes Grok Ultra via `grok usage --json`, falling back to `usage.json`.
#[must_use]
pub fn probe_with_cache(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    cache: &CacheLoad,
) -> ProviderSnapshot {
    let Some(home) = fs.home_dir() else {
        return make_unconfigured(
            ProviderId::GrokUltra,
            SourceHealth::Missing,
            None,
            "No HOME directory available",
        );
    };

    let grok_dir = join_path(home, &[".grok"]);
    let exists = fs.is_dir(&grok_dir);
    let detected_path = exists.then_some(grok_dir);
    let now_secs = clock.now_unix_secs();

    let mut cli_hint: Option<String> = None;
    match cmd.run("grok", &["usage", "--json"], GROK_TIMEOUT_MS) {
        Ok(out) if out.exit_code == 0 => {
            if let Some(snapshot) = parse_grok_usage(&out.stdout, detected_path.clone(), now_secs) {
                return snapshot;
            }
        }
        Ok(out) => {
            let msg = out.stderr.trim();
            if msg.contains("Not signed in") || out.stdout.contains("Not signed in") {
                cli_hint = Some(
                    "Grok CLI detected; run `grok login` or add grok_ultra to usage.json"
                        .to_owned(),
                );
            }
        }
        Err(_) => {}
    }

    if let CacheLoad::Loaded(file) = cache
        && let Some(entry) = find_cached_entry(file, ProviderId::GrokUltra)
    {
        return snapshot_from_cache(ProviderId::GrokUltra, entry, detected_path, clock, None);
    }

    if let CacheLoad::Corrupt(err) = cache {
        return make_degraded(ProviderId::GrokUltra, detected_path, err);
    }

    if let Some(hint) = cli_hint {
        return make_unconfigured(
            ProviderId::GrokUltra,
            SourceHealth::DetectedNoApi,
            detected_path,
            &hint,
        );
    }

    if detected_path.is_some() {
        return make_unconfigured(
            ProviderId::GrokUltra,
            SourceHealth::DetectedNoApi,
            detected_path,
            "Grok CLI detected (~/.grok); run `grok login` or add grok_ultra to usage.json",
        );
    }

    make_unconfigured(
        ProviderId::GrokUltra,
        SourceHealth::Missing,
        None,
        "Install Grok CLI (~/.grok) or add grok_ultra to usage.json",
    )
}
