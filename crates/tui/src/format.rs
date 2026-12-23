use pace_core::{PaceStatus, Ratio};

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
        PaceStatus::OnPace { .. } => "on pace".to_owned(),
        PaceStatus::BurningHot {
            projected_exhaustion_secs,
            ..
        } => {
            let eta = format_duration_compact(*projected_exhaustion_secs);
            format!("out in ~{eta} !")
        }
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

/// Formats a token count into compact human-readable form (`850`, `18.4K`, `420K`, `12.6M`, `1.4B`).
#[must_use]
pub fn format_tokens_compact(tokens: u64) -> String {
    if tokens < 1_000 {
        return tokens.to_string();
    }
    if tokens < 99_950 {
        let tenths = (tokens + 50) / 100;
        return format!("{}.{}K", tenths / 10, tenths % 10);
    }
    if tokens < 999_500 {
        let k = (tokens + 500) / 1_000;
        return format!("{k}K");
    }
    if tokens < 99_950_000 {
        let tenths = (tokens + 50_000) / 100_000;
        return format!("{}.{}M", tenths / 10, tenths % 10);
    }
    if tokens < 999_500_000 {
        let m = (tokens + 500_000) / 1_000_000;
        return format!("{m}M");
    }
    let tenths = tokens.saturating_add(50_000_000) / 100_000_000;
    format!("{}.{}B", tenths / 10, tenths % 10)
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

#[cfg(test)]
mod tests {
    use super::format_usd_compact;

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
}
