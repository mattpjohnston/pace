use crate::ColorMode;
use crate::bullet_graph::BulletGraph;
use crate::format::{
    display_width, fit_column, format_duration_compact, format_pace_verdict_compact,
    format_pace_verdict_with_reset, format_token_split, format_tokens_compact,
    format_tokens_per_min, format_usd_budget_pair, format_usd_compact, pool_suffix, provider_label,
    sanitize_terminal_label, spend_model_label, truncate_display_width_ellipsis,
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
    widgets::{Paragraph, Sparkline, Wrap},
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

/// Transient footer feedback after pressing `[y]` to copy an observation reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopyRefStatus {
    /// OSC 52 sequence emitted successfully for the given observation reference (`obs-...`).
    Copied(String),
    /// Output terminal is not OSC 52-capable or the write failed.
    Unavailable,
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
    /// Optional provider filter applied to HUD and Inspector (`None` shows all providers).
    pub provider_filter: Option<ProviderId>,
    /// Transient footer status from copying the active Inspector observation reference.
    pub copy_feedback: Option<CopyRefStatus>,
}

/// Returns connected providers (`Active` or `Degraded`) in snapshot order, deduplicated by ID.
#[must_use]
pub fn connected_provider_ids(snapshot: &DashboardSnapshot) -> Vec<ProviderId> {
    let mut ids = Vec::new();
    for provider in &snapshot.providers {
        if !matches!(provider.state, ProviderState::Unconfigured { .. })
            && !ids.contains(&provider.id)
        {
            ids.push(provider.id);
        }
    }
    ids
}

/// Returns the providers visible under `filter` (`None` keeps every row in snapshot order).
#[must_use]
pub fn filtered_providers(
    snapshot: &DashboardSnapshot,
    filter: Option<ProviderId>,
) -> Vec<&ProviderSnapshot> {
    snapshot
        .providers
        .iter()
        .filter(|provider| filter.is_none_or(|id| provider.id == id))
        .collect()
}

impl TuiState {
    /// Toggles between Compact HUD and Inspector modes.
    pub fn toggle_mode(&mut self) {
        self.mode = match self.mode {
            UiMode::CompactHud => UiMode::Inspector,
            UiMode::Inspector | UiMode::Spend => UiMode::CompactHud,
        };
        self.scroll_offset = 0;
        self.copy_feedback = None;
    }

    /// Toggles the Spend telemetry view (`Spend` <-> `CompactHud`).
    pub fn toggle_spend(&mut self) {
        self.mode = match self.mode {
            UiMode::Spend => UiMode::CompactHud,
            UiMode::CompactHud | UiMode::Inspector => UiMode::Spend,
        };
        self.scroll_offset = 0;
        self.copy_feedback = None;
    }

    /// Cycles the active Spend lookback period (`7d -> 30d -> 90d -> 7d`) and resets scroll offset.
    pub const fn cycle_spend_period(&mut self) -> u16 {
        self.spend_period = self.spend_period.next();
        self.scroll_offset = 0;
        self.spend_period.days()
    }

    /// Cycles `provider_filter` through `All -> <connected providers> -> All`, resetting scroll.
    pub fn cycle_provider_filter(&mut self, snapshot: &DashboardSnapshot) -> bool {
        let ids = connected_provider_ids(snapshot);
        if ids.is_empty() {
            return self.clear_provider_filter();
        }
        self.provider_filter = self.provider_filter.map_or_else(
            || ids.first().copied(),
            |current| {
                ids.iter()
                    .position(|id| *id == current)
                    .and_then(|idx| ids.get(idx + 1).copied())
            },
        );
        self.scroll_offset = 0;
        self.selected = 0;
        self.selected_provider = None;
        self.copy_feedback = None;
        true
    }

    /// Clears `provider_filter` back to `All`, returning `true` when the filter changed.
    pub fn clear_provider_filter(&mut self) -> bool {
        if self.provider_filter.is_some() {
            self.provider_filter = None;
            self.scroll_offset = 0;
            self.selected = 0;
            self.selected_provider = None;
            self.copy_feedback = None;
            true
        } else {
            false
        }
    }

    /// Clears `provider_filter` if its provider is no longer connected in `snapshot`.
    pub fn sync_filter(&mut self, snapshot: &DashboardSnapshot) {
        if let Some(target) = self.provider_filter
            && !connected_provider_ids(snapshot).contains(&target)
        {
            self.provider_filter = None;
            self.scroll_offset = 0;
            self.selected = 0;
            self.selected_provider = None;
        }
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
        self.provider_filter = None;
        self.mode = UiMode::Inspector;
        self.selected = idx;
        self.selected_provider = snapshot
            .providers
            .get(idx)
            .map(|p| (p.id, p.account_label.clone()));
        self.focused_warning = Some(warning);
        self.scroll_offset = 0;
        self.copy_feedback = None;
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
        self.copy_feedback = None;
    }

    /// Moves selection (in Inspector) or scroll offset (in Compact HUD) down cleanly, syncing `selected_provider`.
    pub fn move_next(&mut self, providers: &[ProviderSnapshot]) {
        self.select_next(providers.len());
        if self.mode == UiMode::Inspector {
            self.selected_provider = providers
                .get(self.selected)
                .map(|p| (p.id, p.account_label.clone()));
        }
        self.copy_feedback = None;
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
            PaceStatus::OnPace { .. } | PaceStatus::EarlyBurst | PaceStatus::Unknown => {
                Style::new().fg(Color::Reset).bg(Color::Reset)
            }
        }
    } else {
        match pace {
            PaceStatus::BurningHot { .. } => {
                Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD)
            }
            PaceStatus::Exhausted => Style::new().fg(Color::Red).add_modifier(Modifier::BOLD),
            PaceStatus::OnPace { .. } | PaceStatus::EarlyBurst | PaceStatus::Unknown => {
                Style::new().fg(Color::Gray)
            }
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

    state.sync_filter(snapshot);
    let visible = filtered_providers(snapshot, state.provider_filter);
    if state.provider_filter.is_some() {
        let owned: Vec<ProviderSnapshot> = visible.iter().map(|p| (*p).clone()).collect();
        state.sync_selection(&owned);
    }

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
        state.provider_filter,
        header_syncing,
        state.color_mode,
        now_unix,
    );

    state.scroll_offset = match state.mode {
        UiMode::CompactHud => render_compact_hud(frame, chunks[1], snapshot, state, now_unix),
        UiMode::Inspector => render_inspector(frame, chunks[1], snapshot, state, now_unix),
        UiMode::Spend => render_spend_view(frame, chunks[1], spend, state),
    };

    let filter = if state.provider_filter.is_some() {
        FilterKeyState::Active
    } else if connected_provider_ids(snapshot).len() > 1 {
        FilterKeyState::Available
    } else {
        FilterKeyState::Hidden
    };
    render_footer(
        frame,
        chunks[2],
        snapshot,
        FooterContext {
            mode: state.mode,
            has_spend: spend.is_some(),
            has_copy_ref: active_inspector_observation_id(snapshot, state).is_some(),
            copy_feedback: state.copy_feedback.as_ref(),
            filter,
            color_mode: state.color_mode,
        },
    );
}

fn push_filter_badge(
    line: &mut Line<'_>,
    snapshot: &DashboardSnapshot,
    mode: UiMode,
    provider_filter: Option<ProviderId>,
    available_full: usize,
    available_short: usize,
    color_mode: ColorMode,
) {
    if let Some(filter_id) = provider_filter
        && mode != UiMode::Spend
    {
        let filter_name = snapshot
            .providers
            .iter()
            .find(|p| p.id == filter_id)
            .map_or_else(|| filter_id.short_code(), |p| p.short_code.as_str());
        let full = format!(" filter: {filter_name}");
        let compact = format!(" f:{filter_name}");
        let w_full = display_width(&full);
        let w_compact = display_width(&compact);
        // Only shorten `filter:` to `f:` when it recovers the full account label
        // or keeps the short provider + percent visible.
        let badge = if w_full <= available_full
            || (w_compact > available_full && w_full <= available_short)
        {
            full
        } else if w_compact <= available_short {
            compact
        } else {
            return;
        };
        line.push_span(Span::styled(badge, secondary_style(color_mode)));
    }
}

fn format_bottleneck_header(
    snapshot: &DashboardSnapshot,
    b: &pace_core::BottleneckSummary,
    available: usize,
    width: usize,
    now_unix: u64,
) -> String {
    let provider = provider_label(
        snapshot,
        b.provider_id,
        b.provider_short.as_str(),
        b.account_label.as_ref(),
    );
    let pool = pool_suffix(b.pool_label.as_ref(), b.provider_short.as_str());
    let reset =
        pace_core::effective_resets_in_secs(b.resets_in_secs, b.resets_at_unix_secs, now_unix)
            .map_or_else(String::new, |secs| {
                format!(" · {}", format_duration_compact(secs))
            });
    let pad = if width < 80 { " " } else { "  " };
    let full = format!(
        "{pad}{provider} {}{} {}%{reset}",
        b.window_kind.duration_label(b.window_secs),
        pool,
        b.used_percent
    );
    if display_width(&full) <= available {
        return full;
    }
    let with_reset = format!("{pad}{provider} {}%{reset}", b.used_percent);
    if display_width(&with_reset) <= available {
        return with_reset;
    }
    let pct_tail = format!(" {}%", b.used_percent);
    let with_pct = format!("{pad}{provider}{pct_tail}");
    if display_width(&with_pct) <= available {
        return with_pct;
    }
    let short_with_pct = format!("{pad}{}{pct_tail}", b.provider_short.as_str());
    if display_width(&short_with_pct) <= available {
        return short_with_pct;
    }
    let pct_only = format!("{}%", b.used_percent);
    if pad.len() + pct_tail.len() < available {
        let name =
            truncate_display_width_ellipsis(&provider, available - pad.len() - pct_tail.len());
        format!("{pad}{name}{pct_tail}")
    } else if pad.len() + pct_only.len() <= available {
        format!("{pad}{pct_only}")
    } else if pct_only.len() <= available {
        pct_only
    } else {
        String::new()
    }
}

fn find_header_balance_summary(
    snapshot: &DashboardSnapshot,
    available: usize,
    width: usize,
) -> Option<String> {
    let (p, val) = pace_core::select_headline_credit_balance(&snapshot.providers)?;
    let pad = if width < 80 { " " } else { "  " };
    let label = provider_label(
        snapshot,
        p.id,
        p.short_code.as_str(),
        p.account_label.as_ref(),
    );
    let full = format!("{pad}{label} {val}");
    if display_width(&full) <= available {
        return Some(full);
    }
    let short = format!("{pad}{} {val}", p.short_code);
    if display_width(&short) <= available {
        return Some(short);
    }
    let val_only = format!("{pad}{val}");
    if display_width(&val_only) <= available {
        return Some(val_only);
    }
    Some(String::new())
}

#[allow(
    clippy::too_many_arguments,
    reason = "2026-12-29: pass explicit render clock so header and row countdowns match"
)]
fn render_header(
    frame: &mut Frame<'_>,
    area: Rect,
    snapshot: &DashboardSnapshot,
    mode: UiMode,
    provider_filter: Option<ProviderId>,
    refreshing: bool,
    color_mode: ColorMode,
    now_unix: u64,
) {
    let mode_tag = match mode {
        UiMode::CompactHud => "[HUD]",
        UiMode::Inspector => "[INSPECTOR]",
        UiMode::Spend => "[SPEND]",
    };
    let width = usize::from(area.width);
    let gap = if width < 80 { " " } else { "   " };
    let fresh = pace_core::summarize_snapshot_freshness(snapshot);
    let mut tail = Line::default();
    if snapshot.degraded_count > 0 {
        let label = if width < 80 && snapshot.bottleneck.is_some() {
            "deg"
        } else {
            "degraded"
        };
        tail.push_span(Span::styled(
            format!("{gap}! {} {label}", snapshot.degraded_count),
            warn_bold_style(color_mode),
        ));
    }
    if fresh.attention_count > 0 {
        let label = if !fresh.has_non_stale_failure {
            "stale"
        } else if snapshot.bottleneck.is_some() || width < 80 {
            "attn"
        } else {
            "needs attention"
        };
        tail.push_span(Span::styled(
            format!("{gap}! {} {label}", fresh.attention_count),
            warn_bold_style(color_mode),
        ));
    }
    if refreshing {
        let syncing = if width < 80 { "↻" } else { "syncing…" };
        tail.push_span(Span::styled(
            format!("{gap}{syncing}"),
            muted_style(color_mode),
        ));
    }

    let mut line = Line::from(Span::styled(
        " PACE ",
        Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD),
    ));
    let pad = if width < 80 { " " } else { "  " };
    let free = width.saturating_sub(mode_tag.len() + 1 + tail.width() + line.width());
    let (full_reserve, short_reserve) = snapshot.bottleneck.as_ref().map_or((0, 0), |b| {
        let pct_len = 1 + format!("{}%", b.used_percent).len();
        let provider = provider_label(
            snapshot,
            b.provider_id,
            b.provider_short.as_str(),
            b.account_label.as_ref(),
        );
        (
            pad.len() + display_width(&provider) + pct_len,
            pad.len() + display_width(b.provider_short.as_str()) + pct_len,
        )
    });
    push_filter_badge(
        &mut line,
        snapshot,
        mode,
        provider_filter,
        free.saturating_sub(full_reserve),
        free.saturating_sub(short_reserve),
        color_mode,
    );
    let available = width.saturating_sub(mode_tag.len() + 1 + tail.width() + line.width());
    if let Some(b) = &snapshot.bottleneck {
        let label = format_bottleneck_header(snapshot, b, available, width, now_unix);
        if !label.is_empty() {
            line.push_span(Span::styled(label, pace_style(&b.pace, color_mode)));
        }
    } else if snapshot.degraded_count == 0 && fresh.attention_count == 0 {
        let text = find_header_balance_summary(snapshot, available, width).unwrap_or_else(|| {
            let idle = if width < 80 { " idle" } else { "  idle" };
            if display_width(idle) <= available {
                idle.to_owned()
            } else {
                String::new()
            }
        });
        if !text.is_empty() {
            line.push_span(Span::styled(text, secondary_style(color_mode)));
        }
    }
    line.spans.extend(tail.spans);
    let (left, right) = split_right(area, mode_tag.len());
    frame.render_widget(line, left);
    frame.render_widget(Span::styled(mode_tag, secondary_style(color_mode)), right);
    frame.render_widget(
        Span::styled("─".repeat(width), muted_style(color_mode)),
        Rect::new(area.x, area.y + 1, area.width, 1),
    );
}

fn split_right(area: Rect, right_width: usize) -> (Rect, Rect) {
    let width = u16::try_from(right_width)
        .unwrap_or(u16::MAX)
        .min(area.width);
    let left = Rect::new(area.x, area.y, area.width - width, 1);
    let right = Rect::new(left.right(), area.y, width, 1);
    (left, right)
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
    now_unix: u64,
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

    let axis_col_width = window_axis_width(rows).min(if area.width < 80 { 11 } else { 18 });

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
                    now_unix,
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
    let obs_ts =
        pace_core::windows_and_balances_min_observed_ts(windows, &provider.credit_balances)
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

fn provider_title(snapshot: &DashboardSnapshot, provider: &ProviderSnapshot) -> String {
    let name = match &provider.state {
        ProviderState::Active { plan_label, .. } => plan_label,
        _ => &provider.display_name,
    };
    provider_label(
        snapshot,
        provider.id,
        name.as_str(),
        provider.account_label.as_ref(),
    )
}

fn push_compact_hud_provider_rows<'a>(
    rows: &mut Vec<HudRow<'a>>,
    provider: &'a ProviderSnapshot,
    title: String,
    captured_at: u64,
    now_unix: u64,
) {
    match &provider.state {
        ProviderState::Active { windows, .. } => {
            let stale_note = provider_stale_note(provider, windows, captured_at, now_unix);
            let primary_reset = windows
                .first()
                .and_then(|w| {
                    pace_core::effective_resets_in_secs(
                        w.resets_in_secs,
                        w.resets_at_unix_secs,
                        now_unix,
                    )
                })
                .map_or_else(String::new, |secs| {
                    format!("resets {}", format_duration_compact(secs))
                });
            let (title_left, title_right, warn) = match stale_note {
                Some(note) => (format!("! {title}"), note, true),
                None => (title, primary_reset, false),
            };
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
            for bal in &provider.credit_balances {
                let text = format_tui_credit_balance(bal);
                rows.push(HudRow::Text {
                    text: format!("    {text}"),
                    warn: false,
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

fn render_empty_state(frame: &mut Frame<'_>, area: Rect, lines: Vec<Line<'_>>) {
    let inset = Rect::new(
        area.x + 2,
        area.y,
        area.width.saturating_sub(2),
        area.height,
    );
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), inset);
}

fn render_compact_hud(
    frame: &mut Frame<'_>,
    area: Rect,
    snapshot: &DashboardSnapshot,
    state: &TuiState,
    now_unix: u64,
) -> usize {
    let mut rows: Vec<HudRow<'_>> = Vec::new();
    for provider in filtered_providers(snapshot, state.provider_filter) {
        push_compact_hud_provider_rows(
            &mut rows,
            provider,
            provider_title(snapshot, provider),
            snapshot.captured_at_unix_secs,
            now_unix,
        );
    }

    if rows.is_empty() {
        let lines = if state.refreshing {
            vec![
                Line::raw(""),
                Line::styled(
                    "Probing local AI providers…",
                    secondary_style(state.color_mode),
                ),
                Line::styled(
                    "Live quotas appear as each tool responds.",
                    muted_style(state.color_mode),
                ),
            ]
        } else {
            vec![
                Line::raw(""),
                Line::styled(
                    "No active provider telemetry found yet.",
                    secondary_style(state.color_mode),
                ),
                Line::styled(
                    "Press [Tab] for setup paths or run `pace doctor`.",
                    muted_style(state.color_mode),
                ),
            ]
        };
        render_empty_state(frame, area, lines);
        return 0;
    }

    let rows = wrap_provider_rows(rows, area.width);
    render_rows_scrolled(
        frame,
        area,
        &rows,
        state.scroll_offset,
        None,
        state.color_mode,
        now_unix,
    )
}

fn format_tui_credit_balance(entry: &pace_core::CreditBalanceEntry) -> String {
    entry.remaining.map_or_else(
        || {
            entry.note.as_ref().map_or_else(
                || format!("{} connected", entry.currency),
                ToString::to_string,
            )
        },
        |remaining| {
            let amt = pace_core::format_currency_balance(entry.currency.as_str(), remaining);
            let breakdown = match (entry.cash_balance, entry.voucher_balance) {
                (Some(cash), Some(voucher)) => format!(
                    " (cash {}, voucher {})",
                    pace_core::format_currency_balance(entry.currency.as_str(), cash),
                    pace_core::format_currency_balance(entry.currency.as_str(), voucher)
                ),
                _ => String::new(),
            };
            format!("{amt} remaining{breakdown}")
        },
    )
}

fn format_inspector_balance_evidence_line(
    provider: &ProviderSnapshot,
    captured_at: u64,
    now_unix: u64,
) -> String {
    let source = provider.source_health.kebab_slug();
    let obs_ts = pace_core::provider_min_observed_ts(provider, captured_at);
    let age = format_age_short(obs_ts, now_unix);
    let acct = provider
        .account_label
        .as_ref()
        .map_or_else(String::new, |a| format!("acct {a} · "));
    format!("  {acct}{source} · observed {age}")
}

fn format_inspector_evidence_line(warning: &ObservedWarning, now_unix: u64) -> String {
    let account = warning
        .account_label
        .as_ref()
        .map_or("unknown", pace_core::NonEmptyLabel::as_str);
    let source = warning.source_health.kebab_slug();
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

fn window_matches_observation_anchor(
    provider: &ProviderSnapshot,
    window: &QuotaWindow,
    fw: &ObservedWarning,
    captured_at: u64,
) -> bool {
    compute_observation_id(
        provider.id,
        provider.account_label.as_ref(),
        window,
        captured_at,
    ) == fw.observation_id
}

/// Resolves the copy-eligible observation reference (`obs-...`) for the selected Inspector row.
///
/// Requires an exact match to the displayed focused warning or live bottleneck observation ID.
#[must_use]
pub fn active_inspector_observation_id(
    snapshot: &DashboardSnapshot,
    state: &TuiState,
) -> Option<String> {
    if state.mode != UiMode::Inspector {
        return None;
    }
    let visible = filtered_providers(snapshot, state.provider_filter);
    let provider = *visible.get(state.selected)?;
    let ProviderState::Active { windows, .. } = &provider.state else {
        return None;
    };
    let captured_at = snapshot.captured_at_unix_secs;
    let provider_id = provider.id;
    let account_label = &provider.account_label;
    let live_warning = extract_observed_warning(snapshot)
        .filter(|w| w.provider_id == provider_id && &w.account_label == account_label);
    if let Some(fw) = state.focused_warning.as_ref()
        && let Some(focused_idx) = find_focused_window_idx(
            provider,
            windows,
            Some(fw),
            captured_at,
            pace_core::snapshot_ref_now(snapshot),
        )
    {
        let focused_win = &windows[focused_idx];
        return window_matches_observation_anchor(provider, focused_win, fw, captured_at)
            .then(|| fw.observation_id.as_str().to_owned());
    }
    live_warning.map(|w| w.observation_id.as_str().to_owned())
}

fn find_focused_window_idx(
    provider: &ProviderSnapshot,
    windows: &[QuotaWindow],
    focused_warning: Option<&ObservedWarning>,
    captured_at: u64,
    now_unix: u64,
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
        .max_by_key(|(_, w)| pace_core::window_urgency_sort_key_at(w, now_unix))
        .map(|(idx, _)| idx)
}

fn push_inspector_attempt_row(
    rows: &mut Vec<HudRow<'_>>,
    provider: &ProviderSnapshot,
    already_shown: Option<&str>,
) {
    if let Some(att) = provider.last_attempt.as_ref().filter(|a| a.is_failure()) {
        let detail = att
            .detail
            .as_ref()
            .filter(|d| Some(d.as_str()) != already_shown)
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
        push_inspector_attempt_row(rows, provider, Some(fallback_text));
    }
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

fn title_budget(width: u16) -> usize {
    usize::from(width).saturating_sub(4)
}

fn format_inspector_right_path(path: Option<&str>, left: &str, width: u16) -> String {
    path.map_or_else(
        || "not detected".to_owned(),
        |path| {
            let trimmed = path.trim_end_matches(['/', '\\']);
            if display_width(left) + display_width(path) > title_budget(width)
                && let Some(index) = trimmed.rfind(['/', '\\'])
            {
                format!("…{}", &trimmed[index..])
            } else {
                path.to_owned()
            }
        },
    )
}

fn push_inspector_provider_rows<'a>(
    rows: &mut Vec<HudRow<'a>>,
    provider: &'a ProviderSnapshot,
    is_selected: bool,
    snapshot: &DashboardSnapshot,
    focused_warning: Option<&ObservedWarning>,
    width: u16,
    now_unix: u64,
) {
    let captured_at = snapshot.captured_at_unix_secs;
    let stale_note = match &provider.state {
        ProviderState::Active { windows, .. } => {
            provider_stale_note(provider, windows, captured_at, now_unix)
        }
        _ => None,
    };
    let failed = provider
        .last_attempt
        .as_ref()
        .is_some_and(pace_core::RefreshAttempt::is_failure);
    let warn =
        failed || stale_note.is_some() || matches!(provider.state, ProviderState::Degraded { .. });
    let title = provider_label(
        snapshot,
        provider.id,
        provider.display_name.as_str(),
        provider.account_label.as_ref(),
    );
    let left = if warn { format!("! {title}") } else { title };
    let right = format_inspector_right_path(provider.detected_path.as_deref(), &left, width);
    rows.push(HudRow::Title {
        left,
        right,
        selected: is_selected,
        warn,
    });

    match &provider.state {
        ProviderState::Active {
            windows,
            sparkline,
            allowance_history,
            top_attribution,
            plan_label,
        } => {
            if !plan_label
                .as_str()
                .eq_ignore_ascii_case(provider.display_name.as_str())
            {
                rows.push(HudRow::Text {
                    text: format!("  plan      {plan_label}"),
                    warn: false,
                });
            }
            let focused_idx =
                find_focused_window_idx(provider, windows, focused_warning, captured_at, now_unix);
            let mut evidence_line = windows.iter().enumerate().fold(None, |acc, (win_idx, w)| {
                let is_focused = focused_idx == Some(win_idx);
                rows.push(HudRow::Window {
                    window: w,
                    focused: is_focused,
                });
                if is_focused && let Some(fw) = focused_warning {
                    Some(format_inspector_evidence_line(fw, now_unix))
                } else {
                    acc
                }
            });
            for bal in &provider.credit_balances {
                rows.push(HudRow::Text {
                    text: format!("    {}", format_tui_credit_balance(bal)),
                    warn: false,
                });
            }
            if evidence_line.is_none() && windows.is_empty() && !provider.credit_balances.is_empty()
            {
                evidence_line = Some(format_inspector_balance_evidence_line(
                    provider,
                    captured_at,
                    now_unix,
                ));
            }
            if failed {
                push_inspector_attempt_row(rows, provider, None);
            } else if let Some(text) = stale_note {
                rows.push(HudRow::Text {
                    text: format!("    {text}"),
                    warn: true,
                });
            }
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
            push_inspector_fallback_rows(rows, provider, "unconfigured", hint.as_str(), false);
        }
        ProviderState::Degraded { reason } => {
            push_inspector_fallback_rows(rows, provider, "degraded", reason.as_str(), true);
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
    for (idx, provider) in filtered_providers(snapshot, state.provider_filter)
        .into_iter()
        .enumerate()
    {
        let is_selected = idx == state.selected;
        push_inspector_provider_rows(
            &mut rows,
            provider,
            is_selected,
            snapshot,
            state.focused_warning.as_ref(),
            area.width,
            now_unix,
        );
        rows.push(HudRow::Blank);
    }

    let rows = wrap_provider_rows(rows, area.width);
    let focus_range = rows
        .iter()
        .position(|row| matches!(row, HudRow::Title { selected: true, .. }))
        .map(|start| {
            let len = rows[start..]
                .iter()
                .take_while(|row| !matches!(row, HudRow::Blank))
                .count();
            (start, start + len)
        });
    render_rows_scrolled(
        frame,
        area,
        &rows,
        state.scroll_offset,
        focus_range,
        state.color_mode,
        now_unix,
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
        if let Some(rate) = segs.rate
            && display_width(segs.right) + 2 > width
        {
            push_pair_or_split(rows, segs.period, segs.cache, width);
            rows.push(HudRow::Text {
                text: format!("  {rate}"),
                warn: false,
            });
        } else {
            push_pair_or_split(rows, segs.period, segs.right, width);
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
    let right_width = display_width(&right_seg);
    let w = usize::from(width);
    if width < 76
        || display_width(&left) + right_width.max(28) > title_budget(width)
        || right_width > w.saturating_sub(20)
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
    push_wrapped_text_rows(&mut rows, &format!("  {}", snap.pricing_note), width, false);
    rows
}

fn wrap_provider_rows(rows: Vec<HudRow<'_>>, width: u16) -> Vec<HudRow<'_>> {
    let mut wrapped = Vec::with_capacity(rows.len());
    for mut row in rows {
        let overflow = match &mut row {
            HudRow::Text { text, warn } if display_width(text) > usize::from(width) => {
                push_wrapped_text_rows(&mut wrapped, text, width, *warn);
                continue;
            }
            HudRow::Sparkline { note, .. } if 30 + display_width(note) > usize::from(width) => {
                Some(std::mem::take(note))
            }
            HudRow::AllowanceHistory { trace, note }
                if 14 + trace.len().max(8) + display_width(note) > usize::from(width) =>
            {
                Some(format!("  {}", std::mem::take(note)))
            }
            _ => None,
        };
        wrapped.push(row);
        if let Some(note) = overflow {
            push_wrapped_text_rows(&mut wrapped, &note, width, false);
        }
    }
    wrapped
}

fn push_wrapped_text_rows(rows: &mut Vec<HudRow<'_>>, text: &str, width: u16, warn: bool) {
    let indent = &text[..text.len() - text.trim_start().len()];
    let limit = usize::from(width)
        .saturating_sub(display_width(indent))
        .max(1);
    let mut line = String::new();
    let mut used = 0;
    for word in text.split_whitespace() {
        let word_width = display_width(word);
        if !line.is_empty() && used + 1 + word_width > limit {
            rows.push(HudRow::Text {
                text: format!("{indent}{line}"),
                warn,
            });
            line.clear();
            used = 0;
        }
        if !line.is_empty() {
            line.push(' ');
            used += 1;
        }
        if word_width <= limit {
            line.push_str(word);
            used += word_width;
            continue;
        }
        for g in Span::raw(word).styled_graphemes(Style::default()) {
            let cells = display_width(g.symbol);
            if used + cells > limit {
                rows.push(HudRow::Text {
                    text: format!("{indent}{line}"),
                    warn,
                });
                line.clear();
                used = 0;
            }
            line.push_str(g.symbol);
            used += cells;
        }
    }
    if !line.is_empty() {
        rows.push(HudRow::Text {
            text: format!("{indent}{line}"),
            warn,
        });
    }
}

fn inline_label_width(width: u16, reading: &str) -> Option<usize> {
    // Reserve two leading spaces and the separator before the reading.
    usize::from(width)
        .checked_sub(5 + display_width(reading))
        .filter(|&cols| cols >= 5)
}

fn push_labeled_reading_rows(
    rows: &mut Vec<HudRow<'_>>,
    label: &str,
    reading: &str,
    width: u16,
    warn: bool,
) {
    let w = usize::from(width);
    if let Some(max_label) = inline_label_width(width, reading) {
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
            let marker = if est == "unpriced" {
                ""
            } else if !m.priced {
                " (unpriced)"
            } else if m.has_unpriced {
                " (partial)"
            } else {
                ""
            };
            let reading = format!("{} · {est}{marker}", format_tokens_compact(m.total_tokens));
            let wide_reading = format!(
                "{:>7} tok  {:>13}{marker}",
                format_tokens_compact(m.total_tokens),
                est,
            );
            let min_wide = 35_usize.saturating_add(display_width(&wide_reading));
            if usize::from(width) < min_wide {
                let label_width = inline_label_width(width, &reading)
                    .unwrap_or_else(|| usize::from(width.saturating_sub(2)));
                let labeled = spend_model_label(m.model.as_str(), m.provider_id, label_width);
                push_labeled_reading_rows(
                    rows,
                    &labeled,
                    &reading,
                    width,
                    !m.priced || m.has_unpriced,
                );
            } else {
                let labeled = spend_model_label(m.model.as_str(), m.provider_id, 32);
                rows.push(HudRow::Text {
                    text: format!("  {} {wide_reading}", fit_column(&labeled, 32)),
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
            let project = sanitize_terminal_label(proj.project.as_str());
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
                    text: format!("  {} {wide_reading}", fit_column(&project, 32)),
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
            "Scanning local session logs for token usage & spend…"
        } else {
            "No local token spend telemetry loaded yet."
        };
        render_empty_state(
            frame,
            area,
            vec![
                Line::raw(""),
                Line::styled(msg, secondary_style(color_mode)),
            ],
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
                "▲ Partial coverage: one or more provider spend probes failed.",
                warn_style(color_mode),
            ));
        }
        lines.push(Line::styled(
            format!(
                "No local token logs found in the last {} days.",
                snap.window_days
            ),
            secondary_style(color_mode),
        ));
        lines.push(Line::styled(
            "Session logs from Claude, Codex, Gemini, Copilot, Grok, and OpenCode appear here automatically.",
            muted_style(color_mode),
        ));
        if snap.has_partial_coverage {
            lines.push(Line::raw(""));
            lines.push(Line::styled(
                snap.pricing_note.as_str(),
                muted_style(color_mode),
            ));
        }
        render_empty_state(frame, area, lines);
        return 0;
    }

    let rows = build_spend_rows(snap, area.width);
    render_rows_scrolled(frame, area, &rows, state.scroll_offset, None, color_mode, 0)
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
    let marker = if selected { "▸ " } else { "  " };
    let budget = title_budget(area.width);
    let right = truncate_display_width_ellipsis(
        right,
        budget.saturating_sub(display_width(left).min(budget / 2)),
    );
    let left = truncate_display_width_ellipsis(left, budget.saturating_sub(display_width(&right)));
    let (title_area, note_area) = split_right(area, display_width(&right));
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
        title_area,
    );
    frame.render_widget(Span::styled(right, right_style), note_area);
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
                    |pool| display_width(&win_label) + 1 + display_width(pool.as_str()),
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
    now_unix: u64,
) {
    let percent_width = 6;
    let reset_width = 9;
    let bar_min = 14;
    let verdict_width = area
        .width
        .saturating_sub(axis_col_width + percent_width + reset_width + bar_min)
        .min(30);
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Length(axis_col_width),
            Constraint::Min(bar_min),
            Constraint::Length(percent_width),
            Constraint::Length(reset_width),
            Constraint::Length(verdict_width),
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
    let axis = truncate_display_width_ellipsis(&axis, usize::from(cols[0].width.saturating_sub(1)));
    frame.render_widget(Span::styled(axis, axis_style), cols[0]);

    frame.render_widget(
        BulletGraph::new(w.used, w.elapsed, w.pace).with_color_mode(color_mode),
        cols[1],
    );

    let pct_str = format!(" {:>3}%", w.used.percent_rounded());
    frame.render_widget(
        Paragraph::new(Span::styled(pct_str, Style::default().fg(Color::Reset))),
        cols[2],
    );

    let reset_str =
        pace_core::effective_resets_in_secs(w.resets_in_secs, w.resets_at_unix_secs, now_unix)
            .map_or_else(
                || " ".to_owned(),
                |secs| format!(" {:>7}", format_duration_compact(secs)),
            );
    frame.render_widget(
        Paragraph::new(Span::styled(reset_str, secondary_style(color_mode))),
        cols[3],
    );

    let verdict = format_window_verdict(w, now_unix, usize::from(cols[4].width));
    frame.render_widget(
        Paragraph::new(Span::styled(verdict, pace_style(&w.pace, color_mode))),
        cols[4],
    );
}

fn format_window_verdict(w: &QuotaWindow, now_unix: u64, max_width: usize) -> String {
    let has_reset =
        pace_core::effective_resets_in_secs(w.resets_in_secs, w.resets_at_unix_secs, now_unix)
            .is_some()
            || w.resets_at_unix_secs.is_some();
    let pace_full = format_pace_verdict_with_reset(&w.pace, w.used, has_reset);
    let pace_compact = format_pace_verdict_compact(&w.pace, w.used, has_reset);
    let safe = pace_core::format_sustainable_burn_rate(w, now_unix);
    let cost = w
        .cost_usd
        .zip(w.budget_usd)
        .map(|(spent, budget)| format_usd_budget_pair(spent, budget));
    let avail = max_width.saturating_sub(1);

    let candidates: Vec<String> = match (cost.as_deref(), safe.as_deref()) {
        (Some(c), Some(s)) => vec![
            format!("{c} · {pace_full} · {s}"),
            format!("{c} · {pace_full}"),
            format!("{c} · {pace_compact}"),
            format!("{c} {pace_compact}"),
            format!("… {pace_compact}"),
            pace_compact,
        ],
        (Some(c), None) => vec![
            format!("{c} · {pace_full}"),
            format!("{c} · {pace_compact}"),
            format!("{c} {pace_compact}"),
            format!("… {pace_compact}"),
            pace_compact,
        ],
        (None, Some(s)) => vec![format!("{pace_full} · {s}"), pace_full, pace_compact],
        (None, None) => vec![pace_full, pace_compact],
    };
    let chosen = candidates
        .into_iter()
        .find(|s| display_width(s) <= avail)
        .unwrap_or_else(|| format_pace_verdict_compact(&w.pace, w.used, has_reset));
    format!(" {chosen}")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FilterKeyState {
    Hidden,
    Available,
    Active,
}

#[derive(Clone, Copy)]
struct FooterContext<'a> {
    mode: UiMode,
    has_spend: bool,
    has_copy_ref: bool,
    copy_feedback: Option<&'a CopyRefStatus>,
    filter: FilterKeyState,
    color_mode: ColorMode,
}

fn build_footer_keys(
    ctx: FooterContext<'_>,
    has_warning: bool,
    hide_filter: bool,
    compact_labels: bool,
) -> Vec<&'static str> {
    let mut keys = match ctx.mode {
        UiMode::CompactHud if compact_labels => vec!["[Tab] Info"],
        UiMode::CompactHud => vec!["[Tab] Inspector"],
        UiMode::Spend if hide_filter => Vec::new(),
        UiMode::Inspector | UiMode::Spend => vec!["[Tab] HUD"],
    };
    if ctx.mode == UiMode::Spend {
        keys.extend(["[s] Quotas", "[w] Period"]);
    } else {
        if ctx.filter != FilterKeyState::Hidden {
            if !hide_filter {
                keys.push("[f] Filter");
            }
            if ctx.filter == FilterKeyState::Active {
                keys.push("[a] All");
            }
        }
        if ctx.has_spend {
            keys.push("[s] Spend");
        }
        if ctx.mode == UiMode::Inspector && ctx.has_copy_ref {
            keys.push(if compact_labels {
                "[y] Copy"
            } else {
                "[y] Copy ref"
            });
        }
        if has_warning {
            keys.push("[w] Warn");
        }
    }
    keys.extend([
        if compact_labels {
            "[r] Sync"
        } else {
            "[r] Refresh"
        },
        "[q] Quit",
    ]);
    keys
}

fn footer_keys(ctx: FooterContext<'_>, has_warning: bool, width: u16) -> String {
    let min_left = match ctx.copy_feedback {
        Some(CopyRefStatus::Copied(obs_ref)) => (8 + display_width(obs_ref)).max(14),
        Some(CopyRefStatus::Unavailable) => 22,
        None => 14,
    };
    let width_usize = usize::from(width);
    let hide_filter = width < 80;
    let mut keys = build_footer_keys(ctx, has_warning, hide_filter, hide_filter);
    if !hide_filter && keys.join(" ").len() + min_left > width_usize {
        keys = build_footer_keys(ctx, has_warning, false, true);
    }
    if keys.join(" ").len() + min_left > width_usize {
        keys.retain(|k| *k != "[r] Sync");
    }
    if keys.join(" ").len() + min_left > width_usize {
        keys.retain(|k| *k != "[y] Copy" && *k != "[y] Copy ref");
    }
    let gap = if hide_filter || keys.join("  ").len() + min_left > width_usize {
        " "
    } else {
        "  "
    };
    let reserve = if ctx.copy_feedback.is_some() {
        min_left.min(width_usize)
    } else {
        0
    };
    while !keys.is_empty() && keys.join(gap).len() + reserve > width_usize {
        keys.remove(0);
    }
    keys.join(gap)
}

fn footer_summary_note(
    snapshot: &DashboardSnapshot,
    budget: usize,
    color_mode: ColorMode,
) -> (String, Style) {
    let mut idle = Vec::new();
    let mut attention = Vec::new();
    let mut degraded = Vec::new();
    let now = pace_core::snapshot_ref_now(snapshot);
    for p in &snapshot.providers {
        let name = p.short_code.as_str();
        if matches!(p.state, ProviderState::Degraded { .. }) {
            degraded.push(name);
        } else if pace_core::provider_freshness_tag(p, snapshot.captured_at_unix_secs, now)
            .is_some()
        {
            attention.push(name);
        } else if matches!(p.state, ProviderState::Unconfigured { .. }) {
            idle.push(name);
        }
    }
    let style = if degraded.is_empty() && attention.is_empty() {
        secondary_style(color_mode)
    } else {
        warn_style(color_mode)
    };
    let groups = [
        ("degraded", &degraded),
        ("attention", &attention),
        ("idle", &idle),
    ];
    let mut parts: Vec<_> = groups
        .iter()
        .filter(|(_, names)| !names.is_empty())
        .map(|(label, names)| format!("{label}: {}", names.join(", ")))
        .collect();
    let mut note = parts.join(" · ");
    if parts.is_empty() {
        note = format!(
            "{}/{} active",
            snapshot.active_count, snapshot.total_providers
        );
    } else if display_width(&note) > budget {
        parts.clear();
        if !degraded.is_empty() {
            parts.push(format!("deg {}", degraded.len()));
        }
        if !attention.is_empty() {
            parts.push(format!("attn {}", attention.len()));
        }
        if !idle.is_empty() {
            parts.push(format!("idle {}", idle.len()));
        }
        note = parts.join(" ");
        if note.len() > budget && parts.len() > 1 && !idle.is_empty() {
            parts.pop();
            note = parts.join(" ");
        }
    }
    (note, style)
}

fn render_footer(
    frame: &mut Frame<'_>,
    area: Rect,
    snapshot: &DashboardSnapshot,
    ctx: FooterContext<'_>,
) {
    let color_mode = ctx.color_mode;
    let keys = footer_keys(ctx, snapshot.bottleneck.is_some(), area.width);
    let (left, right) = split_right(Rect::new(area.x, area.y + 1, area.width, 1), keys.len());
    let budget = usize::from(left.width.saturating_sub(1));
    let (note, style) = match ctx.copy_feedback {
        Some(CopyRefStatus::Copied(obs_ref)) => {
            (format!("Copied {obs_ref}"), secondary_style(color_mode))
        }
        Some(CopyRefStatus::Unavailable) => {
            ("Clipboard unavailable".to_owned(), warn_style(color_mode))
        }
        None => footer_summary_note(snapshot, budget, color_mode),
    };
    let sep = "─".repeat(usize::from(area.width));
    frame.render_widget(Span::styled(sep, muted_style(color_mode)), area);
    frame.render_widget(
        Span::styled(truncate_display_width_ellipsis(&note, budget), style),
        left,
    );
    frame.render_widget(Span::styled(keys, secondary_style(color_mode)), right);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn badge_text(available_full: usize, available_short: usize) -> String {
        let snapshot = pace_core::build_dashboard(0, vec![]);
        let mut line = Line::default();
        push_filter_badge(
            &mut line,
            &snapshot,
            UiMode::Inspector,
            Some(ProviderId::ClaudePro),
            available_full,
            available_short,
            ColorMode::NoColor,
        );
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn push_filter_badge_only_compacts_when_it_recovers_header_content() {
        let name = ProviderId::ClaudePro.short_code();
        let full = format!(" filter: {name}");
        let compact = format!(" f:{name}");
        let w_full = display_width(&full);
        let w_compact = display_width(&compact);

        // Full fits alongside the full account label.
        assert_eq!(badge_text(w_full, w_full + 10), full);
        // Compact fits alongside the full account label while full does not.
        assert_eq!(badge_text(w_compact, w_full + 10), compact);
        // Compact does not recover the full account label, and full still fits short+pct:
        // keep `filter:` instead of shortening pointlessly to `f:`.
        assert_eq!(badge_text(w_compact - 1, w_full), full);
        // Only compact fits alongside short+pct.
        assert_eq!(badge_text(w_compact - 1, w_full - 1), compact);
        assert_eq!(badge_text(0, w_compact), compact);
        // Neither fits alongside short+pct.
        assert_eq!(badge_text(0, w_compact - 1), "");
    }

    #[test]
    fn window_row_formats_whole_and_fractional_usd_budgets()
    -> Result<(), Box<dyn std::error::Error>> {
        use pace_core::{Ratio, UsdAmount, WindowDuration, WindowKind, make_quota_window};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let render_verdict =
            |cost: f64, budget: f64| -> Result<String, Box<dyn std::error::Error>> {
                let win = make_quota_window(
                    WindowKind::DailyApi,
                    Some(NonEmptyLabel::new("Daily budget")?),
                    Ratio::new(0.5)?,
                    Some(Ratio::new(0.5)?),
                    WindowDuration::DAILY_24H,
                    Some(1_765_000_000),
                    Some(UsdAmount::new(cost)?),
                    Some(UsdAmount::new(budget)?),
                );
                let mut terminal = Terminal::new(TestBackend::new(80, 3))?;
                terminal.draw(|frame| {
                    render_window_row(
                        frame,
                        Rect::new(0, 0, 80, 1),
                        &win,
                        false,
                        16,
                        ColorMode::NoColor,
                        1_765_000_000,
                    );
                })?;
                let buf = terminal.backend().buffer();
                let mut row = String::new();
                for x in 0..80 {
                    row.push_str(buf[(x, 0)].symbol());
                }
                Ok(row)
            };

        let whole = render_verdict(5.0, 10.0)?;
        assert!(whole.contains("$5.00/$10 · on pace"), "got: {whole:?}");
        let frac = render_verdict(1.25, 2.5)?;
        assert!(frac.contains("$1.25/$2.50 · on pace"), "got: {frac:?}");
        Ok(())
    }

    #[test]
    fn tui_hud_renders_connected_credit_balances_and_live_api_provenance()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let p = ProviderSnapshot {
            id: ProviderId::DeepSeek,
            display_name: NonEmptyLabel::new("DeepSeek")?,
            short_code: NonEmptyLabel::new("DeepSeek")?,
            account_label: Some(NonEmptyLabel::new("default")?),
            account_active: None,
            source_health: SourceHealth::LiveApi,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("DeepSeek")?,
                windows: Vec::new(),
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: Some(pace_core::QuotaModel::CreditBalance),
            credit_balances: vec![
                pace_core::CreditBalanceEntry::new("USD", Some(0.0), None, None, None, Some(now))?,
                pace_core::CreditBalanceEntry::new("CNY", Some(50.0), None, None, None, Some(now))?,
            ],
        };
        let mut rows = Vec::new();
        push_compact_hud_provider_rows(&mut rows, &p, "DeepSeek".to_owned(), now, now);
        let texts: Vec<String> = rows
            .into_iter()
            .filter_map(|r| match r {
                HudRow::Text { text, .. } => Some(text),
                _ => None,
            })
            .collect();
        assert!(texts.iter().any(|t| t.contains("$0.00 USD remaining")));
        assert!(texts.iter().any(|t| t.contains("¥50.00 CNY remaining")));

        let dash = pace_core::build_dashboard(now, vec![p]);
        let mut insp_rows = Vec::new();
        push_inspector_provider_rows(
            &mut insp_rows,
            &dash.providers[0],
            true,
            &dash,
            None,
            80,
            now + 30,
        );
        let insp_texts: Vec<String> = insp_rows
            .into_iter()
            .filter_map(|r| match r {
                HudRow::Text { text, .. } => Some(text),
                _ => None,
            })
            .collect();
        assert!(
            insp_texts.iter().any(|t| t.contains("acct default")
                && t.contains("live-api")
                && t.contains("observed")),
            "expected balance-only provenance in inspector: {insp_texts:?}"
        );

        // Full rendered header displays positive balance instead of "idle".
        let backend = ratatui::backend::TestBackend::new(80, 12);
        let mut terminal = ratatui::Terminal::new(backend)?;
        terminal.draw(|frame| {
            render_header(
                frame,
                Rect::new(0, 0, 80, 2),
                &dash,
                UiMode::CompactHud,
                None,
                false,
                ColorMode::NoColor,
                now,
            );
        })?;
        let header: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        assert!(header.contains("DeepSeek ¥50.00 CNY"), "{header}");
        assert!(!header.contains("idle"), "{header}");
        Ok(())
    }

    #[test]
    fn tui_timestamp_only_balance_window_shows_countdown_and_pace_unknown()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        // Timestamp-only Balance window renders known 2h countdown alongside "pace unknown".
        let ts_win = pace_core::make_quota_window(
            pace_core::WindowKind::Balance,
            Some(pace_core::NonEmptyLabel::new("Key limit")?),
            pace_core::Ratio::clamped(0.25)?,
            None,
            pace_core::WindowDuration::MONTHLY_30D,
            Some(now),
            None,
            None,
        )
        .with_resets_at(Some(now + 7200));
        let ts_dash = pace_core::build_dashboard(
            now,
            vec![ProviderSnapshot {
                id: ProviderId::OpenRouter,
                display_name: pace_core::NonEmptyLabel::new("OpenRouter")?,
                short_code: pace_core::NonEmptyLabel::new("OpenRouter")?,
                account_label: Some(pace_core::NonEmptyLabel::new("default")?),
                account_active: None,
                source_health: SourceHealth::LiveApi,
                detected_path: None,
                state: ProviderState::Active {
                    plan_label: pace_core::NonEmptyLabel::new("OpenRouter")?,
                    windows: vec![ts_win],
                    sparkline: Vec::new(),
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: Some(pace_core::QuotaModel::CreditBalance),
                credit_balances: Vec::new(),
            }],
        );
        let ts_backend = ratatui::backend::TestBackend::new(100, 12);
        let mut ts_term = ratatui::Terminal::new(ts_backend)?;
        ts_term.draw(|frame| {
            let win = match &ts_dash.providers[0].state {
                ProviderState::Active { windows, .. } => &windows[0],
                _ => return,
            };
            render_window_row(
                frame,
                Rect::new(0, 0, 100, 1),
                win,
                false,
                18,
                ColorMode::NoColor,
                now,
            );
        })?;
        let ts_row: String = ts_term
            .backend()
            .buffer()
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        assert!(
            ts_row.contains("2h") && ts_row.contains("pace unknown"),
            "{ts_row}"
        );
        Ok(())
    }

    #[test]
    fn tui_balance_only_header_keeps_account_identity_when_wide()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let mk_ds = |acct: &str, active: bool, amt: f64| ProviderSnapshot {
            id: ProviderId::DeepSeek,
            display_name: pace_core::NonEmptyLabel::new("DeepSeek")
                .unwrap_or_else(|_| unreachable!()),
            short_code: pace_core::NonEmptyLabel::new("DeepSeek")
                .unwrap_or_else(|_| unreachable!()),
            account_label: Some(
                pace_core::NonEmptyLabel::new(acct).unwrap_or_else(|_| unreachable!()),
            ),
            account_active: Some(active),
            source_health: SourceHealth::LiveApi,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: pace_core::NonEmptyLabel::new("DeepSeek")
                    .unwrap_or_else(|_| unreachable!()),
                windows: Vec::new(),
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: Some(pace_core::QuotaModel::CreditBalance),
            credit_balances: pace_core::CreditBalanceEntry::new(
                "USD",
                Some(amt),
                None,
                None,
                None,
                Some(now),
            )
            .into_iter()
            .collect(),
        };
        let dash = pace_core::build_dashboard(
            now,
            vec![mk_ds("personal", true, 5.0), mk_ds("work", false, 10.0)],
        );
        let wide = find_header_balance_summary(&dash, 60, 100).ok_or("missing wide")?;
        assert!(wide.contains("DeepSeek (personal) $5.00 USD"), "{wide}");
        let narrow = find_header_balance_summary(&dash, 22, 60).ok_or("missing narrow")?;
        assert!(narrow.contains("DeepSeek $5.00 USD"), "{narrow}");
        Ok(())
    }

    #[test]
    fn tui_header_and_row_share_live_countdown_clock() -> Result<(), Box<dyn std::error::Error>> {
        let t0 = 1_765_000_000_u64;
        let win = pace_core::make_quota_window(
            pace_core::WindowKind::Balance,
            Some(pace_core::NonEmptyLabel::new("Key limit")?),
            pace_core::Ratio::ONE,
            None,
            pace_core::WindowDuration::MONTHLY_30D,
            Some(t0),
            None,
            None,
        )
        .with_resets_at(Some(t0 + 65));
        let dash = pace_core::build_dashboard(
            t0,
            vec![ProviderSnapshot {
                id: ProviderId::OpenRouter,
                display_name: pace_core::NonEmptyLabel::new("OpenRouter")?,
                short_code: pace_core::NonEmptyLabel::new("OpenRouter")?,
                account_label: Some(pace_core::NonEmptyLabel::new("default")?),
                account_active: None,
                source_health: SourceHealth::LiveApi,
                detected_path: None,
                state: ProviderState::Active {
                    plan_label: pace_core::NonEmptyLabel::new("OpenRouter")?,
                    windows: vec![win],
                    sparkline: Vec::new(),
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: Some(pace_core::QuotaModel::CreditBalance),
                credit_balances: Vec::new(),
            }],
        );
        let backend = ratatui::backend::TestBackend::new(100, 12);
        let mut terminal = ratatui::Terminal::new(backend)?;
        let mut state = TuiState::default();
        terminal.draw(|frame| {
            render_dashboard_with_spend_at(frame, &dash, None, &mut state, t0 + 10);
        })?;
        let rendered: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();
        assert_eq!(rendered.matches("<1m").count(), 3, "{rendered}");
        assert!(!rendered.contains("· 1m"), "{rendered}");
        assert!(!rendered.contains("resets 1m"), "{rendered}");
        assert!(!rendered.contains(" 1m "), "{rendered}");
        Ok(())
    }

    #[test]
    fn tui_narrow_header_never_clips_monetary_balance() -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let dash = pace_core::build_dashboard(
            now,
            vec![ProviderSnapshot {
                id: ProviderId::DeepSeek,
                display_name: pace_core::NonEmptyLabel::new("DeepSeek")?,
                short_code: pace_core::NonEmptyLabel::new("DeepSeek")?,
                account_label: Some(pace_core::NonEmptyLabel::new("default")?),
                account_active: None,
                source_health: SourceHealth::LiveApi,
                detected_path: None,
                state: ProviderState::Active {
                    plan_label: pace_core::NonEmptyLabel::new("DeepSeek")?,
                    windows: Vec::new(),
                    sparkline: Vec::new(),
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: Some(pace_core::QuotaModel::CreditBalance),
                credit_balances: pace_core::CreditBalanceEntry::new(
                    "USD",
                    Some(123.45),
                    None,
                    None,
                    None,
                    Some(now),
                )
                .into_iter()
                .collect(),
            }],
        );
        for (cols, expect_val) in [(24_u16, true), (20_u16, false)] {
            let backend = ratatui::backend::TestBackend::new(cols, 6);
            let mut terminal = ratatui::Terminal::new(backend)?;
            terminal.draw(|frame| {
                render_header(
                    frame,
                    Rect::new(0, 0, cols, 2),
                    &dash,
                    UiMode::CompactHud,
                    None,
                    false,
                    ColorMode::NoColor,
                    now,
                );
            })?;
            let header: String = terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .take(usize::from(cols))
                .map(ratatui::buffer::Cell::symbol)
                .collect();
            if expect_val {
                assert!(header.contains("$123.45 USD"), "{header}");
            } else {
                assert!(!header.contains("$12"), "{header}");
                assert!(!header.contains("idle"), "{header}");
            }
        }
        Ok(())
    }

    fn copy_ref_test_snapshot(
        claude_used: f64,
        google_used: f64,
        ts: u64,
    ) -> Result<DashboardSnapshot, pace_core::DomainError> {
        let mk_active =
            |id, name, short, used| -> Result<ProviderSnapshot, pace_core::DomainError> {
                Ok(ProviderSnapshot {
                    id,
                    display_name: NonEmptyLabel::new(name)?,
                    short_code: NonEmptyLabel::new(short)?,
                    account_label: None,
                    account_active: None,
                    source_health: SourceHealth::LiveLocal,
                    detected_path: None,
                    state: ProviderState::Active {
                        plan_label: NonEmptyLabel::new(name)?,
                        windows: vec![pace_core::make_quota_window(
                            pace_core::WindowKind::Rolling5h,
                            None,
                            pace_core::Ratio::new(used)?,
                            Some(pace_core::Ratio::new(0.4)?),
                            pace_core::WindowDuration::ROLLING_5H,
                            Some(ts),
                            None,
                            None,
                        )],
                        sparkline: Vec::new(),
                        allowance_history: Vec::new(),
                        top_attribution: None,
                    },
                    last_attempt: None,
                    reset_tokens: None,
                    quota_model: None,
                    credit_balances: Vec::new(),
                })
            };
        Ok(pace_core::build_dashboard(
            ts,
            vec![
                mk_active(ProviderId::ClaudePro, "Claude Pro", "Claude", claude_used)?,
                mk_active(
                    ProviderId::GoogleUltra,
                    "Google Ultra",
                    "Gemini",
                    google_used,
                )?,
            ],
        ))
    }

    #[test]
    fn active_inspector_observation_id_tracks_mode_selection_and_focused_warning()
    -> Result<(), pace_core::DomainError> {
        let snap1 = copy_ref_test_snapshot(0.72, 0.34, 1_765_000_000)?;
        let expected_claude_id = snap1
            .bottleneck
            .as_ref()
            .and_then(|b| b.observation_id.as_ref())
            .map_or_default(|id| id.as_str().to_owned());
        assert!(expected_claude_id.starts_with("obs-"));

        let mut state = TuiState::default();
        assert_eq!(active_inspector_observation_id(&snap1, &state), None);
        state.mode = UiMode::Spend;
        assert_eq!(active_inspector_observation_id(&snap1, &state), None);

        state.mode = UiMode::Inspector;
        assert_eq!(
            active_inspector_observation_id(&snap1, &state).as_deref(),
            Some(expected_claude_id.as_str())
        );
        state.selected = 1;
        assert_eq!(active_inspector_observation_id(&snap1, &state), None);

        assert!(state.focus_warning(&snap1));
        let snap2 = copy_ref_test_snapshot(0.40, 0.96, 1_765_000_060)?;
        state.sync_selection(&snap2.providers);
        assert_eq!(active_inspector_observation_id(&snap2, &state), None);

        let mut snap3 = copy_ref_test_snapshot(0.72, 0.96, 1_765_000_000)?;
        snap3.captured_at_unix_secs = 1_765_000_060;
        state.sync_selection(&snap3.providers);
        assert_eq!(
            active_inspector_observation_id(&snap3, &state).as_deref(),
            Some(expected_claude_id.as_str())
        );

        let snap4 = copy_ref_test_snapshot(0.85, 0.96, 1_765_000_060)?;
        let expected_claude_new_id =
            extract_observed_warning(&copy_ref_test_snapshot(0.85, 0.10, 1_765_000_060)?)
                .map(|w| w.observation_id.as_str().to_owned());
        state.sync_selection(&snap4.providers);
        assert_eq!(active_inspector_observation_id(&snap4, &state), None);

        let snap5 = copy_ref_test_snapshot(0.85, 0.10, 1_765_000_060)?;
        state.sync_selection(&snap5.providers);
        assert_eq!(active_inspector_observation_id(&snap5, &state), None);
        assert!(state.focus_warning(&snap5));
        assert_eq!(
            active_inspector_observation_id(&snap5, &state),
            expected_claude_new_id
        );
        Ok(())
    }

    #[test]
    fn active_inspector_observation_id_keeps_focused_5h_and_rejects_missing_ts_drift()
    -> Result<(), pace_core::DomainError> {
        let mk_multi = |used_short: f64, used_weekly: f64, obs_ts: Option<u64>, cap: u64| {
            let short_win = pace_core::make_quota_window(
                pace_core::WindowKind::Rolling5h,
                None,
                pace_core::Ratio::new(used_short)?,
                Some(pace_core::Ratio::new(0.4)?),
                pace_core::WindowDuration::ROLLING_5H,
                obs_ts,
                None,
                None,
            );
            let weekly_win = pace_core::make_quota_window(
                pace_core::WindowKind::Weekly7d,
                None,
                pace_core::Ratio::new(used_weekly)?,
                Some(pace_core::Ratio::new(0.4)?),
                pace_core::WindowDuration::WEEKLY_7D,
                obs_ts,
                None,
                None,
            );
            Ok::<_, pace_core::DomainError>(pace_core::build_dashboard(
                cap,
                vec![ProviderSnapshot {
                    id: ProviderId::ClaudePro,
                    display_name: NonEmptyLabel::new("Claude Pro")?,
                    short_code: NonEmptyLabel::new("Claude")?,
                    account_label: None,
                    account_active: None,
                    source_health: SourceHealth::LiveLocal,
                    detected_path: None,
                    state: ProviderState::Active {
                        plan_label: NonEmptyLabel::new("Claude Pro")?,
                        windows: vec![short_win, weekly_win],
                        sparkline: Vec::new(),
                        allowance_history: Vec::new(),
                        top_attribution: None,
                    },
                    last_attempt: None,
                    reset_tokens: None,
                    quota_model: None,
                    credit_balances: Vec::new(),
                }],
            ))
        };

        let initial = mk_multi(0.75, 0.30, Some(1_765_000_000), 1_765_000_000)?;
        let expected_5h_id =
            extract_observed_warning(&initial).map(|w| w.observation_id.as_str().to_owned());
        let mut state = TuiState::default();
        assert!(state.focus_warning(&initial));
        let shifted_to_7d = mk_multi(0.75, 0.95, Some(1_765_000_000), 1_765_000_060)?;
        state.sync_selection(&shifted_to_7d.providers);
        assert_eq!(
            active_inspector_observation_id(&shifted_to_7d, &state),
            expected_5h_id
        );

        let no_ts_initial = mk_multi(0.72, 0.30, None, 1_765_000_000)?;
        let mut no_ts_state = TuiState::default();
        assert!(no_ts_state.focus_warning(&no_ts_initial));
        let no_ts_newer = mk_multi(0.72, 0.30, None, 1_765_000_060)?;
        let expected_newer_id =
            extract_observed_warning(&no_ts_newer).map(|w| w.observation_id.as_str().to_owned());
        assert_ne!(
            no_ts_state
                .focused_warning
                .as_ref()
                .map(|w| w.observation_id.as_str().to_owned()),
            expected_newer_id
        );
        no_ts_state.sync_selection(&no_ts_newer.providers);
        assert_eq!(
            active_inspector_observation_id(&no_ts_newer, &no_ts_state),
            None
        );
        assert!(no_ts_state.focus_warning(&no_ts_newer));
        assert_eq!(
            active_inspector_observation_id(&no_ts_newer, &no_ts_state),
            expected_newer_id
        );
        Ok(())
    }

    #[test]
    fn footer_renders_copy_ref_hint_feedback_and_clears_on_navigation()
    -> Result<(), Box<dyn std::error::Error>> {
        let snap = copy_ref_test_snapshot(0.72, 0.34, 1_765_000_000)?;
        let spend = pace_core::build_spend_snapshot(1_765_000_000, 0, 30, &[]);
        let render_footer_row = |state: &mut TuiState,
                                 width: u16|
         -> Result<String, Box<dyn std::error::Error>> {
            let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 12))?;
            term.draw(|frame| {
                render_dashboard_with_spend_at(
                    frame,
                    &snap,
                    Some(&spend),
                    state,
                    snap.captured_at_unix_secs,
                );
            })?;
            let buf = term.backend().buffer();
            let y = 11;
            let mut line = String::new();
            for x in 0..width {
                line.push_str(buf[(x, y)].symbol());
            }
            Ok(line)
        };

        let mut state = TuiState {
            mode: UiMode::Inspector,
            ..TuiState::default()
        };
        let idle_footer = render_footer_row(&mut state, 100)?;
        assert!(idle_footer.contains("[y] Copy ref"), "{idle_footer}");

        state.copy_feedback = Some(CopyRefStatus::Copied("obs-e891bc6acf74".to_owned()));
        let copied_footer = render_footer_row(&mut state, 100)?;
        assert!(
            copied_footer.contains("Copied obs-e891bc6acf74"),
            "{copied_footer}"
        );
        let narrow_footer = render_footer_row(&mut state, 38)?;
        assert!(
            narrow_footer.contains("Copied obs-e891bc6acf74"),
            "{narrow_footer}"
        );

        state.copy_feedback = Some(CopyRefStatus::Unavailable);
        let unavailable_footer = render_footer_row(&mut state, 100)?;
        assert!(
            unavailable_footer.contains("Clipboard unavailable"),
            "{unavailable_footer}"
        );
        let narrow_unavail = render_footer_row(&mut state, 38)?;
        assert!(
            narrow_unavail.contains("Clipboard unavailable"),
            "{narrow_unavail}"
        );

        state.move_next(&snap.providers);
        assert_eq!(state.copy_feedback, None);
        let non_bottleneck_footer = render_footer_row(&mut state, 100)?;
        assert!(
            !non_bottleneck_footer.contains("[y] Copy"),
            "{non_bottleneck_footer}"
        );

        let mut s = TuiState {
            mode: UiMode::Inspector,
            copy_feedback: Some(CopyRefStatus::Unavailable),
            ..TuiState::default()
        };
        s.move_prev(&snap.providers);
        assert_eq!(s.copy_feedback, None);
        s.copy_feedback = Some(CopyRefStatus::Unavailable);
        s.toggle_mode();
        assert_eq!(s.copy_feedback, None);
        s.copy_feedback = Some(CopyRefStatus::Unavailable);
        s.toggle_spend();
        assert_eq!(s.copy_feedback, None);
        s.copy_feedback = Some(CopyRefStatus::Unavailable);
        assert!(s.focus_warning(&snap));
        assert_eq!(s.copy_feedback, None);
        s.copy_feedback = Some(CopyRefStatus::Unavailable);
        assert!(s.cycle_provider_filter(&snap));
        assert_eq!(s.copy_feedback, None);
        s.copy_feedback = Some(CopyRefStatus::Unavailable);
        assert!(s.clear_provider_filter());
        assert_eq!(s.copy_feedback, None);
        Ok(())
    }
}
