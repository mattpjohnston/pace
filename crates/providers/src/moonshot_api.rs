//! Opt-in read-only Moonshot/Kimi balance adapter querying `api.moonshot.ai` (USD) or
//! `api.moonshot.cn` (CNY) via stdin-piped `curl --disable -K -` with keys stored strictly in
//! the OS secret store.

use crate::kimi_local::detect_local_kimi_path;
use crate::registry::{ProviderProbeContext, ProviderProbeOutcome};
use crate::secret_store::ApiRegion;
use crate::tier_b_balance::{
    TierBFetchError, TierBSlotRequest, auth_index_detected_path, build_active_balance_snapshot,
    build_exhausted_balance_snapshot, fetch_bearer_json, outcome_from_slots, probe_tier_b_slot,
    slots_for_provider, validate_opt_non_negative,
};
use pace_core::{
    CommandRunner, CreditBalanceEntry, ProviderId, ProviderSnapshot, RefreshAttempt, SourceHealth,
};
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
    // Evaluate authoritative exhaustion before validating optional breakdown fields so a negative
    // cash balance on an exhausted account never turns into a transient error.
    let (voucher_balance, cash_balance) = if env.data.available <= 0.0 {
        (
            env.data.voucher.filter(|v| v.is_finite()),
            env.data.cash.filter(|v| v.is_finite()),
        )
    } else {
        (
            validate_opt_non_negative(env.data.voucher, "invalid Moonshot balance payload")?,
            validate_opt_non_negative(env.data.cash, "invalid Moonshot balance payload")?,
        )
    };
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
    let credit_balances = CreditBalanceEntry::new(
        currency,
        Some(payload.available_balance),
        payload.cash_balance,
        payload.voucher_balance,
        None,
        Some(fetched_at),
    )
    .into_iter()
    .collect();
    if payload.available_balance <= 0.0 {
        return build_exhausted_balance_snapshot(
            ProviderId::Kimi,
            plan_label,
            pool_label,
            fetched_at,
            source_health,
            last_attempt,
            credit_balances,
        );
    }
    build_active_balance_snapshot(
        ProviderId::Kimi,
        plan_label,
        credit_balances,
        source_health,
        last_attempt,
        detected_path,
    )
}

/// Probes all configured Moonshot/Kimi slots in `ctx.auth_index`, falling back cleanly to the
/// zero-secret local Kimi probe when no slot exists.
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
            let req = TierBSlotRequest {
                provider: ProviderId::Kimi,
                cred_tag: MOONSHOT_CRED_TAG,
                entry,
                detected_path: detected_path.clone(),
            };
            probe_tier_b_slot(
                ctx,
                &req,
                |live| {
                    let region = live.region.unwrap_or(ApiRegion::Global);
                    format!("{}:{}", live.account_label, region.as_str())
                },
                |live, secret| {
                    let region = live.region.unwrap_or(ApiRegion::Global);
                    fetch_moonshot_balance(ctx.cmd, region, secret)
                },
                |_p, _now| false,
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
    use crate::secret_store::{
        ApiRegion, AuthIndex, AuthIndexEntry, provider_balance_cache_files, save_auth_index_to_dir,
    };
    use crate::tier_b_balance::test_support::{MockSecretStore, StubCurlRunner};
    use pace_core::{
        PaceStatus, ProviderId, ProviderState, RefreshAttemptKind, SourceHealth, VirtualClock,
        WindowKind,
    };
    use tempfile::TempDir;

    fn kimi_index(
        account: &str,
        region: Option<ApiRegion>,
    ) -> Result<AuthIndex, Box<dyn std::error::Error>> {
        let mut idx = AuthIndex::default();
        idx.upsert(AuthIndexEntry {
            provider_id: ProviderId::Kimi,
            account_label: account.to_owned(),
            region,
            updated_at_unix_secs: 1_765_000_000,
            revision: 0,
        })?;
        Ok(idx)
    }

    #[test]
    fn moonshot_routes_global_usd_and_cn_cny_as_connected_active_accounts()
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

        let global_idx = kimi_index("default", Some(ApiRegion::Global))?;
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
        assert_eq!(global.snapshot.source_health, SourceHealth::LiveApi);
        assert!(matches!(
            global.snapshot.state,
            ProviderState::Active { .. }
        ));
        assert_eq!(
            global.snapshot.detected_path.as_deref(),
            Some(kimi_dir.to_string_lossy().as_ref())
        );
        assert_eq!(global.snapshot.credit_balances[0].currency.as_str(), "USD");
        assert_eq!(global.snapshot.credit_balances[0].remaining, Some(14.2));

        let cn_idx = kimi_index("default", Some(ApiRegion::Cn))?;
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
        assert_eq!(cn.snapshot.credit_balances[0].currency.as_str(), "CNY");
        assert_eq!(cn.snapshot.credit_balances[0].remaining, Some(98.5));
        assert_eq!(cmd.calls().len(), 2);
        Ok(())
    }

    #[test]
    fn moonshot_cn_recovery_hint_negative_cash_exhausted_and_empty_slot_fallback()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = StubCurlRunner::new();
        let clock = VirtualClock::new(1_765_000_000);
        let store = MockSecretStore::new();

        // Direct empty-slot fallback delegates to local Kimi probe.
        let empty = AuthIndex::default();
        let fallback = probe_slots(&ProviderProbeContext {
            fs: &fs,
            cmd: &cmd,
            clock: &clock,
            cache: &CacheLoad::Missing,
            persist_cache_root: None,
            allow_macos_keychain: false,
            force_live: false,
            secret_store: &store,
            auth_index: &empty,
        });
        assert!(matches!(
            fallback.snapshot.state,
            ProviderState::Unconfigured { .. }
        ));

        // CN recovery command preserves `--account` and `--region cn` for missing and 401 paths.
        let cn_named = kimi_index("work", Some(ApiRegion::Cn))?;
        let missing = probe_slots(&ProviderProbeContext {
            fs: &fs,
            cmd: &cmd,
            clock: &clock,
            cache: &CacheLoad::Missing,
            persist_cache_root: None,
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &cn_named,
        });
        let ProviderState::Degraded { reason } = &missing.snapshot.state else {
            return Err("expected degraded missing CN key".into());
        };
        assert!(reason.as_str().contains("--account work --region cn"));

        // Negative available + negative cash balance still emits Exhausted (WindowKind::Balance).
        store.insert(ProviderId::Kimi, "work", "sk-ms-cn-01");
        cmd.on_url(
            MOONSHOT_CN_BALANCE_URL,
            200,
            r#"{"code":0,"status":true,"data":{"available_balance":-2.5,"cash_balance":-2.5,"voucher_balance":0.0}}"#,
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
            auth_index: &cn_named,
        });
        let ProviderState::Active {
            plan_label,
            windows,
            ..
        } = &exh.snapshot.state
        else {
            return Err("expected exhausted active state".into());
        };
        assert_eq!(plan_label.as_str(), "Moonshot (CNY)");
        assert_eq!(windows[0].kind, WindowKind::Balance);
        assert_eq!(windows[0].pace, PaceStatus::Exhausted);
        assert!(windows[0].elapsed.is_none());
        assert_eq!(exh.snapshot.credit_balances[0].remaining, Some(-2.5));

        // 401 on CN account also emits `--region cn`.
        cmd.on_url(MOONSHOT_CN_BALANCE_URL, 401, "bad");
        let unauth = probe_slots(&ProviderProbeContext {
            fs: &fs,
            cmd: &cmd,
            clock: &clock,
            cache: &CacheLoad::Missing,
            persist_cache_root: Some(&cache_root),
            allow_macos_keychain: false,
            force_live: true,
            secret_store: &store,
            auth_index: &cn_named,
        });
        let ProviderState::Degraded { reason } = &unauth.snapshot.state else {
            return Err("expected degraded 401".into());
        };
        assert!(reason.as_str().contains("--account work --region cn"));
        assert_eq!(
            unauth.snapshot.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::AuthExpired)
        );

        let Some([bal_file, _]) = provider_balance_cache_files(ProviderId::Kimi) else {
            return Err("missing kimi cache filename".into());
        };
        assert!(!cache_root.join("pace").join(bal_file).exists());
        Ok(())
    }

    #[test]
    fn moonshot_aborts_stale_publish_when_region_changes_mid_refresh()
    -> Result<(), Box<dyn std::error::Error>> {
        use pace_core::{CommandError, CommandOutput, CommandRunner, SecretStoreError};

        struct MutatingRunner<'a> {
            cfg_root: &'a std::path::Path,
        }
        impl CommandRunner for MutatingRunner<'_> {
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
                let mut idx = AuthIndex::default();
                let _ = idx.upsert(AuthIndexEntry {
                    provider_id: ProviderId::Kimi,
                    account_label: "default".to_owned(),
                    region: Some(ApiRegion::Cn),
                    updated_at_unix_secs: 1_765_000_005,
                    revision: 2,
                });
                let _ = save_auth_index_to_dir(self.cfg_root, &idx);
                let body = r#"{"code":0,"status":true,"data":{"available_balance":10.0}}"#;
                Ok(CommandOutput {
                    exit_code: 0,
                    stdout: format!("{body}\n{}200\n", crate::http_curl::CURL_HTTP_STATUS_MARKER),
                    stderr: String::new(),
                })
            }
        }

        let tmp = TempDir::new()?;
        let cfg_root = tmp.path().join(".config");
        let cache_root = tmp.path().join(".cache");
        let mut idx = kimi_index("default", Some(ApiRegion::Global))?;
        save_auth_index_to_dir(&cfg_root, &idx)?;
        idx.entries[0].revision = 1;
        let fs = RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let cmd = MutatingRunner {
            cfg_root: &cfg_root,
        };
        let clock = VirtualClock::new(1_765_000_000);
        let store = MockSecretStore::new();
        store.insert(ProviderId::Kimi, "default", "sk-old-global");
        let _ = SecretStoreError::NotFound;

        let out = probe_slots(&ProviderProbeContext {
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
        assert!(matches!(out.snapshot.state, ProviderState::Degraded { .. }));
        assert!(!cache_root.join("pace/moonshot-balance.json").exists());
        Ok(())
    }

    #[test]
    fn kimi_local_hint_mentions_auth_set_kimi() {
        assert!(crate::kimi_local::KIMI_HINT.contains("pace auth set kimi"));
    }
}
