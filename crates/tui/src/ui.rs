use crate::ColorMode;
use crate::bullet_graph::BulletGraph;
use crate::format::{
    format_duration_compact, format_pace_verdict, format_token_split, format_tokens_compact,
    format_tokens_per_min, format_usd_compact,
};
use pace_core::{
    AllowanceHistoryPoint, DashboardSnapshot, NonEmptyLabel, ObservedWarning, PaceStatus,
    ProviderId, ProviderSnapshot, ProviderState, QuotaWindow, ResetTokensSummary, SourceHealth,
    SpendSnapshot, compute_observation_id, extract_observed_warning,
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
    /// Layer 2: local-first daily token usage and API-equivalent spend telemetry.
    Spend,
}

/// Supported lookback presets for interactive Spend views (`7d`, `30d`, `90d`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SpendPeriod {
    /// Last 7 calendar days.
    Days7,
    /// Last 30 calendar days (default).
    #[default]
    Days30,
    /// Last 90 calendar days.
    Days90,
}

impl SpendPeriod {
    /// Returns the lookback duration in days (`7`, `30`, or `90`).
    #[must_use]
    pub const fn days(self) -> u16 {
        match self {
            Self::Days7 => 7,
            Self::Days30 => 30,
            Self::Days90 => 90,
        }
    }

    /// Advances to the next preset (`7d -> 30d -> 90d -> 7d`).
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Days7 => Self::Days30,
            Self::Days30 => Self::Days90,
            Self::Days90 => Self::Days7,
        }
    }

    /// Concise display tag (`7d`, `30d`, `90d`).
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Days7 => "7d",
            Self::Days30 => "30d",
            Self::Days90 => "90d",
        }
    }
}

/// Interactive TUI navigation and view state.
#[derive(Debug, Clone, Default)]
pub struct TuiState {
    /// Current disclosure mode.
    pub mode: UiMode,
    /// Selected provider index (used in Inspector mode).
    pub selected: usize,
    /// Provider ID and optional account label anchored across background refreshes so selection never drifts.
    pub selected_provider: Option<(ProviderId, Option<NonEmptyLabel>)>,
    /// Exact limiting warning observation anchored via `[w]` handoff.
    pub focused_warning: Option<ObservedWarning>,
    /// Vertical line scroll offset for narrow/short terminals.
    pub scroll_offset: usize,
    /// Whether a background quota telemetry refresh is currently in flight.
    pub refreshing: bool,
    /// Whether a background local spend scan is currently in flight.
    pub spend_refreshing: bool,
    /// Active lookback period for Spend mode (`7d`, `30d`, `90d`).
    pub spend_period: SpendPeriod,
    /// Terminal color policy (`Color` by default, or `NoColor` when `NO_COLOR` is non-empty).
    pub color_mode: ColorMode,
}

impl TuiState {
    /// Toggles between Compact HUD and Inspector modes.
    pub const fn toggle_mode(&mut self) {
        self.mode = match self.mode {
            UiMode::CompactHud => UiMode::Inspector,
            UiMode::Inspector | UiMode::Spend => UiMode::CompactHud,
        };
        self.scroll_offset = 0;
    }

    /// Toggles the Spend telemetry view (`Spend` <-> `CompactHud`).
    pub const fn toggle_spend(&mut self) {
        self.mode = match self.mode {
            UiMode::Spend => UiMode::CompactHud,
            UiMode::CompactHud | UiMode::Inspector => UiMode::Spend,
        };
        self.scroll_offset = 0;
    }

    /// Cycles the active Spend lookback period (`7d -> 30d -> 90d -> 7d`) and resets scroll offset.
    pub const fn cycle_spend_period(&mut self) -> u16 {
        self.spend_period = self.spend_period.next();
        self.scroll_offset = 0;
        self.spend_period.days()
    }

    /// Jumps to Inspector focused on `snapshot.bottleneck`'s exact provider and limiting window.
    pub fn focus_warning(&mut self, snapshot: &DashboardSnapshot) -> bool {
        let Some(warning) = extract_observed_warning(snapshot) else {
            return false;
        };
        let Some(idx) = snapshot
            .providers
            .iter()
            .position(|p| (p.id, &p.account_label) == (warning.provider_id, &warning.account_label))
            .or_else(|| {
                warning.account_label.is_none().then(|| {
                    snapshot
                        .providers
                        .iter()
                        .position(|p| p.id == warning.provider_id)
                })?
            })
        else {
            return false;
        };
        self.mode = UiMode::Inspector;
        self.selected = idx;
        self.selected_provider = snapshot
            .providers
            .get(idx)
            .map(|p| (p.id, p.account_label.clone()));
        self.focused_warning = Some(warning);
        self.scroll_offset = 0;
        true
    }

    /// Re-anchors `selected` to `selected_provider` after a background snapshot refresh.
    pub fn sync_selection(&mut self, providers: &[ProviderSnapshot]) {
        if let Some((target_id, ref target_account)) = self.selected_provider
            && let Some(idx) = providers
                .iter()
                .position(|p| (p.id, &p.account_label) == (target_id, target_account))
                .or_else(|| {
                    target_account
                        .is_none()
                        .then(|| providers.iter().position(|p| p.id == target_id))?
                })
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
            self.selected_provider = providers
                .get(self.selected)
                .map(|p| (p.id, p.account_label.clone()));
        }
    }

    /// Moves selection (in Inspector) or scroll offset (in Compact HUD) down cleanly, syncing `selected_provider`.
    pub fn move_next(&mut self, providers: &[ProviderSnapshot]) {
        self.select_next(providers.len());
        if self.mode == UiMode::Inspector {
            self.selected_provider = providers
                .get(self.selected)
                .map(|p| (p.id, p.account_label.clone()));
        }
    }

    /// Moves selection (in Inspector) or scroll offset (in Compact HUD / Spend) up cleanly.
    pub const fn select_prev(&mut self, len: usize) {
        match self.mode {
            UiMode::CompactHud | UiMode::Spend => {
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

    /// Moves selection (in Inspector) or scroll offset (in Compact HUD / Spend) down cleanly.
    pub const fn select_next(&mut self, len: usize) {
        match self.mode {
            UiMode::CompactHud | UiMode::Spend => {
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

const fn secondary_style(color_mode: ColorMode) -> Style {
    if color_mode.is_no_color() {
        Style::new().fg(Color::Reset).bg(Color::Reset)
    } else {
        Style::new().fg(Color::Gray)
    }
}

const fn muted_style(color_mode: ColorMode) -> Style {
    if color_mode.is_no_color() {
        Style::new()
            .fg(Color::Reset)
            .bg(Color::Reset)
            .add_modifier(Modifier::DIM)
    } else {
        Style::new().fg(Color::DarkGray)
    }
}

const fn warn_style(color_mode: ColorMode) -> Style {
    if color_mode.is_no_color() {
        Style::new()
            .fg(Color::Reset)
            .bg(Color::Reset)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::new().fg(Color::Yellow)
    }
}

const fn warn_bold_style(color_mode: ColorMode) -> Style {
    if color_mode.is_no_color() {
        Style::new()
            .fg(Color::Reset)
            .bg(Color::Reset)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD)
    }
}

const fn pace_style(pace: &PaceStatus, color_mode: ColorMode) -> Style {
    if color_mode.is_no_color() {
        match pace {
            PaceStatus::BurningHot { .. } | PaceStatus::Exhausted => Style::new()
                .fg(Color::Reset)
                .bg(Color::Reset)
                .add_modifier(Modifier::BOLD),
            PaceStatus::OnPace { .. } | PaceStatus::Unknown => {
                Style::new().fg(Color::Reset).bg(Color::Reset)
            }
        }
    } else {
        match pace {
            PaceStatus::BurningHot { .. } => {
                Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD)
            }
            PaceStatus::Exhausted => Style::new().fg(Color::Red).add_modifier(Modifier::BOLD),
            PaceStatus::OnPace { .. } | PaceStatus::Unknown => Style::new().fg(Color::Gray),
        }
    }
}

/// Renders the entire `pace` terminal dashboard into `frame`, clamping scroll state to valid bounds.
pub fn render_dashboard(frame: &mut Frame<'_>, snapshot: &DashboardSnapshot, state: &mut TuiState) {
    render_dashboard_with_spend_at(frame, snapshot, None, state, snapshot.captured_at_unix_secs);
}

/// Renders the dashboard using an explicit wall-clock `now_unix` for observation age labels.
pub fn render_dashboard_at(
    frame: &mut Frame<'_>,
    snapshot: &DashboardSnapshot,
    state: &mut TuiState,
    now_unix: u64,
) {
    render_dashboard_with_spend_at(frame, snapshot, None, state, now_unix);
}

/// Renders the `pace` terminal dashboard with optional local token & spend telemetry.
pub fn render_dashboard_with_spend(
    frame: &mut Frame<'_>,
    snapshot: &DashboardSnapshot,
    spend: Option<&SpendSnapshot>,
    state: &mut TuiState,
) {
    render_dashboard_with_spend_at(
        frame,
        snapshot,
        spend,
        state,
        snapshot.captured_at_unix_secs,
    );
}

/// Renders the dashboard with optional spend telemetry and explicit wall-clock `now_unix`.
pub fn render_dashboard_with_spend_at(
    frame: &mut Frame<'_>,
    snapshot: &DashboardSnapshot,
    spend: Option<&SpendSnapshot>,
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

    let header_syncing = if state.mode == UiMode::Spend {
        state.spend_refreshing
    } else {
        state.refreshing
    };
    render_header(
        frame,
        chunks[0],
        snapshot,
        state.mode,
        header_syncing,
        state.color_mode,
    );

    state.scroll_offset = match state.mode {
        UiMode::CompactHud => render_compact_hud(frame, chunks[1], snapshot, state, now_unix),
        UiMode::Inspector => render_inspector(frame, chunks[1], snapshot, state, now_unix),
        UiMode::Spend => render_spend_view(frame, chunks[1], spend, state),
    };

    render_footer(
        frame,
        chunks[2],
        snapshot,
        state.mode,
        spend.is_some(),
        state.color_mode,
    );
}

fn render_header(
    frame: &mut Frame<'_>,
    area: Rect,
    snapshot: &DashboardSnapshot,
    mode: UiMode,
    refreshing: bool,
    color_mode: ColorMode,
) {
    let mode_tag = match mode {
        UiMode::CompactHud => "HUD",
        UiMode::Inspector => "INSPECTOR",
        UiMode::Spend => "SPEND",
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
        spans.push(Span::styled(txt, pace_style(&b.pace, color_mode)));
    } else if !has_anomaly {
        spans.push(Span::styled("idle", secondary_style(color_mode)));
    }

    let mut need_sep = snapshot.bottleneck.is_some() || !has_anomaly;
    if snapshot.degraded_count > 0 {
        if need_sep {
            spans.push(Span::raw("   "));
        }
        spans.push(Span::styled(
            format!("! {} degraded", snapshot.degraded_count),
            warn_bold_style(color_mode),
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
            warn_bold_style(color_mode),
        ));
    }

    spans.push(Span::raw("   "));
    spans.push(Span::styled(
        format!("[{mode_tag}]"),
        secondary_style(color_mode),
    ));

    if refreshing {
        spans.push(Span::raw("  "));
        spans.push(Span::styled("syncing…", muted_style(color_mode)));
    }

    let sep = "─".repeat(usize::from(area.width));
    let header = Paragraph::new(vec![
        Line::from(spans),
        Line::from(Span::styled(sep, muted_style(color_mode))),
    ]);
    frame.render_widget(header, area);
}

#[derive(Clone, Copy)]
enum HistorySpanKind {
    Gap,
    Reset,
    Sample,
}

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
    AllowanceHistory {
        trace: Vec<(String, HistorySpanKind)>,
        note: String,
    },
    Text {
        text: String,
        warn: bool,
    },
    Blank,
}

fn render_allowance_history_row(
    frame: &mut Frame<'_>,
    area: Rect,
    y: u16,
    trace: &[(String, HistorySpanKind)],
    note: &str,
    color_mode: ColorMode,
) {
    let sec = secondary_style(color_mode);
    let warn = warn_style(color_mode);
    let reset = Style::default()
        .fg(Color::Reset)
        .add_modifier(Modifier::BOLD);
    let styled_spans: Vec<Span<'_>> = trace
        .iter()
        .map(|(text, kind)| {
            let style = match kind {
                HistorySpanKind::Gap => warn,
                HistorySpanKind::Reset => reset,
                HistorySpanKind::Sample => sec,
            };
            Span::styled(text.as_str(), style)
        })
        .collect();
    let trace_w = styled_spans
        .iter()
        .map(Span::width)
        .sum::<usize>()
        .clamp(8, 26);
    let trace_col = u16::try_from(trace_w + 2).unwrap_or(28);
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Length(10),
            Constraint::Length(trace_col),
            Constraint::Min(10),
        ])
        .split(Rect::new(area.x + 2, y, area.width.saturating_sub(2), 1));
    frame.render_widget(Paragraph::new(Span::styled("history", sec)), cols[0]);
    frame.render_widget(Paragraph::new(Line::from(styled_spans)), cols[1]);
    frame.render_widget(Paragraph::new(Span::styled(note, sec)), cols[2]);
}

fn render_rows_scrolled(
    frame: &mut Frame<'_>,
    area: Rect,
    rows: &[HudRow<'_>],
    desired_start: usize,
    focus_range: Option<(usize, usize)>,
    color_mode: ColorMode,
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

    let axis_col_width = window_axis_width(rows);

    for (slot, row) in rows.iter().skip(start).take(visible_slots).enumerate() {
        let y = area.y + u16::try_from(slot).unwrap_or(0);
        let row_rect = Rect::new(area.x, y, area.width, 1);
        match row {
            HudRow::Title {
                left,
                right,
                selected,
                warn,
            } => render_provider_title_row(
                frame, row_rect, left, right, *selected, *warn, color_mode,
            ),
            HudRow::Window { window, focused } => {
                render_window_row(
                    frame,
                    row_rect,
                    window,
                    *focused,
                    axis_col_width,
                    color_mode,
                );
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
                let sec = secondary_style(color_mode);
                frame.render_widget(Paragraph::new(Span::styled("trend", sec)), cols[0]);
                frame.render_widget(Sparkline::default().data(data).max(100).style(sec), cols[1]);
                frame.render_widget(Paragraph::new(Span::styled(note.as_str(), sec)), cols[2]);
            }
            HudRow::AllowanceHistory { trace, note } => {
                render_allowance_history_row(frame, area, y, trace, note, color_mode);
            }
            HudRow::Text { text, warn } => {
                let style = if *warn {
                    warn_style(color_mode)
                } else {
                    secondary_style(color_mode)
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
                secondary_style(color_mode),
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

fn format_reset_tokens_compact(rt: &ResetTokensSummary, now_unix: u64) -> String {
    let noun = if rt.available_count == 1 {
        "reset"
    } else {
        "resets"
    };
    let state = if rt.usable_now { "available" } else { "banked" };
    let mut parts = vec![format!("  ↻ {} {noun} {state}", rt.available_count)];
    if let Some(scope) = &rt.scope_label {
        parts.push(scope.to_string());
    }
    if let Some(exp) = rt.earliest_expires_at_unix_secs {
        parts.push(format!(
            "exp {}",
            format_duration_compact(exp.saturating_sub(now_unix))
        ));
    } else if !rt.usable_now {
        parts.push(
            if rt.requires_limit {
                "at limit"
            } else {
                "cooldown"
            }
            .to_owned(),
        );
    }
    parts.join(" · ")
}

fn format_tui_provider_title(
    provider: &ProviderSnapshot,
    base: &str,
    multi_account: bool,
) -> String {
    match provider.account_label.as_ref() {
        Some(acct) if multi_account => format!("{base} ({acct})"),
        _ => base.to_owned(),
    }
}

fn push_compact_hud_provider_rows<'a>(
    rows: &mut Vec<HudRow<'a>>,
    provider: &'a ProviderSnapshot,
    multi_account: bool,
    captured_at: u64,
    now_unix: u64,
) {
    match &provider.state {
        ProviderState::Active {
            plan_label,
            windows,
            ..
        } => {
            let title = format_tui_provider_title(provider, plan_label.as_str(), multi_account);
            let stale_note = provider_stale_note(provider, windows, captured_at, now_unix);
            let primary_reset = windows
                .first()
                .and_then(|w| w.resets_in_secs)
                .map_or_else(String::new, |secs| {
                    format!("resets {}", format_duration_compact(secs))
                });
            let (title_left, title_right, warn) = stale_note.as_ref().map_or_else(
                || (title.clone(), primary_reset, false),
                |note| (format!("! {title}"), note.clone(), true),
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
            if let Some(rt) = provider
                .reset_tokens
                .as_ref()
                .filter(|rt| rt.is_active_at(now_unix))
            {
                rows.push(HudRow::Text {
                    text: format_reset_tokens_compact(rt, now_unix),
                    warn: false,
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
            let title =
                format_tui_provider_title(provider, provider.display_name.as_str(), multi_account);
            rows.push(HudRow::Title {
                left: format!("! {title}"),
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
                let title = format_tui_provider_title(
                    provider,
                    provider.display_name.as_str(),
                    multi_account,
                );
                rows.push(HudRow::Title {
                    left: format!("! {title}"),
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
    state: &TuiState,
    now_unix: u64,
) -> usize {
    let mut rows: Vec<HudRow<'_>> = Vec::new();
    for provider in &snapshot.providers {
        let multi_account = snapshot
            .providers
            .iter()
            .filter(|other| other.id == provider.id)
            .count()
            > 1;
        push_compact_hud_provider_rows(
            &mut rows,
            provider,
            multi_account,
            snapshot.captured_at_unix_secs,
            now_unix,
        );
    }

    if rows.is_empty() {
        let lines = if state.refreshing {
            vec![
                Line::raw(""),
                Line::styled(
                    "  Probing local AI providers…",
                    secondary_style(state.color_mode),
                ),
                Line::styled(
                    "  Live CLI quotas appear automatically as each tool responds.",
                    muted_style(state.color_mode),
                ),
            ]
        } else {
            vec![
                Line::raw(""),
                Line::styled(
                    "  No active provider telemetry found yet.",
                    secondary_style(state.color_mode),
                ),
                Line::styled(
                    "  Press [Tab] for Inspector setup paths or run `pace doctor`.",
                    muted_style(state.color_mode),
                ),
            ]
        };
        let empty = Paragraph::new(lines);
        frame.render_widget(empty, area);
        return 0;
    }

    render_rows_scrolled(
        frame,
        area,
        &rows,
        state.scroll_offset,
        None,
        state.color_mode,
    )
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
    multi_account: bool,
    reason: &'a str,
    path_note: String,
    is_selected: bool,
) {
    let title = format_tui_provider_title(provider, provider.display_name.as_str(), multi_account);
    rows.push(HudRow::Title {
        left: format!("! {title}"),
        right: path_note,
        selected: is_selected,
        warn: true,
    });
    push_inspector_fallback_rows(rows, provider, "degraded", reason, true);
}

fn has_usable_allowance_history(history: &[AllowanceHistoryPoint]) -> bool {
    history.len() >= 2
        && history.windows(2).any(|pair| {
            pair[0].used_percent != pair[1].used_percent
                || pair[1].reset_boundary
                || pair[1].offline_gap
        })
}

fn history_block_char(used_percent: u8) -> char {
    const BLOCKS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let idx = (usize::from(used_percent.min(100)) * 7 + 50) / 100;
    BLOCKS[idx.min(7)]
}

fn build_allowance_history_row(
    history: &[AllowanceHistoryPoint],
) -> (Vec<(String, HistorySpanKind)>, String) {
    const MAX_TRACE_COLS: usize = 24;
    let mut start_idx = history.len();
    let mut used_cols = 0_usize;
    for (idx, pt) in history.iter().enumerate().rev() {
        let marker_cols = if idx > 0 {
            usize::from(pt.offline_gap) + usize::from(pt.reset_boundary)
        } else {
            0
        };
        let point_cols = 1 + marker_cols;
        if start_idx < history.len() && used_cols + point_cols > MAX_TRACE_COLS {
            break;
        }
        start_idx = idx;
        used_cols = used_cols.saturating_add(point_cols);
    }

    let visible = &history[start_idx..];
    let mut spans: Vec<(String, HistorySpanKind)> = Vec::with_capacity(visible.len() * 2);
    for (pos, pt) in visible.iter().enumerate() {
        if pos > 0 && pt.offline_gap {
            spans.push(("⋯".to_owned(), HistorySpanKind::Gap));
        }
        if pos > 0 && pt.reset_boundary {
            spans.push(("│".to_owned(), HistorySpanKind::Reset));
        }
        spans.push((
            history_block_char(pt.used_percent).to_string(),
            HistorySpanKind::Sample,
        ));
    }

    let first_pct = history.first().map_or(0, |pt| pt.used_percent);
    let last_pct = history.last().map_or(0, |pt| pt.used_percent);
    let window_prefix = history
        .last()
        .and_then(|pt| pt.window_kind)
        .map_or_else(String::new, |kind| format!("{} ", kind.short_label()));
    let mut parts = vec![format!("{window_prefix}{first_pct}%→{last_pct}%")];
    if let (Some(first), Some(last)) = (history.first(), history.last()) {
        let span_secs = last
            .observed_at_unix_secs
            .saturating_sub(first.observed_at_unix_secs);
        if span_secs >= 60 {
            parts.push(format_duration_compact(span_secs));
        }
    }
    let reset_count = history
        .iter()
        .skip(1)
        .filter(|pt| pt.reset_boundary)
        .count();
    if reset_count > 0 {
        let noun = if reset_count == 1 { "reset" } else { "resets" };
        parts.push(format!("↻{reset_count} {noun}"));
    }
    let gap_count = history.iter().skip(1).filter(|pt| pt.offline_gap).count();
    if gap_count > 0 {
        let noun = if gap_count == 1 { "gap" } else { "gaps" };
        parts.push(format!("⋯{gap_count} {noun}"));
    }
    (spans, parts.join(" · "))
}

fn push_inspector_attribution_rows<'a>(
    rows: &mut Vec<HudRow<'a>>,
    provider: &'a ProviderSnapshot,
    sparkline: &[u8],
    allowance_history: &[AllowanceHistoryPoint],
    top_attribution: Option<&pace_core::AttributionSummary>,
    evidence_line: Option<String>,
    now_unix: u64,
) {
    if let Some(rt) = provider
        .reset_tokens
        .as_ref()
        .filter(|rt| rt.is_active_at(now_unix))
    {
        rows.push(HudRow::Text {
            text: format_reset_tokens_compact(rt, now_unix),
            warn: false,
        });
        if let Some(hint) = &rt.redeem_hint {
            rows.push(HudRow::Text {
                text: format!("    {hint}"),
                warn: false,
            });
        }
    }
    if let Some(ev_text) = evidence_line {
        rows.push(HudRow::Text {
            text: ev_text,
            warn: false,
        });
    }
    let attr_text = top_attribution.map(|a| {
        let cache_note = a.cache_hit_ratio.map_or_else(String::new, |r| {
            format!(" · {}% cache", r.percent_rounded())
        });
        format!("  {} · {}{}", a.top_project, a.top_model, cache_note)
    });
    if has_usable_allowance_history(allowance_history) {
        let (trace, note) = build_allowance_history_row(allowance_history);
        rows.push(HudRow::AllowanceHistory { trace, note });
        if let Some(text) = attr_text {
            rows.push(HudRow::Text { text, warn: false });
        }
        return;
    }
    let has_trend = sparkline.windows(2).any(|pair| pair[0] != pair[1]);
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

fn push_inspector_provider_rows<'a>(
    rows: &mut Vec<HudRow<'a>>,
    provider: &'a ProviderSnapshot,
    is_selected: bool,
    multi_account: bool,
    focused_warning: Option<&ObservedWarning>,
    captured_at: u64,
    now_unix: u64,
) {
    let title = format_tui_provider_title(provider, provider.display_name.as_str(), multi_account);
    let path_note = provider
        .detected_path
        .as_deref()
        .unwrap_or("not detected")
        .to_owned();

    match &provider.state {
        ProviderState::Active {
            windows,
            sparkline,
            allowance_history,
            top_attribution,
            ..
        } => {
            let stale_note = provider_stale_note(provider, windows, captured_at, now_unix);
            rows.push(HudRow::Title {
                left: if stale_note.is_some() {
                    format!("! {title}")
                } else {
                    title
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
            push_inspector_attribution_rows(
                rows,
                provider,
                sparkline,
                allowance_history,
                top_attribution.as_ref(),
                evidence_line,
                now_unix,
            );
        }
        ProviderState::Unconfigured { hint } => {
            let has_fail = provider
                .last_attempt
                .as_ref()
                .is_some_and(pace_core::RefreshAttempt::is_failure);
            rows.push(HudRow::Title {
                left: if has_fail {
                    format!("! {title}")
                } else {
                    title
                },
                right: path_note,
                selected: is_selected,
                warn: has_fail,
            });
            push_inspector_fallback_rows(rows, provider, "unconfigured", hint.as_str(), false);
        }
        ProviderState::Degraded { reason } => {
            push_inspector_degraded_rows(
                rows,
                provider,
                multi_account,
                reason.as_str(),
                path_note,
                is_selected,
            );
        }
    }
}

fn render_inspector(
    frame: &mut Frame<'_>,
    area: Rect,
    snapshot: &DashboardSnapshot,
    state: &TuiState,
    now_unix: u64,
) -> usize {
    let mut rows: Vec<HudRow<'_>> = Vec::new();
    let mut focus_range: Option<(usize, usize)> = None;

    for (idx, provider) in snapshot.providers.iter().enumerate() {
        let start_row = rows.len();
        let is_selected = idx == state.selected;
        let multi_account = snapshot
            .providers
            .iter()
            .filter(|other| other.id == provider.id)
            .count()
            > 1;
        push_inspector_provider_rows(
            &mut rows,
            provider,
            is_selected,
            multi_account,
            state.focused_warning.as_ref(),
            snapshot.captured_at_unix_secs,
            now_unix,
        );
        let end_row = rows.len();
        if is_selected {
            focus_range = Some((start_row, end_row));
        }
        rows.push(HudRow::Blank);
    }

    render_rows_scrolled(
        frame,
        area,
        &rows,
        state.scroll_offset,
        focus_range,
        state.color_mode,
    )
}

fn render_ratio_bar(fraction: f64, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let clamped = fraction.clamp(0.0, 1.0);
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "small terminal bar width (<= 40) scaled by clamped unit fraction"
    )]
    let filled = (clamped * width as f64).round().min(width as f64) as usize;
    let filled = if clamped > 0.0 && filled == 0 {
        1
    } else {
        filled
    };
    format!(
        "{}{}",
        "█".repeat(filled),
        "░".repeat(width.saturating_sub(filled))
    )
}

fn daily_blocks(values: &[f64]) -> String {
    const BLOCKS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    let max_val = values.iter().copied().fold(0.0_f64, f64::max);
    values
        .iter()
        .map(|&v| {
            if max_val <= 0.0 || v <= 0.0 {
                '·'
            } else {
                #[allow(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "clamped normalized index in 0..=7 for 8-level Unicode block"
                )]
                let idx = ((v / max_val).clamp(0.0, 1.0) * 7.0).round() as usize;
                BLOCKS[idx.min(7)]
            }
        })
        .collect()
}

#[allow(
    clippy::cast_precision_loss,
    reason = "proportional terminal bar scaling uses relative token counts"
)]
const fn tokens_as_f64(tokens: u64) -> f64 {
    tokens as f64
}

fn push_pair_or_split(rows: &mut Vec<HudRow<'_>>, left: &str, right: &str, width: usize) {
    let pair = format!("  {left} · {right}");
    if display_width(&pair) <= width {
        rows.push(HudRow::Text {
            text: pair,
            warn: false,
        });
    } else {
        rows.push(HudRow::Text {
            text: format!(
                "  {}",
                truncate_display_width_ellipsis(left, width.saturating_sub(2))
            ),
            warn: false,
        });
        rows.push(HudRow::Text {
            text: format!(
                "  {}",
                truncate_display_width_ellipsis(right, width.saturating_sub(2))
            ),
            warn: false,
        });
    }
}

fn format_est_usd_tui(cost_usd: f64, total_tokens: u64, has_unpriced: bool) -> String {
    if !has_unpriced {
        return format!("est. {}", format_usd_compact(cost_usd));
    }
    if cost_usd <= 0.0 && total_tokens > 0 {
        return "unpriced".to_owned();
    }
    if cost_usd > 0.0 {
        return format!("est. {}+", format_usd_compact(cost_usd));
    }
    format!("est. {}", format_usd_compact(0.0))
}

struct SpendKpiSegments<'a> {
    window_days: u16,
    has_partial_coverage: bool,
    today: &'a str,
    week: &'a str,
    period: &'a str,
    cache: &'a str,
    rate: Option<&'a str>,
    right: &'a str,
}

fn push_narrow_spend_kpi_rows(
    rows: &mut Vec<HudRow<'_>>,
    segs: &SpendKpiSegments<'_>,
    width: usize,
) {
    let push_cache_and_rate = |rows: &mut Vec<HudRow<'_>>| {
        if let Some(rate) = segs.rate {
            push_pair_or_split(rows, segs.cache, rate, width);
        } else {
            rows.push(HudRow::Text {
                text: format!("  {}", segs.cache),
                warn: false,
            });
        }
    };
    if segs.window_days == 7 {
        push_pair_or_split(rows, segs.today, segs.period, width);
        push_cache_and_rate(rows);
    } else if segs.window_days == 1 {
        push_pair_or_split(rows, segs.today, segs.week, width);
        if segs.has_partial_coverage {
            push_pair_or_split(rows, "[partial]", segs.right, width);
        } else {
            push_cache_and_rate(rows);
        }
    } else {
        push_pair_or_split(rows, segs.today, segs.week, width);
        push_pair_or_split(rows, segs.period, segs.cache, width);
        if let Some(rate) = segs.rate {
            rows.push(HudRow::Text {
                text: format!("  {rate}"),
                warn: false,
            });
        }
    }
}

fn push_spend_kpi_rows(rows: &mut Vec<HudRow<'_>>, snap: &SpendSnapshot, width: u16) {
    let today_has_unpriced = snap
        .daily
        .iter()
        .find(|d| d.date == snap.today_date)
        .is_some_and(|d| d.has_unpriced);
    let period_has_unpriced = snap.daily.iter().any(|d| d.has_unpriced)
        || snap.by_provider.iter().any(|p| p.has_unpriced);
    let week_has_unpriced = snap.daily.iter().rev().take(7).any(|d| d.has_unpriced)
        || (snap.window_days < 7 && snap.has_unpriced_models);
    let today_seg = format!(
        "Today {} ({})",
        format_tokens_compact(snap.today.total_tokens),
        format_est_usd_tui(
            snap.today.cost_usd,
            snap.today.total_tokens,
            today_has_unpriced,
        ),
    );
    let week_seg = format!(
        "7d {} ({})",
        format_tokens_compact(snap.last_7d.total_tokens),
        format_est_usd_tui(
            snap.last_7d.cost_usd,
            snap.last_7d.total_tokens,
            week_has_unpriced,
        ),
    );
    let period_seg = format!(
        "{}d {} ({}){}",
        snap.window_days,
        format_tokens_compact(snap.period.total_tokens),
        format_est_usd_tui(
            snap.period.cost_usd,
            snap.period.total_tokens,
            period_has_unpriced,
        ),
        if snap.has_partial_coverage {
            " [partial]"
        } else {
            ""
        },
    );
    let cache_seg = snap.period.cache_hit_ratio.map_or_else(
        || "cache —".to_owned(),
        |r| format!("cache {}% hit", r.percent_rounded()),
    );
    let rate_seg = snap
        .recent_tokens_per_min
        .filter(|&rate| rate > 0)
        .map(format_tokens_per_min);
    let right_seg = rate_seg
        .as_ref()
        .map_or_else(|| cache_seg.clone(), |rate| format!("{cache_seg} · {rate}"));
    let mut left_parts = vec![today_seg.as_str()];
    if snap.window_days != 7 {
        left_parts.push(week_seg.as_str());
    }
    if snap.window_days != 1 {
        left_parts.push(period_seg.as_str());
    } else if snap.has_partial_coverage {
        left_parts.push("[partial]");
    }
    let left = left_parts.join("  ·  ");
    let right_reserved = right_seg.chars().count().max(28);
    let avail_left = usize::from(width).saturating_sub(right_reserved);
    let w = usize::from(width);
    if width < 76
        || left.chars().count().saturating_add(3) > avail_left
        || right_seg.chars().count() > w.saturating_sub(20)
    {
        let segs = SpendKpiSegments {
            window_days: snap.window_days,
            has_partial_coverage: snap.has_partial_coverage,
            today: &today_seg,
            week: &week_seg,
            period: &period_seg,
            cache: &cache_seg,
            rate: rate_seg.as_deref(),
            right: &right_seg,
        };
        push_narrow_spend_kpi_rows(rows, &segs, w);
    } else {
        rows.push(HudRow::Title {
            left,
            right: right_seg,
            selected: false,
            warn: false,
        });
    }
}

fn push_spend_token_split_rows(rows: &mut Vec<HudRow<'_>>, snap: &SpendSnapshot, width: u16) {
    let tokens = snap.period.tokens;
    if tokens.is_empty() {
        return;
    }
    let full = format!("  tokens {}", format_token_split(tokens));
    let w = usize::from(width);
    if display_width(&full) <= w {
        rows.push(HudRow::Text {
            text: full,
            warn: false,
        });
        return;
    }
    let io_part = format!(
        "in {} · out {}",
        format_tokens_compact(tokens.input),
        format_tokens_compact(tokens.output),
    );
    let cache_part = format!(
        "cache read {} · cache write {}",
        format_tokens_compact(tokens.cache_read),
        format_tokens_compact(tokens.cache_write),
    );
    push_pair_or_split(rows, &io_part, &cache_part, w);
    if tokens.reasoning > 0 {
        rows.push(HudRow::Text {
            text: format!("  reasoning {}", format_tokens_compact(tokens.reasoning)),
            warn: false,
        });
    }
}

fn build_spend_rows(snap: &SpendSnapshot, width: u16) -> Vec<HudRow<'_>> {
    let mut rows: Vec<HudRow<'_>> = Vec::new();
    push_spend_kpi_rows(&mut rows, snap, width);
    push_spend_token_split_rows(&mut rows, snap, width);

    let series: Vec<f64> = snap
        .daily
        .iter()
        .map(|d| tokens_as_f64(d.total_tokens))
        .collect();
    let first_day = snap.daily.first().map_or("", |d| d.date.as_str());
    let last_day = snap.daily.last().map_or("", |d| d.date.as_str());
    let full_daily = format!(
        "  daily  {}   ({first_day} .. {last_day})",
        daily_blocks(&series)
    );
    let daily_line = if full_daily.chars().count() <= usize::from(width) {
        full_daily
    } else {
        // Retain the newest days so today's activity is never clipped in narrow terminals.
        let max_blocks = usize::from(width).saturating_sub(2).max(1);
        let tail = &series[series.len().saturating_sub(max_blocks)..];
        format!("  {}", daily_blocks(tail))
    };
    rows.push(HudRow::Text {
        text: daily_line,
        warn: false,
    });
    rows.push(HudRow::Blank);

    push_spend_breakdown_rows(&mut rows, snap, width);
    rows.push(HudRow::Blank);
    push_wrapped_text_rows(&mut rows, &snap.pricing_note, width);
    rows
}

fn display_width(raw: &str) -> usize {
    Span::raw(raw).width()
}

fn truncate_display_width_ellipsis(raw: &str, max_cols: usize) -> String {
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

fn pad_right_display_width(raw: &str, target_cols: usize) -> String {
    let mut out = truncate_display_width_ellipsis(raw, target_cols);
    let pad = target_cols.saturating_sub(display_width(&out));
    for _ in 0..pad {
        out.push(' ');
    }
    out
}

fn push_wrapped_text_rows(rows: &mut Vec<HudRow<'_>>, text: &str, width: u16) {
    let max_cols = usize::from(width).saturating_sub(2).max(1);
    let mut line = String::new();
    let mut line_len = 0_usize;
    for word in text.split_whitespace() {
        let wlen = display_width(word);
        if line.is_empty() {
            if wlen <= max_cols {
                line.push_str(word);
                line_len = wlen;
            } else {
                rows.push(HudRow::Text {
                    text: format!("  {}", truncate_display_width_ellipsis(word, max_cols)),
                    warn: false,
                });
            }
        } else if line_len.saturating_add(1).saturating_add(wlen) <= max_cols {
            line.push(' ');
            line.push_str(word);
            line_len = line_len.saturating_add(1).saturating_add(wlen);
        } else {
            rows.push(HudRow::Text {
                text: format!("  {line}"),
                warn: false,
            });
            line.clear();
            line.push_str(word);
            line_len = wlen;
        }
    }
    if !line.is_empty() {
        rows.push(HudRow::Text {
            text: format!("  {}", truncate_display_width_ellipsis(&line, max_cols)),
            warn: false,
        });
    }
}

fn push_labeled_reading_rows(
    rows: &mut Vec<HudRow<'_>>,
    label: &str,
    reading: &str,
    width: u16,
    warn: bool,
) {
    let w = usize::from(width);
    // Reserve display cells for `  {label} · {reading}` (prefix 2 + sep 3).
    let overhead = 5_usize.saturating_add(display_width(reading));
    if w >= overhead.saturating_add(5) {
        let max_label = w - overhead;
        let clipped = truncate_display_width_ellipsis(label, max_label);
        rows.push(HudRow::Text {
            text: format!("  {clipped} · {reading}"),
            warn,
        });
    } else {
        rows.push(HudRow::Text {
            text: format!(
                "  {}",
                truncate_display_width_ellipsis(label, w.saturating_sub(2))
            ),
            warn,
        });
        rows.push(HudRow::Text {
            text: format!(
                "    {}",
                truncate_display_width_ellipsis(reading, w.saturating_sub(4))
            ),
            warn,
        });
    }
}

struct ProviderRowLayout {
    tok: String,
    est: String,
    partial: &'static str,
    cache: String,
    max_bar: usize,
}

fn plan_provider_row(
    p: &pace_core::ProviderSpendSummary,
    width: u16,
    desired_bar_w: usize,
) -> ProviderRowLayout {
    let w = usize::from(width);
    let tok = format_tokens_compact(p.period_tokens);
    let est = format_est_usd_tui(p.period_cost_usd, p.period_tokens, p.has_unpriced);
    let partial = if p.has_partial_coverage {
        " [partial]"
    } else {
        ""
    };
    let cache_full = if width >= 76 {
        p.cache_hit_ratio.map_or_else(String::new, |r| {
            format!(" · {}% cache", r.percent_rounded())
        })
    } else {
        String::new()
    };
    // Reserve non-negotiable space for the provider label, token count, cost estimate,
    // and `[partial]` marker BEFORE allocating the bar and optional cache suffix.
    let name_w = p.display_name.as_str().chars().count().max(14);
    let tok_w = tok.chars().count().max(7);
    let est_w = est.chars().count().max(13);
    let fixed_no_cache = 2 + name_w + 1 + 2 + tok_w + 6 + est_w + partial.chars().count();
    let cache_w = cache_full.chars().count();
    let (cache, max_bar) = if desired_bar_w == 0 {
        (String::new(), 0)
    } else if !cache_full.is_empty() && w >= fixed_no_cache + cache_w + 8 {
        (
            cache_full,
            (w - fixed_no_cache - cache_w).min(desired_bar_w),
        )
    } else if w >= fixed_no_cache + 6 {
        (String::new(), (w - fixed_no_cache).min(desired_bar_w))
    } else {
        (String::new(), 0)
    };
    ProviderRowLayout {
        tok,
        est,
        partial,
        cache,
        max_bar,
    }
}

fn push_spend_breakdown_rows(rows: &mut Vec<HudRow<'_>>, snap: &SpendSnapshot, width: u16) {
    if snap.by_provider.is_empty() {
        rows.push(HudRow::Text {
            text: format!("  No usage in the last {}d window.", snap.window_days),
            warn: false,
        });
        push_spend_model_project_rows(rows, snap, width);
        return;
    }
    rows.push(HudRow::Title {
        left: "By Provider".to_owned(),
        right: format!("{} tok", format_tokens_compact(snap.period.total_tokens)),
        selected: false,
        warn: false,
    });
    let max_provider = snap
        .by_provider
        .iter()
        .map(|p| tokens_as_f64(p.period_tokens))
        .fold(0.0_f64, f64::max);
    let desired_bar_w: usize = if width < 56 {
        0
    } else if width < 76 {
        8
    } else {
        18
    };
    let w = usize::from(width);
    let row_specs: Vec<ProviderRowLayout> = snap
        .by_provider
        .iter()
        .map(|p| plan_provider_row(p, width, desired_bar_w))
        .collect();
    let shared_bar_w = row_specs
        .iter()
        .filter(|spec| spec.max_bar > 0)
        .map(|spec| spec.max_bar)
        .min()
        .unwrap_or(0);
    for (p, spec) in snap.by_provider.iter().zip(row_specs) {
        let ratio = if max_provider > 0.0 {
            tokens_as_f64(p.period_tokens) / max_provider
        } else {
            0.0
        };
        let reading = format!("{} tok · {}{}", spec.tok, spec.est, spec.partial);
        if width < 44 {
            push_labeled_reading_rows(
                rows,
                p.short_code.as_str(),
                &reading,
                width,
                p.has_partial_coverage,
            );
            continue;
        }
        if spec.max_bar == 0 {
            let compact = format!(
                "  {:<10} {:>6} tok · {}{}",
                p.short_code.as_str(),
                spec.tok,
                spec.est,
                spec.partial,
            );
            if compact.chars().count() <= w {
                rows.push(HudRow::Text {
                    text: compact,
                    warn: p.has_partial_coverage,
                });
            } else {
                push_labeled_reading_rows(
                    rows,
                    p.short_code.as_str(),
                    &reading,
                    width,
                    p.has_partial_coverage,
                );
            }
            continue;
        }
        let bar_w = shared_bar_w.min(spec.max_bar);
        let text = format!(
            "  {:<14} {}  {:>7} tok  {:>13}{}{}",
            p.display_name.as_str(),
            render_ratio_bar(ratio, bar_w),
            spec.tok,
            spec.est,
            spec.cache,
            spec.partial,
        );
        rows.push(HudRow::Text {
            text,
            warn: p.has_partial_coverage,
        });
    }

    push_spend_model_project_rows(rows, snap, width);
}

fn sanitize_tui_label(raw: &str) -> String {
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

fn push_spend_model_project_rows(rows: &mut Vec<HudRow<'_>>, snap: &SpendSnapshot, width: u16) {
    if !snap.by_model.is_empty() {
        rows.push(HudRow::Blank);
        rows.push(HudRow::Title {
            left: "Top Models".to_owned(),
            right: format!("{} tracked", snap.by_model.len()),
            selected: false,
            warn: false,
        });
        for m in snap.by_model.iter().take(6) {
            let est = format_est_usd_tui(m.cost_usd, m.total_tokens, m.has_unpriced || !m.priced);
            let marker = if !m.priced {
                " (unpriced)"
            } else if m.has_unpriced {
                " (partial)"
            } else {
                ""
            };
            let labeled = format!(
                "{} ({})",
                sanitize_tui_label(m.model.as_str()),
                m.provider_id.short_code()
            );
            let reading = format!("{} · {est}{marker}", format_tokens_compact(m.total_tokens));
            let wide_reading = format!(
                "{:>7} tok  {:>13}{marker}",
                format_tokens_compact(m.total_tokens),
                est,
            );
            let min_wide = 35_usize.saturating_add(display_width(&wide_reading));
            if usize::from(width) < min_wide {
                push_labeled_reading_rows(
                    rows,
                    &labeled,
                    &reading,
                    width,
                    !m.priced || m.has_unpriced,
                );
            } else {
                rows.push(HudRow::Text {
                    text: format!("  {} {wide_reading}", pad_right_display_width(&labeled, 32)),
                    warn: !m.priced || m.has_unpriced,
                });
            }
        }
    }

    if !snap.by_project.is_empty() {
        rows.push(HudRow::Blank);
        rows.push(HudRow::Title {
            left: "Top Projects".to_owned(),
            right: format!("{} tracked", snap.by_project.len()),
            selected: false,
            warn: false,
        });
        for proj in snap.by_project.iter().take(5) {
            let project = sanitize_tui_label(proj.project.as_str());
            let est = format_est_usd_tui(proj.cost_usd, proj.total_tokens, proj.has_unpriced);
            let reading = format!("{} · {est}", format_tokens_compact(proj.total_tokens));
            let wide_reading = format!(
                "{:>7} tok  {:>13}",
                format_tokens_compact(proj.total_tokens),
                est,
            );
            let min_wide = 35_usize.saturating_add(display_width(&wide_reading));
            if usize::from(width) < min_wide {
                push_labeled_reading_rows(rows, &project, &reading, width, false);
            } else {
                rows.push(HudRow::Text {
                    text: format!("  {} {wide_reading}", pad_right_display_width(&project, 32)),
                    warn: false,
                });
            }
        }
    }
}

fn render_spend_view(
    frame: &mut Frame<'_>,
    area: Rect,
    spend: Option<&SpendSnapshot>,
    state: &TuiState,
) -> usize {
    let color_mode = state.color_mode;
    let Some(snap) = spend else {
        let msg = if state.spend_refreshing {
            "  Scanning local session logs for token usage & spend…"
        } else {
            "  No local token spend telemetry loaded yet."
        };
        frame.render_widget(
            Paragraph::new(vec![
                Line::raw(""),
                Line::styled(msg, secondary_style(color_mode)),
            ]),
            area,
        );
        return 0;
    };

    if snap.today.total_tokens == 0
        && snap.today.cost_usd <= 0.0
        && snap.last_7d.total_tokens == 0
        && snap.last_7d.cost_usd <= 0.0
        && snap.period.total_tokens == 0
        && snap.period.cost_usd <= 0.0
        && snap.by_provider.is_empty()
    {
        let mut lines = vec![Line::raw("")];
        if snap.has_partial_coverage {
            lines.push(Line::styled(
                "  ▲ Partial coverage: one or more provider spend probes failed.",
                warn_style(color_mode),
            ));
        }
        lines.push(Line::styled(
            format!(
                "  No local token logs found in the last {} days.",
                snap.window_days
            ),
            secondary_style(color_mode),
        ));
        lines.push(Line::styled(
            "  Session logs from Claude, Codex, Gemini, Copilot, Grok, and OpenCode appear here automatically.",
            muted_style(color_mode),
        ));
        if snap.has_partial_coverage {
            lines.push(Line::raw(""));
            lines.push(Line::styled(
                format!("  {}", snap.pricing_note),
                muted_style(color_mode),
            ));
        }
        frame.render_widget(Paragraph::new(lines), area);
        return 0;
    }

    let rows = build_spend_rows(snap, area.width);
    render_rows_scrolled(frame, area, &rows, state.scroll_offset, None, color_mode)
}

fn render_provider_title_row(
    frame: &mut Frame<'_>,
    area: Rect,
    left: &str,
    right: &str,
    selected: bool,
    warn: bool,
    color_mode: ColorMode,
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
    let base_fg = if warn && !color_mode.is_no_color() {
        Color::Yellow
    } else {
        Color::Reset
    };
    let title_style = if selected {
        Style::default()
            .fg(base_fg)
            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
    } else {
        Style::default().fg(base_fg).add_modifier(Modifier::BOLD)
    };
    let right_style = if warn {
        warn_style(color_mode)
    } else {
        secondary_style(color_mode)
    };

    frame.render_widget(
        Paragraph::new(Span::styled(format!("{marker}{left}"), title_style)),
        cols[0],
    );
    frame.render_widget(
        Paragraph::new(Span::styled(right, right_style)).right_aligned(),
        cols[1],
    );
}

fn window_axis_width(rows: &[HudRow]) -> u16 {
    let max_label = rows
        .iter()
        .filter_map(|row| match row {
            HudRow::Window { window, .. } => {
                let win_label = window
                    .kind
                    .duration_label(Some(window.window_secs.as_secs()));
                let len = window.pool_label.as_ref().map_or_else(
                    || win_label.chars().count().max(3),
                    |pool| win_label.chars().count() + 1 + pool.as_str().chars().count(),
                );
                Some(len + 3)
            }
            _ => None,
        })
        .max()
        .unwrap_or(12);
    u16::try_from(max_label.clamp(12, 18)).unwrap_or(18)
}

fn render_window_row(
    frame: &mut Frame<'_>,
    area: Rect,
    w: &QuotaWindow,
    focused: bool,
    axis_col_width: u16,
    color_mode: ColorMode,
) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Length(axis_col_width),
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
        secondary_style(color_mode)
    };
    frame.render_widget(Paragraph::new(Span::styled(axis, axis_style)), cols[0]);

    frame.render_widget(
        BulletGraph::new(w.used, w.elapsed, w.pace).with_color_mode(color_mode),
        cols[1],
    );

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
        Paragraph::new(Span::styled(reset_str, secondary_style(color_mode))),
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
        Paragraph::new(Span::styled(verdict, pace_style(&w.pace, color_mode))),
        cols[4],
    );
}

fn render_footer(
    frame: &mut Frame<'_>,
    area: Rect,
    snapshot: &DashboardSnapshot,
    mode: UiMode,
    has_spend: bool,
    color_mode: ColorMode,
) {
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
        UiMode::Inspector | UiMode::Spend => "[Tab] Compact HUD",
    };
    let spend_hint = if has_spend || mode == UiMode::Spend {
        match mode {
            UiMode::Spend => "   [s] Quotas   [w] Period",
            UiMode::CompactHud | UiMode::Inspector => "   [s] Spend",
        }
    } else {
        ""
    };

    let left_style = if degraded_names.is_empty() && attention_names.is_empty() {
        secondary_style(color_mode)
    } else {
        warn_style(color_mode)
    };

    let footer = Paragraph::new(vec![
        Line::from(Span::styled(sep, muted_style(color_mode))),
        Line::from(vec![
            Span::styled(format!("  {left_note}"), left_style),
            Span::styled(
                format!("   ·   {toggle_label}{spend_hint}   [r] Refresh   [q] Quit"),
                secondary_style(color_mode),
            ),
        ]),
    ]);
    frame.render_widget(footer, area);
}
