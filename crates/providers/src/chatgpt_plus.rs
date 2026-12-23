use crate::cache::{
    CacheLoad, elapsed_from_reset, join_path, make_degraded, make_unconfigured, parse_rfc3339_unix,
    resolve_cache_fallback, static_label,
};
use pace_core::{
    AttributionSummary, Clock, CommandError, CommandRunner, FileSystem, FsError, NonEmptyLabel,
    ProviderId, ProviderSnapshot, ProviderState, QuotaWindow, Ratio, SourceHealth, WindowDuration,
    WindowKind, pacing::make_quota_window,
};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;

const ROLLOUT_TAIL_BYTES: usize = 512 * 1024;
const ROLLOUT_HEAD_BYTES: usize = 8 * 1024;
const MAX_ROLLOUT_FILES: usize = 10;
const CODEX_APP_SERVER_TIMEOUT_MS: u64 = 15_000;
const APP_SERVER_REQUESTS: &str = concat!(
    "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"clientInfo\":{\"name\":\"pace\",\"version\":\"",
    env!("CARGO_PKG_VERSION"),
    "\"}}}\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"account/rateLimits/read\",\"params\":{}}\n"
);

#[derive(Debug, Deserialize)]
struct CodexEventLine {
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default)]
    timestamp: Option<String>,
    #[serde(default)]
    payload: Option<CodexPayload>,
}

#[derive(Debug, Deserialize)]
struct CodexPayload {
    #[serde(default, rename = "type")]
    kind: String,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    rate_limits: Option<CodexRateLimits>,
}

#[derive(Debug, Deserialize)]
struct CodexRateLimits {
    #[serde(default)]
    primary: Option<CodexRateWindow>,
    #[serde(default)]
    secondary: Option<CodexRateWindow>,
    #[serde(default, alias = "planType")]
    plan_type: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CodexRateWindow {
    #[serde(alias = "usedPercent")]
    used_percent: f64,
    #[serde(default, alias = "windowDurationMins", alias = "window_duration_mins")]
    window_minutes: Option<u64>,
    #[serde(default, alias = "resetsAt")]
    resets_at: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct AppServerRpcError {
    #[serde(default)]
    message: Option<String>,
}

#[derive(Debug, Deserialize)]
struct AppServerRateLimitsResult {
    #[serde(default, alias = "rateLimits")]
    rate_limits: Option<CodexRateLimits>,
    #[serde(default, alias = "rateLimitsByLimitId")]
    rate_limits_by_limit_id: Option<BTreeMap<String, CodexRateLimits>>,
}

#[derive(Debug, Deserialize)]
struct AppServerRpcLine {
    #[serde(default)]
    result: Option<AppServerRateLimitsResult>,
    #[serde(default)]
    error: Option<AppServerRpcError>,
}

#[derive(Debug, Deserialize)]
struct RpcEnvelope {
    #[serde(default)]
    id: Option<serde_json::Value>,
    #[serde(default)]
    method: Option<serde_json::Value>,
}

#[derive(Debug)]
struct ParsedRollout {
    observed_at: u64,
    rate_limits: CodexRateLimits,
    top_project: Option<String>,
    top_model: Option<String>,
}

fn is_ascii_digits_len(name: &str, expected_len: usize) -> bool {
    name.len() == expected_len && name.bytes().all(|b| b.is_ascii_digit())
}

fn collect_recent_rollouts(fs: &dyn FileSystem, codex_dir: &str) -> Vec<(u64, String)> {
    let sessions_dir = join_path(codex_dir, &["sessions"]);
    let Ok(raw_years) = fs.list_dir(&sessions_dir) else {
        return Vec::new();
    };
    let mut years: Vec<String> = raw_years
        .into_iter()
        .filter(|y| is_ascii_digits_len(y, 4))
        .collect();
    years.sort();
    years.reverse();

    let mut files: Vec<(u64, String)> = Vec::new();
    for year in years.into_iter().take(2) {
        let year_dir = join_path(&sessions_dir, &[&year]);
        let Ok(raw_months) = fs.list_dir(&year_dir) else {
            continue;
        };
        let mut months: Vec<String> = raw_months
            .into_iter()
            .filter(|m| is_ascii_digits_len(m, 2))
            .collect();
        months.sort();
        months.reverse();
        for month in months.into_iter().take(2) {
            let month_dir = join_path(&year_dir, &[&month]);
            let Ok(raw_days) = fs.list_dir(&month_dir) else {
                continue;
            };
            let mut days: Vec<String> = raw_days
                .into_iter()
                .filter(|d| is_ascii_digits_len(d, 2))
                .collect();
            days.sort();
            days.reverse();
            for day in days.into_iter().take(7) {
                let day_dir = join_path(&month_dir, &[&day]);
                let Ok(entries) = fs.list_dir(&day_dir) else {
                    continue;
                };
                for name in entries {
                    let is_jsonl = Path::new(&name)
                        .extension()
                        .is_some_and(|e| e.eq_ignore_ascii_case("jsonl"));
                    if !name.starts_with("rollout-") || !is_jsonl {
                        continue;
                    }
                    let path = join_path(&day_dir, &[&name]);
                    if let Ok(mtime) = fs.mtime_unix_secs(&path) {
                        files.push((mtime, path));
                    }
                }
            }
            if files.len() >= MAX_ROLLOUT_FILES {
                break;
            }
        }
        if files.len() >= MAX_ROLLOUT_FILES {
            break;
        }
    }

    files.sort_by_key(|a| std::cmp::Reverse(a.0));
    files.truncate(MAX_ROLLOUT_FILES);
    files
}

fn parse_rollout_tail(raw: &str, fallback_ts: u64) -> Option<ParsedRollout> {
    let mut latest_limits: Option<(u64, CodexRateLimits)> = None;
    let mut top_project: Option<String> = None;
    let mut top_model: Option<String> = None;

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(ev) = serde_json::from_str::<CodexEventLine>(trimmed) else {
            continue;
        };
        let Some(payload) = ev.payload else {
            continue;
        };

        if let Some(cwd) = payload.cwd.as_deref()
            && let Some(lbl) = cwd_basename(cwd)
        {
            top_project = Some(lbl);
        }
        if let Some(model) = payload.model.as_deref()
            && let Ok(lbl) = NonEmptyLabel::new(model)
        {
            top_model = Some(lbl.to_string());
        }

        if ev.kind == "event_msg"
            && payload.kind == "token_count"
            && let Some(rl) = payload.rate_limits
            && (rl.primary.is_some() || rl.secondary.is_some())
        {
            let ts = ev
                .timestamp
                .as_deref()
                .and_then(parse_rfc3339_unix)
                .unwrap_or(fallback_ts);
            latest_limits = Some((ts, rl));
        }
    }

    latest_limits.map(|(observed_at, rate_limits)| ParsedRollout {
        observed_at,
        rate_limits,
        top_project,
        top_model,
    })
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
    matches!(normalized.as_str(), "passwd" | "jwt")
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
    if rest.starts_with("sk-") {
        let cred_len = rest
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_')
            .count();
        if cred_len >= 11 {
            out.push_str("[REDACTED]");
            return Some(cred_len);
        }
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

fn sanitize_single_line(raw: &str) -> String {
    let stripped = strip_ansi_and_controls(raw);
    let collapsed = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
    let redacted = redact_secrets(&collapsed);
    let mut clipped = String::new();
    for ch in redacted.chars().take(160) {
        clipped.push(ch);
    }
    clipped
}

fn is_rpc_id_2(id: Option<&serde_json::Value>) -> bool {
    id.is_some_and(|val| val.as_u64() == Some(2) || val.as_str() == Some("2"))
}

fn is_rate_limits_response_line(line: &str) -> bool {
    serde_json::from_str::<RpcEnvelope>(line)
        .is_ok_and(|env| env.method.is_none() && is_rpc_id_2(env.id.as_ref()))
}

enum AppServerParseFailure {
    RpcError(String),
    InvalidResponse(String),
    NoResponse(String),
}

impl AppServerParseFailure {
    fn message(&self) -> &str {
        match self {
            Self::RpcError(msg) | Self::InvalidResponse(msg) | Self::NoResponse(msg) => msg,
        }
    }
}

const fn has_any_window(limits: &CodexRateLimits) -> bool {
    limits.primary.is_some() || limits.secondary.is_some()
}

fn parse_app_server_rate_limits(stdout: &str) -> Result<CodexRateLimits, AppServerParseFailure> {
    for line in stdout.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        let is_response =
            val.get("method").is_none_or(serde_json::Value::is_null) && is_rpc_id_2(val.get("id"));
        if !is_response {
            continue;
        }

        let msg = serde_json::from_value::<AppServerRpcLine>(val).map_err(|err| {
            AppServerParseFailure::InvalidResponse(sanitize_single_line(&format!(
                "`codex app-server` rate-limit payload invalid: {err}"
            )))
        })?;
        if let Some(err) = msg.error {
            if let Some(reason) = err
                .message
                .as_deref()
                .map(sanitize_single_line)
                .filter(|s| !s.is_empty())
            {
                return Err(AppServerParseFailure::RpcError(reason));
            }
            return Err(AppServerParseFailure::NoResponse(
                "`codex app-server` returned an RPC error".to_owned(),
            ));
        }
        let Some(result) = msg.result else {
            return Err(AppServerParseFailure::InvalidResponse(
                "`codex app-server` rate-limit response missing `result`".to_owned(),
            ));
        };
        let saw_bucket = result.rate_limits.is_some()
            || result
                .rate_limits_by_limit_id
                .as_ref()
                .is_some_and(|m| !m.is_empty());
        if let Some(limits) = result.rate_limits.filter(has_any_window).or_else(|| {
            result.rate_limits_by_limit_id.and_then(|mut by_id| {
                by_id
                    .remove("codex")
                    .filter(has_any_window)
                    .or_else(|| by_id.into_values().find(has_any_window))
            })
        }) {
            return Ok(limits);
        }
        return Err(AppServerParseFailure::InvalidResponse(
            if saw_bucket {
                "`codex app-server` response had no active quota windows"
            } else {
                "`codex app-server` response missing rateLimits"
            }
            .to_owned(),
        ));
    }
    Err(AppServerParseFailure::NoResponse(
        "`codex app-server` exited without returning rate-limit telemetry".to_owned(),
    ))
}

fn build_codex_window(
    w: &CodexRateWindow,
    default_kind: WindowKind,
    observed_at: u64,
    now_secs: u64,
) -> QuotaWindow {
    let default_mins = match default_kind {
        WindowKind::Weekly7d => 10_080,
        _ => 300,
    };
    let secs = w
        .window_minutes
        .unwrap_or(default_mins)
        .saturating_mul(60)
        .max(60);
    let duration = WindowDuration::new(secs).unwrap_or(WindowDuration::ROLLING_5H);
    let kind = if w.window_minutes.is_some() {
        if secs <= 21_600 {
            WindowKind::Rolling5h
        } else if secs <= 86_400 {
            WindowKind::DailyApi
        } else if secs <= 604_800 {
            WindowKind::Weekly7d
        } else {
            WindowKind::Monthly
        }
    } else {
        default_kind
    };

    let (used, elapsed) = match w.resets_at {
        Some(resets_at) if resets_at <= now_secs => (Ratio::ZERO, None),
        Some(resets_at) => (
            Ratio::clamped(w.used_percent / 100.0).unwrap_or(Ratio::ZERO),
            elapsed_from_reset(resets_at, duration, now_secs),
        ),
        None => (
            Ratio::clamped(w.used_percent / 100.0).unwrap_or(Ratio::ZERO),
            None,
        ),
    };
    make_quota_window(
        kind,
        None,
        used,
        elapsed,
        duration,
        Some(observed_at),
        None,
        None,
    )
    .with_resets_at(w.resets_at.filter(|&ts| elapsed.is_some() && ts > now_secs))
}

fn cwd_basename(cwd: &str) -> Option<String> {
    cwd.rsplit(['/', '\\'])
        .find(|s| !s.trim().is_empty())
        .and_then(|base| NonEmptyLabel::new(base).ok())
        .map(|lbl| lbl.to_string())
}

fn parse_cwd_from_head(head: &str) -> Option<String> {
    for line in head.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(ev) = serde_json::from_str::<CodexEventLine>(trimmed)
            && let Some(payload) = ev.payload
            && let Some(cwd) = payload.cwd.as_deref()
            && let Some(lbl) = cwd_basename(cwd)
        {
            return Some(lbl);
        }
    }
    None
}

fn read_latest_rollout(
    fs: &dyn FileSystem,
    codex_dir: &str,
) -> Result<Option<ParsedRollout>, FsError> {
    let candidates = collect_recent_rollouts(fs, codex_dir);
    let mut last_io_err: Option<FsError> = None;

    for (mtime, path) in candidates {
        let tail = match fs.read_tail(&path, ROLLOUT_TAIL_BYTES) {
            Ok(content) => content,
            Err(FsError::NotFound(_)) => continue,
            Err(err) => {
                tracing::debug!(path, reason = %err, "skipping unreadable codex rollout");
                last_io_err = Some(err);
                continue;
            }
        };
        if let Some(mut parsed) = parse_rollout_tail(&tail, mtime) {
            if parsed.top_project.is_none()
                && let Ok(head) = fs.read_head(&path, ROLLOUT_HEAD_BYTES)
            {
                parsed.top_project = parse_cwd_from_head(&head);
            }
            return Ok(Some(parsed));
        }
    }

    last_io_err.map_or(Ok(None), Err)
}

fn build_codex_snapshot(
    rate_limits: &CodexRateLimits,
    top_project: Option<&str>,
    top_model: Option<&str>,
    detected_path: Option<String>,
    observed_at: u64,
    now_secs: u64,
) -> Option<ProviderSnapshot> {
    let mut windows = Vec::new();
    if let Some(primary) = &rate_limits.primary {
        windows.push(build_codex_window(
            primary,
            WindowKind::Rolling5h,
            observed_at,
            now_secs,
        ));
    }
    if let Some(secondary) = &rate_limits.secondary {
        windows.push(build_codex_window(
            secondary,
            WindowKind::Weekly7d,
            observed_at,
            now_secs,
        ));
    }
    if windows.is_empty() {
        return None;
    }

    let plan_label = match rate_limits
        .plan_type
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("prolite" | "pro_lite" | "pro-lite") => static_label("ChatGPT Pro Lite"),
        Some("pro") => static_label("ChatGPT Pro"),
        Some("team") => static_label("ChatGPT Team"),
        Some("enterprise") => static_label("ChatGPT Enterprise"),
        Some("edu") => static_label("ChatGPT Edu"),
        Some("go") => static_label("ChatGPT Go"),
        Some("free") => static_label("ChatGPT Free"),
        _ => static_label("ChatGPT Plus"),
    };
    let top_attribution = match (
        top_project.and_then(|s| NonEmptyLabel::new(s).ok()),
        top_model.and_then(|s| NonEmptyLabel::new(s).ok()),
    ) {
        (Some(proj), Some(model)) => Some(AttributionSummary {
            top_project: proj,
            top_model: model,
            cache_hit_ratio: None,
        }),
        (Some(proj), None) => Some(AttributionSummary {
            top_project: proj,
            top_model: static_label("codex"),
            cache_hit_ratio: None,
        }),
        _ => None,
    };

    Some(ProviderSnapshot {
        id: ProviderId::ChatGptPlus,
        display_name: static_label(ProviderId::ChatGptPlus.display_name()),
        short_code: static_label(ProviderId::ChatGptPlus.short_code()),
        account_label: None,
        source_health: SourceHealth::LiveLocal,
        detected_path,
        state: ProviderState::Active {
            plan_label,
            windows,
            sparkline: Vec::new(),
            top_attribution,
        },
    })
}

fn has_live_rollout_window(limits: &CodexRateLimits, now_secs: u64) -> bool {
    limits
        .primary
        .as_ref()
        .and_then(|w| w.resets_at)
        .is_some_and(|ts| ts > now_secs)
        || limits
            .secondary
            .as_ref()
            .and_then(|w| w.resets_at)
            .is_some_and(|ts| ts > now_secs)
}

fn classify_app_server_failure(
    failure: &AppServerParseFailure,
    stderr: &str,
) -> (Option<String>, Option<String>) {
    let clean_stderr = sanitize_single_line(stderr);
    let lower = format!("{} {clean_stderr}", failure.message()).to_ascii_lowercase();
    if lower.contains("not logged in")
        || lower.contains("codex login")
        || lower.contains("unauthorized")
        || lower.contains("unauthenticated")
    {
        return (
            Some(
                "Codex CLI detected; run `codex login` or add chat_gpt_plus to usage.json"
                    .to_owned(),
            ),
            None,
        );
    }
    let clean_err = match failure {
        AppServerParseFailure::RpcError(msg) | AppServerParseFailure::InvalidResponse(msg) => {
            msg.clone()
        }
        AppServerParseFailure::NoResponse(msg) => {
            if clean_stderr.is_empty() {
                msg.clone()
            } else {
                clean_stderr
            }
        }
    };
    (None, Some(clean_err))
}

enum LiveProbeOutcome {
    Snapshot(ProviderSnapshot),
    Failed {
        hint: Option<String>,
        err: Option<String>,
    },
    NotFound,
}

fn probe_app_server(
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    top_project: Option<&str>,
    top_model: Option<&str>,
    detected_path: Option<&str>,
) -> LiveProbeOutcome {
    match cmd.run_stdin_until(
        "codex",
        &["app-server"],
        APP_SERVER_REQUESTS,
        &is_rate_limits_response_line,
        CODEX_APP_SERVER_TIMEOUT_MS,
    ) {
        Ok(out) => match parse_app_server_rate_limits(&out.stdout) {
            Ok(limits) => {
                let now_secs = clock.now_unix_secs();
                build_codex_snapshot(
                    &limits,
                    top_project,
                    top_model,
                    detected_path.map(str::to_owned),
                    now_secs,
                    now_secs,
                )
                .map_or_else(
                    || LiveProbeOutcome::Failed {
                        hint: None,
                        err: Some(
                            "`codex app-server` response had no active quota windows".to_owned(),
                        ),
                    },
                    LiveProbeOutcome::Snapshot,
                )
            }
            Err(failure) => {
                let (hint, err) = classify_app_server_failure(&failure, &out.stderr);
                if let Some(err_msg) = &err {
                    tracing::warn!(
                        provider = "chatgpt-plus",
                        reason = %err_msg,
                        "live codex app-server parse failed"
                    );
                }
                LiveProbeOutcome::Failed { hint, err }
            }
        },
        Err(CommandError::NotFound(_)) => LiveProbeOutcome::NotFound,
        Err(err) => {
            tracing::warn!(
                provider = "chatgpt-plus",
                error = %err,
                "live codex app-server invocation failed"
            );
            LiveProbeOutcome::Failed {
                hint: None,
                err: Some(err.to_string()),
            }
        }
    }
}

/// Probes `ChatGPT` Plus / Codex CLI via live `codex app-server` RPC, falling back to `~/.codex/sessions/**/rollout-*.jsonl` and `usage.json`.
#[must_use]
pub fn probe_with_cache(
    fs: &dyn FileSystem,
    cmd: &dyn CommandRunner,
    clock: &dyn Clock,
    cache: &CacheLoad,
) -> ProviderSnapshot {
    let Some(home) = fs.home_dir() else {
        return make_unconfigured(
            ProviderId::ChatGptPlus,
            SourceHealth::Missing,
            None,
            "No HOME directory available",
        );
    };

    let codex_dir = join_path(home, &[".codex"]);
    let exists = fs.is_dir(&codex_dir);
    let detected_path = exists.then(|| codex_dir.clone());
    let local_rollout = if exists {
        read_latest_rollout(fs, &codex_dir)
    } else {
        Ok(None)
    };
    let top_project = local_rollout
        .as_ref()
        .ok()
        .and_then(|r| r.as_ref())
        .and_then(|r| r.top_project.as_deref());
    let top_model = local_rollout
        .as_ref()
        .ok()
        .and_then(|r| r.as_ref())
        .and_then(|r| r.top_model.as_deref());

    let (cli_hint, mut cli_err) =
        match probe_app_server(cmd, clock, top_project, top_model, detected_path.as_deref()) {
            LiveProbeOutcome::Snapshot(snapshot) => return snapshot,
            LiveProbeOutcome::Failed { hint, err } => (hint, err),
            LiveProbeOutcome::NotFound => (None, None),
        };

    // Re-read wall clock after potentially slow app-server probing so windows that expired in flight are dropped.
    let fallback_now = clock.now_unix_secs();
    match local_rollout {
        Ok(Some(parsed))
            if cli_hint.is_none()
                && (cli_err.is_none()
                    || has_live_rollout_window(&parsed.rate_limits, fallback_now)) =>
        {
            if let Some(mut snapshot) = build_codex_snapshot(
                &parsed.rate_limits,
                parsed.top_project.as_deref(),
                parsed.top_model.as_deref(),
                detected_path.clone(),
                parsed.observed_at,
                fallback_now,
            ) {
                if !has_live_rollout_window(&parsed.rate_limits, fallback_now) {
                    snapshot.source_health = SourceHealth::SnapshotCache;
                }
                return snapshot;
            }
        }
        Err(err) if cli_err.is_none() && cli_hint.is_none() => {
            cli_err = Some(err.to_string());
        }
        Ok(_) | Err(_) => {}
    }

    if let Some(cached) = resolve_cache_fallback(
        ProviderId::ChatGptPlus,
        cache,
        detected_path.as_deref(),
        clock,
    ) {
        return cached;
    }

    if let Some(reason) = cli_err {
        return make_degraded(ProviderId::ChatGptPlus, detected_path, &reason);
    }

    if let Some(hint) = cli_hint {
        return make_unconfigured(
            ProviderId::ChatGptPlus,
            SourceHealth::DetectedNoApi,
            detected_path,
            &hint,
        );
    }

    if detected_path.is_some() {
        return make_unconfigured(
            ProviderId::ChatGptPlus,
            SourceHealth::DetectedNoApi,
            detected_path,
            "Codex CLI detected (~/.codex); awaiting live rate limits or rollout telemetry",
        );
    }

    make_unconfigured(
        ProviderId::ChatGptPlus,
        SourceHealth::Missing,
        None,
        "Install Codex CLI (~/.codex) or add chat_gpt_plus to usage.json",
    )
}

#[cfg(test)]
mod tests {
    use super::{is_rate_limits_response_line, probe_with_cache, sanitize_single_line};
    use crate::cache::CacheLoad;
    use pace_core::{
        CommandError, CommandOutput, CommandRunner, FileSystem, FsError, PaceStatus, ProviderState,
        SourceHealth, VirtualClock, WindowKind,
    };
    use std::collections::BTreeMap;

    struct StubFs {
        home: String,
        dirs: BTreeMap<String, Vec<String>>,
        files: BTreeMap<String, (u64, String)>,
    }

    impl StubFs {
        fn normalize(path: &str) -> String {
            path.replace('\\', "/")
        }
    }

    impl FileSystem for StubFs {
        fn home_dir(&self) -> Option<&str> {
            Some(&self.home)
        }
        fn cache_dir(&self) -> Option<String> {
            Some(format!("{}/.cache", self.home))
        }
        fn config_dir(&self) -> Option<String> {
            Some(format!("{}/.config", self.home))
        }
        fn data_dir(&self) -> Option<String> {
            Some(format!("{}/.local/share", self.home))
        }
        fn is_dir(&self, path: &str) -> bool {
            self.dirs.contains_key(&Self::normalize(path))
        }
        fn mtime_unix_secs(&self, path: &str) -> Result<u64, FsError> {
            self.files
                .get(&Self::normalize(path))
                .map(|(m, _)| *m)
                .ok_or_else(|| FsError::NotFound(path.to_owned()))
        }
        fn read_to_string(&self, path: &str) -> Result<String, FsError> {
            self.files
                .get(&Self::normalize(path))
                .map(|(_, s)| s.clone())
                .ok_or_else(|| FsError::NotFound(path.to_owned()))
        }
        fn read_head(&self, path: &str, max_bytes: usize) -> Result<String, FsError> {
            let s = self.read_to_string(path)?;
            Ok(s.chars().take(max_bytes).collect())
        }
        fn read_bytes_bounded(
            &self,
            _path: &str,
            _max_bytes: usize,
        ) -> Result<(Vec<u8>, bool), FsError> {
            Ok((Vec::new(), false))
        }
        fn read_tail(&self, path: &str, max_bytes: usize) -> Result<String, FsError> {
            let s = self.read_to_string(path)?;
            if s.len() <= max_bytes {
                Ok(s)
            } else {
                Ok(s[s.len() - max_bytes..].to_owned())
            }
        }
        fn read_tail_filtered(
            &self,
            _path: &str,
            _max_scan_bytes: usize,
            _needle: &str,
            _max_out_bytes: usize,
        ) -> Result<Vec<String>, FsError> {
            Ok(Vec::new())
        }
        fn list_dir(&self, dir_path: &str) -> Result<Vec<String>, FsError> {
            self.dirs
                .get(&Self::normalize(dir_path))
                .cloned()
                .ok_or_else(|| FsError::NotFound(dir_path.to_owned()))
        }
    }

    struct StubCmd {
        res: Result<CommandOutput, CommandError>,
    }

    impl CommandRunner for StubCmd {
        fn run(
            &self,
            program: &str,
            _args: &[&str],
            _timeout_ms: u64,
        ) -> Result<CommandOutput, CommandError> {
            Err(CommandError::NotFound(program.to_owned()))
        }

        fn run_stdin_until(
            &self,
            _program: &str,
            _args: &[&str],
            _stdin_payload: &str,
            stop_predicate: &dyn Fn(&str) -> bool,
            _timeout_ms: u64,
        ) -> Result<CommandOutput, CommandError> {
            if let Ok(out) = &self.res {
                assert!(out.stdout.lines().any(stop_predicate));
            }
            self.res.clone()
        }
    }

    fn base_fs_with_rollouts(
        primary_resets_at: u64,
        secondary_resets_at: u64,
        used_pct: f64,
    ) -> StubFs {
        let rollout = format!(
            "{{\"type\":\"session_meta\",\"payload\":{{\"cwd\":\"/home/matt/repos/pace\",\"model\":\"gpt-6.2-sol\"}}}}\n\
             {{\"type\":\"event_msg\",\"timestamp\":\"2026-12-15T20:00:00Z\",\"payload\":{{\"type\":\"token_count\",\"rate_limits\":{{\"primary\":{{\"used_percent\":{used_pct},\"window_minutes\":300,\"resets_at\":{primary_resets_at}}},\"secondary\":{{\"used_percent\":10.0,\"window_minutes\":10080,\"resets_at\":{secondary_resets_at}}}}}}}}}\n"
        );
        let mut dirs = BTreeMap::new();
        dirs.insert("/h/.codex".to_owned(), vec!["sessions".to_owned()]);
        dirs.insert("/h/.codex/sessions".to_owned(), vec!["2026".to_owned()]);
        dirs.insert("/h/.codex/sessions/2026".to_owned(), vec!["12".to_owned()]);
        dirs.insert(
            "/h/.codex/sessions/2026/12".to_owned(),
            vec!["15".to_owned()],
        );
        dirs.insert(
            "/h/.codex/sessions/2026/12/15".to_owned(),
            vec!["rollout-1.jsonl".to_owned()],
        );
        let mut files = BTreeMap::new();
        files.insert(
            "/h/.codex/sessions/2026/12/15/rollout-1.jsonl".to_owned(),
            (1_797_360_000, rollout),
        );
        StubFs {
            home: "/h".to_owned(),
            dirs,
            files,
        }
    }

    #[test]
    fn live_codex_app_server_overrides_stale_rollout_and_keeps_attribution()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_369_500;
        let fs = base_fs_with_rollouts(now - 5_000, now - 1_000, 0.0);
        let rpc_stdout = format!(
            "{{\"id\":1,\"result\":{{\"codexHome\":\"/h/.codex\"}}}}\n\
             {{\"id\":2,\"result\":{{\"rateLimits\":{{\"limitId\":\"codex\",\"primary\":{{\"usedPercent\":100,\"windowDurationMins\":300,\"resetsAt\":{}}},\"secondary\":{{\"usedPercent\":80,\"windowDurationMins\":10080,\"resetsAt\":{}}},\"planType\":\"plus\"}}}}}}\n",
            now + 7_600,
            now + 425_000
        );
        let cmd = StubCmd {
            res: Ok(CommandOutput {
                exit_code: 0,
                stdout: rpc_stdout,
                stderr: String::new(),
            }),
        };
        let clock = VirtualClock::new(now);
        let snap = probe_with_cache(&fs, &cmd, &clock, &CacheLoad::Missing);
        assert_eq!(snap.source_health, SourceHealth::LiveLocal);
        let ProviderState::Active {
            windows,
            top_attribution,
            ..
        } = snap.state
        else {
            return Err("expected active snapshot from live codex app-server".into());
        };
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].kind, WindowKind::Rolling5h);
        assert_eq!(windows[0].used.percent_rounded(), 100);
        assert!(matches!(windows[0].pace, PaceStatus::Exhausted));
        assert_eq!(windows[1].kind, WindowKind::Weekly7d);
        assert_eq!(windows[1].used.percent_rounded(), 80);
        let Some(attr) = top_attribution else {
            return Err("expected rollout attribution".into());
        };
        assert_eq!(attr.top_project.as_str(), "pace");
        assert_eq!(attr.top_model.as_str(), "gpt-6.2-sol");
        Ok(())
    }

    #[test]
    fn codex_not_found_falls_back_to_local_rollout_and_rpc_error_degrades()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_369_500;
        let fs = base_fs_with_rollouts(now + 3_600, now + 400_000, 42.0);
        assert!(fs.is_dir(r"/h\.codex\sessions"));
        assert!(fs.list_dir(r"/h\.codex\sessions\2026\12\15").is_ok());
        assert!(
            fs.mtime_unix_secs(r"/h\.codex\sessions\2026\12\15\rollout-1.jsonl")
                .is_ok()
        );
        assert!(
            fs.read_to_string(r"/h\.codex\sessions\2026\12\15\rollout-1.jsonl")
                .is_ok()
        );
        let not_found = StubCmd {
            res: Err(CommandError::NotFound("codex".to_owned())),
        };
        let clock = VirtualClock::new(now);
        let rollout_snap = probe_with_cache(&fs, &not_found, &clock, &CacheLoad::Missing);
        let ProviderState::Active { windows, .. } = rollout_snap.state else {
            return Err("expected local rollout fallback when codex binary absent".into());
        };
        assert_eq!(windows[0].used.percent_rounded(), 42);

        let expired_fs = base_fs_with_rollouts(now - 5_000, now - 1_000, 0.0);
        let rpc_err = StubCmd {
            res: Ok(CommandOutput {
                exit_code: 0,
                stdout: "{\"id\":2,\"error\":{\"message\":\"upstream usage endpoint failed\"}}\n"
                    .to_owned(),
                stderr: String::new(),
            }),
        };
        let degraded = probe_with_cache(&expired_fs, &rpc_err, &clock, &CacheLoad::Missing);
        assert!(matches!(degraded.state, ProviderState::Degraded { .. }));
        Ok(())
    }

    #[test]
    fn app_server_handles_nullable_fields_and_ignores_server_request_id_2()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_369_500;
        let fs = base_fs_with_rollouts(now - 5_000, now - 1_000, 0.0);
        let server_req =
            "{\"id\":2,\"method\":\"item/commandExecution/requestApproval\",\"params\":{}}\n";
        let nullable_resp = "{\"id\":2,\"result\":{\"rateLimits\":{\"primary\":{\"usedPercent\":25,\"windowDurationMins\":10080,\"resetsAt\":null},\"planType\":\"plus\"},\"rateLimitsByLimitId\":null}}\n";
        assert!(!is_rate_limits_response_line(server_req.trim()));
        assert!(is_rate_limits_response_line(nullable_resp.trim()));

        let cmd = StubCmd {
            res: Ok(CommandOutput {
                exit_code: 0,
                stdout: format!("{server_req}{nullable_resp}"),
                stderr: String::new(),
            }),
        };
        let clock = VirtualClock::new(now);
        let snap = probe_with_cache(&fs, &cmd, &clock, &CacheLoad::Missing);
        let ProviderState::Active {
            plan_label,
            windows,
            sparkline,
            ..
        } = snap.state
        else {
            return Err("expected active snapshot with nullable fields".into());
        };
        assert_eq!(plan_label.as_str(), "ChatGPT Plus");
        assert_eq!(sparkline, Vec::<u8>::new());
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].kind, WindowKind::Weekly7d);
        assert_eq!(windows[0].used.percent_rounded(), 25);
        assert!(matches!(windows[0].pace, PaceStatus::Unknown));

        let prolite_resp = format!(
            "{{\"id\":2,\"result\":{{\"rateLimits\":{{\"primary\":{{\"usedPercent\":0,\"windowDurationMins\":10080,\"resetsAt\":{}}},\"secondary\":null,\"planType\":\"prolite\"}}}}}}\n",
            now + 603_000
        );
        let prolite_cmd = StubCmd {
            res: Ok(CommandOutput {
                exit_code: 0,
                stdout: prolite_resp,
                stderr: String::new(),
            }),
        };
        let prolite_snap = probe_with_cache(&fs, &prolite_cmd, &clock, &CacheLoad::Missing);
        let ProviderState::Active {
            plan_label: prolite_plan,
            windows: prolite_wins,
            sparkline: prolite_spark,
            ..
        } = prolite_snap.state
        else {
            return Err("expected active prolite snapshot".into());
        };
        assert_eq!(prolite_plan.as_str(), "ChatGPT Pro Lite");
        assert_eq!(prolite_wins.len(), 1);
        assert_eq!(prolite_wins[0].kind, WindowKind::Weekly7d);
        assert_eq!(prolite_spark, Vec::<u8>::new());
        Ok(())
    }

    #[test]
    fn rpc_error_preserved_over_noisy_stderr_redacts_secrets_and_unauth_overrides_expired_rollout()
    -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(
            sanitize_single_line("\x1b[31mfail\x1b[0m Authorization: Bearer tok123"),
            "fail Authorization: Bearer [REDACTED]"
        );
        let standalone_sk = sanitize_single_line("bad key sk-proj-secret123456 in request");
        assert!(standalone_sk.contains("[REDACTED]"));
        assert!(!standalone_sk.contains("sk-proj-secret123456"));
        let standalone_jwt =
            sanitize_single_line("jwt eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjMifQ.sig rejected");
        assert!(standalone_jwt.contains("[REDACTED]"));
        assert!(!standalone_jwt.contains("eyJhbGciOiJIUzI1NiJ9"));

        let now = 1_797_369_500;
        let expired_fs = base_fs_with_rollouts(now - 5_000, now - 1_000, 0.0);
        let cmd = StubCmd {
            res: Ok(CommandOutput {
                exit_code: 0,
                stdout: "{\"id\":2,\"error\":{\"message\":\"\\u001b[31mfail\\u001b[0m Authorization: Bearer sk-proj-secret123456 token=xyz987 cookie: a=b; eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjMifQ.sig\"}}\n".to_owned(),
                stderr: "2026-12-15 INFO benign stderr startup warning\n".to_owned(),
            }),
        };
        let clock = VirtualClock::new(now);
        let degraded = probe_with_cache(&expired_fs, &cmd, &clock, &CacheLoad::Missing);
        let ProviderState::Degraded { reason } = degraded.state else {
            return Err("expected degraded state".into());
        };
        assert!(reason.as_str().contains("fail"));
        assert!(!reason.as_str().contains("benign stderr"));
        assert!(!reason.as_str().contains("[31m"));
        assert!(!reason.as_str().contains("sk-proj-secret123456"));
        assert!(!reason.as_str().contains("xyz987"));
        assert!(!reason.as_str().contains("a=b"));
        assert!(!reason.as_str().contains("eyJhbGciOiJIUzI1NiJ9"));

        let unauth_cmd = StubCmd {
            res: Ok(CommandOutput {
                exit_code: 0,
                stdout: "{\"id\":2,\"error\":{\"message\":\"User not logged in\"}}\n".to_owned(),
                stderr: String::new(),
            }),
        };
        let unconf = probe_with_cache(&expired_fs, &unauth_cmd, &clock, &CacheLoad::Missing);
        let ProviderState::Unconfigured { hint } = unconf.state else {
            return Err("expected unconfigured login hint over expired rollout".into());
        };
        assert!(hint.as_str().contains("codex login"));
        Ok(())
    }

    struct UnreadableRolloutFs(StubFs);

    impl FileSystem for UnreadableRolloutFs {
        fn home_dir(&self) -> Option<&str> {
            self.0.home_dir()
        }
        fn cache_dir(&self) -> Option<String> {
            self.0.cache_dir()
        }
        fn config_dir(&self) -> Option<String> {
            self.0.config_dir()
        }
        fn data_dir(&self) -> Option<String> {
            self.0.data_dir()
        }
        fn is_dir(&self, path: &str) -> bool {
            self.0.is_dir(path)
        }
        fn mtime_unix_secs(&self, path: &str) -> Result<u64, FsError> {
            self.0.mtime_unix_secs(path)
        }
        fn read_to_string(&self, path: &str) -> Result<String, FsError> {
            self.0.read_to_string(path)
        }
        fn read_head(&self, path: &str, max_bytes: usize) -> Result<String, FsError> {
            self.0.read_head(path, max_bytes)
        }
        fn read_bytes_bounded(
            &self,
            path: &str,
            max_bytes: usize,
        ) -> Result<(Vec<u8>, bool), FsError> {
            self.0.read_bytes_bounded(path, max_bytes)
        }
        fn read_tail(&self, path: &str, _max_bytes: usize) -> Result<String, FsError> {
            Err(FsError::ReadFailed {
                path: path.to_owned(),
                reason: "permission denied".to_owned(),
            })
        }
        fn read_tail_filtered(
            &self,
            path: &str,
            max_scan_bytes: usize,
            needle: &str,
            max_out_bytes: usize,
        ) -> Result<Vec<String>, FsError> {
            self.0
                .read_tail_filtered(path, max_scan_bytes, needle, max_out_bytes)
        }
        fn list_dir(&self, dir_path: &str) -> Result<Vec<String>, FsError> {
            self.0.list_dir(dir_path)
        }
    }

    #[test]
    fn redacts_quoted_headers_and_hyphenated_secret_fields() {
        let header_quoted = sanitize_single_line(
            "token=\"xyz987\" api_key='secret123' Cookie: \"session=secret123\" x-api-key: \"hdrsecret\" Authorization: \"Basic dXNlcjpwYXNz\"",
        );
        for leaked in ["xyz987", "secret123", "hdrsecret", "dXNlcjpwYXNz"] {
            assert!(
                !header_quoted.contains(leaked),
                "leaked {leaked} in {header_quoted}"
            );
        }
        assert!(header_quoted.contains("[REDACTED]"));

        let json_quoted = sanitize_single_line(
            "{\"x-api-key\": \"mysecretvalue\", \"Authorization\": \"Basic am9objpkb2U=\", \"accessToken\": \"tok_live_camel\", \"clientSecret\": \"unclosed_secret_trunc",
        );
        for leaked in [
            "mysecretvalue",
            "am9objpkb2U=",
            "tok_live_camel",
            "unclosed_secret_trunc",
        ] {
            assert!(
                !json_quoted.contains(leaked),
                "leaked {leaked} in {json_quoted}"
            );
        }
        assert!(json_quoted.contains("[REDACTED]"));
    }

    #[test]
    fn app_server_empty_rate_limits_falls_back_to_limit_id_and_preserves_drift_and_hint()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_369_500;
        let expired_fs = base_fs_with_rollouts(now - 5_000, now - 1_000, 0.0);
        let clock = VirtualClock::new(now);

        let fallback_bucket_cmd = StubCmd {
            res: Ok(CommandOutput {
                exit_code: 0,
                stdout: format!(
                    "{{\"id\":2,\"result\":{{\"rateLimits\":{{\"primary\":null,\"secondary\":null}},\"rateLimitsByLimitId\":{{\"codex\":{{\"primary\":null,\"secondary\":null}},\"plus\":{{\"primary\":{{\"usedPercent\":35,\"windowDurationMins\":300,\"resetsAt\":{}}}}}}}}}}}\n",
                    now + 3_600
                ),
                stderr: String::new(),
            }),
        };
        let bucket_snap = probe_with_cache(
            &expired_fs,
            &fallback_bucket_cmd,
            &clock,
            &CacheLoad::Missing,
        );
        assert!(matches!(bucket_snap.state, ProviderState::Active { .. }));

        let schema_drift_cmd = StubCmd {
            res: Ok(CommandOutput {
                exit_code: 0,
                stdout:
                    "{\"id\":2,\"result\":{\"rateLimits\":{\"primary\":null,\"secondary\":null}}}\n"
                        .to_owned(),
                stderr: "2026-12-15 INFO benign startup chatter\n".to_owned(),
            }),
        };
        let drift_degraded =
            probe_with_cache(&expired_fs, &schema_drift_cmd, &clock, &CacheLoad::Missing);
        let ProviderState::Degraded { reason } = drift_degraded.state else {
            return Err("expected degraded state on empty rateLimits".into());
        };
        assert!(reason.as_str().contains("no active quota windows"));
        assert!(!reason.as_str().contains("benign startup chatter"));

        let unauth_cmd = StubCmd {
            res: Ok(CommandOutput {
                exit_code: 0,
                stdout: "{\"id\":2,\"error\":{\"message\":\"User not logged in\"}}\n".to_owned(),
                stderr: String::new(),
            }),
        };
        let io_err_fs = UnreadableRolloutFs(expired_fs);
        let unauth_with_io_err =
            probe_with_cache(&io_err_fs, &unauth_cmd, &clock, &CacheLoad::Missing);
        let ProviderState::Unconfigured { hint } = unauth_with_io_err.state else {
            return Err("expected login hint despite unreadable rollout path".into());
        };
        assert!(hint.as_str().contains("codex login"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_rollout_quota_fallback_remains_active_with_project()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_369_500;
        let tmp = tempfile::TempDir::new()?;
        let sess_dir = tmp.path().join(".codex/sessions/2026/12/15");
        std::fs::create_dir_all(&sess_dir)?;
        let real = sess_dir.join("real.jsonl");
        let link = sess_dir.join("rollout-test.jsonl");
        let body = format!(
            concat!(
                r#"{{"type":"session_meta","payload":{{"cwd":"/src/pace"}}}}"#,
                "\n",
                r#"{{"type":"event_msg","payload":{{"type":"token_count","rate_limits":{{"primary":{{"used_percent":42.0,"window_minutes":300,"resets_at":{}}},"secondary":{{"used_percent":12.0,"window_minutes":10080,"resets_at":{}}}}}}}}}"#,
                "\n"
            ),
            now + 3_600,
            now + 400_000
        );
        std::fs::write(&real, body)?;
        std::os::unix::fs::symlink(&real, &link)?;

        let fs_adapter =
            crate::fs_adapter::RealFileSystem::with_home(tmp.path().to_string_lossy().into_owned());
        let cmd = StubCmd {
            res: Err(CommandError::NotFound("codex".to_owned())),
        };
        let clock = VirtualClock::new(now);
        let snap = probe_with_cache(&fs_adapter, &cmd, &clock, &CacheLoad::Missing);
        assert_eq!(snap.source_health, SourceHealth::LiveLocal);
        let ProviderState::Active {
            top_attribution, ..
        } = snap.state
        else {
            return Err(format!("expected active snapshot, got {:?}", snap.state).into());
        };
        let attr = top_attribution.ok_or("expected rollout attribution")?;
        assert_eq!(attr.top_project.as_str(), "pace");
        Ok(())
    }
}
