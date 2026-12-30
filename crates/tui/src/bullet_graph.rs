use crate::ColorMode;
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
/// when elapsed time is known. Color is reserved strictly for exceptions (`BurningHot` / `Exhausted`),
/// and omitted altogether when [`ColorMode::NoColor`] is active.
#[derive(Debug, Clone, Copy)]
pub struct BulletGraph {
    used: Ratio,
    elapsed: Option<Ratio>,
    pace: PaceStatus,
    color_mode: ColorMode,
}

impl BulletGraph {
    /// Constructs a new bullet graph widget with default color rendering.
    #[must_use]
    pub const fn new(used: Ratio, elapsed: Option<Ratio>, pace: PaceStatus) -> Self {
        Self {
            used,
            elapsed,
            pace,
            color_mode: ColorMode::Color,
        }
    }

    /// Configures the terminal color policy (`Color` vs `NoColor`).
    #[must_use]
    pub const fn with_color_mode(mut self, color_mode: ColorMode) -> Self {
        self.color_mode = color_mode;
        self
    }

    const fn fill_color(self) -> Color {
        match self.pace {
            PaceStatus::OnPace { .. } | PaceStatus::EarlyBurst | PaceStatus::Unknown => Color::Gray,
            PaceStatus::BurningHot { .. } => Color::Yellow,
            PaceStatus::Exhausted => Color::Red,
        }
    }

    const fn tick_style(self, inside_fill: bool) -> Style {
        if self.color_mode.is_no_color() {
            let base = Style::new()
                .fg(Color::Reset)
                .bg(Color::Reset)
                .add_modifier(Modifier::BOLD);
            if inside_fill {
                base.add_modifier(Modifier::REVERSED)
            } else {
                base
            }
        } else if inside_fill {
            Style::new()
                .fg(Color::Black)
                .bg(self.fill_color())
                .add_modifier(Modifier::BOLD)
        } else {
            Style::new().fg(Color::Reset).add_modifier(Modifier::BOLD)
        }
    }

    const fn fill_style(self) -> Style {
        if self.color_mode.is_no_color() {
            let base = Style::new().fg(Color::Reset).bg(Color::Reset);
            match self.pace {
                PaceStatus::BurningHot { .. } | PaceStatus::Exhausted => {
                    base.add_modifier(Modifier::BOLD)
                }
                PaceStatus::OnPace { .. } | PaceStatus::EarlyBurst | PaceStatus::Unknown => base,
            }
        } else {
            Style::new().fg(self.fill_color())
        }
    }

    const fn empty_style(self) -> Style {
        if self.color_mode.is_no_color() {
            Style::new()
                .fg(Color::Reset)
                .bg(Color::Reset)
                .add_modifier(Modifier::DIM)
        } else {
            Style::new().fg(Color::DarkGray).add_modifier(Modifier::DIM)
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
                    cell.set_style(self.tick_style(offset < fill_cols));
                } else if offset < fill_cols {
                    cell.set_symbol("█");
                    cell.set_style(self.fill_style());
                } else {
                    cell.set_symbol("░");
                    cell.set_style(self.empty_style());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::BulletGraph;
    use crate::ColorMode;
    use pace_core::{PaceStatus, Ratio};
    use ratatui::{
        buffer::Buffer,
        layout::Rect,
        style::{Color, Modifier},
        widgets::Widget,
    };

    fn render_bar(used: f64, elapsed: f64, width: u16) -> Vec<String> {
        let used_r = Ratio::clamped(used).unwrap_or(Ratio::ZERO);
        let elapsed_r = Ratio::clamped(elapsed).unwrap_or(Ratio::ZERO);
        let pace = if used_r.to_ppm() > elapsed_r.to_ppm() {
            PaceStatus::BurningHot {
                overrun_ratio: Some(1.1),
                projected_exhaustion_secs: Some(600),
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

    #[test]
    fn no_color_emits_reset_colors_and_preserves_modifiers() {
        let area = Rect::new(0, 0, 24, 1);
        let cases = [
            (
                0.72,
                Some(0.40),
                PaceStatus::BurningHot {
                    overrun_ratio: Some(1.8),
                    projected_exhaustion_secs: Some(1800),
                },
            ),
            (1.0, Some(0.50), PaceStatus::Exhausted),
            (
                0.30,
                Some(0.60),
                PaceStatus::OnPace {
                    headroom: Ratio::clamped(0.30).unwrap_or(Ratio::ZERO),
                },
            ),
            (0.45, None, PaceStatus::Unknown),
        ];

        for (used, elapsed, pace) in cases {
            let mut buf = Buffer::empty(area);
            BulletGraph::new(
                Ratio::clamped(used).unwrap_or(Ratio::ZERO),
                elapsed.map(|e| Ratio::clamped(e).unwrap_or(Ratio::ZERO)),
                pace,
            )
            .with_color_mode(ColorMode::NoColor)
            .render(area, &mut buf);

            for x in 0..area.width {
                let Some(cell) = buf.cell((x, 0)) else {
                    continue;
                };
                assert_eq!(cell.fg, Color::Reset, "unexpected fg at x={x} for {pace:?}");
                assert_eq!(cell.bg, Color::Reset, "unexpected bg at x={x} for {pace:?}");
                if cell.symbol() == "░" {
                    assert!(cell.modifier.contains(Modifier::DIM));
                }
                if cell.symbol() == "│" {
                    assert!(cell.modifier.contains(Modifier::BOLD));
                }
            }
        }

        // When tick sits inside fill (BurningHot), it uses REVERSED | BOLD with zero color.
        let mut hot_buf = Buffer::empty(area);
        BulletGraph::new(
            Ratio::clamped(0.75).unwrap_or(Ratio::ZERO),
            Some(Ratio::clamped(0.40).unwrap_or(Ratio::ZERO)),
            PaceStatus::BurningHot {
                overrun_ratio: Some(1.8),
                projected_exhaustion_secs: Some(1800),
            },
        )
        .with_color_mode(ColorMode::NoColor)
        .render(area, &mut hot_buf);
        let tick = (0..area.width)
            .filter_map(|x| hot_buf.cell((x, 0)))
            .find(|c| c.symbol() == "│");
        assert!(
            tick.is_some_and(|c| c.modifier.contains(Modifier::REVERSED | Modifier::BOLD)),
            "expected tick inside fill to use REVERSED | BOLD in no-color mode"
        );
    }
}
