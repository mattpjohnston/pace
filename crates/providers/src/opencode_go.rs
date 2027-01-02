use crate::cache::{
    CacheLoad, join_path, make_degraded, make_stale_attempt, make_unconfigured,
    resolve_cache_fallback, resolve_window_with_anchor, static_label,
};
use pace_core::{
    AttributionSummary, Clock, CommandRunner, FileSystem, FsError, NonEmptyLabel, ProviderId,
    ProviderSnapshot, ProviderState, QuotaWindow, Ratio, SourceHealth, UsdAmount, WindowDuration,
    WindowKind, pacing::make_quota_window,
};
use serde::Deserialize;
use std::collections::BTreeMap;

const OPENCODE_TIMEOUT_MS: u64 = 10_000;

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
    #[serde(default)]
    monthly_elapsed_ratio: Option<f64>,
    #[serde(default)]
    observed_at_unix: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct OpenCodeStatsResponse {
    #[serde(default)]
    sessions: u64,
    #[serde(default)]
    tokens: Option<OpenCodeStatsTokens>,
    #[serde(default)]
    models: BTreeMap<String, OpenCodeModelEntry>,
}

#[derive(Debug, Deserialize)]
struct OpenCodeStatsTokens {
    #[serde(default)]
    input: u64,
    #[serde(default)]
    cache: Option<OpenCodeCacheTokens>,
}

#[derive(Debug, Deserialize)]
struct OpenCodeCacheTokens {
    #[serde(default)]
    read: u64,
    #[serde(default)]
    write: u64,
}

#[derive(Debug, Deserialize)]
struct OpenCodeModelEntry {
    #[serde(default)]
    model: Option<OpenCodeModelMeta>,
    #[serde(default)]
    tokens: Option<OpenCodeModelTokens>,
}

#[derive(Debug, Deserialize)]
struct OpenCodeModelMeta {
    #[serde(default)]
    id: String,
    #[serde(default, rename = "providerID")]
    provider_id: String,
}

#[derive(Debug, Deserialize)]
struct OpenCodeModelTokens {
    #[serde(default)]
    input: u64,
    #[serde(default)]
    output: u64,
    #[serde(default)]
    reasoning: u64,
    #[serde(default)]
    cache: Option<OpenCodeCacheTokens>,
}

fn parse_stats_attribution(raw: &str) -> Option<(AttributionSummary, u64)> {
    let parsed: OpenCodeStatsResponse = serde_json::from_str(raw).ok()?;
    let mut best_model: Option<(u64, String, String)> = None;

    for entry in parsed.models.values() {
        let Some(meta) = &entry.model else {
            continue;
        };
        let total_toks = entry.tokens.as_ref().map_or(0, |t| {
            t.input
                .saturating_add(t.output)
                .saturating_add(t.reasoning)
                .saturating_add(t.cache.as_ref().map_or(0, |c| c.read / 10))
        });
        let replace = best_model
            .as_ref()
            .is_none_or(|(best, _, _)| total_toks > *best);
        if replace && !meta.id.trim().is_empty() {
            best_model = Some((total_toks, meta.id.clone(), meta.provider_id.clone()));
        }
    }

    let (_, model_id, provider_id) = best_model?;
    let top_model = NonEmptyLabel::new(model_id).ok()?;
    let top_project = NonEmptyLabel::new(if provider_id.trim().is_empty() {
        "opencode"
    } else {
        &provider_id
    })
    .ok()?;

    let cache_hit_ratio = parsed.tokens.as_ref().and_then(|t| {
        let cache_read = t.cache.as_ref().map_or(0, |c| c.read);
        let cache_write = t.cache.as_ref().map_or(0, |c| c.write);
        let denom = t
            .input
            .saturating_add(cache_read)
            .saturating_add(cache_write);
        (denom > 0)
            .then(|| Ratio::from_parts(cache_read, denom).ok())
            .flatten()
    });

    Some((
        AttributionSummary {
            top_project,
            top_model,
            cache_hit_ratio,
        },
        parsed.sessions,
    ))
}

fn push_ratio_window(
    windows: &mut Vec<QuotaWindow>,
    kind: WindowKind,
    duration: WindowDuration,
    used_ratio: Option<f64>,
    elapsed_ratio: Option<f64>,
    observed_at: Option<u64>,
    now_secs: u64,
) -> usize {
    let Some(raw) = used_ratio else {
        return 0;
    };
    let used = Ratio::clamped(raw).unwrap_or(Ratio::ZERO);
    let explicit_elapsed = elapsed_ratio.and_then(|r| Ratio::clamped(r).ok());
    let resolved = resolve_window_with_anchor(
        used,
        None,
        explicit_elapsed,
        duration,
        observed_at,
        now_secs,
    );
    if resolved.unobserved_since_reset {
        return 1;
    }
    windows.push(
        make_quota_window(
            kind,
            None,
            resolved.used,
            resolved.elapsed,
            duration,
            observed_at,
            None,
            None,
        )
        .with_resets_at(resolved.anchored_reset),
    );
    0
}

fn collect_allowance_windows(
    parsed: &OpenCodeAllowanceFile,
    observed_at: Option<u64>,
    now_secs: u64,
) -> Result<(Vec<QuotaWindow>, usize), &'static str> {
    let mut windows = Vec::new();
    let mut dropped_expired = push_ratio_window(
        &mut windows,
        WindowKind::Rolling5h,
        WindowDuration::ROLLING_5H,
        parsed.five_hour_used_ratio,
        parsed.five_hour_elapsed_ratio,
        observed_at,
        now_secs,
    );
    dropped_expired += push_ratio_window(
        &mut windows,
        WindowKind::Weekly7d,
        WindowDuration::WEEKLY_7D,
        parsed.weekly_used_ratio,
        parsed.weekly_elapsed_ratio,
        observed_at,
        now_secs,
    );

    if let Some(spent_raw) = parsed.monthly_used_usd {
        let spent =
            UsdAmount::new(spent_raw).map_err(|_| "Invalid monthly_used_usd in allowance.json")?;
        let budget_raw = parsed.monthly_budget_usd.unwrap_or(10.0);
        let budget = UsdAmount::new(budget_raw)
            .map_err(|_| "Invalid monthly_budget_usd in allowance.json")?;
        let denom = budget.get().max(0.01);
        let used = Ratio::clamped(spent.get() / denom).unwrap_or(Ratio::ZERO);
        let explicit_elapsed = parsed
            .monthly_elapsed_ratio
            .and_then(|r| Ratio::clamped(r).ok());
        let resolved = resolve_window_with_anchor(
            used,
            None,
            explicit_elapsed,
            WindowDuration::MONTHLY_30D,
            observed_at,
            now_secs,
        );
        if resolved.unobserved_since_reset {
            dropped_expired += 1;
        } else {
            let effective_cost = if resolved.expired { None } else { Some(spent) };
            windows.push(
                make_quota_window(
                    WindowKind::Monthly,
                    None,
                    resolved.used,
                    resolved.elapsed,
                    WindowDuration::MONTHLY_30D,
                    observed_at,
                    effective_cost,
                    Some(budget),
                )
                .with_resets_at(resolved.anchored_reset),
            );
        }
    }

    Ok((windows, dropped_expired))
}

fn build_allowance_snapshot(
    detected_path: Option<String>,
    parsed: OpenCodeAllowanceFile,
    attribution: Option<AttributionSummary>,
    observed_at: Option<u64>,
    now_secs: u64,
) -> ProviderSnapshot {
    if observed_at.is_some_and(|ts| crate::cache::is_telemetry_stale_or_future(ts, now_secs)) {
        let msg = "Cached telemetry in opencode/allowance.json is stale (>7d) or ahead of clock";
        return make_degraded(ProviderId::OpenCodeGo, detected_path, msg)
            .with_last_attempt(Some(make_stale_attempt(now_secs, msg)));
    }

    if parsed.five_hour_used_ratio.is_none()
        && parsed.weekly_used_ratio.is_none()
        && parsed.monthly_used_usd.is_none()
    {
        return make_degraded(
            ProviderId::OpenCodeGo,
            detected_path,
            "allowance.json has no usage fields",
        );
    }

    let (windows, dropped_expired) = match collect_allowance_windows(&parsed, observed_at, now_secs)
    {
        Ok(res) => res,
        Err(reason) => return make_degraded(ProviderId::OpenCodeGo, detected_path, reason),
    };
    if windows.is_empty() && dropped_expired > 0 {
        let msg = "Allowance windows reset since last observation — refresh telemetry";
        return make_degraded(ProviderId::OpenCodeGo, detected_path, msg)
            .with_last_attempt(Some(make_stale_attempt(now_secs, msg)));
    }

    let plan_label = parsed
        .plan
        .and_then(|s| NonEmptyLabel::new(s).ok())
        .unwrap_or_else(|| static_label(ProviderId::OpenCodeGo.display_name()));
    let last_attempt = (dropped_expired > 0).then(|| {
        make_stale_attempt(
            now_secs,
            "Shorter window reset since last allowance observation",
        )
    });

    ProviderSnapshot {
        id: ProviderId::OpenCodeGo,
        display_name: static_label(ProviderId::OpenCodeGo.display_name()),
        short_code: static_label(ProviderId::OpenCodeGo.short_code()),
        account_label: None,
        account_active: None,
        source_health: SourceHealth::SnapshotCache,
        detected_path,
        state: ProviderState::Active {
            plan_label,
            windows,
            sparkline: Vec::new(),
            allowance_history: Vec::new(),
            top_attribution: attribution,
        },
        last_attempt,
        reset_tokens: None,
        quota_model: None,
        credit_balances: Vec::new(),
    }
}

fn build_unconfigured_opencode(
    detected_path: Option<String>,
    stats_info: Option<(AttributionSummary, u64)>,
) -> ProviderSnapshot {
    if detected_path.is_some() {
        let hint = stats_info.map_or_else(
            || {
                "OpenCode detected; set a local spend budget with `pace budget set` or add allowance.json / usage.json"
                    .to_owned()
            },
            |(attr, sessions)| {
                let cache_note = attr
                    .cache_hit_ratio
                    .map_or_else(String::new, |r| format!(" ({}% cache)", r.percent_rounded()));
                format!(
                    "OpenCode stats active ({sessions} sessions/7d, top {}{cache_note}); set a local spend budget with `pace budget set` or add allowance.json / usage.json",
                    attr.top_model
                )
            },
        );
        return make_unconfigured(
            ProviderId::OpenCodeGo,
            SourceHealth::DetectedNoApi,
            detected_path,
            &hint,
        );
    }

    make_unconfigured(
        ProviderId::OpenCodeGo,
        SourceHealth::Missing,
        None,
        "Install OpenCode (`opencode`) or add open_code_go to usage.json",
    )
}

/// Probes `OpenCode` Go via `opencode stats` + allowance/cache files.
#[must_use]
pub fn probe_with_cache(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    cache: &CacheLoad,
) -> ProviderSnapshot {
    let Some(home) = fs.home_dir() else {
        return make_unconfigured(
            ProviderId::OpenCodeGo,
            SourceHealth::Missing,
            None,
            "No HOME directory available",
        );
    };

    let cfg_dir = fs.config_dir().map_or_else(
        || join_path(home, &[".config", "opencode"]),
        |c| join_path(&c, &["opencode"]),
    );
    let data_dir = fs.data_dir().map_or_else(
        || join_path(home, &[".local", "share", "opencode"]),
        |d| join_path(&d, &["opencode"]),
    );

    let detected_path = if fs.is_dir(&cfg_dir) {
        Some(cfg_dir)
    } else if fs.is_dir(&data_dir) {
        Some(data_dir)
    } else {
        None
    };

    let stats_info = cmd
        .run(
            "opencode",
            &["stats", "--days", "7", "--json", "--models", "--cost"],
            OPENCODE_TIMEOUT_MS,
        )
        .ok()
        .filter(|out| out.exit_code == 0)
        .and_then(|out| parse_stats_attribution(&out.stdout));
    let now_secs = clock.now_unix_secs();

    let attribution = stats_info.as_ref().map(|(attr, _)| attr.clone());

    let allowance_path = fs.cache_dir().map_or_else(
        || join_path(home, &[".cache", "opencode", "allowance.json"]),
        |c| join_path(&c, &["opencode", "allowance.json"]),
    );
    match fs.read_to_string(&allowance_path) {
        Ok(raw) => {
            return match serde_json::from_str::<OpenCodeAllowanceFile>(&raw) {
                Ok(parsed) => {
                    let observed_at = parsed
                        .observed_at_unix
                        .or_else(|| fs.mtime_unix_secs(&allowance_path).ok());
                    build_allowance_snapshot(
                        detected_path,
                        parsed,
                        attribution,
                        observed_at,
                        now_secs,
                    )
                }
                Err(err) => make_degraded(
                    ProviderId::OpenCodeGo,
                    detected_path,
                    &format!("Invalid opencode/allowance.json: {err}"),
                ),
            };
        }
        Err(FsError::NotFound(_)) => {}
        Err(err) => return make_degraded(ProviderId::OpenCodeGo, detected_path, &err.to_string()),
    }

    if let Some(cached) = resolve_cache_fallback(
        ProviderId::OpenCodeGo,
        cache,
        detected_path.as_deref(),
        clock,
    ) {
        return cached;
    }

    build_unconfigured_opencode(detected_path, stats_info)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_monthly_allowance_clears_stale_spend() {
        let now = 1_765_000_000;
        let parsed = OpenCodeAllowanceFile {
            plan: Some("OpenCode Go".to_owned()),
            monthly_budget_usd: Some(10.0),
            monthly_used_usd: Some(9.0),
            five_hour_used_ratio: None,
            weekly_used_ratio: None,
            five_hour_elapsed_ratio: None,
            weekly_elapsed_ratio: None,
            monthly_elapsed_ratio: Some(0.99),
            observed_at_unix: Some(now - 86_400),
        };
        let snap = build_allowance_snapshot(None, parsed, None, Some(now - 86_400), now);
        assert!(matches!(snap.state, ProviderState::Degraded { .. }));
        assert_eq!(
            snap.last_attempt.as_ref().map(|a| a.kind),
            Some(pace_core::RefreshAttemptKind::Stale)
        );
    }

    #[test]
    fn partial_expired_allowance_drops_expired_window_and_marks_stale()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000;
        let parsed = OpenCodeAllowanceFile {
            plan: Some("OpenCode Go".to_owned()),
            monthly_budget_usd: Some(10.0),
            monthly_used_usd: Some(4.0),
            five_hour_used_ratio: Some(0.80),
            weekly_used_ratio: None,
            five_hour_elapsed_ratio: Some(0.90),
            weekly_elapsed_ratio: None,
            monthly_elapsed_ratio: Some(0.50),
            observed_at_unix: Some(now - 3_600),
        };
        let snap = build_allowance_snapshot(None, parsed, None, Some(now - 3_600), now);
        let ProviderState::Active { windows, .. } = snap.state else {
            return Err("expected Active snapshot with surviving monthly window".into());
        };
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].kind, WindowKind::Monthly);
        assert_eq!(
            snap.last_attempt.as_ref().map(|a| a.kind),
            Some(pace_core::RefreshAttemptKind::Stale)
        );
        Ok(())
    }

    #[test]
    fn allowance_json_falls_back_to_neutral_opencode_when_plan_omitted()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_650_000_u64;
        let make = |plan: Option<&str>| OpenCodeAllowanceFile {
            plan: plan.map(str::to_owned),
            monthly_budget_usd: Some(20.0),
            monthly_used_usd: Some(5.0),
            five_hour_used_ratio: None,
            weekly_used_ratio: None,
            five_hour_elapsed_ratio: None,
            weekly_elapsed_ratio: None,
            monthly_elapsed_ratio: Some(0.5),
            observed_at_unix: Some(now),
        };
        let neutral = build_allowance_snapshot(None, make(None), None, Some(now), now);
        let ProviderState::Active { plan_label, .. } = neutral.state else {
            return Err("expected Active neutral opencode snapshot".into());
        };
        assert_eq!(plan_label.as_str(), "OpenCode");

        let explicit =
            build_allowance_snapshot(None, make(Some("OpenCode Go")), None, Some(now), now);
        let ProviderState::Active { plan_label, .. } = explicit.state else {
            return Err("expected Active explicit opencode snapshot".into());
        };
        assert_eq!(plan_label.as_str(), "OpenCode Go");
        Ok(())
    }
}
