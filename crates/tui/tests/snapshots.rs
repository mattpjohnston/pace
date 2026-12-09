use pace_core::{
    AttributionSummary, NonEmptyLabel, ProviderId, ProviderSnapshot, ProviderState, Ratio,
    SourceHealth, WindowDuration, WindowKind, build_dashboard, pacing::make_quota_window,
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
                        ratio(0.72),
                        ratio(0.40),
                        WindowDuration::ROLLING_5H,
                        None,
                        None,
                    ),
                    make_quota_window(
                        WindowKind::Weekly7d,
                        ratio(0.39),
                        ratio(0.50),
                        WindowDuration::WEEKLY_7D,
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
            source_health: SourceHealth::SnapshotCache,
            detected_path: Some("/home/demo/.gemini".to_owned()),
            state: ProviderState::Active {
                plan_label: label("Google AI Ultra"),
                windows: vec![make_quota_window(
                    WindowKind::Rolling5h,
                    ratio(0.34),
                    ratio(0.60),
                    WindowDuration::ROLLING_5H,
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
                    ratio(0.42),
                    ratio(0.50),
                    WindowDuration::MONTHLY_30D,
                    Some(4.20),
                    Some(10.0),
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
                hint: label("Sync via ~/.cache/pace/usage.json"),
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
    let state = TuiState {
        mode: UiMode::CompactHud,
        selected: 0,
    };
    let backend = TestBackend::new(84, 18);
    let mut terminal = Terminal::new(backend)?;
    terminal.draw(|frame| render_dashboard(frame, &snapshot, &state))?;
    insta::assert_snapshot!("compact_hud", buffer_to_string(&terminal));
    Ok(())
}

#[test]
fn inspector_snapshot_matches_golden_layout() -> Result<(), Box<dyn Error>> {
    let snapshot = sample_snapshot();
    let state = TuiState {
        mode: UiMode::Inspector,
        selected: 0,
    };
    let backend = TestBackend::new(92, 24);
    let mut terminal = Terminal::new(backend)?;
    terminal.draw(|frame| render_dashboard(frame, &snapshot, &state))?;
    insta::assert_snapshot!("inspector", buffer_to_string(&terminal));
    Ok(())
}
