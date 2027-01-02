use crate::cache::{
    CacheLoad, join_path, make_attempt_failure, make_degraded, make_unconfigured,
    parse_rfc3339_unix, resolve_cache_fallback, resolve_used_and_elapsed, static_label,
};
use pace_core::{
    Clock, CommandError, CommandRunner, FileSystem, NonEmptyLabel, ProviderId, ProviderSnapshot,
    ProviderState, Ratio, RefreshAttemptKind, SourceHealth, WindowDuration, WindowKind,
    pacing::make_quota_window,
};
use serde::Deserialize;

const GROK_TIMEOUT_MS: u64 = 15_000;

#[derive(Debug, Deserialize)]
struct GrokUsageJson {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    plan: Option<String>,
    #[serde(default)]
    period: Option<String>,
    #[serde(default, alias = "usedPercent")]
    used_percent: Option<f64>,
    #[serde(default, alias = "usedFraction")]
    used_fraction: Option<f64>,
    #[serde(default, alias = "remainingFraction")]
    remaining_fraction: Option<f64>,
    #[serde(default, alias = "resetsAt")]
    resets_at: Option<String>,
    #[serde(default, alias = "resetsAtUnix")]
    resets_at_unix: Option<u64>,
    #[serde(
        default,
        alias = "resetTokens",
        alias = "reset_credits",
        alias = "resetCredits",
        alias = "banked_resets",
        alias = "bankedResets"
    )]
    reset_tokens: Option<serde_json::Value>,
}

fn parse_grok_usage(
    raw: &str,
    detected_path: Option<String>,
    now_secs: u64,
) -> Result<ProviderSnapshot, String> {
    let parsed: GrokUsageJson = serde_json::from_str(raw)
        .map_err(|err| format!("Invalid `grok usage --json` output: {err}"))?;
    if let Some(status) = parsed.status.as_deref()
        && !status.eq_ignore_ascii_case("ok")
        && !status.eq_ignore_ascii_case("success")
    {
        return Err(format!("`grok usage --json` returned status `{status}`"));
    }
    let used_ratio_val = parsed
        .used_fraction
        .or_else(|| parsed.used_percent.map(|p| p / 100.0))
        .or_else(|| parsed.remaining_fraction.map(|r| 1.0 - r))
        .ok_or_else(|| "`grok usage --json` missing quota ratio field".to_owned())?;
    let raw_used = Ratio::clamped(used_ratio_val)
        .map_err(|err| format!("Invalid `grok usage --json` ratio: {err}"))?;

    let (kind, duration) = match parsed
        .period
        .as_deref()
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("5h" | "five_hour" | "rolling_5h") => {
            (WindowKind::Rolling5h, WindowDuration::ROLLING_5H)
        }
        _ => (WindowKind::Weekly7d, WindowDuration::WEEKLY_7D),
    };

    let resets_ts = parsed
        .resets_at_unix
        .or_else(|| parsed.resets_at.as_deref().and_then(parse_rfc3339_unix));
    let (used, elapsed) = resolve_used_and_elapsed(raw_used, resets_ts, None, duration, now_secs);
    let plan_label = parsed
        .plan
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| {
            let normalized = if s.to_ascii_lowercase().contains("grok") {
                s.to_owned()
            } else {
                format!("Grok {s}")
            };
            NonEmptyLabel::new(normalized).ok()
        })
        .unwrap_or_else(|| static_label(ProviderId::GrokUltra.display_name()));

    let reset_tokens = parsed
        .reset_tokens
        .as_ref()
        .and_then(|v| crate::cache::parse_grok_reset_tokens_value(v, now_secs));

    Ok(ProviderSnapshot {
        id: ProviderId::GrokUltra,
        display_name: static_label(ProviderId::GrokUltra.display_name()),
        short_code: static_label(ProviderId::GrokUltra.short_code()),
        account_label: None,
        account_active: None,
        source_health: SourceHealth::LiveLocal,
        detected_path,
        state: ProviderState::Active {
            plan_label,
            windows: vec![
                make_quota_window(
                    kind,
                    None,
                    used,
                    elapsed,
                    duration,
                    Some(now_secs),
                    None,
                    None,
                )
                .with_resets_at(resets_ts.filter(|&ts| elapsed.is_some() && ts > now_secs)),
            ],
            sparkline: Vec::new(),
            allowance_history: Vec::new(),
            top_attribution: None,
        },
        last_attempt: None,
        reset_tokens,
        quota_model: None,
        credit_balances: Vec::new(),
    })
}

/// Probes Grok via `grok usage --json`, falling back to `usage.json`.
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

    let mut cli_hint: Option<String> = None;
    let mut cli_err: Option<(RefreshAttemptKind, String)> = None;
    match cmd.run("grok", &["usage", "--json"], GROK_TIMEOUT_MS) {
        Ok(out) if out.exit_code == 0 => {
            let now_secs = clock.now_unix_secs();
            match parse_grok_usage(&out.stdout, detected_path.clone(), now_secs) {
                Ok(snapshot) => return snapshot,
                Err(reason) => {
                    let safe_reason = crate::cache::sanitize_cli_diagnostic(&reason);
                    tracing::warn!(provider = "grok-ultra", reason = %safe_reason, "live grok usage parse failed");
                    cli_err = Some((RefreshAttemptKind::TransientError, safe_reason));
                }
            }
        }
        Ok(out) => {
            if out.stderr.contains("Not signed in") || out.stdout.contains("Not signed in") {
                cli_hint = Some(
                    "Grok CLI detected; run `grok login` or add grok_ultra to usage.json"
                        .to_owned(),
                );
            } else {
                let (kind, reason) = crate::cache::classify_cli_exit_failure(
                    "grok usage --json",
                    out.exit_code,
                    &out.stdout,
                    &out.stderr,
                );
                tracing::warn!(provider = "grok-ultra", %reason, "live grok usage exited non-zero");
                cli_err = Some((kind, reason));
            }
        }
        Err(CommandError::NotFound(_)) => {}
        Err(err) => {
            let safe_err = crate::cache::sanitize_cli_diagnostic(&err.to_string());
            tracing::warn!(provider = "grok-ultra", error = %safe_err, "live grok invocation failed");
            cli_err = Some((RefreshAttemptKind::TransientError, safe_err));
        }
    }

    if let Some(mut cached) = resolve_cache_fallback(
        ProviderId::GrokUltra,
        cache,
        detected_path.as_deref(),
        clock,
    ) {
        if let Some((kind, reason)) = &cli_err {
            cached.last_attempt = Some(make_attempt_failure(*kind, clock.now_unix_secs(), reason));
        } else if let Some(hint) = &cli_hint {
            cached.last_attempt = Some(make_attempt_failure(
                RefreshAttemptKind::AuthExpired,
                clock.now_unix_secs(),
                hint,
            ));
        }
        return cached;
    }

    if let Some((kind, reason)) = cli_err {
        return make_degraded(ProviderId::GrokUltra, detected_path, &reason).with_last_attempt(
            Some(make_attempt_failure(kind, clock.now_unix_secs(), &reason)),
        );
    }

    if let Some(hint) = cli_hint {
        let now_secs = clock.now_unix_secs();
        return make_unconfigured(
            ProviderId::GrokUltra,
            SourceHealth::DetectedNoApi,
            detected_path,
            &hint,
        )
        .with_last_attempt(Some(make_attempt_failure(
            RefreshAttemptKind::AuthExpired,
            now_secs,
            &hint,
        )));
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

#[cfg(test)]
mod tests {
    use super::parse_grok_usage;
    use pace_core::{ProviderState, WindowKind};

    #[test]
    fn parses_real_camel_case_grok_usage_payload() -> Result<(), String> {
        let raw = r#"{"status":"ok","plan":"Ultra","period":"weekly","usedPercent":26.96272226735265,"resetsAt":"2026-12-20T03:03:56Z","payAsYouGo":{"mode":"limited","usedCents":0,"limitCents":2000},"partialFailure":null}"#;
        let now = 1_797_298_537;
        let snap = parse_grok_usage(raw, Some("/Users/user/.grok".to_owned()), now)?;
        match snap.state {
            ProviderState::Active {
                plan_label,
                windows,
                ..
            } => {
                assert_eq!(plan_label.as_str(), "Grok Ultra");
                assert_eq!(windows.len(), 1);
                assert_eq!(windows[0].kind, WindowKind::Weekly7d);
                assert_eq!(windows[0].used.percent_rounded(), 27);
                assert!(windows[0].elapsed.is_some());
                assert!(windows[0].resets_in_secs.is_some());
            }
            other => return Err(format!("expected Active state, got {other:?}")),
        }
        Ok(())
    }

    #[test]
    fn parses_snake_case_5h_and_rejects_error_status() -> Result<(), String> {
        let five_h = r#"{"status":"SUCCESS","plan":"Grok Pro","period":"5h","used_percent":12.5,"resets_at_unix":1797305737}"#;
        let snap = parse_grok_usage(five_h, None, 1_797_298_537)?;
        match snap.state {
            ProviderState::Active {
                plan_label,
                windows,
                ..
            } => {
                assert_eq!(plan_label.as_str(), "Grok Pro");
                assert_eq!(windows[0].kind, WindowKind::Rolling5h);
            }
            other => return Err(format!("expected Active state, got {other:?}")),
        }

        let err = parse_grok_usage(
            r#"{"status":"error","usedPercent":10}"#,
            None,
            1_797_298_537,
        );
        assert!(err.is_err());
        Ok(())
    }

    #[test]
    fn grok_failure_with_usage_cache_preserves_transient_error()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::RealFileSystem;
        use crate::cache::{CacheLoad, UsageCacheFile};
        use pace_core::{
            CommandError, CommandOutput, CommandRunner, RefreshAttemptKind, VirtualClock,
        };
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
                    program: "grok".to_owned(),
                    timeout_ms: 15_000,
                })
            }
        }

        let now = 1_797_298_537;
        let tmp = TempDir::new()?;
        let cache_json = format!(
            r#"{{"providers":{{"grok-ultra":{{"plan_label":"Grok Ultra","observed_at_unix":{now},"windows":[{{"kind":"weekly_7d","used_ratio":0.25,"resets_at_unix":{}}}]}}}}}}"#,
            now + 200_000
        );
        let parsed: UsageCacheFile = serde_json::from_str(&cache_json)?;
        let snap = super::probe_with_cache(
            &RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned()),
            &FailingCmd,
            &VirtualClock::new(now),
            &CacheLoad::Loaded(parsed),
        );
        assert!(matches!(snap.state, ProviderState::Active { .. }));
        assert_eq!(
            snap.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::TransientError)
        );
        Ok(())
    }

    #[test]
    fn grok_redacts_secrets_in_degraded_and_transient_error()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::RealFileSystem;
        use crate::cache::CacheLoad;
        use pace_core::{
            CommandError, CommandOutput, CommandRunner, RefreshAttemptKind, VirtualClock,
        };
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
                    stderr: "xai-TestSecretKey1234567890 x-xai-api-key: xai-HeaderSecret1234567890 ya29.a0AfB_test_oauth_token_1234".to_owned(),
                })
            }
        }

        let now = 1_797_298_537;
        let tmp = TempDir::new()?;
        let snap = super::probe_with_cache(
            &RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned()),
            &SecretErrCmd,
            &VirtualClock::new(now),
            &CacheLoad::Missing,
        );
        let ProviderState::Degraded { reason } = &snap.state else {
            return Err("expected Degraded".into());
        };
        assert!(
            !reason.as_str().contains("xai-TestSecretKey1234567890"),
            "{reason}"
        );
        assert!(
            !reason.as_str().contains("xai-HeaderSecret1234567890"),
            "{reason}"
        );
        assert!(
            !reason.as_str().contains("ya29.a0AfB_test_oauth_token_1234"),
            "{reason}"
        );
        assert_eq!(reason.as_str(), "`grok usage --json` exited with status 1");
        let att = snap.last_attempt.ok_or("expected TransientError")?;
        assert_eq!(att.kind, RefreshAttemptKind::TransientError);
        let detail = att.detail.ok_or("expected detail")?.to_string();
        assert_eq!(detail, "`grok usage --json` exited with status 1");
        Ok(())
    }

    #[test]
    fn grok_preserves_auth_expired_and_rate_limited_attempt_kinds()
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

        let now = 1_797_298_537;
        let tmp = TempDir::new()?;
        let cache_json = format!(
            r#"{{"providers":{{"grok-ultra":{{"plan_label":"Grok Ultra","observed_at_unix":{now},"windows":[{{"kind":"weekly_7d","used_ratio":0.25,"resets_at_unix":{}}}]}}}}}}"#,
            now + 200_000
        );
        let parsed: UsageCacheFile = serde_json::from_str(&cache_json)?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let auth_snap = super::probe_with_cache(
            &fs_handle,
            &ErrCmd("HTTP 401 unauthorized"),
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
            &CacheLoad::Loaded(parsed.clone()),
        );
        assert_eq!(
            rate_snap.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::RateLimited)
        );
        let not_signed_in_cached = super::probe_with_cache(
            &fs_handle,
            &ErrCmd("Not signed in"),
            &VirtualClock::new(now),
            &CacheLoad::Loaded(parsed),
        );
        assert!(matches!(
            not_signed_in_cached.state,
            ProviderState::Active { .. }
        ));
        assert_eq!(
            not_signed_in_cached.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::AuthExpired)
        );
        let not_signed_in_unconf = super::probe_with_cache(
            &fs_handle,
            &ErrCmd("Not signed in"),
            &VirtualClock::new(now),
            &CacheLoad::Missing,
        );
        assert!(matches!(
            not_signed_in_unconf.state,
            ProviderState::Unconfigured { .. }
        ));
        assert_eq!(
            not_signed_in_unconf.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::AuthExpired)
        );
        Ok(())
    }

    #[test]
    fn grok_usage_parses_optional_reset_tokens_leniently() -> Result<(), Box<dyn std::error::Error>>
    {
        let now = 1_797_381_600_u64;
        let payload = serde_json::json!({
            "status": "ok",
            "plan": "Super",
            "period": "weekly",
            "usedPercent": 80.0,
            "resetsAtUnix": now + 86_400,
            "resetTokens": [{
                "id": "opaque-grok-tok",
                "status": "available",
                "expires_at": now + 3_600,
                "label": "Weekly reset"
            }]
        })
        .to_string();
        let snap = super::parse_grok_usage(&payload, None, now)?;
        let rt = snap.reset_tokens.as_ref().ok_or("expected reset_tokens")?;
        assert_eq!(rt.available_count, 1);
        assert!(rt.usable_now);
        assert!(!serde_json::to_string(&snap)?.contains("opaque-grok-tok"));

        let bad_payload = serde_json::json!({
            "status": "ok",
            "period": "weekly",
            "usedPercent": 45.0,
            "resetsAtUnix": now + 86_400,
            "resetTokens": { "unexpected": true }
        })
        .to_string();
        let bad_snap = super::parse_grok_usage(&bad_payload, None, now)?;
        assert!(matches!(bad_snap.state, ProviderState::Active { .. }));
        assert!(bad_snap.reset_tokens.is_none());
        Ok(())
    }

    #[test]
    fn grok_usage_falls_back_to_neutral_grok_and_preserves_reported_plan() -> Result<(), String> {
        let now = 1_797_650_000_u64;
        let check = |plan_json: &str, expected: &str| -> Result<(), String> {
            let raw = format!(
                r#"{{"status":"ok",{plan_json}"period":"weekly","usedPercent":25.0,"resetsAtUnix":{}}}"#,
                now + 86_400
            );
            let snap = parse_grok_usage(&raw, None, now)?;
            match snap.state {
                ProviderState::Active { plan_label, .. } => {
                    assert_eq!(plan_label.as_str(), expected);
                    Ok(())
                }
                other => Err(format!("expected Active state, got {other:?}")),
            }
        };
        check("", "Grok")?;
        check(r#""plan":"Pro","#, "Grok Pro")?;
        check(r#""plan":"SuperGrok","#, "SuperGrok")?;
        Ok(())
    }
}
