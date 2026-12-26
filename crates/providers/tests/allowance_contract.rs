use pace_core::{
    Clock, CommandError, CommandOutput, CommandRunner, FileSystem, FsError, ProviderId,
    ProviderSnapshot, ProviderState, RefreshAttemptKind, SourceHealth, VirtualClock, WindowKind,
    pacing::evaluate_pace,
};
use pace_providers::{
    AMBIENT_STALE_MAX_AGE_SECS, AMBIENT_WARM_TTL_SECS, AmbientCacheOutcome,
    BACKGROUND_REFRESH_COOLDOWN_SECS, RECENT_LIVE_GRACE_SECS, RealFileSystem,
    preserve_recent_live_on_timeout, probe_all, probe_ambient_with, try_trigger_background_refresh,
};
use std::collections::BTreeMap;
use std::error::Error;
use std::sync::atomic::{AtomicUsize, Ordering};

const T0: u64 = 1_765_000_000;
const AGY_FIVE_HOUR_RESET: &str = "2025-12-06T07:46:40Z";
const AGY_WEEKLY_RESET: &str = "2025-12-10T05:46:40Z";
const AGY_SHORT_FIVE_HOUR_RESET: &str = "2025-12-06T05:48:40Z";
const AGY_SHORT_WEEKLY_RESET: &str = "2025-12-06T05:49:10Z";

struct MockClock {
    now_unix_secs: u64,
}

impl Clock for MockClock {
    fn now_unix_secs(&self) -> u64 {
        self.now_unix_secs
    }
}

struct MockFileSystem {
    home: String,
    dirs: BTreeMap<String, Vec<String>>,
    files: BTreeMap<String, (u64, String)>,
}

impl MockFileSystem {
    fn normalize(path: &str) -> String {
        path.replace('\\', "/")
    }

    fn with_live_providers(now_unix_secs: u64) -> Self {
        let home = "/home/tester".to_owned();
        let mut dirs = BTreeMap::new();
        for rel in [
            ".claude",
            ".gemini",
            ".codex",
            ".grok",
            ".copilot",
            ".cache",
            ".cache/pace",
        ] {
            dirs.insert(format!("{home}/{rel}"), Vec::new());
        }

        let five_hour_reset = T0 + 10_800;
        let seven_day_reset = T0 + 302_400;
        let statusline = format!(
            r#"{{"observed_at":{now_unix_secs},"rate_limits":{{"five_hour":{{"used_percentage":42.0,"resets_at":{five_hour_reset}}},"seven_day":{{"used_percentage":31.0,"resets_at":{seven_day_reset}}}}}}}"#
        );

        let mut files = BTreeMap::new();
        files.insert(
            format!("{home}/.cache/pace/claude-statusline.json"),
            (now_unix_secs, statusline),
        );

        Self { home, dirs, files }
    }
}

impl FileSystem for MockFileSystem {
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
            .map(|(_, content)| content.clone())
            .ok_or_else(|| FsError::NotFound(path.to_owned()))
    }

    fn read_head(&self, path: &str, max_bytes: usize) -> Result<String, FsError> {
        let content = self.read_to_string(path)?;
        if content.len() <= max_bytes {
            return Ok(content);
        }
        let end = content.floor_char_boundary(max_bytes);
        let slice = &content[..end];
        Ok(slice
            .rsplit_once('\n')
            .map_or_else(|| slice.to_owned(), |(head, _)| head.to_owned()))
    }

    fn read_bytes_bounded(&self, path: &str, max_bytes: usize) -> Result<(Vec<u8>, bool), FsError> {
        let content = self.read_to_string(path)?;
        let bytes = content.as_bytes();
        if bytes.len() <= max_bytes {
            return Ok((bytes.to_vec(), false));
        }
        Ok((bytes[..max_bytes].to_vec(), true))
    }

    fn read_tail(&self, path: &str, _max_bytes: usize) -> Result<String, FsError> {
        self.read_to_string(path)
    }

    fn read_tail_filtered(
        &self,
        path: &str,
        _max_scan_bytes: usize,
        needle: &str,
        _max_out_bytes: usize,
    ) -> Result<Vec<String>, FsError> {
        let content = self.read_to_string(path)?;
        Ok(content
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && line.contains(needle))
            .map(str::to_owned)
            .collect())
    }

    fn list_dir(&self, dir_path: &str) -> Result<Vec<String>, FsError> {
        self.dirs
            .get(&Self::normalize(dir_path))
            .cloned()
            .ok_or_else(|| FsError::NotFound(dir_path.to_owned()))
    }
}

fn agy_usage_json(five_hour_reset: &str, weekly_reset: &str) -> String {
    format!(
        r#"{{
            "status": "SUCCESS",
            "command": {{
                "data": {{
                    "groups": [
                        {{
                            "name": "Gemini Models",
                            "buckets": [
                                {{"window": "5h", "disabled": false, "remaining_fraction": 0.74, "reset_time": "{five_hour_reset}"}},
                                {{"window": "weekly", "disabled": false, "remaining_fraction": 0.58, "reset_time": "{weekly_reset}"}}
                            ]
                        }}
                    ]
                }}
            }}
        }}"#
    )
}

struct MockCommandRunner {
    agy_stdout: Option<String>,
}

impl MockCommandRunner {
    fn live() -> Self {
        Self::with_agy_resets(AGY_FIVE_HOUR_RESET, AGY_WEEKLY_RESET)
    }

    fn with_agy_resets(five_hour_reset: &str, weekly_reset: &str) -> Self {
        Self {
            agy_stdout: Some(agy_usage_json(five_hour_reset, weekly_reset)),
        }
    }

    const fn with_agy_timeout() -> Self {
        Self { agy_stdout: None }
    }
}

impl CommandRunner for MockCommandRunner {
    fn run(
        &self,
        program: &str,
        args: &[&str],
        timeout_ms: u64,
    ) -> Result<CommandOutput, CommandError> {
        match (program, args) {
            ("agy", ["usage", "--json"]) => {
                let Some(stdout) = self.agy_stdout.clone() else {
                    return Err(CommandError::TimedOut {
                        program: "agy".to_owned(),
                        timeout_ms,
                    });
                };
                Ok(CommandOutput {
                    exit_code: 0,
                    stderr: String::new(),
                    stdout,
                })
            }
            ("grok", ["usage", "--json"]) => Ok(CommandOutput {
                exit_code: 0,
                stderr: String::new(),
                stdout: format!(
                    r#"{{"plan":"Grok Ultra","used_percent":35.0,"resets_at_unix":{}}}"#,
                    T0 + 302_400
                ),
            }),
            ("gh", ["api", "copilot_internal/user"]) => Ok(CommandOutput {
                exit_code: 0,
                stderr: String::new(),
                stdout: r#"{
                    "copilot_plan": "individual",
                    "quota_reset_date_utc": "2026-01-01T00:00:00.000Z",
                    "quota_snapshots": {
                        "premium_interactions": {
                            "unlimited": false,
                            "has_quota": true,
                            "percent_remaining": 82.0,
                            "entitlement": 300,
                            "remaining": 246
                        }
                    }
                }"#
                .to_owned(),
            }),
            _ => Err(CommandError::NotFound(program.to_owned())),
        }
    }

    fn run_stdin_until(
        &self,
        program: &str,
        args: &[&str],
        _stdin_payload: &str,
        _stop_predicate: &dyn Fn(&str) -> bool,
        _timeout_ms: u64,
    ) -> Result<CommandOutput, CommandError> {
        if program == "codex" && args == ["app-server"] {
            let line = format!(
                r#"{{"id":2,"result":{{"rateLimits":{{"primary":{{"usedPercent":28,"windowDurationMins":300,"resetsAt":{}}},"secondary":{{"usedPercent":52,"windowDurationMins":10080,"resetsAt":{}}},"planType":"plus"}}}}}}"#,
                T0 + 7_200,
                T0 + 302_400
            );
            return Ok(CommandOutput {
                exit_code: 0,
                stderr: String::new(),
                stdout: format!("{line}\n"),
            });
        }
        Err(CommandError::NotFound(program.to_owned()))
    }
}

fn find_provider(
    providers: &[ProviderSnapshot],
    id: ProviderId,
) -> Result<&ProviderSnapshot, Box<dyn Error>> {
    providers
        .iter()
        .find(|p| p.id == id)
        .ok_or_else(|| format!("missing provider {id:?}").into())
}

fn assert_sibling_providers_live(providers: &[ProviderSnapshot]) -> Result<(), Box<dyn Error>> {
    for id in [
        ProviderId::ClaudePro,
        ProviderId::ChatGptPlus,
        ProviderId::GrokUltra,
        ProviderId::GitHubCopilot,
    ] {
        let provider = find_provider(providers, id)?;
        assert_eq!(
            provider.source_health,
            SourceHealth::LiveLocal,
            "sibling {id:?} must stay LiveLocal when agy times out"
        );
        assert!(
            provider.last_attempt.is_none(),
            "sibling {id:?} must not inherit a failed last_attempt"
        );
        let ProviderState::Active { windows, .. } = &provider.state else {
            return Err(format!("sibling {id:?} must stay Active when agy times out").into());
        };
        assert!(
            !windows.is_empty(),
            "sibling {id:?} must keep live quota windows"
        );
    }

    let opencode = find_provider(providers, ProviderId::OpenCodeGo)?;
    assert_eq!(opencode.source_health, SourceHealth::Missing);
    assert!(matches!(opencode.state, ProviderState::Unconfigured { .. }));
    Ok(())
}

#[test]
fn partial_timeout_within_grace_retains_google_ultra_as_snapshot_cache()
-> Result<(), Box<dyn Error>> {
    let fs_t0 = MockFileSystem::with_live_providers(T0);
    let clock_t0 = MockClock { now_unix_secs: T0 };
    let live_cmd = MockCommandRunner::live();

    let prior = probe_all(&fs_t0, &live_cmd, &clock_t0);
    assert_eq!(prior.active_count, 5);
    assert_eq!(prior.degraded_count, 0);
    assert_eq!(prior.total_providers, 6);

    let prior_google = find_provider(&prior.providers, ProviderId::GoogleUltra)?;
    assert_eq!(prior_google.source_health, SourceHealth::LiveLocal);
    let ProviderState::Active {
        windows: prior_windows,
        ..
    } = &prior_google.state
    else {
        return Err("expected live GoogleUltra windows at T0".into());
    };
    assert_eq!(prior_windows.len(), 2);
    let initial_rem = prior_windows[0]
        .resets_in_secs
        .ok_or("missing initial GoogleUltra reset countdown")?;
    let initial_elapsed = prior_windows[0]
        .elapsed
        .ok_or("missing initial GoogleUltra elapsed ratio")?;
    let initial_pace = prior_windows[0].pace;
    let initial_resets_at = prior_windows[0].resets_at_unix_secs;

    let t1 = T0 + 180;
    let fs_t1 = MockFileSystem::with_live_providers(t1);
    let clock_t1 = MockClock { now_unix_secs: t1 };
    let timeout_cmd = MockCommandRunner::with_agy_timeout();

    let raw_fresh = probe_all(&fs_t1, &timeout_cmd, &clock_t1);
    assert_eq!(raw_fresh.active_count, 4);
    assert_eq!(raw_fresh.degraded_count, 1);

    let merged =
        preserve_recent_live_on_timeout(Some(&prior), raw_fresh, t1, RECENT_LIVE_GRACE_SECS);
    assert_eq!(merged.active_count, 5);
    assert_eq!(merged.degraded_count, 0);
    assert_eq!(merged.total_providers, 6);
    assert_eq!(merged.captured_at_unix_secs, t1);

    let google = find_provider(&merged.providers, ProviderId::GoogleUltra)?;
    assert_eq!(google.source_health, SourceHealth::SnapshotCache);
    let attempt = google
        .last_attempt
        .as_ref()
        .ok_or("expected TransientError last_attempt on retained GoogleUltra")?;
    assert_eq!(attempt.kind, RefreshAttemptKind::TransientError);
    assert_eq!(attempt.attempted_at_unix_secs, t1);
    assert!(
        attempt
            .detail
            .as_ref()
            .is_some_and(|d| d.as_str().contains("timed out")),
        "expected timeout detail in last_attempt"
    );

    let ProviderState::Active { windows, .. } = &google.state else {
        return Err("expected GoogleUltra to remain Active within 600s grace".into());
    };
    assert_eq!(windows.len(), 2);
    for w in windows {
        assert_eq!(
            w.observed_at_unix_secs,
            Some(T0),
            "retained window must keep original observed_at_unix_secs"
        );
    }
    let advanced_rem = windows[0]
        .resets_in_secs
        .ok_or("missing advanced GoogleUltra reset countdown")?;
    let advanced_elapsed = windows[0]
        .elapsed
        .ok_or("missing advanced GoogleUltra elapsed ratio")?;
    assert!(
        advanced_rem.abs_diff(initial_rem - 180) <= 2,
        "expected resets_in_secs to advance by 180s (got {advanced_rem}, expected ~{})",
        initial_rem - 180
    );
    assert_eq!(windows[0].resets_at_unix_secs, initial_resets_at);
    assert!(
        advanced_elapsed > initial_elapsed,
        "expected elapsed to advance on retained window"
    );
    assert_ne!(windows[0].pace, initial_pace);
    assert_eq!(
        windows[0].pace,
        evaluate_pace(windows[0].used, advanced_elapsed, windows[0].window_secs)
    );

    assert_sibling_providers_live(&merged.providers)?;
    Ok(())
}

#[test]
fn partial_timeout_chained_retries_pin_observation_and_degrade_past_grace()
-> Result<(), Box<dyn Error>> {
    let fs_t0 = MockFileSystem::with_live_providers(T0);
    let clock_t0 = MockClock { now_unix_secs: T0 };
    let prior = probe_all(&fs_t0, &MockCommandRunner::live(), &clock_t0);
    let prior_google = find_provider(&prior.providers, ProviderId::GoogleUltra)?;
    let ProviderState::Active {
        windows: prior_windows,
        ..
    } = &prior_google.state
    else {
        return Err("expected live GoogleUltra windows at T0".into());
    };
    let initial_rem = prior_windows[0]
        .resets_in_secs
        .ok_or("missing initial GoogleUltra reset countdown")?;
    let initial_elapsed = prior_windows[0]
        .elapsed
        .ok_or("missing initial GoogleUltra elapsed ratio")?;
    let initial_resets_at = prior_windows[0].resets_at_unix_secs;
    let timeout_cmd = MockCommandRunner::with_agy_timeout();

    // First timeout within grace demotes GoogleUltra to SnapshotCache.
    let t1 = T0 + 180;
    let raw_t1 = probe_all(
        &MockFileSystem::with_live_providers(t1),
        &timeout_cmd,
        &MockClock { now_unix_secs: t1 },
    );
    let retry_1 = preserve_recent_live_on_timeout(Some(&prior), raw_t1, t1, RECENT_LIVE_GRACE_SECS);
    let g1 = find_provider(&retry_1.providers, ProviderId::GoogleUltra)?;
    assert_eq!(g1.source_health, SourceHealth::SnapshotCache);
    let ProviderState::Active { windows: w1, .. } = &g1.state else {
        return Err("expected GoogleUltra active on first retry".into());
    };
    let elapsed_1 = w1[0].elapsed.ok_or("missing elapsed on first retry")?;
    let pace_1 = w1[0].pace;
    assert!(elapsed_1 > initial_elapsed);

    // Second consecutive timeout feeds SnapshotCache back in without double-subtracting.
    let t2 = T0 + 400;
    let raw_t2 = probe_all(
        &MockFileSystem::with_live_providers(t2),
        &timeout_cmd,
        &MockClock { now_unix_secs: t2 },
    );
    let retry_2 =
        preserve_recent_live_on_timeout(Some(&retry_1), raw_t2, t2, RECENT_LIVE_GRACE_SECS);
    let g2 = find_provider(&retry_2.providers, ProviderId::GoogleUltra)?;
    assert_eq!(g2.source_health, SourceHealth::SnapshotCache);
    let attempt_2 = g2
        .last_attempt
        .as_ref()
        .ok_or("expected last_attempt on second retry")?;
    assert_eq!(attempt_2.kind, RefreshAttemptKind::TransientError);
    assert_eq!(attempt_2.attempted_at_unix_secs, t2);
    let ProviderState::Active { windows: w2, .. } = &g2.state else {
        return Err("expected GoogleUltra active on second retry".into());
    };
    for w in w2 {
        assert_eq!(w.observed_at_unix_secs, Some(T0));
    }
    let rem_2 = w2[0]
        .resets_in_secs
        .ok_or("missing resets_in_secs on second retry")?;
    let elapsed_2 = w2[0].elapsed.ok_or("missing elapsed on second retry")?;
    assert!(
        rem_2.abs_diff(initial_rem - 400) <= 2,
        "expected resets_in_secs anchored to T0 (got {rem_2}, expected ~{})",
        initial_rem - 400
    );
    assert_eq!(w2[0].resets_at_unix_secs, initial_resets_at);
    assert!(elapsed_2 > elapsed_1);
    assert_ne!(w2[0].pace, pace_1);
    assert_eq!(
        w2[0].pace,
        evaluate_pace(w2[0].used, elapsed_2, w2[0].window_secs)
    );
    assert_sibling_providers_live(&retry_2.providers)?;

    // Third timeout at T0 + 601 degrades even though it is 201s after the second retry.
    let t3 = T0 + RECENT_LIVE_GRACE_SECS + 1;
    let raw_t3 = probe_all(
        &MockFileSystem::with_live_providers(t3),
        &timeout_cmd,
        &MockClock { now_unix_secs: t3 },
    );
    let retry_3 =
        preserve_recent_live_on_timeout(Some(&retry_2), raw_t3, t3, RECENT_LIVE_GRACE_SECS);
    assert_eq!(retry_3.active_count, 4);
    assert_eq!(retry_3.degraded_count, 1);
    let g3 = find_provider(&retry_3.providers, ProviderId::GoogleUltra)?;
    assert_eq!(g3.source_health, SourceHealth::ParseError);
    assert!(matches!(g3.state, ProviderState::Degraded { .. }));
    let attempt_3 = g3
        .last_attempt
        .as_ref()
        .ok_or("expected last_attempt on third retry")?;
    assert_eq!(attempt_3.kind, RefreshAttemptKind::TransientError);
    assert_eq!(attempt_3.attempted_at_unix_secs, t3);
    assert_sibling_providers_live(&retry_3.providers)?;
    Ok(())
}

#[test]
fn partial_timeout_within_grace_handles_partial_and_full_window_expiry()
-> Result<(), Box<dyn Error>> {
    let fs_t0 = MockFileSystem::with_live_providers(T0);
    let clock_t0 = MockClock { now_unix_secs: T0 };
    let t1 = T0 + 180;
    let fs_t1 = MockFileSystem::with_live_providers(t1);
    let clock_t1 = MockClock { now_unix_secs: t1 };
    let timeout_cmd = MockCommandRunner::with_agy_timeout();

    // Partial window expiry within 600s grace drops the expired 5h window and keeps 7d.
    let partial_cmd =
        MockCommandRunner::with_agy_resets(AGY_SHORT_FIVE_HOUR_RESET, AGY_WEEKLY_RESET);
    let prior_partial = probe_all(&fs_t0, &partial_cmd, &clock_t0);
    let prior_google = find_provider(&prior_partial.providers, ProviderId::GoogleUltra)?;
    let ProviderState::Active {
        windows: prior_windows,
        ..
    } = &prior_google.state
    else {
        return Err("expected live GoogleUltra windows for partial expiry setup".into());
    };
    let weekly_before = prior_windows
        .iter()
        .find(|w| w.kind == WindowKind::Weekly7d)
        .ok_or("missing weekly window in partial expiry setup")?;
    let weekly_rem_before = weekly_before
        .resets_in_secs
        .ok_or("missing weekly resets_in_secs")?;
    let weekly_elapsed_before = weekly_before.elapsed.ok_or("missing weekly elapsed")?;
    let weekly_pace_before = weekly_before.pace;
    let weekly_resets_at = weekly_before.resets_at_unix_secs;

    let raw_partial = probe_all(&fs_t1, &timeout_cmd, &clock_t1);
    let merged_partial = preserve_recent_live_on_timeout(
        Some(&prior_partial),
        raw_partial,
        t1,
        RECENT_LIVE_GRACE_SECS,
    );
    assert_eq!(merged_partial.active_count, 5);
    assert_eq!(merged_partial.degraded_count, 0);
    let google_partial = find_provider(&merged_partial.providers, ProviderId::GoogleUltra)?;
    assert_eq!(google_partial.source_health, SourceHealth::SnapshotCache);
    let ProviderState::Active {
        windows: remaining, ..
    } = &google_partial.state
    else {
        return Err("expected GoogleUltra active with surviving 7d window".into());
    };
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].kind, WindowKind::Weekly7d);
    assert_eq!(remaining[0].observed_at_unix_secs, Some(T0));
    assert_eq!(remaining[0].resets_at_unix_secs, weekly_resets_at);
    let weekly_rem_after = remaining[0]
        .resets_in_secs
        .ok_or("missing surviving weekly resets_in_secs")?;
    let weekly_elapsed_after = remaining[0]
        .elapsed
        .ok_or("missing surviving weekly elapsed")?;
    assert!(weekly_rem_after.abs_diff(weekly_rem_before - 180) <= 2);
    assert!(weekly_elapsed_after > weekly_elapsed_before);
    assert_ne!(remaining[0].pace, weekly_pace_before);
    assert_eq!(
        remaining[0].pace,
        evaluate_pace(
            remaining[0].used,
            weekly_elapsed_after,
            remaining[0].window_secs
        )
    );
    assert_sibling_providers_live(&merged_partial.providers)?;

    // Full window expiry within 600s grace degrades GoogleUltra with zero windows.
    let full_cmd =
        MockCommandRunner::with_agy_resets(AGY_SHORT_FIVE_HOUR_RESET, AGY_SHORT_WEEKLY_RESET);
    let prior_full = probe_all(&fs_t0, &full_cmd, &clock_t0);
    let raw_full = probe_all(&fs_t1, &timeout_cmd, &clock_t1);
    let merged_full =
        preserve_recent_live_on_timeout(Some(&prior_full), raw_full, t1, RECENT_LIVE_GRACE_SECS);
    assert_eq!(merged_full.active_count, 4);
    assert_eq!(merged_full.degraded_count, 1);
    let google_full = find_provider(&merged_full.providers, ProviderId::GoogleUltra)?;
    assert_eq!(google_full.source_health, SourceHealth::ParseError);
    let ProviderState::Degraded { reason } = &google_full.state else {
        return Err("expected Degraded GoogleUltra when all windows expire within grace".into());
    };
    assert!(reason.as_str().contains("timed out"));
    let attempt_full = google_full
        .last_attempt
        .as_ref()
        .ok_or("expected last_attempt on full expiry")?;
    assert_eq!(attempt_full.kind, RefreshAttemptKind::TransientError);
    assert_eq!(attempt_full.attempted_at_unix_secs, t1);
    assert_sibling_providers_live(&merged_full.providers)?;
    Ok(())
}

#[test]
fn partial_timeout_without_prior_or_past_grace_degrades_only_google_ultra()
-> Result<(), Box<dyn Error>> {
    // Without a prior live observation, a timeout degrades immediately.
    let fs_t0 = MockFileSystem::with_live_providers(T0);
    let clock_t0 = MockClock { now_unix_secs: T0 };
    let timeout_cmd = MockCommandRunner::with_agy_timeout();

    let raw_no_prior = probe_all(&fs_t0, &timeout_cmd, &clock_t0);
    let no_prior = preserve_recent_live_on_timeout(None, raw_no_prior, T0, RECENT_LIVE_GRACE_SECS);
    assert_eq!(no_prior.active_count, 4);
    assert_eq!(no_prior.degraded_count, 1);
    assert_eq!(no_prior.total_providers, 6);

    let google_no_prior = find_provider(&no_prior.providers, ProviderId::GoogleUltra)?;
    assert_eq!(google_no_prior.source_health, SourceHealth::ParseError);
    let ProviderState::Degraded { reason } = &google_no_prior.state else {
        return Err("expected Degraded GoogleUltra when no prior observation exists".into());
    };
    assert!(
        reason.as_str().contains("timed out"),
        "expected timeout reason, got: {reason}"
    );
    let attempt_no_prior = google_no_prior
        .last_attempt
        .as_ref()
        .ok_or("expected last_attempt on degraded GoogleUltra")?;
    assert_eq!(attempt_no_prior.kind, RefreshAttemptKind::TransientError);
    assert_eq!(attempt_no_prior.attempted_at_unix_secs, T0);
    assert_sibling_providers_live(&no_prior.providers)?;

    // Past the 600s grace window, a prior live observation expires and degrades.
    let live_cmd = MockCommandRunner::live();
    let prior = probe_all(&fs_t0, &live_cmd, &clock_t0);

    let t_expired = T0 + RECENT_LIVE_GRACE_SECS + 1;
    let fs_expired = MockFileSystem::with_live_providers(t_expired);
    let clock_expired = MockClock {
        now_unix_secs: t_expired,
    };
    let raw_expired = probe_all(&fs_expired, &timeout_cmd, &clock_expired);
    let expired = preserve_recent_live_on_timeout(
        Some(&prior),
        raw_expired,
        t_expired,
        RECENT_LIVE_GRACE_SECS,
    );

    assert_eq!(expired.active_count, 4);
    assert_eq!(expired.degraded_count, 1);
    assert_eq!(expired.total_providers, 6);

    let google_expired = find_provider(&expired.providers, ProviderId::GoogleUltra)?;
    assert_eq!(google_expired.source_health, SourceHealth::ParseError);
    let ProviderState::Degraded {
        reason: expired_reason,
    } = &google_expired.state
    else {
        return Err("expected Degraded GoogleUltra past 600s grace window".into());
    };
    assert!(
        expired_reason.as_str().contains("timed out"),
        "expected timeout reason past grace, got: {expired_reason}"
    );
    let attempt_expired = google_expired
        .last_attempt
        .as_ref()
        .ok_or("expected last_attempt on expired GoogleUltra")?;
    assert_eq!(attempt_expired.kind, RefreshAttemptKind::TransientError);
    assert_eq!(attempt_expired.attempted_at_unix_secs, t_expired);
    assert_sibling_providers_live(&expired.providers)?;

    Ok(())
}

struct CountingGrokRunner {
    used_percent: f64,
    resets_at_unix: u64,
    calls: AtomicUsize,
}

impl CommandRunner for CountingGrokRunner {
    fn run(
        &self,
        program: &str,
        args: &[&str],
        _timeout_ms: u64,
    ) -> Result<CommandOutput, CommandError> {
        self.calls.fetch_add(1, Ordering::AcqRel);
        if program == "grok" && args == ["usage", "--json"] {
            return Ok(CommandOutput {
                exit_code: 0,
                stderr: String::new(),
                stdout: format!(
                    r#"{{"plan":"Grok Ultra","used_percent":{:.1},"resets_at_unix":{}}}"#,
                    self.used_percent, self.resets_at_unix
                ),
            });
        }
        Err(CommandError::NotFound(program.to_owned()))
    }
}

fn seed_ambient_grok_home()
-> Result<(tempfile::TempDir, RealFileSystem, std::path::PathBuf), Box<dyn Error>> {
    let tmp = tempfile::TempDir::new()?;
    let home = tmp.path();
    let cache_root = home.join(".cache");
    std::fs::create_dir_all(home.join(".grok"))?;
    std::fs::create_dir_all(&cache_root)?;
    let fs = RealFileSystem::with_home(home.to_string_lossy().into_owned());
    let cmd = CountingGrokRunner {
        used_percent: 34.0,
        resets_at_unix: T0 + 100_000,
        calls: AtomicUsize::new(0),
    };
    let cold = probe_ambient_with(
        &fs,
        &cmd,
        &VirtualClock::new(T0),
        Some(&cache_root),
        true,
        || true,
    );
    assert_eq!(cold.outcome, AmbientCacheOutcome::ColdMiss);
    assert!(!cold.background_refresh_triggered);
    assert!(cmd.calls.load(Ordering::Acquire) > 0);
    assert!(cache_root.join("pace/last-snapshot.json").exists());
    Ok((tmp, fs, cache_root))
}

#[test]
fn ambient_fastpath_serves_warm_and_stale_cache_with_cooldown_dedup() -> Result<(), Box<dyn Error>>
{
    let (_tmp, fs, cache_root) = seed_ambient_grok_home()?;
    let cmd_zero = CountingGrokRunner {
        used_percent: 99.0,
        resets_at_unix: T0 + 100_000,
        calls: AtomicUsize::new(0),
    };
    let spawns = AtomicUsize::new(0);
    let count_spawn = || {
        spawns.fetch_add(1, Ordering::AcqRel);
        true
    };

    // Warm cache hit (<= 30s): zero probes, LiveLocal preserved, clock advanced.
    let warm = probe_ambient_with(
        &fs,
        &cmd_zero,
        &VirtualClock::new(T0 + AMBIENT_WARM_TTL_SECS),
        Some(&cache_root),
        true,
        count_spawn,
    );
    assert_eq!(warm.outcome, AmbientCacheOutcome::WarmHit);
    assert!(!warm.background_refresh_triggered);
    assert_eq!(
        warm.snapshot.evaluated_at_unix_secs,
        Some(T0 + AMBIENT_WARM_TTL_SECS)
    );
    let grok_warm = find_provider(&warm.snapshot.providers, ProviderId::GrokUltra)?;
    assert_eq!(grok_warm.source_health, SourceHealth::LiveLocal);
    assert!(grok_warm.last_attempt.is_none());

    // Routine cache hit (> 30s, < 600s) with allow_background_refresh=false: no spawn, no lock file,
    // healthy reading stays unflagged until STALE_OBSERVATION_SECS (600s).
    let stale_no_bg = probe_ambient_with(
        &fs,
        &cmd_zero,
        &VirtualClock::new(T0 + AMBIENT_WARM_TTL_SECS + 15),
        Some(&cache_root),
        false,
        count_spawn,
    );
    assert_eq!(stale_no_bg.outcome, AmbientCacheOutcome::StaleHit);
    assert!(!stale_no_bg.background_refresh_triggered);
    assert!(!cache_root.join("pace/ambient-refresh.lock").exists());
    let grok_stale = find_provider(&stale_no_bg.snapshot.providers, ProviderId::GrokUltra)?;
    assert_eq!(grok_stale.source_health, SourceHealth::LiveLocal);
    assert!(grok_stale.last_attempt.is_none());

    // Aged cache hit (>= 600s, <= 24h) demotes to SnapshotCache and attaches RefreshAttemptKind::Stale.
    let aged = probe_ambient_with(
        &fs,
        &cmd_zero,
        &VirtualClock::new(T0 + pace_core::STALE_OBSERVATION_SECS),
        Some(&cache_root),
        false,
        count_spawn,
    );
    assert_eq!(aged.outcome, AmbientCacheOutcome::StaleHit);
    assert!(!aged.background_refresh_triggered);
    let grok_aged = find_provider(&aged.snapshot.providers, ProviderId::GrokUltra)?;
    assert_eq!(grok_aged.source_health, SourceHealth::SnapshotCache);
    assert_eq!(
        grok_aged.last_attempt.as_ref().map(|a| a.kind),
        Some(RefreshAttemptKind::Stale)
    );

    // Stale hit triggers once, deduplicates within cooldown, then triggers again after cooldown.
    let t_stale = T0 + 120;
    let first = probe_ambient_with(
        &fs,
        &cmd_zero,
        &VirtualClock::new(t_stale),
        Some(&cache_root),
        true,
        count_spawn,
    );
    let second = probe_ambient_with(
        &fs,
        &cmd_zero,
        &VirtualClock::new(t_stale + BACKGROUND_REFRESH_COOLDOWN_SECS - 1),
        Some(&cache_root),
        true,
        count_spawn,
    );
    let third = probe_ambient_with(
        &fs,
        &cmd_zero,
        &VirtualClock::new(t_stale + BACKGROUND_REFRESH_COOLDOWN_SECS),
        Some(&cache_root),
        true,
        count_spawn,
    );
    assert!(first.background_refresh_triggered);
    assert!(!second.background_refresh_triggered);
    assert!(third.background_refresh_triggered);
    assert_eq!(spawns.load(Ordering::Acquire), 2);
    assert_eq!(cmd_zero.calls.load(Ordering::Acquire), 0);
    Ok(())
}

#[test]
fn ambient_fastpath_enforces_24h_boundary_and_web_fingerprint_invalidation()
-> Result<(), Box<dyn Error>> {
    let (_tmp, fs, cache_root) = seed_ambient_grok_home()?;
    let cmd_zero = CountingGrokRunner {
        used_percent: 99.0,
        resets_at_unix: T0 + 100_000,
        calls: AtomicUsize::new(0),
    };

    // Exact 24h boundary is still usable as stale cache.
    let at_24h = probe_ambient_with(
        &fs,
        &cmd_zero,
        &VirtualClock::new(T0 + AMBIENT_STALE_MAX_AGE_SECS),
        Some(&cache_root),
        false,
        || true,
    );
    assert_eq!(at_24h.outcome, AmbientCacheOutcome::StaleHit);
    assert_eq!(cmd_zero.calls.load(Ordering::Acquire), 0);

    // Past 24h boundary (> 86_400s) is a ColdMiss and runs live probe.
    let t_after_24h = T0 + AMBIENT_STALE_MAX_AGE_SECS + 1;
    let cmd_after_24h = CountingGrokRunner {
        used_percent: 55.0,
        resets_at_unix: t_after_24h + 50_000,
        calls: AtomicUsize::new(0),
    };
    let past_24h = probe_ambient_with(
        &fs,
        &cmd_after_24h,
        &VirtualClock::new(t_after_24h),
        Some(&cache_root),
        true,
        || true,
    );
    assert_eq!(past_24h.outcome, AmbientCacheOutcome::ColdMiss);
    assert!(cmd_after_24h.calls.load(Ordering::Acquire) > 0);
    let grok_fresh = find_provider(&past_24h.snapshot.providers, ProviderId::GrokUltra)?;
    assert_eq!(grok_fresh.source_health, SourceHealth::LiveLocal);

    // Invalidating web telemetry fingerprint prevents serving mismatched stale cache.
    let web_dir = cache_root.join("pace/web-telemetry");
    std::fs::create_dir_all(&web_dir)?;
    std::fs::write(
        web_dir.join("claude-pro.json"),
        format!(
            r#"{{"schema_version":1,"provider":"claude_pro","source":"webview","plan_label":"Claude Pro","captured_at_unix_secs":{},"windows":[{{"kind":"rolling_5h","used_ratio":0.62,"resets_at_unix":{}}}]}}"#,
            t_after_24h + 100,
            t_after_24h + 12_000
        ),
    )?;
    let cmd_after_web = CountingGrokRunner {
        used_percent: 66.0,
        resets_at_unix: t_after_24h + 50_000,
        calls: AtomicUsize::new(0),
    };
    let after_web = probe_ambient_with(
        &fs,
        &cmd_after_web,
        &VirtualClock::new(t_after_24h + 120),
        Some(&cache_root),
        true,
        || true,
    );
    assert_eq!(after_web.outcome, AmbientCacheOutcome::ColdMiss);
    assert!(cmd_after_web.calls.load(Ordering::Acquire) > 0);
    let claude = find_provider(&after_web.snapshot.providers, ProviderId::ClaudePro)?;
    assert_eq!(claude.source_health, SourceHealth::WebSession);
    Ok(())
}

#[test]
fn background_refresh_gate_enforces_exclusive_lock_and_rejects_symlinks_or_fifos()
-> Result<(), Box<dyn Error>> {
    let tmp = tempfile::TempDir::new()?;
    let cache_root = tmp.path().join(".cache");
    let pace_dir = cache_root.join("pace");
    std::fs::create_dir_all(&pace_dir)?;

    // Active lock holder blocks concurrent trigger immediately without invoking spawn.
    let lock_path = pace_dir.join("ambient-refresh.lock");
    let held = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)?;
    held.lock()?;
    let spawned = AtomicUsize::new(0);
    assert!(!try_trigger_background_refresh(
        &cache_root,
        T0,
        BACKGROUND_REFRESH_COOLDOWN_SECS,
        || {
            spawned.fetch_add(1, Ordering::AcqRel);
            true
        }
    ));
    assert_eq!(spawned.load(Ordering::Acquire), 0);
    drop(held);

    // Failed spawn does not burn the cooldown window.
    assert!(!try_trigger_background_refresh(
        &cache_root,
        T0,
        BACKGROUND_REFRESH_COOLDOWN_SECS,
        || false
    ));
    assert!(try_trigger_background_refresh(
        &cache_root,
        T0,
        BACKGROUND_REFRESH_COOLDOWN_SECS,
        || {
            spawned.fetch_add(1, Ordering::AcqRel);
            true
        }
    ));
    assert_eq!(spawned.load(Ordering::Acquire), 1);

    #[cfg(unix)]
    {
        // Symlinked lock file must fail closed without modifying target.
        let sym_tmp = tempfile::TempDir::new()?;
        let sym_cache = sym_tmp.path().join(".cache");
        let sym_pace = sym_cache.join("pace");
        std::fs::create_dir_all(&sym_pace)?;
        let victim = sym_tmp.path().join("victim.txt");
        std::fs::write(&victim, "keep")?;
        std::os::unix::fs::symlink(&victim, sym_pace.join("ambient-refresh.lock"))?;
        assert!(!try_trigger_background_refresh(
            &sym_cache,
            T0,
            BACKGROUND_REFRESH_COOLDOWN_SECS,
            || true
        ));
        assert_eq!(std::fs::read_to_string(&victim)?, "keep");

        // FIFO at lock path must fail closed immediately without hanging.
        let fifo_tmp = tempfile::TempDir::new()?;
        let fifo_cache = fifo_tmp.path().join(".cache");
        let fifo_pace = fifo_cache.join("pace");
        std::fs::create_dir_all(&fifo_pace)?;
        let fifo_path = fifo_pace.join("ambient-refresh.lock");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo_path)
            .status()?;
        assert!(status.success());
        assert!(!try_trigger_background_refresh(
            &fifo_cache,
            T0,
            BACKGROUND_REFRESH_COOLDOWN_SECS,
            || true
        ));
    }

    Ok(())
}
