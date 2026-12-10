use crate::cache::{
    CacheLoad, find_cached_entry, is_telemetry_stale_or_future, join_path, make_degraded,
    make_unconfigured, parse_rfc3339_unix, resolve_used_and_elapsed, snapshot_from_cache,
    static_label,
};
use pace_core::{
    AttributionSummary, Clock, CommandError, CommandRunner, FileSystem, FsError, NonEmptyLabel,
    ProviderId, ProviderSnapshot, ProviderState, Ratio, SourceHealth, WindowDuration, WindowKind,
    pacing::make_quota_window,
};
use serde::Deserialize;

const AGY_TIMEOUT_MS: u64 = 3_000;

#[derive(Debug, Deserialize)]
struct AgyUsageResponse {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    command: Option<AgyCommand>,
}

#[derive(Debug, Deserialize)]
struct AgyCommand {
    #[serde(default)]
    data: Option<AgyUsageData>,
}

#[derive(Debug, Deserialize)]
struct AgyUsageData {
    #[serde(default)]
    groups: Vec<AgyGroup>,
}

#[derive(Debug, Deserialize)]
struct AgyGroup {
    #[serde(default)]
    name: String,
    #[serde(default)]
    buckets: Vec<AgyBucket>,
}

#[derive(Debug, Deserialize)]
struct AgyBucket {
    #[serde(default)]
    window: String,
    #[serde(default)]
    disabled: bool,
    #[serde(default)]
    remaining_fraction: Option<f64>,
    #[serde(default)]
    reset_time: Option<String>,
}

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
    five_hour_reset_time: Option<String>,
    #[serde(default)]
    seven_day_reset_time: Option<String>,
    #[serde(default)]
    top_project: Option<String>,
    #[serde(default)]
    top_model: Option<String>,
    #[serde(default)]
    observed_at_unix: Option<u64>,
}

fn pool_short_name(group_name: &str) -> &'static str {
    if group_name.to_ascii_lowercase().contains("gemini") {
        "Gemini"
    } else {
        "3P"
    }
}

fn parse_agy_usage_json(
    raw: &str,
    detected_path: Option<String>,
    now_secs: u64,
) -> Result<Option<ProviderSnapshot>, String> {
    let parsed: AgyUsageResponse = serde_json::from_str(raw)
        .map_err(|err| format!("Invalid `agy usage --json` output: {err}"))?;
    if parsed.status.as_deref() != Some("SUCCESS") {
        let status = parsed.status.as_deref().unwrap_or("unknown");
        return Err(format!("`agy usage --json` returned status `{status}`"));
    }
    let Some(groups) = parsed.command.and_then(|c| c.data).map(|d| d.groups) else {
        return Ok(None);
    };
    let mut windows = Vec::new();

    for group in groups {
        let pool = NonEmptyLabel::new(pool_short_name(&group.name)).ok();
        for bucket in group.buckets {
            if bucket.disabled {
                continue;
            }
            let Some(remaining) = bucket.remaining_fraction else {
                continue;
            };
            let raw_used = Ratio::clamped(1.0 - remaining).unwrap_or(Ratio::ZERO);
            let (kind, duration) = match bucket.window.as_str() {
                "5h" => (WindowKind::Rolling5h, WindowDuration::ROLLING_5H),
                "weekly" => (WindowKind::Weekly7d, WindowDuration::WEEKLY_7D),
                _ => continue,
            };
            let reset_ts = bucket.reset_time.as_deref().and_then(parse_rfc3339_unix);
            let (used, elapsed) =
                resolve_used_and_elapsed(raw_used, reset_ts, None, duration, now_secs);

            windows.push(make_quota_window(
                kind,
                pool.clone(),
                used,
                elapsed,
                duration,
                Some(now_secs),
                None,
                None,
            ));
        }
    }

    if windows.is_empty() {
        return Ok(None);
    }

    let sparkline: Vec<u8> = windows.iter().map(|w| w.used.percent_rounded()).collect();

    Ok(Some(ProviderSnapshot {
        id: ProviderId::GoogleUltra,
        display_name: static_label(ProviderId::GoogleUltra.display_name()),
        short_code: static_label(ProviderId::GoogleUltra.short_code()),
        source_health: SourceHealth::LiveLocal,
        detected_path,
        state: ProviderState::Active {
            plan_label: static_label("Google AI Ultra"),
            windows,
            sparkline,
            top_attribution: None,
        },
    }))
}

fn build_gemini_cache_snapshot(
    detected_path: Option<String>,
    parsed: GeminiUsageCache,
    observed_at: Option<u64>,
    now_secs: u64,
) -> ProviderSnapshot {
    if observed_at.is_some_and(|ts| is_telemetry_stale_or_future(ts, now_secs)) {
        return make_degraded(
            ProviderId::GoogleUltra,
            detected_path,
            "Cached telemetry in ~/.gemini/usage_cache.json is stale (>7d) or ahead of clock",
        );
    }

    if parsed.five_hour_used_pct.is_none() && parsed.seven_day_used_pct.is_none() {
        return make_degraded(
            ProviderId::GoogleUltra,
            detected_path,
            "~/.gemini/usage_cache.json missing quota percentage fields",
        );
    }

    let mut windows = Vec::new();
    let mut push_cache_win = |kind: WindowKind,
                              dur: WindowDuration,
                              pct_opt: Option<f64>,
                              elapsed_opt: Option<f64>,
                              reset_iso: Option<&str>| {
        if let Some(pct) = pct_opt {
            let raw_used = Ratio::clamped(pct / 100.0).unwrap_or(Ratio::ZERO);
            let explicit_elapsed = elapsed_opt.and_then(|r| Ratio::clamped(r).ok());
            let reset_ts = reset_iso.and_then(parse_rfc3339_unix);
            let (used, elapsed) =
                resolve_used_and_elapsed(raw_used, reset_ts, explicit_elapsed, dur, now_secs);
            windows.push(make_quota_window(
                kind,
                Some(static_label("Gemini")),
                used,
                elapsed,
                dur,
                observed_at,
                None,
                None,
            ));
        }
    };

    push_cache_win(
        WindowKind::Rolling5h,
        WindowDuration::ROLLING_5H,
        parsed.five_hour_used_pct,
        parsed.five_hour_elapsed_ratio,
        parsed.five_hour_reset_time.as_deref(),
    );
    push_cache_win(
        WindowKind::Weekly7d,
        WindowDuration::WEEKLY_7D,
        parsed.seven_day_used_pct,
        parsed.seven_day_elapsed_ratio,
        parsed.seven_day_reset_time.as_deref(),
    );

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

    let sparkline: Vec<u8> = windows.iter().map(|w| w.used.percent_rounded()).collect();

    ProviderSnapshot {
        id: ProviderId::GoogleUltra,
        display_name: static_label(ProviderId::GoogleUltra.display_name()),
        short_code: static_label(ProviderId::GoogleUltra.short_code()),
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

/// Probes Google AI Ultra via `agy usage --json`, falling back to usage cache.
#[must_use]
pub fn probe_with_cache(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    cache: &CacheLoad,
) -> ProviderSnapshot {
    let Some(home) = fs.home_dir() else {
        return make_unconfigured(
            ProviderId::GoogleUltra,
            SourceHealth::Missing,
            None,
            "No HOME directory available",
        );
    };

    let gemini_dir = join_path(home, &[".gemini"]);
    let exists = fs.is_dir(&gemini_dir);
    let detected_path = exists.then(|| gemini_dir.clone());
    let now_secs = clock.now_unix_secs();
    let mut cli_err: Option<String> = None;

    match cmd.run("agy", &["usage", "--json"], AGY_TIMEOUT_MS) {
        Ok(out) if out.exit_code == 0 => {
            match parse_agy_usage_json(&out.stdout, detected_path.clone(), now_secs) {
                Ok(Some(snapshot)) => return snapshot,
                Ok(None) => {
                    cli_err = Some("`agy usage --json` returned zero enabled quota buckets".into());
                }
                Err(reason) => {
                    tracing::warn!(provider = "google-ultra", %reason, "live agy usage failed");
                    cli_err = Some(reason);
                }
            }
        }
        Ok(out) => {
            let detail = out.stderr.trim();
            let reason = if detail.is_empty() {
                format!("`agy usage --json` exited with status {}", out.exit_code)
            } else {
                format!(
                    "`agy usage --json` failed (exit {}): {detail}",
                    out.exit_code
                )
            };
            tracing::warn!(provider = "google-ultra", %reason, "live agy usage exited non-zero");
            cli_err = Some(reason);
        }
        Err(CommandError::NotFound(_)) => {}
        Err(err) => {
            tracing::warn!(provider = "google-ultra", error = %err, "live agy invocation failed");
            cli_err = Some(err.to_string());
        }
    }

    if exists {
        let local_cache_path = join_path(&gemini_dir, &["usage_cache.json"]);
        match fs.read_to_string(&local_cache_path) {
            Ok(raw) => {
                return match serde_json::from_str::<GeminiUsageCache>(&raw) {
                    Ok(parsed) => {
                        let observed_at = parsed
                            .observed_at_unix
                            .or_else(|| fs.mtime_unix_secs(&local_cache_path).ok());
                        build_gemini_cache_snapshot(detected_path, parsed, observed_at, now_secs)
                    }
                    Err(err) => make_degraded(
                        ProviderId::GoogleUltra,
                        detected_path,
                        &format!("Invalid ~/.gemini/usage_cache.json: {err}"),
                    ),
                };
            }
            Err(FsError::NotFound(_)) => {}
            Err(err) => {
                return make_degraded(ProviderId::GoogleUltra, detected_path, &err.to_string());
            }
        }
    }

    if let CacheLoad::Loaded(file) = cache
        && let Some(entry) = find_cached_entry(file, ProviderId::GoogleUltra)
    {
        return snapshot_from_cache(ProviderId::GoogleUltra, entry, detected_path, clock, None);
    }

    if let CacheLoad::Corrupt(err) = cache {
        return make_degraded(ProviderId::GoogleUltra, detected_path, err);
    }

    if let Some(reason) = cli_err {
        return make_degraded(ProviderId::GoogleUltra, detected_path, &reason);
    }

    if exists {
        return make_unconfigured(
            ProviderId::GoogleUltra,
            SourceHealth::DetectedNoApi,
            detected_path,
            "Antigravity/Gemini detected (~/.gemini); ensure `agy usage --json` is signed in",
        );
    }

    make_unconfigured(
        ProviderId::GoogleUltra,
        SourceHealth::Missing,
        None,
        "Install Antigravity / Gemini CLI (`agy`) or add google_ultra to usage.json",
    )
}
