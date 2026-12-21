pub mod setup;
pub mod update_cmd;

use clap::ValueEnum;
use pace_core::{DashboardSnapshot, ObservedWarning, PaceStatus, ProviderState, SourceHealth};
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
                        w.kind.duration_label(Some(w.window_secs.as_secs())),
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
        b.window_kind.duration_label(b.window_secs)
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

const fn source_health_slug(health: SourceHealth) -> &'static str {
    match health {
        SourceHealth::LiveLocal => "live-local",
        SourceHealth::WebSession => "web-session",
        SourceHealth::BrowserExtension => "browser-extension",
        SourceHealth::SnapshotCache => "snapshot-cache",
        SourceHealth::DetectedNoApi => "detected-no-api",
        SourceHealth::Missing => "missing",
        SourceHealth::ParseError => "parse-error",
    }
}

fn format_inspect_timing(
    warning: &ObservedWarning,
    evaluated_at: u64,
    basis: &str,
    now_unix_secs: u64,
) -> String {
    let reset = format_duration_opt(warning.window.resets_in_secs);
    let verdict = match warning.window.pace {
        PaceStatus::OnPace { .. } => "on pace".to_owned(),
        PaceStatus::BurningHot {
            projected_exhaustion_secs,
            ..
        } => format!(
            "out in ~{}",
            format_duration_opt(Some(projected_exhaustion_secs))
        ),
        PaceStatus::Exhausted => "exhausted".to_owned(),
        PaceStatus::Unknown => {
            if warning.window.used.to_ppm() == 0 {
                "idle".to_owned()
            } else {
                "reset unknown".to_owned()
            }
        }
    };
    let reset_anchor = warning.window.resets_at_unix_secs.or_else(|| {
        warning
            .window
            .resets_in_secs
            .map(|r| evaluated_at.saturating_add(r))
    });
    match reset_anchor {
        Some(reset_at) if now_unix_secs >= reset_at => {
            let elapsed_since_reset = now_unix_secs.saturating_sub(reset_at);
            format!(
                "reset {} ago ({basis}: resets {reset} · {verdict})",
                format_duration_opt(Some(elapsed_since_reset))
            )
        }
        Some(reset_at) if now_unix_secs > evaluated_at => {
            let remaining = reset_at.saturating_sub(now_unix_secs);
            format!(
                "resets {} ({basis}: {verdict})",
                format_duration_opt(Some(remaining))
            )
        }
        _ => format!("resets {reset} · {verdict}"),
    }
}

/// Renders a secret-free retained or current [`ObservedWarning`] for `pace inspect`.
///
/// # Errors
///
/// Returns [`serde_json::Error`] if JSON serialization fails.
pub fn render_inspect(
    warning: &ObservedWarning,
    now_unix_secs: u64,
    json: bool,
) -> Result<String, serde_json::Error> {
    if json {
        return serde_json::to_string_pretty(warning);
    }
    let account = warning
        .account_label
        .as_ref()
        .map_or("unknown", pace_core::NonEmptyLabel::as_str);
    let pool = warning
        .window
        .pool_label
        .as_ref()
        .map_or_else(String::new, |p| format!("·{p}"));
    let observed_at = warning
        .window
        .observed_at_unix_secs
        .unwrap_or(warning.captured_at_unix_secs);
    let evaluated_at = warning
        .evaluated_at_unix_secs
        .unwrap_or(warning.captured_at_unix_secs);
    let has_distinct_eval = warning
        .evaluated_at_unix_secs
        .is_some_and(|ts| ts != warning.captured_at_unix_secs);
    let basis = if has_distinct_eval {
        "at evaluation"
    } else {
        "at capture"
    };
    let window_timing = format_inspect_timing(warning, evaluated_at, basis, now_unix_secs);
    let age_secs = now_unix_secs.saturating_sub(observed_at);
    let stale_note = if warning.source_health == SourceHealth::SnapshotCache || age_secs >= 300 {
        " [stale]"
    } else {
        ""
    };
    let eval_note = if has_distinct_eval {
        format!(", evaluated {evaluated_at}")
    } else {
        String::new()
    };
    let mut lines = vec![
        format!(
            "{} — {} ({})",
            warning.observation_id, warning.plan_label, warning.display_name
        ),
        format!("  Account:  {account}"),
        format!(
            "  Window:   {}{} · {}% used · {window_timing}",
            warning
                .window
                .kind
                .duration_label(Some(warning.window.window_secs.as_secs())),
            pool,
            warning.window.used.percent_rounded()
        ),
        format!(
            "  Source:   {}{stale_note} (observed {observed_at}, {} ago{eval_note})",
            source_health_slug(warning.source_health),
            format_duration_opt(Some(age_secs))
        ),
    ];
    if let Some(attr) = &warning.top_attribution {
        let cache = attr.cache_hit_ratio.map_or_else(String::new, |r| {
            format!(" · {}% cache", r.percent_rounded())
        });
        lines.push(format!(
            "  Activity: {} · {}{cache}",
            attr.top_project, attr.top_model
        ));
    }
    if !warning.degraded_providers.is_empty() {
        let names: Vec<&str> = warning
            .degraded_providers
            .iter()
            .map(pace_core::NonEmptyLabel::as_str)
            .collect();
        lines.push(format!("  Degraded: {}", names.join(", ")));
    }
    Ok(lines.join("\n"))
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
        let health = source_health_slug(p.source_health);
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

#[cfg(test)]
mod tests {
    use super::render_inspect;
    use pace_core::{
        NonEmptyLabel, ObservedWarning, ProviderId, Ratio, SourceHealth, WindowDuration,
        WindowKind, pacing::make_quota_window,
    };

    #[test]
    fn render_inspect_scopes_historical_countdowns_and_keeps_json_immutable()
    -> Result<(), Box<dyn std::error::Error>> {
        let captured_at = 1_765_000_000;
        let window = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::new(0.99)?,
            Some(Ratio::from_parts(17_400, 18_000)?),
            WindowDuration::ROLLING_5H,
            Some(captured_at),
            None,
            None,
        )
        .with_resets_at(Some(captured_at + 600));
        let warning = ObservedWarning {
            observation_id: NonEmptyLabel::new("obs-0123456789ab")?,
            captured_at_unix_secs: captured_at,
            evaluated_at_unix_secs: None,
            provider_id: ProviderId::ClaudePro,
            display_name: NonEmptyLabel::new("Claude Pro")?,
            short_code: NonEmptyLabel::new("Claude")?,
            plan_label: NonEmptyLabel::new("Claude Pro")?,
            account_label: Some(NonEmptyLabel::new("Personal")?),
            source_health: SourceHealth::LiveLocal,
            window,
            top_attribution: None,
            degraded_providers: Vec::new(),
        };

        let mid = render_inspect(&warning, captured_at + 300, false)?;
        assert!(mid.contains("resets 5m (at capture: out in ~"));

        let after_reset = render_inspect(&warning, captured_at + 900, false)?;
        assert!(after_reset.contains("reset 5m ago (at capture: resets 10m · out in ~"));
        assert!(!after_reset.contains("· resets 10m ·"));

        let json_raw = render_inspect(&warning, captured_at + 900, true)?;
        let parsed: ObservedWarning = serde_json::from_str(&json_raw)?;
        // Ratio::from_parts(17_400, 18_000) truncates to 966_666 ppm, yielding 601s remaining.
        assert_eq!(parsed.window.resets_in_secs, Some(601));
        assert_eq!(parsed.window.resets_at_unix_secs, Some(captured_at + 600));

        // Promoted cached warning tracks evaluation time separately from original capture time.
        let promoted = ObservedWarning {
            evaluated_at_unix_secs: Some(captured_at + 300),
            window: make_quota_window(
                WindowKind::Rolling5h,
                None,
                Ratio::new(0.99)?,
                Some(Ratio::from_parts(17_700, 18_000)?),
                WindowDuration::ROLLING_5H,
                Some(captured_at),
                None,
                None,
            )
            .with_resets_at(Some(captured_at + 600)),
            ..warning
        };
        let at_eval = render_inspect(&promoted, captured_at + 300, false)?;
        assert!(at_eval.contains("evaluated 1765000300"));
        assert!(at_eval.contains("resets 5m · out in ~"));

        let after_eval = render_inspect(&promoted, captured_at + 420, false)?;
        assert!(after_eval.contains("resets 3m (at evaluation: out in ~"));

        let after_eval_reset = render_inspect(&promoted, captured_at + 900, false)?;
        assert!(after_eval_reset.contains("reset 5m ago (at evaluation: resets 5m · out in ~"));

        let promoted_json: ObservedWarning =
            serde_json::from_str(&render_inspect(&promoted, captured_at + 900, true)?)?;
        assert_eq!(promoted_json.captured_at_unix_secs, captured_at);
        assert_eq!(
            promoted_json.evaluated_at_unix_secs,
            Some(captured_at + 300)
        );
        Ok(())
    }

    #[test]
    fn render_uses_duration_label_for_nonstandard_window() -> Result<(), Box<dyn std::error::Error>>
    {
        let captured_at = 1_765_000_000;
        let one_hour_win = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::new(0.70)?,
            Some(Ratio::new(0.50)?),
            WindowDuration::new(3_600)?,
            Some(captured_at),
            None,
            None,
        )
        .with_resets_at(Some(captured_at + 1_800));
        let one_hour_warning = ObservedWarning {
            observation_id: NonEmptyLabel::new("obs-0123456789cd")?,
            captured_at_unix_secs: captured_at,
            evaluated_at_unix_secs: None,
            provider_id: ProviderId::ClaudePro,
            display_name: NonEmptyLabel::new("Claude Pro")?,
            short_code: NonEmptyLabel::new("Claude")?,
            plan_label: NonEmptyLabel::new("Claude Pro")?,
            account_label: Some(NonEmptyLabel::new("Personal")?),
            source_health: SourceHealth::LiveLocal,
            window: one_hour_win.clone(),
            top_attribution: None,
            degraded_providers: Vec::new(),
        };
        let inspect_1h = render_inspect(&one_hour_warning, captured_at, false)?;
        assert!(
            inspect_1h.contains("Window:   1h · 70% used"),
            "expected 1h label in inspect:\n{inspect_1h}"
        );
        let dash_1h = pace_core::build_dashboard(
            captured_at,
            vec![pace_core::ProviderSnapshot {
                id: ProviderId::ClaudePro,
                display_name: NonEmptyLabel::new("Claude Pro")?,
                short_code: NonEmptyLabel::new("Claude")?,
                account_label: Some(NonEmptyLabel::new("Personal")?),
                source_health: SourceHealth::LiveLocal,
                detected_path: None,
                state: pace_core::ProviderState::Active {
                    plan_label: NonEmptyLabel::new("Claude Pro")?,
                    windows: vec![one_hour_win],
                    sparkline: Vec::new(),
                    top_attribution: None,
                },
            }],
        );
        let status_text = super::render_status(&dash_1h, super::OutputFormat::Text)?;
        assert!(status_text.contains("Claude 1h 70%"), "{status_text}");
        let status_waybar = super::render_status(&dash_1h, super::OutputFormat::Waybar)?;
        assert!(status_waybar.contains("Claude 1h: 70%"), "{status_waybar}");
        Ok(())
    }
}
