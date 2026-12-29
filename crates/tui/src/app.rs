use crate::ColorMode;
use crate::ui::{TuiState, UiMode, filtered_providers, render_dashboard_with_spend_at};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use pace_core::{DashboardSnapshot, SpendSnapshot};
use ratatui::Terminal;
use ratatui::backend::{Backend, ClearType, CrosstermBackend, WindowSize};
use ratatui::buffer::Cell;
use ratatui::layout::{Position, Size};
use std::io;
use std::sync::{Once, mpsc};
use std::thread;
use std::time::{Duration, Instant};

/// Launches the interactive Ratatui event loop with non-blocking background telemetry refresh.
///
/// # Errors
///
/// Returns any terminal I/O error encountered while reading events or drawing frames.
pub fn run_tui<F>(mut load_snapshot: F) -> io::Result<()>
where
    F: FnMut() -> DashboardSnapshot + Send + 'static,
{
    let initial = load_snapshot();
    run_tui_with_initial(initial, true, load_snapshot)
}

/// Launches the interactive TUI immediately with `initial` and refreshes live telemetry asynchronously.
///
/// # Errors
///
/// Returns any terminal I/O error encountered while reading events or drawing frames.
pub fn run_tui_with_initial<F>(
    initial: DashboardSnapshot,
    auto_refresh: bool,
    mut load_snapshot: F,
) -> io::Result<()>
where
    F: FnMut() -> DashboardSnapshot + Send + 'static,
{
    run_tui_with_spend(
        initial,
        None,
        auto_refresh,
        move |_| load_snapshot(),
        |_, _| None,
    )
}

/// Launches the interactive TUI with both quota and local spend telemetry refreshed asynchronously.
///
/// Honors `NO_COLOR` automatically via [`ColorMode::from_env`].
///
/// # Errors
///
/// Returns any terminal I/O error encountered while reading events or drawing frames.
pub fn run_tui_with_spend<F, S>(
    initial: DashboardSnapshot,
    initial_spend: Option<SpendSnapshot>,
    auto_refresh: bool,
    load_snapshot: F,
    load_spend: S,
) -> io::Result<()>
where
    F: FnMut(bool) -> DashboardSnapshot + Send + 'static,
    S: FnMut(u16, bool) -> Option<SpendSnapshot> + Send + 'static,
{
    run_tui_with_spend_and_color(
        initial,
        initial_spend,
        auto_refresh,
        ColorMode::from_env(),
        load_snapshot,
        load_spend,
    )
}

/// Launches the interactive TUI with explicit [`ColorMode`] policy.
///
/// # Errors
///
/// Returns any terminal I/O error encountered while reading events or drawing frames.
pub fn run_tui_with_spend_and_color<F, S>(
    initial: DashboardSnapshot,
    initial_spend: Option<SpendSnapshot>,
    auto_refresh: bool,
    color_mode: ColorMode,
    load_snapshot: F,
    load_spend: S,
) -> io::Result<()>
where
    F: FnMut(bool) -> DashboardSnapshot + Send + 'static,
    S: FnMut(u16, bool) -> Option<SpendSnapshot> + Send + 'static,
{
    run_tui_with_spend_color_and_before_restore(
        initial,
        initial_spend,
        auto_refresh,
        color_mode,
        load_snapshot,
        load_spend,
        || {},
    )
}

struct QuietDropBackend<W: io::Write> {
    inner: CrosstermBackend<W>,
    quiet_drop: bool,
}

impl<W: io::Write> QuietDropBackend<W> {
    const fn new(writer: W) -> Self {
        Self {
            inner: CrosstermBackend::new(writer),
            quiet_drop: false,
        }
    }
}

impl<W: io::Write> Backend for QuietDropBackend<W> {
    type Error = io::Error;

    fn draw<'a, I>(&mut self, content: I) -> Result<(), Self::Error>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        self.inner.draw(content)
    }

    fn append_lines(&mut self, n: u16) -> Result<(), Self::Error> {
        self.inner.append_lines(n)
    }

    fn hide_cursor(&mut self) -> Result<(), Self::Error> {
        self.inner.hide_cursor()
    }

    fn show_cursor(&mut self) -> Result<(), Self::Error> {
        if self.quiet_drop || std::thread::panicking() {
            Ok(())
        } else {
            self.inner.show_cursor()
        }
    }

    fn get_cursor_position(&mut self) -> Result<Position, Self::Error> {
        self.inner.get_cursor_position()
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> Result<(), Self::Error> {
        self.inner.set_cursor_position(position)
    }

    fn clear(&mut self) -> Result<(), Self::Error> {
        self.inner.clear()
    }

    fn clear_region(&mut self, clear_type: ClearType) -> Result<(), Self::Error> {
        self.inner.clear_region(clear_type)
    }

    fn size(&self) -> Result<Size, Self::Error> {
        self.inner.size()
    }

    fn window_size(&mut self) -> Result<WindowSize, Self::Error> {
        self.inner.window_size()
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        self.inner.flush()
    }
}

fn finish_terminal<W: io::Write>(mut terminal: Terminal<QuietDropBackend<W>>) -> io::Result<()> {
    let show_cursor_result = terminal.show_cursor();
    // Suppress Terminal::drop's implicit show_cursor() (which prints failures via eprintln!).
    terminal.backend_mut().quiet_drop = true;
    drop(terminal);
    show_cursor_result
}

fn combine_io_errors(first: io::Result<()>, second: io::Result<()>) -> io::Result<()> {
    match (first, second) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(err), Ok(())) | (Ok(()), Err(err)) => Err(err),
        (Err(first_err), Err(second_err)) => Err(io::Error::new(
            first_err.kind(),
            format!("{first_err}; {second_err}"),
        )),
    }
}

fn install_quiet_panic_hook() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            // Never emit diagnostics to stderr here: a closed PTY can trigger a double panic.
            let _ = disable_raw_mode();
            let _ = execute!(io::stdout(), crossterm::cursor::Show, LeaveAlternateScreen);
            prev(info);
        }));
    });
}

/// Launches the interactive TUI with explicit [`ColorMode`] and a cleanup hook invoked before
/// restoring terminal state.
///
/// Running `before_restore` prior to restoring raw mode lets callers release any auxiliary
/// `/dev/tty` descriptor so restoration succeeds even under tight file-descriptor limits.
///
/// # Errors
///
/// Returns any terminal I/O error encountered while initializing, clearing, running the event
/// loop, or restoring the terminal.
pub fn run_tui_with_spend_color_and_before_restore<F, S, C>(
    initial: DashboardSnapshot,
    initial_spend: Option<SpendSnapshot>,
    auto_refresh: bool,
    color_mode: ColorMode,
    load_snapshot: F,
    load_spend: S,
    before_restore: C,
) -> io::Result<()>
where
    F: FnMut(bool) -> DashboardSnapshot + Send + 'static,
    S: FnMut(u16, bool) -> Option<SpendSnapshot> + Send + 'static,
    C: FnOnce(),
{
    install_quiet_panic_hook();
    let mut alt_screen = false;
    let (raw_enabled, result, show_cursor_result) = if let Err(err) = enable_raw_mode() {
        (false, Err(err), Ok(()))
    } else {
        let mut cursor_err = Ok(());
        let res = (|| {
            execute!(io::stdout(), EnterAlternateScreen)?;
            alt_screen = true;
            let backend = QuietDropBackend::new(io::stdout());
            let mut terminal = Terminal::new(backend)?;
            // Clear via the backend directly instead of `terminal.clear()`, which queries
            // cursor position (`\x1b[6n`) and can stall or fail on redirected/truncated streams.
            let loop_res = (|| {
                terminal.backend_mut().clear_region(ClearType::All)?;
                terminal
                    .backend_mut()
                    .set_cursor_position(Position::ORIGIN)?;
                run_loop(
                    &mut terminal,
                    initial,
                    initial_spend,
                    auto_refresh,
                    color_mode,
                    load_snapshot,
                    load_spend,
                )
            })();
            cursor_err = finish_terminal(terminal);
            loop_res
        })();
        (true, res, cursor_err)
    };
    before_restore();
    let raw_restore = if raw_enabled {
        disable_raw_mode()
    } else {
        Ok(())
    };
    let alt_restore = if alt_screen {
        execute!(io::stdout(), LeaveAlternateScreen)
    } else {
        Ok(())
    };
    let restore_result = combine_io_errors(
        show_cursor_result,
        combine_io_errors(raw_restore, alt_restore),
    );
    match (result, restore_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Ok(()), Err(restore_err)) => Err(io::Error::new(
            restore_err.kind(),
            format!("failed to restore terminal: {restore_err}"),
        )),
        (Err(loop_err), Ok(())) => Err(loop_err),
        (Err(loop_err), Err(restore_err)) => Err(io::Error::new(
            loop_err.kind(),
            format!("{loop_err}; failed to restore terminal: {restore_err}"),
        )),
    }
}

#[derive(Debug, Default)]
struct RefreshTracker {
    latest_sent: u64,
    in_flight: bool,
}

impl RefreshTracker {
    const fn begin_request(&mut self) -> u64 {
        self.latest_sent = self.latest_sent.saturating_add(1);
        self.in_flight = true;
        self.latest_sent
    }

    const fn complete_request(&mut self, completed_id: u64) -> bool {
        if completed_id >= self.latest_sent {
            self.in_flight = false;
        }
        self.in_flight
    }
}

type TuiChannels = (
    mpsc::Sender<(u64, bool)>,
    mpsc::Receiver<(u64, DashboardSnapshot)>,
    mpsc::Sender<(u64, u16, bool)>,
    mpsc::Receiver<(u64, Option<SpendSnapshot>)>,
);

fn spawn_tui_workers<F, S>(mut load_snapshot: F, mut load_spend: S) -> TuiChannels
where
    F: FnMut(bool) -> DashboardSnapshot + Send + 'static,
    S: FnMut(u16, bool) -> Option<SpendSnapshot> + Send + 'static,
{
    let (req_tx, req_rx) = mpsc::channel::<(u64, bool)>();
    let (snap_tx, snap_rx) = mpsc::channel::<(u64, DashboardSnapshot)>();
    let (spend_req_tx, spend_req_rx) = mpsc::channel::<(u64, u16, bool)>();
    let (spend_tx, spend_rx) = mpsc::channel::<(u64, Option<SpendSnapshot>)>();

    thread::spawn(move || {
        while let Ok((mut latest_id, mut force)) = req_rx.recv() {
            // Drain coalesced refresh requests before probing, advancing to the newest request ID
            // while preserving `force = true` from explicit user refresh.
            while let Ok((newer_id, newer_force)) = req_rx.try_recv() {
                latest_id = newer_id;
                force |= newer_force;
            }
            let next = load_snapshot(force);
            if snap_tx.send((latest_id, next)).is_err() {
                break;
            }
        }
    });

    // Run local spend log scans on an independent worker so slow CLI stats never block quota ticks.
    // Preserve `force = true` across coalesced requests so manual refresh never drops a forced scan.
    thread::spawn(move || {
        while let Ok((mut latest_id, mut window_days, mut force)) = spend_req_rx.recv() {
            while let Ok((newer_id, newer_days, newer_force)) = spend_req_rx.try_recv() {
                latest_id = newer_id;
                window_days = newer_days;
                force |= newer_force;
            }
            let next_spend = load_spend(window_days, force);
            if spend_tx.send((latest_id, next_spend)).is_err() {
                break;
            }
        }
    });

    (req_tx, snap_rx, spend_req_tx, spend_rx)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyAction {
    Continue,
    Redraw,
    Refresh,
    CycleSpendWindow,
    Quit,
}

fn handle_key_press(
    code: KeyCode,
    modifiers: KeyModifiers,
    snapshot: &DashboardSnapshot,
    state: &mut TuiState,
) -> KeyAction {
    if code == KeyCode::Char('c') && modifiers.contains(KeyModifiers::CONTROL) {
        return KeyAction::Quit;
    }
    match code {
        KeyCode::Char('q') | KeyCode::Esc => KeyAction::Quit,
        KeyCode::Tab | KeyCode::Char('i') => {
            state.toggle_mode();
            KeyAction::Redraw
        }
        KeyCode::Char('s') => {
            state.toggle_spend();
            KeyAction::Redraw
        }
        KeyCode::Char('w') => {
            if state.mode == UiMode::Spend {
                let _ = state.cycle_spend_period();
                KeyAction::CycleSpendWindow
            } else if state.focus_warning(snapshot) {
                KeyAction::Redraw
            } else {
                KeyAction::Continue
            }
        }
        KeyCode::Char('f') if state.mode != UiMode::Spend => {
            if state.cycle_provider_filter(snapshot) {
                KeyAction::Redraw
            } else {
                KeyAction::Continue
            }
        }
        KeyCode::Char('a') if state.mode != UiMode::Spend => {
            if state.clear_provider_filter() {
                KeyAction::Redraw
            } else {
                KeyAction::Continue
            }
        }
        KeyCode::Char('r') => KeyAction::Refresh,
        KeyCode::Up | KeyCode::Char('k') => {
            if state.provider_filter.is_some() {
                let visible: Vec<_> = filtered_providers(snapshot, state.provider_filter)
                    .into_iter()
                    .cloned()
                    .collect();
                state.move_prev(&visible);
            } else {
                state.move_prev(&snapshot.providers);
            }
            KeyAction::Redraw
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if state.provider_filter.is_some() {
                let visible: Vec<_> = filtered_providers(snapshot, state.provider_filter)
                    .into_iter()
                    .cloned()
                    .collect();
                state.move_next(&visible);
            } else {
                state.move_next(&snapshot.providers);
            }
            KeyAction::Redraw
        }
        _ => KeyAction::Continue,
    }
}

fn display_now_unix(snapshot: &DashboardSnapshot, auto_refresh: bool) -> u64 {
    if auto_refresh {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(snapshot.captured_at_unix_secs, |d| d.as_secs())
    } else {
        snapshot
            .evaluated_at_unix_secs
            .unwrap_or(snapshot.captured_at_unix_secs)
    }
}

fn sync_snapshot_update(state: &mut TuiState, updated: &DashboardSnapshot) {
    state.sync_filter(updated);
    if state.provider_filter.is_some() {
        let visible: Vec<_> = filtered_providers(updated, state.provider_filter)
            .into_iter()
            .cloned()
            .collect();
        state.sync_selection(&visible);
    } else {
        state.sync_selection(&updated.providers);
    }
}

fn queue_refresh(
    tracker: &mut RefreshTracker,
    spend_tracker: &mut RefreshTracker,
    req_tx: &mpsc::Sender<(u64, bool)>,
    spend_req_tx: &mpsc::Sender<(u64, u16, bool)>,
    state: &mut TuiState,
    force: bool,
) {
    let req_id = tracker.begin_request();
    let spend_req_id = spend_tracker.begin_request();
    let _ = req_tx.send((req_id, force));
    let _ = spend_req_tx.send((spend_req_id, state.spend_period.days(), force));
    state.refreshing = tracker.in_flight;
    state.spend_refreshing = spend_tracker.in_flight;
}

fn run_loop<B, F, S>(
    terminal: &mut Terminal<B>,
    initial: DashboardSnapshot,
    initial_spend: Option<SpendSnapshot>,
    auto_refresh: bool,
    color_mode: ColorMode,
    load_snapshot: F,
    load_spend: S,
) -> io::Result<()>
where
    B: Backend<Error = io::Error>,
    F: FnMut(bool) -> DashboardSnapshot + Send + 'static,
    S: FnMut(u16, bool) -> Option<SpendSnapshot> + Send + 'static,
{
    let mut snapshot = initial;
    let mut spend = initial_spend;
    let mut tracker = RefreshTracker::default();
    let mut spend_tracker = RefreshTracker::default();
    let (req_tx, snap_rx, spend_req_tx, spend_rx) = spawn_tui_workers(load_snapshot, load_spend);

    let mut state = TuiState {
        color_mode,
        ..TuiState::default()
    };
    if auto_refresh {
        queue_refresh(
            &mut tracker,
            &mut spend_tracker,
            &req_tx,
            &spend_req_tx,
            &mut state,
            false,
        );
    }

    let mut last_refresh_req = Instant::now();
    let refresh_interval = Duration::from_secs(30);
    let mut dirty = true;

    loop {
        while let Ok((completed_id, updated)) = snap_rx.try_recv() {
            sync_snapshot_update(&mut state, &updated);
            snapshot = updated;
            state.refreshing = tracker.complete_request(completed_id);
            dirty = true;
        }
        while let Ok((completed_id, updated_spend)) = spend_rx.try_recv() {
            let still_pending = spend_tracker.complete_request(completed_id);
            if let Some(next_spend) = updated_spend
                && (!still_pending || next_spend.window_days == state.spend_period.days())
            {
                spend = Some(next_spend);
            }
            state.spend_refreshing = still_pending;
            dirty = true;
        }

        if auto_refresh && last_refresh_req.elapsed() >= refresh_interval {
            queue_refresh(
                &mut tracker,
                &mut spend_tracker,
                &req_tx,
                &spend_req_tx,
                &mut state,
                false,
            );
            last_refresh_req = Instant::now();
            dirty = true;
        }

        if dirty {
            let now_unix = display_now_unix(&snapshot, auto_refresh);
            terminal.draw(|frame| {
                render_dashboard_with_spend_at(
                    frame,
                    &snapshot,
                    spend.as_ref(),
                    &mut state,
                    now_unix,
                );
            })?;
            dirty = false;
        }

        if event::poll(Duration::from_millis(80))? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    match handle_key_press(key.code, key.modifiers, &snapshot, &mut state) {
                        KeyAction::Quit => break,
                        KeyAction::Redraw => dirty = true,
                        KeyAction::CycleSpendWindow => {
                            let spend_req_id = spend_tracker.begin_request();
                            state.spend_refreshing = true;
                            let _ =
                                spend_req_tx.send((spend_req_id, state.spend_period.days(), false));
                            dirty = true;
                        }
                        KeyAction::Refresh => {
                            queue_refresh(
                                &mut tracker,
                                &mut spend_tracker,
                                &req_tx,
                                &spend_req_tx,
                                &mut state,
                                true,
                            );
                            last_refresh_req = Instant::now();
                            dirty = true;
                        }
                        KeyAction::Continue => {}
                    }
                }
                Event::Resize(_, _) => {
                    dirty = true;
                }
                _ => {}
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{KeyAction, RefreshTracker, handle_key_press};
    use crate::ui::{SpendPeriod, TuiState, UiMode};
    use crossterm::event::{KeyCode, KeyModifiers};
    use pace_core::build_dashboard;

    #[test]
    fn refresh_tracker_keeps_syncing_until_queued_request_completes() {
        let mut tracker = RefreshTracker::default();
        let startup = tracker.begin_request();
        let manual = tracker.begin_request();
        assert!(tracker.in_flight);

        // First probe result arrives while manual `[r]` request is still queued/running.
        assert!(tracker.complete_request(startup));
        assert!(tracker.in_flight);

        // Queued request completes.
        assert!(!tracker.complete_request(manual));
        assert!(!tracker.in_flight);
    }

    #[test]
    fn spend_mode_w_cycles_7d_30d_90d_while_hud_w_preserves_warning_focus() {
        let empty = build_dashboard(1_765_000_000, Vec::new());
        let mut state = TuiState {
            mode: UiMode::Spend,
            ..TuiState::default()
        };
        assert_eq!(state.spend_period, SpendPeriod::Days30);
        assert_eq!(
            handle_key_press(KeyCode::Char('w'), KeyModifiers::NONE, &empty, &mut state),
            KeyAction::CycleSpendWindow
        );
        assert_eq!(state.spend_period, SpendPeriod::Days90);
        assert_eq!(state.spend_period.days(), 90);

        assert_eq!(
            handle_key_press(KeyCode::Char('w'), KeyModifiers::NONE, &empty, &mut state),
            KeyAction::CycleSpendWindow
        );
        assert_eq!(state.spend_period, SpendPeriod::Days7);
        assert_eq!(state.spend_period.days(), 7);

        assert_eq!(
            handle_key_press(KeyCode::Char('w'), KeyModifiers::NONE, &empty, &mut state),
            KeyAction::CycleSpendWindow
        );
        assert_eq!(state.spend_period, SpendPeriod::Days30);

        // Outside Spend mode, `w` does not mutate spend_period.
        state.mode = UiMode::CompactHud;
        assert_eq!(
            handle_key_press(KeyCode::Char('w'), KeyModifiers::NONE, &empty, &mut state),
            KeyAction::Continue
        );
        assert_eq!(state.spend_period, SpendPeriod::Days30);
    }

    #[test]
    fn display_now_unix_uses_pinned_clock_when_auto_refresh_disabled() {
        let mut snap = build_dashboard(1_765_000_000, Vec::new());
        assert_eq!(super::display_now_unix(&snap, false), 1_765_000_000);
        snap.evaluated_at_unix_secs = Some(1_765_000_120);
        assert_eq!(super::display_now_unix(&snap, false), 1_765_000_120);
        assert!(super::display_now_unix(&snap, true) > 1_765_000_120);
    }

    fn test_provider(
        id: pace_core::ProviderId,
        name: &str,
        short: &str,
        acct: Option<&str>,
        active: bool,
    ) -> Result<pace_core::ProviderSnapshot, pace_core::DomainError> {
        use pace_core::{
            NonEmptyLabel, ProviderSnapshot, ProviderState, Ratio, SourceHealth, WindowDuration,
            WindowKind, make_quota_window,
        };
        Ok(ProviderSnapshot {
            id,
            display_name: NonEmptyLabel::new(name)?,
            short_code: NonEmptyLabel::new(short)?,
            account_label: acct.map(NonEmptyLabel::new).transpose()?,
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: None,
            state: if active {
                ProviderState::Active {
                    plan_label: NonEmptyLabel::new(name)?,
                    windows: vec![make_quota_window(
                        WindowKind::Rolling5h,
                        None,
                        Ratio::new(0.8)?,
                        Some(Ratio::new(0.4)?),
                        WindowDuration::ROLLING_5H,
                        Some(3_600),
                        None,
                        None,
                    )],
                    sparkline: vec![],
                    allowance_history: vec![],
                    top_attribution: None,
                }
            } else {
                ProviderState::Unconfigured {
                    hint: NonEmptyLabel::new("install")?,
                }
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        })
    }

    #[test]
    fn provider_filter_cycles_connected_only_clears_on_a_w_and_disconnect()
    -> Result<(), pace_core::DomainError> {
        use pace_core::ProviderId;
        let mk = test_provider;
        let snap = build_dashboard(
            1_765_000_000,
            vec![
                mk(
                    ProviderId::ClaudePro,
                    "Claude",
                    "Claude",
                    Some("Personal"),
                    true,
                )?,
                mk(
                    ProviderId::ClaudePro,
                    "Claude",
                    "Claude",
                    Some("Work"),
                    true,
                )?,
                mk(ProviderId::GoogleUltra, "Google AI", "Gemini", None, true)?,
                mk(ProviderId::GrokUltra, "Grok", "Grok", None, false)?,
            ],
        );

        let mut state = TuiState::default();
        assert_eq!(state.provider_filter, None);
        assert_eq!(
            handle_key_press(KeyCode::Char('f'), KeyModifiers::NONE, &snap, &mut state),
            KeyAction::Redraw
        );
        assert_eq!(state.provider_filter, Some(ProviderId::ClaudePro));
        // Deduplicated: next `f` skips Claude Work and goes straight to Gemini.
        assert_eq!(
            handle_key_press(KeyCode::Char('f'), KeyModifiers::NONE, &snap, &mut state),
            KeyAction::Redraw
        );
        assert_eq!(state.provider_filter, Some(ProviderId::GoogleUltra));
        // Unconfigured Grok is skipped; cycles back to All.
        assert_eq!(
            handle_key_press(KeyCode::Char('f'), KeyModifiers::NONE, &snap, &mut state),
            KeyAction::Redraw
        );
        assert_eq!(state.provider_filter, None);

        // `a` clears active filter to All; `w` warning jump also clears filter.
        handle_key_press(KeyCode::Char('f'), KeyModifiers::NONE, &snap, &mut state);
        assert_eq!(state.provider_filter, Some(ProviderId::ClaudePro));
        assert_eq!(
            handle_key_press(KeyCode::Char('a'), KeyModifiers::NONE, &snap, &mut state),
            KeyAction::Redraw
        );
        assert_eq!(state.provider_filter, None);

        state.provider_filter = Some(ProviderId::GoogleUltra);
        assert_eq!(
            handle_key_press(KeyCode::Char('w'), KeyModifiers::NONE, &snap, &mut state),
            KeyAction::Redraw
        );
        assert_eq!(state.provider_filter, None);

        // Disconnecting filtered provider auto-clears filter.
        state.provider_filter = Some(ProviderId::GoogleUltra);
        let without_gemini = build_dashboard(
            1_765_000_000,
            vec![mk(ProviderId::ClaudePro, "Claude", "Claude", None, true)?],
        );
        state.sync_filter(&without_gemini);
        assert_eq!(state.provider_filter, None);
        Ok(())
    }

    #[test]
    fn quiet_drop_backend_returns_show_cursor_error_without_drop_panic() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        struct ToggleWriter {
            fail: Arc<AtomicBool>,
            failed_writes: Arc<AtomicUsize>,
        }
        impl std::io::Write for ToggleWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                if self.fail.load(Ordering::Acquire) {
                    self.failed_writes.fetch_add(1, Ordering::Relaxed);
                    Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
                } else {
                    Ok(buf.len())
                }
            }

            fn flush(&mut self) -> std::io::Result<()> {
                if self.fail.load(Ordering::Acquire) {
                    Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
                } else {
                    Ok(())
                }
            }
        }

        let fail = Arc::new(AtomicBool::new(false));
        let failed_writes = Arc::new(AtomicUsize::new(0));
        let options = ratatui::TerminalOptions {
            viewport: ratatui::Viewport::Fixed(ratatui::layout::Rect::new(0, 0, 80, 24)),
        };
        let backend = super::QuietDropBackend::new(ToggleWriter {
            fail: Arc::clone(&fail),
            failed_writes: Arc::clone(&failed_writes),
        });
        let terminal = ratatui::Terminal::with_options(backend, options);
        assert!(
            terminal.is_ok(),
            "fixed viewport init must not touch writer"
        );
        if let Ok(mut terminal) = terminal {
            assert!(terminal.hide_cursor().is_ok());
            fail.store(true, Ordering::Release);
            let err = super::finish_terminal(terminal);
            assert_eq!(
                err.err().map(|e| e.kind()),
                Some(std::io::ErrorKind::BrokenPipe)
            );
            assert_eq!(failed_writes.load(Ordering::Relaxed), 1);
        }
    }
}
