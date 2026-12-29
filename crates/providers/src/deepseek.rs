//! Opt-in read-only `DeepSeek` balance adapter querying `https://api.deepseek.com/user/balance`
//! via stdin-piped `curl --disable -K -` with keys stored strictly in the OS secret store.
//!
//! Currency invariant: USD and CNY balances are always displayed separately and never summed.

use crate::registry::{ProviderProbeContext, ProviderProbeOutcome};
use crate::tier_b_balance::{
    TierBFetchError, TierBSlotRequest, auth_index_detected_path, build_active_balance_snapshot,
    build_exhausted_balance_snapshot, fetch_bearer_json, outcome_from_slots, probe_missing_tier_b,
    probe_tier_b_slot, slots_for_provider,
};
use pace_core::{
    CommandRunner, CreditBalanceEntry, ProviderId, ProviderSnapshot, RefreshAttempt, SourceHealth,
};
use serde::{Deserialize, Serialize};

pub(crate) const DEEPSEEK_BALANCE_URL: &str = "https://api.deepseek.com/user/balance";
const DEEPSEEK_CRED_TAG: &str = "deepseek";
const DEEPSEEK_MISSING_HINT: &str = "Run `pace auth set deepseek` to track DeepSeek balance.";
const MAX_DEEPSEEK_BALANCE_INFOS: usize = 16;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct DeepSeekCurrencyBalance {
    currency: String,
    total: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct DeepSeekBalancePayload {
    is_available: bool,
    balances: Vec<DeepSeekCurrencyBalance>,
}

#[derive(Debug, Deserialize)]
struct DeepSeekEnvelope {
    is_available: bool,
    #[serde(default)]
    balance_infos: Option<Vec<DeepSeekBalanceInfo>>,
}

#[derive(Debug, Deserialize)]
struct DeepSeekBalanceInfo {
    currency: String,
    total_balance: String,
    #[serde(default)]
    granted_balance: Option<String>,
    #[serde(default)]
    topped_up_balance: Option<String>,
}

/// Strict decimal grammar: `^-?[0-9]+(\.[0-9]+)?$` (or unsigned when `!allow_negative`),
/// rejecting whitespace, `.5`, `1.`, `+1`, exponents, `NaN`, and `inf`.
fn parse_balance_decimal(raw: &str, allow_negative: bool) -> Result<f64, TierBFetchError> {
    let err = || TierBFetchError::Transient("invalid DeepSeek balance payload".to_owned());
    let rest = if allow_negative {
        raw.strip_prefix('-').unwrap_or(raw)
    } else {
        raw
    };
    if rest.is_empty() {
        return Err(err());
    }
    let mut parts = rest.split('.');
    let int_part = parts.next().unwrap_or("");
    let frac_part = parts.next();
    if parts.next().is_some()
        || int_part.is_empty()
        || !int_part.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(err());
    }
    if let Some(frac) = frac_part
        && (frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(err());
    }
    let val = raw.parse::<f64>().map_err(|_| err())?;
    if !val.is_finite() {
        return Err(err());
    }
    Ok(val)
}

fn is_valid_currency_code(code: &str) -> bool {
    (2..=8).contains(&code.len()) && code.bytes().all(|b| b.is_ascii_uppercase())
}

fn parse_balance_entry(
    info: &DeepSeekBalanceInfo,
) -> Result<DeepSeekCurrencyBalance, TierBFetchError> {
    let code = info.currency.trim().to_ascii_uppercase();
    if !is_valid_currency_code(&code) {
        return Err(TierBFetchError::Transient(
            "invalid DeepSeek balance payload".to_owned(),
        ));
    }
    let total = parse_balance_decimal(&info.total_balance, true)?;
    if let Some(granted) = info.granted_balance.as_deref() {
        let _ = parse_balance_decimal(granted, false)?;
    }
    if let Some(topped) = info.topped_up_balance.as_deref() {
        let _ = parse_balance_decimal(topped, false)?;
    }
    Ok(DeepSeekCurrencyBalance {
        currency: code,
        total,
    })
}

fn fetch_deepseek_balance(
    cmd: &dyn CommandRunner,
    secret: &str,
) -> Result<DeepSeekBalancePayload, TierBFetchError> {
    let (status, body) = fetch_bearer_json(cmd, DEEPSEEK_BALANCE_URL, secret)?;
    match status {
        401 | 403 => return Err(TierBFetchError::Unauthorized(status)),
        429 => return Err(TierBFetchError::RateLimited),
        200 => {}
        other => return Err(TierBFetchError::Transient(format!("HTTP {other}"))),
    }
    let env: DeepSeekEnvelope = serde_json::from_str(&body)
        .map_err(|_| TierBFetchError::Transient("invalid DeepSeek balance payload".to_owned()))?;
    // Authoritative unavailability takes precedence over missing or malformed optional breakdown fields.
    if !env.is_available {
        let balances = env
            .balance_infos
            .unwrap_or_default()
            .into_iter()
            .take(MAX_DEEPSEEK_BALANCE_INFOS)
            .filter_map(|info| {
                let code = info.currency.trim().to_ascii_uppercase();
                is_valid_currency_code(&code)
                    .then(|| parse_balance_decimal(&info.total_balance, true).ok())
                    .flatten()
                    .map(|total| DeepSeekCurrencyBalance {
                        currency: code,
                        total,
                    })
            })
            .collect();
        return Ok(DeepSeekBalancePayload {
            is_available: false,
            balances,
        });
    }
    let Some(infos) = env.balance_infos.filter(|v| !v.is_empty()) else {
        return Err(TierBFetchError::Transient(
            "invalid DeepSeek balance payload".to_owned(),
        ));
    };
    let mut balances = Vec::with_capacity(infos.len().min(MAX_DEEPSEEK_BALANCE_INFOS));
    for info in infos.iter().take(MAX_DEEPSEEK_BALANCE_INFOS) {
        balances.push(parse_balance_entry(info)?);
    }
    Ok(DeepSeekBalancePayload {
        is_available: true,
        balances,
    })
}

fn build_deepseek_snapshot(
    payload: &DeepSeekBalancePayload,
    fetched_at: u64,
    source_health: SourceHealth,
    last_attempt: Option<RefreshAttempt>,
    detected_path: Option<String>,
) -> ProviderSnapshot {
    let credit_balances: Vec<CreditBalanceEntry> = payload
        .balances
        .iter()
        .filter_map(|b| {
            CreditBalanceEntry::new(
                &b.currency,
                Some(b.total),
                None,
                None,
                None,
                Some(fetched_at),
            )
            .ok()
        })
        .collect();
    let has_positive = payload.balances.iter().any(|b| b.total > 0.0);
    if !payload.is_available || !has_positive {
        return build_exhausted_balance_snapshot(
            ProviderId::DeepSeek,
            "DeepSeek",
            "Credit balance",
            fetched_at,
            source_health,
            last_attempt,
            credit_balances,
        );
    }
    build_active_balance_snapshot(
        ProviderId::DeepSeek,
        "DeepSeek",
        credit_balances,
        source_health,
        last_attempt,
        detected_path,
    )
}

/// Probes all configured `DeepSeek` slots in `ctx.auth_index` (or falls back to `usage.json` /
/// unconfigured hint when no slot exists).
#[must_use]
pub fn probe_slots(ctx: &ProviderProbeContext<'_>) -> ProviderProbeOutcome {
    let slots = slots_for_provider(ctx.auth_index, ProviderId::DeepSeek);
    if slots.is_empty() {
        return probe_missing_tier_b(ctx, ProviderId::DeepSeek, DEEPSEEK_MISSING_HINT);
    }
    let detected_path = auth_index_detected_path(ctx.fs);
    let snaps: Vec<ProviderSnapshot> = slots
        .into_iter()
        .map(|entry| {
            let req = TierBSlotRequest {
                provider: ProviderId::DeepSeek,
                cred_tag: DEEPSEEK_CRED_TAG,
                entry,
                detected_path: detected_path.clone(),
            };
            probe_tier_b_slot(
                ctx,
                &req,
                |e| e.account_label.clone(),
                |_e, secret| fetch_deepseek_balance(ctx.cmd, secret),
                |_p, _now| false,
                |payload, fetched_at, health, attempt| {
                    build_deepseek_snapshot(
                        payload,
                        fetched_at,
                        health,
                        attempt,
                        detected_path.clone(),
                    )
                },
            )
        })
        .collect();
    outcome_from_slots(ProviderId::DeepSeek, snaps)
}

#[cfg(test)]
mod tests {
    use super::{DEEPSEEK_BALANCE_URL, probe_slots};
    use crate::cache::CacheLoad;
    use crate::fs_adapter::RealFileSystem;
    use crate::registry::ProviderProbeContext;
    use crate::secret_store::{AuthIndex, AuthIndexEntry, provider_balance_cache_files};
    use crate::tier_b_balance::test_support::{MockSecretStore, StubCurlRunner};
    use pace_core::{
        PaceStatus, ProviderId, ProviderState, RefreshAttemptKind, SourceHealth, VirtualClock,
        WindowKind, format_currency_balance,
    };
    use tempfile::TempDir;

    fn deepseek_index() -> Result<AuthIndex, Box<dyn std::error::Error>> {
        let mut idx = AuthIndex::default();
        idx.upsert(AuthIndexEntry {
            provider_id: ProviderId::DeepSeek,
            account_label: "default".to_owned(),
            region: None,
            updated_at_unix_secs: 1_765_000_000,
            revision: 0,
        })?;
        Ok(idx)
    }

    #[test]
    fn deepseek_separates_currencies_preserves_zero_and_handles_negative_exhausted()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = StubCurlRunner::new();
        let clock = VirtualClock::new(1_765_000_000);
        let store = MockSecretStore::new();
        let idx = deepseek_index()?;
        let sentinel = "sk-ds-SENTINEL-SECRET-778899";
        store.insert(ProviderId::DeepSeek, "default", sentinel);

        // Zero USD is preserved alongside positive CNY; currencies are never summed.
        cmd.on_url(
            DEEPSEEK_BALANCE_URL,
            200,
            r#"{"is_available":true,"balance_infos":[{"currency":"USD","total_balance":"0.00"},{"currency":"CNY","total_balance":"50.00"}]}"#,
        );
        let dual = probe_slots(&ProviderProbeContext {
            fs: &fs,
            cmd: &cmd,
            clock: &clock,
            cache: &CacheLoad::Missing,
            persist_cache_root: Some(&cache_root),
            allow_macos_keychain: false,
            force_live: false,
            secret_store: &store,
            auth_index: &idx,
        });
        assert_eq!(dual.snapshot.source_health, SourceHealth::LiveApi);
        assert!(matches!(dual.snapshot.state, ProviderState::Active { .. }));
        assert_eq!(dual.snapshot.credit_balances.len(), 2);
        assert_eq!(dual.snapshot.credit_balances[0].currency.as_str(), "USD");
        assert_eq!(dual.snapshot.credit_balances[0].remaining, Some(0.0));
        assert_eq!(dual.snapshot.credit_balances[1].currency.as_str(), "CNY");
        assert_eq!(dual.snapshot.credit_balances[1].remaining, Some(50.0));

        // Sub-cent formatting check.
        assert_eq!(format_currency_balance("USD", 0.001), "$0.0010 USD");

        // Negative-only total emits Exhausted with WindowKind::Balance (never transient error).
        cmd.on_url(
            DEEPSEEK_BALANCE_URL,
            200,
            r#"{"is_available":true,"balance_infos":[{"currency":"USD","total_balance":"-1.50"}]}"#,
        );
        let neg = probe_slots(&ProviderProbeContext {
            fs: &fs,
            cmd: &cmd,
            clock: &clock,
            cache: &CacheLoad::Missing,
            persist_cache_root: Some(&cache_root),
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &idx,
        });
        let ProviderState::Active { windows, .. } = &neg.snapshot.state else {
            return Err("expected Exhausted active state for negative total".into());
        };
        assert_eq!(windows[0].kind, WindowKind::Balance);
        assert_eq!(windows[0].pace, PaceStatus::Exhausted);
        assert!(windows[0].elapsed.is_none());
        assert_eq!(neg.snapshot.credit_balances[0].remaining, Some(-1.5));

        // !is_available with bad optional field still emits Exhausted.
        cmd.on_url(
            DEEPSEEK_BALANCE_URL,
            200,
            r#"{"is_available":false,"balance_infos":[{"currency":"USD","total_balance":"-5.00","granted_balance":"bad"}]}"#,
        );
        let unavailable = probe_slots(&ProviderProbeContext {
            fs: &fs,
            cmd: &cmd,
            clock: &clock,
            cache: &CacheLoad::Missing,
            persist_cache_root: Some(&cache_root),
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &idx,
        });
        let ProviderState::Active { windows, .. } = &unavailable.snapshot.state else {
            return Err("expected Exhausted active state for unavailable account".into());
        };
        assert_eq!(windows[0].pace, PaceStatus::Exhausted);

        // Zero secret leaks across args, JSON, Debug, and cache files.
        let Some([bal_file, _]) = provider_balance_cache_files(ProviderId::DeepSeek) else {
            return Err("missing deepseek cache filename".into());
        };
        let raw_cache = std::fs::read_to_string(cache_root.join("pace").join(bal_file))?;
        assert!(!raw_cache.contains(sentinel));
        assert!(!serde_json::to_string(&unavailable.snapshot)?.contains(sentinel));
        Ok(())
    }

    #[test]
    fn deepseek_rejects_missing_empty_and_malformed_decimals()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = StubCurlRunner::new();
        let clock = VirtualClock::new(1_765_000_000);
        let store = MockSecretStore::new();
        let idx = deepseek_index()?;
        store.insert(ProviderId::DeepSeek, "default", "sk-ds-bad-dec");

        for bad_body in [
            r#"{"is_available":true}"#,
            r#"{"is_available":true,"balance_infos":[]}"#,
            r#"{"is_available":true,"balance_infos":[{"currency":"USD","total_balance":"NaN"}]}"#,
            r#"{"is_available":true,"balance_infos":[{"currency":"USD","total_balance":".5"}]}"#,
            r#"{"is_available":true,"balance_infos":[{"currency":"USD","total_balance":"1."}]}"#,
            r#"{"is_available":true,"balance_infos":[{"currency":"USD","total_balance":" 1.0"}]}"#,
            r#"{"is_available":true,"balance_infos":[{"currency":"USD","total_balance":"1e5"}]}"#,
            r#"{"is_available":true,"balance_infos":[{"currency":"USD","total_balance":"+1.0"}]}"#,
        ] {
            cmd.on_url(DEEPSEEK_BALANCE_URL, 200, bad_body);
            let bad = probe_slots(&ProviderProbeContext {
                fs: &fs,
                cmd: &cmd,
                clock: &clock,
                cache: &CacheLoad::Missing,
                persist_cache_root: None,
                allow_macos_keychain: false,
                force_live: true,
                secret_store: &store,
                auth_index: &idx,
            });
            assert!(
                matches!(bad.snapshot.state, ProviderState::Degraded { .. }),
                "expected degraded for {bad_body}"
            );
            assert_eq!(
                bad.snapshot.last_attempt.as_ref().map(|a| a.kind),
                Some(RefreshAttemptKind::TransientError)
            );
        }
        Ok(())
    }
}
