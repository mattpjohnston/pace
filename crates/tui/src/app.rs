use crate::ui::{TuiState, render_dashboard};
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
pub fn run_tui<F>(load_snapshot: F) -> io::Result<()>
where
    F: FnMut() -> DashboardSnapshot + Send + 'static,
{
    let mut terminal = ratatui::init();
    let result = run_loop(&mut terminal, load_snapshot);
    ratatui::restore();
    result
}

fn run_loop<F>(terminal: &mut DefaultTerminal, mut load_snapshot: F) -> io::Result<()>
where
    F: FnMut() -> DashboardSnapshot + Send + 'static,
{
    let mut snapshot = load_snapshot();
    let mut state = TuiState::default();

    let (req_tx, req_rx) = mpsc::channel::<()>();
    let (snap_tx, snap_rx) = mpsc::channel::<DashboardSnapshot>();

    thread::spawn(move || {
        while req_rx.recv().is_ok() {
            // Drain coalesced refresh requests before probing.
            while req_rx.try_recv().is_ok() {}
            let next = load_snapshot();
            if snap_tx.send(next).is_err() {
                break;
            }
        }
    });

    let mut last_refresh_req = Instant::now();
    let refresh_interval = Duration::from_secs(5);
    let mut dirty = true;

    loop {
        while let Ok(updated) = snap_rx.try_recv() {
            snapshot = updated;
            dirty = true;
        }

        if last_refresh_req.elapsed() >= refresh_interval {
            let _ = req_tx.send(());
            last_refresh_req = Instant::now();
        }

        if dirty {
            terminal.draw(|frame| render_dashboard(frame, &snapshot, &mut state))?;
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
                        KeyCode::Char('r') => {
                            let _ = req_tx.send(());
                            last_refresh_req = Instant::now();
                        }
                        KeyCode::Up | KeyCode::Char('k') => {
                            state.select_prev(snapshot.providers.len());
                            dirty = true;
                        }
                        KeyCode::Down | KeyCode::Char('j') => {
                            state.select_next(snapshot.providers.len());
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
