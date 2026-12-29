//! Opt-in read-only `DeepSeek` balance adapter querying `https://api.deepseek.com/user/balance`
//! via stdin-piped `curl --disable -K -` with keys stored strictly in the OS secret store.
//!
//! Currency invariant: USD and CNY balances are always displayed separately and never summed.

use crate::registry::{ProviderProbeContext, ProviderProbeOutcome};
use crate::tier_b_balance::{
    TierBFetchError, TierBSlotRequest, auth_index_detected_path, build_detected_balance_snapshot,
    build_exhausted_balance_snapshot, fetch_bearer_json, format_currency_amount,
    outcome_from_slots, probe_missing_tier_b, probe_tier_b_slot, slots_for_provider,
};
use pace_core::{CommandRunner, ProviderId, ProviderSnapshot, RefreshAttempt, SourceHealth};
use serde::{Deserialize, Serialize};

pub(crate) const DEEPSEEK_BALANCE_URL: &str = "https://api.deepseek.com/user/balance";
const DEEPSEEK_CRED_TAG: &str = "deepseek";
const DEEPSEEK_MISSING_HINT: &str = "Run `pace auth set deepseek` to track DeepSeek balance.";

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
    balance_infos: Vec<DeepSeekBalanceInfo>,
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

fn parse_balance_decimal(raw: &str) -> Result<f64, TierBFetchError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || !trimmed.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        || !trimmed.bytes().any(|b| b.is_ascii_digit())
    {
        return Err(TierBFetchError::Transient(
            "invalid DeepSeek balance payload".to_owned(),
        ));
    }
    let val = trimmed
        .parse::<f64>()
        .map_err(|_| TierBFetchError::Transient("invalid DeepSeek balance payload".to_owned()))?;
    if !val.is_finite() || val < 0.0 {
        return Err(TierBFetchError::Transient(
            "invalid DeepSeek balance payload".to_owned(),
        ));
    }
    Ok(val)
}

fn is_valid_currency_code(code: &str) -> bool {
    (2..=8).contains(&code.len()) && code.bytes().all(|b| b.is_ascii_uppercase())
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
    let mut balances = Vec::with_capacity(env.balance_infos.len());
    for info in env.balance_infos {
        let code = info.currency.trim().to_ascii_uppercase();
        if !is_valid_currency_code(&code) {
            return Err(TierBFetchError::Transient(
                "invalid DeepSeek balance payload".to_owned(),
            ));
        }
        let total = parse_balance_decimal(&info.total_balance)?;
        if let Some(granted) = info.granted_balance.as_deref() {
            let _ = parse_balance_decimal(granted)?;
        }
        if let Some(topped) = info.topped_up_balance.as_deref() {
            let _ = parse_balance_decimal(topped)?;
        }
        balances.push(DeepSeekCurrencyBalance {
            currency: code,
            total,
        });
    }
    Ok(DeepSeekBalancePayload {
        is_available: env.is_available,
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
    let positive: Vec<String> = payload
        .balances
        .iter()
        .filter(|b| b.total > 0.0)
        .map(|b| format_currency_amount(&b.currency, b.total))
        .collect();
    if !payload.is_available || positive.is_empty() {
        return build_exhausted_balance_snapshot(
            ProviderId::DeepSeek,
            "DeepSeek",
            "Credit balance",
            fetched_at,
            source_health,
            last_attempt,
        );
    }
    let hint = format!("DeepSeek balance: {} remaining.", positive.join(", "));
    build_detected_balance_snapshot(ProviderId::DeepSeek, &hint, detected_path)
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
                slot_key: &entry.account_label,
                detected_path: detected_path.clone(),
            };
            probe_tier_b_slot(
                ctx,
                &req,
                |secret| fetch_deepseek_balance(ctx.cmd, secret),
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
    fn deepseek_separates_usd_and_cny_handles_exhausted_and_rejects_bad_decimals()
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

        // Dual USD + CNY are explicitly separated and never summed.
        cmd.on_url(
            DEEPSEEK_BALANCE_URL,
            200,
            r#"{"is_available":true,"balance_infos":[{"currency":"USD","total_balance":"12.40","granted_balance":"2.40","topped_up_balance":"10.00"},{"currency":"CNY","total_balance":"50.00"}]}"#,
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
        assert_eq!(dual.snapshot.source_health, SourceHealth::DetectedNoApi);
        let ProviderState::Unconfigured { hint } = &dual.snapshot.state else {
            return Err("expected DetectedNoApi dual-currency state".into());
        };
        assert_eq!(
            hint.as_str(),
            "DeepSeek balance: $12.40 USD, ¥50.00 CNY remaining."
        );
        assert!(!hint.as_str().contains("62.40"));

        // !is_available -> Exhausted even with positive strings.
        cmd.on_url(
            DEEPSEEK_BALANCE_URL,
            200,
            r#"{"is_available":false,"balance_infos":[{"currency":"USD","total_balance":"5.00"}]}"#,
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
            return Err("expected Exhausted active state".into());
        };
        assert_eq!(windows[0].pace, PaceStatus::Exhausted);
        assert!(windows[0].elapsed.is_none());

        // Reject NaN/negative/exponent decimals cleanly once grace cache is cold.
        let cold_clock = VirtualClock::new(1_765_000_000 + 3_600);
        for bad_body in [
            r#"{"is_available":true,"balance_infos":[{"currency":"USD","total_balance":"NaN"}]}"#,
            r#"{"is_available":true,"balance_infos":[{"currency":"USD","total_balance":"-1.00"}]}"#,
            r#"{"is_available":true,"balance_infos":[{"currency":"USD","total_balance":"1e5"}]}"#,
        ] {
            cmd.on_url(DEEPSEEK_BALANCE_URL, 200, bad_body);
            let bad = probe_slots(&ProviderProbeContext {
                fs: &fs,
                cmd: &cmd,
                clock: &cold_clock,
                cache: &CacheLoad::Missing,
                persist_cache_root: None,
                allow_macos_keychain: false,
                force_live: true,
                secret_store: &store,
                auth_index: &idx,
            });
            assert!(matches!(bad.snapshot.state, ProviderState::Degraded { .. }));
            assert_eq!(
                bad.snapshot.last_attempt.as_ref().map(|a| a.kind),
                Some(RefreshAttemptKind::TransientError)
            );
        }

        // Zero secret leaks across args, JSON, Debug, and cache files.
        for (_, args, _) in cmd.calls() {
            assert!(args.iter().all(|a| !a.contains(sentinel)));
        }
        assert!(!serde_json::to_string(&unavailable.snapshot)?.contains(sentinel));
        assert!(!format!("{:?}", unavailable.snapshot).contains(sentinel));
        let Some([bal_file, _]) = provider_balance_cache_files(ProviderId::DeepSeek) else {
            return Err("missing deepseek cache filename".into());
        };
        let raw_cache = std::fs::read_to_string(cache_root.join("pace").join(bal_file))?;
        assert!(!raw_cache.contains(sentinel));
        Ok(())
    }
}
