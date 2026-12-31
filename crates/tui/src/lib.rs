pub mod app;
pub mod bullet_graph;
pub mod clipboard;
pub mod format;
pub mod ui;

pub use app::{
    run_tui, run_tui_with_initial, run_tui_with_spend, run_tui_with_spend_and_color,
    run_tui_with_spend_color_and_before_restore,
};
pub use clipboard::{CopyRefError, format_osc52_sequence, is_valid_observation_ref};
pub use format::{
    format_duration_compact, format_duration_opt, format_pace_verdict, format_token_split,
    format_tokens_compact, format_tokens_per_min, format_usd_compact,
};
pub use ui::{
    CopyRefStatus, SpendPeriod, TuiState, UiMode, active_inspector_observation_id,
    render_dashboard, render_dashboard_at, render_dashboard_with_spend,
    render_dashboard_with_spend_at,
};

/// Terminal color rendering policy per <https://no-color.org/>.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColorMode {
    /// Emit standard terminal foreground and background colors.
    #[default]
    Color,
    /// Disable all terminal colors (`Color::Reset` everywhere), preserving hierarchy via modifiers and symbols.
    NoColor,
}

impl ColorMode {
    /// Resolves color policy from the `NO_COLOR` environment variable.
    ///
    /// Color is disabled when `NO_COLOR` is present and non-empty; unset or empty (`NO_COLOR=""`)
    /// preserves default colored output.
    #[must_use]
    pub fn from_env() -> Self {
        Self::from_no_color_env(std::env::var_os("NO_COLOR").as_deref())
    }

    /// Resolves color policy from a raw `NO_COLOR` environment value.
    #[must_use]
    pub fn from_no_color_env(value: Option<&std::ffi::OsStr>) -> Self {
        if value.is_some_and(|v| !v.is_empty()) {
            Self::NoColor
        } else {
            Self::Color
        }
    }

    /// Returns `true` when terminal color output is disabled.
    #[must_use]
    pub const fn is_no_color(self) -> bool {
        matches!(self, Self::NoColor)
    }
}

#[cfg(test)]
mod tests {
    use super::ColorMode;
    use std::ffi::OsStr;

    #[test]
    fn color_mode_follows_no_color_spec_strictly() {
        assert_eq!(ColorMode::from_no_color_env(None), ColorMode::Color);
        assert_eq!(
            ColorMode::from_no_color_env(Some(OsStr::new(""))),
            ColorMode::Color
        );
        assert_eq!(
            ColorMode::from_no_color_env(Some(OsStr::new("1"))),
            ColorMode::NoColor
        );
        assert_eq!(
            ColorMode::from_no_color_env(Some(OsStr::new("0"))),
            ColorMode::NoColor
        );
        assert_eq!(
            ColorMode::from_no_color_env(Some(OsStr::new("true"))),
            ColorMode::NoColor
        );
        assert!(!ColorMode::Color.is_no_color());
        assert!(ColorMode::NoColor.is_no_color());
    }
}
