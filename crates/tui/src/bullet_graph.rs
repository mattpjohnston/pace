use pace_core::{PaceStatus, Ratio};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    widgets::Widget,
};

/// Stephen Few Bullet Graph rendered directly to terminal cells.
///
/// Displays `used` progress overlaid with a perpendicular vertical `elapsed` pace marker (`│`).
/// Color is reserved strictly for exceptions (`BurningHot` / `Exhausted`).
#[derive(Debug, Clone, Copy)]
pub struct BulletGraph {
    used: Ratio,
    elapsed: Ratio,
    pace: PaceStatus,
}

impl BulletGraph {
    /// Constructs a new bullet graph widget.
    #[must_use]
    pub const fn new(used: Ratio, elapsed: Ratio, pace: PaceStatus) -> Self {
        Self {
            used,
            elapsed,
            pace,
        }
    }

    const fn fill_color(self) -> Color {
        match self.pace {
            PaceStatus::OnPace { .. } => Color::Gray,
            PaceStatus::BurningHot { .. } => Color::Yellow,
            PaceStatus::Exhausted => Color::Red,
            PaceStatus::Unknown => Color::DarkGray,
        }
    }
}

fn ratio_to_col(ratio: Ratio, width: u16) -> u16 {
    if width <= 1 {
        return 0;
    }
    let max_idx = width.saturating_sub(1);
    let scaled = (ratio.get() * f64::from(max_idx)).round();
    (0_u16..=max_idx)
        .rfind(|&idx| scaled >= f64::from(idx))
        .unwrap_or(0)
}

fn ratio_to_fill_cols(ratio: Ratio, width: u16) -> u16 {
    if ratio.get() <= 0.0 || width == 0 {
        return 0;
    }
    let scaled = (ratio.get() * f64::from(width)).round();
    (0_u16..=width)
        .rfind(|&cols| scaled >= f64::from(cols))
        .unwrap_or(0)
        .max(1)
}

impl Widget for BulletGraph {
    fn render(self, area: Rect, buf: &mut Buffer) {
        if area.width == 0 || area.height == 0 {
            return;
        }

        let y = area.y;
        let fill_cols = ratio_to_fill_cols(self.used, area.width);
        let tick_col = ratio_to_col(self.elapsed, area.width);
        let active_color = self.fill_color();

        for offset in 0..area.width {
            let x = area.x + offset;
            if let Some(cell) = buf.cell_mut((x, y)) {
                if offset == tick_col {
                    cell.set_symbol("│");
                    let tick_style = if offset < fill_cols {
                        Style::default()
                            .fg(Color::White)
                            .bg(active_color)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD)
                    };
                    cell.set_style(tick_style);
                } else if offset < fill_cols {
                    cell.set_symbol("█");
                    cell.set_style(Style::default().fg(active_color));
                } else {
                    cell.set_symbol("░");
                    cell.set_style(Style::default().fg(Color::DarkGray));
                }
            }
        }
    }
}
