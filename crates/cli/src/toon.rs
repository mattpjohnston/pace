use crate::{pace_slug, quota_model_slug, source_health_slug, window_kind_slug};
use pace_core::{
    BottleneckSummary, CreditBalanceEntry, DashboardSnapshot, NonEmptyLabel, ProviderId,
    ProviderState, QuotaWindow, RefreshAttemptKind, UsdAmount, format_currency_balance,
    snapshot_ref_now,
};

const fn provider_status_slug(state: &ProviderState) -> &'static str {
    match state {
        ProviderState::Active { .. } => "active",
        ProviderState::Degraded { .. } => "degraded",
        ProviderState::Unconfigured { .. } => "unconfigured",
    }
}

const fn refresh_attempt_kind_slug(kind: RefreshAttemptKind) -> &'static str {
    match kind {
        RefreshAttemptKind::Ok => "ok",
        RefreshAttemptKind::AuthExpired => "auth_expired",
        RefreshAttemptKind::NeedsAttention => "needs_attention",
        RefreshAttemptKind::KeychainDenied => "keychain_denied",
        RefreshAttemptKind::RateLimited => "rate_limited",
        RefreshAttemptKind::TransientError => "transient_error",
        RefreshAttemptKind::Stale => "stale",
        RefreshAttemptKind::DisconnectIncomplete => "disconnect_incomplete",
    }
}

const fn is_disallowed_control(ch: char) -> bool {
    matches!(ch, '\u{2028}' | '\u{2029}') || ch.is_control()
}

fn is_ascii_numeric_literal(value: &str) -> bool {
    let bytes = value.as_bytes();
    let mut i = usize::from(matches!(bytes.first(), Some(b'-' | b'+')));
    let int_start = i;
    while bytes.get(i).is_some_and(u8::is_ascii_digit) {
        i += 1;
    }
    if i == int_start {
        return false;
    }
    if bytes.get(i) == Some(&b'.') {
        i += 1;
        let frac_start = i;
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        if i == frac_start {
            return false;
        }
    }
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(bytes.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        let exp_start = i;
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        if i == exp_start {
            return false;
        }
    }
    i == bytes.len()
}

fn needs_toon_quoting(value: &str) -> bool {
    if value.is_empty()
        || value.starts_with('-')
        || value.starts_with('#')
        || matches!(value, "null" | "true" | "false")
        || value.trim() != value
        || value.parse::<f64>().is_ok_and(f64::is_finite)
        || is_ascii_numeric_literal(value)
    {
        return true;
    }
    value.chars().any(|ch| {
        matches!(
            ch,
            ',' | ':' | '"' | '\\' | '[' | ']' | '{' | '}' | '\n' | '\r' | '\t'
        ) || is_disallowed_control(ch)
    })
}

/// Encodes a string scalar for Token-Oriented Object Notation (`TOON`) output.
///
/// Leaves safe scalars unquoted and wraps ambiguous or special strings in double quotes using
/// TOON's five escape sequences (`\\`, `\"`, `\n`, `\r`, `\t`). Any other control character that
/// TOON cannot escape is replaced with a single space inside the quoted value so tabular rows
/// remain strictly single-line and valid TOON.
#[must_use]
pub fn encode_toon_scalar(value: &str) -> String {
    if !needs_toon_quoting(value) {
        return value.to_owned();
    }
    let mut out = String::with_capacity(value.len() + 2);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if is_disallowed_control(c) => out.push(' '),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn format_opt_str(value: Option<&str>) -> String {
    value.map_or_else(|| "null".to_owned(), encode_toon_scalar)
}

fn format_opt_label(value: Option<&NonEmptyLabel>) -> String {
    format_opt_str(value.map(NonEmptyLabel::as_str))
}

fn format_opt_u64(value: Option<u64>) -> String {
    value.map_or_else(|| "null".to_owned(), |v| v.to_string())
}

const fn format_bool(value: bool) -> &'static str {
    if value { "true" } else { "false" }
}

const fn format_opt_bool(value: Option<bool>) -> &'static str {
    match value {
        Some(v) => format_bool(v),
        None => "null",
    }
}

fn format_usd_amount(amount: UsdAmount) -> String {
    let units = amount.to_tenth_cents();
    let whole = units / 10_000;
    let frac = units % 10_000;
    if frac == 0 {
        return whole.to_string();
    }
    let frac_padded = format!("{frac:04}");
    let frac_trimmed = frac_padded.trim_end_matches('0');
    format!("{whole}.{frac_trimmed}")
}

fn format_opt_usd_amount(value: Option<UsdAmount>) -> String {
    value.map_or_else(|| "null".to_owned(), format_usd_amount)
}

fn push_bottleneck(lines: &mut Vec<String>, bottleneck: Option<&BottleneckSummary>) {
    let Some(b) = bottleneck else {
        lines.push("bottleneck: null".to_owned());
        return;
    };
    lines.push("bottleneck:".to_owned());
    lines.push(format!(
        "  provider: {}",
        encode_toon_scalar(b.provider_id.wire_id())
    ));
    lines.push(format!(
        "  pool: {}",
        format_opt_label(b.pool_label.as_ref())
    ));
    lines.push(format!("  window: {}", window_kind_slug(b.window_kind)));
    lines.push(format!("  used_pct: {}", b.used_percent));
    lines.push(format!("  resets_in: {}", format_opt_u64(b.resets_in_secs)));
    lines.push(format!("  pace: {}", pace_slug(b.pace)));
    lines.push(format!(
        "  health: {}",
        b.source_health.map_or("null", source_health_slug)
    ));
    lines.push(format!(
        "  obs_id: {}",
        format_opt_label(b.observation_id.as_ref())
    ));
    lines.push(format!(
        "  account: {}",
        format_opt_label(b.account_label.as_ref())
    ));
    lines.push(format!(
        "  observed_at: {}",
        format_opt_u64(b.observed_at_unix_secs)
    ));
}

fn push_credit_balances_table(
    lines: &mut Vec<String>,
    active_balances: &[(ProviderId, Option<&NonEmptyLabel>, &CreditBalanceEntry)],
) {
    if active_balances.is_empty() {
        return;
    }
    lines.push(format!(
        "credit_balances[{}]{{provider,account,currency,remaining,note,observed_at}}:",
        active_balances.len()
    ));
    for (provider_id, account, bal) in active_balances {
        let remaining = bal
            .remaining
            .map(|r| format_currency_balance(bal.currency.as_str(), r));
        lines.push(format!(
            "  {},{},{},{},{},{}",
            encode_toon_scalar(provider_id.wire_id()),
            format_opt_label(*account),
            encode_toon_scalar(bal.currency.as_str()),
            format_opt_str(remaining.as_deref()),
            format_opt_label(bal.note.as_ref()),
            format_opt_u64(bal.observed_at_unix_secs),
        ));
    }
}

type ActiveWindowRow<'a> = (ProviderId, Option<&'a NonEmptyLabel>, &'a QuotaWindow);
type ActiveBalanceRow<'a> = (
    ProviderId,
    Option<&'a NonEmptyLabel>,
    &'a CreditBalanceEntry,
);

fn push_providers_table<'a>(
    lines: &mut Vec<String>,
    snapshot: &'a DashboardSnapshot,
    ref_now: u64,
) -> (Vec<ActiveWindowRow<'a>>, Vec<ActiveBalanceRow<'a>>) {
    lines.push(format!(
        "providers[{}]{{id,status,health,plan,account,account_active,attempt,resets_avail,note,quota_model}}:",
        snapshot.providers.len()
    ));
    let mut active_windows = Vec::new();
    let mut active_balances = Vec::new();
    for p in &snapshot.providers {
        let plan = match &p.state {
            ProviderState::Active {
                plan_label,
                windows,
                ..
            } => {
                for w in windows {
                    active_windows.push((p.id, p.account_label.as_ref(), w));
                }
                for b in &p.credit_balances {
                    active_balances.push((p.id, p.account_label.as_ref(), b));
                }
                Some(plan_label.as_str())
            }
            ProviderState::Degraded { .. } | ProviderState::Unconfigured { .. } => None,
        };
        let attempt = p
            .last_attempt
            .as_ref()
            .map(|att| refresh_attempt_kind_slug(att.kind));
        let resets_avail = p
            .reset_tokens
            .as_ref()
            .filter(|rt| rt.is_active_at(ref_now))
            .map_or(0, |rt| rt.available_count);
        let note = match &p.state {
            ProviderState::Degraded { reason } => p
                .last_attempt
                .as_ref()
                .filter(|att| att.kind == RefreshAttemptKind::DisconnectIncomplete)
                .and_then(|att| att.detail.as_ref())
                .map(NonEmptyLabel::as_str)
                .or_else(|| Some(reason.as_str())),
            ProviderState::Active { .. } | ProviderState::Unconfigured { .. } => p
                .last_attempt
                .as_ref()
                .filter(|att| att.is_failure())
                .and_then(|att| att.detail.as_ref())
                .map(NonEmptyLabel::as_str),
        };
        let quota_model = p.quota_model.map_or("null", quota_model_slug);
        lines.push(format!(
            "  {},{},{},{},{},{},{},{},{},{}",
            encode_toon_scalar(p.id.wire_id()),
            provider_status_slug(&p.state),
            source_health_slug(p.source_health),
            format_opt_str(plan),
            format_opt_label(p.account_label.as_ref()),
            format_opt_bool(p.account_active),
            format_opt_str(attempt),
            resets_avail,
            format_opt_str(note),
            quota_model,
        ));
    }
    (active_windows, active_balances)
}

fn push_windows_table(lines: &mut Vec<String>, active_windows: &[ActiveWindowRow<'_>]) {
    lines.push(format!(
        "windows[{}]{{provider,account,kind,pool,window_secs,used_pct,resets_in,resets_at,pace,observed_at,cost_usd,budget_usd,is_local_budget}}:",
        active_windows.len()
    ));
    for &(provider_id, account, win) in active_windows {
        lines.push(format!(
            "  {},{},{},{},{},{},{},{},{},{},{},{},{}",
            encode_toon_scalar(provider_id.wire_id()),
            format_opt_label(account),
            window_kind_slug(win.kind),
            format_opt_label(win.pool_label.as_ref()),
            win.window_secs.as_secs(),
            win.used.percent_rounded(),
            format_opt_u64(win.resets_in_secs),
            format_opt_u64(win.resets_at_unix_secs),
            pace_slug(win.pace),
            format_opt_u64(win.observed_at_unix_secs),
            format_opt_usd_amount(win.cost_usd),
            format_opt_usd_amount(win.budget_usd),
            format_bool(win.is_local_budget),
        ));
    }
}

/// Renders a [`DashboardSnapshot`] in Token-Oriented Object Notation (`TOON`).
#[must_use]
pub fn render_toon(snapshot: &DashboardSnapshot) -> String {
    let ref_now = snapshot_ref_now(snapshot);
    let mut lines = Vec::new();

    lines.push(format!("schema_version: {}", snapshot.schema_version));
    lines.push(format!("captured_at: {}", snapshot.captured_at_unix_secs));
    if let Some(evaluated_at) = snapshot.evaluated_at_unix_secs {
        lines.push(format!("evaluated_at: {evaluated_at}"));
    }
    lines.push(format!("active: {}", snapshot.active_count));
    lines.push(format!("degraded: {}", snapshot.degraded_count));
    lines.push(format!("total: {}", snapshot.total_providers));

    push_bottleneck(&mut lines, snapshot.bottleneck.as_ref());

    let (active_windows, active_balances) = push_providers_table(&mut lines, snapshot, ref_now);
    push_windows_table(&mut lines, &active_windows);
    push_credit_balances_table(&mut lines, &active_balances);

    lines.join("\n")
}
