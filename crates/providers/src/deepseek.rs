//! Opt-in read-only `DeepSeek` balance adapter querying `https://api.deepseek.com/user/balance`
//! via stdin-piped `curl --disable -K -` with keys stored strictly in the OS secret store.
//!
//! Currency invariant: USD and CNY balances are always displayed separately and never summed.

use crate::cache::make_degraded;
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
    balance_infos: Option<Vec<serde_json::Value>>,
}

#[derive(Debug, Deserialize)]
struct DeepSeekBalanceInfo {
    currency: String,
    total_balance: String,
    #[serde(default)]
    granted_balance: Option<serde_json::Value>,
    #[serde(default)]
    topped_up_balance: Option<serde_json::Value>,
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
    if total > 0.0 {
        for opt_val in [&info.granted_balance, &info.topped_up_balance] {
            if let Some(val) = opt_val
                && !val.is_null()
            {
                let s = val.as_str().ok_or_else(|| {
                    TierBFetchError::Transient("invalid DeepSeek balance payload".to_owned())
                })?;
                let _ = parse_balance_decimal(s, true)?;
            }
        }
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
    if env
        .balance_infos
        .as_ref()
        .is_some_and(|v| v.len() > MAX_DEEPSEEK_BALANCE_INFOS)
    {
        return Err(TierBFetchError::Transient(
            "too many DeepSeek balance entries".to_owned(),
        ));
    }
    // Authoritative unavailability takes precedence over missing or malformed optional breakdown fields.
    if !env.is_available {
        let balances = env
            .balance_infos
            .unwrap_or_default()
            .into_iter()
            .filter_map(|val| {
                let currency = val.get("currency")?.as_str()?;
                let total_raw = val.get("total_balance")?.as_str()?;
                let code = currency.trim().to_ascii_uppercase();
                is_valid_currency_code(&code)
                    .then(|| parse_balance_decimal(total_raw, true).ok())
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
    let Some(raw_infos) = env.balance_infos.filter(|v| !v.is_empty()) else {
        return Err(TierBFetchError::Transient(
            "invalid DeepSeek balance payload".to_owned(),
        ));
    };
    let mut balances = Vec::with_capacity(raw_infos.len());
    for raw in raw_infos {
        let info: DeepSeekBalanceInfo = serde_json::from_value(raw).map_err(|_| {
            TierBFetchError::Transient("invalid DeepSeek balance payload".to_owned())
        })?;
        balances.push(parse_balance_entry(&info)?);
    }
    Ok(DeepSeekBalancePayload {
        is_available: true,
        balances,
    })
}

fn is_usable_deepseek_payload(payload: &DeepSeekBalancePayload, _now_secs: u64) -> bool {
    if payload.balances.len() > MAX_DEEPSEEK_BALANCE_INFOS {
        return false;
    }
    if payload.is_available && payload.balances.is_empty() {
        return false;
    }
    payload
        .balances
        .iter()
        .all(|b| is_valid_currency_code(&b.currency) && b.total.is_finite())
}

fn build_deepseek_snapshot(
    payload: &DeepSeekBalancePayload,
    fetched_at: u64,
    source_health: SourceHealth,
    last_attempt: Option<RefreshAttempt>,
    detected_path: Option<String>,
) -> ProviderSnapshot {
    if payload.is_available && payload.balances.is_empty() {
        return make_degraded(
            ProviderId::DeepSeek,
            detected_path,
            "invalid DeepSeek balance payload",
        )
        .with_last_attempt(last_attempt);
    }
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
    let (snaps, probed_slots): (Vec<ProviderSnapshot>, Vec<_>) = slots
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
                |_e, secret| fetch_deepseek_balance(ctx.cmd, secret),
                is_usable_deepseek_payload,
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
        .unzip();
    outcome_from_slots(ProviderId::DeepSeek, snaps).with_tier_b_slots(probed_slots)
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
            key_scope: None,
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
        for (_prog, args, _stdin) in cmd.calls() {
            assert!(args.iter().all(|a| !a.contains(sentinel)));
        }
        assert!(!format!("{:?}", unavailable.snapshot).contains(sentinel));
        let Some([bal_file, _]) = provider_balance_cache_files(ProviderId::DeepSeek) else {
            return Err("missing deepseek cache filename".into());
        };
        let raw_cache = std::fs::read_to_string(cache_root.join("pace").join(bal_file))?;
        assert!(!raw_cache.contains(sentinel));
        assert!(!serde_json::to_string(&unavailable.snapshot)?.contains(sentinel));
        Ok(())
    }

    #[test]
    fn deepseek_negative_and_unavailable_breakdowns_emit_exhausted()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = StubCurlRunner::new();
        let clock = VirtualClock::new(1_765_000_000);
        let store = MockSecretStore::new();
        let idx = deepseek_index()?;
        store.insert(ProviderId::DeepSeek, "default", "sk-ds-edge-cases");

        for body in [
            r#"{"is_available":true,"balance_infos":[{"currency":"USD","total_balance":"-1.50","topped_up_balance":"-1.50"}]}"#,
            r#"{"is_available":true,"balance_infos":[{"currency":"USD","total_balance":"0","granted_balance":0}]}"#,
            r#"{"is_available":false,"balance_infos":[{}]}"#,
        ] {
            cmd.on_url(DEEPSEEK_BALANCE_URL, 200, body);
            let snap = probe_slots(&ProviderProbeContext {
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
            assert!(matches!(
                snap.snapshot.state,
                ProviderState::Active { ref windows, .. } if windows[0].pace == PaceStatus::Exhausted
            ));
        }
        // Positive total with signed optional breakdown succeeds.
        cmd.on_url(
            DEEPSEEK_BALANCE_URL,
            200,
            r#"{"is_available":true,"balance_infos":[{"currency":"USD","total_balance":"10.00","granted_balance":"-1.00","topped_up_balance":"11.00"}]}"#,
        );
        let pos = probe_slots(&ProviderProbeContext {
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
        assert_eq!(pos.snapshot.credit_balances[0].remaining, Some(10.0));
        Ok(())
    }

    #[test]
    fn deepseek_rejects_over_limit_and_empty_available_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = StubCurlRunner::new();
        let clock = VirtualClock::new(1_765_000_000);
        let store = MockSecretStore::new();
        let idx = deepseek_index()?;
        let secret = "sk-ds-edge-cases";
        store.insert(ProviderId::DeepSeek, "default", secret);

        // 17 entries fails explicitly for both available and unavailable envelopes.
        let mut entries = vec![r#"{"currency":"USD","total_balance":"0.00"}"#; 16];
        entries.push(r#"{"currency":"CNY","total_balance":"99.00"}"#);
        for avail in [true, false] {
            let body17 = format!(
                r#"{{"is_available":{avail},"balance_infos":[{}]}}"#,
                entries.join(",")
            );
            cmd.on_url(DEEPSEEK_BALANCE_URL, 200, &body17);
            let too_many = probe_slots(&ProviderProbeContext {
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
                matches!(too_many.snapshot.state, ProviderState::Degraded { .. }),
                "avail={avail}"
            );
        }

        // Seeded cache with is_available:true and empty balances is rejected instead of Exhausted.
        let fp = crate::http_curl::hash_cred_generation("deepseek", secret.as_bytes());
        std::fs::create_dir_all(cache_root.join("pace"))?;
        std::fs::write(
            cache_root.join("pace/deepseek-balance.json"),
            format!(
                r#"{{"schema_version":2,"slots":{{"default":{{"fetched_at_unix_secs":1765000000,"cred_fingerprint":"{fp}","payload":{{"is_available":true,"balances":[]}}}}}}}}"#
            ),
        )?;
        cmd.on_url(
            DEEPSEEK_BALANCE_URL,
            200,
            r#"{"is_available":true,"balance_infos":[{"currency":"USD","total_balance":"8.00"}]}"#,
        );
        let refreshed = probe_slots(&ProviderProbeContext {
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
        assert_eq!(refreshed.snapshot.credit_balances[0].remaining, Some(8.0));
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
