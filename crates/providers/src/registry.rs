use crate::cache::{CacheLoad, join_path, load_usage_cache, make_degraded, make_unconfigured};
use crate::fs_adapter::{NullCommandRunner, RealCommandRunner, RealFileSystem, SystemClock};
use crate::{chatgpt_plus, claude_pro, google_ultra, grok_ultra, opencode_go};
use pace_core::{
    Clock, CommandRunner, DashboardSnapshot, FileSystem, ProviderId, ProviderSnapshot,
    ProviderState, QuotaWindow, Ratio, SourceHealth, VirtualClock, build_dashboard,
    pacing::make_quota_window,
};
use serde::{Deserialize, Serialize};
use std::io::Write as _;
use std::path::Path;
use std::thread;
use tempfile::NamedTempFile;

const SNAPSHOT_INSTANT_MAX_AGE_SECS: u64 = 86_400;
const RECENT_LIVE_GRACE_SECS: u64 = 600;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedSnapshotFile {
    #[serde(flatten)]
    snapshot: DashboardSnapshot,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    claude_auth: Option<claude_pro::ClaudeSnapshotAuth>,
}

fn run_provider_probe(
    fs: &dyn FileSystem,
    clock: &dyn Clock,
    probe: impl FnOnce() -> ProviderSnapshot,
) -> (ProviderSnapshot, u64) {
    let raw = probe();
    let merged = crate::web_telemetry::merge_with_web_telemetry(fs, clock, raw);
    let finished_at = clock.now_unix_secs();
    (merged, finished_at)
}

fn panicked_provider_result(
    fs: &dyn FileSystem,
    clock: &dyn Clock,
    id: ProviderId,
) -> (ProviderSnapshot, u64) {
    tracing::error!(provider = id.cli_slug(), "provider probe thread panicked");
    let merged = crate::web_telemetry::merge_with_web_telemetry(
        fs,
        clock,
        make_degraded(id, None, "provider probe thread panicked"),
    );
    (merged, clock.now_unix_secs())
}

fn probe_all_internal(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    persist_cache_root: Option<&Path>,
    allow_macos_keychain: bool,
) -> (DashboardSnapshot, claude_pro::ClaudeSnapshotAuth) {
    let cache = load_usage_cache(fs);
    let cache_ref: &CacheLoad = &cache;

    let (snapshots, mut claude_auth) = thread::scope(|s| {
        let h_claude = s.spawn(move || {
            let (raw, mut auth) = claude_pro::probe_with_auth_and_options(
                fs,
                cmd,
                clock,
                cache_ref,
                persist_cache_root,
                allow_macos_keychain,
            );
            let merged = crate::web_telemetry::merge_with_web_telemetry(fs, clock, raw);
            if matches!(
                merged.source_health,
                SourceHealth::WebSession | SourceHealth::BrowserExtension
            ) {
                auth = claude_pro::ClaudeSnapshotAuth::NonOauth;
            }
            ((merged, clock.now_unix_secs()), auth)
        });
        let h_google = (
            ProviderId::GoogleUltra,
            s.spawn(move || {
                run_provider_probe(fs, clock, || {
                    google_ultra::probe_with_cache(fs, cmd, clock, cache_ref)
                })
            }),
        );
        let h_codex = (
            ProviderId::ChatGptPlus,
            s.spawn(move || {
                run_provider_probe(fs, clock, || {
                    chatgpt_plus::probe_with_cache(fs, cmd, clock, cache_ref)
                })
            }),
        );
        let h_opencode = (
            ProviderId::OpenCodeGo,
            s.spawn(move || {
                run_provider_probe(fs, clock, || {
                    opencode_go::probe_with_cache(fs, cmd, clock, cache_ref)
                })
            }),
        );
        let h_grok = (
            ProviderId::GrokUltra,
            s.spawn(move || {
                run_provider_probe(fs, clock, || {
                    grok_ultra::probe_with_cache(fs, cmd, clock, cache_ref)
                })
            }),
        );

        let mut results = Vec::with_capacity(5);
        let claude_auth = if let Ok((res, auth)) = h_claude.join() {
            results.push(res);
            auth
        } else {
            results.push(panicked_provider_result(fs, clock, ProviderId::ClaudePro));
            claude_pro::ClaudeSnapshotAuth::NonOauth
        };
        for (id, handle) in [h_google, h_codex, h_opencode, h_grok] {
            results.push(
                handle
                    .join()
                    .unwrap_or_else(|_| panicked_provider_result(fs, clock, id)),
            );
        }
        (results, claude_auth)
    });

    let dashboard_now = clock.now_unix_secs();
    let normalized: Vec<ProviderSnapshot> = snapshots
        .into_iter()
        .map(|(snap, provider_now)| {
            advance_provider_to_now(
                snap,
                provider_now,
                dashboard_now,
                false,
                "Quota window just reset; refreshing…",
            )
        })
        .collect();
    if !normalized
        .iter()
        .any(|p| p.id == ProviderId::ClaudePro && matches!(p.state, ProviderState::Active { .. }))
    {
        claude_auth = claude_pro::ClaudeSnapshotAuth::NonOauth;
    }

    (build_dashboard(dashboard_now, normalized), claude_auth)
}

/// Probes all 5 Tier-1 providers in parallel using the injected boundaries and a single cache load.
#[must_use]
pub fn probe_all(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
) -> DashboardSnapshot {
    probe_all_internal(fs, cmd, clock, None, false).0
}

/// Probes the real host user environment (`$HOME` / XDG + real CLI subprocess probes).
#[must_use]
pub fn probe_local_system() -> DashboardSnapshot {
    let fs = RealFileSystem::from_env();
    let cmd = RealCommandRunner;
    let clock = SystemClock;
    let persist_cache = fs.cache_dir().map(std::path::PathBuf::from);
    probe_all_internal(
        &fs,
        &cmd,
        &clock,
        persist_cache.as_deref(),
        cfg!(target_os = "macos"),
    )
    .0
}

fn load_cached_snapshot_at(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    max_age_secs: u64,
    allow_macos_keychain: bool,
) -> Option<(String, DashboardSnapshot, claude_pro::ClaudeSnapshotAuth)> {
    let now = clock.now_unix_secs();
    let cache_path = fs
        .cache_dir()
        .map(|dir| join_path(&dir, &["pace", "last-snapshot.json"]))?;

    if let Ok(raw) = fs.read_to_string(&cache_path)
        && let Ok(cached) = serde_json::from_str::<CachedSnapshotFile>(&raw)
        && cached.snapshot.schema_version == pace_core::domain::SNAPSHOT_SCHEMA_VERSION
        && cached.snapshot.captured_at_unix_secs <= now
        && (now - cached.snapshot.captured_at_unix_secs) <= max_age_secs
    {
        let claude_is_active = cached.snapshot.providers.iter().any(|p| {
            p.id == ProviderId::ClaudePro && matches!(p.state, ProviderState::Active { .. })
        });
        let auth = match (claude_is_active, cached.claude_auth) {
            (false, _) => claude_pro::ClaudeSnapshotAuth::NonOauth,
            (true, Some(claude_pro::ClaudeSnapshotAuth::NonOauth)) => {
                claude_pro::ClaudeSnapshotAuth::NonOauth
            }
            (true, Some(claude_pro::ClaudeSnapshotAuth::OauthKeyed { fingerprint })) => {
                let current = claude_pro::current_oauth_fingerprint(fs, cmd, allow_macos_keychain);
                if current.as_deref() != Some(fingerprint.as_str()) {
                    return None;
                }
                claude_pro::ClaudeSnapshotAuth::OauthKeyed { fingerprint }
            }
            (true, Some(claude_pro::ClaudeSnapshotAuth::OauthUnkeyed) | None) => {
                return None;
            }
        };
        return Some((cache_path, cached.snapshot, auth));
    }

    None
}

/// Loads the persisted snapshot from `~/.cache/pace/last-snapshot.json` when younger than `max_age_secs`.
#[must_use]
pub fn load_cached_snapshot(max_age_secs: u64) -> Option<DashboardSnapshot> {
    let fs = RealFileSystem::from_env();
    let cmd = RealCommandRunner;
    let clock = SystemClock;
    let now = clock.now_unix_secs();
    load_cached_snapshot_at(&fs, &cmd, &clock, max_age_secs, cfg!(target_os = "macos"))
        .map(|(_, snap, _)| advance_cached_snapshot(snap, now))
}

/// Fast directory-only presence check used on true cold cache misses (`<1ms`, zero history I/O).
#[must_use]
pub fn probe_local_presence() -> DashboardSnapshot {
    let fs = RealFileSystem::from_env();
    let clock = SystemClock;
    probe_presence_with_fs(&fs, &clock)
}

fn probe_presence_with_fs(fs: &dyn FileSystem, clock: &dyn Clock) -> DashboardSnapshot {
    let now = clock.now_unix_secs();
    let home = fs.home_dir();
    let mut providers = Vec::with_capacity(ProviderId::ALL.len());
    for id in ProviderId::ALL {
        let rel: &[&str] = match id {
            ProviderId::ClaudePro => &[".claude"],
            ProviderId::GoogleUltra => &[".gemini"],
            ProviderId::ChatGptPlus => &[".codex"],
            ProviderId::OpenCodeGo => &[".config", "opencode"],
            ProviderId::GrokUltra => &[".grok"],
        };
        let detected_path = home
            .map(|h| join_path(h, rel))
            .filter(|path| fs.is_dir(path));
        let (source_health, hint) = if detected_path.is_some() {
            (SourceHealth::DetectedNoApi, "Checking local telemetry…")
        } else {
            (SourceHealth::Missing, "Checking available providers…")
        };
        providers.push(make_unconfigured(id, source_health, detected_path, hint));
    }
    build_dashboard(now, providers)
}

/// Returns a recent cached snapshot instantly, falling back to zero-scan local presence detection.
#[must_use]
pub fn probe_local_instant() -> DashboardSnapshot {
    load_cached_snapshot(SNAPSHOT_INSTANT_MAX_AGE_SECS).unwrap_or_else(probe_local_presence)
}

fn provider_observed_at(provider: &ProviderSnapshot, fallback: u64) -> Option<u64> {
    let ProviderState::Active { windows, .. } = &provider.state else {
        return None;
    };
    let min_win_ts = windows.iter().filter_map(|w| w.observed_at_unix_secs).min();
    min_win_ts.or_else(|| (provider.source_health == SourceHealth::LiveLocal).then_some(fallback))
}

fn advance_window_clock(
    w: &QuotaWindow,
    snapshot_captured_at: u64,
    now_secs: u64,
) -> Option<QuotaWindow> {
    if now_secs <= snapshot_captured_at {
        return Some(w.clone());
    }
    let dt = now_secs - snapshot_captured_at;
    let rem_opt = w.resets_in_secs.or_else(|| {
        w.elapsed
            .map(|e| pace_core::pacing::remaining_secs(e, w.window_secs))
    });

    let new_elapsed = if let Some(rem) = rem_opt {
        if rem <= dt {
            return None;
        }
        let new_rem = rem - dt;
        let total_secs = w.window_secs.as_secs();
        let elapsed_secs = total_secs.saturating_sub(new_rem);
        Some(Ratio::from_parts(elapsed_secs, total_secs).unwrap_or(Ratio::ONE))
    } else {
        None
    };

    Some(make_quota_window(
        w.kind,
        w.pool_label.clone(),
        w.used,
        new_elapsed,
        w.window_secs,
        // Keep the original observation timestamp anchored so grace expiration doesn't drift across retries.
        w.observed_at_unix_secs,
        w.cost_usd,
        w.budget_usd,
    ))
}

fn advance_provider_to_now(
    p: ProviderSnapshot,
    base_ts: u64,
    now_secs: u64,
    demote_live: bool,
    expired_hint: &str,
) -> ProviderSnapshot {
    if now_secs <= base_ts {
        return p;
    }
    match p.state {
        ProviderState::Active {
            plan_label,
            windows,
            sparkline,
            top_attribution,
        } => {
            let had_windows = !windows.is_empty();
            let remaining: Vec<QuotaWindow> = windows
                .into_iter()
                .filter_map(|w| advance_window_clock(&w, base_ts, now_secs))
                .collect();
            if had_windows && remaining.is_empty() {
                make_unconfigured(
                    p.id,
                    SourceHealth::DetectedNoApi,
                    p.detected_path,
                    expired_hint,
                )
            } else {
                let source_health = if demote_live && p.source_health == SourceHealth::LiveLocal {
                    SourceHealth::SnapshotCache
                } else {
                    p.source_health
                };
                ProviderSnapshot {
                    id: p.id,
                    display_name: p.display_name,
                    short_code: p.short_code,
                    source_health,
                    detected_path: p.detected_path,
                    state: ProviderState::Active {
                        plan_label,
                        windows: remaining,
                        sparkline,
                        top_attribution,
                    },
                }
            }
        }
        other_state => ProviderSnapshot {
            id: p.id,
            display_name: p.display_name,
            short_code: p.short_code,
            source_health: p.source_health,
            detected_path: p.detected_path,
            state: other_state,
        },
    }
}

fn advance_cached_snapshot(cached: DashboardSnapshot, now_secs: u64) -> DashboardSnapshot {
    let orig_captured = cached.captured_at_unix_secs;
    if now_secs <= orig_captured {
        return cached;
    }

    let updated_providers = cached
        .providers
        .into_iter()
        .map(|p| {
            advance_provider_to_now(
                p,
                orig_captured,
                now_secs,
                true,
                "Cached quota window expired; refreshing…",
            )
        })
        .collect();

    build_dashboard(orig_captured, updated_providers)
}

/// Preserves recently-observed active telemetry as `SnapshotCache` across transient CLI timeouts.
#[must_use]
pub fn preserve_recent_live_on_timeout(
    previous: Option<&DashboardSnapshot>,
    fresh: DashboardSnapshot,
    now_secs: u64,
    grace_secs: u64,
) -> DashboardSnapshot {
    let Some(prev) = previous else {
        return fresh;
    };
    if prev.captured_at_unix_secs > now_secs {
        return fresh;
    }

    let captured_at = now_secs;
    let mut changed = false;
    let mut merged = Vec::with_capacity(fresh.providers.len());
    for snap in fresh.providers {
        let is_timeout = matches!(
            &snap.state,
            ProviderState::Degraded { reason } if reason.as_str().contains("timed out")
        );
        if is_timeout
            && let Some(prev_provider) = prev.providers.iter().find(|p| p.id == snap.id)
            && matches!(
                prev_provider.source_health,
                SourceHealth::LiveLocal | SourceHealth::SnapshotCache
            )
            && let ProviderState::Active {
                plan_label,
                windows,
                sparkline,
                top_attribution,
            } = &prev_provider.state
            && let Some(observed_at) =
                provider_observed_at(prev_provider, prev.captured_at_unix_secs)
            && observed_at <= now_secs
            && now_secs.saturating_sub(observed_at) <= grace_secs
        {
            let had_windows = !windows.is_empty();
            let advanced_windows: Vec<QuotaWindow> = windows
                .iter()
                .filter_map(|w| advance_window_clock(w, prev.captured_at_unix_secs, now_secs))
                .collect();
            if !had_windows || !advanced_windows.is_empty() {
                changed = true;
                // Explicitly demote carried-forward telemetry so repeated timeouts never masquerade as fresh live probes.
                merged.push(ProviderSnapshot {
                    id: prev_provider.id,
                    display_name: prev_provider.display_name.clone(),
                    short_code: prev_provider.short_code.clone(),
                    source_health: SourceHealth::SnapshotCache,
                    detected_path: prev_provider.detected_path.clone(),
                    state: ProviderState::Active {
                        plan_label: plan_label.clone(),
                        windows: advanced_windows,
                        sparkline: sparkline.clone(),
                        top_attribution: top_attribution.clone(),
                    },
                });
                continue;
            }
        }
        merged.push(snap);
    }

    if !changed {
        return DashboardSnapshot {
            providers: merged,
            ..fresh
        };
    }
    build_dashboard(captured_at, merged)
}

fn persist_cached_snapshot_file(
    cache_path: &str,
    snapshot: &DashboardSnapshot,
    claude_auth: claude_pro::ClaudeSnapshotAuth,
) {
    let envelope = CachedSnapshotFile {
        snapshot: snapshot.clone(),
        claude_auth: Some(claude_auth),
    };
    if let Some(parent) = Path::new(cache_path).parent()
        && std::fs::create_dir_all(parent).is_ok()
        && let Ok(json) = serde_json::to_string(&envelope)
        && let Ok(mut tmp) = NamedTempFile::new_in(parent)
    {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = tmp
                .as_file()
                .set_permissions(std::fs::Permissions::from_mode(0o600));
        }
        if tmp.write_all(json.as_bytes()).is_ok() {
            let _ = tmp.persist(cache_path);
        }
    }
}

fn probe_system_cached_with(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    ttl_secs: u64,
    persist_cache_root: Option<&Path>,
    allow_macos_keychain: bool,
) -> DashboardSnapshot {
    let now = clock.now_unix_secs();
    let cache_path = fs
        .cache_dir()
        .map(|dir| join_path(&dir, &["pace", "last-snapshot.json"]));
    let previous =
        load_cached_snapshot_at(fs, cmd, clock, RECENT_LIVE_GRACE_SECS, allow_macos_keychain);

    if ttl_secs > 0
        && let Some((_, ref prev_snap, _)) = previous
        && (now.saturating_sub(prev_snap.captured_at_unix_secs)) <= ttl_secs
    {
        tracing::debug!(
            age_secs = now - prev_snap.captured_at_unix_secs,
            "returning cached snapshot"
        );
        return advance_cached_snapshot(prev_snap.clone(), now);
    }

    tracing::debug!(ttl_secs, "probing live local providers");
    let (raw_snapshot, fresh_claude_auth) =
        probe_all_internal(fs, cmd, clock, persist_cache_root, allow_macos_keychain);
    let raw_claude_active = raw_snapshot
        .providers
        .iter()
        .any(|p| p.id == ProviderId::ClaudePro && matches!(p.state, ProviderState::Active { .. }));
    let snapshot = preserve_recent_live_on_timeout(
        previous.as_ref().map(|(_, s, _)| s),
        raw_snapshot,
        clock.now_unix_secs(),
        RECENT_LIVE_GRACE_SECS,
    );
    let final_claude_active = snapshot
        .providers
        .iter()
        .any(|p| p.id == ProviderId::ClaudePro && matches!(p.state, ProviderState::Active { .. }));
    let persisted_auth = match (raw_claude_active, final_claude_active, previous) {
        (false, true, Some((_, _, prev_auth))) => prev_auth,
        (_, false, _) => claude_pro::ClaudeSnapshotAuth::NonOauth,
        _ => fresh_claude_auth,
    };
    if let Some(path) = &cache_path {
        persist_cached_snapshot_file(path, &snapshot, persisted_auth);
    }
    snapshot
}

/// Returns a cached snapshot when younger than `ttl_secs`, otherwise probes live and writes atomically.
#[must_use]
pub fn probe_local_system_cached(ttl_secs: u64) -> DashboardSnapshot {
    let fs = RealFileSystem::from_env();
    let cmd = RealCommandRunner;
    let clock = SystemClock;
    let persist_cache = fs.cache_dir().map(std::path::PathBuf::from);
    probe_system_cached_with(
        &fs,
        &cmd,
        &clock,
        ttl_secs,
        persist_cache.as_deref(),
        cfg!(target_os = "macos"),
    )
}

/// Probes a synthetic fixture home directory with [`NullCommandRunner`] and deterministic clock.
#[must_use]
pub fn probe_fixture_dir(fixture_home: &str, now_unix_secs: u64) -> DashboardSnapshot {
    let fs = RealFileSystem::with_home(fixture_home);
    let cmd = NullCommandRunner;
    let clock = VirtualClock::new(now_unix_secs);
    probe_all(&fs, &cmd, &clock)
}

/// Probes a synthetic fixture home directory with a caller-supplied [`CommandRunner`] (for contract tests).
#[must_use]
pub fn probe_fixture_with_cmd(
    fixture_home: &str,
    cmd: &dyn CommandRunner,
    now_unix_secs: u64,
) -> DashboardSnapshot {
    let fs = RealFileSystem::with_home(fixture_home);
    let clock = VirtualClock::new(now_unix_secs);
    probe_all(&fs, cmd, &clock)
}

#[cfg(test)]
mod tests {
    use super::preserve_recent_live_on_timeout;
    use pace_core::{
        NonEmptyLabel, ProviderId, ProviderSnapshot, ProviderState, Ratio, SourceHealth,
        WindowDuration, WindowKind, build_dashboard, make_quota_window,
    };

    fn label(s: &str) -> NonEmptyLabel {
        NonEmptyLabel::new(s).unwrap_or_else(|_| NonEmptyLabel::fallback())
    }

    fn timed_out_grok_at(t: u64) -> pace_core::DashboardSnapshot {
        build_dashboard(
            t,
            vec![ProviderSnapshot {
                id: ProviderId::GrokUltra,
                display_name: label("Grok Ultra"),
                short_code: label("Grok"),
                source_health: SourceHealth::DetectedNoApi,
                detected_path: Some("/Users/matt/.grok".to_owned()),
                state: ProviderState::Degraded {
                    reason: label("command `grok` timed out after 15000ms"),
                },
            }],
        )
    }

    #[test]
    fn preserve_recent_live_on_timeout_anchors_observation_and_demotes_to_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        let obs = 1_765_000_000;
        let win = make_quota_window(
            WindowKind::Weekly7d,
            None,
            Ratio::new(0.27).unwrap_or(Ratio::ZERO),
            Some(Ratio::new(0.20).unwrap_or(Ratio::ZERO)),
            WindowDuration::WEEKLY_7D,
            Some(obs),
            None,
            None,
        );
        let initial_rem = win.resets_in_secs.ok_or("missing initial reset")?;
        let initial_elapsed = win.elapsed.ok_or("missing initial elapsed")?.to_ppm();
        assert!(initial_rem > 1_000);

        let initial_live = build_dashboard(
            obs,
            vec![ProviderSnapshot {
                id: ProviderId::GrokUltra,
                display_name: label("Grok Ultra"),
                short_code: label("Grok"),
                source_health: SourceHealth::LiveLocal,
                detected_path: Some("/Users/matt/.grok".to_owned()),
                state: ProviderState::Active {
                    plan_label: label("Grok Ultra"),
                    windows: vec![win],
                    sparkline: vec![27],
                    top_attribution: None,
                },
            }],
        );

        let retry_1 = preserve_recent_live_on_timeout(
            Some(&initial_live),
            timed_out_grok_at(obs + 120),
            obs + 120,
            600,
        );
        assert_eq!(retry_1.active_count, 1);
        assert_eq!(
            retry_1.providers[0].source_health,
            SourceHealth::SnapshotCache
        );
        let ProviderState::Active { windows: w1, .. } = &retry_1.providers[0].state else {
            return Err("retry_1 should remain active".into());
        };
        let rem_1 = w1[0].resets_in_secs.ok_or("missing retry_1 reset")?;
        let elapsed_1 = w1[0].elapsed.ok_or("missing retry_1 elapsed")?.to_ppm();
        assert!(rem_1.abs_diff(initial_rem - 120) <= 2);
        assert!(elapsed_1 > initial_elapsed);

        let retry_2 = preserve_recent_live_on_timeout(
            Some(&retry_1),
            timed_out_grok_at(obs + 450),
            obs + 450,
            600,
        );
        assert_eq!(retry_2.active_count, 1);
        assert_eq!(
            retry_2.providers[0].source_health,
            SourceHealth::SnapshotCache
        );
        let ProviderState::Active { windows: w2, .. } = &retry_2.providers[0].state else {
            return Err("retry_2 should remain active".into());
        };
        let rem_2 = w2[0].resets_in_secs.ok_or("missing retry_2 reset")?;
        let elapsed_2 = w2[0].elapsed.ok_or("missing retry_2 elapsed")?.to_ppm();
        // Verify countdown tracks obs+450 (not obs+120+450 double-subtraction).
        assert!(rem_2.abs_diff(initial_rem - 450) <= 2);
        assert!(elapsed_2 > elapsed_1);

        let expired = preserve_recent_live_on_timeout(
            Some(&retry_2),
            timed_out_grok_at(obs + 700),
            obs + 700,
            600,
        );
        assert_eq!(expired.active_count, 0);
        assert_eq!(expired.degraded_count, 1);
        Ok(())
    }

    #[test]
    fn preserve_recent_live_on_timeout_degrades_after_window_reset() {
        let obs = 1_765_000_000;
        let short_reset_win = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::new(0.90).unwrap_or(Ratio::ZERO),
            Some(Ratio::new(0.99).unwrap_or(Ratio::ZERO)),
            WindowDuration::ROLLING_5H,
            Some(obs),
            None,
            None,
        );
        let reset_rem = short_reset_win.resets_in_secs.unwrap_or(0);
        assert!(reset_rem <= 200);
        let near_reset_live = build_dashboard(
            obs,
            vec![ProviderSnapshot {
                id: ProviderId::GrokUltra,
                display_name: label("Grok Ultra"),
                short_code: label("Grok"),
                source_health: SourceHealth::LiveLocal,
                detected_path: None,
                state: ProviderState::Active {
                    plan_label: label("Grok Ultra"),
                    windows: vec![short_reset_win],
                    sparkline: vec![90],
                    top_attribution: None,
                },
            }],
        );
        let after_reset = preserve_recent_live_on_timeout(
            Some(&near_reset_live),
            timed_out_grok_at(obs + reset_rem + 5),
            obs + reset_rem + 5,
            600,
        );
        assert_eq!(after_reset.active_count, 0);
        assert_eq!(after_reset.degraded_count, 1);
    }

    #[test]
    fn probe_presence_with_fs_checks_directories_without_reading_history()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::probe_presence_with_fs;
        use crate::fs_adapter::RealFileSystem;
        use pace_core::VirtualClock;

        let tmp = tempfile::TempDir::new()?;
        std::fs::create_dir_all(tmp.path().join(".codex/sessions/2026/12/15"))?;
        // Write invalid UTF-8 bytes in a session log; presence check must not open it.
        std::fs::write(
            tmp.path()
                .join(".codex/sessions/2026/12/15/rollout-big.jsonl"),
            [0xff, 0xfe, 0xfd],
        )?;

        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let clock = VirtualClock::new(1_765_000_000);
        let snap = probe_presence_with_fs(&fs, &clock);
        assert_eq!(snap.total_providers, 5);
        assert_eq!(snap.active_count, 0);
        let codex = snap
            .providers
            .iter()
            .find(|p| p.id == ProviderId::ChatGptPlus)
            .ok_or("missing codex")?;
        assert_eq!(codex.source_health, SourceHealth::DetectedNoApi);
        Ok(())
    }

    #[test]
    fn advance_cached_snapshot_updates_countdown_and_clears_reset_windows()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::advance_cached_snapshot;

        let captured = 1_765_000_000;
        let short_5h = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::new(0.95).unwrap_or(Ratio::ZERO),
            Some(Ratio::new(0.99).unwrap_or(Ratio::ZERO)),
            WindowDuration::ROLLING_5H,
            Some(captured),
            None,
            None,
        );
        let rolling_reset_rem = short_5h.resets_in_secs.ok_or("missing 5h reset")?;
        assert!(rolling_reset_rem <= 200);

        let live_7d = make_quota_window(
            WindowKind::Weekly7d,
            None,
            Ratio::new(0.30).unwrap_or(Ratio::ZERO),
            Some(Ratio::new(0.20).unwrap_or(Ratio::ZERO)),
            WindowDuration::WEEKLY_7D,
            Some(captured),
            None,
            None,
        );
        let weekly_reset_rem = live_7d.resets_in_secs.ok_or("missing 7d reset")?;

        let solo_5h = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::new(0.80).unwrap_or(Ratio::ZERO),
            Some(Ratio::new(0.99).unwrap_or(Ratio::ZERO)),
            WindowDuration::ROLLING_5H,
            Some(captured),
            None,
            None,
        );

        let cached = build_dashboard(
            captured,
            vec![
                ProviderSnapshot {
                    id: ProviderId::ChatGptPlus,
                    display_name: label("ChatGPT Plus"),
                    short_code: label("Codex"),
                    source_health: SourceHealth::LiveLocal,
                    detected_path: Some("/Users/matt/.codex".to_owned()),
                    state: ProviderState::Active {
                        plan_label: label("ChatGPT Plus"),
                        windows: vec![short_5h, live_7d],
                        sparkline: vec![30],
                        top_attribution: None,
                    },
                },
                ProviderSnapshot {
                    id: ProviderId::GrokUltra,
                    display_name: label("Grok Ultra"),
                    short_code: label("Grok"),
                    source_health: SourceHealth::LiveLocal,
                    detected_path: Some("/Users/matt/.grok".to_owned()),
                    state: ProviderState::Active {
                        plan_label: label("Grok Ultra"),
                        windows: vec![solo_5h],
                        sparkline: vec![80],
                        top_attribution: None,
                    },
                },
            ],
        );

        // Advance 300s later so both 5h windows have reset while 7d continues cleanly.
        let advanced = advance_cached_snapshot(cached, captured + 300);
        assert_eq!(advanced.captured_at_unix_secs, captured);
        assert_eq!(advanced.active_count, 1);

        let codex = advanced
            .providers
            .iter()
            .find(|p| p.id == ProviderId::ChatGptPlus)
            .ok_or("missing codex")?;
        assert_eq!(codex.source_health, SourceHealth::SnapshotCache);
        let ProviderState::Active { windows, .. } = &codex.state else {
            return Err("codex should keep live 7d window".into());
        };
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].kind, WindowKind::Weekly7d);
        let updated_weekly_rem = windows[0]
            .resets_in_secs
            .ok_or("missing updated 7d reset")?;
        assert!(updated_weekly_rem.abs_diff(weekly_reset_rem - 300) <= 2);

        let grok = advanced
            .providers
            .iter()
            .find(|p| p.id == ProviderId::GrokUltra)
            .ok_or("missing grok")?;
        assert!(matches!(grok.state, ProviderState::Unconfigured { .. }));
        assert_eq!(grok.source_health, SourceHealth::DetectedNoApi);
        let bottleneck = advanced.bottleneck.ok_or("expected 7d bottleneck")?;
        assert_eq!(bottleneck.provider_id, ProviderId::ChatGptPlus);
        assert_eq!(bottleneck.window_kind, WindowKind::Weekly7d);
        Ok(())
    }

    #[test]
    fn advance_cached_snapshot_all_expired_clears_bottleneck() {
        use super::advance_cached_snapshot;

        let captured = 1_765_000_000;
        let solo_5h = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::new(1.0).unwrap_or(Ratio::ONE),
            Some(Ratio::new(0.99).unwrap_or(Ratio::ZERO)),
            WindowDuration::ROLLING_5H,
            Some(captured),
            None,
            None,
        );
        let cached = build_dashboard(
            captured,
            vec![ProviderSnapshot {
                id: ProviderId::GrokUltra,
                display_name: label("Grok Ultra"),
                short_code: label("Grok"),
                source_health: SourceHealth::LiveLocal,
                detected_path: Some("/Users/matt/.grok".to_owned()),
                state: ProviderState::Active {
                    plan_label: label("Grok Ultra"),
                    windows: vec![solo_5h],
                    sparkline: vec![100],
                    top_attribution: None,
                },
            }],
        );
        let advanced = advance_cached_snapshot(cached, captured + 300);
        assert_eq!(advanced.active_count, 0);
        assert!(advanced.bottleneck.is_none());
    }

    #[test]
    fn preserve_recent_live_on_timeout_keeps_live_windows_when_short_window_resets()
    -> Result<(), Box<dyn std::error::Error>> {
        let obs = 1_765_000_000;
        let short_5h = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::new(0.90).unwrap_or(Ratio::ZERO),
            Some(Ratio::new(0.99).unwrap_or(Ratio::ZERO)),
            WindowDuration::ROLLING_5H,
            Some(obs),
            None,
            None,
        );
        let reset_rem_5h = short_5h.resets_in_secs.ok_or("missing 5h reset")?;
        let live_7d = make_quota_window(
            WindowKind::Weekly7d,
            None,
            Ratio::new(0.40).unwrap_or(Ratio::ZERO),
            Some(Ratio::new(0.50).unwrap_or(Ratio::ZERO)),
            WindowDuration::WEEKLY_7D,
            Some(obs),
            None,
            None,
        );
        let orig_rem_7d = live_7d.resets_in_secs.ok_or("missing 7d reset")?;

        let live = build_dashboard(
            obs,
            vec![ProviderSnapshot {
                id: ProviderId::GrokUltra,
                display_name: label("Grok Ultra"),
                short_code: label("Grok"),
                source_health: SourceHealth::LiveLocal,
                detected_path: Some("/Users/matt/.grok".to_owned()),
                state: ProviderState::Active {
                    plan_label: label("Grok Ultra"),
                    windows: vec![short_5h, live_7d],
                    sparkline: vec![90, 40],
                    top_attribution: None,
                },
            }],
        );

        let dt = reset_rem_5h + 5;
        let retry = preserve_recent_live_on_timeout(
            Some(&live),
            timed_out_grok_at(obs + dt),
            obs + dt,
            600,
        );
        assert_eq!(retry.active_count, 1);
        assert_eq!(retry.degraded_count, 0);
        assert_eq!(
            retry.providers[0].source_health,
            SourceHealth::SnapshotCache
        );
        let ProviderState::Active { windows, .. } = &retry.providers[0].state else {
            return Err("expected weekly window to survive 5h reset".into());
        };
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].kind, WindowKind::Weekly7d);
        let rem_after = windows[0].resets_in_secs.ok_or("missing 7d reset")?;
        assert!(rem_after.abs_diff(orig_rem_7d - dt) <= 2);
        Ok(())
    }

    #[test]
    fn probe_all_normalizes_fast_provider_reset_while_waiting_for_slow_provider()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::fs_adapter::RealFileSystem;
        use crate::probe_all;
        use pace_core::{Clock, CommandError, CommandOutput, CommandRunner};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        use std::time::{Duration, Instant};

        struct AdvancingClock {
            now: Arc<AtomicU64>,
        }
        impl Clock for AdvancingClock {
            fn now_unix_secs(&self) -> u64 {
                self.now.load(Ordering::Acquire)
            }
        }

        struct SkewRunner {
            now: Arc<AtomicU64>,
            agy_returned: Arc<AtomicBool>,
        }
        impl CommandRunner for SkewRunner {
            fn run(
                &self,
                program: &str,
                _args: &[&str],
                _timeout_ms: u64,
            ) -> Result<CommandOutput, CommandError> {
                if program == "agy" {
                    self.agy_returned.store(true, Ordering::Release);
                    return Ok(CommandOutput {
                        exit_code: 0,
                        stdout: r#"{
                          "status": "SUCCESS",
                          "command": {
                            "data": {
                              "groups": [{
                                "name": "Gemini",
                                "buckets": [
                                  {"window": "5h", "disabled": false, "remaining_fraction": 0.1, "reset_time": "2025-12-06T05:46:42Z"},
                                  {"window": "weekly", "disabled": false, "remaining_fraction": 0.7, "reset_time": "2025-12-07T09:33:20Z"}
                                ]
                              }]
                            }
                          }
                        }"#.to_owned(),
                        stderr: String::new(),
                    });
                }
                if program == "grok" {
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while !self.agy_returned.load(Ordering::Acquire) && Instant::now() < deadline {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    // Allow google_ultra thread to capture its completion timestamp before advancing the shared clock.
                    std::thread::sleep(Duration::from_millis(20));
                    self.now.store(1_765_000_015, Ordering::Release);
                    return Err(CommandError::TimedOut {
                        program: "grok".to_owned(),
                        timeout_ms: 15_000,
                    });
                }
                Err(CommandError::NotFound(program.to_owned()))
            }
        }

        let tmp = tempfile::TempDir::new()?;
        std::fs::create_dir_all(tmp.path().join(".gemini"))?;
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let shared_now = Arc::new(AtomicU64::new(1_765_000_000));
        let agy_returned = Arc::new(AtomicBool::new(false));
        let clock = AdvancingClock {
            now: Arc::clone(&shared_now),
        };
        let cmd = SkewRunner {
            now: shared_now,
            agy_returned,
        };

        let dashboard = probe_all(&fs, &cmd, &clock);
        assert_eq!(dashboard.captured_at_unix_secs, 1_765_000_015);
        let google = dashboard
            .providers
            .iter()
            .find(|p| p.id == ProviderId::GoogleUltra)
            .ok_or("missing google")?;
        let ProviderState::Active { windows, .. } = &google.state else {
            return Err("google weekly window should remain active".into());
        };
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].kind, WindowKind::Weekly7d);
        let rem = windows[0].resets_in_secs.ok_or("missing weekly reset")?;
        assert!(rem.abs_diff(100_000 - 15) <= 2);
        Ok(())
    }

    struct OauthUsageRunner {
        pct: f64,
        curl_calls: std::sync::atomic::AtomicUsize,
    }

    impl pace_core::CommandRunner for OauthUsageRunner {
        fn run(
            &self,
            program: &str,
            _args: &[&str],
            _timeout_ms: u64,
        ) -> Result<pace_core::CommandOutput, pace_core::CommandError> {
            Err(pace_core::CommandError::NotFound(program.to_owned()))
        }

        fn run_with_stdin(
            &self,
            program: &str,
            _args: &[&str],
            _stdin: &str,
            _timeout_ms: u64,
        ) -> Result<pace_core::CommandOutput, pace_core::CommandError> {
            if program == "curl" {
                self.curl_calls
                    .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                return Ok(pace_core::CommandOutput {
                    exit_code: 0,
                    stdout: format!(
                        "{{\"five_hour\":{{\"utilization\":{:.1},\"resets_at\":\"2026-12-18T20:00:00Z\"}}}}\n__PACE_HTTP_STATUS__:200\n",
                        self.pct
                    ),
                    stderr: String::new(),
                });
            }
            Err(pace_core::CommandError::NotFound(program.to_owned()))
        }
    }

    #[test]
    fn cached_dashboard_snapshot_invalidates_immediately_on_claude_oauth_change_or_signout()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{load_cached_snapshot_at, probe_system_cached_with};
        use crate::fs_adapter::RealFileSystem;
        use pace_core::VirtualClock;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let tmp = tempfile::TempDir::new()?;
        let claude_dir = tmp.path().join(".claude");
        let cache_root = tmp.path().join(".cache");
        std::fs::create_dir_all(&claude_dir)?;
        std::fs::create_dir_all(&cache_root)?;
        let cred_file = crate::claude_pro::test_credentials_path(&claude_dir);
        std::fs::write(
            &cred_file,
            r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-account-a","expiresAt":1900000000000,"subscriptionType":"pro"}}"#,
        )?;
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let now = 1_797_600_000;

        let cmd_a = OauthUsageRunner {
            pct: 25.0,
            curl_calls: AtomicUsize::new(0),
        };
        let snap_a = probe_system_cached_with(
            &fs,
            &cmd_a,
            &VirtualClock::new(now),
            30,
            Some(&cache_root),
            false,
        );
        assert_eq!(cmd_a.curl_calls.load(Ordering::Acquire), 1);
        assert_eq!(snap_a.active_count, 1);

        // Same account within 30s hits `last-snapshot.json` with zero additional curl calls.
        let cached_a = probe_system_cached_with(
            &fs,
            &cmd_a,
            &VirtualClock::new(now + 10),
            30,
            Some(&cache_root),
            false,
        );
        assert_eq!(cmd_a.curl_calls.load(Ordering::Acquire), 1);
        assert_eq!(cached_a.active_count, 1);

        // Switching accounts within 30s invalidates `last-snapshot.json` immediately.
        std::fs::write(
            &cred_file,
            r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat01-account-b","expiresAt":1900000000000,"subscriptionType":"max"}}"#,
        )?;
        assert!(
            load_cached_snapshot_at(&fs, &cmd_a, &VirtualClock::new(now + 12), 30, false).is_none()
        );
        let cmd_b = OauthUsageRunner {
            pct: 71.0,
            curl_calls: AtomicUsize::new(0),
        };
        let snap_b = probe_system_cached_with(
            &fs,
            &cmd_b,
            &VirtualClock::new(now + 12),
            30,
            Some(&cache_root),
            false,
        );
        assert_eq!(cmd_b.curl_calls.load(Ordering::Acquire), 1);
        let claude_b = snap_b
            .providers
            .iter()
            .find(|p| p.id == ProviderId::ClaudePro)
            .ok_or("missing claude")?;
        let ProviderState::Active { windows, .. } = &claude_b.state else {
            return Err("expected Account B active snapshot".into());
        };
        assert!((windows[0].used.get() - 0.71).abs() < 1e-4);

        // Signing out invalidates `last-snapshot.json` immediately as well.
        std::fs::remove_file(&cred_file)?;
        assert!(
            load_cached_snapshot_at(&fs, &cmd_b, &VirtualClock::new(now + 15), 86_400, false)
                .is_none()
        );
        Ok(())
    }
}
