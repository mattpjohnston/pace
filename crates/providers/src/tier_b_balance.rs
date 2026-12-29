//! Shared non-secret HTTP fetch, per-slot caching, backoff, and secret-resolution helpers for
//! opt-in Tier B credit/balance adapters (`OpenRouter`, `Moonshot/Kimi`, `DeepSeek`).

use crate::budgets::config_file_candidates;
use crate::cache::{
    make_attempt_failure, make_degraded, make_unconfigured, probe_local_only_with_cache,
    static_label,
};
use crate::http_curl::{
    ApiBackoffState, CurlHttpError, DEFAULT_CURL_MAX_BYTES, curl_get_json_with_headers,
    hash_cred_generation, pace_cache_candidates, persist_pace_cache_json,
};
use crate::secret_store::{
    AUTH_INDEX_FILE_NAME, AuthIndex, AuthIndexEntry, DEFAULT_ACCOUNT_LABEL, MAX_AUTH_INDEX_ENTRIES,
    provider_balance_cache_files,
};
use pace_core::{
    FileSystem, NonEmptyLabel, ProviderId, ProviderSnapshot, ProviderState, QuotaModel, Ratio,
    RefreshAttempt, RefreshAttemptKind, SecretStoreError, SourceHealth, WindowDuration, WindowKind,
    pacing::make_quota_window,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

pub(crate) const TIER_B_CURL_TIMEOUT_MS: u64 = 6_000;
pub(crate) const TIER_B_FRESH_TTL_SECS: u64 = 300;
pub(crate) const TIER_B_GRACE_TTL_SECS: u64 = 1_800;
pub(crate) const TIER_B_AUTH_BACKOFF_SECS: u64 = 300;
pub(crate) const TIER_B_RATE_LIMIT_BACKOFF_SECS: u64 = 600;
pub(crate) const TIER_B_TRANSIENT_BACKOFF_SECS: u64 = 120;
pub(crate) const TIER_B_CURL_MISSING_BACKOFF_SECS: u64 = 1_800;
const TIER_B_CACHE_RETENTION_SECS: u64 = 86_400;
const TIER_B_FUTURE_SKEW_SECS: u64 = 300;
const MAX_TIER_B_CACHE_BYTES: usize = 64 * 1024;
const TIER_B_CACHE_SCHEMA_VERSION: u32 = 1;

const BACKOFF_REASON_UNAUTHORIZED: &str = "unauthorized";
const BACKOFF_REASON_RATE_LIMITED: &str = "rate_limited";
const BACKOFF_REASON_CURL_MISSING: &str = "curl_missing";
const BACKOFF_REASON_TRANSIENT: &str = "network_error";

/// Non-secret cached balance payload for a single Tier B account slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CachedBalanceSlot<T> {
    pub(crate) fetched_at_unix_secs: u64,
    pub(crate) cred_fingerprint: String,
    pub(crate) payload: T,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BalanceCacheFile<T> {
    schema_version: u32,
    slots: BTreeMap<String, CachedBalanceSlot<T>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BackoffMapFile {
    schema_version: u32,
    #[serde(default)]
    slots: BTreeMap<String, ApiBackoffState>,
}

/// Sanitized fetch error returned by Tier B HTTPS balance probes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TierBFetchError {
    /// Upstream rejected the API key (HTTP 401 or 403). Never serves cached data.
    Unauthorized(u16),
    /// Upstream rate-limited requests (HTTP 429).
    RateLimited,
    /// `curl` executable was not found on `$PATH`.
    CurlNotFound,
    /// Network, timeout, unexpected HTTP status, or invalid JSON payload.
    Transient(String),
}

/// Returns the strict XDG path to `auth-index.json` when it exists as a readable regular file
/// (never creating or reading secret contents).
#[must_use]
pub(crate) fn auth_index_detected_path(fs: &dyn FileSystem) -> Option<String> {
    config_file_candidates(fs, AUTH_INDEX_FILE_NAME)
        .into_iter()
        .find(|p| fs.file_mtime_nanos(p).is_ok())
}

/// Returns the strict XDG path to `auth-index.json` when it contains at least one slot for
/// `provider`.
#[must_use]
pub(crate) fn auth_index_path_for_provider(
    fs: &dyn FileSystem,
    provider: ProviderId,
) -> Option<String> {
    let path = auth_index_detected_path(fs)?;
    let crate::secret_store::AuthIndexLoad::Loaded(idx) = crate::secret_store::load_auth_index(fs)
    else {
        return None;
    };
    idx.entries
        .iter()
        .any(|e| e.provider_id == provider)
        .then_some(path)
}

/// Returns configured `auth-index.json` slots for `provider` capped at [`MAX_AUTH_INDEX_ENTRIES`].
#[must_use]
pub(crate) fn slots_for_provider(index: &AuthIndex, provider: ProviderId) -> Vec<&AuthIndexEntry> {
    index
        .entries
        .iter()
        .filter(|e| e.provider_id == provider)
        .take(MAX_AUTH_INDEX_ENTRIES)
        .collect()
}

/// Formats a currency balance without ever mixing or converting currencies.
#[must_use]
pub(crate) fn format_currency_amount(currency: &str, amount: f64) -> String {
    match currency {
        "USD" => format!("${amount:.2} USD"),
        "CNY" => format!("¥{amount:.2} CNY"),
        other => format!("{other} {amount:.2}"),
    }
}

/// Parses an optional JSON number ensuring it is finite and non-negative.
pub(crate) fn validate_opt_non_negative(
    value: Option<f64>,
    err_msg: &str,
) -> Result<Option<f64>, TierBFetchError> {
    match value {
        None => Ok(None),
        Some(v) if v.is_finite() && v >= 0.0 => Ok(Some(v)),
        Some(_) => Err(TierBFetchError::Transient(err_msg.to_owned())),
    }
}

/// Attaches slot identity (`account_label`, `detected_path`, and `QuotaModel::CreditBalance`).
#[must_use]
pub(crate) fn attach_slot_identity(
    mut snap: ProviderSnapshot,
    account_label: &str,
    detected_path: Option<String>,
) -> ProviderSnapshot {
    snap.account_label = NonEmptyLabel::new(account_label).ok();
    snap.detected_path = detected_path;
    snap.quota_model = Some(QuotaModel::CreditBalance);
    snap
}

/// Formats the `pace auth set <slug>` remediation command for a given slot.
#[must_use]
pub(crate) fn auth_set_cmd(provider: ProviderId, account_label: &str) -> String {
    if account_label == DEFAULT_ACCOUNT_LABEL {
        format!("pace auth set {}", provider.cli_slug())
    } else {
        format!(
            "pace auth set {} --account {account_label}",
            provider.cli_slug()
        )
    }
}

/// Builds a `ProviderSnapshot` representing a missing-secret or unconfigured Tier B slot fallback.
#[must_use]
pub(crate) fn probe_missing_tier_b(
    ctx: &crate::registry::ProviderProbeContext<'_>,
    provider: ProviderId,
    missing_hint: &str,
) -> crate::registry::ProviderProbeOutcome {
    crate::registry::ProviderProbeOutcome::new(probe_local_only_with_cache(
        provider,
        None,
        missing_hint,
        ctx.clock,
        ctx.cache,
    ))
}

/// Builds an exhausted `Active` snapshot when a credit balance provider reports zero/negative credit
/// or `is_available == false`. Never fabricates elapsed time or reset ETA.
#[must_use]
pub(crate) fn build_exhausted_balance_snapshot(
    provider: ProviderId,
    plan_label: &str,
    pool_label: &str,
    fetched_at: u64,
    source_health: SourceHealth,
    last_attempt: Option<RefreshAttempt>,
) -> ProviderSnapshot {
    let window = make_quota_window(
        WindowKind::Monthly,
        Some(static_label(pool_label)),
        Ratio::ONE,
        None,
        WindowDuration::MONTHLY_30D,
        Some(fetched_at),
        None,
        None,
    );
    ProviderSnapshot {
        id: provider,
        display_name: static_label(provider.display_name()),
        short_code: static_label(provider.short_code()),
        account_label: None,
        account_active: None,
        source_health,
        detected_path: None,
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

/// Builds an honest `DetectedNoApi` snapshot surfacing an uncapped positive balance or verified key
/// without inventing a percentage denominator.
#[must_use]
pub(crate) fn build_detected_balance_snapshot(
    provider: ProviderId,
    hint: &str,
    detected_path: Option<String>,
) -> ProviderSnapshot {
    let mut snap = make_unconfigured(provider, SourceHealth::DetectedNoApi, detected_path, hint);
    snap.quota_model = Some(QuotaModel::CreditBalance);
    snap
}

/// Builds a `ProviderProbeOutcome` from one or more probed Tier B account snapshots.
#[must_use]
pub(crate) fn outcome_from_slots(
    provider: ProviderId,
    snapshots: Vec<ProviderSnapshot>,
) -> crate::registry::ProviderProbeOutcome {
    let mut iter = snapshots.into_iter();
    let Some(first) = iter.next() else {
        return crate::registry::ProviderProbeOutcome::new(make_unconfigured(
            provider,
            SourceHealth::Missing,
            None,
            "No API key configured.",
        ));
    };
    let rest: Vec<ProviderSnapshot> = iter.collect();
    crate::registry::ProviderProbeOutcome::new(first).with_extra_snapshots(rest)
}

fn load_map_from_candidates<M: DeserializeOwned>(
    fs: &dyn FileSystem,
    home: &str,
    filename: &str,
) -> Option<M> {
    for path in pace_cache_candidates(fs, home, filename) {
        let Ok((bytes, false)) = fs.read_regular_bytes_bounded(&path, MAX_TIER_B_CACHE_BYTES)
        else {
            continue;
        };
        let Ok(raw) = std::str::from_utf8(&bytes) else {
            continue;
        };
        let Ok(parsed) = serde_json::from_str::<M>(raw) else {
            continue;
        };
        return Some(parsed);
    }
    None
}

fn load_map_from_root<M: DeserializeOwned>(
    fs: &dyn FileSystem,
    cache_root: &Path,
    filename: &str,
) -> Option<M> {
    let path = cache_root.join("pace").join(filename);
    let path_str = path.to_string_lossy();
    let Ok((bytes, false)) = fs.read_regular_bytes_bounded(&path_str, MAX_TIER_B_CACHE_BYTES)
    else {
        return None;
    };
    let raw = std::str::from_utf8(&bytes).ok()?;
    serde_json::from_str::<M>(raw).ok()
}

fn load_cached_slot<T: DeserializeOwned>(
    fs: &dyn FileSystem,
    home: &str,
    balance_file: &str,
    slot_key: &str,
    cred_fp: &str,
    now_secs: u64,
    max_age_secs: u64,
) -> Option<CachedBalanceSlot<T>> {
    let file: BalanceCacheFile<T> = load_map_from_candidates(fs, home, balance_file)?;
    if file.schema_version != TIER_B_CACHE_SCHEMA_VERSION {
        return None;
    }
    let slot = file.slots.get(slot_key)?;
    if slot.cred_fingerprint != cred_fp {
        return None;
    }
    if slot.fetched_at_unix_secs > now_secs.saturating_add(TIER_B_FUTURE_SKEW_SECS) {
        return None;
    }
    if now_secs.saturating_sub(slot.fetched_at_unix_secs) > max_age_secs {
        return None;
    }
    // Re-serialize/deserialize is avoided; caller only needs the matched slot entry.
    file.slots
        .into_iter()
        .find(|(k, _)| k == slot_key)
        .map(|(_, v)| v)
}

fn save_cached_slot<T: Serialize + DeserializeOwned>(
    fs: &dyn FileSystem,
    cache_root: &Path,
    balance_file: &str,
    slot_key: &str,
    entry: CachedBalanceSlot<T>,
    now_secs: u64,
) {
    let mut map = load_map_from_root::<BalanceCacheFile<T>>(fs, cache_root, balance_file)
        .filter(|m| m.schema_version == TIER_B_CACHE_SCHEMA_VERSION)
        .unwrap_or(BalanceCacheFile {
            schema_version: TIER_B_CACHE_SCHEMA_VERSION,
            slots: BTreeMap::new(),
        });
    let max_future = now_secs.saturating_add(TIER_B_FUTURE_SKEW_SECS);
    map.slots.retain(|_, v| {
        v.fetched_at_unix_secs <= max_future
            && now_secs.saturating_sub(v.fetched_at_unix_secs) <= TIER_B_CACHE_RETENTION_SECS
    });
    map.slots.insert(slot_key.to_owned(), entry);
    while map.slots.len() > MAX_AUTH_INDEX_ENTRIES {
        let Some(oldest_key) = map
            .slots
            .iter()
            .min_by_key(|(_, v)| v.fetched_at_unix_secs)
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        map.slots.remove(&oldest_key);
    }
    persist_pace_cache_json(cache_root, balance_file, &map);
}

fn load_slot_backoff(
    fs: &dyn FileSystem,
    home: &str,
    backoff_file: &str,
    slot_key: &str,
    cred_fp: &str,
    now_secs: u64,
) -> Option<ApiBackoffState> {
    let file: BackoffMapFile = load_map_from_candidates(fs, home, backoff_file)?;
    if file.schema_version != TIER_B_CACHE_SCHEMA_VERSION {
        return None;
    }
    let state = file.slots.get(slot_key)?.clone();
    if state.retry_after_unix <= now_secs {
        return None;
    }
    if state.reason != BACKOFF_REASON_CURL_MISSING
        && state.cred_fingerprint.as_deref() != Some(cred_fp)
    {
        return None;
    }
    Some(state)
}

fn save_slot_backoff(
    fs: &dyn FileSystem,
    cache_root: &Path,
    backoff_file: &str,
    slot_key: &str,
    state: ApiBackoffState,
    now_secs: u64,
) {
    let mut map = load_map_from_root::<BackoffMapFile>(fs, cache_root, backoff_file)
        .filter(|m| m.schema_version == TIER_B_CACHE_SCHEMA_VERSION)
        .unwrap_or(BackoffMapFile {
            schema_version: TIER_B_CACHE_SCHEMA_VERSION,
            slots: BTreeMap::new(),
        });
    map.slots.retain(|_, v| v.retry_after_unix > now_secs);
    map.slots.insert(slot_key.to_owned(), state);
    while map.slots.len() > MAX_AUTH_INDEX_ENTRIES {
        let Some(soonest_key) = map
            .slots
            .iter()
            .min_by_key(|(_, v)| v.retry_after_unix)
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        map.slots.remove(&soonest_key);
    }
    persist_pace_cache_json(cache_root, backoff_file, &map);
}

fn clear_slot_backoff(
    fs: &dyn FileSystem,
    cache_root: &Path,
    backoff_file: &str,
    slot_key: &str,
    fetch_started_at: u64,
    now_secs: u64,
) {
    let Some(mut map) = load_map_from_root::<BackoffMapFile>(fs, cache_root, backoff_file)
        .filter(|m| m.schema_version == TIER_B_CACHE_SCHEMA_VERSION)
    else {
        return;
    };
    let should_remove = map.slots.get(slot_key).is_some_and(|st| {
        st.retry_after_unix <= now_secs || st.written_at_unix <= fetch_started_at
    });
    if !should_remove {
        return;
    }
    map.slots.remove(slot_key);
    map.slots.retain(|_, v| v.retry_after_unix > now_secs);
    persist_pace_cache_json(cache_root, backoff_file, &map);
}

/// Executes an allowlisted HTTPS GET using `Authorization: Bearer <secret>` piped over curl stdin.
pub(crate) fn fetch_bearer_json(
    cmd: &dyn pace_core::CommandRunner,
    url: &str,
    secret: &str,
) -> Result<(u16, String), TierBFetchError> {
    let auth_header = format!("Bearer {secret}");
    let headers = [
        ("Authorization", auth_header.as_str()),
        ("Accept", "application/json"),
    ];
    curl_get_json_with_headers(
        cmd,
        url,
        &headers,
        TIER_B_CURL_TIMEOUT_MS,
        DEFAULT_CURL_MAX_BYTES,
    )
    .map_err(|err| match err {
        CurlHttpError::CurlNotFound => TierBFetchError::CurlNotFound,
        CurlHttpError::InvalidUrl | CurlHttpError::InvalidHeader => {
            TierBFetchError::Transient("request validation failed".to_owned())
        }
        CurlHttpError::NetworkError => TierBFetchError::Transient("network error".to_owned()),
        CurlHttpError::InvalidOutput => {
            TierBFetchError::Transient("invalid HTTP response".to_owned())
        }
    })
}

/// Resolves a slot's API key from the injected `SecretStore` without logging or leaking secrets.
pub(crate) fn resolve_slot_secret(
    ctx: &crate::registry::ProviderProbeContext<'_>,
    provider: ProviderId,
    entry: &AuthIndexEntry,
    detected_path: Option<String>,
) -> Result<String, Box<ProviderSnapshot>> {
    match ctx.secret_store.get(provider, &entry.account_label) {
        Ok(Some(secret)) => Ok(secret),
        Ok(None) => {
            let cmd = auth_set_cmd(provider, &entry.account_label);
            let reason = format!(
                "{} API key missing from OS secret store; run `{cmd}`",
                provider.display_name()
            );
            let snap = make_degraded(provider, detected_path.clone(), &reason).with_last_attempt(
                Some(make_attempt_failure(
                    RefreshAttemptKind::AuthExpired,
                    ctx.clock.now_unix_secs(),
                    &reason,
                )),
            );
            Err(Box::new(attach_slot_identity(
                snap,
                &entry.account_label,
                detected_path,
            )))
        }
        Err(SecretStoreError::PermissionDenied(_)) => {
            let reason = format!(
                "{} API key access denied by OS secret store",
                provider.display_name()
            );
            let snap = make_degraded(provider, detected_path.clone(), &reason).with_last_attempt(
                Some(make_attempt_failure(
                    RefreshAttemptKind::KeychainDenied,
                    ctx.clock.now_unix_secs(),
                    &reason,
                )),
            );
            Err(Box::new(attach_slot_identity(
                snap,
                &entry.account_label,
                detected_path,
            )))
        }
        Err(_) => {
            let reason = format!(
                "{} API key unavailable in OS secret store",
                provider.display_name()
            );
            let snap = make_degraded(provider, detected_path.clone(), &reason).with_last_attempt(
                Some(make_attempt_failure(
                    RefreshAttemptKind::TransientError,
                    ctx.clock.now_unix_secs(),
                    &reason,
                )),
            );
            Err(Box::new(attach_slot_identity(
                snap,
                &entry.account_label,
                detected_path,
            )))
        }
    }
}

fn backoff_for_error(
    err: &TierBFetchError,
    now_secs: u64,
    cred_fp: &str,
) -> (ApiBackoffState, RefreshAttemptKind, String) {
    match err {
        TierBFetchError::Unauthorized(code) => (
            ApiBackoffState {
                retry_after_unix: now_secs.saturating_add(TIER_B_AUTH_BACKOFF_SECS),
                written_at_unix: now_secs,
                cred_fingerprint: Some(cred_fp.to_owned()),
                reason: BACKOFF_REASON_UNAUTHORIZED.to_owned(),
            },
            RefreshAttemptKind::AuthExpired,
            format!("HTTP {code}"),
        ),
        TierBFetchError::RateLimited => (
            ApiBackoffState {
                retry_after_unix: now_secs.saturating_add(TIER_B_RATE_LIMIT_BACKOFF_SECS),
                written_at_unix: now_secs,
                cred_fingerprint: Some(cred_fp.to_owned()),
                reason: BACKOFF_REASON_RATE_LIMITED.to_owned(),
            },
            RefreshAttemptKind::RateLimited,
            "rate limited (HTTP 429)".to_owned(),
        ),
        TierBFetchError::CurlNotFound => (
            ApiBackoffState {
                retry_after_unix: now_secs.saturating_add(TIER_B_CURL_MISSING_BACKOFF_SECS),
                written_at_unix: now_secs,
                cred_fingerprint: Some(cred_fp.to_owned()),
                reason: BACKOFF_REASON_CURL_MISSING.to_owned(),
            },
            RefreshAttemptKind::TransientError,
            "curl not found".to_owned(),
        ),
        TierBFetchError::Transient(detail) => (
            ApiBackoffState {
                retry_after_unix: now_secs.saturating_add(TIER_B_TRANSIENT_BACKOFF_SECS),
                written_at_unix: now_secs,
                cred_fingerprint: Some(cred_fp.to_owned()),
                reason: BACKOFF_REASON_TRANSIENT.to_owned(),
            },
            RefreshAttemptKind::TransientError,
            detail.clone(),
        ),
    }
}

fn attempt_from_backoff(
    state: &ApiBackoffState,
    now_secs: u64,
    provider: ProviderId,
) -> (RefreshAttempt, String) {
    let (kind, detail) = match state.reason.as_str() {
        BACKOFF_REASON_UNAUTHORIZED => (
            RefreshAttemptKind::AuthExpired,
            format!("{} API key rejected", provider.display_name()),
        ),
        BACKOFF_REASON_RATE_LIMITED => (
            RefreshAttemptKind::RateLimited,
            format!(
                "{} balance API rate limited (backoff active)",
                provider.display_name()
            ),
        ),
        BACKOFF_REASON_CURL_MISSING => (
            RefreshAttemptKind::TransientError,
            format!(
                "curl unavailable for {} balance probe",
                provider.display_name()
            ),
        ),
        _ => (
            RefreshAttemptKind::TransientError,
            format!(
                "{} balance API temporarily unavailable (backoff active)",
                provider.display_name()
            ),
        ),
    };
    let mut attempt = make_attempt_failure(kind, now_secs, &detail);
    attempt.retry_after_unix_secs = Some(state.retry_after_unix);
    (attempt, detail)
}

fn build_failure_or_grace_snapshot<T, FBuild>(
    provider: ProviderId,
    account_label: &str,
    detected_path: Option<String>,
    attempt: RefreshAttempt,
    reason_text: &str,
    grace_slot: Option<CachedBalanceSlot<T>>,
    build_fn: FBuild,
) -> ProviderSnapshot
where
    FBuild: FnOnce(&T, u64, SourceHealth, Option<RefreshAttempt>) -> ProviderSnapshot,
{
    if attempt.kind == RefreshAttemptKind::AuthExpired {
        let cmd = auth_set_cmd(provider, account_label);
        let msg = format!(
            "{} API key rejected ({reason_text}); run `{cmd}`",
            provider.display_name()
        );
        let snap =
            make_degraded(provider, detected_path.clone(), &msg).with_last_attempt(Some(attempt));
        return attach_slot_identity(snap, account_label, detected_path);
    }
    if let Some(cached) = grace_slot {
        let candidate = build_fn(
            &cached.payload,
            cached.fetched_at_unix_secs,
            SourceHealth::SnapshotCache,
            Some(attempt.clone()),
        );
        if matches!(candidate.state, ProviderState::Active { .. }) {
            return attach_slot_identity(candidate, account_label, detected_path);
        }
        if let ProviderState::Unconfigured { hint } = candidate.state {
            let msg = format!("{reason_text}; last reading: {}", hint.as_str());
            let snap = make_degraded(provider, detected_path.clone(), &msg)
                .with_last_attempt(Some(attempt));
            return attach_slot_identity(snap, account_label, detected_path);
        }
    }
    let snap = make_degraded(provider, detected_path.clone(), reason_text)
        .with_last_attempt(Some(attempt));
    attach_slot_identity(snap, account_label, detected_path)
}

/// Shared per-slot cache, backoff, fetch, and grace-retention driver for Tier B balance adapters.
pub(crate) struct TierBSlotRequest<'a> {
    pub(crate) provider: ProviderId,
    pub(crate) cred_tag: &'a str,
    pub(crate) entry: &'a AuthIndexEntry,
    pub(crate) slot_key: &'a str,
    pub(crate) detected_path: Option<String>,
}

fn handle_tier_b_fetch_err<T, FBuild>(
    ctx: &crate::registry::ProviderProbeContext<'_>,
    req: &TierBSlotRequest<'_>,
    backoff_file: &str,
    cred_fp: &str,
    err: &TierBFetchError,
    grace_slot: Option<CachedBalanceSlot<T>>,
    build_fn: FBuild,
) -> ProviderSnapshot
where
    FBuild: FnOnce(&T, u64, SourceHealth, Option<RefreshAttempt>) -> ProviderSnapshot,
{
    let err_now = ctx.clock.now_unix_secs();
    let (backoff, kind, detail) = backoff_for_error(err, err_now, cred_fp);
    if let Some(cache_root) = ctx.persist_cache_root {
        save_slot_backoff(
            ctx.fs,
            cache_root,
            backoff_file,
            req.slot_key,
            backoff.clone(),
            err_now,
        );
    }
    let mut attempt = make_attempt_failure(kind, err_now, &detail);
    attempt.retry_after_unix_secs = Some(backoff.retry_after_unix);
    let reason = if matches!(err, TierBFetchError::Unauthorized(_)) {
        detail
    } else {
        format!(
            "{} balance probe failed ({detail})",
            req.provider.display_name()
        )
    };
    build_failure_or_grace_snapshot(
        req.provider,
        &req.entry.account_label,
        req.detected_path.clone(),
        attempt,
        &reason,
        grace_slot,
        build_fn,
    )
}

pub(crate) fn probe_tier_b_slot<T, FFetch, FBuild>(
    ctx: &crate::registry::ProviderProbeContext<'_>,
    req: &TierBSlotRequest<'_>,
    fetch_fn: FFetch,
    build_fn: FBuild,
) -> ProviderSnapshot
where
    T: Serialize + DeserializeOwned,
    FFetch: FnOnce(&str) -> Result<T, TierBFetchError>,
    FBuild: FnOnce(&T, u64, SourceHealth, Option<RefreshAttempt>) -> ProviderSnapshot,
{
    let Some([balance_file, backoff_file]) = provider_balance_cache_files(req.provider) else {
        let snap = make_degraded(
            req.provider,
            req.detected_path.clone(),
            "provider does not support balance caching",
        );
        return attach_slot_identity(snap, &req.entry.account_label, req.detected_path.clone());
    };
    let secret = match resolve_slot_secret(ctx, req.provider, req.entry, req.detected_path.clone())
    {
        Ok(s) => s,
        Err(snap) => return *snap,
    };
    let cred_fp = hash_cred_generation(req.cred_tag, secret.as_bytes());
    let home = ctx.fs.home_dir().unwrap_or("");
    let now_secs = ctx.clock.now_unix_secs();

    if !ctx.force_live
        && let Some(cached) = load_cached_slot::<T>(
            ctx.fs,
            home,
            balance_file,
            req.slot_key,
            &cred_fp,
            now_secs,
            TIER_B_FRESH_TTL_SECS,
        )
    {
        let snap = build_fn(
            &cached.payload,
            cached.fetched_at_unix_secs,
            SourceHealth::SnapshotCache,
            None,
        );
        return attach_slot_identity(snap, &req.entry.account_label, req.detected_path.clone());
    }

    let grace_slot = load_cached_slot::<T>(
        ctx.fs,
        home,
        balance_file,
        req.slot_key,
        &cred_fp,
        now_secs,
        TIER_B_GRACE_TTL_SECS,
    );

    if let Some(backoff) =
        load_slot_backoff(ctx.fs, home, backoff_file, req.slot_key, &cred_fp, now_secs)
    {
        let (attempt, reason) = attempt_from_backoff(&backoff, now_secs, req.provider);
        return build_failure_or_grace_snapshot(
            req.provider,
            &req.entry.account_label,
            req.detected_path.clone(),
            attempt,
            &reason,
            grace_slot,
            build_fn,
        );
    }

    let fetch_started_at = now_secs;
    match fetch_fn(&secret) {
        Ok(payload) => {
            let fetched_at = ctx.clock.now_unix_secs();
            let snap = build_fn(&payload, fetched_at, SourceHealth::LiveLocal, None);
            if let Some(cache_root) = ctx.persist_cache_root {
                save_cached_slot(
                    ctx.fs,
                    cache_root,
                    balance_file,
                    req.slot_key,
                    CachedBalanceSlot {
                        fetched_at_unix_secs: fetched_at,
                        cred_fingerprint: cred_fp,
                        payload,
                    },
                    fetched_at,
                );
                clear_slot_backoff(
                    ctx.fs,
                    cache_root,
                    backoff_file,
                    req.slot_key,
                    fetch_started_at,
                    fetched_at,
                );
            }
            attach_slot_identity(snap, &req.entry.account_label, req.detected_path.clone())
        }
        Err(err) => {
            handle_tier_b_fetch_err(ctx, req, backoff_file, &cred_fp, &err, grace_slot, build_fn)
        }
    }
}

#[cfg(test)]
pub mod test_support {
    use pace_core::{
        CommandError, CommandOutput, CommandRunner, ProviderId, SecretStore, SecretStoreError,
    };
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    /// In-memory `SecretStore` double for deterministic Tier B adapter tests.
    pub struct MockSecretStore {
        secrets: Mutex<BTreeMap<(String, String), String>>,
        error: Mutex<Option<SecretStoreError>>,
    }

    impl MockSecretStore {
        #[must_use]
        pub fn new() -> Self {
            Self {
                secrets: Mutex::new(BTreeMap::new()),
                error: Mutex::new(None),
            }
        }

        pub fn insert(&self, provider: ProviderId, account: &str, secret: &str) {
            if let Ok(mut map) = self.secrets.lock() {
                map.insert(
                    (provider.cli_slug().to_owned(), account.to_owned()),
                    secret.to_owned(),
                );
            }
        }

        pub fn set_error(&self, err: Option<SecretStoreError>) {
            if let Ok(mut guard) = self.error.lock() {
                *guard = err;
            }
        }
    }

    impl SecretStore for MockSecretStore {
        fn get(
            &self,
            provider: ProviderId,
            account: &str,
        ) -> Result<Option<String>, SecretStoreError> {
            if let Ok(guard) = self.error.lock()
                && let Some(err) = guard.as_ref()
            {
                return Err(err.clone());
            }
            Ok(self.secrets.lock().ok().and_then(|map| {
                map.get(&(provider.cli_slug().to_owned(), account.to_owned()))
                    .cloned()
            }))
        }

        fn set(
            &self,
            provider: ProviderId,
            account: &str,
            secret: &str,
        ) -> Result<(), SecretStoreError> {
            self.insert(provider, account, secret);
            Ok(())
        }

        fn delete(&self, provider: ProviderId, account: &str) -> Result<bool, SecretStoreError> {
            Ok(self.secrets.lock().is_ok_and(|mut map| {
                map.remove(&(provider.cli_slug().to_owned(), account.to_owned()))
                    .is_some()
            }))
        }
    }

    impl Default for MockSecretStore {
        fn default() -> Self {
            Self::new()
        }
    }

    type StubResponseMap = BTreeMap<String, Result<(u16, String), CommandError>>;

    /// Recorded stub `CommandRunner` returning canned curl HTTP responses per URL.
    pub struct StubCurlRunner {
        responses: Mutex<StubResponseMap>,
        calls: Mutex<Vec<(String, Vec<String>, String)>>,
    }

    impl StubCurlRunner {
        #[must_use]
        pub fn new() -> Self {
            Self {
                responses: Mutex::new(BTreeMap::new()),
                calls: Mutex::new(Vec::new()),
            }
        }

        pub fn on_url(&self, url: &str, status: u16, body: &str) {
            if let Ok(mut map) = self.responses.lock() {
                map.insert(url.to_owned(), Ok((status, body.to_owned())));
            }
        }

        pub fn on_url_err(&self, url: &str, err: CommandError) {
            if let Ok(mut map) = self.responses.lock() {
                map.insert(url.to_owned(), Err(err));
            }
        }

        pub fn calls(&self) -> Vec<(String, Vec<String>, String)> {
            self.calls.lock().map_or_default(|g| g.clone())
        }
    }

    impl Default for StubCurlRunner {
        fn default() -> Self {
            Self::new()
        }
    }

    impl CommandRunner for StubCurlRunner {
        fn run(
            &self,
            program: &str,
            _args: &[&str],
            _timeout_ms: u64,
        ) -> Result<CommandOutput, CommandError> {
            Err(CommandError::NotFound(program.to_owned()))
        }

        fn run_with_stdin(
            &self,
            program: &str,
            args: &[&str],
            stdin_payload: &str,
            _timeout_ms: u64,
        ) -> Result<CommandOutput, CommandError> {
            if let Ok(mut calls) = self.calls.lock() {
                calls.push((
                    program.to_owned(),
                    args.iter().map(|s| (*s).to_owned()).collect(),
                    stdin_payload.to_owned(),
                ));
            }
            let url = stdin_payload
                .lines()
                .find_map(|l| l.strip_prefix("url = \"").and_then(|r| r.strip_suffix('"')))
                .unwrap_or("");
            let resp = self
                .responses
                .lock()
                .ok()
                .and_then(|map| map.get(url).cloned())
                .unwrap_or_else(|| Err(CommandError::NotFound("unconfigured url".to_owned())));
            let (status, body) = resp?;
            Ok(CommandOutput {
                exit_code: 0,
                stdout: format!(
                    "{body}\n{}{status}\n",
                    crate::http_curl::CURL_HTTP_STATUS_MARKER
                ),
                stderr: String::new(),
            })
        }
    }
}
