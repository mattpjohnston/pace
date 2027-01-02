use jiff::Timestamp;
use pace_core::{
    AttributionSummary, Clock, FileSystem, FsError, NonEmptyLabel, ProviderId, ProviderSnapshot,
    ProviderState, QuotaWindow, Ratio, RefreshAttempt, RefreshAttemptKind, ResetTokensSummary,
    SourceHealth, UsdAmount, WindowDuration, WindowKind, pacing::make_quota_window,
};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::str::FromStr;

/// Result of loading `~/.cache/pace/usage.json` once per dashboard probe.
#[derive(Debug, Clone)]
pub enum CacheLoad {
    /// No cache file exists on disk.
    Missing,
    /// Valid parsed cache payload.
    Loaded(UsageCacheFile),
    /// Cache file exists but is unreadable or malformed JSON.
    Corrupt(String),
}

/// Root cache file format stored at `<cache_dir>/pace/usage.json` or `~/.pace/usage.json`.
#[derive(Debug, Clone, Deserialize)]
pub struct UsageCacheFile {
    /// Map keyed by `ProviderId` slug (`claude-pro`), serde `snake_case` (`chat_gpt_plus`), or compact (`chatgpt_plus`).
    pub providers: BTreeMap<String, CachedProviderEntry>,
    /// File modification time captured when `usage.json` was loaded.
    #[serde(skip)]
    pub file_mtime_unix: Option<u64>,
}

const fn default_true() -> bool {
    true
}

/// Cached non-secret reset-token availability for a single provider in `usage.json`.
#[derive(Debug, Clone, Deserialize)]
pub struct CachedResetTokens {
    /// Count of active, non-expired reset tokens available (`>= 1`).
    pub available_count: u16,
    /// Whether at least one token can be redeemed immediately.
    #[serde(default = "default_true")]
    pub usable_now: bool,
    /// Whether available tokens require reaching a quota limit before redemption.
    #[serde(default)]
    pub requires_limit: bool,
    /// Optional earliest expiration timestamp in UNIX seconds.
    #[serde(default)]
    pub earliest_expires_at_unix: Option<u64>,
    /// Optional ISO-8601 earliest expiration timestamp.
    #[serde(default)]
    pub earliest_expires_at_iso: Option<String>,
    /// Optional concise scope or grant label.
    #[serde(default)]
    pub scope_label: Option<String>,
    /// Optional secret-free redemption instruction.
    #[serde(default)]
    pub redeem_hint: Option<String>,
}

/// Cached non-secret read-only usage snapshot for a named account inside `usage.json`.
#[derive(Debug, Clone, Deserialize)]
pub struct CachedAccountEntry {
    /// Non-secret account or workspace scope label (e.g. `"Personal"`, `"Work"`).
    pub account_label: String,
    /// Optional subscription tier label override (defaults to parent provider's `plan_label`).
    #[serde(default)]
    pub plan_label: Option<String>,
    /// Optional marker indicating whether this account is active in `usage.json`.
    #[serde(default)]
    pub active: bool,
    /// Active quota windows for this account.
    #[serde(default)]
    pub windows: Vec<CachedWindow>,
    /// Optional 0..=100 recent activity samples for Layer 2 sparklines.
    #[serde(default)]
    pub sparkline: Vec<u8>,
    /// Optional top repo/model attribution.
    #[serde(default)]
    pub top_attribution: Option<CachedAttribution>,
    /// Optional UNIX observation timestamp for cache freshness.
    #[serde(default)]
    pub observed_at_unix: Option<u64>,
    /// Optional non-secret summary of redeemable quota-reset tokens.
    #[serde(default)]
    pub reset_tokens: Option<CachedResetTokens>,
}

/// Cached non-secret usage snapshot for a single provider.
#[derive(Debug, Clone, Deserialize)]
pub struct CachedProviderEntry {
    /// Subscription label (e.g. `"Claude Pro"`, `"Google AI Ultra"`).
    #[serde(default)]
    pub plan_label: String,
    /// Optional non-secret account or workspace scope label (e.g. `"Personal"`, `"Work"`).
    #[serde(default)]
    pub account_label: Option<String>,
    /// Active quota windows for this provider.
    #[serde(default)]
    pub windows: Vec<CachedWindow>,
    /// Optional 0..=100 recent activity samples for Layer 2 sparklines.
    #[serde(default)]
    pub sparkline: Vec<u8>,
    /// Optional top repo/model attribution.
    #[serde(default)]
    pub top_attribution: Option<CachedAttribution>,
    /// Optional UNIX observation timestamp for cache freshness.
    #[serde(default)]
    pub observed_at_unix: Option<u64>,
    /// Optional non-secret summary of redeemable quota-reset tokens.
    #[serde(default)]
    pub reset_tokens: Option<CachedResetTokens>,
    /// Optional additional read-only named accounts for multi-account display.
    #[serde(default)]
    pub accounts: Vec<CachedAccountEntry>,
}

/// Single cached quota window.
#[derive(Debug, Clone, Deserialize)]
pub struct CachedWindow {
    /// Window cadence (`rolling_5h`, `weekly_7d`, `monthly`, `daily_api`).
    pub kind: WindowKind,
    /// Optional sub-pool label (e.g. `"Gemini"`, `"Claude & GPT"`).
    #[serde(default)]
    pub pool_label: Option<String>,
    /// Normalized consumed ratio in `0.0..=1.0`.
    pub used_ratio: f64,
    /// Optional explicit elapsed ratio (`0.0..=1.0`). When omitted, computed from `resets_at_unix` or `resets_at_iso`.
    #[serde(default)]
    pub elapsed_ratio: Option<f64>,
    /// Optional reset timestamp in UNIX seconds.
    #[serde(default)]
    pub resets_at_unix: Option<u64>,
    /// Optional ISO-8601 reset timestamp.
    #[serde(default)]
    pub resets_at_iso: Option<String>,
    /// Optional window duration override in seconds.
    #[serde(default)]
    pub window_secs: Option<u64>,
    /// Optional USD cost consumed in this window.
    #[serde(default)]
    pub cost_usd: Option<f64>,
    /// Optional USD budget cap for pooled plans.
    #[serde(default)]
    pub budget_usd: Option<f64>,
}

/// Cached attribution hint.
#[derive(Debug, Clone, Deserialize)]
pub struct CachedAttribution {
    /// Top repository or directory name.
    pub top_project: String,
    /// Top model name.
    pub top_model: String,
    /// Prompt cache hit ratio (`0.0..=1.0`).
    #[serde(default)]
    pub cache_hit_ratio: Option<f64>,
}

/// Joins path segments onto a base directory path using OS path separators.
#[must_use]
pub fn join_path(base: &str, segments: &[&str]) -> String {
    let mut pb = PathBuf::from(base);
    for seg in segments {
        pb.push(seg);
    }
    pb.to_string_lossy().into_owned()
}

/// Parses an RFC3339 timestamp into whole UNIX seconds using `jiff`.
#[must_use]
pub fn parse_rfc3339_unix(iso: &str) -> Option<u64> {
    let ts = Timestamp::from_str(iso).ok()?;
    u64::try_from(ts.as_second()).ok()
}

/// Resolves effective `(used, elapsed)` pair, zeroing expired windows and letting active reset timestamps override stale explicit elapsed ratios.
#[must_use]
pub fn resolve_used_and_elapsed(
    raw_used: Ratio,
    reset_ts: Option<u64>,
    explicit_elapsed: Option<Ratio>,
    duration: WindowDuration,
    now_secs: u64,
) -> (Ratio, Option<Ratio>) {
    let Some(ts) = reset_ts else {
        return (raw_used, explicit_elapsed);
    };
    if ts <= now_secs {
        return (Ratio::ZERO, None);
    }
    (raw_used, elapsed_from_reset(ts, duration, now_secs))
}

pub(crate) struct ResolvedWindowAnchor {
    pub(crate) used: Ratio,
    pub(crate) elapsed: Option<Ratio>,
    pub(crate) anchored_reset: Option<u64>,
    pub(crate) expired: bool,
    /// `true` when the window reset occurred strictly after `observed_at` (`observed_at < resets_at <= now_secs`),
    /// meaning the new quota cycle has not been observed and must not be fabricated as `0% idle`.
    pub(crate) unobserved_since_reset: bool,
}

/// Builds a typed [`RefreshAttempt`] marking telemetry as stale.
#[must_use]
pub(crate) fn make_stale_attempt(attempted_at_unix_secs: u64, detail: &str) -> RefreshAttempt {
    RefreshAttempt {
        kind: RefreshAttemptKind::Stale,
        attempted_at_unix_secs,
        detail: NonEmptyLabel::new(detail).ok(),
        retry_after_unix_secs: None,
    }
}

/// Builds a typed [`RefreshAttempt`] recording a sanitized failure outcome.
#[must_use]
pub(crate) fn make_attempt_failure(
    kind: RefreshAttemptKind,
    attempted_at_unix_secs: u64,
    detail: &str,
) -> RefreshAttempt {
    let sanitized = sanitize_cli_diagnostic(detail);
    RefreshAttempt {
        kind,
        attempted_at_unix_secs,
        detail: NonEmptyLabel::new(&sanitized).ok(),
        retry_after_unix_secs: None,
    }
}

/// Resolves effective `(used, elapsed, anchored_reset, expired, unobserved_since_reset)` from an
/// explicit reset timestamp, or derives a fixed reset anchor from `observed_at + remaining_secs(explicit_elapsed)`
/// so elapsed-only observations advance with wall time and preserve their observation identity across refreshes.
#[must_use]
pub(crate) fn resolve_window_with_anchor(
    raw_used: Ratio,
    reset_ts: Option<u64>,
    explicit_elapsed: Option<Ratio>,
    duration: WindowDuration,
    observed_at: Option<u64>,
    now_secs: u64,
) -> ResolvedWindowAnchor {
    let derived_reset = if reset_ts.is_none() {
        explicit_elapsed
            .zip(observed_at)
            .map(|(e, obs)| obs.saturating_add(pace_core::pacing::remaining_secs(e, duration)))
    } else {
        None
    };
    let effective_reset = reset_ts.or(derived_reset);
    if derived_reset.is_some()
        && let Some(ts) = effective_reset
        && ts == now_secs.saturating_add(duration.as_secs())
        && explicit_elapsed.is_some_and(|e| e.to_ppm() == 0)
    {
        return ResolvedWindowAnchor {
            used: raw_used,
            elapsed: Some(Ratio::ZERO),
            anchored_reset: Some(ts),
            expired: false,
            unobserved_since_reset: false,
        };
    }
    let expired = effective_reset.is_some_and(|ts| ts <= now_secs);
    let unobserved_since_reset =
        effective_reset.is_some_and(|ts| ts <= now_secs && observed_at.is_some_and(|obs| obs < ts));
    let (effective_used, elapsed) = resolve_used_and_elapsed(
        raw_used,
        effective_reset,
        explicit_elapsed,
        duration,
        now_secs,
    );
    let anchored_reset = effective_reset.filter(|&ra| elapsed.is_some() && ra > now_secs);
    ResolvedWindowAnchor {
        used: effective_used,
        elapsed,
        anchored_reset,
        expired,
        unobserved_since_reset,
    }
}

/// Resolves a `WindowKind::Balance` window without fabricating elapsed time, reset dates, or
/// turning exhausted balances into `0%` used. Drops expired balance windows (`resets_at <= now`).
#[must_use]
pub(crate) fn resolve_balance_window_anchor(
    raw_used: Ratio,
    reset_ts: Option<u64>,
    now_secs: u64,
) -> Option<(Ratio, Option<u64>)> {
    if reset_ts.is_some_and(|ts| ts <= now_secs) {
        return None;
    }
    Some((raw_used, reset_ts))
}

/// Computes elapsed fraction in `(0.0..=1.0)` from a future `resets_at_unix` timestamp, or `None` if expired or skewed beyond `duration`.
#[must_use]
pub fn elapsed_from_reset(
    resets_at_unix: u64,
    duration: WindowDuration,
    now_secs: u64,
) -> Option<Ratio> {
    if resets_at_unix <= now_secs {
        return None;
    }
    let total = duration.as_secs();
    let remaining = resets_at_unix - now_secs;
    if remaining >= total {
        return None;
    }
    let elapsed_secs = total - remaining;
    Ratio::from_parts(elapsed_secs, total).ok()
}

/// Returns true when cached telemetry is older than 7 days or more than 5 minutes ahead of `now_secs`.
#[must_use]
pub(crate) const fn is_telemetry_stale_or_future(observed_at: u64, now_secs: u64) -> bool {
    observed_at > now_secs.saturating_add(300)
        || now_secs.saturating_sub(observed_at) > WindowDuration::WEEKLY_7D.as_secs()
}

/// Returns the default [`WindowDuration`] for a [`WindowKind`].
#[must_use]
pub const fn default_duration_for_kind(kind: WindowKind) -> WindowDuration {
    match kind {
        WindowKind::Rolling5h => WindowDuration::ROLLING_5H,
        WindowKind::Weekly7d => WindowDuration::WEEKLY_7D,
        WindowKind::Monthly | WindowKind::Balance => WindowDuration::MONTHLY_30D,
        WindowKind::DailyApi => WindowDuration::DAILY_24H,
    }
}

/// Appends `candidate` only if not already present in `paths`.
pub fn push_unique_path(paths: &mut Vec<String>, candidate: String) {
    if !paths.contains(&candidate) {
        paths.push(candidate);
    }
}

const MAX_USAGE_CACHE_BYTES: usize = 1024 * 1024;

pub(crate) fn check_real_parent_dir(
    fs: &dyn FileSystem,
    base: &str,
    subdirs: &[&str],
) -> Result<Option<String>, FsError> {
    if !fs.check_real_dir(base)? {
        return Ok(None);
    }
    let mut cur = base.to_owned();
    for seg in subdirs {
        cur = join_path(&cur, &[seg]);
        if !fs.check_real_dir(&cur)? {
            return Ok(None);
        }
    }
    Ok(Some(cur))
}

/// Returns the first existing real home subdirectory or regular file (rejecting symlinked parents).
#[must_use]
pub(crate) fn detect_first_home_entry(
    fs: &dyn FileSystem,
    dir_specs: &[&[&str]],
    file_specs: &[(&[&str], &str)],
) -> Option<String> {
    let home = fs.home_dir()?;
    for segs in dir_specs {
        if let Ok(Some(dir)) = check_real_parent_dir(fs, home, segs) {
            return Some(dir);
        }
    }
    for &(segs, file) in file_specs {
        if let Ok(Some(dir)) = check_real_parent_dir(fs, home, segs) {
            let full = join_path(&dir, &[file]);
            if fs.file_mtime_nanos(&full).is_ok() {
                return Some(full);
            }
        }
    }
    None
}

/// Loads `pace/usage.json` once from `<cache_dir>/pace/usage.json` or `~/.pace/usage.json`,
/// verifying real (non-symlink) parent directories and bounded regular-file reads.
#[must_use]
pub fn load_usage_cache(fs: &dyn FileSystem) -> CacheLoad {
    let mut candidates: Vec<(String, Vec<&'static str>, &'static str)> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut push = |base: String, subdirs: Vec<&'static str>, file: &'static str| {
        let mut full = base.clone();
        for seg in &subdirs {
            full = join_path(&full, &[seg]);
        }
        full = join_path(&full, &[file]);
        if !seen.contains(&full) {
            seen.push(full);
            candidates.push((base, subdirs, file));
        }
    };
    if let Some(cache) = fs.cache_dir() {
        push(cache, vec!["pace"], "usage.json");
    }
    if let Some(home) = fs.home_dir() {
        push(home.to_owned(), vec![".cache", "pace"], "usage.json");
        push(home.to_owned(), vec![".pace"], "usage.json");
    }

    for (base, subdirs, file) in candidates {
        let dir = match check_real_parent_dir(fs, &base, &subdirs) {
            Ok(Some(dir)) => dir,
            Ok(None) => continue,
            Err(err) => return CacheLoad::Corrupt(err.to_string()),
        };
        let path = join_path(&dir, &[file]);
        match fs.read_regular_bytes_bounded(&path, MAX_USAGE_CACHE_BYTES) {
            Ok((_, true)) => {
                return CacheLoad::Corrupt(format!(
                    "usage.json exceeds {MAX_USAGE_CACHE_BYTES} byte limit"
                ));
            }
            Ok((bytes, false)) => {
                let Ok(raw) = std::str::from_utf8(&bytes) else {
                    return CacheLoad::Corrupt("usage.json is not valid UTF-8".to_owned());
                };
                return match serde_json::from_str::<UsageCacheFile>(raw) {
                    Ok(mut parsed) => {
                        parsed.file_mtime_unix = fs.mtime_unix_secs(&path).ok();
                        CacheLoad::Loaded(parsed)
                    }
                    Err(err) => CacheLoad::Corrupt(format!("invalid pace usage cache JSON: {err}")),
                };
            }
            Err(FsError::NotFound(_)) => {}
            Err(err) => return CacheLoad::Corrupt(err.to_string()),
        }
    }

    CacheLoad::Missing
}

/// Looks up a cached provider entry by slug, wire ID, compact snake key, or alias.
///
/// Custom providers match their exact `"custom:<slug>"` wire identifier.
#[must_use]
pub fn find_cached_entry(cache: &UsageCacheFile, id: ProviderId) -> Option<&CachedProviderEntry> {
    if matches!(id, ProviderId::Custom(_)) {
        return cache.providers.get(id.wire_id());
    }
    let wire_key = id.wire_id();
    let compact_snake = id.cli_slug().replace('-', "_");

    cache
        .providers
        .get(id.cli_slug())
        .or_else(|| cache.providers.get(wire_key))
        .or_else(|| cache.providers.get(&compact_snake))
        .or_else(|| {
            id.descriptor()
                .aliases
                .iter()
                .find_map(|alias| cache.providers.get(*alias))
        })
}

/// Resolves a provider snapshot from loaded or corrupt `usage.json` cache state, if applicable.
#[must_use]
pub fn resolve_cache_fallback(
    id: ProviderId,
    cache: &CacheLoad,
    detected_path: Option<&str>,
    clock: &dyn Clock,
) -> Option<ProviderSnapshot> {
    match cache {
        CacheLoad::Loaded(file) => find_cached_entry(file, id)
            .filter(|entry| !entry.windows.is_empty() || entry.accounts.is_empty())
            .map(|entry| {
                snapshot_from_cache(
                    id,
                    entry,
                    file.file_mtime_unix,
                    detected_path.map(str::to_owned),
                    clock,
                )
            }),
        CacheLoad::Corrupt(err) => Some(make_degraded(id, detected_path.map(str::to_owned), err)),
        CacheLoad::Missing => None,
    }
}

fn build_cached_window(
    cw: &CachedWindow,
    observed_at: Option<u64>,
    now: u64,
) -> Result<Option<QuotaWindow>, &'static str> {
    let used =
        Ratio::clamped(cw.used_ratio).map_err(|_| "Invalid used_ratio in pace usage cache")?;
    let duration = match cw.window_secs {
        Some(secs) => WindowDuration::new(secs).map_err(|_| "Zero window_secs in cache")?,
        None => default_duration_for_kind(cw.kind),
    };
    let cost_usd = match cw.cost_usd {
        Some(v) => Some(UsdAmount::new(v).map_err(|_| "Invalid cost_usd in cache")?),
        None => None,
    };
    let budget_usd = match cw.budget_usd {
        Some(v) => Some(UsdAmount::new(v).map_err(|_| "Invalid budget_usd in cache")?),
        None => None,
    };
    let pool_label = cw
        .pool_label
        .as_deref()
        .and_then(|s| NonEmptyLabel::new(s).ok());
    let reset_ts = cw
        .resets_at_unix
        .or_else(|| cw.resets_at_iso.as_deref().and_then(parse_rfc3339_unix));
    let explicit_elapsed = cw.elapsed_ratio.and_then(|r| Ratio::clamped(r).ok());
    if cw.kind == WindowKind::Balance {
        let Some((eff_used, anchored_reset)) = resolve_balance_window_anchor(used, reset_ts, now)
        else {
            return Ok(None);
        };
        return Ok(Some(
            make_quota_window(
                WindowKind::Balance,
                pool_label,
                eff_used,
                None,
                duration,
                observed_at,
                cost_usd,
                budget_usd,
            )
            .with_resets_at(anchored_reset),
        ));
    }
    let resolved =
        resolve_window_with_anchor(used, reset_ts, explicit_elapsed, duration, observed_at, now);
    if resolved.unobserved_since_reset {
        return Ok(None);
    }
    let effective_cost = if resolved.expired { None } else { cost_usd };
    Ok(Some(
        make_quota_window(
            cw.kind,
            pool_label,
            resolved.used,
            resolved.elapsed,
            duration,
            observed_at,
            effective_cost,
            budget_usd,
        )
        .with_resets_at(resolved.anchored_reset),
    ))
}

const MAX_PLAN_LABEL_CHARS: usize = 64;

/// Sanitizes untrusted telemetry text by replacing control characters, collapsing whitespace,
/// and bounding the result to `max_chars` Unicode scalar values.
#[must_use]
pub(crate) fn sanitize_telemetry_text(raw: &str, max_chars: usize) -> Option<String> {
    if max_chars == 0 {
        return None;
    }
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let bounded: String = collapsed.chars().take(max_chars).collect();
    let trimmed = bounded.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Sanitizes an account scope label without silently truncating oversized identifiers,
/// treating labels exceeding `MAX_PLAN_LABEL_CHARS` as unverified (`None`).
#[must_use]
pub(crate) fn sanitize_account_label(raw: &str) -> Option<NonEmptyLabel> {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() || collapsed.chars().count() > MAX_PLAN_LABEL_CHARS {
        None
    } else {
        NonEmptyLabel::new(collapsed).ok()
    }
}

fn normalize_cached_reset_tokens(
    raw: Option<&CachedResetTokens>,
    now: u64,
) -> Option<ResetTokensSummary> {
    let rt = raw?;
    if rt.available_count == 0 {
        return None;
    }
    let earliest_expires_at_unix_secs =
        rt.earliest_expires_at_unix
            .filter(|&ts| ts > 0)
            .or_else(|| {
                rt.earliest_expires_at_iso
                    .as_deref()
                    .and_then(|iso| parse_rfc3339_unix(iso.trim()))
                    .filter(|&ts| ts > 0)
            });
    let scope_label = rt
        .scope_label
        .as_deref()
        .and_then(|s| sanitize_telemetry_text(s, MAX_RESET_SCOPE_LABEL_CHARS))
        .and_then(|s| NonEmptyLabel::new(s).ok());
    let redeem_hint = rt
        .redeem_hint
        .as_deref()
        .and_then(|s| sanitize_telemetry_text(s, MAX_RESET_REDEEM_HINT_CHARS))
        .and_then(|s| NonEmptyLabel::new(s).ok());
    let summary = ResetTokensSummary {
        available_count: rt.available_count,
        usable_now: rt.usable_now,
        requires_limit: rt.requires_limit,
        earliest_expires_at_unix_secs,
        scope_label,
        redeem_hint,
    };
    summary.is_active_at(now).then_some(summary)
}

/// Maps Claude tier hints (`subscriptionType`, `rateLimitTier`, or web `plan_hint`) to a label.
///
/// Uses word-token matching so substrings like `"profile"` or `"production"` never match `"pro"`.
#[must_use]
pub(crate) fn map_claude_plan_label(hint_a: Option<&str>, hint_b: Option<&str>) -> &'static str {
    let mut has_enterprise = false;
    let mut has_team = false;
    let mut has_max = false;
    let mut has_pro = false;
    let mut has_free = false;
    for hint in [hint_a, hint_b].into_iter().flatten() {
        for token in hint
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|t| !t.is_empty())
        {
            match token.to_ascii_lowercase().as_str() {
                "enterprise" => has_enterprise = true,
                "team" => has_team = true,
                "max" => has_max = true,
                "pro" | "claudepro" => has_pro = true,
                "free" => has_free = true,
                _ => {}
            }
        }
    }
    if has_enterprise {
        "Claude Enterprise"
    } else if has_team {
        "Claude Team"
    } else if has_max {
        "Claude Max"
    } else if has_pro {
        "Claude Pro"
    } else if has_free {
        "Claude Free"
    } else {
        ProviderId::ClaudePro.display_name()
    }
}

/// Maps `ChatGPT` / Codex `planType` values to a user-facing label, falling back to `"ChatGPT"`.
#[must_use]
pub(crate) fn map_chatgpt_plan_label(plan_type: Option<&str>) -> &'static str {
    let normalized = plan_type.map(|s| s.trim().to_ascii_lowercase());
    match normalized.as_deref() {
        Some("prolite" | "pro_lite" | "pro-lite") => "ChatGPT Pro Lite",
        Some("pro") => "ChatGPT Pro",
        Some("plus") => "ChatGPT Plus",
        Some("team") => "ChatGPT Team",
        Some("enterprise") => "ChatGPT Enterprise",
        Some("business") => "ChatGPT Business",
        Some("edu") => "ChatGPT Edu",
        Some("go") => "ChatGPT Go",
        Some("free") => "ChatGPT Free",
        _ => ProviderId::ChatGptPlus.display_name(),
    }
}

/// Converts a [`CachedProviderEntry`] into a validated [`ProviderSnapshot`].
#[must_use]
pub fn snapshot_from_cache(
    id: ProviderId,
    entry: &CachedProviderEntry,
    file_mtime_unix: Option<u64>,
    detected_path: Option<String>,
    clock: &dyn Clock,
) -> ProviderSnapshot {
    if entry.windows.is_empty() {
        return make_degraded(id, detected_path, "Cached provider entry has zero windows");
    }

    let now = clock.now_unix_secs();
    let observed_at = entry.observed_at_unix.or(file_mtime_unix);
    if observed_at.is_some_and(|ts| is_telemetry_stale_or_future(ts, now)) {
        return make_degraded(
            id,
            detected_path,
            "Cached telemetry in usage.json is stale (>7d) or ahead of clock",
        )
        .with_last_attempt(Some(make_stale_attempt(
            now,
            "Cached telemetry is older than 7d or ahead of clock",
        )));
    }
    let mut windows = Vec::with_capacity(entry.windows.len());
    let mut dropped_expired = 0usize;

    for cw in &entry.windows {
        match build_cached_window(cw, observed_at, now) {
            Ok(Some(win)) => windows.push(win),
            Ok(None) => dropped_expired += 1,
            Err(reason) => return make_degraded(id, detected_path, reason),
        }
    }

    if windows.is_empty() && dropped_expired > 0 {
        let msg = "Cached quota windows reset since last observation — refresh telemetry";
        return make_degraded(id, detected_path, msg)
            .with_last_attempt(Some(make_stale_attempt(now, msg)));
    }

    let plan_label =
        NonEmptyLabel::new(&entry.plan_label).unwrap_or_else(|_| static_label(id.display_name()));

    let account_label = entry
        .account_label
        .as_deref()
        .and_then(sanitize_account_label);

    // Derive attribution strictly from the cache entry so unverified local session data never leaks in.
    let top_attribution = entry.top_attribution.as_ref().and_then(|attr| {
        let project = NonEmptyLabel::new(&attr.top_project).ok()?;
        let model = NonEmptyLabel::new(&attr.top_model).ok()?;
        let cache_hit_ratio = attr.cache_hit_ratio.and_then(|r| Ratio::clamped(r).ok());
        Some(AttributionSummary {
            top_project: project,
            top_model: model,
            cache_hit_ratio,
        })
    });

    let sparkline: Vec<u8> = entry.sparkline.iter().map(|&v| v.min(100)).collect();
    let last_attempt = (dropped_expired > 0)
        .then(|| make_stale_attempt(now, "Shorter window reset since last cached observation"));
    let reset_tokens = normalize_cached_reset_tokens(entry.reset_tokens.as_ref(), now);

    ProviderSnapshot {
        id,
        display_name: static_label(id.display_name()),
        short_code: static_label(id.short_code()),
        account_label,
        account_active: None,
        source_health: SourceHealth::SnapshotCache,
        detected_path,
        state: ProviderState::Active {
            plan_label,
            windows,
            sparkline,
            allowance_history: Vec::new(),
            top_attribution,
        },
        last_attempt,
        reset_tokens,
        quota_model: None,
        credit_balances: Vec::new(),
    }
}

/// Converts a secondary read-only [`CachedAccountEntry`] into a validated [`ProviderSnapshot`].
///
/// Returns `None` when `account.account_label` is blank or invalid after sanitization.
#[must_use]
pub fn snapshot_from_cached_account(
    id: ProviderId,
    parent_entry: &CachedProviderEntry,
    account: &CachedAccountEntry,
    file_mtime_unix: Option<u64>,
    detected_path: Option<String>,
    now_secs: u64,
) -> Option<ProviderSnapshot> {
    let account_label = sanitize_account_label(&account.account_label)?;
    let make_account_degraded = |reason: &str| {
        let mut snap = make_degraded(id, detected_path.clone(), reason);
        snap.account_label = Some(account_label.clone());
        snap.account_active = Some(false);
        snap
    };

    if account.windows.is_empty() {
        return Some(make_account_degraded(
            "Cached account entry has zero windows",
        ));
    }

    let observed_at = account
        .observed_at_unix
        .or(parent_entry.observed_at_unix)
        .or(file_mtime_unix);
    if observed_at.is_some_and(|ts| is_telemetry_stale_or_future(ts, now_secs)) {
        return Some(
            make_account_degraded(
                "Cached telemetry in usage.json is stale (>7d) or ahead of clock",
            )
            .with_last_attempt(Some(make_stale_attempt(
                now_secs,
                "Cached telemetry is older than 7d or ahead of clock",
            ))),
        );
    }

    let mut windows = Vec::with_capacity(account.windows.len());
    let mut dropped_expired = 0usize;
    for cw in &account.windows {
        match build_cached_window(cw, observed_at, now_secs) {
            Ok(Some(win)) => windows.push(win),
            Ok(None) => dropped_expired += 1,
            Err(reason) => return Some(make_account_degraded(reason)),
        }
    }

    if windows.is_empty() && dropped_expired > 0 {
        let msg = "Cached quota windows reset since last observation — refresh telemetry";
        return Some(
            make_account_degraded(msg).with_last_attempt(Some(make_stale_attempt(now_secs, msg))),
        );
    }

    let plan_label = account
        .plan_label
        .as_deref()
        .and_then(|s| NonEmptyLabel::new(s).ok())
        .or_else(|| NonEmptyLabel::new(&parent_entry.plan_label).ok())
        .unwrap_or_else(|| static_label(id.display_name()));

    let top_attribution = account.top_attribution.as_ref().and_then(|attr| {
        let project = NonEmptyLabel::new(&attr.top_project).ok()?;
        let model = NonEmptyLabel::new(&attr.top_model).ok()?;
        let cache_hit_ratio = attr.cache_hit_ratio.and_then(|r| Ratio::clamped(r).ok());
        Some(AttributionSummary {
            top_project: project,
            top_model: model,
            cache_hit_ratio,
        })
    });

    let sparkline: Vec<u8> = account.sparkline.iter().map(|&v| v.min(100)).collect();
    let last_attempt = (dropped_expired > 0).then(|| {
        make_stale_attempt(
            now_secs,
            "Shorter window reset since last cached observation",
        )
    });
    let reset_tokens = normalize_cached_reset_tokens(account.reset_tokens.as_ref(), now_secs);

    Some(ProviderSnapshot {
        id,
        display_name: static_label(id.display_name()),
        short_code: static_label(id.short_code()),
        account_label: Some(account_label),
        account_active: Some(false),
        source_health: SourceHealth::SnapshotCache,
        detected_path,
        state: ProviderState::Active {
            plan_label,
            windows,
            sparkline,
            allowance_history: Vec::new(),
            top_attribution,
        },
        last_attempt,
        reset_tokens,
        quota_model: None,
        credit_balances: Vec::new(),
    })
}

/// Builds a standardized `Unconfigured` snapshot.
#[must_use]
pub fn make_unconfigured(
    id: ProviderId,
    source_health: SourceHealth,
    detected_path: Option<String>,
    hint: &str,
) -> ProviderSnapshot {
    ProviderSnapshot {
        id,
        display_name: static_label(id.display_name()),
        short_code: static_label(id.short_code()),
        account_label: None,
        account_active: None,
        source_health,
        detected_path,
        state: ProviderState::Unconfigured {
            hint: NonEmptyLabel::new(hint).unwrap_or_else(|_| static_label("Not configured")),
        },
        last_attempt: None,
        reset_tokens: None,
        quota_model: None,
        credit_balances: Vec::new(),
    }
}

/// Shared probe helper for zero-secret local-session adapters (Tier A).
#[must_use]
pub(crate) fn probe_local_only_with_cache(
    id: ProviderId,
    detected_path: Option<String>,
    hint: &str,
    clock: &dyn Clock,
    cache: &CacheLoad,
) -> ProviderSnapshot {
    if (detected_path.is_some() || matches!(cache, CacheLoad::Loaded(_)))
        && let Some(cached) = resolve_cache_fallback(id, cache, detected_path.as_deref(), clock)
    {
        return cached;
    }
    if let Some(path) = detected_path {
        let mut snap = make_unconfigured(id, SourceHealth::DetectedNoApi, Some(path), hint);
        snap.quota_model = Some(pace_core::QuotaModel::LocalSessionOnly);
        return snap;
    }
    make_unconfigured(id, SourceHealth::Missing, None, hint)
}

/// Builds a standardized `Degraded` snapshot.
#[must_use]
pub fn make_degraded(
    id: ProviderId,
    detected_path: Option<String>,
    reason: &str,
) -> ProviderSnapshot {
    let sanitized = sanitize_cli_diagnostic(reason);
    ProviderSnapshot {
        id,
        display_name: static_label(id.display_name()),
        short_code: static_label(id.short_code()),
        account_label: None,
        account_active: None,
        source_health: SourceHealth::ParseError,
        detected_path,
        state: ProviderState::Degraded {
            reason: NonEmptyLabel::new(&sanitized)
                .unwrap_or_else(|_| static_label("Telemetry error")),
        },
        last_attempt: None,
        reset_tokens: None,
        quota_model: None,
        credit_balances: Vec::new(),
    }
}

/// Converts a non-empty string slice into a [`NonEmptyLabel`] without panicking.
#[must_use]
pub fn static_label(text: &str) -> NonEmptyLabel {
    NonEmptyLabel::new(text).unwrap_or_else(|_| NonEmptyLabel::fallback())
}

pub(crate) fn strip_ansi_and_controls(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }
        if ch.is_control() {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

fn is_boundary_before(s: &str, idx: usize) -> bool {
    let Some(prefix) = s.get(..idx) else {
        return true;
    };
    prefix
        .chars()
        .next_back()
        .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
}

fn starts_with_ascii_ci(haystack: &str, needle: &str) -> bool {
    haystack
        .get(..needle.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(needle))
}

fn token_value_len(s: &str, stop_semicolon: bool) -> usize {
    let mut len = 0;
    for ch in s.chars() {
        if ch.is_whitespace()
            || matches!(ch, '"' | '\'' | ',' | '}' | ']' | ')' | '&')
            || (stop_semicolon && ch == ';')
        {
            break;
        }
        len += ch.len_utf8();
    }
    len
}

fn redact_until_quote(inner: &str, quote: char, out: &mut String) -> usize {
    out.push_str("[REDACTED]");
    inner.find(quote).map_or(inner.len(), |end| {
        out.push(quote);
        end + 1
    })
}

fn consume_auth_scheme(text: &str, out: &mut String) -> usize {
    for scheme in ["bearer ", "basic "] {
        if starts_with_ascii_ci(text, scheme)
            && let Some(head) = text.get(..scheme.len())
        {
            out.push_str(head);
            return scheme.len();
        }
    }
    0
}

fn try_redact_header(rest: &str, out: &mut String) -> Option<usize> {
    let headers = [
        ("authorization", false),
        ("proxy-authorization", false),
        ("x-api-key", false),
        ("x-goog-api-key", false),
        ("x-xai-api-key", false),
        ("set-cookie", true),
        ("cookie", true),
    ];
    for (name, is_cookie) in headers {
        if !starts_with_ascii_ci(rest, name) {
            continue;
        }
        let after_name = rest.get(name.len()..)?;
        if !after_name.starts_with(':') {
            continue;
        }
        let mut advance = name.len() + 1;
        out.push_str(rest.get(..advance)?);
        let mut after_colon = rest.get(advance..)?;
        if after_colon.starts_with(' ') {
            out.push(' ');
            advance += 1;
            after_colon = rest.get(advance..)?;
        }
        let open_quote = after_colon
            .chars()
            .next()
            .filter(|c| *c == '"' || *c == '\'');
        if let Some(quote) = open_quote {
            out.push(quote);
            advance += 1;
            if !is_cookie {
                advance += consume_auth_scheme(rest.get(advance..)?, out);
            }
            let consumed = redact_until_quote(rest.get(advance..)?, quote, out);
            return Some(advance + consumed);
        }
        if is_cookie {
            let stop_len = after_colon
                .find(['"', '}', ']'])
                .unwrap_or(after_colon.len());
            if stop_len > 0 {
                out.push_str("[REDACTED]");
                return Some(advance + stop_len);
            }
            return Some(advance);
        }
        advance += consume_auth_scheme(after_colon, out);
        after_colon = rest.get(advance..)?;
        let val_len = token_value_len(after_colon, true);
        if val_len > 0 {
            out.push_str("[REDACTED]");
            return Some(advance + val_len);
        }
        return Some(advance);
    }
    None
}

fn is_sensitive_key_name(key: &str) -> bool {
    let normalized = key.to_ascii_lowercase().replace('-', "_");
    matches!(normalized.as_str(), "passwd" | "jwt" | "key" | "auth")
        || normalized.ends_with("token")
        || normalized.ends_with("secret")
        || normalized.ends_with("password")
        || normalized.ends_with("api_key")
        || normalized.ends_with("apikey")
        || normalized.ends_with("cookie")
        || normalized.ends_with("authorization")
}

fn strip_quoted_assign(after_key: &str) -> Option<(&'static str, char, &str)> {
    for (sep, quote) in [
        ("\":\"", '"'),
        ("\": \"", '"'),
        ("':'", '\''),
        ("': '", '\''),
    ] {
        if let Some(rest) = after_key.strip_prefix(sep) {
            return Some((sep, quote, rest));
        }
    }
    None
}

fn try_redact_key_value(rest: &str, out: &mut String) -> Option<usize> {
    let key_len = rest
        .bytes()
        .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        .count();
    if key_len == 0 {
        return None;
    }
    let key = rest.get(..key_len)?;
    if !is_sensitive_key_name(key) {
        return None;
    }
    let after_key = rest.get(key_len..)?;
    if let Some(after_eq) = after_key.strip_prefix('=') {
        if let Some(quote) = after_eq.chars().next().filter(|c| *c == '"' || *c == '\'') {
            out.push_str(key);
            out.push('=');
            out.push(quote);
            let consumed = redact_until_quote(after_eq.get(1..).unwrap_or(""), quote, out);
            return Some(key_len + 2 + consumed);
        }
        let val_len = token_value_len(after_eq, true);
        if val_len > 0 {
            out.push_str(key);
            out.push_str("=[REDACTED]");
            return Some(key_len + 1 + val_len);
        }
        return None;
    }
    if let Some((sep, quote, val_rest)) = strip_quoted_assign(after_key) {
        out.push_str(key);
        out.push_str(sep);
        let consumed = redact_until_quote(val_rest, quote, out);
        return Some(key_len + sep.len() + consumed);
    }
    None
}

fn redact_prefixed_token(
    rest: &str,
    prefixes: &[(&str, usize, bool)],
    out: &mut String,
) -> Option<usize> {
    for &(prefix, min_len, allow_dot) in prefixes {
        if !rest.starts_with(prefix) {
            continue;
        }
        let mut cred_len = rest
            .bytes()
            .take_while(|b| {
                b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_' || (allow_dot && *b == b'.')
            })
            .count();
        if allow_dot {
            while cred_len > 0 && rest.as_bytes().get(cred_len - 1) == Some(&b'.') {
                cred_len -= 1;
            }
        }
        if cred_len >= min_len {
            out.push_str("[REDACTED]");
            return Some(cred_len);
        }
    }
    None
}

fn try_redact_credential_prefix(rest: &str, out: &mut String) -> Option<usize> {
    if starts_with_ascii_ci(rest, "bearer ") {
        let val_rest = rest.get(7..)?;
        let val_len = token_value_len(val_rest, true);
        if val_len > 0 {
            out.push_str(rest.get(..7)?);
            out.push_str("[REDACTED]");
            return Some(7 + val_len);
        }
    }
    if let Some(consumed) = redact_prefixed_token(
        rest,
        &[
            ("sk-", 11, false),
            ("xai-", 11, false),
            ("AIza", 16, false),
            ("ya29.", 16, true),
            ("ghp_", 16, false),
            ("gho_", 16, false),
            ("ghu_", 16, false),
            ("ghs_", 16, false),
            ("github_pat_", 16, false),
        ],
        out,
    ) {
        return Some(consumed);
    }
    if rest.starts_with("eyJ") {
        let mut jwt_len = rest
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            .count();
        while jwt_len > 0 && rest.as_bytes().get(jwt_len - 1) == Some(&b'.') {
            jwt_len -= 1;
        }
        let slice = rest.get(..jwt_len)?;
        if jwt_len >= 12 && (slice.contains('.') || jwt_len >= 19) {
            out.push_str("[REDACTED]");
            return Some(jwt_len);
        }
    }
    None
}

pub(crate) fn redact_secrets(collapsed: &str) -> String {
    let mut out = String::with_capacity(collapsed.len());
    let mut idx = 0;
    while idx < collapsed.len() {
        let Some(rest) = collapsed.get(idx..) else {
            break;
        };
        if is_boundary_before(collapsed, idx)
            && let Some(consumed) = try_redact_header(rest, &mut out)
                .or_else(|| try_redact_key_value(rest, &mut out))
                .or_else(|| try_redact_credential_prefix(rest, &mut out))
        {
            idx += consumed;
            continue;
        }
        let Some(ch) = rest.chars().next() else {
            break;
        };
        out.push(ch);
        idx += ch.len_utf8();
    }
    out
}

const AUTH_FAILURE_NEEDLES: &[&str] = &[
    "not signed in",
    "not logged in",
    "unauthenticated",
    "unauthorized",
    "login required",
    "sign in required",
    "auth required",
    "authentication required",
    "invalid api key",
    "invalid_api_key",
    "invalid token",
    "token expired",
    "expired token",
    "please log in",
    "please sign in",
    "http 401",
    "status 401",
    "http 403",
    "status 403",
    "forbidden",
];

// Explicit throttling phrases only so endpoint names like "rate limits" never trigger false positives.
const RATE_LIMIT_FAILURE_NEEDLES: &[&str] = &[
    "rate limited",
    "rate-limited",
    "rate_limited",
    "rate limit exceeded",
    "rate-limit exceeded",
    "rate_limit_exceeded",
    "rate limit reached",
    "rate-limit reached",
    "rate_limit_error",
    "secondary rate limit",
    "secondary-rate-limit",
    "secondary_rate_limit",
    "too many requests",
    "quota exceeded",
    "usage limit exceeded",
    "http 429",
    "status 429",
    "code 429",
    "429 too many",
    "resource_exhausted",
    "resource exhausted",
    "throttled",
];

/// Returns true when lowercased external error text indicates authentication or sign-in failure.
#[must_use]
pub(crate) fn is_auth_failure_text(lower: &str) -> bool {
    AUTH_FAILURE_NEEDLES
        .iter()
        .any(|needle| lower.contains(needle))
}

/// Returns true when lowercased external error text indicates explicit throttling or HTTP 429.
#[must_use]
pub(crate) fn is_rate_limit_failure_text(lower: &str) -> bool {
    RATE_LIMIT_FAILURE_NEEDLES
        .iter()
        .any(|needle| lower.contains(needle))
}

/// Maps a non-zero external CLI exit to a typed failure kind and allowlisted diagnostic so raw stderr never leaks.
#[must_use]
pub(crate) fn classify_cli_exit_failure(
    program: &str,
    exit_code: i32,
    stdout: &str,
    stderr: &str,
) -> (RefreshAttemptKind, String) {
    let combined = format!("{stdout}\n{stderr}").to_ascii_lowercase();
    let contains_any = |needles: &[&str]| needles.iter().any(|needle| combined.contains(needle));
    if is_rate_limit_failure_text(&combined) {
        return (
            RefreshAttemptKind::RateLimited,
            format!("`{program}` rate-limited (exit {exit_code})"),
        );
    }
    if is_auth_failure_text(&combined) {
        return (
            RefreshAttemptKind::AuthExpired,
            format!("`{program}` requires sign-in (exit {exit_code})"),
        );
    }
    if contains_any(&["timed out", "timeout", "deadline exceeded"]) {
        return (
            RefreshAttemptKind::TransientError,
            format!("`{program}` timed out (exit {exit_code})"),
        );
    }
    if contains_any(&[
        "network",
        "connection refused",
        "connection reset",
        "dns",
        "could not resolve",
        "unreachable",
        "econnrefused",
        "enotfound",
        "tls",
        "ssl",
        "socket hang up",
        "http 502",
        "http 503",
        "http 504",
    ]) {
        return (
            RefreshAttemptKind::TransientError,
            format!("`{program}` network error (exit {exit_code})"),
        );
    }
    (
        RefreshAttemptKind::TransientError,
        format!("`{program}` exited with status {exit_code}"),
    )
}

/// Strips ANSI escapes and control characters, collapses whitespace, redacts credentials, and bounds length to 160 chars.
#[must_use]
pub(crate) fn sanitize_cli_diagnostic(raw: &str) -> String {
    let stripped = strip_ansi_and_controls(raw);
    let collapsed = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
    let redacted = redact_secrets(&collapsed);
    let mut clipped = String::new();
    for ch in redacted.chars().take(160) {
        clipped.push(ch);
    }
    clipped
}

const MAX_RESET_TOKEN_ENTRIES: usize = 32;
pub(crate) const MAX_RESET_SCOPE_LABEL_CHARS: usize = 48;
pub(crate) const MAX_RESET_REDEEM_HINT_CHARS: usize = 120;
const MAX_UNIX_EPOCH_SECS: f64 = 253_402_300_799.0;

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub(crate) enum RawTimestamp {
    Number(f64),
    Iso(String),
}

fn parse_raw_timestamp_secs(raw: Option<&RawTimestamp>) -> Option<u64> {
    match raw? {
        RawTimestamp::Number(val) => {
            if !val.is_finite() || *val <= 0.0 {
                return None;
            }
            let secs = if *val >= 100_000_000_000.0 {
                *val / 1_000.0
            } else {
                *val
            };
            if !(1.0..=MAX_UNIX_EPOCH_SECS).contains(&secs) {
                return None;
            }
            let floored = secs.floor();
            format!("{floored:.0}").parse::<u64>().ok()
        }
        RawTimestamp::Iso(iso) => parse_rfc3339_unix(iso.trim()).filter(|&ts| ts > 0),
    }
}

fn u64_to_u16_sat(val: u64) -> u16 {
    u16::try_from(val.min(u64::from(u16::MAX))).unwrap_or(u16::MAX)
}

/// Raw Claude `cedar_ember` reset-token payload (opaque IDs intentionally omitted).
#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawClaudeCedarEmber {
    #[serde(default)]
    pub(crate) eligible: Option<bool>,
    #[serde(default)]
    pub(crate) resets_left_total: Option<u64>,
    #[serde(default)]
    pub(crate) cooldown_until: Option<RawTimestamp>,
    #[serde(default)]
    pub(crate) grants: Vec<RawCedarEmberGrant>,
}

/// Raw Claude `cedar_ember` grant entry (never stores `id` or `next_grant_id`).
#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawCedarEmberGrant {
    #[serde(default)]
    pub(crate) label: Option<String>,
    #[serde(default)]
    pub(crate) resets_left: Option<u64>,
    #[serde(default)]
    pub(crate) starts_at: Option<RawTimestamp>,
    #[serde(default)]
    pub(crate) ends_at: Option<RawTimestamp>,
    #[serde(default)]
    pub(crate) clears: Vec<String>,
    #[serde(default)]
    pub(crate) paused: Option<bool>,
    #[serde(default)]
    pub(crate) usable_now: Option<bool>,
    #[serde(default)]
    pub(crate) use_requires_limit: Option<bool>,
}

struct ActiveGrant<'a> {
    raw: &'a RawCedarEmberGrant,
    resets_left: u64,
    ends_at: Option<u64>,
}

fn format_claude_clears_scope(active: &[ActiveGrant<'_>]) -> Option<NonEmptyLabel> {
    const ORDER: [(&str, &str); 4] = [
        ("five_hour", "5h"),
        ("seven_day", "7d"),
        ("seven_day_sonnet", "Sonnet"),
        ("seven_day_opus", "Opus"),
    ];
    let mut parts = Vec::new();
    for (key, short) in ORDER {
        if active
            .iter()
            .any(|g| g.raw.clears.iter().any(|c| c.trim() == key))
        {
            parts.push(short);
        }
    }
    if !parts.is_empty() {
        return NonEmptyLabel::new(parts.join(" & ")).ok();
    }
    active
        .iter()
        .find_map(|g| {
            g.raw
                .label
                .as_deref()
                .and_then(|s| sanitize_telemetry_text(s, MAX_RESET_SCOPE_LABEL_CHARS))
        })
        .and_then(|s| NonEmptyLabel::new(s).ok())
}

/// Parses a Claude `cedar_ember` response into a non-secret [`ResetTokensSummary`].
#[must_use]
pub(crate) fn parse_claude_cedar_ember(
    raw: &RawClaudeCedarEmber,
    now_secs: u64,
) -> Option<ResetTokensSummary> {
    if raw.eligible == Some(false) {
        return None;
    }
    let cooldown_active =
        parse_raw_timestamp_secs(raw.cooldown_until.as_ref()).is_some_and(|ts| ts > now_secs);

    let (available_count, usable_now, requires_limit, earliest_expires_at_unix_secs, scope_label) =
        if raw.grants.is_empty() {
            let count = u64_to_u16_sat(raw.resets_left_total.unwrap_or(0));
            if count == 0 {
                return None;
            }
            (count, !cooldown_active, false, None, None)
        } else {
            let mut active = Vec::new();
            for grant in raw.grants.iter().take(MAX_RESET_TOKEN_ENTRIES) {
                let left = grant.resets_left.unwrap_or(0);
                if left == 0 || grant.paused == Some(true) {
                    continue;
                }
                let starts_at = parse_raw_timestamp_secs(grant.starts_at.as_ref());
                if starts_at.is_some_and(|s| s > now_secs) {
                    continue;
                }
                let ends_at = parse_raw_timestamp_secs(grant.ends_at.as_ref());
                if ends_at.is_some_and(|e| e <= now_secs) {
                    continue;
                }
                active.push(ActiveGrant {
                    raw: grant,
                    resets_left: left,
                    ends_at,
                });
            }
            let total_left = active
                .iter()
                .fold(0_u64, |acc, g| acc.saturating_add(g.resets_left));
            let count = u64_to_u16_sat(total_left);
            if count == 0 {
                return None;
            }
            let any_usable_now = !cooldown_active
                && active.iter().any(|g| {
                    g.raw
                        .usable_now
                        .unwrap_or_else(|| !g.raw.use_requires_limit.unwrap_or(false))
                });
            let any_requires_limit = !any_usable_now
                && !cooldown_active
                && active
                    .iter()
                    .any(|g| g.raw.use_requires_limit == Some(true));
            let earliest_exp = active.iter().filter_map(|g| g.ends_at).min();
            let scope = format_claude_clears_scope(&active);
            (
                count,
                any_usable_now,
                any_requires_limit,
                earliest_exp,
                scope,
            )
        };

    let summary = ResetTokensSummary {
        available_count,
        usable_now,
        requires_limit,
        earliest_expires_at_unix_secs,
        scope_label,
        redeem_hint: Some(static_label(
            "Redeem in Claude Settings → Usage or /limit-reset",
        )),
    };
    summary.is_active_at(now_secs).then_some(summary)
}

/// Raw `ChatGPT` / Codex `rateLimitResetCredits` payload (opaque IDs intentionally omitted).
#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawCodexResetCredits {
    #[serde(default, alias = "availableCount")]
    pub(crate) available_count: Option<u64>,
    #[serde(default)]
    pub(crate) credits: Option<Vec<RawCodexResetCredit>>,
}

/// Raw `ChatGPT` / Codex credit entry (never stores `id`).
#[derive(Debug, Default, Deserialize)]
pub(crate) struct RawCodexResetCredit {
    #[serde(default)]
    pub(crate) status: Option<String>,
    #[serde(default, alias = "resetType")]
    pub(crate) reset_type: Option<String>,
    #[serde(default, alias = "expiresAt")]
    pub(crate) expires_at: Option<RawTimestamp>,
    #[serde(default)]
    pub(crate) title: Option<String>,
}

/// Parses a `ChatGPT` / Codex `rateLimitResetCredits` payload into a non-secret [`ResetTokensSummary`].
#[must_use]
pub(crate) fn parse_codex_reset_credits(
    raw: &RawCodexResetCredits,
    now_secs: u64,
) -> Option<ResetTokensSummary> {
    let raw_count = raw.available_count.unwrap_or(0);
    if raw_count == 0 {
        return None;
    }

    let (effective_count, earliest_expires_at_unix_secs, scope_label) = match &raw.credits {
        Some(rows) if !rows.is_empty() => {
            let bounded = &rows[..rows.len().min(MAX_RESET_TOKEN_ENTRIES)];
            let mut live_rows = Vec::new();
            for row in bounded {
                let is_available = row
                    .status
                    .as_deref()
                    .is_none_or(|s| s.trim().eq_ignore_ascii_case("available"));
                let exp = parse_raw_timestamp_secs(row.expires_at.as_ref());
                let not_expired = exp.is_none_or(|ts| ts > now_secs);
                if is_available && not_expired {
                    live_rows.push((row, exp));
                }
            }
            let live_count = u64::try_from(live_rows.len()).unwrap_or(u64::MAX);
            let bounded_len = u64::try_from(bounded.len()).unwrap_or(u64::MAX);
            let inactive_count = bounded_len.saturating_sub(live_count);
            let effective = if bounded_len >= raw_count {
                live_count
            } else {
                raw_count.saturating_sub(inactive_count).max(live_count)
            };
            if effective == 0 {
                return None;
            }
            let earliest_exp = live_rows.iter().filter_map(|(_, exp)| *exp).min();
            let scope = live_rows
                .iter()
                .find_map(|(row, _)| {
                    row.title
                        .as_deref()
                        .and_then(|s| sanitize_telemetry_text(s, MAX_RESET_SCOPE_LABEL_CHARS))
                })
                .and_then(|s| NonEmptyLabel::new(s).ok())
                .or_else(|| {
                    if live_rows.iter().any(|(row, _)| {
                        row.reset_type.as_deref().is_some_and(|t| {
                            let lower = t.trim().to_ascii_lowercase();
                            lower == "codexratelimits" || lower == "codex_rate_limits"
                        })
                    }) {
                        Some(static_label("Codex limits"))
                    } else if live_rows.iter().any(|(row, _)| {
                        row.reset_type
                            .as_deref()
                            .is_some_and(|t| !t.trim().is_empty())
                    }) {
                        Some(static_label("Usage limits"))
                    } else {
                        Some(static_label("Codex limits"))
                    }
                });
            (u64_to_u16_sat(effective), earliest_exp, scope)
        }
        _ => (
            u64_to_u16_sat(raw_count),
            None,
            Some(static_label("Codex limits")),
        ),
    };

    if effective_count == 0 {
        return None;
    }

    let summary = ResetTokensSummary {
        available_count: effective_count,
        usable_now: true,
        requires_limit: false,
        earliest_expires_at_unix_secs,
        scope_label,
        redeem_hint: Some(static_label("Redeem in ChatGPT Settings → Usage or /usage")),
    };
    summary.is_active_at(now_secs).then_some(summary)
}

fn parse_json_timestamp(val: Option<&serde_json::Value>) -> Option<RawTimestamp> {
    let val = val?;
    val.as_f64().map_or_else(
        || {
            val.as_str()
                .map(|s| RawTimestamp::Iso(s.to_owned()))
                .or_else(|| {
                    let secs = val.as_object()?.get("seconds")?;
                    secs.as_f64().map(RawTimestamp::Number).or_else(|| {
                        secs.as_str()
                            .and_then(|s| s.trim().parse::<f64>().ok())
                            .map(RawTimestamp::Number)
                    })
                })
        },
        |num| Some(RawTimestamp::Number(num)),
    )
}

fn json_first_u64(obj: &serde_json::Map<String, serde_json::Value>, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .find_map(|k| obj.get(*k).and_then(serde_json::Value::as_u64))
}

fn json_first_bool(
    obj: &serde_json::Map<String, serde_json::Value>,
    keys: &[&str],
) -> Option<bool> {
    keys.iter()
        .find_map(|k| obj.get(*k).and_then(serde_json::Value::as_bool))
}

fn json_first_ts(obj: &serde_json::Map<String, serde_json::Value>, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .find_map(|k| parse_raw_timestamp_secs(parse_json_timestamp(obj.get(*k)).as_ref()))
}

fn json_first_label(
    obj: &serde_json::Map<String, serde_json::Value>,
    keys: &[&str],
) -> Option<NonEmptyLabel> {
    keys.iter()
        .find_map(|k| obj.get(*k).and_then(serde_json::Value::as_str))
        .and_then(|s| sanitize_telemetry_text(s, MAX_RESET_SCOPE_LABEL_CHARS))
        .and_then(|s| NonEmptyLabel::new(s).ok())
}

fn google_ineligible_kind(val: Option<&serde_json::Value>) -> (bool, bool) {
    match val {
        Some(serde_json::Value::String(s)) => {
            let upper = s.trim().to_ascii_uppercase();
            (
                upper.contains("PLAN_MANAGER_ONLY"),
                upper.contains("USAGE_BELOW_THRESHOLD"),
            )
        }
        Some(serde_json::Value::Number(n)) => {
            let code = n.as_u64();
            (code == Some(2), code == Some(1))
        }
        _ => (false, false),
    }
}

fn parse_google_banked_resets_array(
    items: &[serde_json::Value],
    now_secs: u64,
) -> Option<ResetTokensSummary> {
    let mut total_count = 0_u64;
    let mut any_usable = false;
    let mut any_requires_limit = false;
    let mut earliest_exp: Option<u64> = None;
    let mut scope_label: Option<NonEmptyLabel> = None;

    for item in items.iter().take(MAX_RESET_TOKEN_ENTRIES) {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let count =
            json_first_u64(obj, &["remaining_count", "remainingCount", "count"]).unwrap_or(1);
        if count == 0 {
            continue;
        }
        let exp = json_first_ts(
            obj,
            &["expire_time", "expireTime", "expires_at", "expiresAt"],
        );
        if exp.is_some_and(|ts| ts <= now_secs) {
            continue;
        }
        let claimable = obj.get("claimable").and_then(serde_json::Value::as_bool);
        let (plan_manager_only, below_threshold) = google_ineligible_kind(
            obj.get("ineligible_reason")
                .or_else(|| obj.get("ineligibleReason")),
        );
        if plan_manager_only && claimable != Some(true) {
            continue;
        }
        total_count = total_count.saturating_add(count);
        let item_usable = claimable.unwrap_or(!below_threshold);
        if item_usable {
            any_usable = true;
        } else if below_threshold || claimable == Some(false) {
            any_requires_limit = true;
        }
        if let Some(ts) = exp {
            earliest_exp = Some(earliest_exp.map_or(ts, |cur| cur.min(ts)));
        }
        if scope_label.is_none() {
            scope_label = json_first_label(obj, &["display_label", "displayLabel", "label"]);
        }
    }

    let available_count = u64_to_u16_sat(total_count);
    if available_count == 0 {
        return None;
    }
    let summary = ResetTokensSummary {
        available_count,
        usable_now: any_usable,
        requires_limit: !any_usable && any_requires_limit,
        earliest_expires_at_unix_secs: earliest_exp,
        scope_label,
        redeem_hint: Some(static_label("Redeem in Antigravity /usage")),
    };
    summary.is_active_at(now_secs).then_some(summary)
}

/// Leniently parses Google AI Ultra / Antigravity `banked_resets` (`QuotaSummary.banked_resets`
/// or `statusLineBankedResets`) into a non-secret [`ResetTokensSummary`], omitting `reset_id`.
#[must_use]
pub(crate) fn parse_google_banked_resets_value(
    val: &serde_json::Value,
    now_secs: u64,
) -> Option<ResetTokensSummary> {
    if let Some(items) = val.as_array() {
        return parse_google_banked_resets_array(items, now_secs);
    }
    let obj = val.as_object()?;
    if let Some(items) = ["banked_resets", "bankedResets", "resets"]
        .iter()
        .find_map(|k| obj.get(*k).and_then(serde_json::Value::as_array))
    {
        return parse_google_banked_resets_array(items, now_secs);
    }
    let count = json_first_u64(
        obj,
        &[
            "total_remaining",
            "totalRemaining",
            "available_count",
            "availableCount",
            "count",
        ],
    )?;
    if count == 0 {
        return None;
    }
    let usable_now = json_first_u64(obj, &["claimable_count", "claimableCount"]).map_or_else(
        || json_first_bool(obj, &["usable_now", "usableNow", "claimable"]).unwrap_or(true),
        |c| c > 0,
    );
    let summary = ResetTokensSummary {
        available_count: u64_to_u16_sat(count),
        usable_now,
        requires_limit: !usable_now,
        earliest_expires_at_unix_secs: json_first_ts(
            obj,
            &["expire_time", "expireTime", "expires_at", "expiresAt"],
        ),
        scope_label: json_first_label(obj, &["display_label", "displayLabel", "label"]),
        redeem_hint: Some(static_label("Redeem in Antigravity /usage")),
    };
    summary.is_active_at(now_secs).then_some(summary)
}

fn is_grok_reset_inactive_status(status: Option<&str>) -> bool {
    status.is_some_and(|raw| {
        matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "redeemed" | "used" | "consumed" | "expired" | "claimed" | "unavailable" | "paused"
        )
    })
}

fn parse_grok_reset_tokens_array(
    items: &[serde_json::Value],
    now_secs: u64,
) -> Option<ResetTokensSummary> {
    let mut total_count = 0_u64;
    let mut any_usable = false;
    let mut any_requires_limit = false;
    let mut earliest_exp: Option<u64> = None;
    let mut scope_label: Option<NonEmptyLabel> = None;

    for item in items.iter().take(MAX_RESET_TOKEN_ENTRIES) {
        let Some(obj) = item.as_object() else {
            continue;
        };
        if obj.get("paused").and_then(serde_json::Value::as_bool) == Some(true)
            || is_grok_reset_inactive_status(obj.get("status").and_then(serde_json::Value::as_str))
        {
            continue;
        }
        let count = json_first_u64(
            obj,
            &["remaining_count", "remainingCount", "resets_left", "count"],
        )
        .unwrap_or(1);
        if count == 0 {
            continue;
        }
        let exp = json_first_ts(
            obj,
            &["expires_at", "expiresAt", "expire_time", "expireTime"],
        );
        if exp.is_some_and(|ts| ts <= now_secs) {
            continue;
        }
        total_count = total_count.saturating_add(count);
        let req_limit = json_first_bool(
            obj,
            &["requires_limit", "requiresLimit", "use_requires_limit"],
        )
        .unwrap_or(false);
        let item_usable =
            json_first_bool(obj, &["usable_now", "usableNow", "claimable"]).unwrap_or(!req_limit);
        if item_usable {
            any_usable = true;
        } else if req_limit {
            any_requires_limit = true;
        }
        if let Some(ts) = exp {
            earliest_exp = Some(earliest_exp.map_or(ts, |cur| cur.min(ts)));
        }
        if scope_label.is_none() {
            scope_label =
                json_first_label(obj, &["label", "title", "display_label", "displayLabel"]);
        }
    }

    let available_count = u64_to_u16_sat(total_count);
    if available_count == 0 {
        return None;
    }
    let summary = ResetTokensSummary {
        available_count,
        usable_now: any_usable,
        requires_limit: !any_usable && any_requires_limit,
        earliest_expires_at_unix_secs: earliest_exp,
        scope_label,
        redeem_hint: Some(static_label("Redeem in Grok Settings → Usage")),
    };
    summary.is_active_at(now_secs).then_some(summary)
}

/// Leniently parses optional Grok reset-token JSON payloads into a non-secret [`ResetTokensSummary`],
/// ignoring opaque IDs (`id`, `token_id`, `reset_id`).
#[must_use]
pub(crate) fn parse_grok_reset_tokens_value(
    val: &serde_json::Value,
    now_secs: u64,
) -> Option<ResetTokensSummary> {
    if let Some(count) = val.as_u64() {
        return (count > 0).then(|| ResetTokensSummary {
            available_count: u64_to_u16_sat(count),
            usable_now: true,
            requires_limit: false,
            earliest_expires_at_unix_secs: None,
            scope_label: None,
            redeem_hint: Some(static_label("Redeem in Grok Settings → Usage")),
        });
    }
    if let Some(items) = val.as_array() {
        return parse_grok_reset_tokens_array(items, now_secs);
    }
    let obj = val.as_object()?;
    if let Some(items) = ["tokens", "credits", "grants", "resets"]
        .iter()
        .find_map(|k| obj.get(*k).and_then(serde_json::Value::as_array))
    {
        return parse_grok_reset_tokens_array(items, now_secs);
    }
    let count = json_first_u64(
        obj,
        &[
            "available_count",
            "availableCount",
            "remaining_count",
            "remainingCount",
            "total_remaining",
            "resets_left_total",
            "count",
        ],
    )?;
    if count == 0 {
        return None;
    }
    let req_limit = json_first_bool(
        obj,
        &["requires_limit", "requiresLimit", "use_requires_limit"],
    )
    .unwrap_or(false);
    let usable_now =
        json_first_bool(obj, &["usable_now", "usableNow", "claimable"]).unwrap_or(!req_limit);
    let summary = ResetTokensSummary {
        available_count: u64_to_u16_sat(count),
        usable_now,
        requires_limit: !usable_now && req_limit,
        earliest_expires_at_unix_secs: json_first_ts(
            obj,
            &["expires_at", "expiresAt", "expire_time", "expireTime"],
        ),
        scope_label: json_first_label(obj, &["label", "title", "display_label", "displayLabel"]),
        redeem_hint: Some(static_label("Redeem in Grok Settings → Usage")),
    };
    summary.is_active_at(now_secs).then_some(summary)
}

/// Leniently parses an untyped JSON `cedar_ember` field into a non-secret [`ResetTokensSummary`],
/// ignoring malformed optional fields or `"grants": null` so main quota windows never fail.
#[must_use]
pub(crate) fn parse_claude_cedar_ember_value(
    val: &serde_json::Value,
    now_secs: u64,
) -> Option<ResetTokensSummary> {
    let obj = val.as_object()?;
    let grants = obj
        .get("grants")
        .and_then(serde_json::Value::as_array)
        .map_or_default(|items| {
            items
                .iter()
                .take(MAX_RESET_TOKEN_ENTRIES)
                .filter_map(|item| {
                    let g = item.as_object()?;
                    let clears = g
                        .get("clears")
                        .and_then(serde_json::Value::as_array)
                        .map_or_default(|arr| {
                            arr.iter()
                                .filter_map(serde_json::Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        });
                    Some(RawCedarEmberGrant {
                        label: g
                            .get("label")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned),
                        resets_left: g.get("resets_left").and_then(serde_json::Value::as_u64),
                        starts_at: parse_json_timestamp(g.get("starts_at")),
                        ends_at: parse_json_timestamp(g.get("ends_at")),
                        clears,
                        paused: g.get("paused").and_then(serde_json::Value::as_bool),
                        usable_now: g.get("usable_now").and_then(serde_json::Value::as_bool),
                        use_requires_limit: g
                            .get("use_requires_limit")
                            .and_then(serde_json::Value::as_bool),
                    })
                })
                .collect()
        });
    let raw = RawClaudeCedarEmber {
        eligible: obj.get("eligible").and_then(serde_json::Value::as_bool),
        resets_left_total: obj
            .get("resets_left_total")
            .and_then(serde_json::Value::as_u64),
        cooldown_until: parse_json_timestamp(obj.get("cooldown_until")),
        grants,
    };
    parse_claude_cedar_ember(&raw, now_secs)
}

/// Leniently parses an untyped JSON `rateLimitResetCredits` field into a non-secret [`ResetTokensSummary`],
/// ignoring malformed optional fields or `"credits": null` so main quota windows never fail.
#[must_use]
pub(crate) fn parse_codex_reset_credits_value(
    val: &serde_json::Value,
    now_secs: u64,
) -> Option<ResetTokensSummary> {
    let obj = val.as_object()?;
    let available_count = obj
        .get("available_count")
        .or_else(|| obj.get("availableCount"))
        .and_then(serde_json::Value::as_u64);
    let credits = obj
        .get("credits")
        .and_then(serde_json::Value::as_array)
        .map(|items| {
            items
                .iter()
                .take(MAX_RESET_TOKEN_ENTRIES)
                .filter_map(|item| {
                    let c = item.as_object()?;
                    Some(RawCodexResetCredit {
                        status: c
                            .get("status")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned),
                        reset_type: c
                            .get("reset_type")
                            .or_else(|| c.get("resetType"))
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned),
                        expires_at: parse_json_timestamp(
                            c.get("expires_at").or_else(|| c.get("expiresAt")),
                        ),
                        title: c
                            .get("title")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned),
                    })
                })
                .collect()
        });
    let raw = RawCodexResetCredits {
        available_count,
        credits,
    };
    parse_codex_reset_credits(&raw, now_secs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pace_core::{VirtualClock, build_dashboard};

    #[test]
    fn snapshot_from_cache_preserves_resets_at_iso_observation_id_across_refresh()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000;
        let reset_at = 1_766_296_000;
        let entry = CachedProviderEntry {
            plan_label: "OpenCode Go".to_owned(),
            account_label: Some("Personal".to_owned()),
            observed_at_unix: Some(now),
            windows: vec![CachedWindow {
                kind: WindowKind::Monthly,
                pool_label: None,
                used_ratio: 0.65,
                elapsed_ratio: None,
                resets_at_unix: None,
                resets_at_iso: Some("2025-12-21T05:46:40Z".to_owned()),
                window_secs: Some(WindowDuration::MONTHLY_30D.as_secs()),
                cost_usd: None,
                budget_usd: None,
            }],
            sparkline: Vec::new(),
            top_attribution: None,
            reset_tokens: None,
            accounts: Vec::new(),
        };

        let s1 = build_dashboard(
            now,
            vec![snapshot_from_cache(
                ProviderId::OpenCodeGo,
                &entry,
                None,
                None,
                &VirtualClock::new(now),
            )],
        );
        let s2 = build_dashboard(
            now + 4,
            vec![snapshot_from_cache(
                ProviderId::OpenCodeGo,
                &entry,
                None,
                None,
                &VirtualClock::new(now + 4),
            )],
        );
        let b1 = s1.bottleneck.as_ref().ok_or("missing b1")?;
        let b2 = s2.bottleneck.as_ref().ok_or("missing b2")?;
        assert_eq!(b1.resets_at_unix_secs, Some(reset_at));
        assert_eq!(b2.resets_at_unix_secs, Some(reset_at));
        assert_eq!(b1.observation_id, b2.observation_id);
        Ok(())
    }

    #[test]
    fn snapshot_from_cache_uses_only_cached_attribution() -> Result<(), Box<dyn std::error::Error>>
    {
        let now = 1_765_000_000;
        let work_entry_empty = CachedProviderEntry {
            plan_label: "Claude Team".to_owned(),
            account_label: Some("Work".to_owned()),
            observed_at_unix: Some(now),
            windows: vec![CachedWindow {
                kind: WindowKind::Rolling5h,
                pool_label: None,
                used_ratio: 0.45,
                elapsed_ratio: Some(0.5),
                resets_at_unix: None,
                resets_at_iso: None,
                window_secs: None,
                cost_usd: None,
                budget_usd: None,
            }],
            sparkline: Vec::new(),
            top_attribution: None,
            reset_tokens: None,
            accounts: Vec::new(),
        };
        let snap_empty = snapshot_from_cache(
            ProviderId::ClaudePro,
            &work_entry_empty,
            None,
            None,
            &VirtualClock::new(now),
        );
        let ProviderState::Active {
            top_attribution: empty_attr,
            ..
        } = snap_empty.state
        else {
            return Err("expected Active snapshot".into());
        };
        assert!(empty_attr.is_none());

        let work_entry_with_attr = CachedProviderEntry {
            top_attribution: Some(CachedAttribution {
                top_project: "work-repo".to_owned(),
                top_model: "claude-opus-4-6".to_owned(),
                cache_hit_ratio: Some(0.5),
            }),
            ..work_entry_empty
        };
        let snap_preserved = snapshot_from_cache(
            ProviderId::ClaudePro,
            &work_entry_with_attr,
            None,
            None,
            &VirtualClock::new(now),
        );
        let ProviderState::Active {
            top_attribution: preserved_attr,
            ..
        } = snap_preserved.state
        else {
            return Err("expected Active snapshot".into());
        };
        assert_eq!(
            preserved_attr.as_ref().map(|a| a.top_project.as_str()),
            Some("work-repo")
        );

        let oversized_entry = CachedProviderEntry {
            account_label: Some("w".repeat(70)),
            ..work_entry_with_attr
        };
        let snap_oversized = snapshot_from_cache(
            ProviderId::ClaudePro,
            &oversized_entry,
            None,
            None,
            &VirtualClock::new(now),
        );
        assert!(snap_oversized.account_label.is_none());
        Ok(())
    }

    #[test]
    fn snapshot_from_cache_clears_expired_spend() -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000;
        // Pre-reset observation whose reset passed must degrade rather than fabricate 0% idle.
        let pre_reset_entry = CachedProviderEntry {
            plan_label: "OpenCode Go".to_owned(),
            account_label: None,
            observed_at_unix: Some(now - 86_400),
            windows: vec![CachedWindow {
                kind: WindowKind::Monthly,
                pool_label: None,
                used_ratio: 0.90,
                elapsed_ratio: Some(0.99),
                resets_at_unix: None,
                resets_at_iso: None,
                window_secs: Some(WindowDuration::MONTHLY_30D.as_secs()),
                cost_usd: Some(9.0),
                budget_usd: Some(10.0),
            }],
            sparkline: Vec::new(),
            top_attribution: None,
            reset_tokens: None,
            accounts: Vec::new(),
        };
        let pre_snap = snapshot_from_cache(
            ProviderId::OpenCodeGo,
            &pre_reset_entry,
            None,
            None,
            &VirtualClock::new(now),
        );
        assert!(matches!(pre_snap.state, ProviderState::Degraded { .. }));
        assert_eq!(
            pre_snap.last_attempt.as_ref().map(|a| a.kind),
            Some(RefreshAttemptKind::Stale)
        );

        // Post-reset observation (`observed_at >= resets_at`) resolves to 0% and clears stale spend.
        let post_reset_entry = CachedProviderEntry {
            observed_at_unix: Some(now - 60),
            windows: vec![CachedWindow {
                kind: WindowKind::Monthly,
                pool_label: None,
                used_ratio: 0.90,
                elapsed_ratio: None,
                resets_at_unix: Some(now - 120),
                resets_at_iso: None,
                window_secs: Some(WindowDuration::MONTHLY_30D.as_secs()),
                cost_usd: Some(9.0),
                budget_usd: Some(10.0),
            }],
            ..pre_reset_entry
        };
        let snap = snapshot_from_cache(
            ProviderId::OpenCodeGo,
            &post_reset_entry,
            None,
            None,
            &VirtualClock::new(now),
        );
        let ProviderState::Active { windows, .. } = snap.state else {
            return Err("expected Active snapshot".into());
        };
        assert_eq!(windows[0].used, Ratio::ZERO);
        assert!(windows[0].elapsed.is_none());
        assert!(windows[0].cost_usd.is_none());
        assert!(windows[0].budget_usd.is_some());
        Ok(())
    }

    #[test]
    fn snapshot_from_cache_elapsed_only_anchors_reset_and_advances_across_refresh()
    -> Result<(), Box<dyn std::error::Error>> {
        let obs_ts = 1_765_000_000;
        let expected_reset = obs_ts + 9_000;
        let entry = CachedProviderEntry {
            plan_label: "Claude Pro".to_owned(),
            account_label: Some("Personal".to_owned()),
            observed_at_unix: Some(obs_ts),
            windows: vec![CachedWindow {
                kind: WindowKind::Rolling5h,
                pool_label: None,
                used_ratio: 0.72,
                elapsed_ratio: Some(0.5),
                resets_at_unix: None,
                resets_at_iso: None,
                window_secs: None,
                cost_usd: None,
                budget_usd: None,
            }],
            sparkline: Vec::new(),
            top_attribution: None,
            reset_tokens: None,
            accounts: Vec::new(),
        };

        let s1 = build_dashboard(
            obs_ts,
            vec![snapshot_from_cache(
                ProviderId::ClaudePro,
                &entry,
                None,
                None,
                &VirtualClock::new(obs_ts),
            )],
        );
        let s2 = build_dashboard(
            obs_ts + 60,
            vec![snapshot_from_cache(
                ProviderId::ClaudePro,
                &entry,
                None,
                None,
                &VirtualClock::new(obs_ts + 60),
            )],
        );
        let s3 = build_dashboard(
            obs_ts + 90,
            vec![snapshot_from_cache(
                ProviderId::ClaudePro,
                &entry,
                None,
                None,
                &VirtualClock::new(obs_ts + 90),
            )],
        );
        let b1 = s1.bottleneck.as_ref().ok_or("missing b1")?;
        let b2 = s2.bottleneck.as_ref().ok_or("missing b2")?;
        let b3 = s3.bottleneck.as_ref().ok_or("missing b3")?;
        assert_eq!(b1.resets_at_unix_secs, Some(expected_reset));
        assert_eq!(b2.resets_at_unix_secs, Some(expected_reset));
        assert_eq!(b3.resets_at_unix_secs, Some(expected_reset));
        assert_eq!(b1.observation_id, b2.observation_id);
        assert_eq!(b1.observation_id, b3.observation_id);
        assert_eq!(b1.resets_in_secs, Some(9_000));
        // Ratio::from_parts(9_060, 18_000) truncates to 503_333 ppm, yielding 8_941s remaining.
        assert_eq!(b2.resets_in_secs, Some(8_941));
        assert_eq!(b3.resets_in_secs, Some(8_910));
        Ok(())
    }

    #[test]
    fn sanitize_cli_diagnostic_redacts_provider_headers_query_keys_and_prefixes() {
        let samples = [
            (
                "x-goog-api-key: AIzaSyTestKey1234567890abcdef",
                "AIzaSyTestKey1234567890abcdef",
            ),
            (
                "x-xai-api-key: xai-TestHeaderKey1234567890",
                "xai-TestHeaderKey1234567890",
            ),
            (
                "GET https://example.test/v1?key=AIzaSyQueryKey1234567890&ok=1",
                "AIzaSyQueryKey1234567890",
            ),
            (
                "key xai-TestSecretKey1234567890 failed",
                "xai-TestSecretKey1234567890",
            ),
            (
                "oauth ya29.a0AfB_test_oauth_token_1234 rejected",
                "ya29.a0AfB_test_oauth_token_1234",
            ),
            (
                "auth ghp_TestGitHubToken1234567890",
                "ghp_TestGitHubToken1234567890",
            ),
            (
                "pat github_pat_TestFineGrained1234567890",
                "github_pat_TestFineGrained1234567890",
            ),
        ];
        for (raw, secret) in samples {
            let cleaned = sanitize_cli_diagnostic(raw);
            assert!(!cleaned.contains(secret), "{cleaned}");
            assert!(cleaned.contains("[REDACTED]"), "{cleaned}");
        }
        assert_eq!(
            classify_cli_exit_failure(
                "agy usage --json",
                1,
                "",
                "x-goog-api-key: AIzaSyTestKey1234567890abcdef unauthorized",
            ),
            (
                RefreshAttemptKind::AuthExpired,
                "`agy usage --json` requires sign-in (exit 1)".to_owned(),
            )
        );
        assert_eq!(
            classify_cli_exit_failure(
                "grok usage --json",
                2,
                "",
                "xai-TestSecretKey1234567890 HTTP 429 too many requests",
            ),
            (
                RefreshAttemptKind::RateLimited,
                "`grok usage --json` rate-limited (exit 2)".to_owned(),
            )
        );
        assert_eq!(
            classify_cli_exit_failure(
                "grok usage --json",
                3,
                "",
                "xai-TestSecretKey1234567890 connection refused",
            ),
            (
                RefreshAttemptKind::TransientError,
                "`grok usage --json` network error (exit 3)".to_owned(),
            )
        );
        assert_eq!(
            classify_cli_exit_failure(
                "agy usage --json",
                124,
                "",
                "AIzaSyTestKey1234567890abcdef request timed out after 5s",
            ),
            (
                RefreshAttemptKind::TransientError,
                "`agy usage --json` timed out (exit 124)".to_owned(),
            )
        );
        assert_eq!(
            classify_cli_exit_failure(
                "grok usage --json",
                4,
                "",
                "ya29.a0AfB_test_oauth_token_1234"
            ),
            (
                RefreshAttemptKind::TransientError,
                "`grok usage --json` exited with status 4".to_owned(),
            )
        );
    }

    #[test]
    fn classify_cli_exit_failure_requires_throttling_not_endpoint_name() {
        assert_eq!(
            classify_cli_exit_failure(
                "codex app-server",
                1,
                "",
                "failed to fetch rate limits: connection refused",
            ),
            (
                RefreshAttemptKind::TransientError,
                "`codex app-server` network error (exit 1)".to_owned(),
            )
        );
        assert_eq!(
            classify_cli_exit_failure(
                "codex app-server",
                1,
                "",
                "failed to fetch rate limits: rate_limit_exceeded",
            ),
            (
                RefreshAttemptKind::RateLimited,
                "`codex app-server` rate-limited (exit 1)".to_owned(),
            )
        );
    }

    #[test]
    fn classify_cli_exit_failure_prioritizes_http_403_throttling_over_auth() {
        assert_eq!(
            classify_cli_exit_failure(
                "gh api copilot_internal/user",
                1,
                "",
                "gh: API rate limit exceeded for user ID 123 (HTTP 403)",
            ),
            (
                RefreshAttemptKind::RateLimited,
                "`gh api copilot_internal/user` rate-limited (exit 1)".to_owned(),
            )
        );
        assert_eq!(
            classify_cli_exit_failure(
                "gh api copilot_internal/user",
                1,
                "",
                "gh: You have exceeded a secondary rate limit. Please wait a few minutes before you try again. (HTTP 403)",
            ),
            (
                RefreshAttemptKind::RateLimited,
                "`gh api copilot_internal/user` rate-limited (exit 1)".to_owned(),
            )
        );
        assert_eq!(
            classify_cli_exit_failure(
                "gh api copilot_internal/user",
                1,
                "",
                "gh: Resource not accessible by integration (HTTP 403)",
            ),
            (
                RefreshAttemptKind::AuthExpired,
                "`gh api copilot_internal/user` requires sign-in (exit 1)".to_owned(),
            )
        );
    }

    #[test]
    fn snapshot_from_cache_surfaces_and_expires_reset_tokens()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000;
        let json = serde_json::json!({
            "providers": {
                "claude-pro": {
                    "plan_label": "Claude Pro",
                    "observed_at_unix": now,
                    "windows": [{
                        "kind": "rolling_5h",
                        "used_ratio": 0.25,
                        "resets_at_unix": now + 9_000
                    }],
                    "reset_tokens": {
                        "available_count": 2,
                        "usable_now": false,
                        "requires_limit": true,
                        "earliest_expires_at_unix": now + 3_600,
                        "scope_label": "5h & 7d",
                        "redeem_hint": "Redeem in Settings"
                    }
                }
            }
        });
        let file: UsageCacheFile = serde_json::from_value(json)?;
        let entry = file.providers.get("claude-pro").ok_or("missing entry")?;
        let live = snapshot_from_cache(
            ProviderId::ClaudePro,
            entry,
            None,
            None,
            &VirtualClock::new(now),
        );
        let rt = live.reset_tokens.ok_or("expected reset_tokens")?;
        assert_eq!(rt.available_count, 2);
        assert!(!rt.usable_now);
        assert!(rt.requires_limit);
        assert_eq!(
            rt.scope_label.as_ref().map(NonEmptyLabel::as_str),
            Some("5h & 7d")
        );

        let expired = snapshot_from_cache(
            ProviderId::ClaudePro,
            entry,
            None,
            None,
            &VirtualClock::new(now + 3_600),
        );
        assert!(expired.reset_tokens.is_none());
        Ok(())
    }

    #[test]
    fn claude_cedar_ember_parses_active_usable_grant_and_omits_opaque_ids()
    -> Result<(), Box<dyn std::error::Error>> {
        let raw = r#"{
            "eligible": true,
            "resets_left_total": 1,
            "cooldown_until": null,
            "next_grant_id": "secret-next-grant-id",
            "grants": [
                {
                    "id": "secret-grant-id-123",
                    "label": "Holiday Reset",
                    "resets_total": 1,
                    "resets_left": 1,
                    "starts_at": "2026-12-20T00:00:00Z",
                    "ends_at": "2027-01-05T00:00:00Z",
                    "clears": ["seven_day", "five_hour"],
                    "paused": false,
                    "usable_now": true,
                    "use_requires_limit": false
                }
            ]
        }"#;
        let parsed: RawClaudeCedarEmber = serde_json::from_str(raw)?;
        let now = parse_rfc3339_unix("2026-12-23T12:00:00Z").ok_or("bad now")?;
        let summary = parse_claude_cedar_ember(&parsed, now).ok_or("expected summary")?;
        assert_eq!(summary.available_count, 1);
        assert!(summary.usable_now);
        assert!(!summary.requires_limit);
        assert_eq!(
            summary.scope_label.as_ref().map(NonEmptyLabel::as_str),
            Some("5h & 7d")
        );
        assert_eq!(
            summary.earliest_expires_at_unix_secs,
            parse_rfc3339_unix("2027-01-05T00:00:00Z")
        );
        let serialized = serde_json::to_string(&summary)?;
        assert!(!serialized.contains("secret-grant-id-123"));
        assert!(!serialized.contains("secret-next-grant-id"));
        Ok(())
    }

    #[test]
    fn claude_cedar_ember_handles_banked_cooldown_and_inactive_grants()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_800_000_000_u64;
        let banked: RawClaudeCedarEmber = serde_json::from_value(serde_json::json!({
            "eligible": true,
            "resets_left_total": 2,
            "grants": [
                {
                    "label": "Reserve reset",
                    "resets_left": 1,
                    "starts_at": now - 60,
                    "ends_at": now + 3_600,
                    "paused": false,
                    "usable_now": false,
                    "use_requires_limit": true
                },
                {
                    "label": "Expired",
                    "resets_left": 1,
                    "ends_at": now - 1,
                    "usable_now": true
                },
                {
                    "label": "Paused",
                    "resets_left": 3,
                    "paused": true,
                    "usable_now": true
                },
                {
                    "label": "Future",
                    "resets_left": 2,
                    "starts_at": now + 100,
                    "usable_now": true
                }
            ]
        }))?;
        let summary = parse_claude_cedar_ember(&banked, now).ok_or("expected banked")?;
        assert_eq!(summary.available_count, 1);
        assert!(!summary.usable_now);
        assert!(summary.requires_limit);
        assert_eq!(
            summary.scope_label.as_ref().map(NonEmptyLabel::as_str),
            Some("Reserve reset")
        );

        let cooling: RawClaudeCedarEmber = serde_json::from_value(serde_json::json!({
            "eligible": true,
            "cooldown_until": now + 600,
            "grants": [{ "resets_left": 1, "usable_now": true, "use_requires_limit": true }]
        }))?;
        let cooling_summary = parse_claude_cedar_ember(&cooling, now).ok_or("expected cooling")?;
        assert!(!cooling_summary.usable_now);
        assert!(!cooling_summary.requires_limit);

        let past_cooldown: RawClaudeCedarEmber = serde_json::from_value(serde_json::json!({
            "eligible": true,
            "cooldown_until": now - 1,
            "resets_left_total": 2,
            "grants": []
        }))?;
        let fallback = parse_claude_cedar_ember(&past_cooldown, now).ok_or("expected fallback")?;
        assert_eq!(fallback.available_count, 2);
        assert!(fallback.usable_now);

        let ineligible: RawClaudeCedarEmber = serde_json::from_value(serde_json::json!({
            "eligible": false,
            "resets_left_total": 2,
            "grants": []
        }))?;
        assert!(parse_claude_cedar_ember(&ineligible, now).is_none());

        let ineligible_with_grants: RawClaudeCedarEmber =
            serde_json::from_value(serde_json::json!({
                "eligible": false,
                "resets_left_total": 1,
                "grants": [{
                    "resets_left": 1,
                    "ends_at": now + 3_600,
                    "usable_now": true
                }]
            }))?;
        assert!(parse_claude_cedar_ember(&ineligible_with_grants, now).is_none());
        Ok(())
    }

    #[test]
    fn codex_reset_credits_filters_expired_supports_snake_case_and_omits_ids()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_800_000_000_u64;
        let zero: RawCodexResetCredits = serde_json::from_value(serde_json::json!({
            "availableCount": 0,
            "credits": []
        }))?;
        assert!(parse_codex_reset_credits(&zero, now).is_none());

        let count_only: RawCodexResetCredits = serde_json::from_value(serde_json::json!({
            "availableCount": 2,
            "credits": null
        }))?;
        let summary_only = parse_codex_reset_credits(&count_only, now).ok_or("expected summary")?;
        assert_eq!(summary_only.available_count, 2);
        assert_eq!(summary_only.earliest_expires_at_unix_secs, None);
        assert_eq!(
            summary_only.scope_label.as_ref().map(NonEmptyLabel::as_str),
            Some("Codex limits")
        );

        let truncated_with_expired: RawCodexResetCredits =
            serde_json::from_value(serde_json::json!({
                "availableCount": 3,
                "credits": [
                    {
                        "id": "opaque-credit-id-999",
                        "resetType": "codexRateLimits",
                        "status": "available",
                        "expiresAt": now + 7_200,
                        "title": "Full reset"
                    },
                    {
                        "id": "opaque-credit-id-expired",
                        "resetType": "codexRateLimits",
                        "status": "available",
                        "expiresAt": now - 5
                    }
                ]
            }))?;
        let live =
            parse_codex_reset_credits(&truncated_with_expired, now).ok_or("expected live")?;
        assert_eq!(live.available_count, 2);
        assert_eq!(live.earliest_expires_at_unix_secs, Some(now + 7_200));
        assert_eq!(
            live.scope_label.as_ref().map(NonEmptyLabel::as_str),
            Some("Full reset")
        );
        let serialized = serde_json::to_string(&live)?;
        assert!(!serialized.contains("opaque-credit-id-999"));
        assert!(!serialized.contains("opaque-credit-id-expired"));

        let snake: RawCodexResetCredits = serde_json::from_value(serde_json::json!({
            "available_count": 1,
            "credits": [
                {
                    "status": "redeemed",
                    "reset_type": "codex_rate_limits",
                    "expires_at": now + 10_000
                }
            ]
        }))?;
        assert!(parse_codex_reset_credits(&snake, now).is_none());
        Ok(())
    }

    #[test]
    fn lenient_value_parsers_survive_null_arrays_and_object_timestamps() {
        let now = 1_800_000_000_u64;
        let claude_null = serde_json::json!({
            "eligible": true,
            "resets_left_total": 1,
            "cooldown_until": { "unexpected": true },
            "grants": null
        });
        let claude_summary = parse_claude_cedar_ember_value(&claude_null, now);
        assert_eq!(claude_summary.map(|s| s.available_count), Some(1));

        let claude_null_clears = serde_json::json!({
            "eligible": true,
            "grants": [
                { "resets_left": 1, "clears": null, "ends_at": { "nested": 1 }, "usable_now": true },
                "not-an-object"
            ]
        });
        let clears_summary = parse_claude_cedar_ember_value(&claude_null_clears, now);
        assert_eq!(clears_summary.map(|s| s.available_count), Some(1));

        let codex_weird = serde_json::json!({
            "availableCount": 1,
            "credits": [
                { "status": "available", "expiresAt": { "nested": true }, "title": 123 },
                "bad-entry"
            ]
        });
        let codex_summary = parse_codex_reset_credits_value(&codex_weird, now);
        assert_eq!(codex_summary.map(|s| s.available_count), Some(1));
    }

    #[test]
    fn google_banked_resets_parses_array_object_proto_ts_and_omits_reset_id()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_800_000_000_u64;
        let arr = serde_json::json!([
            {
                "reset_id": "opaque-agy-reset-1",
                "display_label": "Anniversary reset",
                "expire_time": { "seconds": now + 86_400 },
                "claimable": true,
                "remaining_count": 1
            },
            {
                "reset_id": "opaque-agy-below",
                "display_label": "Threshold banked",
                "expire_time": { "seconds": (now + 172_800).to_string() },
                "ineligible_reason": "QUOTA_SUMMARY_BANKED_RESET_INELIGIBLE_REASON_USAGE_BELOW_THRESHOLD",
                "remaining_count": 1
            },
            {
                "reset_id": "opaque-agy-mgr",
                "ineligible_reason": "QUOTA_SUMMARY_BANKED_RESET_INELIGIBLE_REASON_PLAN_MANAGER_ONLY",
                "claimable": false,
                "remaining_count": 5
            },
            {
                "reset_id": "opaque-agy-expired",
                "expire_time": now - 10,
                "claimable": true,
                "remaining_count": 2
            }
        ]);
        let parsed =
            parse_google_banked_resets_value(&arr, now).ok_or("expected google summary")?;
        assert_eq!(parsed.available_count, 2);
        assert!(parsed.usable_now);
        assert!(!parsed.requires_limit);
        assert_eq!(parsed.earliest_expires_at_unix_secs, Some(now + 86_400));
        assert_eq!(
            parsed.scope_label.as_ref().map(NonEmptyLabel::as_str),
            Some("Anniversary reset")
        );
        assert!(!serde_json::to_string(&parsed)?.contains("opaque-agy"));

        let threshold_only = serde_json::json!([
            { "ineligible_reason": 1, "remaining_count": 1, "expire_time": now + 3_600 }
        ]);
        let banked =
            parse_google_banked_resets_value(&threshold_only, now).ok_or("expected banked")?;
        assert!(!banked.usable_now);
        assert!(banked.requires_limit);

        let obj_summary = serde_json::json!({ "total_remaining": 2, "claimable_count": 0 });
        let statusline =
            parse_google_banked_resets_value(&obj_summary, now).ok_or("expected statusline obj")?;
        assert_eq!(statusline.available_count, 2);
        assert!(!statusline.usable_now);
        assert!(statusline.requires_limit);

        assert!(parse_google_banked_resets_value(&serde_json::json!("bad"), now).is_none());
        Ok(())
    }

    #[test]
    fn grok_reset_tokens_parses_int_array_object_and_omits_ids()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_800_000_000_u64;
        let int_sum = parse_grok_reset_tokens_value(&serde_json::json!(2), now)
            .ok_or("expected int summary")?;
        assert_eq!(int_sum.available_count, 2);
        assert!(int_sum.usable_now);

        let arr = serde_json::json!([
            { "id": "opaque-grok-1", "status": "available", "expires_at": now + 3_600, "title": "Weekly reset" },
            { "id": "opaque-grok-2", "status": "redeemed", "expires_at": now + 7_200 },
            { "id": "opaque-grok-3", "status": "available", "expires_at": now - 1 }
        ]);
        let arr_sum =
            parse_grok_reset_tokens_value(&arr, now).ok_or("expected grok array summary")?;
        assert_eq!(arr_sum.available_count, 1);
        assert_eq!(arr_sum.earliest_expires_at_unix_secs, Some(now + 3_600));
        assert_eq!(
            arr_sum.scope_label.as_ref().map(NonEmptyLabel::as_str),
            Some("Weekly reset")
        );
        assert!(!serde_json::to_string(&arr_sum)?.contains("opaque-grok"));

        let obj_sum = parse_grok_reset_tokens_value(
            &serde_json::json!({ "availableCount": 1, "requiresLimit": true }),
            now,
        )
        .ok_or("expected grok object summary")?;
        assert!(!obj_sum.usable_now);
        assert!(obj_sum.requires_limit);

        assert!(parse_grok_reset_tokens_value(&serde_json::json!(0), now).is_none());
        assert!(parse_grok_reset_tokens_value(&serde_json::json!({"bad": true}), now).is_none());
        Ok(())
    }

    #[test]
    fn maps_claude_and_chatgpt_plan_labels_with_word_guards_and_neutral_fallbacks() {
        use super::{map_chatgpt_plan_label, map_claude_plan_label};

        assert_eq!(map_claude_plan_label(None, None), "Claude");
        assert_eq!(
            map_claude_plan_label(Some("user_profile"), Some("default_production")),
            "Claude"
        );
        assert_eq!(map_claude_plan_label(Some("free"), None), "Claude Free");
        assert_eq!(map_claude_plan_label(Some("pro"), None), "Claude Pro");
        assert_eq!(map_claude_plan_label(Some("claudepro"), None), "Claude Pro");
        assert_eq!(
            map_claude_plan_label(Some("pro"), Some("max_20x")),
            "Claude Max"
        );
        assert_eq!(
            map_claude_plan_label(Some("team"), Some("max_20x")),
            "Claude Team"
        );
        assert_eq!(
            map_claude_plan_label(Some("enterprise"), Some("team")),
            "Claude Enterprise"
        );

        assert_eq!(map_chatgpt_plan_label(None), "ChatGPT");
        assert_eq!(map_chatgpt_plan_label(Some("custom_unknown")), "ChatGPT");
        assert_eq!(map_chatgpt_plan_label(Some("prolite")), "ChatGPT Pro Lite");
        assert_eq!(map_chatgpt_plan_label(Some("pro")), "ChatGPT Pro");
        assert_eq!(map_chatgpt_plan_label(Some("plus")), "ChatGPT Plus");
        assert_eq!(map_chatgpt_plan_label(Some("team")), "ChatGPT Team");
        assert_eq!(
            map_chatgpt_plan_label(Some("enterprise")),
            "ChatGPT Enterprise"
        );
        assert_eq!(map_chatgpt_plan_label(Some("business")), "ChatGPT Business");
        assert_eq!(map_chatgpt_plan_label(Some("edu")), "ChatGPT Edu");
        assert_eq!(map_chatgpt_plan_label(Some("go")), "ChatGPT Go");
        assert_eq!(map_chatgpt_plan_label(Some("free")), "ChatGPT Free");
    }

    #[test]
    fn find_cached_entry_resolves_neutral_aliases_after_canonical_keys()
    -> Result<(), Box<dyn std::error::Error>> {
        let alias_only: super::UsageCacheFile = serde_json::from_str(
            r#"{"providers":{"claude":{"plan_label":"Alias Claude"},"codex":{"plan_label":"Alias Codex"}}}"#,
        )?;
        assert_eq!(
            super::find_cached_entry(&alias_only, ProviderId::ClaudePro)
                .map(|e| e.plan_label.as_str()),
            Some("Alias Claude")
        );
        assert_eq!(
            super::find_cached_entry(&alias_only, ProviderId::ChatGptPlus)
                .map(|e| e.plan_label.as_str()),
            Some("Alias Codex")
        );

        let precedence: super::UsageCacheFile = serde_json::from_str(
            r#"{"providers":{"chatgpt-plus":{"plan_label":"Slug"},"codex":{"plan_label":"Alias"}}}"#,
        )?;
        assert_eq!(
            super::find_cached_entry(&precedence, ProviderId::ChatGptPlus)
                .map(|e| e.plan_label.as_str()),
            Some("Slug")
        );

        let extended: super::UsageCacheFile = serde_json::from_str(
            r#"{"providers":{
                "open-router":{"plan_label":"OR"},
                "moonshot":{"plan_label":"Kimi"},
                "deep-seek":{"plan_label":"DS"},
                "cursor":{"plan_label":"Cur"},
                "aider":{"plan_label":"Aid"},
                "custom:my-tool":{"plan_label":"Hyphen"},
                "custom:my_tool":{"plan_label":"Underscore"}
            }}"#,
        )?;
        assert_eq!(
            super::find_cached_entry(&extended, ProviderId::OpenRouter)
                .map(|e| e.plan_label.as_str()),
            Some("OR")
        );
        assert_eq!(
            super::find_cached_entry(&extended, ProviderId::Kimi).map(|e| e.plan_label.as_str()),
            Some("Kimi")
        );
        assert_eq!(
            super::find_cached_entry(&extended, ProviderId::DeepSeek)
                .map(|e| e.plan_label.as_str()),
            Some("DS")
        );
        assert_eq!(
            super::find_cached_entry(&extended, ProviderId::Cursor).map(|e| e.plan_label.as_str()),
            Some("Cur")
        );
        assert_eq!(
            super::find_cached_entry(&extended, ProviderId::Aider).map(|e| e.plan_label.as_str()),
            Some("Aid")
        );
        let hyphen = ProviderId::Custom(pace_core::CustomProviderId::new("my-tool")?);
        let underscore = ProviderId::Custom(pace_core::CustomProviderId::new("my_tool")?);
        assert_eq!(
            super::find_cached_entry(&extended, hyphen).map(|e| e.plan_label.as_str()),
            Some("Hyphen")
        );
        assert_eq!(
            super::find_cached_entry(&extended, underscore).map(|e| e.plan_label.as_str()),
            Some("Underscore")
        );
        assert!(
            super::find_cached_entry(
                &extended,
                ProviderId::Custom(pace_core::CustomProviderId::new("other")?)
            )
            .is_none()
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn load_usage_cache_rejects_symlinked_parent_and_oversized_file()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::TempDir::new()?;
        let outside = tempfile::TempDir::new()?;
        std::fs::write(outside.path().join("usage.json"), r#"{"providers":{}}"#)?;
        let cache_dir = tmp.path().join(".cache");
        std::fs::create_dir_all(&cache_dir)?;
        std::os::unix::fs::symlink(outside.path(), cache_dir.join("pace"))?;
        let fs_sym = crate::fs_adapter::RealFileSystem::with_home(tmp.path().to_string_lossy());
        assert!(matches!(
            super::load_usage_cache(&fs_sym),
            CacheLoad::Missing
        ));

        let big_tmp = tempfile::TempDir::new()?;
        let pace_dir = big_tmp.path().join(".cache/pace");
        std::fs::create_dir_all(&pace_dir)?;
        std::fs::write(
            pace_dir.join("usage.json"),
            vec![b' '; super::MAX_USAGE_CACHE_BYTES + 1],
        )?;
        let fs_big = crate::fs_adapter::RealFileSystem::with_home(big_tmp.path().to_string_lossy());
        assert!(matches!(
            super::load_usage_cache(&fs_big),
            CacheLoad::Corrupt(msg) if msg.contains("byte limit")
        ));
        Ok(())
    }

    #[test]
    fn cached_balance_window_never_fabricates_reset_or_clears_exhausted()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        for elapsed_ratio in [0.5_f64, 1.0_f64] {
            let cw = CachedWindow {
                kind: WindowKind::Balance,
                pool_label: Some("Credits".to_owned()),
                used_ratio: 1.0,
                elapsed_ratio: Some(elapsed_ratio),
                window_secs: None,
                resets_at_unix: None,
                resets_at_iso: None,
                cost_usd: None,
                budget_usd: None,
            };
            let w = build_cached_window(&cw, Some(now), now)?
                .ok_or("expected balance window preserved")?;
            assert_eq!(w.used, Ratio::ONE);
            assert!(w.elapsed.is_none());
            assert!(w.resets_at_unix_secs.is_none());
            assert_eq!(w.pace, pace_core::PaceStatus::Exhausted);
        }

        // Genuine future reset beyond 30 days is preserved without dropping.
        let future_45d = now + 45 * 86_400;
        let cw_far = CachedWindow {
            kind: WindowKind::Balance,
            pool_label: Some("Key limit".to_owned()),
            used_ratio: 0.25,
            elapsed_ratio: Some(0.5),
            window_secs: None,
            resets_at_unix: Some(future_45d),
            resets_at_iso: None,
            cost_usd: None,
            budget_usd: None,
        };
        let w_far = build_cached_window(&cw_far, Some(now), now)?
            .ok_or("expected 45d balance window preserved")?;
        assert!(w_far.elapsed.is_none());
        assert_eq!(w_far.resets_at_unix_secs, Some(future_45d));

        // Expired balance reset drops the window.
        let cw_exp = CachedWindow {
            resets_at_unix: Some(now - 1),
            ..cw_far
        };
        assert!(build_cached_window(&cw_exp, Some(now), now)?.is_none());
        Ok(())
    }
}
