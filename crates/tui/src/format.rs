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
