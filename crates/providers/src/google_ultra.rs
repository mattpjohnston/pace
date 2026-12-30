use crate::cache::{
    CacheLoad, is_telemetry_stale_or_future, join_path, make_attempt_failure, make_degraded,
    make_stale_attempt, make_unconfigured, parse_rfc3339_unix, resolve_cache_fallback,
    resolve_used_and_elapsed, resolve_window_with_anchor, static_label,
};
use pace_core::{
    AttributionSummary, Clock, CommandError, CommandRunner, FileSystem, FsError, NonEmptyLabel,
    ProviderId, ProviderSnapshot, ProviderState, Ratio, RefreshAttemptKind, SourceHealth,
    WindowDuration, WindowKind, pacing::make_quota_window,
};
use serde::Deserialize;

const AGY_TIMEOUT_MS: u64 = 10_000;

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
    #[serde(default, alias = "plan_label", alias = "planLabel", alias = "tier")]
    plan: Option<String>,
    #[serde(default)]
    groups: Vec<AgyGroup>,
    #[serde(
        default,
        alias = "bankedResets",
        alias = "reset_tokens",
        alias = "resetTokens"
    )]
    banked_resets: Option<serde_json::Value>,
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
    #[serde(
        default,
        alias = "bankedResets",
        alias = "reset_tokens",
        alias = "resetTokens"
    )]
    banked_resets: Option<serde_json::Value>,
}

fn strip_models_suffix(name: &str) -> &str {
    for suffix in [" models", " model"] {
        if name.len() >= suffix.len() {
            let cut = name.len() - suffix.len();
            if name.is_char_boundary(cut) && name[cut..].eq_ignore_ascii_case(suffix) {
                let prefix = name[..cut].trim_end();
                if !prefix.is_empty() {
                    return prefix;
                }
            }
        }
    }
    name
}

fn pool_short_name(group_name: &str) -> Option<String> {
    let cleaned: String = group_name
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    let lower = collapsed.to_ascii_lowercase();
    if lower.contains("gemini") {
        return Some("Gemini".to_owned());
    }
    if lower.contains("claude") && lower.contains("gpt") {
        return Some("Claude & GPT".to_owned());
    }
    let trimmed = strip_models_suffix(&collapsed);
    let capped: String = trimmed.chars().take(32).collect();
    let out = capped.trim_end().to_owned();
    (!out.is_empty()).then_some(out)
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
    let Some(data) = parsed.command.and_then(|c| c.data) else {
        return Ok(None);
    };
    let reset_tokens = data
        .banked_resets
        .as_ref()
        .and_then(|v| crate::cache::parse_google_banked_resets_value(v, now_secs));
    let mut windows = Vec::new();

    for group in data.groups {
        let pool = pool_short_name(&group.name).and_then(|s| NonEmptyLabel::new(s).ok());
        let mut group_windows = Vec::new();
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
            let reset_ts = bucket
                .reset_time
                .as_deref()
                .and_then(parse_rfc3339_unix)
                .filter(|&ts| ts > 0);
            let (used, elapsed) =
                resolve_used_and_elapsed(raw_used, reset_ts, None, duration, now_secs);

            group_windows.push(
                make_quota_window(
                    kind,
                    pool.clone(),
                    used,
                    elapsed,
                    duration,
                    Some(now_secs),
                    None,
                    None,
                )
                .with_resets_at(reset_ts.filter(|&ts| elapsed.is_some() && ts > now_secs)),
            );
        }
        group_windows.sort_by_key(|w| w.window_secs.as_secs());
        windows.extend(group_windows);
    }

    if windows.is_empty() {
        return Ok(None);
    }

    let plan_label = data
        .plan
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| {
            let lower = s.to_ascii_lowercase();
            let normalized = if lower.contains("google") || lower.contains("gemini") {
                s.to_owned()
            } else {
                format!("Google AI {s}")
            };
            NonEmptyLabel::new(normalized).ok()
        })
        .unwrap_or_else(|| static_label(ProviderId::GoogleUltra.display_name()));

    Ok(Some(ProviderSnapshot {
        id: ProviderId::GoogleUltra,
        display_name: static_label(ProviderId::GoogleUltra.display_name()),
        short_code: static_label(ProviderId::GoogleUltra.short_code()),
        account_label: None,
        account_active: None,
        source_health: SourceHealth::LiveLocal,
        detected_path,
        state: ProviderState::Active {
            plan_label,
            windows,
            sparkline: Vec::new(),
            allowance_history: Vec::new(),
            top_attribution: None,
        },
        last_attempt: None,
        reset_tokens,
        quota_model: None,
        credit_balances: Vec::new(),
    }))
}

fn gemini_cache_attribution(
    parsed: GeminiUsageCache,
) -> (NonEmptyLabel, Option<AttributionSummary>) {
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
        .unwrap_or_else(|| static_label(ProviderId::GoogleUltra.display_name()));
    (plan_label, top_attribution)
}

fn build_gemini_cache_snapshot(
    detected_path: Option<String>,
    parsed: GeminiUsageCache,
    observed_at: Option<u64>,
    now_secs: u64,
) -> ProviderSnapshot {
    if observed_at.is_some_and(|ts| is_telemetry_stale_or_future(ts, now_secs)) {
        let msg = "Cached telemetry in ~/.gemini/usage_cache.json is stale (>7d) or ahead of clock";
        return make_degraded(ProviderId::GoogleUltra, detected_path, msg)
            .with_last_attempt(Some(make_stale_attempt(now_secs, msg)));
    }

    if parsed.five_hour_used_pct.is_none() && parsed.seven_day_used_pct.is_none() {
        return make_degraded(
            ProviderId::GoogleUltra,
            detected_path,
            "~/.gemini/usage_cache.json missing quota percentage fields",
        );
    }

    let mut windows = Vec::new();
    let mut dropped_expired = 0usize;
    let mut push_cache_win = |kind: WindowKind,
                              dur: WindowDuration,
                              pct_opt: Option<f64>,
                              elapsed_opt: Option<f64>,
                              reset_iso: Option<&str>| {
        if let Some(pct) = pct_opt {
            let raw_used = Ratio::clamped(pct / 100.0).unwrap_or(Ratio::ZERO);
            let explicit_elapsed = elapsed_opt.and_then(|r| Ratio::clamped(r).ok());
            let reset_ts = reset_iso.and_then(parse_rfc3339_unix).filter(|&ts| ts > 0);
            let resolved = resolve_window_with_anchor(
                raw_used,
                reset_ts,
                explicit_elapsed,
                dur,
                observed_at,
                now_secs,
            );
            if resolved.unobserved_since_reset {
                dropped_expired += 1;
                return;
            }
            windows.push(
                make_quota_window(
                    kind,
                    Some(static_label("Gemini")),
                    resolved.used,
                    resolved.elapsed,
                    dur,
                    observed_at,
                    None,
                    None,
                )
                .with_resets_at(resolved.anchored_reset),
            );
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

    if windows.is_empty() && dropped_expired > 0 {
        let msg = "Cached Gemini quota windows reset since last observation — refresh telemetry";
        return make_degraded(ProviderId::GoogleUltra, detected_path, msg)
            .with_last_attempt(Some(make_stale_attempt(now_secs, msg)));
    }

    let reset_tokens = parsed
        .banked_resets
        .as_ref()
        .and_then(|v| crate::cache::parse_google_banked_resets_value(v, now_secs));
    let (plan_label, top_attribution) = gemini_cache_attribution(parsed);
    let last_attempt = (dropped_expired > 0).then(|| {
        make_stale_attempt(
            now_secs,
            "Shorter Gemini window reset since last cached observation",
        )
    });

    ProviderSnapshot {
        id: ProviderId::GoogleUltra,
        display_name: static_label(ProviderId::GoogleUltra.display_name()),
        short_code: static_label(ProviderId::GoogleUltra.short_code()),
        account_label: None,
        account_active: None,
        source_health: SourceHealth::SnapshotCache,
        detected_path,
        state: ProviderState::Active {
            plan_label,
            windows,
            sparkline: Vec::new(),
            allowance_history: Vec::new(),
            top_attribution,
        },
        last_attempt,
        reset_tokens,
        quota_model: None,
        credit_balances: Vec::new(),
    }
}

/// Probes Google AI via `agy usage --json`, falling back to usage cache.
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
    let mut cli_err: Option<(RefreshAttemptKind, String)> = None;

    match cmd.run("agy", &["usage", "--json"], AGY_TIMEOUT_MS) {
        Ok(out) if out.exit_code == 0 => {
            let now_secs = clock.now_unix_secs();
            match parse_agy_usage_json(&out.stdout, detected_path.clone(), now_secs) {
                Ok(Some(snapshot)) => return snapshot,
                Ok(None) => {
                    cli_err = Some((
                        RefreshAttemptKind::TransientError,
                        "`agy usage --json` returned zero enabled quota buckets".into(),
                    ));
                }
                Err(reason) => {
                    let safe_reason = crate::cache::sanitize_cli_diagnostic(&reason);
                    tracing::warn!(provider = "google-ultra", reason = %safe_reason, "live agy usage failed");
                    cli_err = Some((RefreshAttemptKind::TransientError, safe_reason));
                }
            }
        }
        Ok(out) => {
            let (kind, reason) = crate::cache::classify_cli_exit_failure(
                "agy usage --json",
                out.exit_code,
                &out.stdout,
                &out.stderr,
            );
            tracing::warn!(provider = "google-ultra", %reason, "live agy usage exited non-zero");
            cli_err = Some((kind, reason));
        }
        Err(CommandError::NotFound(_)) => {}
        Err(err) => {
            let safe_err = crate::cache::sanitize_cli_diagnostic(&err.to_string());
            tracing::warn!(provider = "google-ultra", error = %safe_err, "live agy invocation failed");
            cli_err = Some((RefreshAttemptKind::TransientError, safe_err));
        }
    }

    if exists
        && let Some(snap) = load_gemini_local_cache(
            fs,
            &gemini_dir,
            detected_path.clone(),
            cli_err.as_ref().map(|(kind, msg)| (*kind, msg.as_str())),
            clock,
        )
    {
        return snap;
    }

    finalize_gemini_fallback(detected_path, exists, cli_err, cache, clock)
}

fn load_gemini_local_cache(
    fs: &dyn FileSystem,
    gemini_dir: &str,
    detected_path: Option<String>,
    cli_err: Option<(RefreshAttemptKind, &str)>,
    clock: &dyn Clock,
) -> Option<ProviderSnapshot> {
    let local_cache_path = join_path(gemini_dir, &["usage_cache.json"]);
    let now_secs = clock.now_unix_secs();
    let mut snap = match fs.read_to_string(&local_cache_path) {
        Ok(raw) => match serde_json::from_str::<GeminiUsageCache>(&raw) {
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
        },
        Err(FsError::NotFound(_)) => return None,
        Err(err) => make_degraded(ProviderId::GoogleUltra, detected_path, &err.to_string()),
    };
    if let Some((kind, reason)) = cli_err {
        snap.last_attempt = Some(make_attempt_failure(kind, now_secs, reason));
    }
    Some(snap)
}

fn finalize_gemini_fallback(
    detected_path: Option<String>,
    exists: bool,
    cli_err: Option<(RefreshAttemptKind, String)>,
    cache: &CacheLoad,
    clock: &dyn Clock,
) -> ProviderSnapshot {
    if let Some(mut cached) = resolve_cache_fallback(
        ProviderId::GoogleUltra,
        cache,
        detected_path.as_deref(),
        clock,
    ) {
        if let Some((kind, reason)) = &cli_err {
            cached.last_attempt = Some(make_attempt_failure(*kind, clock.now_unix_secs(), reason));
        }
        return cached;
    }

    if let Some((kind, reason)) = cli_err {
        return make_degraded(ProviderId::GoogleUltra, detected_path, &reason).with_last_attempt(
            Some(make_attempt_failure(kind, clock.now_unix_secs(), &reason)),
        );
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

#[cfg(test)]
mod tests {
    use super::parse_agy_usage_json;
    use pace_core::{ProviderState, WindowKind};

    #[test]
    fn agy_usage_sorts_short_window_before_weekly_per_pool_and_omits_fake_sparkline()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_381_600;
        let raw = r#"{
          "status": "SUCCESS",
          "command": {
            "data": {
              "groups": [
                {
                  "name": "Gemini Models",
                  "buckets": [
                    {"window": "weekly", "remaining_fraction": 0.46, "reset_time": "2026-12-21T02:45:26Z"},
                    {"window": "5h", "remaining_fraction": 0.59, "reset_time": "2026-12-16T02:11:50Z"}
                  ]
                },
                {
                  "name": "Claude and GPT models",
                  "buckets": [
                    {"window": "weekly", "remaining_fraction": 0.0, "reset_time": "2026-12-20T08:13:39Z"},
                    {"window": "5h", "disabled": true, "remaining_fraction": 1.0}
                  ]
                }
              ]
            }
          }
        }"#;
        let Some(snap) = parse_agy_usage_json(raw, None, now)? else {
            return Err("expected active agy snapshot".into());
        };
        let ProviderState::Active {
            windows, sparkline, ..
        } = snap.state
        else {
            return Err("expected Active state".into());
        };
        assert_eq!(sparkline, Vec::<u8>::new());
        assert_eq!(windows.len(), 3);
        assert_eq!(windows[0].kind, WindowKind::Rolling5h);
        assert_eq!(
            windows[0]
                .pool_label
                .as_ref()
                .map(pace_core::NonEmptyLabel::as_str),
            Some("Gemini")
        );
        assert_eq!(windows[1].kind, WindowKind::Weekly7d);
        assert_eq!(
            windows[1]
                .pool_label
                .as_ref()
                .map(pace_core::NonEmptyLabel::as_str),
            Some("Gemini")
        );
        assert_eq!(windows[2].kind, WindowKind::Weekly7d);
        assert_eq!(
            windows[2]
                .pool_label
                .as_ref()
                .map(pace_core::NonEmptyLabel::as_str),
            Some("Claude & GPT")
        );
        Ok(())
    }

    #[test]
    fn agy_failure_with_local_usage_cache_preserves_transient_error()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::RealFileSystem;
        use crate::cache::CacheLoad;
        use pace_core::{
            CommandError, CommandOutput, CommandRunner, RefreshAttemptKind, VirtualClock,
        };
        use std::fs;
        use tempfile::TempDir;

        struct FailingCmd;
        impl CommandRunner for FailingCmd {
            fn run(
                &self,
                _program: &str,
                _args: &[&str],
                _timeout_ms: u64,
            ) -> Result<CommandOutput, CommandError> {
                Err(CommandError::TimedOut {
                    program: "agy".to_owned(),
                    timeout_ms: 10_000,
                })
            }
        }

        let now = 1_797_381_600;
        let tmp = TempDir::new()?;
        let gemini_dir = tmp.path().join(".gemini");
        fs::create_dir_all(&gemini_dir)?;
        fs::write(
            gemini_dir.join("usage_cache.json"),
            format!(
                r#"{{"plan_label":"Google AI Ultra","observed_at_unix":{now},"five_hour_used_pct":25.0,"five_hour_elapsed_ratio":0.50}}"#
            ),
        )?;
        let snap = super::probe_with_cache(
            &RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned()),
            &FailingCmd,
            &VirtualClock::new(now),
            &CacheLoad::Missing,
        );
        assert!(matches!(snap.state, ProviderState::Active { .. }));
        assert_eq!(
            snap.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::TransientError)
        );
        Ok(())
    }

    #[test]
    fn agy_redacts_secrets_and_preserves_cli_err_on_corrupt_or_unreadable_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::RealFileSystem;
        use crate::cache::CacheLoad;
        use pace_core::{
            CommandError, CommandOutput, CommandRunner, RefreshAttemptKind, VirtualClock,
        };
        use std::fs;
        use tempfile::TempDir;

        struct SecretErrCmd;
        impl CommandRunner for SecretErrCmd {
            fn run(
                &self,
                _program: &str,
                _args: &[&str],
                _timeout_ms: u64,
            ) -> Result<CommandOutput, CommandError> {
                Ok(CommandOutput {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: "x-goog-api-key: AIzaSyTestKey1234567890abcdef https://example.test/?key=AIzaSyQueryKey1234567890 ya29.a0AfB_test_oauth_token_1234".to_owned(),
                })
            }
        }

        let now = 1_797_381_600;
        let tmp = TempDir::new()?;
        let gemini_dir = tmp.path().join(".gemini");
        fs::create_dir_all(&gemini_dir)?;
        // Malformed JSON cache still degrades with cache reason while keeping redacted agy failure.
        fs::write(gemini_dir.join("usage_cache.json"), "{not-json")?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let corrupt = super::probe_with_cache(
            &fs_handle,
            &SecretErrCmd,
            &VirtualClock::new(now),
            &CacheLoad::Missing,
        );
        let ProviderState::Degraded { reason } = &corrupt.state else {
            return Err("expected Degraded on malformed usage_cache.json".into());
        };
        assert!(
            reason
                .as_str()
                .contains("Invalid ~/.gemini/usage_cache.json")
        );
        let att = corrupt.last_attempt.ok_or("expected TransientError")?;
        assert_eq!(att.kind, RefreshAttemptKind::TransientError);
        let detail = att.detail.ok_or("expected detail")?.to_string();
        assert!(
            !detail.contains("AIzaSyTestKey1234567890abcdef"),
            "{detail}"
        );
        assert!(!detail.contains("AIzaSyQueryKey1234567890"), "{detail}");
        assert!(
            !detail.contains("ya29.a0AfB_test_oauth_token_1234"),
            "{detail}"
        );
        assert_eq!(detail, "`agy usage --json` exited with status 1");

        // Directory at usage_cache.json triggers read error; cli_err must still survive.
        fs::remove_file(gemini_dir.join("usage_cache.json"))?;
        fs::create_dir(gemini_dir.join("usage_cache.json"))?;
        let unreadable = super::probe_with_cache(
            &fs_handle,
            &SecretErrCmd,
            &VirtualClock::new(now),
            &CacheLoad::Missing,
        );
        assert!(matches!(unreadable.state, ProviderState::Degraded { .. }));
        assert_eq!(
            unreadable.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::TransientError)
        );
        Ok(())
    }

    #[test]
    fn agy_preserves_auth_expired_and_rate_limited_attempt_kinds()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::RealFileSystem;
        use crate::cache::{CacheLoad, UsageCacheFile};
        use pace_core::{
            CommandError, CommandOutput, CommandRunner, RefreshAttemptKind, VirtualClock,
        };
        use tempfile::TempDir;

        struct ErrCmd(&'static str);
        impl CommandRunner for ErrCmd {
            fn run(
                &self,
                _program: &str,
                _args: &[&str],
                _timeout_ms: u64,
            ) -> Result<CommandOutput, CommandError> {
                Ok(CommandOutput {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: self.0.to_owned(),
                })
            }
        }

        let now = 1_797_381_600;
        let tmp = TempDir::new()?;
        let cache_json = format!(
            r#"{{"providers":{{"google-ultra":{{"plan_label":"Google AI Ultra","observed_at_unix":{now},"windows":[{{"kind":"weekly_7d","used_ratio":0.25,"resets_at_unix":{}}}]}}}}}}"#,
            now + 200_000
        );
        let parsed: UsageCacheFile = serde_json::from_str(&cache_json)?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let auth_snap = super::probe_with_cache(
            &fs_handle,
            &ErrCmd("unauthorized"),
            &VirtualClock::new(now),
            &CacheLoad::Loaded(parsed.clone()),
        );
        assert_eq!(
            auth_snap.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::AuthExpired)
        );
        let rate_snap = super::probe_with_cache(
            &fs_handle,
            &ErrCmd("HTTP 429 too many requests"),
            &VirtualClock::new(now),
            &CacheLoad::Loaded(parsed),
        );
        assert_eq!(
            rate_snap.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::RateLimited)
        );
        Ok(())
    }

    #[test]
    fn agy_usage_and_cache_parse_banked_resets_leniently() -> Result<(), Box<dyn std::error::Error>>
    {
        let now = 1_797_381_600_u64;
        let payload = serde_json::json!({
            "status": "SUCCESS",
            "command": {
                "data": {
                    "groups": [{
                        "name": "Gemini Models",
                        "buckets": [{ "window": "5h", "remaining_fraction": 0.4, "reset_time": "2026-12-23T00:00:00Z" }]
                    }],
                    "banked_resets": [{
                        "reset_id": "opaque-agy-id",
                        "display_label": "Bonus reset",
                        "expire_time": { "seconds": now + 3_600 },
                        "claimable": true,
                        "remaining_count": 1
                    }]
                }
            }
        })
        .to_string();
        let snap = super::parse_agy_usage_json(&payload, None, now)?.ok_or("expected snapshot")?;
        let rt = snap.reset_tokens.as_ref().ok_or("expected reset_tokens")?;
        assert_eq!(rt.available_count, 1);
        assert!(rt.usable_now);
        assert!(!serde_json::to_string(&snap)?.contains("opaque-agy-id"));

        let bad_payload = serde_json::json!({
            "status": "SUCCESS",
            "command": {
                "data": {
                    "groups": [{
                        "name": "Gemini Models",
                        "buckets": [{ "window": "5h", "remaining_fraction": 0.4, "reset_time": "2026-12-23T00:00:00Z" }]
                    }],
                    "banked_resets": { "unexpected": "shape" }
                }
            }
        })
        .to_string();
        let bad_snap =
            super::parse_agy_usage_json(&bad_payload, None, now)?.ok_or("expected snapshot")?;
        assert!(matches!(bad_snap.state, ProviderState::Active { .. }));
        assert!(bad_snap.reset_tokens.is_none());

        let cache_entry: super::GeminiUsageCache = serde_json::from_value(serde_json::json!({
            "five_hour_used_pct": 20.0,
            "five_hour_elapsed_ratio": 0.5,
            "banked_resets": { "total_remaining": 1, "claimable_count": 0 }
        }))?;
        let cache_snap = super::build_gemini_cache_snapshot(None, cache_entry, Some(now), now);
        let crt = cache_snap
            .reset_tokens
            .ok_or("expected cached reset_tokens")?;
        assert_eq!(crt.available_count, 1);
        assert!(!crt.usable_now);
        assert!(crt.requires_limit);
        Ok(())
    }

    #[test]
    fn agy_usage_and_cache_use_neutral_google_ai_fallback_and_preserve_reported_tier()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_650_000_u64;
        let payload = |plan_field: &str| {
            format!(
                r#"{{"status":"SUCCESS","command":{{"data":{{{plan_field}"groups":[{{"name":"Gemini Models","buckets":[{{"window":"5h","remaining_fraction":0.75,"reset_time":"2026-12-20T00:00:00Z"}}]}}]}}}}}}"#
            )
        };
        let extract_plan = |snap: pace_core::ProviderSnapshot| match snap.state {
            ProviderState::Active { plan_label, .. } => Ok(plan_label.as_str().to_owned()),
            other => Err(format!("expected Active state, got {other:?}")),
        };
        let neutral = super::parse_agy_usage_json(&payload(""), None, now)?
            .ok_or("expected neutral snapshot")?;
        assert_eq!(extract_plan(neutral)?, "Google AI");

        let pro = super::parse_agy_usage_json(&payload(r#""plan":"Pro","#), None, now)?
            .ok_or("expected pro snapshot")?;
        assert_eq!(extract_plan(pro)?, "Google AI Pro");

        let ultra =
            super::parse_agy_usage_json(&payload(r#""plan_label":"Google AI Ultra","#), None, now)?
                .ok_or("expected ultra snapshot")?;
        assert_eq!(extract_plan(ultra)?, "Google AI Ultra");

        let cache_entry: super::GeminiUsageCache = serde_json::from_value(serde_json::json!({
            "five_hour_used_pct": 10.0,
            "five_hour_elapsed_ratio": 0.4
        }))?;
        let cache_snap = super::build_gemini_cache_snapshot(None, cache_entry, Some(now), now);
        assert_eq!(extract_plan(cache_snap)?, "Google AI");
        Ok(())
    }

    #[test]
    fn agy_epoch_zero_reset_preserves_usage_and_unknown_group_is_not_claude_gpt()
    -> Result<(), Box<dyn std::error::Error>> {
        use pace_core::PaceStatus;

        let now = 1_797_650_000_u64;
        let raw = r#"{
          "status": "SUCCESS",
          "command": {
            "data": {
              "groups": [
                {
                  "name": "Veo Models",
                  "buckets": [
                    {"window": "5h", "remaining_fraction": 0.5, "reset_time": "1970-01-01T00:00:00Z"},
                    {"window": "weekly", "remaining_fraction": 0.0, "reset_time": "1970-01-01T00:00:00Z"}
                  ]
                },
                {
                  "name": "Frontier Pool",
                  "buckets": [
                    {"window": "5h", "remaining_fraction": 0.8}
                  ]
                },
                {
                  "name": "",
                  "buckets": [
                    {"window": "5h", "remaining_fraction": 0.9}
                  ]
                }
              ]
            }
          }
        }"#;
        let snap = parse_agy_usage_json(raw, None, now)?.ok_or("expected snapshot")?;
        let ProviderState::Active { windows, .. } = snap.state else {
            return Err("expected Active state".into());
        };
        assert_eq!(windows.len(), 4);
        assert_eq!(
            windows[0]
                .pool_label
                .as_ref()
                .map(pace_core::NonEmptyLabel::as_str),
            Some("Veo")
        );
        assert_eq!(windows[0].used.percent_rounded(), 50);
        assert!(windows[0].elapsed.is_none());
        assert!(windows[0].resets_at_unix_secs.is_none());
        assert_eq!(windows[0].pace, PaceStatus::Unknown);

        assert_eq!(windows[1].used.percent_rounded(), 100);
        assert!(windows[1].elapsed.is_none());
        assert_eq!(windows[1].pace, PaceStatus::Exhausted);

        assert_eq!(
            windows[2]
                .pool_label
                .as_ref()
                .map(pace_core::NonEmptyLabel::as_str),
            Some("Frontier Pool")
        );
        assert!(windows[3].pool_label.is_none());
        assert!(windows.iter().all(
            |w| w.pool_label.as_ref().map(pace_core::NonEmptyLabel::as_str) != Some("Claude & GPT")
        ));
        Ok(())
    }
}
