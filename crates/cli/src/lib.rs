use clap::ValueEnum;
use pace_core::{DashboardSnapshot, PaceStatus, ProviderState, SourceHealth};
use pace_tui::format_duration_compact;
use serde::Serialize;

/// Supported output formats for `pace status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    /// Human-readable single-line Layer 0 summary.
    Text,
    /// Full structured `DashboardSnapshot` JSON.
    Json,
    /// Waybar custom module JSON (`text`, `tooltip`, `class`, `percentage`).
    Waybar,
    /// tmux status-right formatted string.
    Tmux,
    /// Minimal prompt segment for Starship / shell prompts.
    Starship,
}

#[derive(Debug, Serialize)]
struct WaybarPayload {
    text: String,
    tooltip: String,
    class: &'static str,
    percentage: u8,
}

const fn pace_css_class(pace: &PaceStatus) -> &'static str {
    match pace {
        PaceStatus::OnPace { .. } => "on-pace",
        PaceStatus::BurningHot { .. } => "burning-hot",
        PaceStatus::Exhausted => "exhausted",
        PaceStatus::Unknown => "idle",
    }
}

fn build_tooltip_lines(snapshot: &DashboardSnapshot) -> String {
    let mut lines = Vec::new();
    for p in &snapshot.providers {
        if let ProviderState::Active { windows, .. } = &p.state
            && let Some(primary) = windows.first()
        {
            let reset = format_duration_compact(primary.resets_in_secs);
            lines.push(format!(
                "{} {}: {}% (resets {})",
                p.short_code,
                primary.kind.short_label(),
                primary.used.percent_rounded(),
                reset
            ));
        }
    }
    if lines.is_empty() {
        "No active AI quota providers configured".to_owned()
    } else {
        lines.join("\n")
    }
}

/// Renders a [`DashboardSnapshot`] for Layer 0 ambient surfaces (`waybar`, `tmux`, `starship`, `text`, `json`).
///
/// # Errors
///
/// Returns [`serde_json::Error`] if JSON serialization fails.
pub fn render_status(
    snapshot: &DashboardSnapshot,
    format: OutputFormat,
) -> Result<String, serde_json::Error> {
    match format {
        OutputFormat::Json => serde_json::to_string_pretty(snapshot),
        OutputFormat::Text => Ok(snapshot.bottleneck.as_ref().map_or_else(
            || {
                format!(
                    "pace: idle ({}/{} active)",
                    snapshot.active_count, snapshot.total_providers
                )
            },
            |b| {
                let reset = format_duration_compact(b.resets_in_secs);
                let flag = match b.pace {
                    PaceStatus::BurningHot { .. } => " [HOT]",
                    PaceStatus::Exhausted => " [EXHAUSTED]",
                    PaceStatus::OnPace { .. } | PaceStatus::Unknown => "",
                };
                format!(
                    "{} {} {}% · resets {}{}",
                    b.provider_short,
                    b.window_kind.short_label(),
                    b.used_percent,
                    reset,
                    flag
                )
            },
        )),
        OutputFormat::Waybar => {
            let payload = snapshot.bottleneck.as_ref().map_or_else(
                || WaybarPayload {
                    text: "AI idle".to_owned(),
                    tooltip: build_tooltip_lines(snapshot),
                    class: "idle",
                    percentage: 0,
                },
                |b| {
                    let reset = format_duration_compact(b.resets_in_secs);
                    let marker = match b.pace {
                        PaceStatus::BurningHot { .. } => " !",
                        PaceStatus::Exhausted => " x",
                        PaceStatus::OnPace { .. } | PaceStatus::Unknown => "",
                    };
                    WaybarPayload {
                        text: format!(
                            "{} {}% · {}{}",
                            b.provider_short, b.used_percent, reset, marker
                        ),
                        tooltip: build_tooltip_lines(snapshot),
                        class: pace_css_class(&b.pace),
                        percentage: b.used_percent,
                    }
                },
            );
            serde_json::to_string(&payload)
        }
        OutputFormat::Tmux => Ok(snapshot.bottleneck.as_ref().map_or_else(
            || "#[fg=colour244]AI idle#[default]".to_owned(),
            |b| {
                let reset = format_duration_compact(b.resets_in_secs);
                match b.pace {
                    PaceStatus::BurningHot { .. } => format!(
                        "#[fg=colour214,bold]{} {}% · {}#[default]",
                        b.provider_short, b.used_percent, reset
                    ),
                    PaceStatus::Exhausted => format!(
                        "#[fg=colour196,bold]{} 100% · {}#[default]",
                        b.provider_short, reset
                    ),
                    PaceStatus::OnPace { .. } | PaceStatus::Unknown => format!(
                        "#[fg=colour249]{} {}% · {}#[default]",
                        b.provider_short, b.used_percent, reset
                    ),
                }
            },
        )),
        OutputFormat::Starship => Ok(snapshot.bottleneck.as_ref().map_or_else(
            || "ai:idle".to_owned(),
            |b| {
                let badge = match b.pace {
                    PaceStatus::BurningHot { .. } => "!",
                    PaceStatus::Exhausted => "x",
                    PaceStatus::OnPace { .. } | PaceStatus::Unknown => "",
                };
                format!("{} {}%{}", b.provider_short, b.used_percent, badge)
            },
        )),
    }
}

/// Renders diagnostic status for every Tier-1 provider (`pace doctor`).
#[must_use]
pub fn render_doctor(snapshot: &DashboardSnapshot) -> String {
    let mut lines = vec![format!(
        "pace doctor — schema v{} ({}/{} active)",
        snapshot.schema_version, snapshot.active_count, snapshot.total_providers
    )];

    for p in &snapshot.providers {
        let health = match p.source_health {
            SourceHealth::LiveLocal => "live-local",
            SourceHealth::SnapshotCache => "snapshot-cache",
            SourceHealth::DetectedNoApi => "detected-no-api",
            SourceHealth::Missing => "missing",
            SourceHealth::ParseError => "parse-error",
        };
        let path = p.detected_path.as_deref().unwrap_or("-");
        let detail = match &p.state {
            ProviderState::Active {
                plan_label,
                windows,
                ..
            } => format!("{plan_label} ({} windows)", windows.len()),
            ProviderState::Unconfigured { hint } => hint.to_string(),
            ProviderState::Degraded { reason } => reason.to_string(),
        };
        lines.push(format!(
            "  {:<12} [{:<15}] path={} — {}",
            p.id.cli_slug(),
            health,
            path,
            detail
        ));
    }

    lines.join("\n")
}
