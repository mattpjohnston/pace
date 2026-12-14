pub mod setup;
pub mod update_cmd;

use clap::ValueEnum;
use pace_core::{DashboardSnapshot, PaceStatus, ProviderState, SourceHealth};
use pace_tui::format_duration_opt;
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

const fn pace_css_class(pace: &PaceStatus, degraded_count: u8) -> &'static str {
    match pace {
        PaceStatus::BurningHot { .. } => "burning-hot",
        PaceStatus::Exhausted => "exhausted",
        PaceStatus::OnPace { .. } => {
            if degraded_count > 0 {
                "degraded"
            } else {
                "on-pace"
            }
        }
        PaceStatus::Unknown => {
            if degraded_count > 0 {
                "degraded"
            } else {
                "idle"
            }
        }
    }
}

fn build_tooltip_lines(snapshot: &DashboardSnapshot) -> String {
    let mut lines = Vec::new();
    for p in &snapshot.providers {
        match &p.state {
            ProviderState::Active { windows, .. } => {
                for w in windows {
                    let pool = w
                        .pool_label
                        .as_ref()
                        .map_or_else(String::new, |lbl| format!("·{lbl}"));
                    let reset = format_duration_opt(w.resets_in_secs);
                    let marker = match w.pace {
                        PaceStatus::BurningHot { .. } => " !",
                        PaceStatus::Exhausted => " x",
                        PaceStatus::OnPace { .. } | PaceStatus::Unknown => "",
                    };
                    lines.push(format!(
                        "{} {}{}: {}% (resets {}){}",
                        p.short_code,
                        w.kind.short_label(),
                        pool,
                        w.used.percent_rounded(),
                        reset,
                        marker
                    ));
                }
            }
            ProviderState::Degraded { reason } => {
                lines.push(format!("! {} degraded: {reason}", p.short_code));
            }
            ProviderState::Unconfigured { .. } => {}
        }
    }
    if lines.is_empty() {
        "No active AI quota providers configured".to_owned()
    } else {
        lines.join("\n")
    }
}

fn format_bottleneck_label(b: &pace_core::BottleneckSummary) -> String {
    let pool = b
        .pool_label
        .as_ref()
        .map_or_else(String::new, |lbl| format!("·{lbl}"));
    format!(
        "{}{} {}",
        b.provider_short,
        pool,
        b.window_kind.short_label()
    )
}

fn render_text(snapshot: &DashboardSnapshot) -> String {
    snapshot.bottleneck.as_ref().map_or_else(
        || {
            if snapshot.degraded_count > 0 {
                format!("pace: ! {} degraded", snapshot.degraded_count)
            } else {
                format!(
                    "pace: idle ({}/{} active)",
                    snapshot.active_count, snapshot.total_providers
                )
            }
        },
        |b| {
            let reset = format_duration_opt(b.resets_in_secs);
            let flag = match b.pace {
                PaceStatus::BurningHot { .. } => " [HOT]",
                PaceStatus::Exhausted => " [EXHAUSTED]",
                PaceStatus::OnPace { .. } => "",
                PaceStatus::Unknown => " [?]",
            };
            let degraded_note = if snapshot.degraded_count > 0 {
                format!(" (+{} degraded)", snapshot.degraded_count)
            } else {
                String::new()
            };
            format!(
                "{} {}% · resets {}{}{}",
                format_bottleneck_label(b),
                b.used_percent,
                reset,
                flag,
                degraded_note
            )
        },
    )
}

fn render_waybar(snapshot: &DashboardSnapshot) -> Result<String, serde_json::Error> {
    let payload = snapshot.bottleneck.as_ref().map_or_else(
        || WaybarPayload {
            text: if snapshot.degraded_count > 0 {
                format!("! {} degraded", snapshot.degraded_count)
            } else {
                "AI idle".to_owned()
            },
            tooltip: build_tooltip_lines(snapshot),
            class: if snapshot.degraded_count > 0 {
                "degraded"
            } else {
                "idle"
            },
            percentage: 0,
        },
        |b| {
            let reset = format_duration_opt(b.resets_in_secs);
            let marker = match b.pace {
                PaceStatus::BurningHot { .. } => " !",
                PaceStatus::Exhausted => " x",
                PaceStatus::OnPace { .. } => "",
                PaceStatus::Unknown => " ?",
            };
            let degraded = if snapshot.degraded_count > 0 {
                format!(" +{}!", snapshot.degraded_count)
            } else {
                String::new()
            };
            WaybarPayload {
                text: format!(
                    "{} {}% · {}{}{}",
                    b.provider_short, b.used_percent, reset, marker, degraded
                ),
                tooltip: build_tooltip_lines(snapshot),
                class: pace_css_class(&b.pace, snapshot.degraded_count),
                percentage: b.used_percent,
            }
        },
    );
    serde_json::to_string(&payload)
}

fn render_tmux(snapshot: &DashboardSnapshot) -> String {
    snapshot.bottleneck.as_ref().map_or_else(
        || {
            if snapshot.degraded_count > 0 {
                format!(
                    "#[fg=colour214,bold]! {} degraded#[default]",
                    snapshot.degraded_count
                )
            } else {
                "#[fg=colour244]AI idle#[default]".to_owned()
            }
        },
        |b| {
            let reset = format_duration_opt(b.resets_in_secs);
            let degraded = if snapshot.degraded_count > 0 {
                format!(" +{}!", snapshot.degraded_count)
            } else {
                String::new()
            };
            match b.pace {
                PaceStatus::BurningHot { .. } => format!(
                    "#[fg=colour214,bold]{} {}% · {} !{degraded}#[default]",
                    b.provider_short, b.used_percent, reset
                ),
                PaceStatus::Exhausted => format!(
                    "#[fg=colour196,bold]{} {}% · {} x{degraded}#[default]",
                    b.provider_short, b.used_percent, reset
                ),
                PaceStatus::OnPace { .. } => {
                    let style = if snapshot.degraded_count > 0 {
                        "#[fg=colour214,bold]"
                    } else {
                        "#[fg=colour249]"
                    };
                    format!(
                        "{style}{} {}% · {reset}{degraded}#[default]",
                        b.provider_short, b.used_percent
                    )
                }
                PaceStatus::Unknown => {
                    let style = if snapshot.degraded_count > 0 {
                        "#[fg=colour214,bold]"
                    } else {
                        "#[fg=colour249]"
                    };
                    format!(
                        "{style}{} {}% · {reset} ?{degraded}#[default]",
                        b.provider_short, b.used_percent
                    )
                }
            }
        },
    )
}

fn render_starship(snapshot: &DashboardSnapshot) -> String {
    snapshot.bottleneck.as_ref().map_or_else(
        || {
            if snapshot.degraded_count > 0 {
                format!("ai:!{}", snapshot.degraded_count)
            } else {
                "ai:idle".to_owned()
            }
        },
        |b| {
            let reset = format_duration_opt(b.resets_in_secs);
            let badge = match b.pace {
                PaceStatus::BurningHot { .. } => "!",
                PaceStatus::Exhausted => "x",
                PaceStatus::OnPace { .. } => "",
                PaceStatus::Unknown => "?",
            };
            let degraded = if snapshot.degraded_count > 0 {
                format!("+{}!", snapshot.degraded_count)
            } else {
                String::new()
            };
            format!(
                "{} {}% {reset}{badge}{degraded}",
                b.provider_short, b.used_percent
            )
        },
    )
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
        OutputFormat::Text => Ok(render_text(snapshot)),
        OutputFormat::Waybar => render_waybar(snapshot),
        OutputFormat::Tmux => Ok(render_tmux(snapshot)),
        OutputFormat::Starship => Ok(render_starship(snapshot)),
    }
}

/// Renders diagnostic status for every Tier-1 provider (`pace doctor`).
#[must_use]
pub fn render_doctor(snapshot: &DashboardSnapshot) -> String {
    let mut lines = vec![format!(
        "pace doctor — schema v{} ({}/{} active, {} degraded)",
        snapshot.schema_version,
        snapshot.active_count,
        snapshot.total_providers,
        snapshot.degraded_count
    )];

    for p in &snapshot.providers {
        let health = match p.source_health {
            SourceHealth::LiveLocal => "live-local",
            SourceHealth::WebSession => "web-session",
            SourceHealth::BrowserExtension => "browser-extension",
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
            "  {:<12} [{:<17}] path={} — {}",
            p.id.cli_slug(),
            health,
            path,
            detail
        ));
    }

    lines.join("\n")
}
