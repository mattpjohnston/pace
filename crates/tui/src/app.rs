use crate::ui::{TuiState, render_dashboard};
use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use pace_core::DashboardSnapshot;
use ratatui::DefaultTerminal;
use std::io;
use std::time::Duration;

/// Launches the interactive Ratatui event loop until the user quits (`q` or `Esc`).
///
/// # Errors
///
/// Returns any terminal I/O error encountered while reading events or drawing frames.
pub fn run_tui<F>(mut load_snapshot: F) -> io::Result<()>
where
    F: FnMut() -> DashboardSnapshot,
{
    let mut terminal = ratatui::init();
    let result = run_loop(&mut terminal, &mut load_snapshot);
    ratatui::restore();
    result
}

fn run_loop<F>(terminal: &mut DefaultTerminal, load_snapshot: &mut F) -> io::Result<()>
where
    F: FnMut() -> DashboardSnapshot,
{
    let mut snapshot = load_snapshot();
    let mut state = TuiState::default();

    loop {
        terminal.draw(|frame| render_dashboard(frame, &snapshot, &state))?;

        if event::poll(Duration::from_secs(5))? {
            if let Event::Key(key) = event::read()?
                && key.kind == KeyEventKind::Press
            {
                match key.code {
                    KeyCode::Char('q') | KeyCode::Esc => break,
                    KeyCode::Tab | KeyCode::Char('i') => state.toggle_mode(),
                    KeyCode::Char('r') => snapshot = load_snapshot(),
                    KeyCode::Up | KeyCode::Char('k') => state.select_prev(snapshot.providers.len()),
                    KeyCode::Down | KeyCode::Char('j') => {
                        state.select_next(snapshot.providers.len());
                    }
                    _ => {}
                }
            }
        } else {
            snapshot = load_snapshot();
        }
    }

    Ok(())
}
