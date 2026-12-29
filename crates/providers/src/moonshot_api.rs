//! Opt-in read-only Moonshot/Kimi balance adapter querying `api.moonshot.ai` (USD) or
//! `api.moonshot.cn` (CNY) via stdin-piped `curl --disable -K -` with keys stored strictly in
//! the OS secret store.

use crate::kimi_local::detect_local_kimi_path;
use crate::registry::{ProviderProbeContext, ProviderProbeOutcome};
use crate::secret_store::ApiRegion;
use crate::tier_b_balance::{
    TierBFetchError, TierBSlotRequest, auth_index_detected_path, build_detected_balance_snapshot,
    build_exhausted_balance_snapshot, fetch_bearer_json, format_currency_amount,
    outcome_from_slots, probe_tier_b_slot, slots_for_provider, validate_opt_non_negative,
};
use pace_core::{CommandRunner, ProviderId, ProviderSnapshot, RefreshAttempt, SourceHealth};
use serde::{Deserialize, Serialize};

pub(crate) const MOONSHOT_GLOBAL_BALANCE_URL: &str = "https://api.moonshot.ai/v1/users/me/balance";
pub(crate) const MOONSHOT_CN_BALANCE_URL: &str = "https://api.moonshot.cn/v1/users/me/balance";
const MOONSHOT_CRED_TAG: &str = "moonshot";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct MoonshotBalancePayload {
    region: ApiRegion,
    available_balance: f64,
    voucher_balance: Option<f64>,
    cash_balance: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct MoonshotEnvelope {
    #[serde(default)]
    code: Option<i64>,
    #[serde(default)]
    status: Option<bool>,
    data: MoonshotData,
}

#[derive(Debug, Deserialize)]
struct MoonshotData {
    #[serde(rename = "available_balance")]
    available: f64,
    #[serde(default, rename = "voucher_balance")]
    voucher: Option<f64>,
    #[serde(default, rename = "cash_balance")]
    cash: Option<f64>,
}

const fn region_meta(
    region: ApiRegion,
) -> (&'static str, &'static str, &'static str, &'static str) {
    match region {
        ApiRegion::Global => (
            MOONSHOT_GLOBAL_BALANCE_URL,
            "USD",
            "Moonshot (USD)",
            "Credit balance (USD)",
        ),
        ApiRegion::Cn => (
            MOONSHOT_CN_BALANCE_URL,
            "CNY",
            "Moonshot (CNY)",
            "Credit balance (CNY)",
        ),
    }
}

fn fetch_moonshot_balance(
    cmd: &dyn CommandRunner,
    region: ApiRegion,
    secret: &str,
) -> Result<MoonshotBalancePayload, TierBFetchError> {
    let (url, ..) = region_meta(region);
    let (status, body) = fetch_bearer_json(cmd, url, secret)?;
    match status {
        401 | 403 => return Err(TierBFetchError::Unauthorized(status)),
        429 => return Err(TierBFetchError::RateLimited),
        200 => {}
        other => return Err(TierBFetchError::Transient(format!("HTTP {other}"))),
    }
    let env: MoonshotEnvelope = serde_json::from_str(&body)
        .map_err(|_| TierBFetchError::Transient("invalid Moonshot balance payload".to_owned()))?;
    if env.status == Some(false) || env.code.is_some_and(|c| c != 0) {
        return Err(TierBFetchError::Transient(
            "Moonshot balance API reported error".to_owned(),
        ));
    }
    if !env.data.available.is_finite() {
        return Err(TierBFetchError::Transient(
            "invalid Moonshot balance payload".to_owned(),
        ));
    }
    let voucher_balance =
        validate_opt_non_negative(env.data.voucher, "invalid Moonshot balance payload")?;
    let cash_balance =
        validate_opt_non_negative(env.data.cash, "invalid Moonshot balance payload")?;
    Ok(MoonshotBalancePayload {
        region,
        available_balance: env.data.available,
        voucher_balance,
        cash_balance,
    })
}

fn build_moonshot_snapshot(
    payload: &MoonshotBalancePayload,
    fetched_at: u64,
    source_health: SourceHealth,
    last_attempt: Option<RefreshAttempt>,
    detected_path: Option<String>,
) -> ProviderSnapshot {
    let (_, currency, plan_label, pool_label) = region_meta(payload.region);
    if payload.available_balance <= 0.0 {
        return build_exhausted_balance_snapshot(
            ProviderId::Kimi,
            plan_label,
            pool_label,
            fetched_at,
            source_health,
            last_attempt,
        );
    }
    let avail = format_currency_amount(currency, payload.available_balance);
    let breakdown = match (payload.cash_balance, payload.voucher_balance) {
        (Some(cash), Some(voucher)) => {
            let sym = if currency == "CNY" { "¥" } else { "$" };
            format!(" (cash {sym}{cash:.2}, voucher {sym}{voucher:.2})")
        }
        _ => String::new(),
    };
    let hint = format!(
        "Moonshot balance: {avail} remaining{breakdown}; run `pace budget set kimi <usd>/month` to pace local spend."
    );
    build_detected_balance_snapshot(ProviderId::Kimi, &hint, detected_path)
}

/// Probes all configured Moonshot/Kimi slots in `ctx.auth_index`.
#[must_use]
pub fn probe_slots(ctx: &ProviderProbeContext<'_>) -> ProviderProbeOutcome {
    let slots = slots_for_provider(ctx.auth_index, ProviderId::Kimi);
    if slots.is_empty() {
        return ProviderProbeOutcome::new(crate::kimi_local::probe_with_cache(
            ctx.fs, ctx.cmd, ctx.clock, ctx.cache,
        ));
    }
    let detected_path = detect_local_kimi_path(ctx.fs).or_else(|| auth_index_detected_path(ctx.fs));
    let snaps: Vec<ProviderSnapshot> = slots
        .into_iter()
        .map(|entry| {
            let region = entry.region.unwrap_or(ApiRegion::Global);
            let slot_key = format!("{}:{}", entry.account_label, region.as_str());
            let req = TierBSlotRequest {
                provider: ProviderId::Kimi,
                cred_tag: MOONSHOT_CRED_TAG,
                entry,
                slot_key: &slot_key,
                detected_path: detected_path.clone(),
            };
            probe_tier_b_slot(
                ctx,
                &req,
                |secret| fetch_moonshot_balance(ctx.cmd, region, secret),
                |payload, fetched_at, health, attempt| {
                    build_moonshot_snapshot(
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
    outcome_from_slots(ProviderId::Kimi, snaps)
}

#[cfg(test)]
mod tests {
    use super::{MOONSHOT_CN_BALANCE_URL, MOONSHOT_GLOBAL_BALANCE_URL, probe_slots};
    use crate::cache::CacheLoad;
    use crate::fs_adapter::RealFileSystem;
    use crate::registry::ProviderProbeContext;
    use crate::secret_store::{ApiRegion, AuthIndex, AuthIndexEntry, provider_balance_cache_files};
    use crate::tier_b_balance::test_support::{MockSecretStore, StubCurlRunner};
    use pace_core::{
        PaceStatus, ProviderId, ProviderState, RefreshAttemptKind, SourceHealth, VirtualClock,
    };
    use tempfile::TempDir;

    fn kimi_index(region: Option<ApiRegion>) -> Result<AuthIndex, Box<dyn std::error::Error>> {
        let mut idx = AuthIndex::default();
        idx.upsert(AuthIndexEntry {
            provider_id: ProviderId::Kimi,
            account_label: "default".to_owned(),
            region,
            updated_at_unix_secs: 1_765_000_000,
            revision: 0,
        })?;
        Ok(idx)
    }

    #[test]
    fn moonshot_routes_global_usd_and_cn_cny_and_preserves_kimi_path()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let kimi_dir = tmp.path().join(".kimi");
        std::fs::create_dir_all(&kimi_dir)?;
        let cache_root = tmp.path().join(".cache");
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = StubCurlRunner::new();
        let clock = VirtualClock::new(1_765_000_000);
        let store = MockSecretStore::new();
        store.insert(ProviderId::Kimi, "default", "sk-ms-SENTINEL-KEY-445566");

        cmd.on_url(
            MOONSHOT_GLOBAL_BALANCE_URL,
            200,
            r#"{"code":0,"status":true,"data":{"available_balance":14.2,"voucher_balance":4.2,"cash_balance":10.0}}"#,
        );
        cmd.on_url(
            MOONSHOT_CN_BALANCE_URL,
            200,
            r#"{"code":0,"status":true,"data":{"available_balance":98.5,"voucher_balance":8.5,"cash_balance":90.0}}"#,
        );

        let global_idx = kimi_index(Some(ApiRegion::Global))?;
        let global = probe_slots(&ProviderProbeContext {
            fs: &fs,
            cmd: &cmd,
            clock: &clock,
            cache: &CacheLoad::Missing,
            persist_cache_root: Some(&cache_root),
            allow_macos_keychain: false,
            force_live: false,
            secret_store: &store,
            auth_index: &global_idx,
        });
        assert_eq!(global.snapshot.source_health, SourceHealth::DetectedNoApi);
        assert_eq!(
            global.snapshot.detected_path.as_deref(),
            Some(kimi_dir.to_string_lossy().as_ref())
        );
        let ProviderState::Unconfigured { hint } = &global.snapshot.state else {
            return Err("expected DetectedNoApi for positive USD balance".into());
        };
        assert!(hint.as_str().contains("$14.20 USD"));
        assert!(hint.as_str().contains("cash $10.00, voucher $4.20"));
        assert!(!hint.as_str().contains("CNY"));

        // Switching region hits `.cn` (not cached `.ai` slot) and labels CNY explicitly.
        let cn_idx = kimi_index(Some(ApiRegion::Cn))?;
        let cn = probe_slots(&ProviderProbeContext {
            fs: &fs,
            cmd: &cmd,
            clock: &clock,
            cache: &CacheLoad::Missing,
            persist_cache_root: Some(&cache_root),
            allow_macos_keychain: false,
            force_live: false,
            secret_store: &store,
            auth_index: &cn_idx,
        });
        let ProviderState::Unconfigured { hint } = &cn.snapshot.state else {
            return Err("expected DetectedNoApi for positive CNY balance".into());
        };
        assert!(hint.as_str().contains("¥98.50 CNY"));
        assert!(!hint.as_str().contains("USD"));
        assert_eq!(cmd.calls().len(), 2);
        Ok(())
    }

    #[test]
    fn moonshot_exhausted_error_and_zero_secret_leak() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = StubCurlRunner::new();
        let clock = VirtualClock::new(1_765_000_000);
        let store = MockSecretStore::new();
        let sentinel = "sk-ms-SENTINEL-KEY-445566";
        store.insert(ProviderId::Kimi, "default", sentinel);
        let global_idx = kimi_index(Some(ApiRegion::Global))?;

        // Zero/negative balance emits Exhausted Active window with no fake elapsed/ETA.
        cmd.on_url(
            MOONSHOT_GLOBAL_BALANCE_URL,
            200,
            r#"{"code":0,"status":true,"data":{"available_balance":0.0}}"#,
        );
        let exh = probe_slots(&ProviderProbeContext {
            fs: &fs,
            cmd: &cmd,
            clock: &clock,
            cache: &CacheLoad::Missing,
            persist_cache_root: Some(&cache_root),
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &global_idx,
        });
        let ProviderState::Active {
            plan_label,
            windows,
            ..
        } = &exh.snapshot.state
        else {
            return Err("expected Exhausted active state".into());
        };
        assert_eq!(plan_label.as_str(), "Moonshot (USD)");
        assert_eq!(windows[0].pace, PaceStatus::Exhausted);
        assert!(windows[0].elapsed.is_none());

        // Malformed status:false rejected cleanly (beyond grace TTL) and no secret leaks.
        let cold_clock = VirtualClock::new(1_765_000_000 + 3_600);
        cmd.on_url(
            MOONSHOT_GLOBAL_BALANCE_URL,
            200,
            r#"{"code":1,"status":false,"data":{"available_balance":10.0}}"#,
        );
        let bad = probe_slots(&ProviderProbeContext {
            fs: &fs,
            cmd: &cmd,
            clock: &cold_clock,
            cache: &CacheLoad::Missing,
            persist_cache_root: None,
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &global_idx,
        });
        assert!(matches!(bad.snapshot.state, ProviderState::Degraded { .. }));
        assert_eq!(
            bad.snapshot.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::TransientError)
        );
        let Some([bal_file, _]) = provider_balance_cache_files(ProviderId::Kimi) else {
            return Err("missing kimi cache filename".into());
        };
        let raw_cache = std::fs::read_to_string(cache_root.join("pace").join(bal_file))?;
        assert!(!raw_cache.contains(sentinel));
        assert!(!serde_json::to_string(&bad.snapshot)?.contains(sentinel));
        for (_, args, _) in cmd.calls() {
            assert!(args.iter().all(|a| !a.contains(sentinel)));
        }
        Ok(())
    }

    #[test]
    fn kimi_local_hint_mentions_auth_set_kimi() {
        assert!(crate::kimi_local::KIMI_HINT.contains("pace auth set kimi"));
    }
}
