use crate::bullet_graph::BulletGraph;
use crate::format::{format_duration_compact, format_pace_verdict};
use pace_core::{DashboardSnapshot, PaceStatus, ProviderState, QuotaWindow};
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
    /// Vertical line scroll offset for narrow/short terminals.
    pub scroll_offset: usize,
    /// Whether a background telemetry refresh is currently in flight.
    pub refreshing: bool,
}

impl TuiState {
    /// Toggles between Compact HUD and Inspector modes.
    pub const fn toggle_mode(&mut self) {
        self.mode = match self.mode {
            UiMode::CompactHud => UiMode::Inspector,
            UiMode::Inspector => UiMode::CompactHud,
        };
        self.scroll_offset = 0;
    }

    /// Moves selection (in Inspector) or scroll offset (in Compact HUD) up cleanly.
    pub const fn select_prev(&mut self, len: usize) {
        match self.mode {
            UiMode::CompactHud => {
                self.scroll_offset = self.scroll_offset.saturating_sub(1);
            }
            UiMode::Inspector => {
                if len == 0 {
                    self.selected = 0;
                } else if self.selected == 0 {
                    self.selected = len - 1;
                } else {
                    self.selected -= 1;
                }
            }
        }
    }

    /// Moves selection (in Inspector) or scroll offset (in Compact HUD) down cleanly.
    pub const fn select_next(&mut self, len: usize) {
        match self.mode {
            UiMode::CompactHud => {
                self.scroll_offset = self.scroll_offset.saturating_add(1);
            }
            UiMode::Inspector => {
                if len == 0 {
                    self.selected = 0;
                } else {
                    self.selected = (self.selected + 1) % len;
                }
            }
        }
    }
}

const fn pace_style(pace: &PaceStatus) -> Style {
    match pace {
        PaceStatus::BurningHot { .. } => {
            Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD)
        }
        PaceStatus::Exhausted => Style::new().fg(Color::Red).add_modifier(Modifier::BOLD),
        PaceStatus::OnPace { .. } | PaceStatus::Unknown => Style::new().fg(Color::Gray),
    }
}

/// Renders the entire `pace` terminal dashboard into `frame`, clamping scroll state to valid bounds.
pub fn render_dashboard(frame: &mut Frame<'_>, snapshot: &DashboardSnapshot, state: &mut TuiState) {
    let area = frame.area();
    if area.width < 20 || area.height < 6 {
        return;
    }

    let layout_area = if area.width > 112 {
        let width = 108;
        let x = area.x + (area.width - width) / 2;
        Rect::new(x, area.y, width, area.height)
    } else {
        area
    };

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Min(3),
            Constraint::Length(2),
        ])
        .split(layout_area);

    render_header(frame, chunks[0], snapshot, state.mode, state.refreshing);

    state.scroll_offset = match state.mode {
        UiMode::CompactHud => render_compact_hud(
            frame,
            chunks[1],
            snapshot,
            state.scroll_offset,
            state.refreshing,
        ),
        UiMode::Inspector => render_inspector(
            frame,
            chunks[1],
            snapshot,
            state.selected,
            state.scroll_offset,
        ),
    };

    render_footer(frame, chunks[2], snapshot, state.mode);
}

fn render_header(
    frame: &mut Frame<'_>,
    area: Rect,
    snapshot: &DashboardSnapshot,
    mode: UiMode,
    refreshing: bool,
) {
    let mode_tag = match mode {
        UiMode::CompactHud => "HUD",
        UiMode::Inspector => "INSPECTOR",
    };

    let bottleneck_span = snapshot.bottleneck.as_ref().map_or_else(
        || Span::styled("idle", Style::default().fg(Color::Gray)),
        |b| {
            let pool = b
                .pool_label
                .as_ref()
                .map_or_else(String::new, |p| format!("·{p}"));
            let reset_part = b.resets_in_secs.map_or_else(String::new, |secs| {
                format!(" · {}", format_duration_compact(secs))
            });
            let txt = format!(
                "{} {}{} {}%{reset_part}",
                b.provider_short,
                b.window_kind.short_label(),
                pool,
                b.used_percent,
            );
            Span::styled(txt, pace_style(&b.pace))
        },
    );

    let mut spans = vec![
        Span::styled(
            " PACE ",
            Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD),
        ),
        Span::raw("  "),
        bottleneck_span,
    ];

    if snapshot.degraded_count > 0 {
        spans.push(Span::raw("   "));
        spans.push(Span::styled(
            format!("! {} degraded", snapshot.degraded_count),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    }

    spans.push(Span::raw("   "));
    spans.push(Span::styled(
        format!("[{mode_tag}]"),
        Style::default().fg(Color::Gray),
    ));

    if refreshing {
        spans.push(Span::raw("  "));
        spans.push(Span::styled(
            "syncing…",
            Style::default().fg(Color::DarkGray),
        ));
    }

    let sep = "─".repeat(usize::from(area.width));
    let header = Paragraph::new(vec![
        Line::from(spans),
        Line::from(Span::styled(sep, Style::default().fg(Color::DarkGray))),
    ]);
    frame.render_widget(header, area);
}

#[derive(Clone)]
enum HudRow<'a> {
    Title {
        left: String,
        right: String,
        selected: bool,
        warn: bool,
    },
    Window(&'a QuotaWindow),
    Sparkline {
        data: Vec<u64>,
        note: String,
    },
    Text {
        text: String,
        warn: bool,
    },
    Blank,
}

fn render_rows_scrolled(
    frame: &mut Frame<'_>,
    area: Rect,
    rows: &[HudRow<'_>],
    desired_start: usize,
    focus_range: Option<(usize, usize)>,
) -> usize {
    let cap = usize::from(area.height);
    if cap == 0 || rows.is_empty() {
        return 0;
    }

    let has_overflow = rows.len() > cap;
    let visible_slots = if has_overflow && cap > 1 {
        cap - 1
    } else {
        cap
    };
    let max_start = rows.len().saturating_sub(visible_slots);
    let mut start = desired_start.min(max_start);

    if let Some((sel_start, sel_end)) = focus_range {
        if sel_end > start + visible_slots {
            start = sel_end.saturating_sub(visible_slots).min(max_start);
        }
        if sel_start < start {
            start = sel_start.min(max_start);
        }
    }

    for (slot, row) in rows.iter().skip(start).take(visible_slots).enumerate() {
        let y = area.y + u16::try_from(slot).unwrap_or(0);
        let row_rect = Rect::new(area.x, y, area.width, 1);
        match row {
            HudRow::Title {
                left,
                right,
                selected,
                warn,
            } => render_provider_title_row(frame, row_rect, left, right, *selected, *warn),
            HudRow::Window(w) => render_window_row(frame, row_rect, w),
            HudRow::Sparkline { data, note } => {
                let cols = Layout::default()
                    .direction(Direction::Horizontal)
                    .constraints([
                        Constraint::Length(10),
                        Constraint::Length(18),
                        Constraint::Min(10),
                    ])
                    .split(Rect::new(area.x + 2, y, area.width.saturating_sub(2), 1));
                frame.render_widget(
                    Paragraph::new(Span::styled("trend", Style::default().fg(Color::Gray))),
                    cols[0],
                );
                frame.render_widget(
                    Sparkline::default()
                        .data(data)
                        .max(100)
                        .style(Style::default().fg(Color::Gray)),
                    cols[1],
                );
                frame.render_widget(
                    Paragraph::new(Span::styled(
                        note.as_str(),
                        Style::default().fg(Color::Gray),
                    )),
                    cols[2],
                );
            }
            HudRow::Text { text, warn } => {
                let style = if *warn {
                    Style::default().fg(Color::Yellow)
                } else {
                    Style::default().fg(Color::Gray)
                };
                frame.render_widget(Paragraph::new(Span::styled(text.as_str(), style)), row_rect);
            }
            HudRow::Blank => {}
        }
    }

    if has_overflow && cap > 1 {
        let overflow_y = area.y + u16::try_from(cap - 1).unwrap_or(0);
        let shown_end = (start + visible_slots).min(rows.len());
        frame.render_widget(
            Paragraph::new(Span::styled(
                format!(
                    "  ↑/↓ scroll ({}-{} of {})",
                    start + 1,
                    shown_end,
                    rows.len()
                ),
                Style::default().fg(Color::Gray),
            )),
            Rect::new(area.x, overflow_y, area.width, 1),
        );
    }

    start
}

fn render_compact_hud(
    frame: &mut Frame<'_>,
    area: Rect,
    snapshot: &DashboardSnapshot,
    scroll_offset: usize,
    refreshing: bool,
) -> usize {
    let mut rows: Vec<HudRow<'_>> = Vec::new();

    for provider in &snapshot.providers {
        match &provider.state {
            ProviderState::Active {
                plan_label,
                windows,
                ..
            } => {
                let primary_reset = windows
                    .first()
                    .and_then(|w| w.resets_in_secs)
                    .map_or_else(String::new, |secs| {
                        format!("resets {}", format_duration_compact(secs))
                    });
                rows.push(HudRow::Title {
                    left: plan_label.to_string(),
                    right: primary_reset,
                    selected: false,
                    warn: false,
                });
                for w in windows {
                    rows.push(HudRow::Window(w));
                }
                rows.push(HudRow::Blank);
            }
            ProviderState::Degraded { reason } => {
                rows.push(HudRow::Title {
                    left: format!("! {}", provider.display_name),
                    right: "degraded".to_owned(),
                    selected: false,
                    warn: true,
                });
                rows.push(HudRow::Text {
                    text: format!("    {reason}"),
                    warn: true,
                });
                rows.push(HudRow::Blank);
            }
            ProviderState::Unconfigured { .. } => {}
        }
    }

    if rows.is_empty() {
        let lines = if refreshing {
            vec![
                Line::raw(""),
                Line::styled(
                    "  Probing local AI providers…",
                    Style::default().fg(Color::Gray),
                ),
                Line::styled(
                    "  Live CLI quotas appear automatically as each tool responds.",
                    Style::default().fg(Color::DarkGray),
                ),
            ]
        } else {
            vec![
                Line::raw(""),
                Line::styled(
                    "  No active provider telemetry found yet.",
                    Style::default().fg(Color::Gray),
                ),
                Line::styled(
                    "  Press [Tab] for Inspector setup paths or run `pace doctor`.",
                    Style::default().fg(Color::DarkGray),
                ),
            ]
        };
        let empty = Paragraph::new(lines);
        frame.render_widget(empty, area);
        return 0;
    }

    render_rows_scrolled(frame, area, &rows, scroll_offset, None)
}

fn render_inspector(
    frame: &mut Frame<'_>,
    area: Rect,
    snapshot: &DashboardSnapshot,
    selected: usize,
    scroll_offset: usize,
) -> usize {
    let mut rows: Vec<HudRow<'_>> = Vec::new();
    let mut focus_range: Option<(usize, usize)> = None;

    for (idx, provider) in snapshot.providers.iter().enumerate() {
        let start_row = rows.len();
        let is_selected = idx == selected;
        let path_note = provider
            .detected_path
            .as_deref()
            .unwrap_or("not detected")
            .to_owned();

        match &provider.state {
            ProviderState::Active {
                windows,
                sparkline,
                top_attribution,
                ..
            } => {
                rows.push(HudRow::Title {
                    left: provider.display_name.to_string(),
                    right: path_note,
                    selected: is_selected,
                    warn: false,
                });
                for w in windows {
                    rows.push(HudRow::Window(w));
                }
                let has_trend = sparkline.windows(2).any(|pair| pair[0] != pair[1]);
                let attr_text = top_attribution.as_ref().map(|a| {
                    let cache_note = a.cache_hit_ratio.map_or_else(String::new, |r| {
                        format!(" · {}% cache", r.percent_rounded())
                    });
                    format!("  {} · {}{}", a.top_project, a.top_model, cache_note)
                });
                if has_trend {
                    let spark_data: Vec<u64> = sparkline.iter().map(|&v| u64::from(v)).collect();
                    rows.push(HudRow::Sparkline {
                        data: spark_data,
                        note: attr_text.unwrap_or_default(),
                    });
                } else if let Some(text) = attr_text {
                    rows.push(HudRow::Text { text, warn: false });
                }
            }
            ProviderState::Unconfigured { hint } => {
                rows.push(HudRow::Title {
                    left: provider.display_name.to_string(),
                    right: path_note,
                    selected: is_selected,
                    warn: false,
                });
                rows.push(HudRow::Text {
                    text: format!("    unconfigured — {hint}"),
                    warn: false,
                });
            }
            ProviderState::Degraded { reason } => {
                rows.push(HudRow::Title {
                    left: format!("! {}", provider.display_name),
                    right: path_note,
                    selected: is_selected,
                    warn: true,
                });
                rows.push(HudRow::Text {
                    text: format!("    degraded — {reason}"),
                    warn: true,
                });
            }
        }
        let end_row = rows.len();
        if is_selected {
            focus_range = Some((start_row, end_row));
        }
        rows.push(HudRow::Blank);
    }

    render_rows_scrolled(frame, area, &rows, scroll_offset, focus_range)
}

fn render_provider_title_row(
    frame: &mut Frame<'_>,
    area: Rect,
    left: &str,
    right: &str,
    selected: bool,
    warn: bool,
) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Min(18), Constraint::Length(28)])
        .split(area);

    let marker = if selected { "▸ " } else { "  " };
    let base_fg = if warn { Color::Yellow } else { Color::Reset };
    let title_style = if selected {
        Style::default()
            .fg(base_fg)
            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
    } else {
        Style::default().fg(base_fg).add_modifier(Modifier::BOLD)
    };

    frame.render_widget(
        Paragraph::new(Span::styled(format!("{marker}{left}"), title_style)),
        cols[0],
    );
    frame.render_widget(
        Paragraph::new(Span::styled(
            right,
            Style::default().fg(if warn { Color::Yellow } else { Color::Gray }),
        ))
        .right_aligned(),
        cols[1],
    );
}

fn render_window_row(frame: &mut Frame<'_>, area: Rect, w: &QuotaWindow) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Length(12),
            Constraint::Min(10),
            Constraint::Length(6),
            Constraint::Length(8),
            Constraint::Length(30),
        ])
        .split(area);

    let axis = w.pool_label.as_ref().map_or_else(
        || format!("  {:>3}", w.kind.short_label()),
        |pool| format!("  {}·{}", w.kind.short_label(), pool),
    );
    frame.render_widget(
        Paragraph::new(Span::styled(axis, Style::default().fg(Color::Gray))),
        cols[0],
    );

    frame.render_widget(BulletGraph::new(w.used, w.elapsed, w.pace), cols[1]);

    let pct_str = format!(" {:>3}%", w.used.percent_rounded());
    frame.render_widget(
        Paragraph::new(Span::styled(pct_str, Style::default().fg(Color::Reset))),
        cols[2],
    );

    let reset_str = w.resets_in_secs.map_or_else(
        || " ".to_owned(),
        |secs| format!(" {:>6}", format_duration_compact(secs)),
    );
    frame.render_widget(
        Paragraph::new(Span::styled(reset_str, Style::default().fg(Color::Gray))),
        cols[3],
    );

    let verdict = match (w.cost_usd, w.budget_usd) {
        (Some(spent), Some(budget)) => format!(
            " ${:.2}/${:.0} · {}",
            spent.get(),
            budget.get(),
            format_pace_verdict(&w.pace, w.used)
        ),
        _ => format!(" {}", format_pace_verdict(&w.pace, w.used)),
    };
    frame.render_widget(
        Paragraph::new(Span::styled(verdict, pace_style(&w.pace))),
        cols[4],
    );
}

fn render_footer(frame: &mut Frame<'_>, area: Rect, snapshot: &DashboardSnapshot, mode: UiMode) {
    let sep = "─".repeat(usize::from(area.width));
    let mut idle_names: Vec<&str> = Vec::new();
    let mut degraded_names: Vec<&str> = Vec::new();
    for p in &snapshot.providers {
        match p.state {
            ProviderState::Unconfigured { .. } => idle_names.push(p.short_code.as_str()),
            ProviderState::Degraded { .. } => degraded_names.push(p.short_code.as_str()),
            ProviderState::Active { .. } => {}
        }
    }

    let mut status_parts = Vec::new();
    if !degraded_names.is_empty() {
        status_parts.push(format!("degraded: {}", degraded_names.join(", ")));
    }
    if !idle_names.is_empty() {
        status_parts.push(format!("idle: {}", idle_names.join(", ")));
    }
    let left_note = if status_parts.is_empty() {
        format!(
            "{}/{} active",
            snapshot.active_count, snapshot.total_providers
        )
    } else {
        status_parts.join(" · ")
    };

    let toggle_label = match mode {
        UiMode::CompactHud => "[Tab] Inspector",
        UiMode::Inspector => "[Tab] Compact HUD",
    };

    let left_color = if degraded_names.is_empty() {
        Color::Gray
    } else {
        Color::Yellow
    };

    let footer = Paragraph::new(vec![
        Line::from(Span::styled(sep, Style::default().fg(Color::DarkGray))),
        Line::from(vec![
            Span::styled(format!("  {left_note}"), Style::default().fg(left_color)),
            Span::styled(
                format!("   ·   {toggle_label}   [r] Refresh   [q] Quit"),
                Style::default().fg(Color::Gray),
            ),
        ]),
    ]);
    frame.render_widget(footer, area);
}
