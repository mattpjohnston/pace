use jiff::Timestamp;
use pace_core::{
    AttributionSummary, Clock, FileSystem, FsError, NonEmptyLabel, ProviderId, ProviderSnapshot,
    ProviderState, QuotaWindow, Ratio, RefreshAttempt, RefreshAttemptKind, SourceHealth, UsdAmount,
    WindowDuration, WindowKind, pacing::make_quota_window,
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

/// Cached non-secret usage snapshot for a single provider.
#[derive(Debug, Clone, Deserialize)]
pub struct CachedProviderEntry {
    /// Subscription label (e.g. `"Claude Pro"`, `"Google AI Ultra"`).
    pub plan_label: String,
    /// Optional non-secret account or workspace scope label (e.g. `"Personal"`, `"Work"`).
    #[serde(default)]
    pub account_label: Option<String>,
    /// Active quota windows for this provider.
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
}

/// Single cached quota window.
#[derive(Debug, Clone, Deserialize)]
pub struct CachedWindow {
    /// Window cadence (`rolling_5h`, `weekly_7d`, `monthly`, `daily_api`).
    pub kind: WindowKind,
    /// Optional sub-pool label (e.g. `"Gemini"`, `"3P"`).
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
        WindowKind::Monthly => WindowDuration::MONTHLY_30D,
        WindowKind::DailyApi => WindowDuration::DAILY_24H,
    }
}

/// Appends `candidate` only if not already present in `paths`.
pub fn push_unique_path(paths: &mut Vec<String>, candidate: String) {
    if !paths.contains(&candidate) {
        paths.push(candidate);
    }
}

/// Loads `pace/usage.json` once from `<cache_dir>/pace/usage.json` or `~/.pace/usage.json`.
#[must_use]
pub fn load_usage_cache(fs: &dyn FileSystem) -> CacheLoad {
    let mut candidates = Vec::new();
    if let Some(cache) = fs.cache_dir() {
        push_unique_path(&mut candidates, join_path(&cache, &["pace", "usage.json"]));
    }
    if let Some(home) = fs.home_dir() {
        push_unique_path(
            &mut candidates,
            join_path(home, &[".cache", "pace", "usage.json"]),
        );
        push_unique_path(&mut candidates, join_path(home, &[".pace", "usage.json"]));
    }

    for path in candidates {
        match fs.read_to_string(&path) {
            Ok(raw) => {
                return match serde_json::from_str::<UsageCacheFile>(&raw) {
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

/// Looks up a cached provider entry by slug (`chatgpt-plus`), serde `snake_case` (`chat_gpt_plus`), or compact (`chatgpt_plus`).
#[must_use]
pub fn find_cached_entry(cache: &UsageCacheFile, id: ProviderId) -> Option<&CachedProviderEntry> {
    let serde_key = serde_json::to_value(id)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned));
    let compact_snake = id.cli_slug().replace('-', "_");

    cache
        .providers
        .get(id.cli_slug())
        .or_else(|| serde_key.as_deref().and_then(|k| cache.providers.get(k)))
        .or_else(|| cache.providers.get(&compact_snake))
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
        CacheLoad::Loaded(file) => find_cached_entry(file, id).map(|entry| {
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
        .and_then(crate::web_telemetry::sanitize_account_label);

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

    ProviderSnapshot {
        id,
        display_name: static_label(id.display_name()),
        short_code: static_label(id.short_code()),
        account_label,
        source_health: SourceHealth::SnapshotCache,
        detected_path,
        state: ProviderState::Active {
            plan_label,
            windows,
            sparkline,
            top_attribution,
        },
        last_attempt,
    }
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
        source_health,
        detected_path,
        state: ProviderState::Unconfigured {
            hint: NonEmptyLabel::new(hint).unwrap_or_else(|_| static_label("Not configured")),
        },
        last_attempt: None,
    }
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
        source_health: SourceHealth::ParseError,
        detected_path,
        state: ProviderState::Degraded {
            reason: NonEmptyLabel::new(&sanitized)
                .unwrap_or_else(|_| static_label("Telemetry error")),
        },
        last_attempt: None,
    }
}

/// Converts a static non-empty string slice into a [`NonEmptyLabel`] without panicking.
#[must_use]
pub fn static_label(text: &'static str) -> NonEmptyLabel {
    NonEmptyLabel::new(text).unwrap_or_else(|_| NonEmptyLabel::fallback())
}

fn strip_ansi_and_controls(raw: &str) -> String {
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

fn redact_secrets(collapsed: &str) -> String {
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
}
