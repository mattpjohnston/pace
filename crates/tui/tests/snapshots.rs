use pace_core::{
    AttributionSummary, NonEmptyLabel, ProviderId, ProviderSnapshot, ProviderState, Ratio,
    SourceHealth, UsdAmount, WindowDuration, WindowKind, build_dashboard, make_quota_window,
};
use pace_tui::{TuiState, UiMode, render_dashboard};
use ratatui::{Terminal, backend::TestBackend};
use std::error::Error;

fn label(s: &str) -> NonEmptyLabel {
    NonEmptyLabel::new(s).unwrap_or_else(|_| NonEmptyLabel::fallback())
}

fn ratio(v: f64) -> Ratio {
    Ratio::clamped(v).unwrap_or(Ratio::ZERO)
}

fn usd(v: f64) -> UsdAmount {
    UsdAmount::new(v).unwrap_or(UsdAmount::ZERO)
}

fn sample_snapshot() -> pace_core::DashboardSnapshot {
    let providers = vec![
        ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: label("Claude Pro"),
            short_code: label("Claude"),
            source_health: SourceHealth::LiveLocal,
            detected_path: Some("/home/demo/.claude".to_owned()),
            state: ProviderState::Active {
                plan_label: label("Claude Pro"),
                windows: vec![
                    make_quota_window(
                        WindowKind::Rolling5h,
                        None,
                        ratio(0.72),
                        Some(ratio(0.40)),
                        WindowDuration::ROLLING_5H,
                        Some(1_765_000_000),
                        None,
                        None,
                    ),
                    make_quota_window(
                        WindowKind::Weekly7d,
                        None,
                        ratio(0.39),
                        Some(ratio(0.50)),
                        WindowDuration::WEEKLY_7D,
                        Some(1_765_000_000),
                        None,
                        None,
                    ),
                ],
                sparkline: vec![14, 22, 35, 48, 61, 72],
                top_attribution: Some(AttributionSummary {
                    top_project: label("pace"),
                    top_model: label("claude-sonnet-4-6"),
                    cache_hit_ratio: Some(ratio(0.89)),
                }),
            },
        },
        ProviderSnapshot {
            id: ProviderId::GoogleUltra,
            display_name: label("Google Ultra"),
            short_code: label("Gemini"),
            source_health: SourceHealth::LiveLocal,
            detected_path: Some("/home/demo/.gemini".to_owned()),
            state: ProviderState::Active {
                plan_label: label("Google AI Ultra"),
                windows: vec![make_quota_window(
                    WindowKind::Rolling5h,
                    Some(label("Gemini")),
                    ratio(0.34),
                    Some(ratio(0.60)),
                    WindowDuration::ROLLING_5H,
                    Some(1_765_000_000),
                    None,
                    None,
                )],
                sparkline: vec![12, 18, 28, 34],
                top_attribution: Some(AttributionSummary {
                    top_project: label("pace"),
                    top_model: label("gemini-4-neon"),
                    cache_hit_ratio: None,
                }),
            },
        },
        ProviderSnapshot {
            id: ProviderId::OpenCodeGo,
            display_name: label("OpenCode Go"),
            short_code: label("OpenCode"),
            source_health: SourceHealth::LiveLocal,
            detected_path: Some("/home/demo/.config/opencode".to_owned()),
            state: ProviderState::Active {
                plan_label: label("OpenCode Go"),
                windows: vec![make_quota_window(
                    WindowKind::Monthly,
                    None,
                    ratio(0.42),
                    Some(ratio(0.50)),
                    WindowDuration::MONTHLY_30D,
                    Some(1_765_000_000),
                    Some(usd(4.20)),
                    Some(usd(10.0)),
                )],
                sparkline: vec![15, 22, 30, 42],
                top_attribution: None,
            },
        },
        ProviderSnapshot {
            id: ProviderId::GrokUltra,
            display_name: label("Grok Ultra"),
            short_code: label("Grok"),
            source_health: SourceHealth::DetectedNoApi,
            detected_path: Some("/home/demo/.grok".to_owned()),
            state: ProviderState::Unconfigured {
                hint: label("Run `grok login` or add grok_ultra to usage.json"),
            },
        },
    ];

    build_dashboard(1_765_000_000, providers)
}

fn buffer_to_string(terminal: &Terminal<TestBackend>) -> String {
    let buf = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..buf.area.height {
        let mut line = String::new();
        for x in 0..buf.area.width {
            if let Some(cell) = buf.cell((x, y)) {
                line.push_str(cell.symbol());
            }
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

#[test]
fn compact_hud_snapshot_matches_golden_layout() -> Result<(), Box<dyn Error>> {
    let snapshot = sample_snapshot();
    let mut state = TuiState {
        mode: UiMode::CompactHud,
        selected: 0,
        scroll_offset: 0,
    };
    let backend = TestBackend::new(92, 18);
    let mut terminal = Terminal::new(backend)?;
    terminal.draw(|frame| render_dashboard(frame, &snapshot, &mut state))?;
    insta::assert_snapshot!("compact_hud", buffer_to_string(&terminal));
    Ok(())
}

#[test]
fn inspector_snapshot_matches_golden_layout() -> Result<(), Box<dyn Error>> {
    let snapshot = sample_snapshot();
    let mut state = TuiState {
        mode: UiMode::Inspector,
        selected: 0,
        scroll_offset: 0,
    };
    let backend = TestBackend::new(98, 24);
    let mut terminal = Terminal::new(backend)?;
    terminal.draw(|frame| render_dashboard(frame, &snapshot, &mut state))?;
    insta::assert_snapshot!("inspector", buffer_to_string(&terminal));
    Ok(())
}

#[test]
fn short_terminal_scroll_reaches_last_provider_and_final_row() -> Result<(), Box<dyn Error>> {
    let snapshot = sample_snapshot();
    let mut state = TuiState {
        mode: UiMode::Inspector,
        selected: 0,
        scroll_offset: 0,
    };
    // Wrap backwards from index 0 to the final provider (`Grok Ultra`).
    state.select_prev(snapshot.providers.len());
    assert_eq!(state.selected, snapshot.providers.len() - 1);

    let backend = TestBackend::new(98, 12);
    let mut terminal = Terminal::new(backend)?;
    terminal.draw(|frame| render_dashboard(frame, &snapshot, &mut state))?;
    let rendered = buffer_to_string(&terminal);
    assert!(
        rendered.contains("Grok Ultra"),
        "expected last provider visible:\n{rendered}"
    );
    assert!(
        rendered.contains("unconfigured"),
        "expected last provider detail row visible:\n{rendered}"
    );
    Ok(())
}

#[test]
fn compact_hud_scroll_clamps_without_accumulating_offset_debt() -> Result<(), Box<dyn Error>> {
    let snapshot = sample_snapshot();
    let mut state = TuiState {
        mode: UiMode::CompactHud,
        selected: 0,
        scroll_offset: 0,
    };
    let backend = TestBackend::new(92, 12);
    let mut terminal = Terminal::new(backend)?;

    for _ in 0..10 {
        state.select_next(snapshot.providers.len());
        terminal.draw(|frame| render_dashboard(frame, &snapshot, &mut state))?;
    }
    let clamped_bottom = state.scroll_offset;
    assert!(clamped_bottom > 0 && clamped_bottom < 10);

    state.select_prev(snapshot.providers.len());
    terminal.draw(|frame| render_dashboard(frame, &snapshot, &mut state))?;
    assert_eq!(state.scroll_offset, clamped_bottom - 1);
    Ok(())
}
