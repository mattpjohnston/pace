pub mod app;
pub mod bullet_graph;
pub mod format;
pub mod ui;

pub use app::{run_tui, run_tui_with_initial, run_tui_with_spend};
pub use format::{
    format_duration_compact, format_duration_opt, format_pace_verdict, format_token_split,
    format_tokens_compact, format_tokens_per_min, format_usd_compact,
};
pub use ui::{
    SpendPeriod, TuiState, UiMode, render_dashboard, render_dashboard_at,
    render_dashboard_with_spend, render_dashboard_with_spend_at,
};
