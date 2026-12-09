use crate::bullet_graph::BulletGraph;
use crate::format::{format_duration_compact, format_pace_verdict};
use pace_core::{DashboardSnapshot, PaceStatus, ProviderSnapshot, ProviderState, QuotaWindow};
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Paragraph, Sparkline},
};

/// Progressive disclosure level for the TUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UiMode {
    /// Layer 1: single-screen Swiss HUD (<=4 chunks per provider, zero clutter).
    #[default]
    CompactHud,
    /// Layer 2: full inspector with sparklines, attribution, and setup diagnostics.
    Inspector,
}

/// Interactive TUI navigation and view state.
#[derive(Debug, Clone, Default)]
pub struct TuiState {
    /// Current disclosure mode.
    pub mode: UiMode,
    /// Selected provider index (used in Inspector mode).
    pub selected: usize,
}

impl TuiState {
    /// Toggles between Compact HUD and Inspector modes.
    pub const fn toggle_mode(&mut self) {
        self.mode = match self.mode {
            UiMode::CompactHud => UiMode::Inspector,
            UiMode::Inspector => UiMode::CompactHud,
        };
    }

    /// Moves selection up cleanly.
    pub const fn select_prev(&mut self, len: usize) {
        if len == 0 {
            self.selected = 0;
        } else if self.selected == 0 {
            self.selected = len - 1;
        } else {
            self.selected -= 1;
        }
    }

    /// Moves selection down cleanly.
    pub const fn select_next(&mut self, len: usize) {
        if len == 0 {
            self.selected = 0;
        } else {
            self.selected = (self.selected + 1) % len;
        }
    }
}

const fn pace_style(pace: &PaceStatus) -> Style {
    match pace {
        PaceStatus::BurningHot { .. } => {
            Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD)
        }
        PaceStatus::Exhausted => Style::new().fg(Color::Red).add_modifier(Modifier::BOLD),
        PaceStatus::OnPace { .. } | PaceStatus::Unknown => Style::new().fg(Color::DarkGray),
    }
}

/// Renders the entire `pace` terminal dashboard into `frame`.
pub fn render_dashboard(frame: &mut Frame<'_>, snapshot: &DashboardSnapshot, state: &TuiState) {
    let area = frame.area();
    if area.width < 20 || area.height < 6 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(3),
            Constraint::Length(2),
        ])
        .split(area);

    render_header(frame, chunks[0], snapshot, state.mode);

    match state.mode {
        UiMode::CompactHud => render_compact_hud(frame, chunks[1], snapshot),
        UiMode::Inspector => render_inspector(frame, chunks[1], snapshot, state.selected),
    }

    render_footer(frame, chunks[2], snapshot, state.mode);
}

fn render_header(frame: &mut Frame<'_>, area: Rect, snapshot: &DashboardSnapshot, mode: UiMode) {
    let mode_tag = match mode {
        UiMode::CompactHud => "HUD",
        UiMode::Inspector => "INSPECTOR",
    };

    let bottleneck_span = snapshot.bottleneck.as_ref().map_or_else(
        || Span::styled("idle", Style::default().fg(Color::DarkGray)),
        |b| {
            let txt = format!(
                "{} {} {}% · {}",
                b.provider_short,
                b.window_kind.short_label(),
                b.used_percent,
                format_duration_compact(b.resets_in_secs)
            );
            Span::styled(txt, pace_style(&b.pace))
        },
    );

    let line = Line::from(vec![
        Span::styled(
            " PACE ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        bottleneck_span,
        Span::raw("   "),
        Span::styled(
            format!("[{mode_tag}]"),
            Style::default().fg(Color::DarkGray),
        ),
    ]);

    let sep = "─".repeat(usize::from(area.width));
    let header = Paragraph::new(vec![
        line,
        Line::from(Span::styled(sep, Style::default().fg(Color::DarkGray))),
    ]);
    frame.render_widget(header, area);
}

fn render_compact_hud(frame: &mut Frame<'_>, area: Rect, snapshot: &DashboardSnapshot) {
    let active: Vec<&ProviderSnapshot> = snapshot
        .providers
        .iter()
        .filter(|p| matches!(p.state, ProviderState::Active { .. }))
        .collect();

    if active.is_empty() {
        let empty = Paragraph::new(vec![
            Line::raw(""),
            Line::styled(
                "  No active provider telemetry found yet.",
                Style::default().fg(Color::Gray),
            ),
            Line::styled(
                "  Press [Tab] for Inspector setup paths or run `pace doctor`.",
                Style::default().fg(Color::DarkGray),
            ),
        ]);
        frame.render_widget(empty, area);
        return;
    }

    let mut y = area.y;
    let max_y = area.y + area.height;

    for provider in active {
        if let ProviderState::Active {
            plan_label,
            windows,
            ..
        } = &provider.state
        {
            if y >= max_y {
                break;
            }
            let primary_reset = windows.first().map_or_else(
                || "—".to_owned(),
                |w| format!("resets {}", format_duration_compact(w.resets_in_secs)),
            );

            render_provider_title_row(
                frame,
                Rect::new(area.x, y, area.width, 1),
                plan_label.as_str(),
                &primary_reset,
                false,
            );
            y += 1;

            for w in windows {
                if y >= max_y {
                    break;
                }
                render_window_row(frame, Rect::new(area.x, y, area.width, 1), w);
                y += 1;
            }
            if y < max_y {
                y += 1;
            }
        }
    }
}

fn render_inspector(
    frame: &mut Frame<'_>,
    area: Rect,
    snapshot: &DashboardSnapshot,
    selected: usize,
) {
    let mut y = area.y;
    let max_y = area.y + area.height;

    for (idx, provider) in snapshot.providers.iter().enumerate() {
        if y >= max_y {
            break;
        }
        let is_selected = idx == selected;
        let path_note = provider.detected_path.as_deref().unwrap_or("not detected");

        render_provider_title_row(
            frame,
            Rect::new(area.x, y, area.width, 1),
            provider.display_name.as_str(),
            path_note,
            is_selected,
        );
        y += 1;

        match &provider.state {
            ProviderState::Active {
                windows,
                sparkline,
                top_attribution,
                ..
            } => {
                for w in windows {
                    if y >= max_y {
                        break;
                    }
                    render_window_row(frame, Rect::new(area.x, y, area.width, 1), w);
                    y += 1;
                }

                if y < max_y && !sparkline.is_empty() {
                    let spark_data: Vec<u64> = sparkline.iter().map(|&v| u64::from(v)).collect();
                    let row = Layout::default()
                        .direction(Direction::Horizontal)
                        .constraints([
                            Constraint::Length(12),
                            Constraint::Length(20),
                            Constraint::Min(10),
                        ])
                        .split(Rect::new(area.x + 2, y, area.width.saturating_sub(2), 1));

                    frame.render_widget(
                        Paragraph::new(Span::styled("trend", Style::default().fg(Color::DarkGray))),
                        row[0],
                    );
                    frame.render_widget(
                        Sparkline::default()
                            .data(&spark_data)
                            .max(100)
                            .style(Style::default().fg(Color::Gray)),
                        row[1],
                    );

                    let attr_text = top_attribution.as_ref().map_or_else(String::new, |a| {
                        let cache_note = a.cache_hit_ratio.map_or_else(String::new, |r| {
                            format!(" · {}% cache", r.percent_rounded())
                        });
                        format!("  {} · {}{}", a.top_project, a.top_model, cache_note)
                    });
                    frame.render_widget(
                        Paragraph::new(Span::styled(
                            attr_text,
                            Style::default().fg(Color::DarkGray),
                        )),
                        row[2],
                    );
                    y += 1;
                }
            }
            ProviderState::Unconfigured { hint } => {
                if y < max_y {
                    frame.render_widget(
                        Paragraph::new(Span::styled(
                            format!("    unconfigured — {hint}"),
                            Style::default().fg(Color::DarkGray),
                        )),
                        Rect::new(area.x, y, area.width, 1),
                    );
                    y += 1;
                }
            }
            ProviderState::Degraded { reason } => {
                if y < max_y {
                    frame.render_widget(
                        Paragraph::new(Span::styled(
                            format!("    degraded — {reason}"),
                            Style::default().fg(Color::Yellow),
                        )),
                        Rect::new(area.x, y, area.width, 1),
                    );
                    y += 1;
                }
            }
        }

        if y < max_y {
            y += 1;
        }
    }
}

fn render_provider_title_row(
    frame: &mut Frame<'_>,
    area: Rect,
    left: &str,
    right: &str,
    selected: bool,
) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Min(18), Constraint::Length(28)])
        .split(area);

    let marker = if selected { "▸ " } else { "  " };
    let title_style = if selected {
        Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
    } else {
        Style::default()
            .fg(Color::White)
            .add_modifier(Modifier::BOLD)
    };

    frame.render_widget(
        Paragraph::new(Span::styled(format!("{marker}{left}"), title_style)),
        cols[0],
    );
    frame.render_widget(
        Paragraph::new(Span::styled(right, Style::default().fg(Color::DarkGray))).right_aligned(),
        cols[1],
    );
}

fn render_window_row(frame: &mut Frame<'_>, area: Rect, w: &QuotaWindow) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Length(6),
            Constraint::Min(14),
            Constraint::Length(6),
            Constraint::Length(22),
        ])
        .split(area);

    frame.render_widget(
        Paragraph::new(Span::styled(
            format!("  {:>3} ", w.kind.short_label()),
            Style::default().fg(Color::DarkGray),
        )),
        cols[0],
    );

    frame.render_widget(BulletGraph::new(w.used, w.elapsed, w.pace), cols[1]);

    let pct_str = format!(" {:>3}%", w.used.percent_rounded());
    frame.render_widget(
        Paragraph::new(Span::styled(pct_str, Style::default().fg(Color::White))),
        cols[2],
    );

    let verdict = match (w.cost_usd, w.budget_usd) {
        (Some(spent), Some(budget)) => format!(" ${spent:.2}/${budget:.0}"),
        _ => format!(" {}", format_pace_verdict(&w.pace)),
    };
    frame.render_widget(
        Paragraph::new(Span::styled(verdict, pace_style(&w.pace))),
        cols[3],
    );
}

fn render_footer(frame: &mut Frame<'_>, area: Rect, snapshot: &DashboardSnapshot, mode: UiMode) {
    let sep = "─".repeat(usize::from(area.width));
    let mut collapsed: Vec<&str> = Vec::new();
    for p in &snapshot.providers {
        if !matches!(p.state, ProviderState::Active { .. }) {
            collapsed.push(p.short_code.as_str());
        }
    }

    let left_note = if collapsed.is_empty() {
        format!(
            "{}/{} active",
            snapshot.active_count, snapshot.total_providers
        )
    } else {
        format!("idle: {}", collapsed.join(", "))
    };

    let toggle_label = match mode {
        UiMode::CompactHud => "[Tab] Inspector",
        UiMode::Inspector => "[Tab] Compact HUD",
    };

    let footer = Paragraph::new(vec![
        Line::from(Span::styled(sep, Style::default().fg(Color::DarkGray))),
        Line::from(vec![
            Span::styled(
                format!("  {left_note}"),
                Style::default().fg(Color::DarkGray),
            ),
            Span::styled(
                format!("   ·   {toggle_label}   [r] Refresh   [q] Quit"),
                Style::default().fg(Color::Gray),
            ),
        ]),
    ]);
    frame.render_widget(footer, area);
}
