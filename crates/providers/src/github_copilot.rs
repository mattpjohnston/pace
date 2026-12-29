use crate::cache::{
    CacheLoad, classify_cli_exit_failure, elapsed_from_reset, is_auth_failure_text,
    is_rate_limit_failure_text, join_path, make_degraded, make_stale_attempt, make_unconfigured,
    push_unique_path, resolve_cache_fallback, sanitize_cli_diagnostic, static_label,
};
use crate::fs_adapter::{open_lock_file_nofollow, open_regular_file_nofollow};
use jiff::{Timestamp, civil::Date, tz::TimeZone};
use pace_core::{
    Clock, CommandError, CommandRunner, FileSystem, NonEmptyLabel, ProviderId, ProviderSnapshot,
    ProviderState, Ratio, RefreshAttempt, RefreshAttemptKind, SourceHealth, WindowDuration,
    WindowKind, pacing::make_quota_window,
};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use tempfile::NamedTempFile;

const COPILOT_API_TIMEOUT_MS: u64 = 8_000;
const COPILOT_FRESH_TTL_SECS: u64 = 300;
const COPILOT_GRACE_TTL_SECS: u64 = 1_800;
const COPILOT_RATE_LIMIT_BACKOFF_SECS: u64 = 600;
const COPILOT_TRANSIENT_BACKOFF_SECS: u64 = 120;
const COPILOT_AUTH_BACKOFF_SECS: u64 = 300;
const COPILOT_NOT_FOUND_BACKOFF_SECS: u64 = 300;
const MAX_COPILOT_CACHE_BYTES: usize = 64 * 1024;
const COPILOT_CACHE_FILE: &str = "github-copilot-usage.json";
const COPILOT_BACKOFF_FILE: &str = "github-copilot-backoff.json";
const COPILOT_LOCK_FILE: &str = "github-copilot.lock";
#[cfg(not(test))]
const COPILOT_LOCK_WAIT_MS: u64 = COPILOT_API_TIMEOUT_MS + 500;
#[cfg(test)]
const COPILOT_LOCK_WAIT_MS: u64 = 1_000;
#[cfg(not(test))]
const COPILOT_LOCK_POLL_MS: u64 = 25;
#[cfg(test)]
const COPILOT_LOCK_POLL_MS: u64 = 5;

/// Deliberately omits `login`, `organization_login_list`, `organization_id_list`, and
/// `analytics_tracking_id` so account identifiers never enter snapshots or caches.
#[derive(Debug, Deserialize)]
struct CopilotUserResponse {
    #[serde(default)]
    copilot_plan: Option<String>,
    #[serde(default)]
    access_type_sku: Option<String>,
    #[serde(default)]
    quota_reset_date_utc: Option<String>,
    #[serde(default)]
    quota_reset_date: Option<String>,
    #[serde(default)]
    quota_snapshots: Option<CopilotQuotaSnapshots>,
}

#[derive(Debug, Default, Deserialize)]
struct CopilotQuotaSnapshots {
    #[serde(default)]
    premium_interactions: Option<CopilotQuotaBucket>,
    #[serde(default)]
    chat: Option<CopilotQuotaBucket>,
    #[serde(default)]
    completions: Option<CopilotQuotaBucket>,
}

#[derive(Debug, Default, Deserialize)]
struct CopilotOverageFields {
    #[serde(default)]
    overage_count: f64,
    #[serde(default)]
    overage_permitted: bool,
    #[serde(default)]
    overage_entitlement: f64,
    #[serde(default)]
    credits_used: f64,
    #[serde(default)]
    token_based_billing: bool,
}

#[derive(Debug, Default, Deserialize)]
struct CopilotQuotaBucket {
    #[serde(default)]
    unlimited: bool,
    #[serde(default)]
    has_quota: bool,
    #[serde(default)]
    percent_remaining: Option<f64>,
    #[serde(default)]
    entitlement: f64,
    #[serde(default)]
    remaining: Option<f64>,
    #[serde(default)]
    quota_remaining: Option<f64>,
    #[serde(flatten)]
    overage: CopilotOverageFields,
    #[serde(default)]
    quota_reset_at: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CopilotUsageCache {
    observed_at: u64,
    plan_label: String,
    windows: Vec<CopilotCachedWindow>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CopilotCachedWindow {
    pool_label: String,
    used_ratio: f64,
    #[serde(default)]
    resets_at: Option<u64>,
    window_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CopilotBackoff {
    retry_after_unix: u64,
    #[serde(default)]
    written_at_unix: u64,
    #[serde(default)]
    kind: Option<RefreshAttemptKind>,
    #[serde(default)]
    detail: String,
    #[serde(default)]
    no_subscription: bool,
}

enum FetchOutcome {
    Success(CopilotUsageCache),
    NotFoundBinary,
    NoSubscription,
    Failure {
        kind: RefreshAttemptKind,
        detail: String,
        backoff_secs: u64,
    },
}

struct ResolveOutcome {
    entry: Option<(CopilotUsageCache, SourceHealth)>,
    attempt_failure: Option<RefreshAttempt>,
    no_subscription: bool,
    gh_missing: bool,
}

/// Detects local GitHub Copilot CLI or app configuration directories without reading secrets.
#[must_use]
pub(crate) fn detect_local_copilot_path(fs: &dyn FileSystem) -> Option<String> {
    let home = fs.home_dir()?;
    let mut candidates = Vec::new();
    push_unique_path(&mut candidates, join_path(home, &[".copilot"]));
    push_unique_path(
        &mut candidates,
        join_path(home, &[".config", "github-copilot"]),
    );
    if let Some(cfg) = fs.config_dir() {
        push_unique_path(&mut candidates, join_path(&cfg, &["github-copilot"]));
    }
    for path in candidates {
        if fs.is_dir(&path) {
            return Some(path);
        }
    }

    let app_support = join_path(home, &["Library", "Application Support"]);
    let exact_macos = join_path(&app_support, &["GitHub Copilot"]);
    if fs.is_dir(&exact_macos) {
        return Some(exact_macos);
    }
    if let Ok(mut entries) = fs.list_dir(&app_support) {
        entries.sort();
        for entry in entries {
            if entry.starts_with("GitHub Copilot") {
                let candidate = join_path(&app_support, &[&entry]);
                if fs.is_dir(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

fn map_copilot_plan_label(access_type_sku: Option<&str>, copilot_plan: Option<&str>) -> String {
    let sku = access_type_sku
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let plan = copilot_plan
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);

    for raw in [sku.as_deref(), plan.as_deref()].into_iter().flatten() {
        let tokens: Vec<&str> = raw
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '+')
            .filter(|t| !t.is_empty())
            .collect();
        if matches!(
            raw,
            "individual_pro_plus" | "pro_plus" | "pro-plus" | "pro+"
        ) || tokens.contains(&"pro+")
            || tokens.windows(2).any(|w| w[0] == "pro" && w[1] == "plus")
        {
            return "Copilot Pro+".to_owned();
        }
        if raw == "free_educational_quota"
            || tokens
                .iter()
                .any(|t| matches!(*t, "educational" | "student"))
        {
            return "Copilot Student".to_owned();
        }
        if raw == "enterprise" || tokens.contains(&"enterprise") {
            return "Copilot Enterprise".to_owned();
        }
        if raw == "business" || tokens.contains(&"business") {
            return "Copilot Business".to_owned();
        }
        if raw == "free_limited_copilot" || tokens.contains(&"free") {
            return "Copilot Free".to_owned();
        }
    }

    for raw in [sku.as_deref(), plan.as_deref()].into_iter().flatten() {
        if matches!(raw, "individual" | "individual_pro" | "pro")
            || raw
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '+')
                .any(|t| matches!(t, "individual" | "pro"))
        {
            return "Copilot Pro".to_owned();
        }
    }

    ProviderId::GitHubCopilot.display_name().to_owned()
}

fn parse_ymd_utc_midnight(ymd: &str) -> Option<Timestamp> {
    let date = Date::from_str(ymd.trim()).ok()?;
    TimeZone::UTC.to_timestamp(date.at(0, 0, 0, 0)).ok()
}

fn previous_month_timestamp(reset_ts: Timestamp) -> Option<Timestamp> {
    let dt = TimeZone::UTC.to_datetime(reset_ts);
    let (prev_year, prev_month) = if dt.month() == 1 {
        (dt.year().checked_sub(1)?, 12_i8)
    } else {
        (dt.year(), dt.month() - 1)
    };
    let first_of_prev = Date::new(prev_year, prev_month, 1).ok()?;
    let prev_day = dt.day().min(first_of_prev.days_in_month());
    let prev_date = Date::new(prev_year, prev_month, prev_day).ok()?;
    TimeZone::UTC
        .to_timestamp(prev_date.to_datetime(dt.time()))
        .ok()
}

fn resolve_monthly_reset(
    reset_date_utc: Option<&str>,
    reset_date: Option<&str>,
    fallback_reset_at: Option<u64>,
) -> (Option<u64>, WindowDuration) {
    let parsed_ts = reset_date_utc
        .and_then(|s| Timestamp::from_str(s.trim()).ok())
        .or_else(|| reset_date.and_then(parse_ymd_utc_midnight))
        .or_else(|| {
            fallback_reset_at
                .filter(|&ts| ts > 0)
                .and_then(|ts| i64::try_from(ts).ok())
                .and_then(|s| Timestamp::from_second(s).ok())
        });

    let Some(reset_ts) = parsed_ts else {
        return (None, WindowDuration::MONTHLY_30D);
    };
    let Ok(reset_unix) = u64::try_from(reset_ts.as_second()) else {
        return (None, WindowDuration::MONTHLY_30D);
    };
    let duration = previous_month_timestamp(reset_ts)
        .and_then(|prev| reset_ts.as_second().checked_sub(prev.as_second()))
        .and_then(|secs| u64::try_from(secs).ok())
        .and_then(|secs| WindowDuration::new(secs).ok())
        .unwrap_or(WindowDuration::MONTHLY_30D);
    (Some(reset_unix), duration)
}

fn bucket_used_ratio(bucket: &CopilotQuotaBucket) -> Option<f64> {
    if let Some(pct_rem) = bucket.percent_remaining
        && pct_rem.is_finite()
    {
        return Some(((100.0 - pct_rem) / 100.0).clamp(0.0, 1.0));
    }
    if bucket.entitlement.is_finite() && bucket.entitlement > 0.0 {
        let rem = bucket
            .quota_remaining
            .or(bucket.remaining)
            .filter(|v| v.is_finite())?;
        return Some(((bucket.entitlement - rem) / bucket.entitlement).clamp(0.0, 1.0));
    }
    None
}

fn overage_pool_window(
    bucket: &CopilotQuotaBucket,
    resets_at: Option<u64>,
    window_secs: u64,
) -> Option<CopilotCachedWindow> {
    let ov = &bucket.overage;
    if !ov.overage_permitted || !ov.overage_entitlement.is_finite() || ov.overage_entitlement <= 0.0
    {
        return None;
    }
    let has_credits = ov.credits_used.is_finite() && ov.credits_used > 0.0;
    let has_overage = ov.overage_count.is_finite() && ov.overage_count > 0.0;
    if !has_credits && !has_overage {
        return None;
    }
    let (pool_label, consumed) = if (ov.token_based_billing && has_credits) || !has_overage {
        ("AI Credits", ov.credits_used)
    } else {
        ("Overage", ov.overage_count)
    };
    Some(CopilotCachedWindow {
        pool_label: pool_label.to_owned(),
        used_ratio: (consumed / ov.overage_entitlement).clamp(0.0, 1.0),
        resets_at,
        window_secs,
    })
}

fn parse_copilot_user_response(raw: &str, now_secs: u64) -> Result<CopilotUsageCache, String> {
    let parsed: CopilotUserResponse = serde_json::from_str(raw)
        .map_err(|err| format!("Invalid `gh api copilot_internal/user` output: {err}"))?;
    let Some(snaps) = parsed.quota_snapshots else {
        return Err("`gh api copilot_internal/user` missing `quota_snapshots`".to_owned());
    };

    let fallback_reset_at = snaps
        .premium_interactions
        .as_ref()
        .and_then(|b| b.quota_reset_at)
        .filter(|&ts| ts > 0)
        .or_else(|| {
            snaps
                .chat
                .as_ref()
                .and_then(|b| b.quota_reset_at)
                .filter(|&ts| ts > 0)
        })
        .or_else(|| {
            snaps
                .completions
                .as_ref()
                .and_then(|b| b.quota_reset_at)
                .filter(|&ts| ts > 0)
        });
    let (resets_at, duration) = resolve_monthly_reset(
        parsed.quota_reset_date_utc.as_deref(),
        parsed.quota_reset_date.as_deref(),
        fallback_reset_at,
    );
    let window_secs = duration.as_secs();

    let mut windows = Vec::new();
    if let Some(premium) = snaps.premium_interactions.as_ref()
        && !premium.unlimited
        && let Some(used_ratio) = bucket_used_ratio(premium)
    {
        windows.push(CopilotCachedWindow {
            pool_label: "Premium".to_owned(),
            used_ratio,
            resets_at,
            window_secs,
        });
    }

    for (label, bucket_opt) in [
        ("Chat", snaps.chat.as_ref()),
        ("Completions", snaps.completions.as_ref()),
    ] {
        if let Some(bucket) = bucket_opt
            && !bucket.unlimited
            && bucket.has_quota
            && bucket.entitlement.is_finite()
            && bucket.entitlement > 0.0
            && let Some(used_ratio) = bucket_used_ratio(bucket)
        {
            windows.push(CopilotCachedWindow {
                pool_label: label.to_owned(),
                used_ratio,
                resets_at,
                window_secs,
            });
        }
    }

    for bucket in [
        snaps.premium_interactions.as_ref(),
        snaps.chat.as_ref(),
        snaps.completions.as_ref(),
    ]
    .into_iter()
    .flatten()
    {
        if let Some(overage_win) = overage_pool_window(bucket, resets_at, window_secs) {
            windows.push(overage_win);
            break;
        }
    }

    if windows.is_empty() {
        return Err("`gh api copilot_internal/user` returned no metered quota pools".to_owned());
    }

    Ok(CopilotUsageCache {
        observed_at: now_secs,
        plan_label: map_copilot_plan_label(
            parsed.access_type_sku.as_deref(),
            parsed.copilot_plan.as_deref(),
        ),
        windows,
    })
}

fn build_copilot_snapshot(
    cached: &CopilotUsageCache,
    source_health: SourceHealth,
    detected_path: Option<String>,
    now_secs: u64,
    is_live_response: bool,
) -> Option<ProviderSnapshot> {
    let mut windows = Vec::with_capacity(cached.windows.len());
    let mut dropped_expired = 0_usize;

    for w in &cached.windows {
        let duration = WindowDuration::new(w.window_secs).unwrap_or(WindowDuration::MONTHLY_30D);
        let pool_label = NonEmptyLabel::new(&w.pool_label).ok();
        let effective_reset = if let Some(ts) = w.resets_at
            && ts <= now_secs
        {
            if !is_live_response && cached.observed_at < ts {
                dropped_expired += 1;
                continue;
            }
            None
        } else {
            w.resets_at
        };
        let used = Ratio::clamped(w.used_ratio).unwrap_or(Ratio::ZERO);
        let elapsed = effective_reset.and_then(|ts| elapsed_from_reset(ts, duration, now_secs));
        windows.push(
            make_quota_window(
                WindowKind::Monthly,
                pool_label,
                used,
                elapsed,
                duration,
                Some(cached.observed_at),
                None,
                None,
            )
            .with_resets_at(effective_reset.filter(|&ts| elapsed.is_some() && ts > now_secs)),
        );
    }

    if windows.is_empty() {
        return None;
    }

    let plan_label = NonEmptyLabel::new(&cached.plan_label)
        .unwrap_or_else(|_| static_label(ProviderId::GitHubCopilot.display_name()));
    let last_attempt = (dropped_expired > 0).then(|| {
        make_stale_attempt(
            now_secs,
            "Quota window reset since last GitHub Copilot refresh",
        )
    });

    Some(ProviderSnapshot {
        id: ProviderId::GitHubCopilot,
        display_name: static_label(ProviderId::GitHubCopilot.display_name()),
        short_code: static_label(ProviderId::GitHubCopilot.short_code()),
        account_label: None,
        account_active: None,
        source_health,
        detected_path,
        state: ProviderState::Active {
            plan_label,
            windows,
            sparkline: Vec::new(),
            allowance_history: Vec::new(),
            top_attribution: None,
        },
        last_attempt,
        reset_tokens: None,
        quota_model: None,
        credit_balances: Vec::new(),
    })
}

fn normalize_no_trailing_sep(path: &Path) -> PathBuf {
    let norm: PathBuf = path.components().collect();
    if norm.as_os_str().is_empty() {
        path.to_path_buf()
    } else {
        norm
    }
}

#[cfg(target_os = "macos")]
fn is_macos_system_root_symlink(prefix: &Path) -> bool {
    matches!(prefix.to_str(), Some("/tmp" | "/var" | "/etc"))
}

#[cfg(not(target_os = "macos"))]
const fn is_macos_system_root_symlink(_prefix: &Path) -> bool {
    false
}

fn path_has_symlink_component(path: &Path) -> bool {
    let norm = normalize_no_trailing_sep(path);
    let mut cur = PathBuf::new();
    for comp in norm.components() {
        match comp {
            std::path::Component::RootDir
            | std::path::Component::Prefix(_)
            | std::path::Component::CurDir => {
                cur.push(comp);
            }
            _ => {
                cur.push(comp);
                match fs::symlink_metadata(&cur) {
                    Ok(meta) if meta.file_type().is_dir() => {}
                    Ok(meta)
                        if meta.file_type().is_symlink() && is_macos_system_root_symlink(&cur) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
                    Ok(_) | Err(_) => return true,
                }
            }
        }
    }
    false
}

fn is_real_dir_path(path: &Path) -> bool {
    let target = normalize_no_trailing_sep(path);
    fs::symlink_metadata(&target).is_ok_and(|m| m.file_type().is_dir())
}

fn ensure_real_dir(path: &Path, create_parents: bool) -> bool {
    let target = normalize_no_trailing_sep(path);
    match fs::symlink_metadata(&target) {
        Ok(meta) => meta.file_type().is_dir(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let res = if create_parents {
                fs::create_dir_all(&target)
            } else {
                fs::create_dir(&target)
            };
            res.is_ok() && is_real_dir_path(&target)
        }
        Err(_) => false,
    }
}

fn resolve_real_cache_dir(cache_root: &Path, create: bool) -> Option<PathBuf> {
    let norm_root = normalize_no_trailing_sep(cache_root);
    if path_has_symlink_component(&norm_root) {
        return None;
    }
    if create {
        if !ensure_real_dir(&norm_root, true) {
            return None;
        }
    } else if !is_real_dir_path(&norm_root) {
        return None;
    }
    let dir = norm_root.join("pace");
    if create {
        if !ensure_real_dir(&dir, false) || path_has_symlink_component(&dir) {
            return None;
        }
    } else if !is_real_dir_path(&dir) || path_has_symlink_component(&dir) {
        return None;
    }
    Some(dir)
}

fn read_regular_cache_json_path<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    let parent = path.parent()?;
    if path_has_symlink_component(parent) || !is_real_dir_path(parent) {
        return None;
    }
    let file = open_regular_file_nofollow(path).ok()?;
    let limit = u64::try_from(MAX_COPILOT_CACHE_BYTES.saturating_add(1)).unwrap_or(u64::MAX);
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes).ok()?;
    if bytes.len() > MAX_COPILOT_CACHE_BYTES {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

fn cache_candidates(
    fs: &dyn FileSystem,
    home: &str,
    filename: &str,
) -> Vec<(String, String, String)> {
    let mut seen = Vec::new();
    let mut out = Vec::new();
    let mut push_root = |root: String| {
        let pace_dir = join_path(&root, &["pace"]);
        let file_path = join_path(&pace_dir, &[filename]);
        if !seen.contains(&file_path) {
            push_unique_path(&mut seen, file_path.clone());
            out.push((root, pace_dir, file_path));
        }
    };
    if let Some(cache) = fs.cache_dir() {
        push_root(cache);
    }
    push_root(join_path(home, &[".cache"]));
    out
}

fn read_copilot_cache_json<T: serde::de::DeserializeOwned>(
    fs: &dyn FileSystem,
    root: &str,
    pace_dir: &str,
    path: &str,
) -> Option<T> {
    if !fs.is_real_dir(root) || !fs.is_real_dir(pace_dir) {
        return None;
    }
    let (bytes, truncated) = fs
        .read_regular_bytes_bounded(path, MAX_COPILOT_CACHE_BYTES)
        .ok()?;
    if truncated {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

fn cache_window_is_live(w: &CopilotCachedWindow, now_secs: u64) -> bool {
    w.resets_at.is_none_or(|ts| ts > now_secs)
}

fn candidate_persist_roots(
    fs: &dyn FileSystem,
    home: &str,
    persist_cache_root: Option<&Path>,
) -> Vec<PathBuf> {
    let Some(primary) = persist_cache_root else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut push_root = |root: PathBuf| {
        let norm = normalize_no_trailing_sep(&root);
        if !out.contains(&norm) {
            out.push(norm);
        }
    };
    push_root(primary.to_path_buf());
    if let Some(cache) = fs.cache_dir() {
        push_root(PathBuf::from(cache));
    }
    push_root(PathBuf::from(join_path(home, &[".cache"])));
    out
}

fn is_invalidation_backoff(backoff: &CopilotBackoff) -> bool {
    backoff.no_subscription || backoff.kind == Some(RefreshAttemptKind::AuthExpired)
}

fn invalidation_supersedes_cache(backoff: &CopilotBackoff, cache: &CopilotUsageCache) -> bool {
    is_invalidation_backoff(backoff)
        && (backoff.written_at_unix == 0 || backoff.written_at_unix >= cache.observed_at)
}

fn load_copilot_usage_cache(
    fs: &dyn FileSystem,
    home: &str,
    now_secs: u64,
    max_age_secs: u64,
    require_all_windows_live: bool,
) -> Option<CopilotUsageCache> {
    let mut best: Option<CopilotUsageCache> = None;
    for (root, pace_dir, path) in cache_candidates(fs, home, COPILOT_CACHE_FILE) {
        let Some(parsed) =
            read_copilot_cache_json::<CopilotUsageCache>(fs, &root, &pace_dir, &path)
        else {
            continue;
        };
        let windows_eligible = if require_all_windows_live {
            parsed
                .windows
                .iter()
                .all(|w| cache_window_is_live(w, now_secs))
        } else {
            parsed
                .windows
                .iter()
                .any(|w| cache_window_is_live(w, now_secs))
        };
        if parsed.observed_at > 0
            && parsed.observed_at <= now_secs.saturating_add(300)
            && now_secs.saturating_sub(parsed.observed_at) <= max_age_secs
            && !parsed.windows.is_empty()
            && windows_eligible
            && best
                .as_ref()
                .is_none_or(|prev| parsed.observed_at > prev.observed_at)
        {
            best = Some(parsed);
        }
    }
    best
}

fn load_active_backoff(fs: &dyn FileSystem, home: &str, now_secs: u64) -> Option<CopilotBackoff> {
    let mut best: Option<CopilotBackoff> = None;
    for (root, pace_dir, path) in cache_candidates(fs, home, COPILOT_BACKOFF_FILE) {
        let Some(parsed) = read_copilot_cache_json::<CopilotBackoff>(fs, &root, &pace_dir, &path)
        else {
            continue;
        };
        if parsed.retry_after_unix <= now_secs {
            continue;
        }
        let rank = (
            parsed.written_at_unix,
            is_invalidation_backoff(&parsed),
            parsed.retry_after_unix,
        );
        let replace = best.as_ref().is_none_or(|prev| {
            let prev_rank = (
                prev.written_at_unix,
                is_invalidation_backoff(prev),
                prev.retry_after_unix,
            );
            rank > prev_rank
        });
        if replace {
            best = Some(parsed);
        }
    }
    best
}

fn persist_cache_json<T: Serialize>(cache_root: &Path, filename: &str, value: &T) {
    let Some(dir) = resolve_real_cache_dir(cache_root, true) else {
        return;
    };
    let target = dir.join(filename);
    if fs::symlink_metadata(&target).is_ok_and(|m| !m.file_type().is_file()) {
        return;
    }
    let Ok(encoded) = serde_json::to_string(value) else {
        return;
    };
    let Ok(mut tmp) = NamedTempFile::new_in(&dir) else {
        return;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = tmp
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600));
    }
    if tmp.write_all(encoded.as_bytes()).is_ok()
        && tmp.flush().is_ok()
        && !path_has_symlink_component(&dir)
        && is_real_dir_path(&dir)
        && !fs::symlink_metadata(&target).is_ok_and(|m| !m.file_type().is_file())
    {
        let _ = tmp.persist(&target);
    }
}

fn remove_regular_cache_file(cache_root: &Path, filename: &str) {
    let Some(dir) = resolve_real_cache_dir(cache_root, false) else {
        return;
    };
    let target = dir.join(filename);
    if fs::symlink_metadata(&target).is_ok_and(|m| m.file_type().is_file()) {
        let _ = fs::remove_file(target);
    }
}

enum RefreshLock {
    Acquired { file: fs::File, waited: bool },
    TimedOut,
    Unavailable,
}

fn acquire_refresh_lock(cache_root: &Path, wait_ms: u64) -> RefreshLock {
    let Some(dir) = resolve_real_cache_dir(cache_root, true) else {
        return RefreshLock::Unavailable;
    };
    let lock_path = dir.join(COPILOT_LOCK_FILE);
    let Ok(file) = open_lock_file_nofollow(&lock_path) else {
        return RefreshLock::Unavailable;
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(wait_ms);
    let mut waited = false;
    loop {
        match file.try_lock() {
            Ok(()) => {
                return RefreshLock::Acquired { file, waited };
            }
            Err(fs::TryLockError::WouldBlock) => {
                waited = true;
                if std::time::Instant::now() >= deadline {
                    return RefreshLock::TimedOut;
                }
                std::thread::sleep(std::time::Duration::from_millis(COPILOT_LOCK_POLL_MS));
            }
            Err(fs::TryLockError::Error(_)) => return RefreshLock::Unavailable,
        }
    }
}

fn clear_backoff_if_older(cache_root: &Path, fetch_started_at: u64, now_secs: u64) {
    let Some(dir) = resolve_real_cache_dir(cache_root, false) else {
        return;
    };
    let path = dir.join(COPILOT_BACKOFF_FILE);
    if let Some(existing) = read_regular_cache_json_path::<CopilotBackoff>(&path)
        && existing.retry_after_unix > now_secs
        && existing.written_at_unix > fetch_started_at
    {
        return;
    }
    if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_file()) {
        let _ = fs::remove_file(path);
    }
}

fn is_copilot_not_found(lower: &str) -> bool {
    lower.contains("http 404") || lower.contains("404 not found") || lower.contains("status 404")
}

fn is_copilot_auth_failure(lower: &str) -> bool {
    is_auth_failure_text(lower)
        || lower.contains("gh auth login")
        || lower.contains("not logged into any github hosts")
        || lower.contains("to get started with github cli")
        || lower.contains("bad credentials")
}

fn fetch_copilot_quota(cmd: &dyn CommandRunner, clock: &dyn Clock) -> FetchOutcome {
    match cmd.run(
        "gh",
        &["api", "copilot_internal/user"],
        COPILOT_API_TIMEOUT_MS,
    ) {
        Ok(out) if out.exit_code == 0 => {
            let completed_at = clock.now_unix_secs();
            match parse_copilot_user_response(&out.stdout, completed_at) {
                Ok(parsed) => FetchOutcome::Success(parsed),
                Err(reason) => {
                    let safe = sanitize_cli_diagnostic(&reason);
                    tracing::warn!(provider = "github-copilot", reason = %safe, "live Copilot usage parse failed");
                    FetchOutcome::Failure {
                        kind: RefreshAttemptKind::TransientError,
                        detail: safe,
                        backoff_secs: COPILOT_TRANSIENT_BACKOFF_SECS,
                    }
                }
            }
        }
        Ok(out) => {
            let combined_lower = format!("{}\n{}", out.stdout, out.stderr).to_ascii_lowercase();
            if is_copilot_not_found(&combined_lower) {
                return FetchOutcome::NoSubscription;
            }
            // Check explicit throttling phrases before auth phrases because GitHub returns HTTP 403
            // for both primary and secondary rate limits.
            if is_rate_limit_failure_text(&combined_lower) {
                return FetchOutcome::Failure {
                    kind: RefreshAttemptKind::RateLimited,
                    detail: "GitHub Copilot API rate-limited — waiting for backoff".to_owned(),
                    backoff_secs: COPILOT_RATE_LIMIT_BACKOFF_SECS,
                };
            }
            if is_copilot_auth_failure(&combined_lower) {
                return FetchOutcome::Failure {
                    kind: RefreshAttemptKind::AuthExpired,
                    detail: "GitHub CLI requires sign-in — run `gh auth login`".to_owned(),
                    backoff_secs: COPILOT_AUTH_BACKOFF_SECS,
                };
            }
            let (kind, reason) = classify_cli_exit_failure(
                "gh api copilot_internal/user",
                out.exit_code,
                &out.stdout,
                &out.stderr,
            );
            let backoff_secs = match kind {
                RefreshAttemptKind::AuthExpired => COPILOT_AUTH_BACKOFF_SECS,
                RefreshAttemptKind::RateLimited => COPILOT_RATE_LIMIT_BACKOFF_SECS,
                _ => COPILOT_TRANSIENT_BACKOFF_SECS,
            };
            tracing::warn!(provider = "github-copilot", %reason, "gh api copilot_internal/user exited non-zero");
            FetchOutcome::Failure {
                kind,
                detail: reason,
                backoff_secs,
            }
        }
        Err(CommandError::NotFound(_)) => FetchOutcome::NotFoundBinary,
        Err(err) => {
            let safe = sanitize_cli_diagnostic(&err.to_string());
            tracing::warn!(provider = "github-copilot", error = %safe, "gh api copilot_internal/user failed");
            FetchOutcome::Failure {
                kind: RefreshAttemptKind::TransientError,
                detail: safe,
                backoff_secs: COPILOT_TRANSIENT_BACKOFF_SECS,
            }
        }
    }
}

fn backoff_to_attempt(backoff: &CopilotBackoff) -> Option<RefreshAttempt> {
    if backoff.no_subscription {
        return None;
    }
    let kind = backoff.kind.unwrap_or(RefreshAttemptKind::TransientError);
    let sanitized = sanitize_cli_diagnostic(&backoff.detail);
    Some(RefreshAttempt {
        kind,
        attempted_at_unix_secs: backoff.written_at_unix,
        detail: NonEmptyLabel::new(&sanitized).ok(),
        retry_after_unix_secs: Some(backoff.retry_after_unix),
    })
}

fn backoff_resolve_outcome(
    fs: &dyn FileSystem,
    home: &str,
    now_secs: u64,
    backoff: &CopilotBackoff,
) -> ResolveOutcome {
    let grace = if is_invalidation_backoff(backoff) {
        None
    } else {
        load_copilot_usage_cache(fs, home, now_secs, COPILOT_GRACE_TTL_SECS, false)
            .map(|c| (c, SourceHealth::SnapshotCache))
    };
    ResolveOutcome {
        entry: grace,
        attempt_failure: backoff_to_attempt(backoff),
        no_subscription: backoff.no_subscription,
        gh_missing: false,
    }
}

fn commit_copilot_fetch_outcome(
    fs: &dyn FileSystem,
    home: &str,
    persist_cache_root: Option<&Path>,
    fetch_started_at: u64,
    commit_now: u64,
    outcome: FetchOutcome,
) -> ResolveOutcome {
    let all_roots = candidate_persist_roots(fs, home, persist_cache_root);
    match outcome {
        FetchOutcome::Success(parsed) => {
            if let Some(root) = persist_cache_root {
                persist_cache_json(root, COPILOT_CACHE_FILE, &parsed);
                for candidate in &all_roots {
                    clear_backoff_if_older(candidate, fetch_started_at, commit_now);
                }
            }
            ResolveOutcome {
                entry: Some((parsed, SourceHealth::LiveLocal)),
                attempt_failure: None,
                no_subscription: false,
                gh_missing: false,
            }
        }
        FetchOutcome::NotFoundBinary => {
            let active_backoff = load_active_backoff(fs, home, commit_now);
            let grace =
                load_copilot_usage_cache(fs, home, commit_now, COPILOT_GRACE_TTL_SECS, false)
                    .filter(|c| {
                        !active_backoff
                            .as_ref()
                            .is_some_and(|b| invalidation_supersedes_cache(b, c))
                    })
                    .map(|c| (c, SourceHealth::SnapshotCache));
            ResolveOutcome {
                entry: grace,
                attempt_failure: None,
                no_subscription: false,
                gh_missing: true,
            }
        }
        FetchOutcome::NoSubscription => {
            if let Some(root) = persist_cache_root {
                for candidate in &all_roots {
                    remove_regular_cache_file(candidate, COPILOT_CACHE_FILE);
                }
                let backoff = CopilotBackoff {
                    retry_after_unix: commit_now.saturating_add(COPILOT_NOT_FOUND_BACKOFF_SECS),
                    written_at_unix: commit_now,
                    kind: None,
                    detail: String::new(),
                    no_subscription: true,
                };
                persist_cache_json(root, COPILOT_BACKOFF_FILE, &backoff);
            }
            ResolveOutcome {
                entry: None,
                attempt_failure: None,
                no_subscription: true,
                gh_missing: false,
            }
        }
        FetchOutcome::Failure {
            kind,
            detail,
            backoff_secs,
        } => {
            let retry_after = commit_now.saturating_add(backoff_secs);
            let is_auth_failure = kind == RefreshAttemptKind::AuthExpired;
            if let Some(root) = persist_cache_root {
                if is_auth_failure {
                    // Purge cached quota across all candidate roots immediately on sign-out / auth
                    // failure so fallback roots (`XDG_CACHE_HOME` vs `~/.cache`) never resurrect old quota.
                    for candidate in &all_roots {
                        remove_regular_cache_file(candidate, COPILOT_CACHE_FILE);
                    }
                }
                let backoff = CopilotBackoff {
                    retry_after_unix: retry_after,
                    written_at_unix: commit_now,
                    kind: Some(kind),
                    detail: detail.clone(),
                    no_subscription: false,
                };
                persist_cache_json(root, COPILOT_BACKOFF_FILE, &backoff);
            }
            let grace = if is_auth_failure {
                None
            } else {
                load_copilot_usage_cache(fs, home, commit_now, COPILOT_GRACE_TTL_SECS, false)
                    .map(|c| (c, SourceHealth::SnapshotCache))
            };
            let sanitized = sanitize_cli_diagnostic(&detail);
            ResolveOutcome {
                entry: grace,
                attempt_failure: Some(RefreshAttempt {
                    kind,
                    attempted_at_unix_secs: commit_now,
                    detail: NonEmptyLabel::new(&sanitized).ok(),
                    retry_after_unix_secs: Some(retry_after),
                }),
                no_subscription: false,
                gh_missing: false,
            }
        }
    }
}

fn resolve_lock_timeout_outcome(
    fs: &dyn FileSystem,
    home: &str,
    started_at: u64,
    post_wait_now: u64,
) -> ResolveOutcome {
    let active_backoff = load_active_backoff(fs, home, post_wait_now);
    if let Some(fresh) =
        load_copilot_usage_cache(fs, home, post_wait_now, COPILOT_FRESH_TTL_SECS, true)
        && fresh.observed_at >= started_at
        && !active_backoff
            .as_ref()
            .is_some_and(|b| invalidation_supersedes_cache(b, &fresh))
    {
        return ResolveOutcome {
            entry: Some((fresh, SourceHealth::LiveLocal)),
            attempt_failure: None,
            no_subscription: false,
            gh_missing: false,
        };
    }
    if let Some(backoff) = active_backoff.as_ref()
        && is_invalidation_backoff(backoff)
    {
        return backoff_resolve_outcome(fs, home, post_wait_now, backoff);
    }
    let grace = load_copilot_usage_cache(fs, home, post_wait_now, COPILOT_GRACE_TTL_SECS, false)
        .filter(|c| {
            !active_backoff
                .as_ref()
                .is_some_and(|b| invalidation_supersedes_cache(b, c))
        })
        .map(|c| (c, SourceHealth::SnapshotCache));
    ResolveOutcome {
        entry: grace,
        attempt_failure: Some(RefreshAttempt {
            kind: RefreshAttemptKind::TransientError,
            attempted_at_unix_secs: post_wait_now,
            detail: NonEmptyLabel::new("Another GitHub Copilot refresh is still in progress").ok(),
            retry_after_unix_secs: None,
        }),
        no_subscription: false,
        gh_missing: false,
    }
}

fn resolve_copilot_entry_with_lock_wait(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    home: &str,
    persist_cache_root: Option<&Path>,
    force_live: bool,
    lock_wait_ms: u64,
) -> ResolveOutcome {
    let now_secs = clock.now_unix_secs();
    if !force_live {
        let active_backoff = load_active_backoff(fs, home, now_secs);
        if let Some(fresh) =
            load_copilot_usage_cache(fs, home, now_secs, COPILOT_FRESH_TTL_SECS, true)
        {
            if let Some(backoff) = active_backoff.as_ref()
                && invalidation_supersedes_cache(backoff, &fresh)
            {
                return backoff_resolve_outcome(fs, home, now_secs, backoff);
            }
            return ResolveOutcome {
                entry: Some((fresh, SourceHealth::LiveLocal)),
                attempt_failure: None,
                no_subscription: false,
                gh_missing: false,
            };
        }
    }

    let (_lock, waited_for_lock) = if let Some(root) = persist_cache_root {
        match acquire_refresh_lock(root, lock_wait_ms) {
            RefreshLock::Acquired { file, waited } => (Some(file), waited),
            RefreshLock::Unavailable => (None, false),
            RefreshLock::TimedOut => {
                return resolve_lock_timeout_outcome(fs, home, now_secs, clock.now_unix_secs());
            }
        }
    } else {
        (None, false)
    };

    let locked_now = clock.now_unix_secs();
    let active_backoff = load_active_backoff(fs, home, locked_now);
    if (!force_live || waited_for_lock)
        && let Some(fresh) =
            load_copilot_usage_cache(fs, home, locked_now, COPILOT_FRESH_TTL_SECS, true)
        && (!force_live || fresh.observed_at >= now_secs)
        && !active_backoff
            .as_ref()
            .is_some_and(|b| invalidation_supersedes_cache(b, &fresh))
    {
        return ResolveOutcome {
            entry: Some((fresh, SourceHealth::LiveLocal)),
            attempt_failure: None,
            no_subscription: false,
            gh_missing: false,
        };
    }

    if let Some(backoff) = active_backoff
        && (!force_live
            || backoff.kind == Some(RefreshAttemptKind::RateLimited)
            || (waited_for_lock && backoff.written_at_unix >= now_secs))
    {
        return backoff_resolve_outcome(fs, home, locked_now, &backoff);
    }

    let outcome = fetch_copilot_quota(cmd, clock);
    commit_copilot_fetch_outcome(
        fs,
        home,
        persist_cache_root,
        locked_now,
        clock.now_unix_secs(),
        outcome,
    )
}

/// Probes GitHub Copilot via read-only `gh api copilot_internal/user` with non-secret local caching
/// and `usage.json` fallback.
#[must_use]
pub fn probe_with_cache(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    cache: &CacheLoad,
) -> ProviderSnapshot {
    probe_with_cache_and_options(fs, cmd, clock, cache, None, false)
}

/// Probes GitHub Copilot with optional real-disk cache/backoff persistence and forced live bypass.
#[must_use]
pub(crate) fn probe_with_cache_and_options(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    cache: &CacheLoad,
    persist_cache_root: Option<&Path>,
    force_live: bool,
) -> ProviderSnapshot {
    probe_with_cache_and_lock_wait(
        fs,
        cmd,
        clock,
        cache,
        persist_cache_root,
        force_live,
        COPILOT_LOCK_WAIT_MS,
    )
}

fn probe_with_cache_and_lock_wait(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    cache: &CacheLoad,
    persist_cache_root: Option<&Path>,
    force_live: bool,
    lock_wait_ms: u64,
) -> ProviderSnapshot {
    let Some(home) = fs.home_dir() else {
        return make_unconfigured(
            ProviderId::GitHubCopilot,
            SourceHealth::Missing,
            None,
            "No HOME directory available",
        );
    };

    let detected_path = detect_local_copilot_path(fs);
    let resolved = resolve_copilot_entry_with_lock_wait(
        fs,
        cmd,
        clock,
        home,
        persist_cache_root,
        force_live,
        lock_wait_ms,
    );
    let post_now = clock.now_unix_secs();

    if let Some((cached, health)) = resolved.entry
        && let Some(mut snap) = build_copilot_snapshot(
            &cached,
            health,
            detected_path.clone(),
            post_now,
            health == SourceHealth::LiveLocal,
        )
    {
        if snap.source_health == SourceHealth::SnapshotCache && resolved.attempt_failure.is_some() {
            snap.last_attempt = resolved.attempt_failure;
        }
        return snap;
    }

    if let Some(mut fallback) = resolve_cache_fallback(
        ProviderId::GitHubCopilot,
        cache,
        detected_path.as_deref(),
        clock,
    ) {
        if resolved.attempt_failure.is_some() {
            fallback.last_attempt = resolved.attempt_failure;
        }
        return fallback;
    }

    if let Some(att) = resolved.attempt_failure {
        let detail = att
            .detail
            .as_ref()
            .map_or("GitHub Copilot refresh failed", NonEmptyLabel::as_str)
            .to_owned();
        if att.kind == RefreshAttemptKind::AuthExpired {
            let health = if detected_path.is_some() {
                SourceHealth::DetectedNoApi
            } else {
                SourceHealth::Missing
            };
            let hint = if detected_path.is_some() {
                "GitHub Copilot detected; run `gh auth login` or add github_copilot to usage.json"
            } else {
                "Run `gh auth login` or add github_copilot to usage.json"
            };
            return make_unconfigured(ProviderId::GitHubCopilot, health, detected_path, hint)
                .with_last_attempt(Some(att));
        }
        return make_degraded(ProviderId::GitHubCopilot, detected_path, &detail)
            .with_last_attempt(Some(att));
    }

    if detected_path.is_some() {
        let hint = if resolved.no_subscription {
            "GitHub Copilot detected; no Copilot quota on active `gh` account — run `gh auth login` or add github_copilot to usage.json"
        } else if resolved.gh_missing {
            "GitHub Copilot detected; install GitHub CLI (`gh auth login`) or add github_copilot to usage.json"
        } else {
            "GitHub Copilot detected; run `gh auth login` or add github_copilot to usage.json"
        };
        return make_unconfigured(
            ProviderId::GitHubCopilot,
            SourceHealth::DetectedNoApi,
            detected_path,
            hint,
        );
    }

    make_unconfigured(
        ProviderId::GitHubCopilot,
        SourceHealth::Missing,
        None,
        "Install GitHub CLI (`gh auth login`) or add github_copilot to usage.json",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RealFileSystem;
    use crate::cache::UsageCacheFile;
    use pace_core::{CommandOutput, PaceStatus, VirtualClock};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tempfile::TempDir;

    struct StaticGhCmd {
        output: Result<CommandOutput, CommandError>,
        calls: AtomicUsize,
    }

    impl StaticGhCmd {
        fn ok(stdout: &str) -> Self {
            Self {
                output: Ok(CommandOutput {
                    exit_code: 0,
                    stdout: stdout.to_owned(),
                    stderr: String::new(),
                }),
                calls: AtomicUsize::new(0),
            }
        }

        fn exit(code: i32, stderr: &str) -> Self {
            Self {
                output: Ok(CommandOutput {
                    exit_code: code,
                    stdout: String::new(),
                    stderr: stderr.to_owned(),
                }),
                calls: AtomicUsize::new(0),
            }
        }

        fn err(err: CommandError) -> Self {
            Self {
                output: Err(err),
                calls: AtomicUsize::new(0),
            }
        }

        fn call_count(&self) -> usize {
            self.calls.load(Ordering::Acquire)
        }
    }

    impl CommandRunner for StaticGhCmd {
        fn run(
            &self,
            program: &str,
            args: &[&str],
            _timeout_ms: u64,
        ) -> Result<CommandOutput, CommandError> {
            if program == "gh" && args == ["api", "copilot_internal/user"] {
                self.calls.fetch_add(1, Ordering::AcqRel);
                return self.output.clone();
            }
            Err(CommandError::NotFound(program.to_owned()))
        }
    }

    #[test]
    fn parses_live_student_payload_with_exact_december_month_span_and_no_id_leakage()
    -> Result<(), Box<dyn std::error::Error>> {
        let raw = r#"{
          "login": "secret-user-login",
          "analytics_tracking_id": "trk-999999999",
          "organization_id_list": [123456789],
          "organization_login_list": ["private-org"],
          "copilot_plan": "individual",
          "access_type_sku": "free_educational_quota",
          "quota_reset_date_utc": "2027-01-01T00:00:00.000Z",
          "quota_reset_date": "2027-01-01",
          "quota_snapshots": {
            "chat": {"unlimited": true, "has_quota": true, "percent_remaining": 100.0, "entitlement": 0, "remaining": 0, "overage_count": 0, "overage_permitted": false, "overage_entitlement": 0, "credits_used": 0, "token_based_billing": true},
            "completions": {"unlimited": true, "has_quota": true, "percent_remaining": 100.0, "entitlement": 0, "remaining": 0, "overage_count": 0, "overage_permitted": false, "overage_entitlement": 0, "credits_used": 0, "token_based_billing": true},
            "premium_interactions": {"unlimited": false, "has_quota": true, "percent_remaining": 75.0, "entitlement": 200, "remaining": 150, "quota_remaining": 150.0, "overage_count": 0, "overage_permitted": true, "overage_entitlement": 1000, "credits_used": 0, "token_based_billing": true, "timestamp_utc": "2026-12-23T17:56:12.846Z"}
          }
        }"#;
        let tmp = TempDir::new()?;
        fs::create_dir_all(tmp.path().join(".copilot"))?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        // 2026-12-23T12:00:00Z
        let now = 1_798_027_200_u64;
        let cmd = StaticGhCmd::ok(raw);
        let snap = probe_with_cache_and_options(
            &fs_handle,
            &cmd,
            &VirtualClock::new(now),
            &CacheLoad::Missing,
            Some(&tmp.path().join(".cache")),
            false,
        );

        assert_eq!(snap.id, ProviderId::GitHubCopilot);
        assert_eq!(snap.source_health, SourceHealth::LiveLocal);
        assert!(snap.account_label.is_none());
        let ProviderState::Active {
            plan_label,
            windows,
            ..
        } = &snap.state
        else {
            return Err("expected Active state".into());
        };
        assert_eq!(plan_label.as_str(), "Copilot Student");
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].kind, WindowKind::Monthly);
        assert_eq!(
            windows[0].pool_label.as_ref().map(NonEmptyLabel::as_str),
            Some("Premium")
        );
        assert_eq!(windows[0].used.percent_rounded(), 25);
        // December has 31 days (`2_678_400` secs), not a hardcoded 30d window.
        assert_eq!(windows[0].window_secs.as_secs(), 31 * 86_400);
        assert!(matches!(windows[0].pace, PaceStatus::OnPace { .. }));

        let serialized = serde_json::to_string(&snap)?;
        for forbidden in [
            "secret-user-login",
            "trk-999999999",
            "123456789",
            "private-org",
        ] {
            assert!(!serialized.contains(forbidden), "leaked {forbidden}");
        }
        let cache_raw =
            fs::read_to_string(tmp.path().join(".cache/pace/github-copilot-usage.json"))?;
        for forbidden in [
            "secret-user-login",
            "trk-999999999",
            "123456789",
            "private-org",
        ] {
            assert!(!cache_raw.contains(forbidden), "cache leaked {forbidden}");
        }

        // Subsequent poll within 300s hits the local non-secret cache without invoking `gh`.
        let snap2 = probe_with_cache_and_options(
            &fs_handle,
            &cmd,
            &VirtualClock::new(now + 120),
            &CacheLoad::Missing,
            Some(&tmp.path().join(".cache")),
            false,
        );
        assert_eq!(cmd.call_count(), 1);
        assert!(matches!(snap2.state, ProviderState::Active { .. }));
        Ok(())
    }

    #[test]
    fn auth_failure_purges_cached_quota_without_grace_retention()
    -> Result<(), Box<dyn std::error::Error>> {
        let acct_a = r#"{"copilot_plan":"individual","access_type_sku":"free_educational_quota","quota_reset_date_utc":"2027-01-01T00:00:00.000Z","quota_snapshots":{"premium_interactions":{"unlimited":false,"has_quota":true,"percent_remaining":80.0,"entitlement":200,"remaining":160}}}"#;
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let now = 1_798_027_200_u64;

        let cmd_a = StaticGhCmd::ok(acct_a);
        let snap_a = probe_with_cache_and_options(
            &fs_handle,
            &cmd_a,
            &VirtualClock::new(now),
            &CacheLoad::Missing,
            Some(&cache_root),
            false,
        );
        assert!(matches!(snap_a.state, ProviderState::Active { .. }));
        assert!(cache_root.join("pace").join(COPILOT_CACHE_FILE).exists());

        // Sign out -> auth failure must purge cached quota immediately (never retain for 30m).
        let cmd_out =
            StaticGhCmd::exit(1, "gh: not logged into any GitHub hosts; run gh auth login");
        let signed_out = probe_with_cache_and_options(
            &fs_handle,
            &cmd_out,
            &VirtualClock::new(now + 400),
            &CacheLoad::Missing,
            Some(&cache_root),
            false,
        );
        assert!(matches!(
            signed_out.state,
            ProviderState::Unconfigured { .. }
        ));
        assert_eq!(
            signed_out.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::AuthExpired)
        );
        assert!(!cache_root.join("pace").join(COPILOT_CACHE_FILE).exists());

        // Subsequent non-forced poll during AuthExpired backoff must also NOT resurrect stale quota.
        let still_out = probe_with_cache_and_options(
            &fs_handle,
            &cmd_a,
            &VirtualClock::new(now + 430),
            &CacheLoad::Missing,
            Some(&cache_root),
            false,
        );
        assert_eq!(cmd_a.call_count(), 1);
        assert!(matches!(
            still_out.state,
            ProviderState::Unconfigured { .. }
        ));
        assert_eq!(
            still_out.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::AuthExpired)
        );

        // After re-authenticating, forced live refresh bypasses the AuthExpired backoff immediately.
        let cmd_back = StaticGhCmd::ok(acct_a);
        let signed_back = probe_with_cache_and_options(
            &fs_handle,
            &cmd_back,
            &VirtualClock::new(now + 440),
            &CacheLoad::Missing,
            Some(&cache_root),
            true,
        );
        assert_eq!(cmd_back.call_count(), 1);
        assert!(matches!(signed_back.state, ProviderState::Active { .. }));
        assert!(signed_back.last_attempt.is_none());
        Ok(())
    }

    #[test]
    fn force_live_bypasses_fresh_cache_on_account_switch_but_respects_rate_limit()
    -> Result<(), Box<dyn std::error::Error>> {
        let acct_a = r#"{"copilot_plan":"individual","access_type_sku":"free_educational_quota","quota_reset_date_utc":"2027-01-01T00:00:00.000Z","quota_snapshots":{"premium_interactions":{"unlimited":false,"has_quota":true,"percent_remaining":80.0,"entitlement":200,"remaining":160}}}"#;
        let acct_b = r#"{"copilot_plan":"business","quota_reset_date_utc":"2027-01-01T00:00:00.000Z","quota_snapshots":{"premium_interactions":{"unlimited":false,"has_quota":true,"percent_remaining":35.0,"entitlement":300,"remaining":105}}}"#;
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let now = 1_798_027_200_u64;

        let cmd_a = StaticGhCmd::ok(acct_a);
        let _ = probe_with_cache_and_options(
            &fs_handle,
            &cmd_a,
            &VirtualClock::new(now),
            &CacheLoad::Missing,
            Some(&cache_root),
            false,
        );

        // Account switch within 5m TTL: forced live refresh (`--fresh`) bypasses the fresh cache.
        let cmd_b = StaticGhCmd::ok(acct_b);
        let snap_b = probe_with_cache_and_options(
            &fs_handle,
            &cmd_b,
            &VirtualClock::new(now + 30),
            &CacheLoad::Missing,
            Some(&cache_root),
            true,
        );
        assert_eq!(cmd_b.call_count(), 1);
        let ProviderState::Active {
            plan_label,
            windows,
            ..
        } = &snap_b.state
        else {
            return Err("expected Active Account B snapshot".into());
        };
        assert_eq!(plan_label.as_str(), "Copilot Business");
        assert_eq!(windows[0].used.percent_rounded(), 65);

        // Forced live refresh still respects RateLimited (HTTP 429) backoff.
        let cmd_429 = StaticGhCmd::exit(1, "gh: HTTP 429 Too Many Requests");
        let rate_limited = probe_with_cache_and_options(
            &fs_handle,
            &cmd_429,
            &VirtualClock::new(now + 400),
            &CacheLoad::Missing,
            Some(&cache_root),
            false,
        );
        assert_eq!(
            rate_limited.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::RateLimited)
        );
        let cmd_after_429 = StaticGhCmd::ok(acct_a);
        let forced_during_429 = probe_with_cache_and_options(
            &fs_handle,
            &cmd_after_429,
            &VirtualClock::new(now + 410),
            &CacheLoad::Missing,
            Some(&cache_root),
            true,
        );
        assert_eq!(cmd_after_429.call_count(), 0);
        assert_eq!(
            forced_during_429.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::RateLimited)
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_oversized_and_fifo_copilot_cache_and_backoff_files()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::symlink;

        let now = 1_798_027_200_u64;
        let tmp = TempDir::new()?;
        let pace_dir = tmp.path().join(".cache/pace");
        fs::create_dir_all(&pace_dir)?;

        // Target files outside `.cache/pace` simulating redirected reads (e.g. hosts.yml or spoofed cache).
        let external_usage = tmp.path().join("external-usage.json");
        let fake_cache = CopilotUsageCache {
            observed_at: now,
            plan_label: "Copilot Student".to_owned(),
            windows: vec![CopilotCachedWindow {
                pool_label: "Premium".to_owned(),
                used_ratio: 0.42,
                resets_at: Some(now + 86_400),
                window_secs: 30 * 86_400,
            }],
        };
        fs::write(&external_usage, serde_json::to_string(&fake_cache)?)?;
        let external_backoff = tmp.path().join("external-backoff.json");
        let fake_backoff = CopilotBackoff {
            retry_after_unix: now + 600,
            written_at_unix: now + 100,
            kind: Some(RefreshAttemptKind::RateLimited),
            detail: "should not be read".to_owned(),
            no_subscription: false,
        };
        fs::write(&external_backoff, serde_json::to_string(&fake_backoff)?)?;

        let usage_path = pace_dir.join(COPILOT_CACHE_FILE);
        let backoff_path = pace_dir.join(COPILOT_BACKOFF_FILE);
        symlink(&external_usage, &usage_path)?;
        symlink(&external_backoff, &backoff_path)?;

        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        assert!(
            load_copilot_usage_cache(&fs_handle, &tmp.path().to_string_lossy(), now, 300, true)
                .is_none()
        );
        assert!(load_active_backoff(&fs_handle, &tmp.path().to_string_lossy(), now).is_none());
        clear_backoff_if_older(&tmp.path().join(".cache"), now, now);
        assert!(
            external_backoff.exists(),
            "external symlink target must remain untouched"
        );
        assert!(
            fs::symlink_metadata(&backoff_path)?
                .file_type()
                .is_symlink(),
            "clear_backoff_if_older must not follow or unlink symlinked backoff file"
        );

        // Replace symlinks with oversized regular file -> rejected cleanly.
        fs::remove_file(&usage_path)?;
        fs::remove_file(&backoff_path)?;
        fs::write(&usage_path, vec![b' '; MAX_COPILOT_CACHE_BYTES + 64])?;
        assert!(
            load_copilot_usage_cache(&fs_handle, &tmp.path().to_string_lossy(), now, 300, true)
                .is_none()
        );
        fs::remove_file(&usage_path)?;

        // Named FIFOs must fail immediately without blocking reads or backoff cleanup.
        let mkfifo_usage = std::process::Command::new("mkfifo")
            .arg(&usage_path)
            .status();
        let mkfifo_backoff = std::process::Command::new("mkfifo")
            .arg(&backoff_path)
            .status();
        if mkfifo_usage.is_ok_and(|s| s.success()) && mkfifo_backoff.is_ok_and(|s| s.success()) {
            assert!(
                load_copilot_usage_cache(&fs_handle, &tmp.path().to_string_lossy(), now, 300, true)
                    .is_none()
            );
            assert!(load_active_backoff(&fs_handle, &tmp.path().to_string_lossy(), now).is_none());
            clear_backoff_if_older(&tmp.path().join(".cache"), now, now);
            assert!(
                backoff_path.exists(),
                "FIFO should not be opened or treated as regular file"
            );
        }
        Ok(())
    }

    #[test]
    fn emits_chat_completions_and_ai_credits_or_overage_when_metered_and_maps_plans()
    -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(
            map_copilot_plan_label(Some("free_educational_quota"), Some("individual")),
            "Copilot Student"
        );
        assert_eq!(
            map_copilot_plan_label(None, Some("enterprise")),
            "Copilot Enterprise"
        );
        assert_eq!(
            map_copilot_plan_label(None, Some("business")),
            "Copilot Business"
        );
        assert_eq!(
            map_copilot_plan_label(Some("individual_pro"), None),
            "Copilot Pro"
        );
        assert_eq!(
            map_copilot_plan_label(Some("free_limited_copilot"), Some("individual")),
            "Copilot Free"
        );
        assert_eq!(
            map_copilot_plan_label(Some("individual_pro_plus"), None),
            "Copilot Pro+"
        );
        assert_eq!(map_copilot_plan_label(None, Some("pro+")), "Copilot Pro+");
        assert_eq!(
            map_copilot_plan_label(None, Some("copilot pro plus")),
            "Copilot Pro+"
        );
        assert_eq!(
            map_copilot_plan_label(
                Some("monthly_subscriber_quota_pro_plus"),
                Some("individual")
            ),
            "Copilot Pro+"
        );
        assert_eq!(
            map_copilot_plan_label(Some("default_production_quota"), Some("user_profile")),
            "GitHub Copilot"
        );

        let free_raw = r#"{
          "copilot_plan": "individual",
          "access_type_sku": "free_limited_copilot",
          "quota_reset_date": "2028-03-01",
          "quota_snapshots": {
            "premium_interactions": {"unlimited": false, "has_quota": true, "entitlement": 50, "remaining": 10, "overage_permitted": true, "overage_entitlement": 100, "overage_count": 25, "credits_used": 40, "token_based_billing": true},
            "chat": {"unlimited": false, "has_quota": true, "percent_remaining": 40.0, "entitlement": 50, "remaining": 20},
            "completions": {"unlimited": false, "has_quota": true, "percent_remaining": 10.0, "entitlement": 2000, "remaining": 200}
          }
        }"#;
        let parsed = parse_copilot_user_response(free_raw, 1_834_272_000)?;
        assert_eq!(parsed.plan_label, "Copilot Free");
        assert_eq!(parsed.windows.len(), 4);
        assert_eq!(parsed.windows[0].pool_label, "Premium");
        assert!((parsed.windows[0].used_ratio - 0.80).abs() < 1e-9);
        // 2028 is a leap year: Feb 1 -> Mar 1 is 29 days (`2_505_600` secs).
        assert_eq!(parsed.windows[0].window_secs, 29 * 86_400);
        assert_eq!(parsed.windows[1].pool_label, "Chat");
        assert!((parsed.windows[1].used_ratio - 0.60).abs() < 1e-9);
        assert_eq!(parsed.windows[2].pool_label, "Completions");
        assert!((parsed.windows[2].used_ratio - 0.90).abs() < 1e-9);
        assert_eq!(parsed.windows[3].pool_label, "AI Credits");
        assert!((parsed.windows[3].used_ratio - 0.40).abs() < 1e-9);

        let overage_only = r#"{
          "copilot_plan": "business",
          "quota_reset_date_utc": "2026-05-01T00:00:00Z",
          "quota_snapshots": {
            "premium_interactions": {"unlimited": false, "has_quota": true, "percent_remaining": 0.0, "entitlement": 300, "remaining": 0, "overage_permitted": true, "overage_entitlement": 200, "overage_count": 50, "credits_used": 0, "token_based_billing": false}
          }
        }"#;
        let parsed_ov = parse_copilot_user_response(overage_only, 1_776_000_000)?;
        assert_eq!(parsed_ov.plan_label, "Copilot Business");
        assert_eq!(parsed_ov.windows.len(), 2);
        assert_eq!(parsed_ov.windows[0].window_secs, 30 * 86_400);
        assert_eq!(parsed_ov.windows[1].pool_label, "Overage");
        assert!((parsed_ov.windows[1].used_ratio - 0.25).abs() < 1e-9);
        Ok(())
    }

    #[test]
    fn handles_presence_unconfigured_usage_fallback_and_typed_errors()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_798_027_200_u64;
        let tmp = TempDir::new()?;
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());

        // Neither `gh` nor local Copilot dirs -> clean Unconfigured.
        let unconf = probe_with_cache(
            &fs_handle,
            &StaticGhCmd::err(CommandError::NotFound("gh".to_owned())),
            &VirtualClock::new(now),
            &CacheLoad::Missing,
        );
        assert_eq!(unconf.source_health, SourceHealth::Missing);
        assert!(matches!(unconf.state, ProviderState::Unconfigured { .. }));
        assert!(unconf.last_attempt.is_none());

        // macOS `Library/Application Support/GitHub Copilot*` detection.
        let macos_dir = tmp
            .path()
            .join("Library")
            .join("Application Support")
            .join("GitHub Copilot CLI");
        fs::create_dir_all(&macos_dir)?;
        let detected = detect_local_copilot_path(&fs_handle);
        assert_eq!(
            detected.as_deref(),
            Some(macos_dir.to_string_lossy().as_ref())
        );

        // AuthExpired when `gh` asks for `gh auth login`.
        let auth_snap = probe_with_cache(
            &fs_handle,
            &StaticGhCmd::exit(
                1,
                "gh: To get started with GitHub CLI, please run: gh auth login (gho_SecretToken1234567890)",
            ),
            &VirtualClock::new(now),
            &CacheLoad::Missing,
        );
        assert!(matches!(
            auth_snap.state,
            ProviderState::Unconfigured { .. }
        ));
        assert_eq!(
            auth_snap.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::AuthExpired)
        );
        let auth_json = serde_json::to_string(&auth_snap)?;
        assert!(!auth_json.contains("gho_SecretToken1234567890"));
        assert!(auth_json.contains("gh auth login"));

        // RateLimited on HTTP 429.
        let rate_snap = probe_with_cache(
            &fs_handle,
            &StaticGhCmd::exit(1, "gh: HTTP 429 Too Many Requests"),
            &VirtualClock::new(now),
            &CacheLoad::Missing,
        );
        assert!(matches!(rate_snap.state, ProviderState::Degraded { .. }));
        assert_eq!(
            rate_snap.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::RateLimited)
        );

        // TransientError on timeout + usage.json fallback keeps Active with typed attempt.
        let cache_json = format!(
            r#"{{"providers":{{"github_copilot":{{"plan_label":"Copilot Pro","observed_at_unix":{now},"windows":[{{"kind":"monthly","pool_label":"Premium","used_ratio":0.35,"resets_at_unix":{}}}]}}}}}}"#,
            now + 600_000
        );
        let parsed_cache: UsageCacheFile = serde_json::from_str(&cache_json)?;
        let fallback_snap = probe_with_cache(
            &fs_handle,
            &StaticGhCmd::err(CommandError::TimedOut {
                program: "gh".to_owned(),
                timeout_ms: COPILOT_API_TIMEOUT_MS,
            }),
            &VirtualClock::new(now),
            &CacheLoad::Loaded(parsed_cache),
        );
        assert!(matches!(fallback_snap.state, ProviderState::Active { .. }));
        assert_eq!(fallback_snap.source_health, SourceHealth::SnapshotCache);
        assert_eq!(
            fallback_snap.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::TransientError)
        );

        // 404 (valid `gh` login with no Copilot seat) returns clean Unconfigured without error noise.
        let no_seat = probe_with_cache(
            &fs_handle,
            &StaticGhCmd::exit(1, "gh: Not Found (HTTP 404)"),
            &VirtualClock::new(now),
            &CacheLoad::Missing,
        );
        assert!(matches!(no_seat.state, ProviderState::Unconfigured { .. }));
        assert!(no_seat.last_attempt.is_none());
        Ok(())
    }

    struct XdgOverrideFs {
        inner: RealFileSystem,
        cache_override: Option<String>,
    }

    impl FileSystem for XdgOverrideFs {
        fn read_to_string(&self, path: &str) -> Result<String, pace_core::FsError> {
            self.inner.read_to_string(path)
        }
        fn read_head(&self, path: &str, max_bytes: usize) -> Result<String, pace_core::FsError> {
            self.inner.read_head(path, max_bytes)
        }
        fn read_bytes_bounded(
            &self,
            path: &str,
            max_bytes: usize,
        ) -> Result<(Vec<u8>, bool), pace_core::FsError> {
            self.inner.read_bytes_bounded(path, max_bytes)
        }
        fn read_regular_bytes_bounded(
            &self,
            path: &str,
            max_bytes: usize,
        ) -> Result<(Vec<u8>, bool), pace_core::FsError> {
            self.inner.read_regular_bytes_bounded(path, max_bytes)
        }
        fn read_tail(&self, path: &str, max_bytes: usize) -> Result<String, pace_core::FsError> {
            self.inner.read_tail(path, max_bytes)
        }
        fn read_tail_filtered(
            &self,
            path: &str,
            max_bytes: usize,
            needle: &str,
            max_lines: usize,
        ) -> Result<Vec<String>, pace_core::FsError> {
            self.inner
                .read_tail_filtered(path, max_bytes, needle, max_lines)
        }
        fn is_dir(&self, path: &str) -> bool {
            self.inner.is_dir(path)
        }
        fn is_real_dir(&self, path: &str) -> bool {
            self.inner.is_real_dir(path)
        }
        fn list_dir(&self, path: &str) -> Result<Vec<String>, pace_core::FsError> {
            self.inner.list_dir(path)
        }
        fn mtime_unix_secs(&self, path: &str) -> Result<u64, pace_core::FsError> {
            self.inner.mtime_unix_secs(path)
        }
        fn home_dir(&self) -> Option<&str> {
            self.inner.home_dir()
        }
        fn config_dir(&self) -> Option<String> {
            self.inner.config_dir()
        }
        fn cache_dir(&self) -> Option<String> {
            self.cache_override
                .clone()
                .or_else(|| self.inner.cache_dir())
        }
        fn data_dir(&self) -> Option<String> {
            self.inner.data_dir()
        }
    }

    #[test]
    fn http_403_primary_and_secondary_rate_limits_preserve_quota_while_genuine_403_purges_it()
    -> Result<(), Box<dyn std::error::Error>> {
        let acct = r#"{"copilot_plan":"individual","access_type_sku":"free_educational_quota","quota_reset_date_utc":"2027-01-01T00:00:00.000Z","quota_snapshots":{"premium_interactions":{"unlimited":false,"has_quota":true,"percent_remaining":70.0,"entitlement":200,"remaining":140}}}"#;
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let fs_handle = RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let now = 1_798_027_200_u64;

        // Seed valid quota cache.
        let seeded = probe_with_cache_and_options(
            &fs_handle,
            &StaticGhCmd::ok(acct),
            &VirtualClock::new(now),
            &CacheLoad::Missing,
            Some(&cache_root),
            false,
        );
        assert!(matches!(seeded.state, ProviderState::Active { .. }));
        assert!(cache_root.join("pace").join(COPILOT_CACHE_FILE).exists());

        // Primary HTTP 403 rate limit must be classified RateLimited and preserve cached quota.
        let primary_403 = probe_with_cache_and_options(
            &fs_handle,
            &StaticGhCmd::exit(1, "gh: API rate limit exceeded for user ID 123 (HTTP 403)"),
            &VirtualClock::new(now + 400),
            &CacheLoad::Missing,
            Some(&cache_root),
            false,
        );
        assert!(matches!(primary_403.state, ProviderState::Active { .. }));
        assert_eq!(primary_403.source_health, SourceHealth::SnapshotCache);
        assert_eq!(
            primary_403.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::RateLimited)
        );
        assert!(cache_root.join("pace").join(COPILOT_CACHE_FILE).exists());

        // Secondary HTTP 403 rate limit (after backoff expires) must also preserve cached quota.
        let secondary_403 = probe_with_cache_and_options(
            &fs_handle,
            &StaticGhCmd::exit(
                1,
                "gh: You have exceeded a secondary rate limit. Please wait a few minutes before you try again. (HTTP 403)",
            ),
            &VirtualClock::new(now + 1_100),
            &CacheLoad::Missing,
            Some(&cache_root),
            false,
        );
        assert!(matches!(secondary_403.state, ProviderState::Active { .. }));
        assert_eq!(secondary_403.source_health, SourceHealth::SnapshotCache);
        assert_eq!(
            secondary_403.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::RateLimited)
        );
        assert!(cache_root.join("pace").join(COPILOT_CACHE_FILE).exists());

        // Genuine HTTP 403 auth/permission failure (no rate-limit phrasing) must purge cached quota.
        let genuine_403 = probe_with_cache_and_options(
            &fs_handle,
            &StaticGhCmd::exit(1, "gh: Resource not accessible by integration (HTTP 403)"),
            &VirtualClock::new(now + 1_800),
            &CacheLoad::Missing,
            Some(&cache_root),
            false,
        );
        assert!(matches!(
            genuine_403.state,
            ProviderState::Unconfigured { .. }
        ));
        assert_eq!(
            genuine_403.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::AuthExpired)
        );
        assert!(!cache_root.join("pace").join(COPILOT_CACHE_FILE).exists());
        Ok(())
    }

    #[test]
    fn auth_invalidation_clears_and_blocks_cached_quota_across_xdg_and_home_cache_roots()
    -> Result<(), Box<dyn std::error::Error>> {
        let acct = r#"{"copilot_plan":"individual","access_type_sku":"free_educational_quota","quota_reset_date_utc":"2027-01-01T00:00:00.000Z","quota_snapshots":{"premium_interactions":{"unlimited":false,"has_quota":true,"percent_remaining":80.0,"entitlement":200,"remaining":160}}}"#;
        let tmp = TempDir::new()?;
        let home_str = tmp.path().to_string_lossy().into_owned();
        let home_cache = tmp.path().join(".cache");
        let xdg_cache = tmp.path().join("xdg-cache");
        let now = 1_798_027_200_u64;

        let home_fs = RealFileSystem::with_home(home_str.clone());
        let xdg_fs = XdgOverrideFs {
            inner: RealFileSystem::with_home(home_str),
            cache_override: Some(xdg_cache.to_string_lossy().into_owned()),
        };

        // Direction 1: Cache written under `~/.cache`, then auth fails under `XDG_CACHE_HOME`.
        let seeded = probe_with_cache_and_options(
            &home_fs,
            &StaticGhCmd::ok(acct),
            &VirtualClock::new(now),
            &CacheLoad::Missing,
            Some(&home_cache),
            false,
        );
        assert!(matches!(seeded.state, ProviderState::Active { .. }));
        assert!(home_cache.join("pace").join(COPILOT_CACHE_FILE).exists());

        let signed_out = probe_with_cache_and_options(
            &xdg_fs,
            &StaticGhCmd::exit(1, "gh: not logged into any GitHub hosts; run gh auth login"),
            &VirtualClock::new(now + 30),
            &CacheLoad::Missing,
            Some(&xdg_cache),
            true,
        );
        assert!(matches!(
            signed_out.state,
            ProviderState::Unconfigured { .. }
        ));
        assert!(!home_cache.join("pace").join(COPILOT_CACHE_FILE).exists());
        assert!(!xdg_cache.join("pace").join(COPILOT_CACHE_FILE).exists());

        // Subsequent non-forced poll under XDG must not resurrect old quota.
        let poll_xdg = probe_with_cache_and_options(
            &xdg_fs,
            &StaticGhCmd::ok(acct),
            &VirtualClock::new(now + 45),
            &CacheLoad::Missing,
            Some(&xdg_cache),
            false,
        );
        assert!(matches!(poll_xdg.state, ProviderState::Unconfigured { .. }));
        assert_eq!(
            poll_xdg.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::AuthExpired)
        );

        // Direction 2: Re-auth under `XDG_CACHE_HOME`, then sign out under `~/.cache` (leaving
        // the older XDG usage file untouched), then switch back to `XDG_CACHE_HOME`.
        let reauthed = probe_with_cache_and_options(
            &xdg_fs,
            &StaticGhCmd::ok(acct),
            &VirtualClock::new(now + 60),
            &CacheLoad::Missing,
            Some(&xdg_cache),
            true,
        );
        assert!(matches!(reauthed.state, ProviderState::Active { .. }));
        assert!(xdg_cache.join("pace").join(COPILOT_CACHE_FILE).exists());

        let signed_out_home = probe_with_cache_and_options(
            &home_fs,
            &StaticGhCmd::exit(1, "gh: not logged into any GitHub hosts; run gh auth login"),
            &VirtualClock::new(now + 80),
            &CacheLoad::Missing,
            Some(&home_cache),
            true,
        );
        assert!(matches!(
            signed_out_home.state,
            ProviderState::Unconfigured { .. }
        ));

        // Even though `xdg_cache` still holds the `now + 60` usage file, switching back to XDG
        // must see the newer `now + 80` AuthExpired backoff in `~/.cache` and refuse resurrection.
        let back_to_xdg = probe_with_cache_and_options(
            &xdg_fs,
            &StaticGhCmd::ok(acct),
            &VirtualClock::new(now + 90),
            &CacheLoad::Missing,
            Some(&xdg_cache),
            false,
        );
        assert!(matches!(
            back_to_xdg.state,
            ProviderState::Unconfigured { .. }
        ));
        assert_eq!(
            back_to_xdg.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::AuthExpired)
        );
        Ok(())
    }

    struct SlowGhCmd {
        stdout: String,
        calls: AtomicUsize,
        entered_tx: std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>,
        release_rx: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
    }

    impl CommandRunner for SlowGhCmd {
        fn run(
            &self,
            program: &str,
            args: &[&str],
            _timeout_ms: u64,
        ) -> Result<CommandOutput, CommandError> {
            if program == "gh" && args == ["api", "copilot_internal/user"] {
                self.calls.fetch_add(1, Ordering::AcqRel);
                let tx = self
                    .entered_tx
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                if let Some(tx) = tx {
                    let _ = tx.send(());
                }
                let rx = self
                    .release_rx
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                if let Some(rx) = rx {
                    let _ = rx.recv_timeout(std::time::Duration::from_secs(2));
                }
                return Ok(CommandOutput {
                    exit_code: 0,
                    stdout: self.stdout.clone(),
                    stderr: String::new(),
                });
            }
            Err(CommandError::NotFound(program.to_owned()))
        }
    }

    #[test]
    fn concurrent_refresh_waits_for_slow_fetch_without_duplicate_api_calls()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::{Arc, mpsc};

        let acct = r#"{"copilot_plan":"individual","access_type_sku":"free_educational_quota","quota_reset_date_utc":"2027-01-01T00:00:00.000Z","quota_snapshots":{"premium_interactions":{"unlimited":false,"has_quota":true,"percent_remaining":75.0,"entitlement":200,"remaining":150}}}"#;
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let home_str = tmp.path().to_string_lossy().into_owned();
        let now = 1_798_027_200_u64;

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let cmd = Arc::new(SlowGhCmd {
            stdout: acct.to_owned(),
            calls: AtomicUsize::new(0),
            entered_tx: std::sync::Mutex::new(Some(entered_tx)),
            release_rx: std::sync::Mutex::new(Some(release_rx)),
        });

        let (leader_snap, follower_snap) = std::thread::scope(|s| {
            let cmd1 = Arc::clone(&cmd);
            let home1 = home_str.clone();
            let root1 = cache_root.clone();
            let t1 = s.spawn(move || {
                let fs1 = RealFileSystem::with_home(home1);
                probe_with_cache_and_options(
                    &fs1,
                    cmd1.as_ref(),
                    &VirtualClock::new(now),
                    &CacheLoad::Missing,
                    Some(&root1),
                    true,
                )
            });

            assert!(
                entered_rx
                    .recv_timeout(std::time::Duration::from_secs(2))
                    .is_ok()
            );

            let cmd2 = Arc::clone(&cmd);
            let home2 = home_str.clone();
            let root2 = cache_root.clone();
            let t2 = s.spawn(move || {
                let fs2 = RealFileSystem::with_home(home2);
                probe_with_cache_and_options(
                    &fs2,
                    cmd2.as_ref(),
                    &VirtualClock::new(now),
                    &CacheLoad::Missing,
                    Some(&root2),
                    false,
                )
            });

            std::thread::sleep(std::time::Duration::from_millis(120));
            let _ = release_tx.send(());

            (t1.join(), t2.join())
        });

        let leader_snap = leader_snap.map_err(|_| "leader panicked")?;
        let follower_snap = follower_snap.map_err(|_| "follower panicked")?;
        assert!(matches!(leader_snap.state, ProviderState::Active { .. }));
        assert!(matches!(follower_snap.state, ProviderState::Active { .. }));
        assert_eq!(follower_snap.source_health, SourceHealth::LiveLocal);
        assert!(follower_snap.last_attempt.is_none());
        assert_eq!(cmd.calls.load(Ordering::Acquire), 1);
        Ok(())
    }

    #[test]
    fn lock_contention_timeout_reports_transient_error_and_preserves_cache()
    -> Result<(), Box<dyn std::error::Error>> {
        let acct = r#"{"copilot_plan":"individual","access_type_sku":"free_educational_quota","quota_reset_date_utc":"2027-01-01T00:00:00.000Z","quota_snapshots":{"premium_interactions":{"unlimited":false,"has_quota":true,"percent_remaining":75.0,"entitlement":200,"remaining":150}}}"#;
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let home_str = tmp.path().to_string_lossy().into_owned();
        let fs_handle = RealFileSystem::with_home(home_str);
        let now = 1_798_027_200_u64;

        let seeded = probe_with_cache_and_options(
            &fs_handle,
            &StaticGhCmd::ok(acct),
            &VirtualClock::new(now),
            &CacheLoad::Missing,
            Some(&cache_root),
            false,
        );
        assert!(matches!(seeded.state, ProviderState::Active { .. }));

        let lock_dir = cache_root.join("pace");
        let held_lock = open_lock_file_nofollow(&lock_dir.join(COPILOT_LOCK_FILE))?;
        held_lock.lock()?;

        // With existing grace cache: preserves Active (SnapshotCache) + TransientError.
        let contended_cached = probe_with_cache_and_lock_wait(
            &fs_handle,
            &StaticGhCmd::ok(acct),
            &VirtualClock::new(now + 400),
            &CacheLoad::Missing,
            Some(&cache_root),
            false,
            30,
        );
        assert!(matches!(
            contended_cached.state,
            ProviderState::Active { .. }
        ));
        assert_eq!(contended_cached.source_health, SourceHealth::SnapshotCache);
        assert_eq!(
            contended_cached.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::TransientError)
        );

        // Without any cached quota: returns Degraded + TransientError (never Unconfigured).
        fs::remove_file(lock_dir.join(COPILOT_CACHE_FILE))?;
        let contended_cold = probe_with_cache_and_lock_wait(
            &fs_handle,
            &StaticGhCmd::ok(acct),
            &VirtualClock::new(now + 400),
            &CacheLoad::Missing,
            Some(&cache_root),
            false,
            30,
        );
        assert!(matches!(
            contended_cold.state,
            ProviderState::Degraded { .. }
        ));
        assert_eq!(
            contended_cold.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::TransientError)
        );
        drop(held_lock);
        Ok(())
    }

    #[test]
    fn monthly_allowance_history_stays_continuous_across_28_day_to_31_day_month_rollover()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = TempDir::new()?;
        let cache_root = tmp.path().join(".cache");
        let home_str = tmp.path().to_string_lossy().into_owned();
        let fs_handle = RealFileSystem::with_home(home_str);

        // Feb 2026 (28 days = 2_419_200s) -> Mar 2026 (31 days = 2_678_400s).
        let feb_now = 1_772_319_600_u64; // 2026-02-28T23:00:00Z
        let feb_payload = r#"{"copilot_plan":"individual","access_type_sku":"individual_pro","quota_reset_date_utc":"2026-03-01T00:00:00.000Z","quota_snapshots":{"premium_interactions":{"unlimited":false,"has_quota":true,"percent_remaining":18.0,"entitlement":300,"remaining":54}}}"#;
        let feb_provider = probe_with_cache_and_options(
            &fs_handle,
            &StaticGhCmd::ok(feb_payload),
            &VirtualClock::new(feb_now),
            &CacheLoad::Missing,
            Some(&cache_root),
            true,
        );
        let ProviderState::Active {
            windows: ref feb_wins,
            ..
        } = feb_provider.state
        else {
            return Err("expected active feb copilot".into());
        };
        assert_eq!(feb_wins[0].window_secs.as_secs(), 28 * 86_400);
        let mut feb_dash = pace_core::build_dashboard(feb_now, vec![feb_provider]);
        crate::history::record_and_attach_allowance_history(&cache_root, &mut feb_dash);

        let mar_now = 1_772_326_800_u64; // 2026-03-01T01:00:00Z
        let mar_payload = r#"{"copilot_plan":"individual","access_type_sku":"individual_pro","quota_reset_date_utc":"2026-04-01T00:00:00.000Z","quota_snapshots":{"premium_interactions":{"unlimited":false,"has_quota":true,"percent_remaining":95.0,"entitlement":300,"remaining":285}}}"#;
        let mar_provider = probe_with_cache_and_options(
            &fs_handle,
            &StaticGhCmd::ok(mar_payload),
            &VirtualClock::new(mar_now),
            &CacheLoad::Missing,
            Some(&cache_root),
            true,
        );
        let ProviderState::Active {
            windows: ref mar_wins,
            ..
        } = mar_provider.state
        else {
            return Err("expected active mar copilot".into());
        };
        assert_eq!(mar_wins[0].window_secs.as_secs(), 31 * 86_400);
        let mut mar_dash = pace_core::build_dashboard(mar_now, vec![mar_provider]);
        crate::history::record_and_attach_allowance_history(&cache_root, &mut mar_dash);

        let ProviderState::Active {
            allowance_history, ..
        } = &mar_dash.providers[0].state
        else {
            return Err("expected active mar dashboard copilot".into());
        };
        assert_eq!(allowance_history.len(), 2);
        assert_eq!(allowance_history[0].used_percent, 82);
        assert!(!allowance_history[0].reset_boundary);
        assert_eq!(allowance_history[1].used_percent, 5);
        assert!(allowance_history[1].reset_boundary);
        Ok(())
    }
}
