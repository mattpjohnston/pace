use crate::cache::{
    parse_claude_cedar_ember_value, parse_codex_reset_credits_value,
    parse_google_banked_resets_value, parse_grok_reset_tokens_value, parse_rfc3339_unix,
};
use crate::web_telemetry::{
    MAX_WEB_TELEMETRY_WINDOWS, WEB_TELEMETRY_SCHEMA_VERSION, WebTelemetryFile,
    WebTelemetryResetTokens, WebTelemetrySource, WebTelemetryWindow, sanitize_telemetry_text,
    supports_web_connector,
};
use pace_core::{ProviderId, Ratio, ResetTokensSummary, UsdAmount, WindowDuration, WindowKind};
use serde::Deserialize;

fn summary_to_web_reset_tokens(summary: ResetTokensSummary) -> WebTelemetryResetTokens {
    WebTelemetryResetTokens {
        available_count: summary.available_count,
        usable_now: summary.usable_now,
        requires_limit: summary.requires_limit,
        earliest_expires_at_unix_secs: summary.earliest_expires_at_unix_secs,
        scope_label: summary.scope_label.map(|l| l.as_str().to_owned()),
        redeem_hint: summary.redeem_hint.map(|l| l.as_str().to_owned()),
    }
}

/// Maximum serialized byte size accepted from an in-page web extractor message.
pub const MAX_WEB_PAYLOAD_BYTES: usize = 16_384;

/// Parsed outcome of a sanitized JSON payload extracted from a provider web origin.
#[derive(Debug, Clone, PartialEq)]
pub enum ParsedWebPayload {
    /// Normalized non-secret telemetry record ready to persist atomically.
    Telemetry(Box<WebTelemetryFile>),
    /// Session is unauthenticated; interactive login is required.
    AuthRequired(String),
    /// Provider returned an anti-bot/verification challenge gate.
    ChallengeRequired(String),
}

#[derive(Debug, Deserialize)]
struct RawStatusHeader {
    status: String,
    #[serde(default)]
    note: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum RawResetTime {
    Number(f64),
    Iso(String),
}

#[derive(Debug, Deserialize)]
struct ClaudeRawWindow {
    #[serde(default)]
    utilization: Option<f64>,
    #[serde(default)]
    resets_at: Option<RawResetTime>,
}

#[derive(Debug, Deserialize)]
struct ClaudeRawUsage {
    #[serde(default)]
    five_hour: Option<ClaudeRawWindow>,
    #[serde(default)]
    seven_day: Option<ClaudeRawWindow>,
    #[serde(default)]
    seven_day_sonnet: Option<ClaudeRawWindow>,
    #[serde(default)]
    seven_day_opus: Option<ClaudeRawWindow>,
}

#[derive(Debug, Deserialize)]
struct ClaudeRawPayload {
    #[serde(default)]
    plan_hint: Option<String>,
    #[serde(default)]
    usage: Option<ClaudeRawUsage>,
    #[serde(default)]
    cedar_ember: Option<serde_json::Value>,
    #[serde(default)]
    note: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ChatGptRawWindow {
    #[serde(default)]
    used_percent: Option<f64>,
    #[serde(default)]
    limit_window_seconds: Option<f64>,
    #[serde(default)]
    reset_at: Option<RawResetTime>,
    #[serde(default)]
    reset_after_seconds: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct ChatGptRawRateLimit {
    #[serde(default)]
    primary_window: Option<ChatGptRawWindow>,
    #[serde(default)]
    secondary_window: Option<ChatGptRawWindow>,
}

#[derive(Debug, Deserialize)]
struct ChatGptRawPayload {
    #[serde(default)]
    plan_type: Option<String>,
    #[serde(default)]
    primary_window: Option<ChatGptRawWindow>,
    #[serde(default)]
    secondary_window: Option<ChatGptRawWindow>,
    #[serde(default)]
    rate_limit: Option<ChatGptRawRateLimit>,
    #[serde(default, alias = "rateLimitResetCredits")]
    rate_limit_reset_credits: Option<serde_json::Value>,
    #[serde(default)]
    note: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GrokRawPayload {
    #[serde(default)]
    plan_label: Option<String>,
    #[serde(default)]
    remaining_queries: Option<f64>,
    #[serde(default)]
    total_queries: Option<f64>,
    #[serde(default)]
    remaining_tokens: Option<f64>,
    #[serde(default)]
    total_tokens: Option<f64>,
    #[serde(default)]
    used_percent: Option<f64>,
    #[serde(default)]
    window_secs: Option<f64>,
    #[serde(default)]
    reset_after_seconds: Option<f64>,
    #[serde(default)]
    resets_at_unix: Option<f64>,
    #[serde(
        default,
        alias = "resetTokens",
        alias = "reset_credits",
        alias = "resetCredits",
        alias = "banked_resets",
        alias = "bankedResets"
    )]
    reset_tokens: Option<serde_json::Value>,
    #[serde(default)]
    note: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GeminiRawPayload {
    #[serde(default)]
    plan_label: Option<String>,
    #[serde(default)]
    windows: Vec<WebTelemetryWindow>,
    #[serde(
        default,
        alias = "bankedResets",
        alias = "reset_tokens",
        alias = "resetTokens"
    )]
    banked_resets: Option<serde_json::Value>,
    #[serde(default)]
    note: Option<String>,
}

const MAX_DURATION_SECS: f64 = 31_622_400.0;
const MAX_UNIX_EPOCH_SECS: f64 = 253_402_300_799.0;

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "2026-12-14: callers pass finite floored values bounded to [0.0, 253_402_300_799.0]"
)]
const fn finite_bounded_f64_to_u64(value: f64) -> u64 {
    value as u64
}

fn normalize_epoch_secs(raw: f64) -> Option<u64> {
    if !raw.is_finite() || raw <= 0.0 {
        return None;
    }
    let secs = if raw >= 100_000_000_000.0 {
        raw / 1_000.0
    } else {
        raw
    };
    if secs < 1.0 || secs > MAX_UNIX_EPOCH_SECS {
        return None;
    }
    Some(finite_bounded_f64_to_u64(secs.floor()))
}

const fn normalize_reset_after_secs(raw: f64) -> Option<u64> {
    if !raw.is_finite() {
        return None;
    }
    let clamped = raw.clamp(0.0, MAX_DURATION_SECS).floor();
    Some(finite_bounded_f64_to_u64(clamped))
}

fn normalize_duration_secs(raw: f64) -> Option<u64> {
    if !raw.is_finite() || raw < 1.0 {
        return None;
    }
    let clamped = raw.min(MAX_DURATION_SECS).floor();
    Some(finite_bounded_f64_to_u64(clamped))
}

const fn window_kind_for_secs(secs: u64) -> WindowKind {
    if secs <= 21_600 {
        WindowKind::Rolling5h
    } else if secs <= 86_400 {
        WindowKind::DailyApi
    } else if secs <= 604_800 {
        WindowKind::Weekly7d
    } else {
        WindowKind::Monthly
    }
}

fn clean_note(note: Option<&str>, fallback: &str) -> String {
    note.and_then(|s| sanitize_telemetry_text(s, 180))
        .unwrap_or_else(|| fallback.to_owned())
}

fn percent_to_ratio(pct: f64) -> Option<f64> {
    if !pct.is_finite() || pct < 0.0 {
        return None;
    }
    Ratio::clamped(pct / 100.0).ok().map(Ratio::get)
}

fn resolve_raw_reset(raw: Option<&RawResetTime>) -> (Option<u64>, Option<String>) {
    match raw {
        Some(RawResetTime::Number(val)) => (normalize_epoch_secs(*val), None),
        Some(RawResetTime::Iso(iso)) => match parse_rfc3339_unix(iso) {
            Some(ts) if ts > 0 => (Some(ts), None),
            _ => (None, sanitize_telemetry_text(iso, 64)),
        },
        _ => (None, None),
    }
}

fn map_claude_plan_hint(hint: Option<&str>) -> String {
    let sanitized = hint.and_then(|s| sanitize_telemetry_text(s, 48));
    crate::cache::map_claude_plan_label(sanitized.as_deref(), None).to_owned()
}

fn push_claude_window(
    out: &mut Vec<WebTelemetryWindow>,
    raw: Option<&ClaudeRawWindow>,
    kind: WindowKind,
    pool_label: Option<&str>,
    window_secs: u64,
) {
    let Some(metric) = raw else {
        return;
    };
    let Some(used_ratio) = metric.utilization.and_then(percent_to_ratio) else {
        return;
    };
    let (resets_at_unix, resets_at_iso) = resolve_raw_reset(metric.resets_at.as_ref());
    out.push(WebTelemetryWindow {
        kind,
        pool_label: pool_label.map(str::to_owned),
        used_ratio,
        elapsed_ratio: None,
        window_secs: Some(window_secs),
        resets_at_unix,
        resets_at_iso,
        cost_usd: None,
        budget_usd: None,
    });
}

fn parse_claude_payload(
    raw_json: &str,
    now_secs: u64,
    unsupported: bool,
) -> Result<WebTelemetryFile, String> {
    let raw: ClaudeRawPayload =
        serde_json::from_str(raw_json).map_err(|err| format!("invalid Claude payload: {err}"))?;
    let plan_label = map_claude_plan_hint(raw.plan_hint.as_deref());
    let mut windows = Vec::new();
    if !unsupported && let Some(usage) = &raw.usage {
        push_claude_window(
            &mut windows,
            usage.five_hour.as_ref(),
            WindowKind::Rolling5h,
            None,
            WindowDuration::ROLLING_5H.as_secs(),
        );
        push_claude_window(
            &mut windows,
            usage.seven_day.as_ref(),
            WindowKind::Weekly7d,
            None,
            WindowDuration::WEEKLY_7D.as_secs(),
        );
        push_claude_window(
            &mut windows,
            usage.seven_day_sonnet.as_ref(),
            WindowKind::Weekly7d,
            Some("Sonnet"),
            WindowDuration::WEEKLY_7D.as_secs(),
        );
        push_claude_window(
            &mut windows,
            usage.seven_day_opus.as_ref(),
            WindowKind::Weekly7d,
            Some("Opus"),
            WindowDuration::WEEKLY_7D.as_secs(),
        );
    }

    let (error_note, unsupported_note) = if unsupported {
        (
            None,
            Some(clean_note(
                raw.note.as_deref(),
                "Claude web did not expose quota meters for this account yet",
            )),
        )
    } else if windows.is_empty() {
        (
            Some(clean_note(
                raw.note.as_deref(),
                "Claude web usage format changed — click Sync or reconnect",
            )),
            None,
        )
    } else {
        (None, None)
    };

    let reset_tokens = if unsupported || windows.is_empty() {
        None
    } else {
        raw.cedar_ember
            .as_ref()
            .and_then(|ce| parse_claude_cedar_ember_value(ce, now_secs))
            .map(summary_to_web_reset_tokens)
    };

    Ok(WebTelemetryFile {
        schema_version: WEB_TELEMETRY_SCHEMA_VERSION,
        provider: ProviderId::ClaudePro,
        source: WebTelemetrySource::Webview,
        plan_label,
        account_label: None,
        captured_at_unix_secs: now_secs,
        windows,
        error_note,
        unsupported_note,
        reset_tokens,
    })
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum NumericOrString {
    Number(f64),
    String(String),
}

impl NumericOrString {
    fn to_f64(&self) -> Option<f64> {
        match self {
            Self::Number(v) if v.is_finite() => Some(*v),
            Self::Number(_) => None,
            Self::String(s) => s.trim().parse::<f64>().ok().filter(|v| v.is_finite()),
        }
    }
}

#[derive(Debug, Deserialize)]
struct OpenCodeRawWindow {
    #[serde(default)]
    percent: Option<f64>,
    #[serde(default)]
    used_percent: Option<f64>,
    #[serde(default)]
    used_micro_cents: Option<NumericOrString>,
    #[serde(default)]
    limit_micro_cents: Option<NumericOrString>,
    #[serde(default)]
    resets_at: Option<RawResetTime>,
}

#[derive(Debug, Deserialize)]
struct OpenCodeRawPayload {
    #[serde(default)]
    plan_label: Option<String>,
    #[serde(default)]
    ends_at: Option<RawResetTime>,
    #[serde(default)]
    five_hour: Option<OpenCodeRawWindow>,
    #[serde(default)]
    weekly: Option<OpenCodeRawWindow>,
    #[serde(default)]
    monthly: Option<OpenCodeRawWindow>,
    #[serde(default)]
    note: Option<String>,
}

fn map_chatgpt_plan_type(plan_type: Option<&str>) -> String {
    let sanitized = plan_type.and_then(|s| sanitize_telemetry_text(s, 32));
    crate::cache::map_chatgpt_plan_label(sanitized.as_deref()).to_owned()
}

fn map_chatgpt_window(
    raw: Option<&ChatGptRawWindow>,
    default_kind: WindowKind,
    now_secs: u64,
) -> Option<WebTelemetryWindow> {
    let metric = raw?;
    let used_ratio = metric.used_percent.and_then(percent_to_ratio)?;
    let default_secs = match default_kind {
        WindowKind::Rolling5h => WindowDuration::ROLLING_5H.as_secs(),
        WindowKind::Weekly7d => WindowDuration::WEEKLY_7D.as_secs(),
        WindowKind::Monthly | WindowKind::Balance => WindowDuration::MONTHLY_30D.as_secs(),
        WindowKind::DailyApi => WindowDuration::DAILY_24H.as_secs(),
    };
    let secs = metric
        .limit_window_seconds
        .and_then(normalize_duration_secs)
        .unwrap_or(default_secs);
    let kind = window_kind_for_secs(secs);
    let (mut resets_at_unix, resets_at_iso) = resolve_raw_reset(metric.reset_at.as_ref());
    if resets_at_unix.is_none()
        && let Some(after) = metric
            .reset_after_seconds
            .and_then(normalize_reset_after_secs)
    {
        resets_at_unix = Some(now_secs.saturating_add(after));
    }

    Some(WebTelemetryWindow {
        kind,
        pool_label: None,
        used_ratio,
        elapsed_ratio: None,
        window_secs: Some(secs),
        resets_at_unix,
        resets_at_iso,
        cost_usd: None,
        budget_usd: None,
    })
}

fn parse_chatgpt_payload(
    raw_json: &str,
    now_secs: u64,
    unsupported: bool,
) -> Result<WebTelemetryFile, String> {
    let raw: ChatGptRawPayload =
        serde_json::from_str(raw_json).map_err(|err| format!("invalid ChatGPT payload: {err}"))?;
    let plan_label = map_chatgpt_plan_type(raw.plan_type.as_deref());
    let mut windows = Vec::new();
    if !unsupported {
        let primary = raw.primary_window.as_ref().or_else(|| {
            raw.rate_limit
                .as_ref()
                .and_then(|rl| rl.primary_window.as_ref())
        });
        let secondary = raw.secondary_window.as_ref().or_else(|| {
            raw.rate_limit
                .as_ref()
                .and_then(|rl| rl.secondary_window.as_ref())
        });
        if let Some(w) = map_chatgpt_window(primary, WindowKind::Rolling5h, now_secs) {
            windows.push(w);
        }
        if let Some(w) = map_chatgpt_window(secondary, WindowKind::Weekly7d, now_secs) {
            windows.push(w);
        }
    }

    let (error_note, unsupported_note) = if unsupported {
        (
            None,
            Some(clean_note(
                raw.note.as_deref(),
                "ChatGPT web did not expose quota meters for this plan yet",
            )),
        )
    } else if windows.is_empty() {
        (
            Some(clean_note(
                raw.note.as_deref(),
                "ChatGPT web usage format changed — click Sync or reconnect",
            )),
            None,
        )
    } else {
        (None, None)
    };

    let reset_tokens = if unsupported || windows.is_empty() {
        None
    } else {
        raw.rate_limit_reset_credits
            .as_ref()
            .and_then(|rc| parse_codex_reset_credits_value(rc, now_secs))
            .map(summary_to_web_reset_tokens)
    };

    Ok(WebTelemetryFile {
        schema_version: WEB_TELEMETRY_SCHEMA_VERSION,
        provider: ProviderId::ChatGptPlus,
        source: WebTelemetrySource::Webview,
        plan_label,
        account_label: None,
        captured_at_unix_secs: now_secs,
        windows,
        error_note,
        unsupported_note,
        reset_tokens,
    })
}

fn ratio_from_remaining_total(remaining: Option<f64>, total: Option<f64>) -> Option<f64> {
    let (rem, tot) = (remaining?, total?);
    if !rem.is_finite() || !tot.is_finite() || tot <= 0.0 || rem < 0.0 {
        return None;
    }
    let used = 1.0 - (rem / tot).clamp(0.0, 1.0);
    Ratio::clamped(used).ok().map(Ratio::get)
}

fn parse_grok_payload(
    raw_json: &str,
    now_secs: u64,
    unsupported: bool,
) -> Result<WebTelemetryFile, String> {
    let raw: GrokRawPayload =
        serde_json::from_str(raw_json).map_err(|err| format!("invalid Grok payload: {err}"))?;
    let plan_label = raw
        .plan_label
        .as_deref()
        .and_then(|s| sanitize_telemetry_text(s, 48))
        .unwrap_or_else(|| ProviderId::GrokUltra.display_name().to_owned());

    let mut windows = Vec::new();
    if !unsupported {
        let used_ratio = raw
            .used_percent
            .and_then(percent_to_ratio)
            .or_else(|| ratio_from_remaining_total(raw.remaining_queries, raw.total_queries))
            .or_else(|| ratio_from_remaining_total(raw.remaining_tokens, raw.total_tokens));

        if let Some(used) = used_ratio {
            let secs = raw
                .window_secs
                .and_then(normalize_duration_secs)
                .unwrap_or(WindowDuration::WEEKLY_7D.as_secs());
            let kind = window_kind_for_secs(secs);
            let resets_at_unix = raw
                .resets_at_unix
                .and_then(normalize_epoch_secs)
                .or_else(|| {
                    raw.reset_after_seconds
                        .and_then(normalize_reset_after_secs)
                        .map(|s| now_secs.saturating_add(s))
                });

            windows.push(WebTelemetryWindow {
                kind,
                pool_label: None,
                used_ratio: used,
                elapsed_ratio: None,
                window_secs: Some(secs),
                resets_at_unix,
                resets_at_iso: None,
                cost_usd: None,
                budget_usd: None,
            });
        }
    }

    let (error_note, unsupported_note) = if unsupported {
        (
            None,
            Some(clean_note(
                raw.note.as_deref(),
                "Grok web does not expose numeric quota meters yet — click Sync or use Grok CLI",
            )),
        )
    } else if windows.is_empty() {
        (
            Some(clean_note(
                raw.note.as_deref(),
                "Grok web usage format changed — click Sync or reconnect",
            )),
            None,
        )
    } else {
        (None, None)
    };

    let reset_tokens = if unsupported || windows.is_empty() {
        None
    } else {
        raw.reset_tokens
            .as_ref()
            .and_then(|v| parse_grok_reset_tokens_value(v, now_secs))
            .map(summary_to_web_reset_tokens)
    };

    Ok(WebTelemetryFile {
        schema_version: WEB_TELEMETRY_SCHEMA_VERSION,
        provider: ProviderId::GrokUltra,
        source: WebTelemetrySource::Webview,
        plan_label,
        account_label: None,
        captured_at_unix_secs: now_secs,
        windows,
        error_note,
        unsupported_note,
        reset_tokens,
    })
}

fn parse_gemini_payload(
    raw_json: &str,
    now_secs: u64,
    unsupported: bool,
) -> Result<WebTelemetryFile, String> {
    let raw: GeminiRawPayload =
        serde_json::from_str(raw_json).map_err(|err| format!("invalid Gemini payload: {err}"))?;
    let plan_label = raw
        .plan_label
        .as_deref()
        .and_then(|s| sanitize_telemetry_text(s, 48))
        .unwrap_or_else(|| ProviderId::GoogleUltra.display_name().to_owned());

    let mut windows = Vec::new();
    if !unsupported {
        for w in raw.windows.into_iter().take(MAX_WEB_TELEMETRY_WINDOWS) {
            if let Ok(used) = Ratio::clamped(w.used_ratio) {
                let elapsed_ratio = w
                    .elapsed_ratio
                    .and_then(|r| Ratio::clamped(r).ok())
                    .map(Ratio::get);
                let cost_usd = w
                    .cost_usd
                    .and_then(|v| UsdAmount::new(v).ok())
                    .map(UsdAmount::get);
                let budget_usd = w
                    .budget_usd
                    .and_then(|v| UsdAmount::new(v).ok())
                    .map(UsdAmount::get);
                let pool_label = w
                    .pool_label
                    .as_deref()
                    .and_then(|s| sanitize_telemetry_text(s, 32));
                let resets_at_iso = w
                    .resets_at_iso
                    .as_deref()
                    .and_then(|s| sanitize_telemetry_text(s, 64));
                let valid_secs = w.window_secs.filter(|&s| s > 0);
                windows.push(WebTelemetryWindow {
                    kind: w.kind,
                    pool_label,
                    used_ratio: used.get(),
                    elapsed_ratio,
                    window_secs: valid_secs,
                    resets_at_unix: w.resets_at_unix.filter(|&ts| ts > 0),
                    resets_at_iso,
                    cost_usd,
                    budget_usd,
                });
            }
        }
    }

    let (error_note, unsupported_note) = if unsupported {
        (
            None,
            Some(clean_note(
                raw.note.as_deref(),
                "Gemini web does not expose numeric quota meters yet — use agy CLI for live Google AI quotas",
            )),
        )
    } else if windows.is_empty() {
        (
            Some(clean_note(
                raw.note.as_deref(),
                "Gemini web usage format changed — click Sync or reconnect",
            )),
            None,
        )
    } else {
        (None, None)
    };

    let reset_tokens = if unsupported || windows.is_empty() {
        None
    } else {
        raw.banked_resets
            .as_ref()
            .and_then(|v| parse_google_banked_resets_value(v, now_secs))
            .map(summary_to_web_reset_tokens)
    };

    Ok(WebTelemetryFile {
        schema_version: WEB_TELEMETRY_SCHEMA_VERSION,
        provider: ProviderId::GoogleUltra,
        source: WebTelemetrySource::Webview,
        plan_label,
        account_label: None,
        captured_at_unix_secs: now_secs,
        windows,
        error_note,
        unsupported_note,
        reset_tokens,
    })
}

fn push_opencode_window(
    out: &mut Vec<WebTelemetryWindow>,
    raw: Option<&OpenCodeRawWindow>,
    kind: WindowKind,
    window_secs: u64,
    fallback_reset: Option<&RawResetTime>,
) {
    let Some(metric) = raw else {
        return;
    };
    let micro_pair = match (
        metric
            .used_micro_cents
            .as_ref()
            .and_then(NumericOrString::to_f64),
        metric
            .limit_micro_cents
            .as_ref()
            .and_then(NumericOrString::to_f64),
    ) {
        (Some(used), Some(limit)) if used >= 0.0 && limit > 0.0 => Some((used, limit)),
        _ => None,
    };
    let (used_ratio, cost_usd, budget_usd) = if let Some((used, limit)) = micro_pair {
        let Ok(ratio) = Ratio::clamped(used / limit) else {
            return;
        };
        let cost = UsdAmount::new(used / 100_000_000.0)
            .ok()
            .map(UsdAmount::get);
        let budget = UsdAmount::new(limit / 100_000_000.0)
            .ok()
            .map(UsdAmount::get);
        (ratio.get(), cost, budget)
    } else if let Some(ratio) = metric
        .used_percent
        .or(metric.percent)
        .and_then(percent_to_ratio)
    {
        (ratio, None, None)
    } else {
        return;
    };

    let primary_reset = resolve_raw_reset(metric.resets_at.as_ref());
    let (resets_at_unix, resets_at_iso) = if primary_reset.0.is_some() {
        primary_reset
    } else {
        let fallback = resolve_raw_reset(fallback_reset);
        if fallback.0.is_some() || primary_reset.1.is_none() {
            fallback
        } else {
            primary_reset
        }
    };
    out.push(WebTelemetryWindow {
        kind,
        pool_label: None,
        used_ratio,
        elapsed_ratio: None,
        window_secs: Some(window_secs),
        resets_at_unix,
        resets_at_iso,
        cost_usd,
        budget_usd,
    });
}

fn parse_opencode_payload(
    raw_json: &str,
    now_secs: u64,
    unsupported: bool,
) -> Result<WebTelemetryFile, String> {
    let raw: OpenCodeRawPayload =
        serde_json::from_str(raw_json).map_err(|err| format!("invalid OpenCode payload: {err}"))?;
    let plan_label = raw
        .plan_label
        .as_deref()
        .and_then(|s| sanitize_telemetry_text(s, 64))
        .unwrap_or_else(|| ProviderId::OpenCodeGo.display_name().to_owned());

    let mut windows = Vec::new();
    if !unsupported {
        push_opencode_window(
            &mut windows,
            raw.five_hour.as_ref(),
            WindowKind::Rolling5h,
            WindowDuration::ROLLING_5H.as_secs(),
            None,
        );
        push_opencode_window(
            &mut windows,
            raw.weekly.as_ref(),
            WindowKind::Weekly7d,
            WindowDuration::WEEKLY_7D.as_secs(),
            None,
        );
        push_opencode_window(
            &mut windows,
            raw.monthly.as_ref(),
            WindowKind::Monthly,
            WindowDuration::MONTHLY_30D.as_secs(),
            raw.ends_at.as_ref(),
        );
    }

    let (error_note, unsupported_note) = if unsupported {
        (
            None,
            Some(clean_note(
                raw.note.as_deref(),
                "OpenCode web did not expose active OpenCode Go quota meters for this workspace",
            )),
        )
    } else if windows.is_empty() {
        (
            Some(clean_note(
                raw.note.as_deref(),
                "OpenCode web usage format changed — click Sync or reconnect",
            )),
            None,
        )
    } else {
        (None, None)
    };

    Ok(WebTelemetryFile {
        schema_version: WEB_TELEMETRY_SCHEMA_VERSION,
        provider: ProviderId::OpenCodeGo,
        source: WebTelemetrySource::Webview,
        plan_label,
        account_label: None,
        captured_at_unix_secs: now_secs,
        windows,
        error_note,
        unsupported_note,
        reset_tokens: None,
    })
}

/// Parses and validates a sanitized JSON message emitted by an in-page web extractor script.
///
/// # Errors
///
/// Returns an error if `provider` does not support web telemetry, `raw_json` exceeds
/// [`MAX_WEB_PAYLOAD_BYTES`], JSON parsing fails, or the status envelope is invalid.
pub fn parse_web_provider_payload(
    provider: ProviderId,
    raw_json: &str,
    now_secs: u64,
) -> Result<ParsedWebPayload, String> {
    if !supports_web_connector(provider) {
        return Err(format!(
            "provider `{}` does not support web connectors",
            provider.cli_slug()
        ));
    }
    if raw_json.len() > MAX_WEB_PAYLOAD_BYTES {
        return Err(format!(
            "web payload exceeds {MAX_WEB_PAYLOAD_BYTES} byte safety cap"
        ));
    }

    let header: RawStatusHeader = serde_json::from_str(raw_json)
        .map_err(|err| format!("invalid web extractor envelope JSON: {err}"))?;
    let unsupported = match header.status.as_str() {
        "ok" => false,
        "unsupported" => true,
        "auth_required" => {
            return Ok(ParsedWebPayload::AuthRequired(clean_note(
                header.note.as_deref(),
                "Sign in required",
            )));
        }
        "challenge_required" => {
            return Ok(ParsedWebPayload::ChallengeRequired(clean_note(
                header.note.as_deref(),
                "Browser verification required — click Reconnect",
            )));
        }
        other => return Err(format!("unsupported web extractor status `{other}`")),
    };

    let file = match provider {
        ProviderId::ClaudePro => parse_claude_payload(raw_json, now_secs, unsupported)?,
        ProviderId::ChatGptPlus => parse_chatgpt_payload(raw_json, now_secs, unsupported)?,
        ProviderId::GrokUltra => parse_grok_payload(raw_json, now_secs, unsupported)?,
        ProviderId::GoogleUltra => parse_gemini_payload(raw_json, now_secs, unsupported)?,
        ProviderId::OpenCodeGo => parse_opencode_payload(raw_json, now_secs, unsupported)?,
        _ => {
            return Err(format!(
                "provider `{}` does not use web-session extraction",
                provider.cli_slug()
            ));
        }
    };

    Ok(ParsedWebPayload::Telemetry(Box::new(file)))
}

#[cfg(test)]
mod tests {
    use super::{MAX_WEB_PAYLOAD_BYTES, ParsedWebPayload, parse_web_provider_payload};
    use crate::web_telemetry::snapshot_from_web_telemetry;
    use pace_core::{ProviderId, ProviderState, SourceHealth, VirtualClock, WindowKind};

    #[test]
    fn parses_claude_usage_with_multiple_pools_and_degrades_on_schema_drift()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000;
        let payload = r#"{
            "status": "ok",
            "plan_hint": "claude_max",
            "usage": {
                "five_hour": { "utilization": 42.0, "resets_at": "2025-12-06T03:00:00Z" },
                "seven_day": { "utilization": 18.0, "resets_at": 1765500000 },
                "seven_day_sonnet": { "utilization": 9.0, "resets_at": 1765500000 }
            }
        }"#;
        let ParsedWebPayload::Telemetry(file) =
            parse_web_provider_payload(ProviderId::ClaudePro, payload, now)?
        else {
            return Err("expected Telemetry outcome".into());
        };
        assert_eq!(file.plan_label, "Claude Max");
        assert_eq!(file.windows.len(), 3);
        assert_eq!(file.windows[0].kind, WindowKind::Rolling5h);
        assert!((file.windows[0].used_ratio - 0.42).abs() < 1e-6);
        assert_eq!(file.windows[2].pool_label.as_deref(), Some("Sonnet"));

        // Valid status=ok with empty usage degrades cleanly.
        let drift = r#"{"status":"ok","plan_hint":"pro","usage":{}}"#;
        let ParsedWebPayload::Telemetry(drift_file) =
            parse_web_provider_payload(ProviderId::ClaudePro, drift, now)?
        else {
            return Err("expected Telemetry outcome on schema drift".into());
        };
        let clock = VirtualClock::new(now);
        let snap = snapshot_from_web_telemetry(ProviderId::ClaudePro, &drift_file, None, &clock);
        assert!(matches!(snap.state, ProviderState::Degraded { .. }));
        Ok(())
    }

    #[test]
    fn parses_chatgpt_and_handles_auth_challenge_and_oversize()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000;
        let payload = r#"{
            "status": "ok",
            "plan_type": "team",
            "primary_window": { "used_percent": 25.0, "limit_window_seconds": 18000, "reset_after_seconds": 9000 },
            "secondary_window": { "used_percent": 60.0, "limit_window_seconds": 604800, "reset_at": 1765500000 }
        }"#;
        let ParsedWebPayload::Telemetry(file) =
            parse_web_provider_payload(ProviderId::ChatGptPlus, payload, now)?
        else {
            return Err("expected Telemetry outcome".into());
        };
        assert_eq!(file.plan_label, "ChatGPT Team");
        assert_eq!(file.windows.len(), 2);
        assert_eq!(file.windows[0].resets_at_unix, Some(now + 9_000));

        let clock = VirtualClock::new(now);
        let snap = snapshot_from_web_telemetry(ProviderId::ChatGptPlus, &file, None, &clock);
        assert_eq!(snap.source_health, SourceHealth::WebSession);

        assert!(matches!(
            parse_web_provider_payload(
                ProviderId::ChatGptPlus,
                r#"{"status":"auth_required","note":"Session expired"}"#,
                now
            )?,
            ParsedWebPayload::AuthRequired(msg) if msg == "Session expired"
        ));
        assert!(matches!(
            parse_web_provider_payload(
                ProviderId::ChatGptPlus,
                r#"{"status":"challenge_required"}"#,
                now
            )?,
            ParsedWebPayload::ChallengeRequired(_)
        ));

        let oversized = format!(
            r#"{{"status":"ok","note":"{}"}}"#,
            "x".repeat(MAX_WEB_PAYLOAD_BYTES + 10)
        );
        assert!(parse_web_provider_payload(ProviderId::ChatGptPlus, &oversized, now).is_err());
        Ok(())
    }

    #[test]
    fn parses_grok_and_gemini_including_honest_unsupported_degradation()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000;
        let grok = r#"{
            "status": "ok",
            "plan_label": "SuperGrok",
            "remaining_queries": 30,
            "total_queries": 100,
            "window_secs": 7200,
            "reset_after_seconds": 3600
        }"#;
        let ParsedWebPayload::Telemetry(grok_file) =
            parse_web_provider_payload(ProviderId::GrokUltra, grok, now)?
        else {
            return Err("expected Grok Telemetry outcome".into());
        };
        assert_eq!(grok_file.plan_label, "SuperGrok");
        assert_eq!(grok_file.windows[0].kind, WindowKind::Rolling5h);
        assert!((grok_file.windows[0].used_ratio - 0.70).abs() < 1e-6);

        let gemini_unsupported = r#"{"status":"unsupported"}"#;
        let ParsedWebPayload::Telemetry(gemini_file) =
            parse_web_provider_payload(ProviderId::GoogleUltra, gemini_unsupported, now)?
        else {
            return Err("expected Gemini Telemetry outcome".into());
        };
        assert_eq!(gemini_file.windows.len(), 0);
        assert_eq!(gemini_file.error_note, None);
        assert!(
            gemini_file
                .unsupported_note
                .as_deref()
                .is_some_and(|n| n.contains("agy CLI"))
        );

        let clock = VirtualClock::new(now);
        let snap = snapshot_from_web_telemetry(ProviderId::GoogleUltra, &gemini_file, None, &clock);
        assert_eq!(snap.source_health, SourceHealth::DetectedNoApi);
        assert!(matches!(snap.state, ProviderState::Unconfigured { .. }));
        Ok(())
    }

    #[test]
    fn normalizes_float_negative_and_millisecond_timing_and_cadences()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000;
        let chatgpt = r#"{
            "status": "ok",
            "plan_type": "plus",
            "primary_window": {
                "used_percent": 20.0,
                "limit_window_seconds": 86400.0,
                "reset_after_seconds": -5.0
            },
            "secondary_window": {
                "used_percent": 50.0,
                "limit_window_seconds": 2592000.0,
                "reset_at": 1765500000000.0
            }
        }"#;
        let ParsedWebPayload::Telemetry(file) =
            parse_web_provider_payload(ProviderId::ChatGptPlus, chatgpt, now)?
        else {
            return Err("expected ChatGPT Telemetry outcome".into());
        };
        assert_eq!(file.windows[0].kind, WindowKind::DailyApi);
        assert_eq!(file.windows[0].resets_at_unix, Some(now));
        assert_eq!(file.windows[1].kind, WindowKind::Monthly);
        assert_eq!(file.windows[1].resets_at_unix, Some(1_765_500_000));

        // Gemini sanitizes invalid optional fields without discarding valid windows.
        let gemini = r#"{
            "status": "ok",
            "windows": [{
                "kind": "rolling_5h",
                "used_ratio": 0.25,
                "cost_usd": -10.0,
                "window_secs": 18000
            }]
        }"#;
        let ParsedWebPayload::Telemetry(gemini_ok) =
            parse_web_provider_payload(ProviderId::GoogleUltra, gemini, now)?
        else {
            return Err("expected Gemini ok telemetry".into());
        };
        assert_eq!(gemini_ok.windows.len(), 1);
        assert_eq!(gemini_ok.windows[0].cost_usd, None);
        Ok(())
    }

    #[test]
    fn parses_unsupported_404_nested_rate_limit_and_grok_ratio_fallbacks()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000;
        let clock = VirtualClock::new(now);

        for (provider, payload) in [
            (
                ProviderId::ClaudePro,
                r#"{"status":"unsupported","note":"Claude Free has no metered usage endpoint"}"#,
            ),
            (ProviderId::ChatGptPlus, r#"{"status":"unsupported"}"#),
        ] {
            let ParsedWebPayload::Telemetry(file) =
                parse_web_provider_payload(provider, payload, now)?
            else {
                return Err("expected unsupported Telemetry outcome".into());
            };
            assert_eq!(file.windows.len(), 0);
            assert_eq!(file.error_note, None);
            assert!(file.unsupported_note.is_some());
            let snap = snapshot_from_web_telemetry(provider, &file, None, &clock);
            assert_eq!(snap.source_health, SourceHealth::DetectedNoApi);
            assert!(matches!(snap.state, ProviderState::Unconfigured { .. }));
        }

        // ChatGPT nested rate_limit wrapper with primary + secondary windows.
        let nested_chatgpt = r#"{
            "status": "ok",
            "plan_type": "plus",
            "rate_limit": {
                "primary_window": { "used_percent": 35.0, "limit_window_seconds": 18000, "reset_after_seconds": 3600 },
                "secondary_window": { "used_percent": 12.0, "limit_window_seconds": 604800, "reset_at": 1765500000 }
            }
        }"#;
        let ParsedWebPayload::Telemetry(nested_file) =
            parse_web_provider_payload(ProviderId::ChatGptPlus, nested_chatgpt, now)?
        else {
            return Err("expected nested ChatGPT Telemetry outcome".into());
        };
        assert_eq!(nested_file.windows.len(), 2);
        assert_eq!(nested_file.windows[0].kind, WindowKind::Rolling5h);
        assert!((nested_file.windows[0].used_ratio - 0.35).abs() < 1e-6);
        assert_eq!(nested_file.windows[1].kind, WindowKind::Weekly7d);
        assert!((nested_file.windows[1].used_ratio - 0.12).abs() < 1e-6);

        // Grok falls back cleanly to used_percent or remaining_tokens/total_tokens when total_queries <= 0.
        let grok_pct = r#"{
            "status": "ok",
            "remaining_queries": 0,
            "total_queries": 0,
            "used_percent": 45.0,
            "window_secs": 7200
        }"#;
        let ParsedWebPayload::Telemetry(grok_pct_file) =
            parse_web_provider_payload(ProviderId::GrokUltra, grok_pct, now)?
        else {
            return Err("expected Grok used_percent fallback Telemetry outcome".into());
        };
        assert_eq!(grok_pct_file.windows.len(), 1);
        assert!((grok_pct_file.windows[0].used_ratio - 0.45).abs() < 1e-6);

        let grok_tokens = r#"{
            "status": "ok",
            "remaining_queries": -1,
            "total_queries": -5,
            "remaining_tokens": 20,
            "total_tokens": 80,
            "window_secs": 7200
        }"#;
        let ParsedWebPayload::Telemetry(grok_tokens_file) =
            parse_web_provider_payload(ProviderId::GrokUltra, grok_tokens, now)?
        else {
            return Err("expected Grok token fallback Telemetry outcome".into());
        };
        assert_eq!(grok_tokens_file.windows.len(), 1);
        assert!((grok_tokens_file.windows[0].used_ratio - 0.75).abs() < 1e-6);
        Ok(())
    }

    #[test]
    fn parses_opencode_go_micro_cents_and_ends_at_monthly_fallback()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000;
        let payload = r#"{
            "status": "ok",
            "plan_label": "OpenCode Go",
            "ends_at": "2026-12-31T00:00:00Z",
            "five_hour": {
                "used_micro_cents": "0",
                "limit_micro_cents": "1200000000",
                "resets_at": "2026-12-16T05:00:00Z"
            },
            "weekly": {
                "used_micro_cents": "2280000000",
                "limit_micro_cents": "3000000000",
                "resets_at": "2026-12-21T00:00:00Z"
            },
            "monthly": {
                "used_micro_cents": "6000000000",
                "limit_micro_cents": "6000000000"
            }
        }"#;
        let ParsedWebPayload::Telemetry(file) =
            parse_web_provider_payload(ProviderId::OpenCodeGo, payload, now)?
        else {
            return Err("expected OpenCode Telemetry outcome".into());
        };
        assert_eq!(file.plan_label, "OpenCode Go");
        assert_eq!(file.windows.len(), 3);
        assert_eq!(file.windows[0].kind, WindowKind::Rolling5h);
        assert!((file.windows[0].used_ratio - 0.0).abs() < 1e-6);
        assert_eq!(file.windows[1].kind, WindowKind::Weekly7d);
        assert!((file.windows[1].used_ratio - 0.76).abs() < 1e-6);
        assert_eq!(file.windows[1].cost_usd, Some(22.8));
        assert_eq!(file.windows[1].budget_usd, Some(30.0));
        assert_eq!(file.windows[2].kind, WindowKind::Monthly);
        assert!((file.windows[2].used_ratio - 1.0).abs() < 1e-6);
        assert!(file.windows[2].resets_at_unix.is_some());

        // Zero or malformed monthly `resets_at` falls back cleanly to valid `ends_at`.
        for bad_reset in ["0", "\"not-a-timestamp\""] {
            let invalid_reset_payload = format!(
                r#"{{
                    "status": "ok",
                    "ends_at": "2026-12-31T00:00:00Z",
                    "monthly": {{
                        "used_micro_cents": "3000000000",
                        "limit_micro_cents": "6000000000",
                        "resets_at": {bad_reset}
                    }}
                }}"#
            );
            let ParsedWebPayload::Telemetry(fallback_file) =
                parse_web_provider_payload(ProviderId::OpenCodeGo, &invalid_reset_payload, now)?
            else {
                return Err("expected OpenCode fallback Telemetry outcome".into());
            };
            assert_eq!(fallback_file.windows.len(), 1);
            assert_eq!(
                fallback_file.windows[0].resets_at_unix,
                file.windows[2].resets_at_unix
            );
            assert!(fallback_file.windows[0].resets_at_unix.is_some());
        }

        let unsup = r#"{"status":"unsupported","note":"No active OpenCode Go subscription"}"#;
        let ParsedWebPayload::Telemetry(unsup_file) =
            parse_web_provider_payload(ProviderId::OpenCodeGo, unsup, now)?
        else {
            return Err("expected OpenCode unsupported Telemetry outcome".into());
        };
        assert_eq!(unsup_file.windows.len(), 0);
        assert!(unsup_file.unsupported_note.is_some());
        Ok(())
    }

    #[test]
    fn claude_and_chatgpt_web_payloads_parse_reset_tokens_without_ids()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_600_000_u64;
        let claude_payload = serde_json::json!({
            "status": "ok",
            "plan_hint": "max",
            "usage": {
                "five_hour": { "utilization": 40.0, "resets_at": now + 7_200 }
            },
            "cedar_ember": {
                "eligible": true,
                "resets_left_total": 1,
                "next_grant_id": "claude-next-id",
                "grants": [{
                    "id": "claude-grant-id",
                    "resets_left": 1,
                    "ends_at": now + 5_000,
                    "clears": ["five_hour"],
                    "usable_now": true
                }]
            }
        })
        .to_string();
        let ParsedWebPayload::Telemetry(claude_file) =
            parse_web_provider_payload(ProviderId::ClaudePro, &claude_payload, now)?
        else {
            return Err("expected Claude Telemetry".into());
        };
        let crt = claude_file
            .reset_tokens
            .as_ref()
            .ok_or("expected Claude reset_tokens")?;
        assert_eq!(crt.available_count, 1);
        assert_eq!(crt.scope_label.as_deref(), Some("5h"));
        let claude_json = serde_json::to_string(&claude_file)?;
        assert!(!claude_json.contains("claude-grant-id"));
        assert!(!claude_json.contains("claude-next-id"));

        let chatgpt_payload = serde_json::json!({
            "status": "ok",
            "plan_type": "pro",
            "primary_window": { "used_percent": 50.0, "limit_window_seconds": 18_000, "reset_at": now + 3_600 },
            "rate_limit_reset_credits": {
                "available_count": 2,
                "credits": [{
                    "id": "codex-credit-id",
                    "status": "available",
                    "reset_type": "codex_rate_limits",
                    "expires_at": now + 9_000
                }]
            }
        })
        .to_string();
        let ParsedWebPayload::Telemetry(cg_file) =
            parse_web_provider_payload(ProviderId::ChatGptPlus, &chatgpt_payload, now)?
        else {
            return Err("expected ChatGPT Telemetry".into());
        };
        let grt = cg_file
            .reset_tokens
            .as_ref()
            .ok_or("expected ChatGPT reset_tokens")?;
        assert_eq!(grt.available_count, 2);
        assert_eq!(grt.scope_label.as_deref(), Some("Codex limits"));
        let cg_json = serde_json::to_string(&cg_file)?;
        assert!(!cg_json.contains("codex-credit-id"));

        // Malformed optional reset-token fields never discard the primary quota meters.
        let bad_claude = serde_json::json!({
            "status": "ok",
            "usage": { "five_hour": { "utilization": 35.0, "resets_at": now + 3_600 } },
            "cedar_ember": { "eligible": true, "grants": null, "cooldown_until": { "bad": 1 } }
        })
        .to_string();
        let ParsedWebPayload::Telemetry(bad_claude_file) =
            parse_web_provider_payload(ProviderId::ClaudePro, &bad_claude, now)?
        else {
            return Err("expected Claude Telemetry despite malformed cedar_ember".into());
        };
        assert_eq!(bad_claude_file.windows.len(), 1);
        assert!(bad_claude_file.reset_tokens.is_none());

        let bad_cg = serde_json::json!({
            "status": "ok",
            "primary_window": { "used_percent": 40.0, "limit_window_seconds": 18_000, "reset_at": now + 3_600 },
            "rate_limit_reset_credits": { "available_count": "not-a-number", "credits": null }
        })
        .to_string();
        let ParsedWebPayload::Telemetry(bad_cg_file) =
            parse_web_provider_payload(ProviderId::ChatGptPlus, &bad_cg, now)?
        else {
            return Err("expected ChatGPT Telemetry despite malformed reset credits".into());
        };
        assert_eq!(bad_cg_file.windows.len(), 1);
        assert!(bad_cg_file.reset_tokens.is_none());
        Ok(())
    }

    #[test]
    fn grok_and_gemini_web_payloads_parse_reset_tokens_leniently()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_600_000_u64;
        let grok_payload = serde_json::json!({
            "status": "ok",
            "used_percent": 75.0,
            "window_secs": 604_800,
            "reset_after_seconds": 86_400,
            "reset_tokens": [{
                "id": "opaque-grok-web-id",
                "status": "available",
                "expires_at": now + 3_600,
                "label": "Weekly reset"
            }]
        })
        .to_string();
        let ParsedWebPayload::Telemetry(grok_file) =
            parse_web_provider_payload(ProviderId::GrokUltra, &grok_payload, now)?
        else {
            return Err("expected Grok Telemetry".into());
        };
        assert_eq!(
            grok_file.reset_tokens.as_ref().map(|rt| rt.available_count),
            Some(1)
        );
        assert!(!serde_json::to_string(&grok_file)?.contains("opaque-grok-web-id"));

        let bad_grok = serde_json::json!({
            "status": "ok",
            "used_percent": 25.0,
            "reset_tokens": { "bad": true }
        })
        .to_string();
        let ParsedWebPayload::Telemetry(bad_grok_file) =
            parse_web_provider_payload(ProviderId::GrokUltra, &bad_grok, now)?
        else {
            return Err("expected Grok Telemetry despite bad reset_tokens".into());
        };
        assert_eq!(bad_grok_file.windows.len(), 1);
        assert!(bad_grok_file.reset_tokens.is_none());

        let gemini_payload = serde_json::json!({
            "status": "ok",
            "windows": [{ "kind": "rolling_5h", "used_ratio": 0.4, "window_secs": 18_000 }],
            "banked_resets": [{
                "reset_id": "opaque-gemini-web-id",
                "display_label": "Bonus reset",
                "expire_time": { "seconds": now + 7_200 },
                "claimable": true
            }]
        })
        .to_string();
        let ParsedWebPayload::Telemetry(gem_file) =
            parse_web_provider_payload(ProviderId::GoogleUltra, &gemini_payload, now)?
        else {
            return Err("expected Gemini Telemetry".into());
        };
        assert_eq!(
            gem_file.reset_tokens.as_ref().map(|rt| rt.available_count),
            Some(1)
        );
        assert!(!serde_json::to_string(&gem_file)?.contains("opaque-gemini-web-id"));

        let bad_gemini = serde_json::json!({
            "status": "ok",
            "windows": [{ "kind": "rolling_5h", "used_ratio": 0.3, "window_secs": 18_000 }],
            "banked_resets": "bad"
        })
        .to_string();
        let ParsedWebPayload::Telemetry(bad_gem_file) =
            parse_web_provider_payload(ProviderId::GoogleUltra, &bad_gemini, now)?
        else {
            return Err("expected Gemini Telemetry despite bad banked_resets".into());
        };
        assert_eq!(bad_gem_file.windows.len(), 1);
        assert!(bad_gem_file.reset_tokens.is_none());
        Ok(())
    }

    #[test]
    fn web_parsers_use_neutral_fallbacks_when_tier_missing()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let check = |provider: ProviderId, raw: &str, expected: &str| -> Result<(), String> {
            let ParsedWebPayload::Telemetry(file) = parse_web_provider_payload(provider, raw, now)?
            else {
                return Err(format!("expected Telemetry for {provider:?}"));
            };
            assert_eq!(file.plan_label, expected);
            Ok(())
        };
        check(
            ProviderId::ClaudePro,
            r#"{"status":"ok","plan_hint":"user_profile","usage":{"five_hour":{"utilization":20.0}}}"#,
            "Claude",
        )?;
        check(
            ProviderId::ChatGptPlus,
            r#"{"status":"ok","plan_type":"unknown","primary_window":{"used_percent":20.0}}"#,
            "ChatGPT",
        )?;
        check(
            ProviderId::GoogleUltra,
            r#"{"status":"unsupported"}"#,
            "Google AI",
        )?;
        check(
            ProviderId::OpenCodeGo,
            r#"{"status":"ok","monthly":{"percent":25.0}}"#,
            "OpenCode",
        )?;
        check(ProviderId::GrokUltra, r#"{"status":"unsupported"}"#, "Grok")?;
        Ok(())
    }
}
