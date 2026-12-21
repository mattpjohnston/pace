use crate::ui::{TuiState, render_dashboard_at};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use pace_core::DashboardSnapshot;
use ratatui::DefaultTerminal;
use std::io;
use std::sync::mpsc;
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
    load_snapshot: F,
) -> io::Result<()>
where
    F: FnMut() -> DashboardSnapshot + Send + 'static,
{
    let mut terminal = ratatui::init();
    let _ = terminal.clear();
    let result = run_loop(&mut terminal, initial, auto_refresh, load_snapshot);
    ratatui::restore();
    result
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

fn run_loop<F>(
    terminal: &mut DefaultTerminal,
    initial: DashboardSnapshot,
    auto_refresh: bool,
    mut load_snapshot: F,
) -> io::Result<()>
where
    F: FnMut() -> DashboardSnapshot + Send + 'static,
{
    let mut snapshot = initial;
    let mut tracker = RefreshTracker::default();
    let (req_tx, req_rx) = mpsc::channel::<u64>();
    let (snap_tx, snap_rx) = mpsc::channel::<(u64, DashboardSnapshot)>();

    thread::spawn(move || {
        while let Ok(mut latest_id) = req_rx.recv() {
            // Drain coalesced refresh requests before probing, advancing to the newest request ID.
            while let Ok(newer_id) = req_rx.try_recv() {
                latest_id = newer_id;
            }
            let next = load_snapshot();
            if snap_tx.send((latest_id, next)).is_err() {
                break;
            }
        }
    });

    if auto_refresh {
        let req_id = tracker.begin_request();
        let _ = req_tx.send(req_id);
    }

    let mut state = TuiState {
        refreshing: tracker.in_flight,
        ..TuiState::default()
    };

    let mut last_refresh_req = Instant::now();
    let refresh_interval = Duration::from_secs(30);
    let mut dirty = true;

    loop {
        while let Ok((completed_id, updated)) = snap_rx.try_recv() {
            state.sync_selection(&updated.providers);
            snapshot = updated;
            state.refreshing = tracker.complete_request(completed_id);
            dirty = true;
        }

        if auto_refresh && last_refresh_req.elapsed() >= refresh_interval {
            let req_id = tracker.begin_request();
            state.refreshing = true;
            let _ = req_tx.send(req_id);
            last_refresh_req = Instant::now();
            dirty = true;
        }

        if dirty {
            let now_unix = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(snapshot.captured_at_unix_secs, |d| d.as_secs());
            terminal.draw(|frame| render_dashboard_at(frame, &snapshot, &mut state, now_unix))?;
            dirty = false;
        }

        if event::poll(Duration::from_millis(80))? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    let is_ctrl_c = key.code == KeyCode::Char('c')
                        && key.modifiers.contains(KeyModifiers::CONTROL);
                    if is_ctrl_c {
                        break;
                    }
                    match key.code {
                        KeyCode::Char('q') | KeyCode::Esc => break,
                        KeyCode::Tab | KeyCode::Char('i') => {
                            state.toggle_mode();
                            dirty = true;
                        }
                        KeyCode::Char('w') => {
                            if state.focus_warning(&snapshot) {
                                dirty = true;
                            }
                        }
                        KeyCode::Char('r') => {
                            let req_id = tracker.begin_request();
                            state.refreshing = true;
                            let _ = req_tx.send(req_id);
                            last_refresh_req = Instant::now();
                            dirty = true;
                        }
                        KeyCode::Up | KeyCode::Char('k') => {
                            state.move_prev(&snapshot.providers);
                            dirty = true;
                        }
                        KeyCode::Down | KeyCode::Char('j') => {
                            state.move_next(&snapshot.providers);
                            dirty = true;
                        }
                        _ => {}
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
    use super::RefreshTracker;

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
}
