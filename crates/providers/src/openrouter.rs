//! Opt-in read-only `OpenRouter` balance adapter querying `/api/v1/key` and `/api/v1/credits`
//! via stdin-piped `curl --disable -K -` with keys stored strictly in the OS secret store.

use crate::cache::{
    default_duration_for_kind, elapsed_from_reset, make_degraded, parse_rfc3339_unix, static_label,
};
use crate::registry::{ProviderProbeContext, ProviderProbeOutcome};
use crate::tier_b_balance::{
    TierBFetchError, TierBSlotRequest, auth_index_detected_path, build_active_balance_snapshot,
    build_exhausted_balance_snapshot, fetch_bearer_json, outcome_from_slots, probe_missing_tier_b,
    probe_tier_b_slot, slots_for_provider, validate_opt_non_negative,
};
use pace_core::{
    CommandRunner, CreditBalanceEntry, NonEmptyLabel, ProviderId, ProviderSnapshot, ProviderState,
    QuotaModel, Ratio, RefreshAttempt, SourceHealth, UsdAmount, WindowDuration, WindowKind,
    pacing::make_quota_window,
};
use serde::{Deserialize, Serialize};

pub(crate) const OPENROUTER_KEY_URL: &str = "https://openrouter.ai/api/v1/key";
pub(crate) const OPENROUTER_CREDITS_URL: &str = "https://openrouter.ai/api/v1/credits";
const OPENROUTER_CRED_TAG: &str = "openrouter";
const OPENROUTER_MISSING_HINT: &str =
    "Run `pace auth set openrouter` to track OpenRouter key limits or credits.";

/// Normalized reset schedule persisted in non-secret cache (never stores raw upstream text).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum OpenRouterResetSchedule {
    Daily,
    Weekly,
    Monthly,
    Timestamp { resets_at_unix_secs: u64 },
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct OpenRouterBalancePayload {
    limit: Option<f64>,
    limit_remaining: Option<f64>,
    limit_reset: Option<OpenRouterResetSchedule>,
    usage: Option<f64>,
    usage_daily: Option<f64>,
    usage_weekly: Option<f64>,
    usage_monthly: Option<f64>,
    #[serde(default)]
    include_byok_in_limit: bool,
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
    #[serde(default, deserialize_with = "deserialize_reset_schedule")]
    limit_reset: Option<OpenRouterResetSchedule>,
    #[serde(default)]
    usage: Option<f64>,
    #[serde(default)]
    usage_daily: Option<f64>,
    #[serde(default)]
    usage_weekly: Option<f64>,
    #[serde(default)]
    usage_monthly: Option<f64>,
    #[serde(default)]
    include_byok_in_limit: bool,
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

fn deserialize_reset_schedule<'de, D>(
    deserializer: D,
) -> Result<Option<OpenRouterResetSchedule>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<String>::deserialize(deserializer)?;
    Ok(normalize_reset_schedule(raw.as_deref()))
}

fn format_usd_amount_note(amount: f64) -> String {
    if amount == 0.0 {
        "$0.00".to_owned()
    } else if amount > 0.0 && amount < 0.0001 {
        "<$0.0001".to_owned()
    } else if amount < 0.01 {
        format!("${amount:.4}")
    } else {
        format!("${amount:.2}")
    }
}

fn normalize_reset_schedule(raw: Option<&str>) -> Option<OpenRouterResetSchedule> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(match trimmed.to_ascii_lowercase().as_str() {
        "daily" => OpenRouterResetSchedule::Daily,
        "weekly" => OpenRouterResetSchedule::Weekly,
        "monthly" => OpenRouterResetSchedule::Monthly,
        _ => parse_rfc3339_unix(trimmed).map_or(OpenRouterResetSchedule::Unknown, |ts| {
            OpenRouterResetSchedule::Timestamp {
                resets_at_unix_secs: ts,
            }
        }),
    })
}

fn parse_key_response(body: &str) -> Result<OpenRouterBalancePayload, TierBFetchError> {
    let env: OpenRouterKeyEnvelope = serde_json::from_str(body)
        .map_err(|_| TierBFetchError::Transient("invalid OpenRouter balance payload".to_owned()))?;
    let msg = "invalid OpenRouter balance payload";
    let limit = validate_opt_non_negative(env.data.limit, msg)?;
    let usage = validate_opt_non_negative(env.data.usage, msg)?;
    let usage_daily = validate_opt_non_negative(env.data.usage_daily, msg)?;
    let usage_weekly = validate_opt_non_negative(env.data.usage_weekly, msg)?;
    let usage_monthly = validate_opt_non_negative(env.data.usage_monthly, msg)?;
    if let Some(rem) = env.data.limit_remaining
        && !rem.is_finite()
    {
        return Err(TierBFetchError::Transient(msg.to_owned()));
    }
    Ok(OpenRouterBalancePayload {
        limit,
        limit_remaining: env.data.limit_remaining,
        limit_reset: env.data.limit_reset,
        usage,
        usage_daily,
        usage_weekly,
        usage_monthly,
        include_byok_in_limit: env.data.include_byok_in_limit,
        total_credits: None,
        total_usage: None,
        is_free_tier: env.data.is_free_tier,
    })
}

fn parse_credits_response(body: &str) -> Result<(f64, f64), TierBFetchError> {
    let env: OpenRouterCreditsEnvelope = serde_json::from_str(body)
        .map_err(|_| TierBFetchError::Transient("invalid OpenRouter credits payload".to_owned()))?;
    let msg = "incomplete OpenRouter credits payload";
    let Some(total_credits) = validate_opt_non_negative(env.data.total_credits, msg)? else {
        return Err(TierBFetchError::Transient(msg.to_owned()));
    };
    let Some(total_usage) = validate_opt_non_negative(env.data.total_usage, msg)? else {
        return Err(TierBFetchError::Transient(msg.to_owned()));
    };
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
            payload.total_credits = Some(total_credits);
            payload.total_usage = Some(total_usage);
        }
        401 => return Err(TierBFetchError::Unauthorized(401)),
        429 => return Err(TierBFetchError::RateLimited),
        // Non-management keys explicitly receive 403/404 on `/credits`; stay honest without
        // swallowing transient 5xx upstream outages.
        403 | 404 => {}
        other => return Err(TierBFetchError::Transient(format!("HTTP {other}"))),
    }
    Ok(payload)
}

fn used_from_period_fallback(payload: &OpenRouterBalancePayload) -> Option<f64> {
    if payload.include_byok_in_limit {
        return None;
    }
    let raw = match payload.limit_reset {
        None => payload.usage,
        Some(OpenRouterResetSchedule::Daily) => payload.usage_daily,
        Some(OpenRouterResetSchedule::Weekly) => payload.usage_weekly,
        Some(OpenRouterResetSchedule::Monthly) => payload.usage_monthly,
        Some(OpenRouterResetSchedule::Timestamp { .. } | OpenRouterResetSchedule::Unknown) => None,
    };
    raw.filter(|u| u.is_finite() && *u >= 0.0)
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
        .or_else(|| used_from_period_fallback(payload));
    let Some(used_usd) = used_usd else {
        return make_degraded(
            ProviderId::OpenRouter,
            detected_path,
            "OpenRouter key limit is missing period-matching usage data",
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
    let (kind, resets_at) = match payload.limit_reset {
        Some(OpenRouterResetSchedule::Daily) => (WindowKind::DailyApi, None),
        Some(OpenRouterResetSchedule::Weekly) => (WindowKind::Weekly7d, None),
        Some(OpenRouterResetSchedule::Monthly) => (WindowKind::Monthly, None),
        Some(OpenRouterResetSchedule::Timestamp {
            resets_at_unix_secs,
        }) => {
            if resets_at_unix_secs <= now_secs {
                return make_degraded(
                    ProviderId::OpenRouter,
                    detected_path,
                    "OpenRouter key limit window expired; refreshing",
                )
                .with_last_attempt(last_attempt);
            }
            (WindowKind::Balance, Some(resets_at_unix_secs))
        }
        None | Some(OpenRouterResetSchedule::Unknown) => (WindowKind::Balance, None),
    };
    let duration = default_duration_for_kind(kind);
    // Only derive elapsed when both cadence duration and a future reset timestamp are known.
    let elapsed = match (kind, resets_at) {
        (WindowKind::Balance, _) | (_, None) => None,
        (_, Some(ts)) => elapsed_from_reset(ts, duration, now_secs),
    };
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
    let remaining = (limit - used_usd).max(0.0);
    let credit_balances =
        CreditBalanceEntry::new("USD", Some(remaining), None, None, None, Some(fetched_at))
            .into_iter()
            .collect();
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
        credit_balances,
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
        || total_credits < 0.0
        || !total_usage.is_finite()
        || total_usage < 0.0
    {
        return None;
    }
    let remaining = total_credits - total_usage;
    let credit_balances =
        CreditBalanceEntry::new("USD", Some(remaining), None, None, None, Some(fetched_at))
            .into_iter()
            .collect();
    let (used, cost_usd, budget_usd) = if total_credits <= 0.0 {
        (Ratio::ONE, None, None)
    } else if remaining <= 0.0 {
        (
            Ratio::ONE,
            UsdAmount::new(total_usage).ok(),
            UsdAmount::new(total_credits).ok(),
        )
    } else {
        (
            Ratio::clamped(total_usage / total_credits).ok()?,
            UsdAmount::new(total_usage).ok(),
            UsdAmount::new(total_credits).ok(),
        )
    };
    let window = make_quota_window(
        WindowKind::Balance,
        Some(static_label("Credits")),
        used,
        None,
        WindowDuration::MONTHLY_30D,
        Some(fetched_at),
        cost_usd,
        budget_usd,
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
        credit_balances,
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
            let resets_at = match payload.limit_reset {
                Some(OpenRouterResetSchedule::Timestamp {
                    resets_at_unix_secs,
                }) => {
                    if resets_at_unix_secs <= now_secs {
                        return make_degraded(
                            ProviderId::OpenRouter,
                            detected_path,
                            "OpenRouter key limit window expired; refreshing",
                        )
                        .with_last_attempt(last_attempt);
                    }
                    Some(resets_at_unix_secs)
                }
                _ => None,
            };
            let plan_label = if payload.is_free_tier {
                "OpenRouter Free"
            } else {
                "OpenRouter"
            };
            let credit_balances =
                CreditBalanceEntry::new("USD", Some(0.0), None, None, None, Some(fetched_at))
                    .into_iter()
                    .collect();
            let snap = build_exhausted_balance_snapshot(
                ProviderId::OpenRouter,
                plan_label,
                "Key limit",
                fetched_at,
                source_health,
                last_attempt,
                credit_balances,
            );
            return crate::tier_b_balance::with_first_window_reset(snap, resets_at);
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
            last_attempt.clone(),
            detected_path.clone(),
        )
    {
        return snap;
    }

    let note_text = payload
        .usage_monthly
        .filter(|u| u.is_finite() && *u >= 0.0)
        .map(|monthly| {
            let amt = format_usd_amount_note(monthly);
            format!("Key verified ({amt} monthly usage); set a key limit for a quota meter")
        })
        .or_else(|| {
            payload
                .usage
                .filter(|u| u.is_finite() && *u >= 0.0)
                .map(|usage| {
                    let amt = format_usd_amount_note(usage);
                    format!("Key verified ({amt} total usage); set a key limit for a quota meter")
                })
        })
        .unwrap_or_else(|| "Key verified; set a key limit for a quota meter".to_owned());
    let plan_label = if payload.is_free_tier {
        "OpenRouter Free"
    } else {
        "OpenRouter"
    };
    let credit_balances = CreditBalanceEntry::new(
        "USD",
        None,
        None,
        None,
        NonEmptyLabel::new(note_text).ok(),
        Some(fetched_at),
    )
    .into_iter()
    .collect();
    build_active_balance_snapshot(
        ProviderId::OpenRouter,
        plan_label,
        credit_balances,
        source_health,
        last_attempt,
        detected_path,
    )
}

const fn is_payload_expired(payload: &OpenRouterBalancePayload, now_secs: u64) -> bool {
    matches!(
        payload.limit_reset,
        Some(OpenRouterResetSchedule::Timestamp {
            resets_at_unix_secs
        }) if resets_at_unix_secs <= now_secs
    )
}

fn is_usable_openrouter_payload(payload: &OpenRouterBalancePayload, now_secs: u64) -> bool {
    if is_payload_expired(payload, now_secs) {
        return false;
    }
    let opt_non_neg = [
        payload.limit,
        payload.usage,
        payload.usage_daily,
        payload.usage_weekly,
        payload.usage_monthly,
        payload.total_credits,
        payload.total_usage,
    ];
    if opt_non_neg
        .into_iter()
        .flatten()
        .any(|v| !v.is_finite() || v < 0.0)
    {
        return false;
    }
    if payload.limit_remaining.is_some_and(|v| !v.is_finite()) {
        return false;
    }
    if payload.limit.is_some_and(|l| l > 0.0)
        && payload.limit_remaining.is_none()
        && used_from_period_fallback(payload).is_none()
    {
        return false;
    }
    payload.total_credits.is_some() == payload.total_usage.is_some()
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
    let (snaps, probed_slots): (Vec<ProviderSnapshot>, Vec<_>) = slots
        .into_iter()
        .map(|entry| {
            let req = TierBSlotRequest {
                provider: ProviderId::OpenRouter,
                cred_tag: OPENROUTER_CRED_TAG,
                entry,
                detected_path: detected_path.clone(),
            };
            probe_tier_b_slot(
                ctx,
                &req,
                |_e, secret| fetch_openrouter_balance(ctx.cmd, secret),
                is_usable_openrouter_payload,
                |payload, fetched_at, health, attempt| {
                    let now_secs = ctx.clock.now_unix_secs();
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
        .unzip();
    outcome_from_slots(ProviderId::OpenRouter, snaps).with_tier_b_slots(probed_slots)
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
            key_scope: None,
            updated_at_unix_secs: 1_765_000_000,
            revision: 0,
        })?;
        Ok(idx)
    }

    #[test]
    fn openrouter_key_limits_cadences_and_byok_period_matching()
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
        assert_eq!(cmd.calls().len(), 0);

        let idx = single_index("default")?;
        store.insert(ProviderId::OpenRouter, "default", "sk-or-test-secret-01");

        // Daily / weekly / monthly cadences use period-matched usage only.
        cmd.on_url(
            OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":20.0,"limit_reset":"weekly","usage":200.0,"usage_weekly":2.0}}"#,
        );
        let wk = probe_slots(&ctx_with(&fs, &cmd, &clock, &store, &idx, None, true));
        let ProviderState::Active { windows, .. } = &wk.snapshot.state else {
            return Err("expected active weekly window".into());
        };
        assert_eq!(windows[0].kind, WindowKind::Weekly7d);
        assert_eq!(windows[0].used.percent_rounded(), 10);
        assert!(windows[0].elapsed.is_none());

        // Missing period-matching usage or BYOK flag refuses lifetime comparison.
        for body in [
            r#"{"data":{"limit":20.0,"limit_reset":"weekly","usage":200.0}}"#,
            r#"{"data":{"limit":20.0,"limit_reset":"monthly","usage_monthly":5.0,"include_byok_in_limit":true}}"#,
            r#"{"data":{"limit":20.0,"limit_reset":"2026-01-01T00:00:00Z","usage":5.0}}"#,
        ] {
            cmd.on_url(OPENROUTER_KEY_URL, 200, body);
            let bad = probe_slots(&ctx_with(&fs, &cmd, &clock, &store, &idx, None, true));
            assert!(matches!(bad.snapshot.state, ProviderState::Degraded { .. }));
        }

        // Timestamp-only limit_reset preserves reset anchor with WindowKind::Balance and no fake elapsed.
        cmd.on_url(
            OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":20.0,"limit_remaining":15.0,"limit_reset":"2026-01-01T00:00:00Z"}}"#,
        );
        let ts_win = probe_slots(&ctx_with(&fs, &cmd, &clock, &store, &idx, None, true));
        let ProviderState::Active { windows, .. } = &ts_win.snapshot.state else {
            return Err("expected active timestamp window".into());
        };
        assert_eq!(windows[0].kind, WindowKind::Balance);
        assert_eq!(windows[0].used.percent_rounded(), 25);
        assert!(windows[0].elapsed.is_none());
        assert!(windows[0].resets_at_unix_secs.is_some());

        // Explicit $0.00 key limit returns Exhausted without calling /credits, keeping future reset anchor.
        let calls_before = cmd.calls().len();
        cmd.on_url(
            OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":0.0,"limit_remaining":0.0,"limit_reset":"2026-01-01T00:00:00Z"}}"#,
        );
        let expected_reset = crate::cache::parse_rfc3339_unix("2026-01-01T00:00:00Z")
            .ok_or("missing expected reset")?;
        let zero = probe_slots(&ctx_with(
            &fs,
            &cmd,
            &VirtualClock::new(expected_reset - 10),
            &store,
            &idx,
            None,
            true,
        ));
        let ProviderState::Active { windows, .. } = &zero.snapshot.state else {
            return Err("expected exhausted active state".into());
        };
        assert_eq!(windows[0].kind, WindowKind::Balance);
        assert_eq!(windows[0].pace, PaceStatus::Exhausted);
        assert_eq!(cmd.calls().len(), calls_before + 1);
        assert_eq!(windows[0].resets_at_unix_secs, Some(expected_reset));
        let dash = pace_core::build_dashboard(expected_reset - 10, vec![zero.snapshot]);
        let expired = crate::registry::advance_cached_snapshot(dash, expected_reset + 1);
        assert!(
            expired
                .providers
                .iter()
                .all(|p| !matches!(p.state, ProviderState::Active { .. })
                    && p.credit_balances.is_empty()),
            "{:?}",
            expired.providers
        );
        Ok(())
    }

    #[test]
    fn openrouter_credits_zero_overspent_5xx_and_verified_only_key()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = StubCurlRunner::new();
        let clock = VirtualClock::new(1_765_000_000);
        let store = MockSecretStore::new();
        let idx = single_index("default")?;
        store.insert(ProviderId::OpenRouter, "default", "sk-or-credits-01");

        cmd.on_url(
            OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":null,"usage_monthly":3.25}}"#,
        );
        // Zero purchased credits and overspent credits both emit Exhausted with WindowKind::Balance.
        for body in [
            r#"{"data":{"total_credits":0.0,"total_usage":0.0}}"#,
            r#"{"data":{"total_credits":10.0,"total_usage":12.0}}"#,
        ] {
            cmd.on_url(OPENROUTER_CREDITS_URL, 200, body);
            let snap = probe_slots(&ctx_with(&fs, &cmd, &clock, &store, &idx, None, true));
            let ProviderState::Active { windows, .. } = &snap.snapshot.state else {
                return Err("expected exhausted credits active state".into());
            };
            assert_eq!(windows[0].kind, WindowKind::Balance);
            assert_eq!(windows[0].pace, PaceStatus::Exhausted);
            assert!(windows[0].elapsed.is_none());
        }

        // /credits 500 is a transient error (never silently swallowed as verified-only key).
        cmd.on_url(OPENROUTER_CREDITS_URL, 500, r#"{"error":"boom"}"#);
        let err500 = probe_slots(&ctx_with(&fs, &cmd, &clock, &store, &idx, None, true));
        assert!(matches!(
            err500.snapshot.state,
            ProviderState::Degraded { .. }
        ));
        assert_eq!(
            err500.snapshot.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::TransientError)
        );

        // /credits 403 and 404 both stay connected Active with honest LiveApi provenance and note.
        for status in [403, 404] {
            cmd.on_url(OPENROUTER_CREDITS_URL, status, r#"{"error":"unavailable"}"#);
            let verified = probe_slots(&ctx_with(&fs, &cmd, &clock, &store, &idx, None, true));
            assert_eq!(verified.snapshot.source_health, SourceHealth::LiveApi);
            assert!(matches!(
                verified.snapshot.state,
                ProviderState::Active { .. }
            ));
            assert_eq!(verified.snapshot.credit_balances[0].remaining, None);
            assert!(
                verified.snapshot.credit_balances[0]
                    .note
                    .as_ref()
                    .is_some_and(|n| n.as_str().contains("$3.25 monthly usage"))
            );
        }
        Ok(())
    }

    #[test]
    fn openrouter_401_beats_fresh_cache_and_never_persists_raw_limit_reset()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = StubCurlRunner::new();
        let clock = VirtualClock::new(1_765_000_000);
        let store = MockSecretStore::new();
        let idx = single_index("default")?;
        let secret = "sk-or-AUTH-SECRET-12345";
        let leak_text = "RAW-LIMIT-RESET-SECRET-XYZ";
        store.insert(ProviderId::OpenRouter, "default", secret);

        // Seed fresh balance cache with unexpected raw string in limit_reset.
        cmd.on_url(
            OPENROUTER_KEY_URL,
            200,
            &format!(
                r#"{{"data":{{"limit":20.0,"limit_remaining":10.0,"limit_reset":"{leak_text}"}}}}"#
            ),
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
        assert_eq!(first.snapshot.source_health, SourceHealth::LiveApi);
        let Some([bal_file, _]) = provider_balance_cache_files(ProviderId::OpenRouter) else {
            return Err("missing cache file names".into());
        };
        let raw_bal = std::fs::read_to_string(cache_root.join("pace").join(bal_file))?;
        assert!(!raw_bal.contains(leak_text));
        assert!(!raw_bal.contains(secret));
        assert!(!format!("{:?}", first.snapshot).contains(leak_text));

        // Forced 401 purges cached balance and writes unauthorized backoff.
        cmd.on_url(OPENROUTER_KEY_URL, 401, "unauthorized");
        let rej = probe_slots(&ctx_with(
            &fs,
            &cmd,
            &clock,
            &store,
            &idx,
            Some(&cache_root),
            true,
        ));
        assert!(matches!(rej.snapshot.state, ProviderState::Degraded { .. }));
        assert_eq!(
            rej.snapshot.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::AuthExpired)
        );
        // Ordinary refresh immediately after MUST return Degraded (never fresh cached balance!).
        let next = probe_slots(&ctx_with(
            &fs,
            &cmd,
            &clock,
            &store,
            &idx,
            Some(&cache_root),
            false,
        ));
        assert!(matches!(
            next.snapshot.state,
            ProviderState::Degraded { .. }
        ));

        // After auth backoff expires, a transient 500 must NOT resurrect the purged balance.
        let after_bo = VirtualClock::new(1_765_000_000 + 400);
        cmd.on_url(OPENROUTER_KEY_URL, 500, "upstream down");
        let after_500 = probe_slots(&ctx_with(
            &fs,
            &cmd,
            &after_bo,
            &store,
            &idx,
            Some(&cache_root),
            false,
        ));
        assert!(matches!(
            after_500.snapshot.state,
            ProviderState::Degraded { .. }
        ));
        assert_eq!(
            after_500.snapshot.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::TransientError)
        );

        // Secret-store error + delete paths.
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

    #[test]
    fn openrouter_expired_timestamp_cache_is_rejected_after_reset()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = StubCurlRunner::new();
        let store = MockSecretStore::new();
        let idx = single_index("default")?;
        store.insert(ProviderId::OpenRouter, "default", "sk-or-exp-test");

        // `2025-12-06T00:00:10Z` is 10s after 1_764_979_200; use a clock 10s before `2026-01-01T00:00:00Z`.
        let reset_ts = crate::cache::parse_rfc3339_unix("2026-01-01T00:00:00Z")
            .ok_or("failed to parse reset ts")?;
        let before = VirtualClock::new(reset_ts - 10);
        cmd.on_url(
            OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":10.0,"limit_remaining":0.0,"limit_reset":"2026-01-01T00:00:00Z"}}"#,
        );
        let seeded = probe_slots(&ctx_with(
            &fs,
            &cmd,
            &before,
            &store,
            &idx,
            Some(&cache_root),
            false,
        ));
        assert_eq!(seeded.snapshot.source_health, SourceHealth::LiveApi);

        // After reset passes, stale exhausted payload must NOT be reused from cache.
        let after = VirtualClock::new(reset_ts + 5);
        cmd.on_url(
            OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":10.0,"limit_remaining":10.0,"limit_reset":"2026-02-01T00:00:00Z"}}"#,
        );
        let refreshed = probe_slots(&ctx_with(
            &fs,
            &cmd,
            &after,
            &store,
            &idx,
            Some(&cache_root),
            false,
        ));
        assert_eq!(refreshed.snapshot.source_health, SourceHealth::LiveApi);
        let ProviderState::Active { windows, .. } = &refreshed.snapshot.state else {
            return Err("expected refreshed active window".into());
        };
        assert_eq!(windows[0].used.percent_rounded(), 0);
        assert_eq!(cmd.calls().len(), 2);
        Ok(())
    }

    #[test]
    fn openrouter_429_grace_backoff_cache_reuse_and_rotation()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = StubCurlRunner::new();
        let store = MockSecretStore::new();
        let idx = single_index("default")?;
        store.insert(ProviderId::OpenRouter, "default", "sk-or-rl-key-1");

        let t0 = VirtualClock::new(1_765_000_000);
        cmd.on_url(
            OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":20.0,"limit_remaining":10.0,"usage_monthly":10.0}}"#,
        );
        let live = probe_slots(&ctx_with(
            &fs,
            &cmd,
            &t0,
            &store,
            &idx,
            Some(&cache_root),
            false,
        ));
        assert_eq!(live.snapshot.source_health, SourceHealth::LiveApi);

        // Fresh cache hit within 300s stays `LiveApi` without hitting HTTP.
        let t_fresh = VirtualClock::new(1_765_000_031);
        let cached = probe_slots(&ctx_with(
            &fs,
            &cmd,
            &t_fresh,
            &store,
            &idx,
            Some(&cache_root),
            false,
        ));
        assert_eq!(cached.snapshot.source_health, SourceHealth::LiveApi);
        assert_eq!(cmd.calls().len(), 1);

        // Forced 429 retains grace SnapshotCache with RateLimited attempt and suppresses repeats.
        cmd.on_url(OPENROUTER_KEY_URL, 429, "slow down");
        let rl = probe_slots(&ctx_with(
            &fs,
            &cmd,
            &t_fresh,
            &store,
            &idx,
            Some(&cache_root),
            true,
        ));
        assert_eq!(rl.snapshot.source_health, SourceHealth::SnapshotCache);
        assert_eq!(
            rl.snapshot.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::RateLimited)
        );
        let calls_after_rl = cmd.calls().len();
        let suppressed = probe_slots(&ctx_with(
            &fs,
            &cmd,
            &VirtualClock::new(1_765_000_060),
            &store,
            &idx,
            Some(&cache_root),
            true,
        ));
        assert_eq!(
            suppressed.snapshot.source_health,
            SourceHealth::SnapshotCache
        );
        assert_eq!(cmd.calls().len(), calls_after_rl);

        // Rotating the credential bypasses the old credential's 429 backoff.
        store.insert(ProviderId::OpenRouter, "default", "sk-or-rl-key-2");
        cmd.on_url(
            OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":20.0,"limit_remaining":18.0}}"#,
        );
        let rotated = probe_slots(&ctx_with(
            &fs,
            &cmd,
            &VirtualClock::new(1_765_000_065),
            &store,
            &idx,
            Some(&cache_root),
            false,
        ));
        assert_eq!(rotated.snapshot.source_health, SourceHealth::LiveApi);
        assert_eq!(cmd.calls().len(), calls_after_rl + 1);
        Ok(())
    }

    #[test]
    fn openrouter_credits_incomplete_200_debug_redaction_and_subcent_note()
    -> Result<(), Box<dyn std::error::Error>> {
        // Raw limit_reset never appears in DTO Debug output.
        let dto: super::OpenRouterKeyEnvelope = serde_json::from_str(
            r#"{"data":{"limit":10.0,"limit_reset":"RAW-DEBUG-SENTINEL-999"}}"#,
        )?;
        assert!(!format!("{dto:?}").contains("RAW-DEBUG-SENTINEL-999"));

        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = StubCurlRunner::new();
        let clock = VirtualClock::new(1_765_000_000);
        let store = MockSecretStore::new();
        let idx = single_index("default")?;
        store.insert(ProviderId::OpenRouter, "default", "sk-or-inc-200");

        // Incomplete HTTP 200 `/credits` must degrade as transient, never overwrite with verified-only.
        cmd.on_url(
            OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":null,"usage_monthly":0.001}}"#,
        );
        for incomplete in [r#"{"data":{"total_credits":0}}"#, r#"{"data":{}}"#] {
            cmd.on_url(OPENROUTER_CREDITS_URL, 200, incomplete);
            let res = probe_slots(&ctx_with(&fs, &cmd, &clock, &store, &idx, None, true));
            assert!(matches!(res.snapshot.state, ProviderState::Degraded { .. }));
        }
        // Verified-only 403 note preserves sub-cent precision ($0.0010, not $0.00) and seeds cache.
        cmd.on_url(OPENROUTER_CREDITS_URL, 403, "forbidden");
        let subcent = probe_slots(&ctx_with(
            &fs,
            &cmd,
            &clock,
            &store,
            &idx,
            Some(&cache_root),
            true,
        ));
        assert!(
            subcent.snapshot.credit_balances[0]
                .note
                .as_ref()
                .is_some_and(|n| n.as_str().contains("$0.0010 monthly usage"))
        );

        // Positive weekly limit missing usage_weekly/limit_remaining must not poison fresh cache.
        cmd.on_url(
            OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":25.0,"limit_remaining":null,"limit_reset":"weekly"}}"#,
        );
        let bad_weekly = probe_slots(&ctx_with(
            &fs,
            &cmd,
            &clock,
            &store,
            &idx,
            Some(&cache_root),
            true,
        ));
        assert!(matches!(
            bad_weekly.snapshot.state,
            ProviderState::Active { .. }
        ));
        assert_eq!(
            bad_weekly.snapshot.source_health,
            SourceHealth::SnapshotCache
        );
        Ok(())
    }

    #[test]
    fn openrouter_reset_crossing_during_http_rejects_200_and_500_grace()
    -> Result<(), Box<dyn std::error::Error>> {
        use pace_core::{CommandError, CommandOutput, CommandRunner};
        use std::sync::atomic::{AtomicU64, Ordering};

        struct AdvancingClock(AtomicU64);
        impl pace_core::Clock for AdvancingClock {
            fn now_unix_secs(&self) -> u64 {
                self.0.load(Ordering::SeqCst)
            }
        }
        struct JumpRunner<'a> {
            clk: &'a AtomicU64,
            jump_to: u64,
            status: u16,
            body: &'static str,
        }
        impl CommandRunner for JumpRunner<'_> {
            fn run(&self, p: &str, _a: &[&str], _t: u64) -> Result<CommandOutput, CommandError> {
                Err(CommandError::NotFound(p.to_owned()))
            }
            fn run_with_stdin(
                &self,
                _p: &str,
                _a: &[&str],
                _s: &str,
                _t: u64,
            ) -> Result<CommandOutput, CommandError> {
                self.clk.store(self.jump_to, Ordering::SeqCst);
                Ok(CommandOutput {
                    exit_code: 0,
                    stdout: format!(
                        "{}\n{}{}\n",
                        self.body,
                        crate::http_curl::CURL_HTTP_STATUS_MARKER,
                        self.status
                    ),
                    stderr: String::new(),
                })
            }
        }
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = StubCurlRunner::new();
        let store = MockSecretStore::new();
        let idx = single_index("default")?;
        store.insert(ProviderId::OpenRouter, "default", "sk-or-jump-test");
        let reset_ts =
            crate::cache::parse_rfc3339_unix("2026-01-01T00:00:00Z").ok_or("parse reset ts")?;
        cmd.on_url(
            OPENROUTER_KEY_URL,
            200,
            r#"{"data":{"limit":10.0,"limit_remaining":0.0,"limit_reset":"2026-01-01T00:00:00Z"}}"#,
        );
        for (status, body) in [
            (500, "err"),
            (
                200,
                r#"{"data":{"limit":10.0,"limit_remaining":0.0,"limit_reset":"2026-01-01T00:00:00Z"}}"#,
            ),
        ] {
            let case_tmp = TempDir::new()?;
            let case_cache = case_tmp.path().join(".cache");
            let case_fs = RealFileSystem::with_home(case_tmp.path().to_string_lossy().as_ref());
            let _ = probe_slots(&ctx_with(
                &case_fs,
                &cmd,
                &VirtualClock::new(reset_ts - 10),
                &store,
                &idx,
                Some(&case_cache),
                false,
            ));
            let clk = AdvancingClock(AtomicU64::new(reset_ts - 1));
            let jr = JumpRunner {
                clk: &clk.0,
                jump_to: reset_ts + 1,
                status,
                body,
            };
            let res = probe_slots(&ProviderProbeContext {
                fs: &case_fs,
                cmd: &jr,
                clock: &clk,
                cache: &CacheLoad::Missing,
                persist_cache_root: Some(&case_cache),
                allow_macos_keychain: false,
                force_live: true,
                secret_store: &store,
                auth_index: &idx,
            });
            assert!(
                matches!(res.snapshot.state, ProviderState::Degraded { .. }),
                "status={status} state={:?}",
                res.snapshot.state
            );
        }
        let _ = (cache_root, fs);
        Ok(())
    }
}
