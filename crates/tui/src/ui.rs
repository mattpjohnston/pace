use crate::bullet_graph::BulletGraph;
use crate::format::{format_duration_compact, format_pace_verdict};
use pace_core::{
    DashboardSnapshot, ObservedWarning, PaceStatus, ProviderId, ProviderSnapshot, ProviderState,
    QuotaWindow, SourceHealth, compute_observation_id, extract_observed_warning,
};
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
    /// Provider ID anchored across background refreshes so selection never drifts.
    pub selected_provider: Option<ProviderId>,
    /// Exact limiting warning observation anchored via `[w]` handoff.
    pub focused_warning: Option<ObservedWarning>,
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

    /// Jumps to Inspector focused on `snapshot.bottleneck`'s exact provider and limiting window.
    pub fn focus_warning(&mut self, snapshot: &DashboardSnapshot) -> bool {
        let Some(warning) = extract_observed_warning(snapshot) else {
            return false;
        };
        let Some(idx) = snapshot
            .providers
            .iter()
            .position(|p| p.id == warning.provider_id)
        else {
            return false;
        };
        self.mode = UiMode::Inspector;
        self.selected = idx;
        self.selected_provider = Some(warning.provider_id);
        self.focused_warning = Some(warning);
        self.scroll_offset = 0;
        true
    }

    /// Re-anchors `selected` to `selected_provider` after a background snapshot refresh.
    pub fn sync_selection(&mut self, providers: &[ProviderSnapshot]) {
        if let Some(target_id) = self.selected_provider
            && let Some(idx) = providers.iter().position(|p| p.id == target_id)
        {
            self.selected = idx;
        } else if !providers.is_empty() && self.selected >= providers.len() {
            self.selected = providers.len() - 1;
        }
        if let Some(ref warning) = self.focused_warning {
            let warn_provider = warning.provider_id;
            let warn_account = &warning.account_label;
            let still_exists = providers.iter().any(|p| {
                p.id == warn_provider
                    && &p.account_label == warn_account
                    && matches!(
                        &p.state,
                        ProviderState::Active { windows, .. }
                            if windows.iter().any(|w| {
                                w.kind == warning.window.kind
                                    && w.pool_label == warning.window.pool_label
                                    && w.window_secs == warning.window.window_secs
                            })
                    )
            });
            if !still_exists {
                self.focused_warning = None;
            }
        }
    }

    /// Moves selection (in Inspector) or scroll offset (in Compact HUD) up cleanly, syncing `selected_provider`.
    pub fn move_prev(&mut self, providers: &[ProviderSnapshot]) {
        self.select_prev(providers.len());
        if self.mode == UiMode::Inspector {
            self.selected_provider = providers.get(self.selected).map(|p| p.id);
        }
    }

    /// Moves selection (in Inspector) or scroll offset (in Compact HUD) down cleanly, syncing `selected_provider`.
    pub fn move_next(&mut self, providers: &[ProviderSnapshot]) {
        self.select_next(providers.len());
        if self.mode == UiMode::Inspector {
            self.selected_provider = providers.get(self.selected).map(|p| p.id);
        }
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
    render_dashboard_at(frame, snapshot, state, snapshot.captured_at_unix_secs);
}

/// Renders the dashboard using an explicit wall-clock `now_unix` for observation age labels.
pub fn render_dashboard_at(
    frame: &mut Frame<'_>,
    snapshot: &DashboardSnapshot,
    state: &mut TuiState,
    now_unix: u64,
) {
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
            now_unix,
        ),
        UiMode::Inspector => render_inspector(
            frame,
            chunks[1],
            snapshot,
            state.selected,
            state.focused_warning.as_ref(),
            state.scroll_offset,
            now_unix,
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

    let fresh = pace_core::summarize_snapshot_freshness(snapshot);
    let has_anomaly = snapshot.degraded_count > 0 || fresh.attention_count > 0;
    let mut spans = vec![
        Span::styled(
            " PACE ",
            Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD),
        ),
        Span::raw("  "),
    ];

    if let Some(b) = snapshot.bottleneck.as_ref() {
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
            b.window_kind.duration_label(b.window_secs),
            pool,
            b.used_percent,
        );
        spans.push(Span::styled(txt, pace_style(&b.pace)));
    } else if !has_anomaly {
        spans.push(Span::styled("idle", Style::default().fg(Color::Gray)));
    }

    let mut need_sep = snapshot.bottleneck.is_some() || !has_anomaly;
    if snapshot.degraded_count > 0 {
        if need_sep {
            spans.push(Span::raw("   "));
        }
        spans.push(Span::styled(
            format!("! {} degraded", snapshot.degraded_count),
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
        need_sep = true;
    }
    if fresh.attention_count > 0 {
        if need_sep {
            spans.push(Span::raw("   "));
        }
        let label = if snapshot.bottleneck.is_some() && fresh.has_non_stale_failure {
            "attn"
        } else if fresh.has_non_stale_failure {
            "needs attention"
        } else {
            "stale"
        };
        spans.push(Span::styled(
            format!("! {} {label}", fresh.attention_count),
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
    Window {
        window: &'a QuotaWindow,
        focused: bool,
    },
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
            HudRow::Window { window, focused } => {
                render_window_row(frame, row_rect, window, *focused);
            }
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

fn format_age_short(observed_at: u64, now_unix: u64) -> String {
    let age_secs = now_unix.saturating_sub(observed_at);
    if age_secs < 15 {
        "now".to_owned()
    } else {
        format!("{} ago", format_duration_compact(age_secs))
    }
}

fn provider_stale_note(
    provider: &ProviderSnapshot,
    windows: &[QuotaWindow],
    captured_at: u64,
    now_unix: u64,
) -> Option<String> {
    let obs_ts = windows
        .iter()
        .filter_map(|w| w.observed_at_unix_secs)
        .min()
        .unwrap_or(captured_at);
    let age_secs = now_unix.saturating_sub(obs_ts);
    if let Some(att) = provider.last_attempt.as_ref().filter(|a| a.is_failure()) {
        return Some(format!(
            "obs {} · {}",
            format_age_short(obs_ts, now_unix),
            att.kind.slug()
        ));
    }
    if provider.source_health == SourceHealth::SnapshotCache
        || age_secs >= pace_core::STALE_OBSERVATION_SECS
    {
        return Some(format!(
            "obs {} · stale",
            format_age_short(obs_ts, now_unix)
        ));
    }
    None
}

fn push_compact_hud_provider_rows<'a>(
    rows: &mut Vec<HudRow<'a>>,
    provider: &'a ProviderSnapshot,
    captured_at: u64,
    now_unix: u64,
) {
    match &provider.state {
        ProviderState::Active {
            plan_label,
            windows,
            ..
        } => {
            let stale_note = provider_stale_note(provider, windows, captured_at, now_unix);
            let primary_reset = windows
                .first()
                .and_then(|w| w.resets_in_secs)
                .map_or_else(String::new, |secs| {
                    format!("resets {}", format_duration_compact(secs))
                });
            let (title_left, title_right, warn) = stale_note.as_ref().map_or_else(
                || (plan_label.to_string(), primary_reset, false),
                |note| (format!("! {plan_label}"), note.clone(), true),
            );
            rows.push(HudRow::Title {
                left: title_left,
                right: title_right,
                selected: false,
                warn,
            });
            for w in windows {
                rows.push(HudRow::Window {
                    window: w,
                    focused: false,
                });
            }
            if let Some(att) = provider.last_attempt.as_ref().filter(|a| a.is_failure())
                && let Some(detail) = &att.detail
            {
                rows.push(HudRow::Text {
                    text: format!("    {detail}"),
                    warn: true,
                });
            }
            rows.push(HudRow::Blank);
        }
        ProviderState::Degraded { reason } => {
            let (right, text) = provider
                .last_attempt
                .as_ref()
                .filter(|a| a.kind == pace_core::RefreshAttemptKind::DisconnectIncomplete)
                .map_or_else(
                    || ("degraded".to_owned(), format!("    {reason}")),
                    |att| {
                        let detail = att.detail.as_ref().map_or(reason.as_str(), |d| d.as_str());
                        (att.kind.slug().to_owned(), format!("    {detail}"))
                    },
                );
            rows.push(HudRow::Title {
                left: format!("! {}", provider.display_name),
                right,
                selected: false,
                warn: true,
            });
            rows.push(HudRow::Text { text, warn: true });
            rows.push(HudRow::Blank);
        }
        ProviderState::Unconfigured { hint } => {
            if let Some(att) = provider.last_attempt.as_ref().filter(|a| a.is_failure()) {
                let detail = att.detail.as_ref().map_or(hint.as_str(), |d| d.as_str());
                rows.push(HudRow::Title {
                    left: format!("! {}", provider.display_name),
                    right: att.kind.slug().to_owned(),
                    selected: false,
                    warn: true,
                });
                rows.push(HudRow::Text {
                    text: format!("    {detail}"),
                    warn: true,
                });
                rows.push(HudRow::Blank);
            }
        }
    }
}

fn render_compact_hud(
    frame: &mut Frame<'_>,
    area: Rect,
    snapshot: &DashboardSnapshot,
    scroll_offset: usize,
    refreshing: bool,
    now_unix: u64,
) -> usize {
    let mut rows: Vec<HudRow<'_>> = Vec::new();
    for provider in &snapshot.providers {
        push_compact_hud_provider_rows(
            &mut rows,
            provider,
            snapshot.captured_at_unix_secs,
            now_unix,
        );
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

fn format_inspector_evidence_line(warning: &ObservedWarning, now_unix: u64) -> String {
    let account = warning
        .account_label
        .as_ref()
        .map_or("unknown", pace_core::NonEmptyLabel::as_str);
    let source = match warning.source_health {
        SourceHealth::LiveLocal => "live-local",
        SourceHealth::WebSession => "web-session",
        SourceHealth::BrowserExtension => "browser-extension",
        SourceHealth::SnapshotCache => "snapshot-cache",
        SourceHealth::DetectedNoApi => "detected-no-api",
        SourceHealth::Missing => "missing",
        SourceHealth::ParseError => "parse-error",
    };
    let obs_ts = warning
        .window
        .observed_at_unix_secs
        .unwrap_or(warning.captured_at_unix_secs);
    let age_secs = now_unix.saturating_sub(obs_ts);
    let age = if age_secs < 15 {
        "now".to_owned()
    } else {
        format!("{} ago", format_duration_compact(age_secs))
    };
    format!(
        "  {} · acct {account} · {}% {source} · observed {age}",
        warning.observation_id,
        warning.window.used.percent_rounded()
    )
}

fn window_urgency_key(w: &QuotaWindow) -> (u8, u64, u64) {
    let used_ppm = u64::from(w.used.to_ppm());
    match w.pace {
        PaceStatus::Exhausted => (3, w.resets_in_secs.unwrap_or(0), used_ppm),
        PaceStatus::BurningHot {
            projected_exhaustion_secs,
            ..
        } => (
            2,
            u64::MAX.saturating_sub(projected_exhaustion_secs),
            used_ppm,
        ),
        PaceStatus::OnPace { headroom } => (
            1,
            u64::MAX.saturating_sub(u64::from(headroom.to_ppm())),
            used_ppm,
        ),
        PaceStatus::Unknown => (0, used_ppm, 0),
    }
}

fn find_focused_window_idx(
    provider: &ProviderSnapshot,
    windows: &[QuotaWindow],
    focused_warning: Option<&ObservedWarning>,
    captured_at: u64,
) -> Option<usize> {
    let fw = focused_warning?;
    let warn_provider = fw.provider_id;
    let warn_account = &fw.account_label;
    if provider.id != warn_provider || &provider.account_label != warn_account {
        return None;
    }
    let exact = windows.iter().position(|w| {
        compute_observation_id(provider.id, provider.account_label.as_ref(), w, captured_at)
            == fw.observation_id
    });
    if exact.is_some() {
        return exact;
    }
    // After a cached countdown tick, match the same observation by closest reset timestamp before urgency fallback.
    let target_kind = fw.window.kind;
    let target_pool = fw.window.pool_label.as_ref();
    let target_used = fw.window.used.to_ppm();
    let target_obs = fw.window.observed_at_unix_secs;
    let target_reset = fw.window.resets_in_secs;
    let closest_tick = windows
        .iter()
        .enumerate()
        .filter(|(_, w)| {
            w.kind == target_kind
                && w.pool_label.as_ref() == target_pool
                && w.used.to_ppm() == target_used
                && w.observed_at_unix_secs == target_obs
                && w.window_secs == fw.window.window_secs
        })
        .min_by_key(|(_, w)| match (w.resets_in_secs, target_reset) {
            (Some(a), Some(b)) => a.abs_diff(b),
            (None, None) => 0,
            _ => u64::MAX,
        })
        .map(|(idx, _)| idx);
    if closest_tick.is_some() {
        return closest_tick;
    }
    windows
        .iter()
        .enumerate()
        .filter(|(_, w)| {
            w.kind == target_kind
                && w.pool_label.as_ref() == target_pool
                && w.window_secs == fw.window.window_secs
        })
        .max_by_key(|(_, w)| window_urgency_key(w))
        .map(|(idx, _)| idx)
}

fn push_inspector_attempt_row(rows: &mut Vec<HudRow<'_>>, provider: &ProviderSnapshot) {
    if let Some(att) = provider.last_attempt.as_ref().filter(|a| a.is_failure()) {
        let detail = att
            .detail
            .as_ref()
            .map_or_else(String::new, |d| format!(": {d}"));
        rows.push(HudRow::Text {
            text: format!("    attempt — {}{detail}", att.kind.slug()),
            warn: true,
        });
    }
}

fn push_inspector_fallback_rows<'a>(
    rows: &mut Vec<HudRow<'a>>,
    provider: &'a ProviderSnapshot,
    fallback_prefix: &str,
    fallback_text: &'a str,
    fallback_warn: bool,
) {
    if let Some(att) = provider
        .last_attempt
        .as_ref()
        .filter(|a| a.kind == pace_core::RefreshAttemptKind::DisconnectIncomplete)
    {
        let detail = att.detail.as_ref().map_or(fallback_text, |d| d.as_str());
        rows.push(HudRow::Text {
            text: format!("    {} — {detail}", att.kind.slug()),
            warn: true,
        });
    } else {
        rows.push(HudRow::Text {
            text: format!("    {fallback_prefix} — {fallback_text}"),
            warn: fallback_warn,
        });
        push_inspector_attempt_row(rows, provider);
    }
}

fn push_inspector_degraded_rows<'a>(
    rows: &mut Vec<HudRow<'a>>,
    provider: &'a ProviderSnapshot,
    reason: &'a str,
    path_note: String,
    is_selected: bool,
) {
    rows.push(HudRow::Title {
        left: format!("! {}", provider.display_name),
        right: path_note,
        selected: is_selected,
        warn: true,
    });
    push_inspector_fallback_rows(rows, provider, "degraded", reason, true);
}

fn push_inspector_provider_rows<'a>(
    rows: &mut Vec<HudRow<'a>>,
    provider: &'a ProviderSnapshot,
    is_selected: bool,
    focused_warning: Option<&ObservedWarning>,
    captured_at: u64,
    now_unix: u64,
) {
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
            let stale_note = provider_stale_note(provider, windows, captured_at, now_unix);
            rows.push(HudRow::Title {
                left: if stale_note.is_some() {
                    format!("! {}", provider.display_name)
                } else {
                    provider.display_name.to_string()
                },
                right: path_note,
                selected: is_selected,
                warn: stale_note.is_some(),
            });
            let focused_idx =
                find_focused_window_idx(provider, windows, focused_warning, captured_at);
            let mut evidence_line: Option<String> = None;
            for (win_idx, w) in windows.iter().enumerate() {
                let is_focused = focused_idx == Some(win_idx);
                if is_focused && let Some(fw) = focused_warning {
                    evidence_line = Some(format_inspector_evidence_line(fw, now_unix));
                }
                rows.push(HudRow::Window {
                    window: w,
                    focused: is_focused,
                });
            }
            push_inspector_attempt_row(rows, provider);
            if let Some(ev_text) = evidence_line {
                rows.push(HudRow::Text {
                    text: ev_text,
                    warn: false,
                });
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
            let has_fail = provider
                .last_attempt
                .as_ref()
                .is_some_and(pace_core::RefreshAttempt::is_failure);
            rows.push(HudRow::Title {
                left: if has_fail {
                    format!("! {}", provider.display_name)
                } else {
                    provider.display_name.to_string()
                },
                right: path_note,
                selected: is_selected,
                warn: has_fail,
            });
            push_inspector_fallback_rows(rows, provider, "unconfigured", hint.as_str(), false);
        }
        ProviderState::Degraded { reason } => {
            push_inspector_degraded_rows(rows, provider, reason.as_str(), path_note, is_selected);
        }
    }
}

fn render_inspector(
    frame: &mut Frame<'_>,
    area: Rect,
    snapshot: &DashboardSnapshot,
    selected: usize,
    focused_warning: Option<&ObservedWarning>,
    scroll_offset: usize,
    now_unix: u64,
) -> usize {
    let mut rows: Vec<HudRow<'_>> = Vec::new();
    let mut focus_range: Option<(usize, usize)> = None;

    for (idx, provider) in snapshot.providers.iter().enumerate() {
        let start_row = rows.len();
        let is_selected = idx == selected;
        push_inspector_provider_rows(
            &mut rows,
            provider,
            is_selected,
            focused_warning,
            snapshot.captured_at_unix_secs,
            now_unix,
        );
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
    let max_right = area.width.saturating_sub(18).max(28);
    let right_width = u16::try_from(right.chars().count())
        .unwrap_or(u16::MAX)
        .clamp(28, max_right);
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Min(18), Constraint::Length(right_width)])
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

fn render_window_row(frame: &mut Frame<'_>, area: Rect, w: &QuotaWindow, focused: bool) {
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

    let prefix = if focused { "▸ " } else { "  " };
    let win_label = w.kind.duration_label(Some(w.window_secs.as_secs()));
    let axis = w.pool_label.as_ref().map_or_else(
        || format!("{prefix}{win_label:>3}"),
        |pool| format!("{prefix}{win_label}·{pool}"),
    );
    let axis_style = if focused {
        Style::default()
            .fg(Color::Reset)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::Gray)
    };
    frame.render_widget(Paragraph::new(Span::styled(axis, axis_style)), cols[0]);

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
    let mut attention_names: Vec<&str> = Vec::new();
    let mut degraded_names: Vec<&str> = Vec::new();
    for p in &snapshot.providers {
        match p.state {
            ProviderState::Unconfigured { .. } => {
                if p.last_attempt
                    .as_ref()
                    .is_some_and(pace_core::RefreshAttempt::is_failure)
                {
                    attention_names.push(p.short_code.as_str());
                } else {
                    idle_names.push(p.short_code.as_str());
                }
            }
            ProviderState::Degraded { .. } => degraded_names.push(p.short_code.as_str()),
            ProviderState::Active { .. } => {}
        }
    }

    let mut status_parts = Vec::new();
    if !degraded_names.is_empty() {
        status_parts.push(format!("degraded: {}", degraded_names.join(", ")));
    }
    if !attention_names.is_empty() {
        status_parts.push(format!("attention: {}", attention_names.join(", ")));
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

    let left_color = if degraded_names.is_empty() && attention_names.is_empty() {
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
