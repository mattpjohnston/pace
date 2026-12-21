pub mod app;
pub mod bullet_graph;
pub mod format;
pub mod ui;

pub use app::{run_tui, run_tui_with_initial};
pub use format::{format_duration_compact, format_duration_opt, format_pace_verdict};
pub use ui::{TuiState, UiMode, render_dashboard, render_dashboard_at};
