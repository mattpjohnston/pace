use pace_core::{DashboardSnapshot, NonEmptyLabel, PaceStatus, ProviderId, Ratio, UsdAmount};
pub use pace_core::{format_token_split, format_tokens_compact, format_tokens_per_min};
use ratatui::{style::Style, text::Span};

/// Qualify a provider with its account only when there are siblings to distinguish.
#[must_use]
pub fn provider_label(
    snapshot: &DashboardSnapshot,
    id: ProviderId,
    name: &str,
    account: Option<&NonEmptyLabel>,
) -> String {
    if let Some(account) = account
        && snapshot
            .providers
            .iter()
            .filter(|p| p.id == id)
            .nth(1)
            .is_some()
    {
        return format!("{name} ({account})");
    }
    name.to_owned()
}

/// Show a pool only when it adds information to the provider label.
#[must_use]
pub fn pool_suffix(pool: Option<&NonEmptyLabel>, provider_short: &str) -> String {
    pool.filter(|label| !label.as_str().eq_ignore_ascii_case(provider_short))
        .map_or_else(String::new, |label| format!("·{label}"))
}

/// Number of terminal cells occupied by a label.
#[must_use]
pub fn display_width(raw: &str) -> usize {
    Span::raw(raw).width()
}

pub(crate) fn truncate_display_width_ellipsis(raw: &str, max_cols: usize) -> String {
    if max_cols == 0 {
        return String::new();
    }
    if display_width(raw) <= max_cols {
        return raw.to_owned();
    }
    if max_cols == 1 {
        return "…".to_owned();
    }
    let budget = max_cols - 1;
    let mut out = String::new();
    let mut used = 0_usize;
    let span = Span::raw(raw);
    for g in span.styled_graphemes(Style::default()) {
        let gw = display_width(g.symbol);
        if used.saturating_add(gw) > budget {
            break;
        }
        out.push_str(g.symbol);
        used = used.saturating_add(gw);
    }
    out.push('…');
    out
}

/// Ellipsize and pad a label to exactly the requested number of terminal cells.
#[must_use]
pub fn fit_column(raw: &str, target_cols: usize) -> String {
    let mut out = truncate_display_width_ellipsis(raw, target_cols);
    let pad = target_cols.saturating_sub(display_width(&out));
    for _ in 0..pad {
        out.push(' ');
    }
    out
}

/// Escape control characters in session-derived model and project names.
#[must_use]
pub fn sanitize_terminal_label(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_control() {
            for esc in ch.escape_default() {
                out.push(esc);
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Reserve the provider suffix before shortening a model name.
#[must_use]
pub fn spend_model_label(model: &str, provider: ProviderId, width: usize) -> String {
    let suffix = format!(" ({})", provider.short_code());
    let model = sanitize_terminal_label(model);
    if width <= display_width(&suffix) {
        return truncate_display_width_ellipsis(&model, width);
    }
    let name = truncate_display_width_ellipsis(&model, width - display_width(&suffix));
    format!("{name}{suffix}")
}

/// Formats optional seconds into a compact human-readable duration (`3d 4h`, `1h 42m`, `<1m`, or `—`).
#[must_use]
pub fn format_duration_opt(total_secs: Option<u64>) -> String {
    total_secs.map_or_else(|| "—".to_owned(), format_duration_compact)
}

/// Formats seconds into a compact human-readable duration (`3d 4h`, `1h 42m`, `55m`, `<1m`).
#[must_use]
pub fn format_duration_compact(total_secs: u64) -> String {
    if total_secs < 60 {
        return "<1m".to_owned();
    }
    let days = total_secs / 86_400;
    let hours = (total_secs % 86_400) / 3_600;
    let mins = (total_secs % 3_600) / 60;

    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {mins:02}m")
    } else {
        format!("{mins}m")
    }
}

/// Formats a [`PaceStatus`] into a concise single-chunk verdict string.
#[must_use]
pub fn format_pace_verdict(pace: &PaceStatus, used: Ratio) -> String {
    match pace {
        PaceStatus::OnPace { headroom } => pace_core::format_on_pace_verdict(*headroom),
        PaceStatus::EarlyBurst => "early burst".to_owned(),
        PaceStatus::BurningHot {
            projected_exhaustion_secs: Some(eta),
            ..
        } => {
            let eta_text = format_duration_compact(*eta);
            format!("out in ~{eta_text} !")
        }
        PaceStatus::BurningHot {
            projected_exhaustion_secs: None,
            ..
        } => "burst at reset !".to_owned(),
        PaceStatus::Exhausted => "exhausted x".to_owned(),
        PaceStatus::Unknown => {
            if used.to_ppm() == 0 {
                "idle".to_owned()
            } else {
                "reset unknown".to_owned()
            }
        }
    }
}

#[must_use]
pub fn format_pace_verdict_with_reset(
    pace: &PaceStatus,
    used: Ratio,
    has_known_reset: bool,
) -> String {
    match pace {
        PaceStatus::Unknown if used.to_ppm() > 0 && has_known_reset => "pace unknown".to_owned(),
        _ => format_pace_verdict(pace, used),
    }
}

/// Formats a [`PaceStatus`] compactly without headroom delta for cramped narrow columns.
#[must_use]
pub fn format_pace_verdict_compact(
    pace: &PaceStatus,
    used: Ratio,
    has_known_reset: bool,
) -> String {
    match pace {
        PaceStatus::OnPace { .. } => "on pace".to_owned(),
        _ => format_pace_verdict_with_reset(pace, used, has_known_reset),
    }
}

/// Formats a non-negative USD figure compactly (`$0.00`, `<$0.01`, `$14.20`, `$1,240`).
#[must_use]
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "finite clamped positive USD value converted to integer microdollars/whole dollars"
)]
pub fn format_usd_compact(usd: f64) -> String {
    if !usd.is_finite() || usd <= 0.0 {
        return "$0.00".to_owned();
    }
    if usd < 0.005 {
        return "<$0.01".to_owned();
    }
    if usd < 1_000.0 {
        let micro = (usd * 1_000_000.0).round() as u64;
        let cents = micro.saturating_add(5_000) / 10_000;
        if cents < 100_000 {
            return format!("${}.{:02}", cents / 100, cents % 100);
        }
    }
    let whole = usd.round().min(9_000_000_000_000_000.0) as u64;
    let digits = whole.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 + 1);
    out.push('$');
    let len = digits.len();
    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (len - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Formats a [`UsdAmount`] budget limit compactly (`$10`, `$2.50`, or `$2.505`).
#[must_use]
pub fn format_usd_budget_limit(amount: UsdAmount) -> String {
    let units = amount.to_tenth_cents();
    if units.is_multiple_of(10_000) {
        return format!("${}", units / 10_000);
    }
    let whole = units / 10_000;
    let frac = units % 10_000;
    if frac.is_multiple_of(100) {
        format!("${whole}.{:02}", frac / 100)
    } else {
        let raw = format!("{frac:04}");
        format!("${whole}.{}", raw.trim_end_matches('0'))
    }
}

/// Formats a spent/limit USD budget pair (`$5.00/$10`, `$1.25/$2.50`) using half-up cent rounding.
#[must_use]
pub fn format_usd_budget_pair(spent: UsdAmount, budget: UsdAmount) -> String {
    let cents = spent.to_tenth_cents().saturating_add(50) / 100;
    format!(
        "${}.{:02}/{}",
        cents / 100,
        cents % 100,
        format_usd_budget_limit(budget)
    )
}

#[cfg(test)]
mod tests {
    use super::{format_usd_budget_limit, format_usd_budget_pair, format_usd_compact};
    use pace_core::UsdAmount;

    #[test]
    fn format_usd_compact_uses_shared_half_up_rounding() {
        assert_eq!(format_usd_compact(0.0), "$0.00");
        assert_eq!(format_usd_compact(0.004_999), "<$0.01");
        assert_eq!(format_usd_compact(0.005), "$0.01");
        assert_eq!(format_usd_compact(0.015), "$0.02");
        assert_eq!(format_usd_compact(0.125), "$0.13");
        assert_eq!(format_usd_compact(0.135), "$0.14");
        assert_eq!(format_usd_compact(999.994), "$999.99");
        assert_eq!(format_usd_compact(999.995), "$1,000");
        assert_eq!(format_usd_compact(1_240.5), "$1,241");
    }

    #[test]
    fn format_usd_budget_handles_whole_fractional_and_sub_cent_limits()
    -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(format_usd_budget_limit(UsdAmount::new(10.0)?), "$10");
        assert_eq!(format_usd_budget_limit(UsdAmount::new(2.5)?), "$2.50");
        assert_eq!(format_usd_budget_limit(UsdAmount::new(2.505)?), "$2.505");
        assert_eq!(format_usd_budget_limit(UsdAmount::new(0.0001)?), "$0.0001");
        assert_eq!(
            format_usd_budget_pair(UsdAmount::new(5.0)?, UsdAmount::new(10.0)?),
            "$5.00/$10"
        );
        assert_eq!(
            format_usd_budget_pair(UsdAmount::new(1.25)?, UsdAmount::new(2.5)?),
            "$1.25/$2.50"
        );
        // Half-up cent rounding matches Chromium/JS BulletBar formatting (1.125 -> $1.13).
        assert_eq!(
            format_usd_budget_pair(UsdAmount::new(1.125)?, UsdAmount::new(2.505)?),
            "$1.13/$2.505"
        );
        Ok(())
    }
}
