//! Opt-in read-only `OpenRouter` balance adapter querying `/api/v1/key` and `/api/v1/credits`
//! via stdin-piped `curl --disable -K -` with keys stored strictly in the OS secret store.

use crate::cache::{
    default_duration_for_kind, elapsed_from_reset, make_degraded, parse_rfc3339_unix, static_label,
};
use crate::registry::{ProviderProbeContext, ProviderProbeOutcome};
use crate::tier_b_balance::{
    TierBFetchError, TierBSlotRequest, auth_index_detected_path, build_detected_balance_snapshot,
    build_exhausted_balance_snapshot, fetch_bearer_json, outcome_from_slots, probe_missing_tier_b,
    probe_tier_b_slot, slots_for_provider, validate_opt_non_negative,
};
use pace_core::{
    CommandRunner, ProviderId, ProviderSnapshot, ProviderState, QuotaModel, Ratio, RefreshAttempt,
    SourceHealth, UsdAmount, WindowKind, pacing::make_quota_window,
};
use serde::{Deserialize, Serialize};

pub(crate) const OPENROUTER_KEY_URL: &str = "https://openrouter.ai/api/v1/key";
pub(crate) const OPENROUTER_CREDITS_URL: &str = "https://openrouter.ai/api/v1/credits";
const OPENROUTER_CRED_TAG: &str = "openrouter";
const OPENROUTER_MISSING_HINT: &str =
    "Run `pace auth set openrouter` to track OpenRouter key limits or credits.";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct OpenRouterBalancePayload {
    limit: Option<f64>,
    limit_remaining: Option<f64>,
    limit_reset: Option<String>,
    usage: Option<f64>,
    usage_monthly: Option<f64>,
    total_credits: Option<f64>,
    total_usage: Option<f64>,
    is_free_tier: bool,
}

#[derive(Debug, Deserialize)]
struct OpenRouterKeyEnvelope {
    data: OpenRouterKeyData,
}

#[derive(Debug, Deserialize)]
struct OpenRouterKeyData {
    #[serde(default)]
    limit: Option<f64>,
    #[serde(default)]
    limit_remaining: Option<f64>,
    #[serde(default)]
    limit_reset: Option<String>,
    #[serde(default)]
    usage: Option<f64>,
    #[serde(default)]
    usage_monthly: Option<f64>,
    #[serde(default)]
    is_free_tier: bool,
}

#[derive(Debug, Deserialize)]
struct OpenRouterCreditsEnvelope {
    data: OpenRouterCreditsData,
}

#[derive(Debug, Deserialize)]
struct OpenRouterCreditsData {
    #[serde(default)]
    total_credits: Option<f64>,
    #[serde(default)]
    total_usage: Option<f64>,
}

fn parse_key_response(body: &str) -> Result<OpenRouterBalancePayload, TierBFetchError> {
    let env: OpenRouterKeyEnvelope = serde_json::from_str(body)
        .map_err(|_| TierBFetchError::Transient("invalid OpenRouter balance payload".to_owned()))?;
    let limit = validate_opt_non_negative(env.data.limit, "invalid OpenRouter balance payload")?;
    let usage = validate_opt_non_negative(env.data.usage, "invalid OpenRouter balance payload")?;
    let usage_monthly =
        validate_opt_non_negative(env.data.usage_monthly, "invalid OpenRouter balance payload")?;
    if let Some(rem) = env.data.limit_remaining
        && !rem.is_finite()
    {
        return Err(TierBFetchError::Transient(
            "invalid OpenRouter balance payload".to_owned(),
        ));
    }
    Ok(OpenRouterBalancePayload {
        limit,
        limit_remaining: env.data.limit_remaining,
        limit_reset: env.data.limit_reset,
        usage,
        usage_monthly,
        total_credits: None,
        total_usage: None,
        is_free_tier: env.data.is_free_tier,
    })
}

fn parse_credits_response(body: &str) -> Result<(Option<f64>, Option<f64>), TierBFetchError> {
    let env: OpenRouterCreditsEnvelope = serde_json::from_str(body)
        .map_err(|_| TierBFetchError::Transient("invalid OpenRouter credits payload".to_owned()))?;
    let total_credits =
        validate_opt_non_negative(env.data.total_credits, "invalid OpenRouter credits payload")?;
    let total_usage =
        validate_opt_non_negative(env.data.total_usage, "invalid OpenRouter credits payload")?;
    Ok((total_credits, total_usage))
}

fn fetch_openrouter_balance(
    cmd: &dyn CommandRunner,
    secret: &str,
) -> Result<OpenRouterBalancePayload, TierBFetchError> {
    let (status, body) = fetch_bearer_json(cmd, OPENROUTER_KEY_URL, secret)?;
    match status {
        401 | 403 => return Err(TierBFetchError::Unauthorized(status)),
        429 => return Err(TierBFetchError::RateLimited),
        200 => {}
        other => return Err(TierBFetchError::Transient(format!("HTTP {other}"))),
    }
    let mut payload = parse_key_response(&body)?;
    if payload.limit.is_some() {
        return Ok(payload);
    }

    let (cred_status, cred_body) = fetch_bearer_json(cmd, OPENROUTER_CREDITS_URL, secret)?;
    match cred_status {
        200 => {
            let (total_credits, total_usage) = parse_credits_response(&cred_body)?;
            payload.total_credits = total_credits;
            payload.total_usage = total_usage;
        }
        401 => return Err(TierBFetchError::Unauthorized(401)),
        429 => return Err(TierBFetchError::RateLimited),
        // Non-management keys may return 403/404 on /credits; stay honest with DetectedNoApi.
        _ => {}
    }
    Ok(payload)
}

fn build_key_limit_snapshot(
    payload: &OpenRouterBalancePayload,
    limit: f64,
    fetched_at: u64,
    now_secs: u64,
    source_health: SourceHealth,
    last_attempt: Option<RefreshAttempt>,
    detected_path: Option<String>,
) -> ProviderSnapshot {
    let used_usd = payload
        .limit_remaining
        .filter(|r| r.is_finite())
        .map(|rem| {
            if rem < 0.0 {
                limit
            } else {
                (limit - rem).max(0.0)
            }
        })
        .or_else(|| payload.usage.filter(|u| u.is_finite() && *u >= 0.0));
    let Some(used_usd) = used_usd else {
        return make_degraded(
            ProviderId::OpenRouter,
            detected_path,
            "OpenRouter key limit is missing usage data",
        )
        .with_last_attempt(last_attempt);
    };
    let Ok(used) = Ratio::clamped(used_usd / limit) else {
        return make_degraded(
            ProviderId::OpenRouter,
            detected_path,
            "invalid OpenRouter usage ratio",
        )
        .with_last_attempt(last_attempt);
    };
    let kind = match payload.limit_reset.as_deref() {
        Some("daily") => WindowKind::DailyApi,
        Some("weekly") => WindowKind::Weekly7d,
        _ => WindowKind::Monthly,
    };
    let duration = default_duration_for_kind(kind);
    // Only compute elapsed/reset when upstream supplies a parseable future timestamp.
    let resets_at = payload
        .limit_reset
        .as_deref()
        .and_then(parse_rfc3339_unix)
        .filter(|&ts| ts > now_secs);
    let elapsed = resets_at.and_then(|ts| elapsed_from_reset(ts, duration, now_secs));
    let window = make_quota_window(
        kind,
        Some(static_label("Key limit")),
        used,
        elapsed,
        duration,
        Some(fetched_at),
        UsdAmount::new(used_usd).ok(),
        UsdAmount::new(limit).ok(),
    )
    .with_resets_at(resets_at);
    let plan_label = if payload.is_free_tier {
        "OpenRouter Free"
    } else {
        "OpenRouter"
    };
    ProviderSnapshot {
        id: ProviderId::OpenRouter,
        display_name: static_label(ProviderId::OpenRouter.display_name()),
        short_code: static_label(ProviderId::OpenRouter.short_code()),
        account_label: None,
        account_active: None,
        source_health,
        detected_path,
        state: ProviderState::Active {
            plan_label: static_label(plan_label),
            windows: vec![window],
            sparkline: Vec::new(),
            allowance_history: Vec::new(),
            top_attribution: None,
        },
        last_attempt,
        reset_tokens: None,
        quota_model: Some(QuotaModel::CreditBalance),
    }
}

fn build_credits_snapshot(
    total_credits: f64,
    total_usage: f64,
    fetched_at: u64,
    source_health: SourceHealth,
    last_attempt: Option<RefreshAttempt>,
    detected_path: Option<String>,
) -> Option<ProviderSnapshot> {
    if !total_credits.is_finite()
        || total_credits <= 0.0
        || !total_usage.is_finite()
        || total_usage < 0.0
    {
        return None;
    }
    let used = Ratio::clamped(total_usage / total_credits).ok()?;
    let window = make_quota_window(
        WindowKind::Monthly,
        Some(static_label("Credits")),
        used,
        None,
        default_duration_for_kind(WindowKind::Monthly),
        Some(fetched_at),
        UsdAmount::new(total_usage).ok(),
        UsdAmount::new(total_credits).ok(),
    );
    Some(ProviderSnapshot {
        id: ProviderId::OpenRouter,
        display_name: static_label(ProviderId::OpenRouter.display_name()),
        short_code: static_label(ProviderId::OpenRouter.short_code()),
        account_label: None,
        account_active: None,
        source_health,
        detected_path,
        state: ProviderState::Active {
            plan_label: static_label("OpenRouter Credits"),
            windows: vec![window],
            sparkline: Vec::new(),
            allowance_history: Vec::new(),
            top_attribution: None,
        },
        last_attempt,
        reset_tokens: None,
        quota_model: Some(QuotaModel::CreditBalance),
    })
}

fn build_openrouter_snapshot(
    payload: &OpenRouterBalancePayload,
    fetched_at: u64,
    now_secs: u64,
    source_health: SourceHealth,
    last_attempt: Option<RefreshAttempt>,
    detected_path: Option<String>,
) -> ProviderSnapshot {
    if let Some(limit) = payload.limit.filter(|l| l.is_finite()) {
        if limit <= 0.0 {
            let plan_label = if payload.is_free_tier {
                "OpenRouter Free"
            } else {
                "OpenRouter"
            };
            return build_exhausted_balance_snapshot(
                ProviderId::OpenRouter,
                plan_label,
                "Key limit",
                fetched_at,
                source_health,
                last_attempt,
            );
        }
        return build_key_limit_snapshot(
            payload,
            limit,
            fetched_at,
            now_secs,
            source_health,
            last_attempt,
            detected_path,
        );
    }

    if let (Some(total_credits), Some(total_usage)) = (payload.total_credits, payload.total_usage)
        && let Some(snap) = build_credits_snapshot(
            total_credits,
            total_usage,
            fetched_at,
            source_health,
            last_attempt,
            detected_path.clone(),
        )
    {
        return snap;
    }

    let hint = payload
        .usage_monthly
        .filter(|u| u.is_finite() && *u >= 0.0)
        .map(|monthly| {
            format!(
                "OpenRouter key verified (${monthly:.2} monthly usage); set a key limit on OpenRouter to enable a quota meter."
            )
        })
        .or_else(|| {
            payload.usage.filter(|u| u.is_finite() && *u >= 0.0).map(|usage| {
                format!(
                    "OpenRouter key verified (${usage:.2} total usage); set a key limit on OpenRouter to enable a quota meter."
                )
            })
        })
        .unwrap_or_else(|| {
            "OpenRouter key verified; set a key limit on OpenRouter to enable a quota meter."
                .to_owned()
        });
    build_detected_balance_snapshot(ProviderId::OpenRouter, &hint, detected_path)
}

/// Probes all configured `OpenRouter` slots in `ctx.auth_index` (or falls back to `usage.json` /
/// unconfigured hint when no slot exists).
#[must_use]
pub fn probe_slots(ctx: &ProviderProbeContext<'_>) -> ProviderProbeOutcome {
    let slots = slots_for_provider(ctx.auth_index, ProviderId::OpenRouter);
    if slots.is_empty() {
        return probe_missing_tier_b(ctx, ProviderId::OpenRouter, OPENROUTER_MISSING_HINT);
    }
    let detected_path = auth_index_detected_path(ctx.fs);
    let now_secs = ctx.clock.now_unix_secs();
    let snaps: Vec<ProviderSnapshot> = slots
        .into_iter()
        .map(|entry| {
            let req = TierBSlotRequest {
                provider: ProviderId::OpenRouter,
                cred_tag: OPENROUTER_CRED_TAG,
                entry,
                slot_key: &entry.account_label,
                detected_path: detected_path.clone(),
            };
            probe_tier_b_slot(
                ctx,
                &req,
                |secret| fetch_openrouter_balance(ctx.cmd, secret),
                |payload, fetched_at, health, attempt| {
                    build_openrouter_snapshot(
                        payload,
                        fetched_at,
                        now_secs,
                        health,
                        attempt,
                        detected_path.clone(),
                    )
                },
            )
        })
        .collect();
    outcome_from_slots(ProviderId::OpenRouter, snaps)
}

#[cfg(test)]
mod tests {
    use super::{OPENROUTER_CREDITS_URL, OPENROUTER_KEY_URL, probe_slots};
    use crate::cache::CacheLoad;
    use crate::fs_adapter::RealFileSystem;
    use crate::registry::ProviderProbeContext;
    use crate::secret_store::{AuthIndex, AuthIndexEntry, provider_balance_cache_files};
    use crate::tier_b_balance::test_support::{MockSecretStore, StubCurlRunner};
    use pace_core::{
        PaceStatus, ProviderId, ProviderState, RefreshAttemptKind, SecretStore, SecretStoreError,
        SourceHealth, VirtualClock, WindowKind,
    };
    use tempfile::TempDir;

    fn ctx_with<'a>(
        fs: &'a RealFileSystem,
        cmd: &'a StubCurlRunner,
        clock: &'a VirtualClock,
        store: &'a MockSecretStore,
        auth_index: &'a AuthIndex,
        cache_root: Option<&'a std::path::Path>,
        force_live: bool,
    ) -> ProviderProbeContext<'a> {
        ProviderProbeContext {
            fs,
            cmd,
            clock,
            cache: &CacheLoad::Missing,
            persist_cache_root: cache_root,
            allow_macos_keychain: false,
            force_live,
            secret_store: store,
            auth_index,
        }
    }

    fn single_index(account: &str) -> Result<AuthIndex, Box<dyn std::error::Error>> {
        let mut idx = AuthIndex::default();
        idx.upsert(AuthIndexEntry {
            provider_id: ProviderId::OpenRouter,
            account_label: account.to_owned(),
            region: None,
            updated_at_unix_secs: 1_765_000_000,
            revision: 0,
        })?;
        Ok(idx)
    }

    #[test]
    fn openrouter_unconfigured_key_limit_exhausted_and_credits_fallback()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = StubCurlRunner::new();
        let clock = VirtualClock::new(1_765_000_000);
        let store = MockSecretStore::new();
        let empty = AuthIndex::default();

        let unconf = probe_slots(&ctx_with(&fs, &cmd, &clock, &store, &empty, None, false));
        assert!(matches!(
            unconf.snapshot.state,
            ProviderState::Unconfigured { .. }
        ));
        assert_eq!(unconf.snapshot.source_health, SourceHealth::Missing);
        assert_eq!(cmd.calls().len(), 0);

        let idx = single_index("default")?;
        store.insert(ProviderId::OpenRouter, "default", "sk-or-test-secret-01");

        // Key limit with parseable future reset timestamp.
        cmd.on_url(
            OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":20.0,"limit_remaining":15.0,"limit_reset":"2026-01-01T00:00:00Z","usage":5.0,"is_free_tier":false}}"#,
        );
        let lim = probe_slots(&ctx_with(&fs, &cmd, &clock, &store, &idx, None, true));
        let ProviderState::Active { windows, .. } = &lim.snapshot.state else {
            return Err("expected active key-limit state".into());
        };
        assert_eq!(windows[0].kind, WindowKind::Monthly);
        assert_eq!(windows[0].used.percent_rounded(), 25);
        assert!(windows[0].elapsed.is_none() || windows[0].resets_at_unix_secs.is_some());

        // Exhausted key limit without reset timestamp -> Exhausted (no fake ETA).
        cmd.on_url(
            OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":10.0,"limit_remaining":-1.5,"limit_reset":"monthly"}}"#,
        );
        let exh = probe_slots(&ctx_with(&fs, &cmd, &clock, &store, &idx, None, true));
        let ProviderState::Active { windows, .. } = &exh.snapshot.state else {
            return Err("expected exhausted active state".into());
        };
        assert_eq!(windows[0].used.percent_rounded(), 100);
        assert_eq!(windows[0].pace, PaceStatus::Exhausted);
        assert!(windows[0].elapsed.is_none());

        // Explicit $0.00 key limit returns Exhausted without falling through to /api/v1/credits.
        let calls_before_zero = cmd.calls().len();
        cmd.on_url(
            OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":0.0,"limit_remaining":0.0}}"#,
        );
        let zero = probe_slots(&ctx_with(&fs, &cmd, &clock, &store, &idx, None, true));
        let ProviderState::Active { windows, .. } = &zero.snapshot.state else {
            return Err("expected exhausted active state for limit 0.0".into());
        };
        assert_eq!(windows[0].used.percent_rounded(), 100);
        assert_eq!(windows[0].pace, PaceStatus::Exhausted);
        assert!(windows[0].elapsed.is_none());
        assert_eq!(cmd.calls().len(), calls_before_zero + 1);

        // Unlimited key falls back to /api/v1/credits.
        cmd.on_url(
            OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":null,"usage_monthly":3.25}}"#,
        );
        cmd.on_url(
            OPENROUTER_CREDITS_URL,
            200,
            r#"{"data":{"total_credits":50.0,"total_usage":12.5}}"#,
        );
        let cred = probe_slots(&ctx_with(&fs, &cmd, &clock, &store, &idx, None, true));
        let ProviderState::Active {
            plan_label,
            windows,
            ..
        } = &cred.snapshot.state
        else {
            return Err("expected active credits state".into());
        };
        assert_eq!(plan_label.as_str(), "OpenRouter Credits");
        assert_eq!(windows[0].used.percent_rounded(), 25);
        assert!(windows[0].elapsed.is_none());
        assert_eq!(windows[0].pace, PaceStatus::Unknown);

        // Unlimited key + /credits 403 stays honest DetectedNoApi.
        cmd.on_url(OPENROUTER_CREDITS_URL, 403, r#"{"error":"forbidden"}"#);
        let det = probe_slots(&ctx_with(&fs, &cmd, &clock, &store, &idx, None, true));
        assert_eq!(det.snapshot.source_health, SourceHealth::DetectedNoApi);
        let ProviderState::Unconfigured { hint } = &det.snapshot.state else {
            return Err("expected DetectedNoApi unconfigured state".into());
        };
        assert!(hint.as_str().contains("$3.25 monthly usage"));
        Ok(())
    }

    #[test]
    fn openrouter_cache_and_rate_limit_grace() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = StubCurlRunner::new();
        let clock = VirtualClock::new(1_765_000_000);
        let store = MockSecretStore::new();
        let idx = single_index("default")?;
        store.insert(
            ProviderId::OpenRouter,
            "default",
            "sk-or-SENTINEL-SECRET-987654",
        );

        cmd.on_url(
            OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":20.0,"limit_remaining":10.0}}"#,
        );
        let first = probe_slots(&ctx_with(
            &fs,
            &cmd,
            &clock,
            &store,
            &idx,
            Some(&cache_root),
            false,
        ));
        assert_eq!(first.snapshot.source_health, SourceHealth::LiveLocal);
        assert_eq!(cmd.calls().len(), 1);

        // Fresh cache hit skips curl.
        let cached = probe_slots(&ctx_with(
            &fs,
            &cmd,
            &clock,
            &store,
            &idx,
            Some(&cache_root),
            false,
        ));
        assert_eq!(cached.snapshot.source_health, SourceHealth::SnapshotCache);
        assert_eq!(cmd.calls().len(), 1);

        // Force live + 429 retains grace-cached Active reading with RateLimited attempt.
        cmd.on_url(OPENROUTER_KEY_URL, 429, r#"{"error":"slow down"}"#);
        let rate_limited = probe_slots(&ctx_with(
            &fs,
            &cmd,
            &clock,
            &store,
            &idx,
            Some(&cache_root),
            true,
        ));
        assert!(matches!(
            rate_limited.snapshot.state,
            ProviderState::Active { .. }
        ));
        assert_eq!(
            rate_limited.snapshot.source_health,
            SourceHealth::SnapshotCache
        );
        assert_eq!(
            rate_limited.snapshot.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::RateLimited)
        );
        let calls_after_429 = cmd.calls().len();

        // Same key respects active 429 backoff without hitting curl again.
        let backed_off = probe_slots(&ctx_with(
            &fs,
            &cmd,
            &clock,
            &store,
            &idx,
            Some(&cache_root),
            true,
        ));
        assert_eq!(cmd.calls().len(), calls_after_429);
        assert_eq!(
            backed_off.snapshot.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::RateLimited)
        );

        // Rotating to a different key clears stale 429 backoff immediately.
        store.insert(ProviderId::OpenRouter, "default", "sk-or-NEW-KEY-AFTER-429");
        cmd.on_url(
            OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":50.0,"limit_remaining":40.0}}"#,
        );
        let rotated = probe_slots(&ctx_with(
            &fs,
            &cmd,
            &clock,
            &store,
            &idx,
            Some(&cache_root),
            false,
        ));
        assert_eq!(cmd.calls().len(), calls_after_429 + 1);
        assert_eq!(rotated.snapshot.source_health, SourceHealth::LiveLocal);
        Ok(())
    }

    #[test]
    fn openrouter_auth_rotation_store_errors_and_zero_secret_leak()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = StubCurlRunner::new();
        let clock = VirtualClock::new(1_765_000_000);
        let store = MockSecretStore::new();
        let idx = single_index("default")?;

        // 401 never serves cached balance and clears backoff on key rotation.
        let rotated = "sk-or-ROTATED-SECRET-111222";
        store.insert(ProviderId::OpenRouter, "default", rotated);
        cmd.on_url(OPENROUTER_KEY_URL, 401, &format!("bad key {rotated}"));
        let unauth = probe_slots(&ctx_with(
            &fs,
            &cmd,
            &clock,
            &store,
            &idx,
            Some(&cache_root),
            true,
        ));
        assert!(matches!(
            unauth.snapshot.state,
            ProviderState::Degraded { .. }
        ));
        assert_eq!(
            unauth.snapshot.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::AuthExpired)
        );

        // Zero secret leaks in args, snapshot JSON, Debug, or persisted cache/backoff files.
        for (_, args, _) in cmd.calls() {
            for arg in args {
                assert!(!arg.contains(rotated));
            }
        }
        let json = serde_json::to_string(&unauth.snapshot)?;
        let dbg = format!("{:?}", unauth.snapshot);
        assert!(!json.contains(rotated));
        assert!(!dbg.contains(rotated));
        let Some([bal_file, bo_file]) = provider_balance_cache_files(ProviderId::OpenRouter) else {
            return Err("missing cache file names".into());
        };
        for name in [bal_file, bo_file] {
            let p = cache_root.join("pace").join(name);
            if p.exists() {
                let raw = std::fs::read_to_string(p)?;
                assert!(!raw.contains(rotated));
            }
        }

        // Rotating to a valid key clears unauthorized backoff immediately.
        let valid2 = "sk-or-VALID-AGAIN-333444";
        store.insert(ProviderId::OpenRouter, "default", valid2);
        cmd.on_url(
            OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":40.0,"limit_remaining":30.0}}"#,
        );
        let recovered = probe_slots(&ctx_with(
            &fs,
            &cmd,
            &clock,
            &store,
            &idx,
            Some(&cache_root),
            false,
        ));
        assert!(matches!(
            recovered.snapshot.state,
            ProviderState::Active { .. }
        ));

        // Secret-store errors map cleanly to Degraded.
        store.set_error(Some(SecretStoreError::PermissionDenied(
            "denied".to_owned(),
        )));
        let denied = probe_slots(&ctx_with(&fs, &cmd, &clock, &store, &idx, None, true));
        assert_eq!(
            denied.snapshot.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::KeychainDenied)
        );
        store.set_error(None);
        let _ = store.delete(ProviderId::OpenRouter, "default");
        let missing = probe_slots(&ctx_with(&fs, &cmd, &clock, &store, &idx, None, true));
        assert_eq!(
            missing.snapshot.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::AuthExpired)
        );
        Ok(())
    }
}
