use crate::cache::{
    CacheLoad, elapsed_from_reset, find_cached_entry, join_path, make_degraded, make_unconfigured,
    parse_rfc3339_unix, snapshot_from_cache, static_label,
};
use pace_core::{
    AttributionSummary, Clock, FileSystem, FsError, NonEmptyLabel, ProviderId, ProviderSnapshot,
    ProviderState, QuotaWindow, Ratio, SourceHealth, WindowDuration, WindowKind,
    pacing::make_quota_window,
};
use serde::Deserialize;
use std::path::Path;

const ROLLOUT_TAIL_BYTES: usize = 512 * 1024;
const ROLLOUT_HEAD_BYTES: usize = 8 * 1024;
const MAX_ROLLOUT_FILES: usize = 10;

#[derive(Debug, Deserialize)]
struct CodexEventLine {
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default)]
    timestamp: Option<String>,
    #[serde(default)]
    payload: Option<CodexPayload>,
}

#[derive(Debug, Deserialize)]
struct CodexPayload {
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    rate_limits: Option<CodexRateLimits>,
}

#[derive(Debug, Deserialize)]
struct CodexRateLimits {
    #[serde(default)]
    primary: Option<CodexRateWindow>,
    #[serde(default)]
    secondary: Option<CodexRateWindow>,
    #[serde(default)]
    plan_type: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CodexRateWindow {
    used_percent: f64,
    window_minutes: u64,
    resets_at: u64,
}

#[derive(Debug)]
struct ParsedRollout {
    observed_at: u64,
    rate_limits: CodexRateLimits,
    top_project: Option<String>,
    top_model: Option<String>,
}

fn is_ascii_digits_len(name: &str, expected_len: usize) -> bool {
    name.len() == expected_len && name.bytes().all(|b| b.is_ascii_digit())
}

fn collect_recent_rollouts(fs: &dyn FileSystem, codex_dir: &str) -> Vec<(u64, String)> {
    let sessions_dir = join_path(codex_dir, &["sessions"]);
    let Ok(raw_years) = fs.list_dir(&sessions_dir) else {
        return Vec::new();
    };
    let mut years: Vec<String> = raw_years
        .into_iter()
        .filter(|y| is_ascii_digits_len(y, 4))
        .collect();
    years.sort();
    years.reverse();

    let mut files: Vec<(u64, String)> = Vec::new();
    for year in years.into_iter().take(2) {
        let year_dir = join_path(&sessions_dir, &[&year]);
        let Ok(raw_months) = fs.list_dir(&year_dir) else {
            continue;
        };
        let mut months: Vec<String> = raw_months
            .into_iter()
            .filter(|m| is_ascii_digits_len(m, 2))
            .collect();
        months.sort();
        months.reverse();
        for month in months.into_iter().take(2) {
            let month_dir = join_path(&year_dir, &[&month]);
            let Ok(raw_days) = fs.list_dir(&month_dir) else {
                continue;
            };
            let mut days: Vec<String> = raw_days
                .into_iter()
                .filter(|d| is_ascii_digits_len(d, 2))
                .collect();
            days.sort();
            days.reverse();
            for day in days.into_iter().take(7) {
                let day_dir = join_path(&month_dir, &[&day]);
                let Ok(entries) = fs.list_dir(&day_dir) else {
                    continue;
                };
                for name in entries {
                    let is_jsonl = Path::new(&name)
                        .extension()
                        .is_some_and(|e| e.eq_ignore_ascii_case("jsonl"));
                    if !name.starts_with("rollout-") || !is_jsonl {
                        continue;
                    }
                    let path = join_path(&day_dir, &[&name]);
                    if let Ok(mtime) = fs.mtime_unix_secs(&path) {
                        files.push((mtime, path));
                    }
                }
            }
            if files.len() >= MAX_ROLLOUT_FILES {
                break;
            }
        }
        if files.len() >= MAX_ROLLOUT_FILES {
            break;
        }
    }

    files.sort_by_key(|a| std::cmp::Reverse(a.0));
    files.truncate(MAX_ROLLOUT_FILES);
    files
}

fn parse_rollout_tail(raw: &str, fallback_ts: u64) -> Option<ParsedRollout> {
    let mut latest_limits: Option<(u64, CodexRateLimits)> = None;
    let mut top_project: Option<String> = None;
    let mut top_model: Option<String> = None;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(ev) = serde_json::from_str::<CodexEventLine>(trimmed) else {
            continue;
        };
        let Some(payload) = ev.payload else {
            continue;
        };

        if let Some(cwd) = payload.cwd.as_deref()
            && let Some(lbl) = cwd_basename(cwd)
        {
            top_project = Some(lbl);
        }
        if let Some(model) = payload.model.as_deref()
            && let Ok(lbl) = NonEmptyLabel::new(model)
        {
            top_model = Some(lbl.to_string());
        }

        if ev.kind == "event_msg"
            && payload.kind == "token_count"
            && let Some(rl) = payload.rate_limits
            && (rl.primary.is_some() || rl.secondary.is_some())
        {
            let ts = ev
                .timestamp
                .as_deref()
                .and_then(parse_rfc3339_unix)
                .unwrap_or(fallback_ts);
            latest_limits = Some((ts, rl));
        }
    }

    latest_limits.map(|(observed_at, rate_limits)| ParsedRollout {
        observed_at,
        rate_limits,
        top_project,
        top_model,
    })
}

fn build_codex_window(
    w: &CodexRateWindow,
    default_kind: WindowKind,
    observed_at: u64,
    now_secs: u64,
) -> QuotaWindow {
    let secs = w.window_minutes.saturating_mul(60).max(60);
    let duration = WindowDuration::new(secs).unwrap_or(WindowDuration::ROLLING_5H);
    let kind = if secs <= 21_600 {
        WindowKind::Rolling5h
    } else if secs <= 604_800 {
        default_kind
    } else {
        WindowKind::Monthly
    };

    if w.resets_at <= now_secs {
        // Window has already reset since this session entry was written.
        return make_quota_window(
            kind,
            None,
            Ratio::ZERO,
            None,
            duration,
            Some(observed_at),
            None,
            None,
        );
    }

    let used = Ratio::clamped(w.used_percent / 100.0).unwrap_or(Ratio::ZERO);
    let elapsed = elapsed_from_reset(w.resets_at, duration, now_secs);
    make_quota_window(
        kind,
        None,
        used,
        elapsed,
        duration,
        Some(observed_at),
        None,
        None,
    )
}

fn cwd_basename(cwd: &str) -> Option<String> {
    cwd.rsplit(['/', '\\'])
        .find(|s| !s.trim().is_empty())
        .and_then(|base| NonEmptyLabel::new(base).ok())
        .map(|lbl| lbl.to_string())
}

fn parse_cwd_from_head(head: &str) -> Option<String> {
    for line in head.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(ev) = serde_json::from_str::<CodexEventLine>(trimmed)
            && let Some(payload) = ev.payload
            && let Some(cwd) = payload.cwd.as_deref()
            && let Some(lbl) = cwd_basename(cwd)
        {
            return Some(lbl);
        }
    }
    None
}

fn read_latest_rollout(
    fs: &dyn FileSystem,
    codex_dir: &str,
) -> Result<Option<ParsedRollout>, FsError> {
    let candidates = collect_recent_rollouts(fs, codex_dir);
    let mut last_io_err: Option<FsError> = None;

    for (mtime, path) in candidates {
        let tail = match fs.read_tail(&path, ROLLOUT_TAIL_BYTES) {
            Ok(content) => content,
            Err(FsError::NotFound(_)) => continue,
            Err(err) => {
                tracing::debug!(path, reason = %err, "skipping unreadable codex rollout");
                last_io_err = Some(err);
                continue;
            }
        };
        if let Some(mut parsed) = parse_rollout_tail(&tail, mtime) {
            if parsed.top_project.is_none()
                && let Ok(head) = fs.read_head(&path, ROLLOUT_HEAD_BYTES)
            {
                parsed.top_project = parse_cwd_from_head(&head);
            }
            return Ok(Some(parsed));
        }
    }

    last_io_err.map_or(Ok(None), Err)
}

/// Probes `ChatGPT` Plus / Codex CLI via `~/.codex/sessions/**/rollout-*.jsonl` `token_count` events.
#[must_use]
pub fn probe_with_cache(
    fs: &dyn FileSystem,
    clock: &dyn Clock,
    cache: &CacheLoad,
) -> ProviderSnapshot {
    let Some(home) = fs.home_dir() else {
        return make_unconfigured(
            ProviderId::ChatGptPlus,
            SourceHealth::Missing,
            None,
            "No HOME directory available",
        );
    };

    let codex_dir = join_path(home, &[".codex"]);
    let exists = fs.is_dir(&codex_dir);
    let detected_path = exists.then(|| codex_dir.clone());
    let now_secs = clock.now_unix_secs();

    if exists {
        match read_latest_rollout(fs, &codex_dir) {
            Ok(Some(parsed)) => {
                let mut windows = Vec::new();
                if let Some(primary) = &parsed.rate_limits.primary {
                    windows.push(build_codex_window(
                        primary,
                        WindowKind::Rolling5h,
                        parsed.observed_at,
                        now_secs,
                    ));
                }
                if let Some(secondary) = &parsed.rate_limits.secondary {
                    windows.push(build_codex_window(
                        secondary,
                        WindowKind::Weekly7d,
                        parsed.observed_at,
                        now_secs,
                    ));
                }

                if !windows.is_empty() {
                    let plan_label = match parsed.rate_limits.plan_type.as_deref() {
                        Some("pro") => static_label("ChatGPT Pro"),
                        Some("team") => static_label("ChatGPT Team"),
                        _ => static_label("ChatGPT Plus"),
                    };
                    let top_attribution = match (
                        parsed.top_project.and_then(|s| NonEmptyLabel::new(s).ok()),
                        parsed.top_model.and_then(|s| NonEmptyLabel::new(s).ok()),
                    ) {
                        (Some(top_project), Some(top_model)) => Some(AttributionSummary {
                            top_project,
                            top_model,
                            cache_hit_ratio: None,
                        }),
                        (Some(top_project), None) => Some(AttributionSummary {
                            top_project,
                            top_model: static_label("codex"),
                            cache_hit_ratio: None,
                        }),
                        _ => None,
                    };

                    let sparkline = windows.iter().map(|w| w.used.percent_rounded()).collect();
                    return ProviderSnapshot {
                        id: ProviderId::ChatGptPlus,
                        display_name: static_label(ProviderId::ChatGptPlus.display_name()),
                        short_code: static_label(ProviderId::ChatGptPlus.short_code()),
                        source_health: SourceHealth::LiveLocal,
                        detected_path,
                        state: ProviderState::Active {
                            plan_label,
                            windows,
                            sparkline,
                            top_attribution,
                        },
                    };
                }
            }
            Ok(None) => {}
            Err(err) => {
                return make_degraded(ProviderId::ChatGptPlus, detected_path, &err.to_string());
            }
        }
    }

    if let CacheLoad::Loaded(file) = cache
        && let Some(entry) = find_cached_entry(file, ProviderId::ChatGptPlus)
    {
        return snapshot_from_cache(ProviderId::ChatGptPlus, entry, detected_path, clock, None);
    }

    if let CacheLoad::Corrupt(err) = cache {
        return make_degraded(ProviderId::ChatGptPlus, detected_path, err);
    }

    if detected_path.is_some() {
        return make_unconfigured(
            ProviderId::ChatGptPlus,
            SourceHealth::DetectedNoApi,
            detected_path,
            "Codex CLI detected (~/.codex); awaiting session token_count rate_limits",
        );
    }

    make_unconfigured(
        ProviderId::ChatGptPlus,
        SourceHealth::Missing,
        None,
        "Install Codex CLI (~/.codex) or add chat_gpt_plus to usage.json",
    )
}
