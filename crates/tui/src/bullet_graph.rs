use pace_core::{PaceStatus, Ratio};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    widgets::Widget,
};

/// Stephen Few Bullet Graph rendered directly to terminal cells.
///
/// Displays `used` progress overlaid with a perpendicular vertical `elapsed` pace marker (`│`)
/// when elapsed time is known. Color is reserved strictly for exceptions (`BurningHot` / `Exhausted`).
#[derive(Debug, Clone, Copy)]
pub struct BulletGraph {
    used: Ratio,
    elapsed: Option<Ratio>,
    pace: PaceStatus,
}

impl BulletGraph {
    /// Constructs a new bullet graph widget.
    #[must_use]
    pub const fn new(used: Ratio, elapsed: Option<Ratio>, pace: PaceStatus) -> Self {
        Self {
            used,
            elapsed,
            pace,
        }
    }

    const fn fill_color(self) -> Color {
        match self.pace {
            PaceStatus::OnPace { .. } | PaceStatus::Unknown => Color::Gray,
            PaceStatus::BurningHot { .. } => Color::Yellow,
            PaceStatus::Exhausted => Color::Red,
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

impl Widget for BulletGraph {
    fn render(self, area: Rect, buf: &mut Buffer) {
        if area.width == 0 || area.height == 0 {
            return;
        }

        let y = area.y;
        let active_color = self.fill_color();
        let tick_col = self.elapsed.map(|e| ratio_to_col(e, area.width));

        // Unify fill and tick scales using exact integer ppm so `used <= elapsed` never draws past `│`.
        let fill_cols = if self.used.to_ppm() == 0 {
            0
        } else if self.used.to_ppm() >= 1_000_000 {
            area.width
        } else {
            let raw_col = ratio_to_col(self.used, area.width).max(1);
            match (self.elapsed, tick_col) {
                (Some(e), Some(t)) if self.used.to_ppm() <= e.to_ppm() => raw_col.min(t),
                (Some(_), Some(t)) => raw_col.max(t.saturating_add(2)).min(area.width),
                _ => raw_col,
            }
        };

        for offset in 0..area.width {
            let x = area.x + offset;
            if let Some(cell) = buf.cell_mut((x, y)) {
                if tick_col == Some(offset) {
                    cell.set_symbol("│");
                    let tick_style = if offset < fill_cols {
                        Style::default()
                            .fg(Color::Black)
                            .bg(active_color)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default()
                            .fg(Color::Reset)
                            .add_modifier(Modifier::BOLD)
                    };
                    cell.set_style(tick_style);
                } else if offset < fill_cols {
                    cell.set_symbol("█");
                    cell.set_style(Style::default().fg(active_color));
                } else {
                    cell.set_symbol("░");
                    let empty_style = Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::DIM);
                    cell.set_style(empty_style);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::BulletGraph;
    use pace_core::{PaceStatus, Ratio};
    use ratatui::{buffer::Buffer, layout::Rect, widgets::Widget};

    fn render_bar(used: f64, elapsed: f64, width: u16) -> Vec<String> {
        let used_r = Ratio::clamped(used).unwrap_or(Ratio::ZERO);
        let elapsed_r = Ratio::clamped(elapsed).unwrap_or(Ratio::ZERO);
        let pace = if used_r.to_ppm() > elapsed_r.to_ppm() {
            PaceStatus::BurningHot {
                overrun_ratio: 1.1,
                projected_exhaustion_secs: 600,
            }
        } else {
            PaceStatus::OnPace {
                headroom: Ratio::ZERO,
            }
        };
        let area = Rect::new(0, 0, width, 1);
        let mut buf = Buffer::empty(area);
        BulletGraph::new(used_r, Some(elapsed_r), pace).render(area, &mut buf);
        (0..width)
            .filter_map(|x| buf.cell((x, 0)).map(|c| c.symbol().to_owned()))
            .collect()
    }

    #[test]
    fn burning_hot_renders_fill_past_tick_including_zero_elapsed() {
        let slight_over = render_bar(0.41, 0.40, 36);
        let tick_pos = slight_over.iter().position(|s| s == "│");
        let last_fill = slight_over.iter().rposition(|s| s == "█");
        assert!(tick_pos.is_some());
        assert!(last_fill > tick_pos, "expected █ past │ in {slight_over:?}");

        let zero_elapsed = render_bar(0.02, 0.00, 36);
        assert_eq!(zero_elapsed.first().map(String::as_str), Some("│"));
        assert_eq!(zero_elapsed.get(1).map(String::as_str), Some("█"));

        let on_pace = render_bar(0.40, 0.40, 36);
        let on_tick = on_pace.iter().position(|s| s == "│");
        let on_last_fill = on_pace.iter().rposition(|s| s == "█");
        assert!(on_last_fill < on_tick, "unexpected █ past │ in {on_pace:?}");
    }
}
