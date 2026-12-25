use crate::cache::{
    CacheLoad, elapsed_from_reset, is_auth_failure_text, is_rate_limit_failure_text, join_path,
    make_attempt_failure, make_degraded, make_stale_attempt, make_unconfigured, parse_rfc3339_unix,
    resolve_cache_fallback, static_label,
};
use pace_core::{
    AttributionSummary, Clock, CommandError, CommandRunner, FileSystem, FsError, NonEmptyLabel,
    ProviderId, ProviderSnapshot, ProviderState, QuotaWindow, Ratio, RefreshAttemptKind,
    SourceHealth, WindowDuration, WindowKind, pacing::make_quota_window,
};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;

const ROLLOUT_TAIL_BYTES: usize = 512 * 1024;
const ROLLOUT_HEAD_BYTES: usize = 8 * 1024;
const MAX_ROLLOUT_FILES: usize = 10;
const CODEX_APP_SERVER_TIMEOUT_MS: u64 = 15_000;
const APP_SERVER_REQUESTS: &str = concat!(
    "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"clientInfo\":{\"name\":\"pace\",\"version\":\"",
    env!("CARGO_PKG_VERSION"),
    "\"}}}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"account/rateLimits/read\",\"params\":{}}\n"
);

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
    #[serde(default, alias = "planType")]
    plan_type: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CodexRateWindow {
    #[serde(alias = "usedPercent")]
    used_percent: f64,
    #[serde(default, alias = "windowDurationMins", alias = "window_duration_mins")]
    window_minutes: Option<u64>,
    #[serde(default, alias = "resetsAt")]
    resets_at: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct AppServerRpcError {
    #[serde(default)]
    message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AppServerRateLimitsResult {
    #[serde(default, rename = "rate_limits", alias = "rateLimits")]
    limits: Option<CodexRateLimits>,
    #[serde(
        default,
        rename = "rate_limits_by_limit_id",
        alias = "rateLimitsByLimitId"
    )]
    limits_by_limit_id: Option<BTreeMap<String, CodexRateLimits>>,
    #[serde(
        default,
        rename = "rate_limit_reset_credits",
        alias = "rateLimitResetCredits"
    )]
    reset_credits: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct AppServerRpcLine {
    #[serde(default)]
    result: Option<AppServerRateLimitsResult>,
    #[serde(default)]
    error: Option<AppServerRpcError>,
}

#[derive(Debug, Deserialize)]
struct RpcEnvelope {
    #[serde(default)]
    id: Option<serde_json::Value>,
    #[serde(default)]
    method: Option<serde_json::Value>,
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

use crate::cache::sanitize_cli_diagnostic as sanitize_single_line;

fn is_rpc_id_2(id: Option<&serde_json::Value>) -> bool {
    id.is_some_and(|val| val.as_u64() == Some(2) || val.as_str() == Some("2"))
}

fn is_rate_limits_response_line(line: &str) -> bool {
    serde_json::from_str::<RpcEnvelope>(line)
        .is_ok_and(|env| env.method.is_none() && is_rpc_id_2(env.id.as_ref()))
}

enum AppServerParseFailure {
    RpcError(String),
    InvalidResponse(String),
    NoResponse(String),
}

impl AppServerParseFailure {
    fn external_rpc_message(&self) -> &str {
        match self {
            Self::RpcError(msg) => msg,
            Self::InvalidResponse(_) | Self::NoResponse(_) => "",
        }
    }
}

const fn has_any_window(limits: &CodexRateLimits) -> bool {
    limits.primary.is_some() || limits.secondary.is_some()
}

fn parse_app_server_rate_limits(
    stdout: &str,
) -> Result<(CodexRateLimits, Option<serde_json::Value>), AppServerParseFailure> {
    for line in stdout.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        let is_response =
            val.get("method").is_none_or(serde_json::Value::is_null) && is_rpc_id_2(val.get("id"));
        if !is_response {
            continue;
        }

        let msg = serde_json::from_value::<AppServerRpcLine>(val).map_err(|err| {
            AppServerParseFailure::InvalidResponse(sanitize_single_line(&format!(
                "`codex app-server` rate-limit payload invalid: {err}"
            )))
        })?;
        if let Some(err) = msg.error {
            if let Some(reason) = err
                .message
                .as_deref()
                .map(sanitize_single_line)
                .filter(|s| !s.is_empty())
            {
                return Err(AppServerParseFailure::RpcError(reason));
            }
            return Err(AppServerParseFailure::NoResponse(
                "`codex app-server` returned an RPC error".to_owned(),
            ));
        }
        let Some(result) = msg.result else {
            return Err(AppServerParseFailure::InvalidResponse(
                "`codex app-server` rate-limit response missing `result`".to_owned(),
            ));
        };
        let saw_bucket = result.limits.is_some()
            || result
                .limits_by_limit_id
                .as_ref()
                .is_some_and(|m| !m.is_empty());
        let reset_credits = result.reset_credits;
        if let Some(limits) = result.limits.filter(has_any_window).or_else(|| {
            result.limits_by_limit_id.and_then(|mut by_id| {
                by_id
                    .remove("codex")
                    .filter(has_any_window)
                    .or_else(|| by_id.into_values().find(has_any_window))
            })
        }) {
            return Ok((limits, reset_credits));
        }
        return Err(AppServerParseFailure::InvalidResponse(
            if saw_bucket {
                "`codex app-server` response had no active quota windows"
            } else {
                "`codex app-server` response missing rateLimits"
            }
            .to_owned(),
        ));
    }
    Err(AppServerParseFailure::NoResponse(
        "`codex app-server` exited without returning rate-limit telemetry".to_owned(),
    ))
}

fn build_codex_window(
    w: &CodexRateWindow,
    default_kind: WindowKind,
    observed_at: u64,
    now_secs: u64,
    is_cached_rollout: bool,
) -> Option<QuotaWindow> {
    let default_mins = match default_kind {
        WindowKind::Weekly7d => 10_080,
        _ => 300,
    };
    let secs = w
        .window_minutes
        .unwrap_or(default_mins)
        .saturating_mul(60)
        .max(60);
    let duration = WindowDuration::new(secs).unwrap_or(WindowDuration::ROLLING_5H);
    let kind = if w.window_minutes.is_some() {
        if secs <= 21_600 {
            WindowKind::Rolling5h
        } else if secs <= 86_400 {
            WindowKind::DailyApi
        } else if secs <= 604_800 {
            WindowKind::Weekly7d
        } else {
            WindowKind::Monthly
        }
    } else {
        default_kind
    };

    let (used, elapsed) = match w.resets_at {
        Some(resets_at) if resets_at <= now_secs => {
            if is_cached_rollout && observed_at < resets_at {
                // Unobserved post-reset cycle in cached rollout: drop instead of fabricating 0% idle.
                return None;
            }
            (Ratio::ZERO, None)
        }
        Some(resets_at) => (
            Ratio::clamped(w.used_percent / 100.0).unwrap_or(Ratio::ZERO),
            elapsed_from_reset(resets_at, duration, now_secs),
        ),
        None => (
            Ratio::clamped(w.used_percent / 100.0).unwrap_or(Ratio::ZERO),
            None,
        ),
    };
    Some(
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
        .with_resets_at(w.resets_at.filter(|&ts| elapsed.is_some() && ts > now_secs)),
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

fn build_codex_snapshot(
    rate_limits: &CodexRateLimits,
    top_project: Option<&str>,
    top_model: Option<&str>,
    detected_path: Option<String>,
    observed_at: u64,
    now_secs: u64,
    is_cached_rollout: bool,
) -> Option<ProviderSnapshot> {
    let mut windows = Vec::new();
    let mut dropped_expired = 0usize;
    if let Some(primary) = &rate_limits.primary {
        match build_codex_window(
            primary,
            WindowKind::Rolling5h,
            observed_at,
            now_secs,
            is_cached_rollout,
        ) {
            Some(win) => windows.push(win),
            None => dropped_expired += 1,
        }
    }
    if let Some(secondary) = &rate_limits.secondary {
        match build_codex_window(
            secondary,
            WindowKind::Weekly7d,
            observed_at,
            now_secs,
            is_cached_rollout,
        ) {
            Some(win) => windows.push(win),
            None => dropped_expired += 1,
        }
    }
    if windows.is_empty() {
        return None;
    }

    let plan_label = match rate_limits
        .plan_type
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("prolite" | "pro_lite" | "pro-lite") => static_label("ChatGPT Pro Lite"),
        Some("pro") => static_label("ChatGPT Pro"),
        Some("team") => static_label("ChatGPT Team"),
        Some("enterprise") => static_label("ChatGPT Enterprise"),
        Some("edu") => static_label("ChatGPT Edu"),
        Some("go") => static_label("ChatGPT Go"),
        Some("free") => static_label("ChatGPT Free"),
        _ => static_label("ChatGPT Plus"),
    };
    let top_attribution = match (
        top_project.and_then(|s| NonEmptyLabel::new(s).ok()),
        top_model.and_then(|s| NonEmptyLabel::new(s).ok()),
    ) {
        (Some(proj), Some(model)) => Some(AttributionSummary {
            top_project: proj,
            top_model: model,
            cache_hit_ratio: None,
        }),
        (Some(proj), None) => Some(AttributionSummary {
            top_project: proj,
            top_model: static_label("codex"),
            cache_hit_ratio: None,
        }),
        _ => None,
    };

    let last_attempt = (is_cached_rollout && dropped_expired > 0)
        .then(|| make_stale_attempt(now_secs, "Shorter window reset since last Codex rollout"));
    Some(ProviderSnapshot {
        id: ProviderId::ChatGptPlus,
        display_name: static_label(ProviderId::ChatGptPlus.display_name()),
        short_code: static_label(ProviderId::ChatGptPlus.short_code()),
        account_label: None,
        account_active: None,
        source_health: SourceHealth::LiveLocal,
        detected_path,
        state: ProviderState::Active {
            plan_label,
            windows,
            sparkline: Vec::new(),
            top_attribution,
        },
        last_attempt,
        reset_tokens: None,
    })
}

fn has_live_rollout_window(limits: &CodexRateLimits, now_secs: u64) -> bool {
    limits
        .primary
        .as_ref()
        .and_then(|w| w.resets_at)
        .is_some_and(|ts| ts > now_secs)
        || limits
            .secondary
            .as_ref()
            .and_then(|w| w.resets_at)
            .is_some_and(|ts| ts > now_secs)
}

fn classify_app_server_failure(
    failure: &AppServerParseFailure,
    stderr: &str,
) -> (Option<String>, Option<(RefreshAttemptKind, String)>) {
    let clean_stderr = sanitize_single_line(stderr);
    let lower = format!("{} {clean_stderr}", failure.external_rpc_message()).to_ascii_lowercase();
    if is_auth_failure_text(&lower) || lower.contains("codex login") {
        return (
            Some(
                "Codex CLI detected; run `codex login` or add chat_gpt_plus to usage.json"
                    .to_owned(),
            ),
            None,
        );
    }
    let clean_err = match failure {
        AppServerParseFailure::RpcError(msg) | AppServerParseFailure::InvalidResponse(msg) => {
            msg.clone()
        }
        AppServerParseFailure::NoResponse(msg) => {
            if clean_stderr.is_empty() {
                msg.clone()
            } else {
                clean_stderr
            }
        }
    };
    let kind = if is_rate_limit_failure_text(&lower) {
        RefreshAttemptKind::RateLimited
    } else {
        RefreshAttemptKind::TransientError
    };
    (None, Some((kind, clean_err)))
}

enum LiveProbeOutcome {
    Snapshot(Box<ProviderSnapshot>),
    Failed {
        hint: Option<String>,
        err: Option<(RefreshAttemptKind, String)>,
    },
    NotFound,
}

fn probe_app_server(
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    top_project: Option<&str>,
    top_model: Option<&str>,
    detected_path: Option<&str>,
) -> LiveProbeOutcome {
    match cmd.run_stdin_until(
        "codex",
        &["app-server"],
        APP_SERVER_REQUESTS,
        &is_rate_limits_response_line,
        CODEX_APP_SERVER_TIMEOUT_MS,
    ) {
        Ok(out) => match parse_app_server_rate_limits(&out.stdout) {
            Ok((limits, raw_credits)) => {
                let now_secs = clock.now_unix_secs();
                let reset_tokens = raw_credits
                    .as_ref()
                    .and_then(|rc| crate::cache::parse_codex_reset_credits_value(rc, now_secs));
                build_codex_snapshot(
                    &limits,
                    top_project,
                    top_model,
                    detected_path.map(str::to_owned),
                    now_secs,
                    now_secs,
                    false,
                )
                .map(|snap| {
                    snap.with_reset_tokens(reset_tokens.filter(|rt| rt.is_active_at(now_secs)))
                })
                .map_or_else(
                    || LiveProbeOutcome::Failed {
                        hint: None,
                        err: Some((
                            RefreshAttemptKind::TransientError,
                            "`codex app-server` response had no active quota windows".to_owned(),
                        )),
                    },
                    |snap| LiveProbeOutcome::Snapshot(Box::new(snap)),
                )
            }
            Err(failure) => {
                let (hint, err) = classify_app_server_failure(&failure, &out.stderr);
                if let Some((_, err_msg)) = &err {
                    tracing::warn!(
                        provider = "chatgpt-plus",
                        reason = %err_msg,
                        "live codex app-server parse failed"
                    );
                }
                LiveProbeOutcome::Failed { hint, err }
            }
        },
        Err(CommandError::NotFound(_)) => LiveProbeOutcome::NotFound,
        Err(err) => {
            tracing::warn!(
                provider = "chatgpt-plus",
                error = %err,
                "live codex app-server invocation failed"
            );
            LiveProbeOutcome::Failed {
                hint: None,
                err: Some((RefreshAttemptKind::TransientError, err.to_string())),
            }
        }
    }
}

/// Probes `ChatGPT` Plus / Codex CLI via live `codex app-server` RPC, falling back to `~/.codex/sessions/**/rollout-*.jsonl` and `usage.json`.
#[must_use]
pub fn probe_with_cache(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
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
    let local_rollout = if exists {
        read_latest_rollout(fs, &codex_dir)
    } else {
        Ok(None)
    };
    let top_project = local_rollout
        .as_ref()
        .ok()
        .and_then(|r| r.as_ref())
        .and_then(|r| r.top_project.as_deref());
    let top_model = local_rollout
        .as_ref()
        .ok()
        .and_then(|r| r.as_ref())
        .and_then(|r| r.top_model.as_deref());

    let (cli_hint, mut cli_err) =
        match probe_app_server(cmd, clock, top_project, top_model, detected_path.as_deref()) {
            LiveProbeOutcome::Snapshot(snapshot) => return *snapshot,
            LiveProbeOutcome::Failed { hint, err } => (hint, err),
            LiveProbeOutcome::NotFound => (None, None),
        };

    // Re-read wall clock after potentially slow app-server probing so windows that expired in flight are dropped.
    let fallback_now = clock.now_unix_secs();
    let mut rollout_all_expired = false;
    match local_rollout {
        Ok(Some(parsed))
            if cli_hint.is_none()
                && (cli_err.is_none()
                    || has_live_rollout_window(&parsed.rate_limits, fallback_now)) =>
        {
            if let Some(mut snapshot) = build_codex_snapshot(
                &parsed.rate_limits,
                parsed.top_project.as_deref(),
                parsed.top_model.as_deref(),
                detected_path.clone(),
                parsed.observed_at,
                fallback_now,
                true,
            ) {
                if let Some((kind, reason)) = &cli_err {
                    snapshot.source_health = SourceHealth::SnapshotCache;
                    snapshot.last_attempt = Some(make_attempt_failure(*kind, fallback_now, reason));
                } else if !has_live_rollout_window(&parsed.rate_limits, fallback_now) {
                    snapshot.source_health = SourceHealth::SnapshotCache;
                }
                return snapshot;
            }
            if parsed.rate_limits.primary.is_some() || parsed.rate_limits.secondary.is_some() {
                rollout_all_expired = true;
            }
        }
        Err(err) if cli_err.is_none() && cli_hint.is_none() => {
            cli_err = Some((RefreshAttemptKind::TransientError, err.to_string()));
        }
        Ok(_) | Err(_) => {}
    }

    if let Some(mut cached) = resolve_cache_fallback(
        ProviderId::ChatGptPlus,
        cache,
        detected_path.as_deref(),
        clock,
    ) {
        if let Some((kind, reason)) = &cli_err {
            cached.last_attempt = Some(make_attempt_failure(*kind, fallback_now, reason));
        } else if let Some(hint) = &cli_hint {
            cached.last_attempt = Some(make_attempt_failure(
                RefreshAttemptKind::AuthExpired,
                fallback_now,
                hint,
            ));
        }
        return cached;
    }

    if let Some((kind, reason)) = cli_err {
        return make_degraded(ProviderId::ChatGptPlus, detected_path, &reason)
            .with_last_attempt(Some(make_attempt_failure(kind, fallback_now, &reason)));
    }
    finalize_unconfigured_codex(rollout_all_expired, cli_hint, detected_path, fallback_now)
}

fn finalize_unconfigured_codex(
    rollout_all_expired: bool,
    cli_hint: Option<String>,
    detected_path: Option<String>,
    fallback_now: u64,
) -> ProviderSnapshot {
    if rollout_all_expired && cli_hint.is_none() {
        let msg = "Last Codex rollout window reset — run `codex` to refresh";
        return make_unconfigured(
            ProviderId::ChatGptPlus,
            SourceHealth::DetectedNoApi,
            detected_path,
            msg,
        )
        .with_last_attempt(Some(make_stale_attempt(fallback_now, msg)));
    }

    if let Some(hint) = cli_hint {
        return make_unconfigured(
            ProviderId::ChatGptPlus,
            SourceHealth::DetectedNoApi,
            detected_path,
            &hint,
        )
        .with_last_attempt(Some(make_attempt_failure(
            RefreshAttemptKind::AuthExpired,
            fallback_now,
            &hint,
        )));
    }

    if detected_path.is_some() {
        return make_unconfigured(
            ProviderId::ChatGptPlus,
            SourceHealth::DetectedNoApi,
            detected_path,
            "Codex CLI detected (~/.codex); awaiting live rate limits or rollout telemetry",
        );
    }

    make_unconfigured(
        ProviderId::ChatGptPlus,
        SourceHealth::Missing,
        None,
        "Install Codex CLI (~/.codex) or add chat_gpt_plus to usage.json",
    )
}

#[cfg(test)]
mod tests {
    use super::{is_rate_limits_response_line, probe_with_cache, sanitize_single_line};
    use crate::cache::CacheLoad;
    use pace_core::{
        CommandError, CommandOutput, CommandRunner, FileSystem, FsError, PaceStatus, ProviderState,
        SourceHealth, VirtualClock, WindowKind,
    };
    use std::collections::BTreeMap;

    struct StubFs {
        home: String,
        dirs: BTreeMap<String, Vec<String>>,
        files: BTreeMap<String, (u64, String)>,
    }

    impl StubFs {
        fn normalize(path: &str) -> String {
            path.replace('\\', "/")
        }
    }

    impl FileSystem for StubFs {
        fn home_dir(&self) -> Option<&str> {
            Some(&self.home)
        }
        fn cache_dir(&self) -> Option<String> {
            Some(format!("{}/.cache", self.home))
        }
        fn config_dir(&self) -> Option<String> {
            Some(format!("{}/.config", self.home))
        }
        fn data_dir(&self) -> Option<String> {
            Some(format!("{}/.local/share", self.home))
        }
        fn is_dir(&self, path: &str) -> bool {
            self.dirs.contains_key(&Self::normalize(path))
        }
        fn mtime_unix_secs(&self, path: &str) -> Result<u64, FsError> {
            self.files
                .get(&Self::normalize(path))
                .map(|(m, _)| *m)
                .ok_or_else(|| FsError::NotFound(path.to_owned()))
        }
        fn read_to_string(&self, path: &str) -> Result<String, FsError> {
            self.files
                .get(&Self::normalize(path))
                .map(|(_, s)| s.clone())
                .ok_or_else(|| FsError::NotFound(path.to_owned()))
        }
        fn read_head(&self, path: &str, max_bytes: usize) -> Result<String, FsError> {
            let s = self.read_to_string(path)?;
            Ok(s.chars().take(max_bytes).collect())
        }
        fn read_bytes_bounded(
            &self,
            _path: &str,
            _max_bytes: usize,
        ) -> Result<(Vec<u8>, bool), FsError> {
            Ok((Vec::new(), false))
        }
        fn read_tail(&self, path: &str, max_bytes: usize) -> Result<String, FsError> {
            let s = self.read_to_string(path)?;
            if s.len() <= max_bytes {
                Ok(s)
            } else {
                Ok(s[s.len() - max_bytes..].to_owned())
            }
        }
        fn read_tail_filtered(
            &self,
            _path: &str,
            _max_scan_bytes: usize,
            _needle: &str,
            _max_out_bytes: usize,
        ) -> Result<Vec<String>, FsError> {
            Ok(Vec::new())
        }
        fn list_dir(&self, dir_path: &str) -> Result<Vec<String>, FsError> {
            self.dirs
                .get(&Self::normalize(dir_path))
                .cloned()
                .ok_or_else(|| FsError::NotFound(dir_path.to_owned()))
        }
    }

    struct StubCmd {
        res: Result<CommandOutput, CommandError>,
    }

    impl CommandRunner for StubCmd {
        fn run(
            &self,
            program: &str,
            _args: &[&str],
            _timeout_ms: u64,
        ) -> Result<CommandOutput, CommandError> {
            Err(CommandError::NotFound(program.to_owned()))
        }

        fn run_stdin_until(
            &self,
            _program: &str,
            _args: &[&str],
            _stdin_payload: &str,
            stop_predicate: &dyn Fn(&str) -> bool,
            _timeout_ms: u64,
        ) -> Result<CommandOutput, CommandError> {
            if let Ok(out) = &self.res {
                assert!(out.stdout.lines().any(stop_predicate));
            }
            self.res.clone()
        }
    }

    fn base_fs_with_rollouts(
        primary_resets_at: u64,
        secondary_resets_at: u64,
        used_pct: f64,
    ) -> StubFs {
        let rollout = format!(
            "{{\"type\":\"session_meta\",\"payload\":{{\"cwd\":\"/home/matt/repos/pace\",\"model\":\"gpt-6.2-sol\"}}}}\n\
             {{\"type\":\"event_msg\",\"timestamp\":\"2026-12-15T20:00:00Z\",\"payload\":{{\"type\":\"token_count\",\"rate_limits\":{{\"primary\":{{\"used_percent\":{used_pct},\"window_minutes\":300,\"resets_at\":{primary_resets_at}}},\"secondary\":{{\"used_percent\":10.0,\"window_minutes\":10080,\"resets_at\":{secondary_resets_at}}}}}}}}}\n"
        );
        let mut dirs = BTreeMap::new();
        dirs.insert("/h/.codex".to_owned(), vec!["sessions".to_owned()]);
        dirs.insert("/h/.codex/sessions".to_owned(), vec!["2026".to_owned()]);
        dirs.insert("/h/.codex/sessions/2026".to_owned(), vec!["12".to_owned()]);
        dirs.insert(
            "/h/.codex/sessions/2026/12".to_owned(),
            vec!["15".to_owned()],
        );
        dirs.insert(
            "/h/.codex/sessions/2026/12/15".to_owned(),
            vec!["rollout-1.jsonl".to_owned()],
        );
        let mut files = BTreeMap::new();
        files.insert(
            "/h/.codex/sessions/2026/12/15/rollout-1.jsonl".to_owned(),
            (1_797_360_000, rollout),
        );
        StubFs {
            home: "/h".to_owned(),
            dirs,
            files,
        }
    }

    #[test]
    fn live_codex_app_server_overrides_stale_rollout_and_keeps_attribution()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_369_500;
        let fs = base_fs_with_rollouts(now - 5_000, now - 1_000, 0.0);
        let rpc_stdout = format!(
            "{{\"id\":1,\"result\":{{\"codexHome\":\"/h/.codex\"}}}}\n\
             {{\"id\":2,\"result\":{{\"rateLimits\":{{\"limitId\":\"codex\",\"primary\":{{\"usedPercent\":100,\"windowDurationMins\":300,\"resetsAt\":{}}},\"secondary\":{{\"usedPercent\":80,\"windowDurationMins\":10080,\"resetsAt\":{}}},\"planType\":\"plus\"}}}}}}\n",
            now + 7_600,
            now + 425_000
        );
        let cmd = StubCmd {
            res: Ok(CommandOutput {
                exit_code: 0,
                stdout: rpc_stdout,
                stderr: String::new(),
            }),
        };
        let clock = VirtualClock::new(now);
        let snap = probe_with_cache(&fs, &cmd, &clock, &CacheLoad::Missing);
        assert_eq!(snap.source_health, SourceHealth::LiveLocal);
        let ProviderState::Active {
            windows,
            top_attribution,
            ..
        } = snap.state
        else {
            return Err("expected active snapshot from live codex app-server".into());
        };
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].kind, WindowKind::Rolling5h);
        assert_eq!(windows[0].used.percent_rounded(), 100);
        assert!(matches!(windows[0].pace, PaceStatus::Exhausted));
        assert_eq!(windows[1].kind, WindowKind::Weekly7d);
        assert_eq!(windows[1].used.percent_rounded(), 80);
        let Some(attr) = top_attribution else {
            return Err("expected rollout attribution".into());
        };
        assert_eq!(attr.top_project.as_str(), "pace");
        assert_eq!(attr.top_model.as_str(), "gpt-6.2-sol");
        Ok(())
    }

    #[test]
    fn codex_not_found_falls_back_to_local_rollout_and_rpc_error_degrades()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_369_500;
        let fs = base_fs_with_rollouts(now + 3_600, now + 400_000, 42.0);
        assert!(fs.is_dir(r"/h\.codex\sessions"));
        assert!(fs.list_dir(r"/h\.codex\sessions\2026\12\15").is_ok());
        assert!(
            fs.mtime_unix_secs(r"/h\.codex\sessions\2026\12\15\rollout-1.jsonl")
                .is_ok()
        );
        assert!(
            fs.read_to_string(r"/h\.codex\sessions\2026\12\15\rollout-1.jsonl")
                .is_ok()
        );
        let not_found = StubCmd {
            res: Err(CommandError::NotFound("codex".to_owned())),
        };
        let clock = VirtualClock::new(now);
        let rollout_snap = probe_with_cache(&fs, &not_found, &clock, &CacheLoad::Missing);
        let ProviderState::Active { windows, .. } = rollout_snap.state else {
            return Err("expected local rollout fallback when codex binary absent".into());
        };
        assert_eq!(windows[0].used.percent_rounded(), 42);

        let expired_fs = base_fs_with_rollouts(now - 5_000, now - 1_000, 0.0);
        let rpc_err = StubCmd {
            res: Ok(CommandOutput {
                exit_code: 0,
                stdout: "{\"id\":2,\"error\":{\"message\":\"upstream usage endpoint failed\"}}\n"
                    .to_owned(),
                stderr: String::new(),
            }),
        };
        let degraded = probe_with_cache(&expired_fs, &rpc_err, &clock, &CacheLoad::Missing);
        assert!(matches!(degraded.state, ProviderState::Degraded { .. }));
        Ok(())
    }

    #[test]
    fn app_server_handles_nullable_fields_and_ignores_server_request_id_2()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_369_500;
        let fs = base_fs_with_rollouts(now - 5_000, now - 1_000, 0.0);
        let server_req =
            "{\"id\":2,\"method\":\"item/commandExecution/requestApproval\",\"params\":{}}\n";
        let nullable_resp = "{\"id\":2,\"result\":{\"rateLimits\":{\"primary\":{\"usedPercent\":25,\"windowDurationMins\":10080,\"resetsAt\":null},\"planType\":\"plus\"},\"rateLimitsByLimitId\":null}}\n";
        assert!(!is_rate_limits_response_line(server_req.trim()));
        assert!(is_rate_limits_response_line(nullable_resp.trim()));

        let cmd = StubCmd {
            res: Ok(CommandOutput {
                exit_code: 0,
                stdout: format!("{server_req}{nullable_resp}"),
                stderr: String::new(),
            }),
        };
        let clock = VirtualClock::new(now);
        let snap = probe_with_cache(&fs, &cmd, &clock, &CacheLoad::Missing);
        let ProviderState::Active {
            plan_label,
            windows,
            sparkline,
            ..
        } = snap.state
        else {
            return Err("expected active snapshot with nullable fields".into());
        };
        assert_eq!(plan_label.as_str(), "ChatGPT Plus");
        assert_eq!(sparkline, Vec::<u8>::new());
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].kind, WindowKind::Weekly7d);
        assert_eq!(windows[0].used.percent_rounded(), 25);
        assert!(matches!(windows[0].pace, PaceStatus::Unknown));

        let prolite_resp = format!(
            "{{\"id\":2,\"result\":{{\"rateLimits\":{{\"primary\":{{\"usedPercent\":0,\"windowDurationMins\":10080,\"resetsAt\":{}}},\"secondary\":null,\"planType\":\"prolite\"}}}}}}\n",
            now + 603_000
        );
        let prolite_cmd = StubCmd {
            res: Ok(CommandOutput {
                exit_code: 0,
                stdout: prolite_resp,
                stderr: String::new(),
            }),
        };
        let prolite_snap = probe_with_cache(&fs, &prolite_cmd, &clock, &CacheLoad::Missing);
        let ProviderState::Active {
            plan_label: prolite_plan,
            windows: prolite_wins,
            sparkline: prolite_spark,
            ..
        } = prolite_snap.state
        else {
            return Err("expected active prolite snapshot".into());
        };
        assert_eq!(prolite_plan.as_str(), "ChatGPT Pro Lite");
        assert_eq!(prolite_wins.len(), 1);
        assert_eq!(prolite_wins[0].kind, WindowKind::Weekly7d);
        assert_eq!(prolite_spark, Vec::<u8>::new());
        Ok(())
    }

    #[test]
    fn rpc_error_preserved_over_noisy_stderr_redacts_secrets_and_unauth_overrides_expired_rollout()
    -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(
            sanitize_single_line("\x1b[31mfail\x1b[0m Authorization: Bearer tok123"),
            "fail Authorization: Bearer [REDACTED]"
        );
        let standalone_sk = sanitize_single_line("bad key sk-proj-secret123456 in request");
        assert!(standalone_sk.contains("[REDACTED]"));
        assert!(!standalone_sk.contains("sk-proj-secret123456"));
        let standalone_jwt =
            sanitize_single_line("jwt eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjMifQ.sig rejected");
        assert!(standalone_jwt.contains("[REDACTED]"));
        assert!(!standalone_jwt.contains("eyJhbGciOiJIUzI1NiJ9"));

        let now = 1_797_369_500;
        let expired_fs = base_fs_with_rollouts(now - 5_000, now - 1_000, 0.0);
        let cmd = StubCmd {
            res: Ok(CommandOutput {
                exit_code: 0,
                stdout: "{\"id\":2,\"error\":{\"message\":\"\\u001b[31mfail\\u001b[0m Authorization: Bearer sk-proj-secret123456 token=xyz987 cookie: a=b; eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjMifQ.sig\"}}\n".to_owned(),
                stderr: "2026-12-15 INFO benign stderr startup warning\n".to_owned(),
            }),
        };
        let clock = VirtualClock::new(now);
        let degraded = probe_with_cache(&expired_fs, &cmd, &clock, &CacheLoad::Missing);
        let ProviderState::Degraded { reason } = degraded.state else {
            return Err("expected degraded state".into());
        };
        assert!(reason.as_str().contains("fail"));
        assert!(!reason.as_str().contains("benign stderr"));
        assert!(!reason.as_str().contains("[31m"));
        assert!(!reason.as_str().contains("sk-proj-secret123456"));
        assert!(!reason.as_str().contains("xyz987"));
        assert!(!reason.as_str().contains("a=b"));
        assert!(!reason.as_str().contains("eyJhbGciOiJIUzI1NiJ9"));

        let unauth_cmd = StubCmd {
            res: Ok(CommandOutput {
                exit_code: 0,
                stdout: "{\"id\":2,\"error\":{\"message\":\"User not logged in\"}}\n".to_owned(),
                stderr: String::new(),
            }),
        };
        let unconf = probe_with_cache(&expired_fs, &unauth_cmd, &clock, &CacheLoad::Missing);
        let ProviderState::Unconfigured { hint } = unconf.state else {
            return Err("expected unconfigured login hint over expired rollout".into());
        };
        assert!(hint.as_str().contains("codex login"));
        Ok(())
    }

    #[test]
    fn app_server_timeout_with_live_rollout_demotes_to_cache_and_records_transient_error() {
        let now = 1_797_369_500;
        let fs = base_fs_with_rollouts(now + 3_600, now + 400_000, 42.0);
        let cmd = StubCmd {
            res: Err(CommandError::TimedOut {
                program: "codex".to_owned(),
                timeout_ms: 5_000,
            }),
        };
        let snap = probe_with_cache(&fs, &cmd, &VirtualClock::new(now), &CacheLoad::Missing);
        assert_eq!(snap.source_health, SourceHealth::SnapshotCache);
        assert_eq!(
            snap.last_attempt.as_ref().map(|a| a.kind),
            Some(pace_core::RefreshAttemptKind::TransientError)
        );
        assert!(matches!(snap.state, ProviderState::Active { .. }));
    }

    struct UnreadableRolloutFs(StubFs);

    impl FileSystem for UnreadableRolloutFs {
        fn home_dir(&self) -> Option<&str> {
            self.0.home_dir()
        }
        fn cache_dir(&self) -> Option<String> {
            self.0.cache_dir()
        }
        fn config_dir(&self) -> Option<String> {
            self.0.config_dir()
        }
        fn data_dir(&self) -> Option<String> {
            self.0.data_dir()
        }
        fn is_dir(&self, path: &str) -> bool {
            self.0.is_dir(path)
        }
        fn mtime_unix_secs(&self, path: &str) -> Result<u64, FsError> {
            self.0.mtime_unix_secs(path)
        }
        fn read_to_string(&self, path: &str) -> Result<String, FsError> {
            self.0.read_to_string(path)
        }
        fn read_head(&self, path: &str, max_bytes: usize) -> Result<String, FsError> {
            self.0.read_head(path, max_bytes)
        }
        fn read_bytes_bounded(
            &self,
            path: &str,
            max_bytes: usize,
        ) -> Result<(Vec<u8>, bool), FsError> {
            self.0.read_bytes_bounded(path, max_bytes)
        }
        fn read_tail(&self, path: &str, _max_bytes: usize) -> Result<String, FsError> {
            Err(FsError::ReadFailed {
                path: path.to_owned(),
                reason: "permission denied".to_owned(),
            })
        }
        fn read_tail_filtered(
            &self,
            path: &str,
            max_scan_bytes: usize,
            needle: &str,
            max_out_bytes: usize,
        ) -> Result<Vec<String>, FsError> {
            self.0
                .read_tail_filtered(path, max_scan_bytes, needle, max_out_bytes)
        }
        fn list_dir(&self, dir_path: &str) -> Result<Vec<String>, FsError> {
            self.0.list_dir(dir_path)
        }
    }

    #[test]
    fn redacts_quoted_headers_and_hyphenated_secret_fields() {
        let header_quoted = sanitize_single_line(
            "token=\"xyz987\" api_key='secret123' Cookie: \"session=secret123\" x-api-key: \"hdrsecret\" Authorization: \"Basic dXNlcjpwYXNz\"",
        );
        for leaked in ["xyz987", "secret123", "hdrsecret", "dXNlcjpwYXNz"] {
            assert!(
                !header_quoted.contains(leaked),
                "leaked {leaked} in {header_quoted}"
            );
        }
        assert!(header_quoted.contains("[REDACTED]"));

        let json_quoted = sanitize_single_line(
            "{\"x-api-key\": \"mysecretvalue\", \"Authorization\": \"Basic am9objpkb2U=\", \"accessToken\": \"tok_live_camel\", \"clientSecret\": \"unclosed_secret_trunc",
        );
        for leaked in [
            "mysecretvalue",
            "am9objpkb2U=",
            "tok_live_camel",
            "unclosed_secret_trunc",
        ] {
            assert!(
                !json_quoted.contains(leaked),
                "leaked {leaked} in {json_quoted}"
            );
        }
        assert!(json_quoted.contains("[REDACTED]"));
    }

    #[test]
    fn app_server_empty_rate_limits_falls_back_to_limit_id_and_preserves_drift_and_hint()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_369_500;
        let expired_fs = base_fs_with_rollouts(now - 5_000, now - 1_000, 0.0);
        let clock = VirtualClock::new(now);

        let fallback_bucket_cmd = StubCmd {
            res: Ok(CommandOutput {
                exit_code: 0,
                stdout: format!(
                    "{{\"id\":2,\"result\":{{\"rateLimits\":{{\"primary\":null,\"secondary\":null}},\"rateLimitsByLimitId\":{{\"codex\":{{\"primary\":null,\"secondary\":null}},\"plus\":{{\"primary\":{{\"usedPercent\":35,\"windowDurationMins\":300,\"resetsAt\":{}}}}}}}}}}}\n",
                    now + 3_600
                ),
                stderr: String::new(),
            }),
        };
        let bucket_snap = probe_with_cache(
            &expired_fs,
            &fallback_bucket_cmd,
            &clock,
            &CacheLoad::Missing,
        );
        assert!(matches!(bucket_snap.state, ProviderState::Active { .. }));

        let schema_drift_cmd = StubCmd {
            res: Ok(CommandOutput {
                exit_code: 0,
                stdout:
                    "{\"id\":2,\"result\":{\"rateLimits\":{\"primary\":null,\"secondary\":null}}}\n"
                        .to_owned(),
                stderr: "2026-12-15 INFO benign startup chatter\n".to_owned(),
            }),
        };
        let drift_degraded =
            probe_with_cache(&expired_fs, &schema_drift_cmd, &clock, &CacheLoad::Missing);
        let ProviderState::Degraded { reason } = drift_degraded.state else {
            return Err("expected degraded state on empty rateLimits".into());
        };
        assert!(reason.as_str().contains("no active quota windows"));
        assert!(!reason.as_str().contains("benign startup chatter"));

        let unauth_cmd = StubCmd {
            res: Ok(CommandOutput {
                exit_code: 0,
                stdout: "{\"id\":2,\"error\":{\"message\":\"User not logged in\"}}\n".to_owned(),
                stderr: String::new(),
            }),
        };
        let io_err_fs = UnreadableRolloutFs(expired_fs);
        let unauth_with_io_err =
            probe_with_cache(&io_err_fs, &unauth_cmd, &clock, &CacheLoad::Missing);
        let ProviderState::Unconfigured { hint } = unauth_with_io_err.state else {
            return Err("expected login hint despite unreadable rollout path".into());
        };
        assert!(hint.as_str().contains("codex login"));
        Ok(())
    }

    #[test]
    fn app_server_preserves_auth_expired_and_rate_limited_attempt_kinds()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::cache::UsageCacheFile;

        let now = 1_797_369_500;
        let clock = VirtualClock::new(now);
        let expired_fs = base_fs_with_rollouts(now - 300, now - 100, 42.0);
        let live_rollout_fs = base_fs_with_rollouts(now + 3_600, now + 400_000, 42.0);
        let cache_json = format!(
            r#"{{"providers":{{"chat_gpt_plus":{{"plan_label":"ChatGPT Plus","observed_at_unix":{now},"windows":[{{"kind":"weekly_7d","used_ratio":0.25,"resets_at_unix":{}}}]}}}}}}"#,
            now + 200_000
        );
        let cache = CacheLoad::Loaded(serde_json::from_str::<UsageCacheFile>(&cache_json)?);

        let unauth_cmd = StubCmd {
            res: Ok(CommandOutput {
                exit_code: 0,
                stdout: "{\"id\":2,\"error\":{\"message\":\"User not logged in\"}}\n".to_owned(),
                stderr: String::new(),
            }),
        };
        let unconf = probe_with_cache(&expired_fs, &unauth_cmd, &clock, &CacheLoad::Missing);
        assert!(matches!(unconf.state, ProviderState::Unconfigured { .. }));
        assert_eq!(
            unconf.last_attempt.as_ref().map(|a| a.kind),
            Some(pace_core::RefreshAttemptKind::AuthExpired)
        );
        let unauth_cached = probe_with_cache(&expired_fs, &unauth_cmd, &clock, &cache);
        assert!(matches!(unauth_cached.state, ProviderState::Active { .. }));
        assert_eq!(
            unauth_cached.last_attempt.as_ref().map(|a| a.kind),
            Some(pace_core::RefreshAttemptKind::AuthExpired)
        );

        let rate_cmd = StubCmd {
            res: Ok(CommandOutput {
                exit_code: 0,
                stdout: "{\"id\":2,\"error\":{\"message\":\"HTTP 429 Too Many Requests\"}}\n"
                    .to_owned(),
                stderr: String::new(),
            }),
        };
        let rate_rollout =
            probe_with_cache(&live_rollout_fs, &rate_cmd, &clock, &CacheLoad::Missing);
        assert!(matches!(rate_rollout.state, ProviderState::Active { .. }));
        assert_eq!(
            rate_rollout.last_attempt.as_ref().map(|a| a.kind),
            Some(pace_core::RefreshAttemptKind::RateLimited)
        );
        let rate_cached = probe_with_cache(&expired_fs, &rate_cmd, &clock, &cache);
        assert!(matches!(rate_cached.state, ProviderState::Active { .. }));
        assert_eq!(
            rate_cached.last_attempt.as_ref().map(|a| a.kind),
            Some(pace_core::RefreshAttemptKind::RateLimited)
        );
        let rate_degraded = probe_with_cache(&expired_fs, &rate_cmd, &clock, &CacheLoad::Missing);
        assert!(matches!(
            rate_degraded.state,
            ProviderState::Degraded { .. }
        ));
        assert_eq!(
            rate_degraded.last_attempt.as_ref().map(|a| a.kind),
            Some(pace_core::RefreshAttemptKind::RateLimited)
        );
        Ok(())
    }

    #[test]
    fn app_server_missing_and_malformed_responses_stay_transient_error() {
        // Real `run_stdin_until` returns whatever stdout arrived when the child exits early.
        struct RawStubCmd {
            stdout: &'static str,
            stderr: &'static str,
        }

        impl CommandRunner for RawStubCmd {
            fn run(
                &self,
                program: &str,
                _args: &[&str],
                _timeout_ms: u64,
            ) -> Result<CommandOutput, CommandError> {
                Err(CommandError::NotFound(program.to_owned()))
            }

            fn run_stdin_until(
                &self,
                _program: &str,
                _args: &[&str],
                _stdin_payload: &str,
                _stop_predicate: &dyn Fn(&str) -> bool,
                _timeout_ms: u64,
            ) -> Result<CommandOutput, CommandError> {
                Ok(CommandOutput {
                    exit_code: 0,
                    stdout: self.stdout.to_owned(),
                    stderr: self.stderr.to_owned(),
                })
            }
        }

        let now = 1_797_369_500;
        let clock = VirtualClock::new(now);
        let expired_fs = base_fs_with_rollouts(now - 300, now - 100, 42.0);

        for (label, stdout) in [
            ("empty", ""),
            ("missing_result", "{\"id\":2}\n"),
            ("invalid_payload", "{\"id\":2,\"result\":\"bad\"}\n"),
        ] {
            let cmd = RawStubCmd { stdout, stderr: "" };
            let snap = probe_with_cache(&expired_fs, &cmd, &clock, &CacheLoad::Missing);
            assert!(
                matches!(snap.state, ProviderState::Degraded { .. }),
                "{label}: expected Degraded"
            );
            assert_eq!(
                snap.last_attempt.as_ref().map(|a| a.kind),
                Some(pace_core::RefreshAttemptKind::TransientError),
                "{label}: expected TransientError"
            );
        }

        let stderr_rate_cmd = RawStubCmd {
            stdout: "",
            stderr: "HTTP 429 Too Many Requests\n",
        };
        let stderr_rate =
            probe_with_cache(&expired_fs, &stderr_rate_cmd, &clock, &CacheLoad::Missing);
        assert!(matches!(stderr_rate.state, ProviderState::Degraded { .. }));
        assert_eq!(
            stderr_rate.last_attempt.as_ref().map(|a| a.kind),
            Some(pace_core::RefreshAttemptKind::RateLimited)
        );

        let stderr_auth_cmd = RawStubCmd {
            stdout: "",
            stderr: "User not logged in\n",
        };
        let stderr_auth =
            probe_with_cache(&expired_fs, &stderr_auth_cmd, &clock, &CacheLoad::Missing);
        assert!(matches!(
            stderr_auth.state,
            ProviderState::Unconfigured { .. }
        ));
        assert_eq!(
            stderr_auth.last_attempt.as_ref().map(|a| a.kind),
            Some(pace_core::RefreshAttemptKind::AuthExpired)
        );
    }

    #[test]
    fn app_server_classifies_codex_auth_and_rate_limit_errors_accurately() {
        let now = 1_797_369_500;
        let clock = VirtualClock::new(now);
        let expired_fs = base_fs_with_rollouts(now - 300, now - 100, 42.0);

        for (label, message) in [
            (
                "chatgpt_auth_required",
                "chatgpt authentication required to read rate limits",
            ),
            (
                "codex_auth_required",
                "codex account authentication required to read rate limits",
            ),
        ] {
            let cmd = StubCmd {
                res: Ok(CommandOutput {
                    exit_code: 0,
                    stdout: format!("{{\"id\":2,\"error\":{{\"message\":\"{message}\"}}}}\n"),
                    stderr: String::new(),
                }),
            };
            let snap = probe_with_cache(&expired_fs, &cmd, &clock, &CacheLoad::Missing);
            assert!(
                matches!(snap.state, ProviderState::Unconfigured { .. }),
                "{label}: expected Unconfigured"
            );
            assert_eq!(
                snap.last_attempt.as_ref().map(|a| a.kind),
                Some(pace_core::RefreshAttemptKind::AuthExpired),
                "{label}: expected AuthExpired"
            );
        }

        for (label, message, expected_kind) in [
            (
                "no_snapshots",
                "failed to fetch codex rate limits: no snapshots returned",
                pace_core::RefreshAttemptKind::TransientError,
            ),
            (
                "unexpected_429",
                "failed to fetch codex rate limits: unexpected status 429 Too Many Requests",
                pace_core::RefreshAttemptKind::RateLimited,
            ),
            (
                "rate_limit_exceeded",
                "failed to fetch codex rate limits: rate_limit_exceeded",
                pace_core::RefreshAttemptKind::RateLimited,
            ),
        ] {
            let cmd = StubCmd {
                res: Ok(CommandOutput {
                    exit_code: 0,
                    stdout: format!("{{\"id\":2,\"error\":{{\"message\":\"{message}\"}}}}\n"),
                    stderr: String::new(),
                }),
            };
            let snap = probe_with_cache(&expired_fs, &cmd, &clock, &CacheLoad::Missing);
            assert!(
                matches!(snap.state, ProviderState::Degraded { .. }),
                "{label}: expected Degraded"
            );
            assert_eq!(
                snap.last_attempt.as_ref().map(|a| a.kind),
                Some(expected_kind),
                "{label}: unexpected attempt kind"
            );
        }
    }
    #[cfg(unix)]
    #[test]
    fn symlinked_rollout_quota_fallback_remains_active_with_project()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_369_500;
        let tmp = tempfile::TempDir::new()?;
        let sess_dir = tmp.path().join(".codex/sessions/2026/12/15");
        std::fs::create_dir_all(&sess_dir)?;
        let real = sess_dir.join("real.jsonl");
        let link = sess_dir.join("rollout-test.jsonl");
        let body = format!(
            concat!(
                r#"{{"type":"session_meta","payload":{{"cwd":"/src/pace"}}}}"#,
                "\n",
                r#"{{"type":"event_msg","payload":{{"type":"token_count","rate_limits":{{"primary":{{"used_percent":42.0,"window_minutes":300,"resets_at":{}}},"secondary":{{"used_percent":12.0,"window_minutes":10080,"resets_at":{}}}}}}}}}"#,
                "\n"
            ),
            now + 3_600,
            now + 400_000
        );
        std::fs::write(&real, body)?;
        std::os::unix::fs::symlink(&real, &link)?;

        let fs_adapter =
            crate::fs_adapter::RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let cmd = StubCmd {
            res: Err(CommandError::NotFound("codex".to_owned())),
        };
        let clock = VirtualClock::new(now);
        let snap = probe_with_cache(&fs_adapter, &cmd, &clock, &CacheLoad::Missing);
        assert_eq!(snap.source_health, SourceHealth::LiveLocal);
        let ProviderState::Active {
            top_attribution, ..
        } = snap.state
        else {
            return Err(format!("expected active snapshot, got {:?}", snap.state).into());
        };
        let attr = top_attribution.ok_or("expected rollout attribution")?;
        assert_eq!(attr.top_project.as_str(), "pace");
        Ok(())
    }

    #[test]
    fn app_server_surfaces_and_filters_rate_limit_reset_credits()
    -> Result<(), Box<dyn std::error::Error>> {
        use pace_core::NonEmptyLabel;

        let now = 1_797_369_500_u64;
        let tmp = tempfile::TempDir::new()?;
        std::fs::create_dir_all(tmp.path().join(".codex"))?;
        let fs_adapter =
            crate::fs_adapter::RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let clock = VirtualClock::new(now);

        let rpc_with_credits = serde_json::json!({
            "id": 2,
            "result": {
                "rateLimits": {
                    "planType": "pro",
                    "primary": { "usedPercent": 20.0, "windowDurationMins": 300, "resetsAt": now + 3_600 }
                },
                "rateLimitResetCredits": {
                    "availableCount": 2,
                    "credits": [
                        {
                            "id": "opaque-codex-id-1",
                            "resetType": "codexRateLimits",
                            "status": "available",
                            "expiresAt": now + 86_400,
                            "title": "Full reset"
                        },
                        {
                            "id": "opaque-codex-id-expired",
                            "resetType": "codexRateLimits",
                            "status": "available",
                            "expiresAt": now - 10
                        }
                    ]
                }
            }
        });
        let cmd = StubCmd {
            res: Ok(CommandOutput {
                exit_code: 0,
                stdout: format!("{rpc_with_credits}\n"),
                stderr: String::new(),
            }),
        };
        let snap = probe_with_cache(&fs_adapter, &cmd, &clock, &CacheLoad::Missing);
        let rt = snap.reset_tokens.ok_or("expected reset_tokens")?;
        assert_eq!(rt.available_count, 1);
        assert!(rt.usable_now);
        assert_eq!(rt.earliest_expires_at_unix_secs, Some(now + 86_400));
        assert_eq!(
            rt.scope_label.as_ref().map(NonEmptyLabel::as_str),
            Some("Full reset")
        );
        let json = serde_json::to_string(&rt)?;
        assert!(!json.contains("opaque-codex-id-1"));
        assert!(!json.contains("opaque-codex-id-expired"));

        let rpc_zero = serde_json::json!({
            "id": 2,
            "result": {
                "rateLimits": {
                    "planType": "plus",
                    "primary": { "usedPercent": 10.0, "windowDurationMins": 300, "resetsAt": now + 3_600 }
                },
                "rateLimitResetCredits": {
                    "availableCount": 0,
                    "credits": []
                }
            }
        });
        let cmd_zero = StubCmd {
            res: Ok(CommandOutput {
                exit_code: 0,
                stdout: format!("{rpc_zero}\n"),
                stderr: String::new(),
            }),
        };
        let zero_snap = probe_with_cache(&fs_adapter, &cmd_zero, &clock, &CacheLoad::Missing);
        assert!(zero_snap.reset_tokens.is_none());
        Ok(())
    }

    #[test]
    fn app_server_malformed_reset_credits_preserves_windows()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_369_500_u64;
        let tmp = tempfile::TempDir::new()?;
        std::fs::create_dir_all(tmp.path().join(".codex"))?;
        let fs_adapter =
            crate::fs_adapter::RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let clock = VirtualClock::new(now);

        let rpc_malformed = serde_json::json!({
            "id": 2,
            "result": {
                "rateLimits": {
                    "planType": "plus",
                    "primary": { "usedPercent": 15.0, "windowDurationMins": 300, "resetsAt": now + 3_600 }
                },
                "rateLimitResetCredits": {
                    "availableCount": 1,
                    "credits": [{ "status": "available", "expiresAt": { "bad": true } }]
                }
            }
        });
        let cmd_malformed = StubCmd {
            res: Ok(CommandOutput {
                exit_code: 0,
                stdout: format!("{rpc_malformed}\n"),
                stderr: String::new(),
            }),
        };
        let malformed_snap =
            probe_with_cache(&fs_adapter, &cmd_malformed, &clock, &CacheLoad::Missing);
        assert!(matches!(malformed_snap.state, ProviderState::Active { .. }));
        assert_eq!(
            malformed_snap
                .reset_tokens
                .as_ref()
                .map(|rt| rt.available_count),
            Some(1)
        );
        Ok(())
    }
}
