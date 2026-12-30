use pace_core::{
    AllowanceHistoryPoint, AttributionSummary, NonEmptyLabel, ProviderId, ProviderSnapshot,
    ProviderState, Ratio, SourceHealth, SpendRollupEntry, TokenCounts, UsdAmount, WindowDuration,
    WindowKind, build_dashboard, build_spend_snapshot, make_quota_window,
};
use pace_tui::{
    ColorMode, TuiState, UiMode, render_dashboard, render_dashboard_at, render_dashboard_with_spend,
};
use ratatui::{
    Terminal,
    backend::TestBackend,
    style::{Color, Modifier},
};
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

fn sample_grok_unconfigured() -> ProviderSnapshot {
    ProviderSnapshot {
        id: ProviderId::GrokUltra,
        display_name: label("Grok Ultra"),
        short_code: label("Grok"),
        account_label: None,
        account_active: None,
        source_health: SourceHealth::DetectedNoApi,
        detected_path: Some("/home/demo/.grok".to_owned()),
        state: ProviderState::Unconfigured {
            hint: label("Run `grok login` or add grok_ultra to usage.json"),
        },
        last_attempt: None,
        reset_tokens: None,
        quota_model: None,
        credit_balances: Vec::new(),
    }
}

fn sample_opencode_active() -> ProviderSnapshot {
    ProviderSnapshot {
        id: ProviderId::OpenCodeGo,
        display_name: label("OpenCode Go"),
        short_code: label("OpenCode"),
        account_label: None,
        account_active: None,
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
            allowance_history: Vec::new(),
            top_attribution: None,
        },
        last_attempt: None,
        reset_tokens: None,
        quota_model: None,
        credit_balances: Vec::new(),
    }
}

fn sample_snapshot() -> pace_core::DashboardSnapshot {
    let providers = vec![
        ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: label("Claude Pro"),
            short_code: label("Claude"),
            account_label: None,
            account_active: None,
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
                allowance_history: Vec::new(),
                top_attribution: Some(AttributionSummary {
                    top_project: label("pace"),
                    top_model: label("claude-sonnet-4-6"),
                    cache_hit_ratio: Some(ratio(0.89)),
                }),
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        },
        ProviderSnapshot {
            id: ProviderId::GoogleUltra,
            display_name: label("Google Ultra"),
            short_code: label("Gemini"),
            account_label: None,
            account_active: None,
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
                allowance_history: Vec::new(),
                top_attribution: Some(AttributionSummary {
                    top_project: label("pace"),
                    top_model: label("gemini-4-neon"),
                    cache_hit_ratio: None,
                }),
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        },
        sample_opencode_active(),
        sample_grok_unconfigured(),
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
        selected_provider: None,
        focused_warning: None,
        scroll_offset: 0,
        refreshing: false,
        spend_refreshing: false,
        ..TuiState::default()
    };
    let backend = TestBackend::new(92, 18);
    let mut terminal = Terminal::new(backend)?;
    terminal.draw(|frame| render_dashboard(frame, &snapshot, &mut state))?;
    insta::assert_snapshot!("compact_hud", buffer_to_string(&terminal));
    Ok(())
}

#[test]
fn compact_hud_keeps_usage_aligned_when_reset_becomes_unknown() -> Result<(), Box<dyn Error>> {
    let known = sample_snapshot();
    let mut providers = known.providers.clone();
    let ProviderState::Active { windows, .. } = &mut providers[0].state else {
        return Err("expected an active Claude allowance".into());
    };
    windows[0] = make_quota_window(
        WindowKind::Rolling5h,
        None,
        ratio(0.72),
        None,
        WindowDuration::ROLLING_5H,
        Some(known.captured_at_unix_secs),
        None,
        None,
    );
    let unknown = build_dashboard(known.captured_at_unix_secs, providers);

    let mut terminal = Terminal::new(TestBackend::new(80, 24))?;
    let mut state = TuiState {
        color_mode: ColorMode::NoColor,
        ..TuiState::default()
    };
    let mut render_reading = |snapshot: &pace_core::DashboardSnapshot| {
        terminal.draw(|frame| render_dashboard(frame, snapshot, &mut state))?;
        let screen = buffer_to_string(&terminal);
        screen
            .lines()
            .find(|line| line.trim_start().starts_with("5h ") && line.contains("72%"))
            .map(str::to_owned)
            .ok_or_else(|| -> Box<dyn Error> {
                format!("missing Claude quota row:\n{screen}").into()
            })
    };
    let hot = render_reading(&known)?;
    let no_reset = render_reading(&unknown)?;

    assert!(
        hot.contains("3h 00m") && hot.ends_with("out in ~46m ! · 9.3%/hr"),
        "{hot}"
    );
    let (_, beyond_tick) = hot.split_once('│').ok_or("missing elapsed tick")?;
    assert!(beyond_tick.starts_with('█'), "{hot}");
    assert!(
        !no_reset.contains('│')
            && no_reset
                .split_once("72%")
                .map(|(_, verdict)| verdict.trim())
                == Some("reset unknown"),
        "{no_reset}"
    );
    assert_eq!(
        hot.chars().position(|c| c == '░'),
        no_reset.chars().position(|c| c == '░'),
        "quota fill moved:\n{hot}\n{no_reset}"
    );
    assert_eq!(
        hot.chars().position(|c| c == '%'),
        no_reset.chars().position(|c| c == '%'),
        "percentage column moved:\n{hot}\n{no_reset}"
    );
    Ok(())
}

#[test]
fn inspector_snapshot_matches_golden_layout() -> Result<(), Box<dyn Error>> {
    let snapshot = sample_snapshot();
    let mut state = TuiState {
        mode: UiMode::Inspector,
        selected: 0,
        selected_provider: None,
        focused_warning: None,
        scroll_offset: 0,
        refreshing: false,
        spend_refreshing: false,
        ..TuiState::default()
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
        selected_provider: None,
        focused_warning: None,
        scroll_offset: 0,
        refreshing: false,
        spend_refreshing: false,
        ..TuiState::default()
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
        selected_provider: None,
        focused_warning: None,
        scroll_offset: 0,
        refreshing: false,
        spend_refreshing: false,
        ..TuiState::default()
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

#[test]
fn idle_windows_and_refreshing_header_omit_placeholder_noise() -> Result<(), Box<dyn Error>> {
    let idle_win = make_quota_window(
        WindowKind::Rolling5h,
        None,
        ratio(0.0),
        None,
        WindowDuration::ROLLING_5H,
        None,
        None,
        None,
    );
    let codex = ProviderSnapshot {
        id: ProviderId::ChatGptPlus,
        display_name: label("ChatGPT Plus"),
        short_code: label("Codex"),
        account_label: None,
        account_active: None,
        source_health: SourceHealth::LiveLocal,
        detected_path: Some("/home/demo/.codex".to_owned()),
        state: ProviderState::Active {
            plan_label: label("ChatGPT Plus"),
            windows: vec![idle_win],
            sparkline: vec![0, 0, 0],
            allowance_history: Vec::new(),
            top_attribution: Some(AttributionSummary {
                top_project: label("pace"),
                top_model: label("gpt-5"),
                cache_hit_ratio: None,
            }),
        },
        last_attempt: None,
        reset_tokens: None,
        quota_model: None,
        credit_balances: Vec::new(),
    };
    let snap = build_dashboard(1_765_000_000, vec![codex]);

    let mut state = TuiState {
        refreshing: true,
        ..TuiState::default()
    };
    let mut hud_term = Terminal::new(TestBackend::new(92, 12))?;
    hud_term.draw(|frame| render_dashboard(frame, &snap, &mut state))?;
    let hud_text = buffer_to_string(&hud_term);
    assert!(
        hud_text.contains("syncing…"),
        "missing syncing indicator:\n{hud_text}"
    );
    assert!(
        hud_text.contains("idle"),
        "missing idle verdict:\n{hud_text}"
    );
    assert!(
        !hud_text.contains("pace ?"),
        "unexpected `pace ?`:\n{hud_text}"
    );
    assert!(
        !hud_text.contains("resets —"),
        "unexpected `resets —`:\n{hud_text}"
    );
    assert!(!hud_text.contains("· —"), "unexpected `· —`:\n{hud_text}");

    state.mode = UiMode::Inspector;
    let mut insp_term = Terminal::new(TestBackend::new(92, 12))?;
    insp_term.draw(|frame| render_dashboard(frame, &snap, &mut state))?;
    let insp_text = buffer_to_string(&insp_term);
    assert!(
        insp_text.contains("pace · gpt-5"),
        "expected attribution:\n{insp_text}"
    );
    assert!(
        !insp_text.contains("trend"),
        "flat sparkline should be hidden:\n{insp_text}"
    );

    for flat_series in [vec![27, 27, 27], vec![27]] {
        let mut flat_snap = snap.clone();
        if let ProviderState::Active { sparkline, .. } = &mut flat_snap.providers[0].state {
            *sparkline = flat_series;
        }
        let mut flat_term = Terminal::new(TestBackend::new(92, 12))?;
        flat_term.draw(|frame| render_dashboard(frame, &flat_snap, &mut state))?;
        let flat_text = buffer_to_string(&flat_term);
        assert!(
            flat_text.contains("pace · gpt-5"),
            "expected attribution on flat/single positive sparkline:\n{flat_text}"
        );
        assert!(
            !flat_text.contains("trend"),
            "positive flat/single sparkline should be hidden:\n{flat_text}"
        );
    }

    let probing_snap = build_dashboard(1_765_000_000, Vec::new());
    state.mode = UiMode::CompactHud;
    state.refreshing = true;
    let mut probe_term = Terminal::new(TestBackend::new(92, 12))?;
    probe_term.draw(|frame| render_dashboard(frame, &probing_snap, &mut state))?;
    let probe_text = buffer_to_string(&probe_term);
    assert!(
        probe_text.contains("Probing local AI providers…"),
        "expected probing state while refreshing:\n{probe_text}"
    );
    Ok(())
}

#[test]
fn focus_warning_keeps_provider_and_evidence_anchored_under_refresh() -> Result<(), Box<dyn Error>>
{
    let mut snap_1 = sample_snapshot();
    snap_1.providers[0].account_label = Some(label("Personal"));
    let snap_1 = build_dashboard(1_765_000_000, snap_1.providers);
    let expected_obs = snap_1
        .bottleneck
        .as_ref()
        .and_then(|b| b.observation_id.as_ref())
        .ok_or("missing obs id")?
        .as_str()
        .to_owned();

    let mut state = TuiState::default();
    assert!(state.focus_warning(&snap_1));
    assert_eq!(state.mode, UiMode::Inspector);
    assert_eq!(
        state.selected_provider,
        Some((ProviderId::ClaudePro, Some(label("Personal"))))
    );

    let mut term = Terminal::new(TestBackend::new(98, 24))?;
    term.draw(|frame| render_dashboard(frame, &snap_1, &mut state))?;
    let text_1 = buffer_to_string(&term);
    assert!(
        text_1.contains(&expected_obs),
        "missing observation id:\n{text_1}"
    );
    assert!(
        text_1.contains("acct Personal"),
        "missing account label:\n{text_1}"
    );
    assert!(
        text_1.contains("▸  5h"),
        "missing focused window marker:\n{text_1}"
    );

    // Background refresh puts Google Ultra first, turns it into the new bottleneck,
    // and changes Claude's live 5h reading from 72% to 40%.
    let mut reordered = snap_1.providers.clone();
    reordered.swap(0, 1);
    if let ProviderState::Active { windows, .. } = &mut reordered[0].state {
        windows[0] = make_quota_window(
            WindowKind::Rolling5h,
            Some(label("Gemini")),
            ratio(0.99),
            Some(ratio(0.30)),
            WindowDuration::ROLLING_5H,
            Some(1_765_000_060),
            None,
            None,
        );
    }
    if let ProviderState::Active { windows, .. } = &mut reordered[1].state {
        windows[0] = make_quota_window(
            WindowKind::Rolling5h,
            None,
            ratio(0.40),
            Some(ratio(0.41)),
            WindowDuration::ROLLING_5H,
            Some(1_765_000_060),
            None,
            None,
        );
    }
    let snap_2 = build_dashboard(1_765_000_060, reordered.clone());
    assert_eq!(
        snap_2.bottleneck.as_ref().map(|b| b.provider_id),
        Some(ProviderId::GoogleUltra)
    );

    state.sync_selection(&snap_2.providers);
    assert_eq!(state.selected, 1, "selection should follow ClaudePro");
    assert_eq!(
        state.selected_provider,
        Some((ProviderId::ClaudePro, Some(label("Personal"))))
    );
    assert_eq!(
        state
            .focused_warning
            .as_ref()
            .map(|fw| fw.observation_id.as_str()),
        Some(expected_obs.as_str())
    );

    let mut term_2 = Terminal::new(TestBackend::new(98, 24))?;
    term_2.draw(|frame| render_dashboard(frame, &snap_2, &mut state))?;
    let text_2 = buffer_to_string(&term_2);
    assert!(
        text_2.contains(&expected_obs) && text_2.contains("72% live-local"),
        "expected anchored retained observation id and reading after drift:\n{text_2}"
    );

    // Changing Claude's account scope clears the anchored Personal warning instead of mixing accounts.
    reordered[1].account_label = Some(label("Work"));
    state.sync_selection(&reordered);
    assert!(state.focused_warning.is_none());
    Ok(())
}

#[test]
fn stale_cached_warning_reports_real_age_and_keeps_longer_lockout_focused()
-> Result<(), Box<dyn Error>> {
    use pace_tui::render_dashboard_at;

    let t0 = 1_765_000_000;
    let short_ex = make_quota_window(
        WindowKind::Rolling5h,
        None,
        ratio(1.0),
        Some(ratio(0.80)),
        WindowDuration::ROLLING_5H,
        Some(t0),
        None,
        None,
    );
    let long_ex = make_quota_window(
        WindowKind::Rolling5h,
        None,
        ratio(1.0),
        Some(ratio(0.20)),
        WindowDuration::ROLLING_5H,
        Some(t0),
        None,
        None,
    );
    let mut ticked_short = short_ex.clone();
    ticked_short.resets_in_secs = short_ex.resets_in_secs.map(|r| r.saturating_sub(2));
    let mut ticked_long = long_ex.clone();
    ticked_long.resets_in_secs = long_ex.resets_in_secs.map(|r| r.saturating_sub(2));
    let expected_long_reset = ticked_long.resets_in_secs.ok_or("missing reset")?;

    let mut snap = build_dashboard(
        t0,
        vec![ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: label("Claude Pro"),
            short_code: label("Claude"),
            account_label: Some(label("Personal")),
            account_active: None,
            source_health: SourceHealth::SnapshotCache,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: label("Claude Pro"),
                windows: vec![ticked_short, ticked_long],
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        }],
    );
    if let Some(b) = snap.bottleneck.as_mut() {
        b.observation_id = Some(pace_core::compute_observation_id(
            ProviderId::ClaudePro,
            Some(&label("Personal")),
            &long_ex,
            t0,
        ));
    }

    let mut state = TuiState::default();
    assert!(state.focus_warning(&snap));
    let mut term = Terminal::new(TestBackend::new(98, 16))?;
    // Render 10 minutes after original capture timestamp so age is 10m ago, not now.
    term.draw(|frame| render_dashboard_at(frame, &snap, &mut state, t0 + 600))?;
    let rendered = buffer_to_string(&term);
    assert!(
        rendered.contains("observed 10m ago"),
        "expected stale age against wall clock:\n{rendered}"
    );
    assert_eq!(
        state
            .focused_warning
            .as_ref()
            .and_then(|fw| fw.window.resets_in_secs),
        Some(expected_long_reset)
    );
    let focused_line = rendered
        .lines()
        .find(|l| l.contains("▸  5h"))
        .ok_or("missing focused window row")?;
    assert!(
        focused_line.contains("3h"),
        "expected longer lockout (~3h59m) focused instead of shorter (59m):\n{rendered}"
    );
    Ok(())
}

#[test]
fn nonstandard_duration_shows_1h_and_removal_clears_focus_without_binding_5h_sibling()
-> Result<(), Box<dyn Error>> {
    use pace_tui::render_dashboard_at;

    let t0 = 1_765_000_000;
    let short_1h = make_quota_window(
        WindowKind::Rolling5h,
        None,
        ratio(0.70),
        Some(ratio(0.50)),
        WindowDuration::new(3_600)?,
        Some(t0),
        None,
        None,
    );
    let long_5h = make_quota_window(
        WindowKind::Rolling5h,
        None,
        ratio(0.25),
        Some(ratio(0.50)),
        WindowDuration::ROLLING_5H,
        Some(t0),
        None,
        None,
    );
    let snap = build_dashboard(
        t0,
        vec![ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: label("Claude Pro"),
            short_code: label("Claude"),
            account_label: Some(label("Personal")),
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: label("Claude Pro"),
                windows: vec![long_5h.clone(), short_1h],
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        }],
    );

    let mut state = TuiState::default();
    assert!(state.focus_warning(&snap));
    let expected_obs = state
        .focused_warning
        .as_ref()
        .ok_or("missing focused warning")?
        .observation_id
        .as_str()
        .to_owned();

    let mut term = Terminal::new(TestBackend::new(98, 16))?;
    term.draw(|frame| render_dashboard_at(frame, &snap, &mut state, t0))?;
    let rendered = buffer_to_string(&term);
    assert!(
        rendered.contains("▸  1h"),
        "expected focused 1h label:\n{rendered}"
    );
    assert!(
        rendered.contains("   5h"),
        "expected unfocused 5h sibling:\n{rendered}"
    );

    // Removing the 3,600s window while keeping the 18,000s sibling clears focus and evidence line.
    let only_5h_providers = vec![ProviderSnapshot {
        id: ProviderId::ClaudePro,
        display_name: label("Claude Pro"),
        short_code: label("Claude"),
        account_label: Some(label("Personal")),
        account_active: None,
        source_health: SourceHealth::LiveLocal,
        detected_path: None,
        state: ProviderState::Active {
            plan_label: label("Claude Pro"),
            windows: vec![long_5h],
            sparkline: Vec::new(),
            allowance_history: Vec::new(),
            top_attribution: None,
        },
        last_attempt: None,
        reset_tokens: None,
        quota_model: None,
        credit_balances: Vec::new(),
    }];
    state.sync_selection(&only_5h_providers);
    assert!(state.focused_warning.is_none());

    let after_snap = build_dashboard(t0 + 10, only_5h_providers);
    let mut term_after = Terminal::new(TestBackend::new(98, 16))?;
    term_after.draw(|frame| render_dashboard_at(frame, &after_snap, &mut state, t0 + 10))?;
    let rendered_after = buffer_to_string(&term_after);
    assert!(
        !rendered_after.contains("▸  5h")
            && !rendered_after.contains("▸  1h")
            && !rendered_after.contains(&expected_obs),
        "expected window focus marker and old evidence cleared:\n{rendered_after}"
    );
    Ok(())
}

#[test]
fn stale_and_needs_attention_render_in_compact_hud_and_inspector()
-> Result<(), Box<dyn std::error::Error>> {
    let now = 1_765_003_600;
    let obs_ts = now - 7_200;
    let win = make_quota_window(
        WindowKind::Weekly7d,
        None,
        Ratio::new(0.12)?,
        Some(Ratio::new(0.84)?),
        WindowDuration::WEEKLY_7D,
        Some(obs_ts),
        None,
        None,
    )
    .with_resets_at(Some(now + 90_000));
    let snap = build_dashboard(
        now,
        vec![ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: label("Claude Pro"),
            short_code: label("Claude"),
            account_label: None,
            account_active: None,
            source_health: SourceHealth::WebSession,
            detected_path: Some("/h/.claude".to_owned()),
            state: ProviderState::Active {
                plan_label: label("Claude Pro"),
                windows: vec![win],
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: Some(pace_core::RefreshAttempt {
                kind: pace_core::RefreshAttemptKind::NeedsAttention,
                attempted_at_unix_secs: now - 300,
                detail: Some(label("Session expired — click Reconnect")),
                retry_after_unix_secs: None,
            }),
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        }],
    );

    let mut hud_state = TuiState::default();
    let mut hud_term = Terminal::new(TestBackend::new(98, 14))?;
    hud_term.draw(|frame| render_dashboard_at(frame, &snap, &mut hud_state, now))?;
    let hud_rendered = buffer_to_string(&hud_term);
    assert!(hud_rendered.contains("attention: Claude"), "{hud_rendered}");
    assert!(hud_rendered.contains("! Claude Pro"), "{hud_rendered}");
    assert!(
        hud_rendered.contains("obs 2h 00m ago · needs-attention"),
        "{hud_rendered}"
    );
    assert!(
        hud_rendered.contains("Session expired — click Reconnect"),
        "{hud_rendered}"
    );

    let mut insp_state = TuiState::default();
    insp_state.toggle_mode();
    let mut insp_term = Terminal::new(TestBackend::new(98, 14))?;
    insp_term.draw(|frame| render_dashboard_at(frame, &snap, &mut insp_state, now))?;
    let insp_rendered = buffer_to_string(&insp_term);
    assert!(
        insp_rendered.contains("attempt — needs-attention: Session expired — click Reconnect"),
        "{insp_rendered}"
    );
    Ok(())
}

#[test]
fn auth_expired_unconfigured_header_and_footer_show_attention_not_idle()
-> Result<(), Box<dyn std::error::Error>> {
    let now = 1_765_003_600;
    let snap = build_dashboard(
        now,
        vec![ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: label("Claude Pro"),
            short_code: label("Claude"),
            account_label: None,
            account_active: None,
            source_health: SourceHealth::DetectedNoApi,
            detected_path: Some("/h/.claude".to_owned()),
            state: ProviderState::Unconfigured {
                hint: label("OAuth token expired"),
            },
            last_attempt: Some(pace_core::RefreshAttempt {
                kind: pace_core::RefreshAttemptKind::AuthExpired,
                attempted_at_unix_secs: now - 60,
                detail: Some(label("Claude OAuth token expired")),
                retry_after_unix_secs: None,
            }),
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        }],
    );
    let mut hud_state = TuiState::default();
    let mut hud_term = Terminal::new(TestBackend::new(98, 12))?;
    hud_term.draw(|frame| render_dashboard_at(frame, &snap, &mut hud_state, now))?;
    let rendered = buffer_to_string(&hud_term);
    assert!(rendered.contains("! 1 needs attention"), "{rendered}");
    assert!(rendered.contains("! Claude Pro"), "{rendered}");
    assert!(rendered.contains("attention: Claude"), "{rendered}");
    assert!(!rendered.contains("idle: Claude"), "{rendered}");
    Ok(())
}

#[test]
fn mixed_auth_expired_and_degraded_header_omits_idle_and_shows_both() -> Result<(), Box<dyn Error>>
{
    let now = 1_765_003_600;
    let snap = build_dashboard(
        now,
        vec![
            ProviderSnapshot {
                id: ProviderId::ClaudePro,
                display_name: label("Claude Pro"),
                short_code: label("Claude"),
                account_label: None,
                account_active: None,
                source_health: SourceHealth::DetectedNoApi,
                detected_path: Some("/h/.claude".to_owned()),
                state: ProviderState::Unconfigured {
                    hint: label("OAuth token expired"),
                },
                last_attempt: Some(pace_core::RefreshAttempt {
                    kind: pace_core::RefreshAttemptKind::AuthExpired,
                    attempted_at_unix_secs: now - 60,
                    detail: Some(label("Claude OAuth token expired")),
                    retry_after_unix_secs: None,
                }),
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            },
            ProviderSnapshot {
                id: ProviderId::GrokUltra,
                display_name: label("Grok Ultra"),
                short_code: label("Grok"),
                account_label: None,
                account_active: None,
                source_health: SourceHealth::LiveLocal,
                detected_path: Some("/h/.grok".to_owned()),
                state: ProviderState::Degraded {
                    reason: label("`grok usage --json` exited with status 1"),
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            },
        ],
    );
    let mut hud_state = TuiState::default();
    let mut hud_term = Terminal::new(TestBackend::new(98, 12))?;
    hud_term.draw(|frame| render_dashboard_at(frame, &snap, &mut hud_state, now))?;
    let rendered = buffer_to_string(&hud_term);
    assert!(rendered.contains("! 1 degraded"), "{rendered}");
    assert!(rendered.contains("! 1 needs attention"), "{rendered}");
    assert!(!rendered.contains("idle"), "{rendered}");
    assert!(
        rendered.contains("degraded: Grok · attention: Claude"),
        "{rendered}"
    );
    Ok(())
}

#[test]
fn degraded_disconnect_incomplete_prioritizes_cleanup_warning_in_compact_hud()
-> Result<(), Box<dyn Error>> {
    let now = 1_765_003_600;
    let snap = build_dashboard(
        now,
        vec![ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: label("Claude Pro"),
            short_code: label("Claude"),
            account_label: None,
            account_active: None,
            source_health: SourceHealth::WebSession,
            detected_path: Some("/h/.claude".to_owned()),
            state: ProviderState::Degraded {
                reason: label("Web telemetry is stale (>24h) — sign in again"),
            },
            last_attempt: Some(pace_core::RefreshAttempt {
                kind: pace_core::RefreshAttemptKind::DisconnectIncomplete,
                attempted_at_unix_secs: now - 60,
                detail: Some(label(
                    "Session cleanup incomplete — click Disconnect to retry",
                )),
                retry_after_unix_secs: None,
            }),
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        }],
    );
    let mut hud_state = TuiState::default();
    let mut hud_term = Terminal::new(TestBackend::new(98, 12))?;
    hud_term.draw(|frame| render_dashboard_at(frame, &snap, &mut hud_state, now))?;
    let rendered = buffer_to_string(&hud_term);
    assert!(rendered.contains("disconnect-incomplete"), "{rendered}");
    assert!(
        rendered.contains("Session cleanup incomplete — click Disconnect to retry"),
        "{rendered}"
    );
    assert!(!rendered.contains("sign in again"), "{rendered}");

    let mut insp_state = TuiState::default();
    insp_state.toggle_mode();
    let mut insp_term = Terminal::new(TestBackend::new(98, 12))?;
    insp_term.draw(|frame| render_dashboard_at(frame, &snap, &mut insp_state, now))?;
    let insp_rendered = buffer_to_string(&insp_term);
    assert!(
        insp_rendered.contains("disconnect-incomplete"),
        "{insp_rendered}"
    );
    assert!(
        insp_rendered.contains("Session cleanup incomplete — click Disconnect to retry"),
        "{insp_rendered}"
    );
    assert!(!insp_rendered.contains("sign in again"), "{insp_rendered}");

    let unconf_snap = build_dashboard(
        now,
        vec![ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: label("Claude Pro"),
            short_code: label("Claude"),
            account_label: None,
            account_active: None,
            source_health: SourceHealth::DetectedNoApi,
            detected_path: Some("/h/.claude".to_owned()),
            state: ProviderState::Unconfigured {
                hint: label(
                    "Claude Code detected (~/.claude); sign in via `claude` CLI or Settings",
                ),
            },
            last_attempt: Some(pace_core::RefreshAttempt {
                kind: pace_core::RefreshAttemptKind::DisconnectIncomplete,
                attempted_at_unix_secs: now - 60,
                detail: Some(label(
                    "Session cleanup incomplete — click Disconnect to retry",
                )),
                retry_after_unix_secs: None,
            }),
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        }],
    );
    let mut unconf_state = TuiState::default();
    unconf_state.toggle_mode();
    let mut unconf_term = Terminal::new(TestBackend::new(98, 12))?;
    unconf_term.draw(|frame| render_dashboard_at(frame, &unconf_snap, &mut unconf_state, now))?;
    let unconf_rendered = buffer_to_string(&unconf_term);
    assert!(
        unconf_rendered.contains("disconnect-incomplete"),
        "{unconf_rendered}"
    );
    assert!(
        unconf_rendered.contains("Session cleanup incomplete — click Disconnect to retry"),
        "{unconf_rendered}"
    );
    assert!(
        !unconf_rendered.contains("sign in via"),
        "{unconf_rendered}"
    );
    Ok(())
}

#[test]
fn spend_mode_renders_kpis_daily_bars_and_breakdowns() -> Result<(), Box<dyn Error>> {
    let snapshot = sample_snapshot();
    let entries = vec![
        SpendRollupEntry {
            date: "2025-12-06".to_owned(),
            provider: ProviderId::ClaudePro,
            model: label("claude-sonnet-4-6"),
            project: label("pace"),
            tokens: TokenCounts {
                input: 1_000_000,
                output: 200_000,
                cache_read: 5_000_000,
                cache_write: 0,
                reasoning: 0,
            },
            cache_write_1h_tokens: 0,
            reported_cost_microusd: None,
            reported_cost_exact: None,
            estimated_date: false,
        },
        SpendRollupEntry {
            date: "2025-12-05".to_owned(),
            provider: ProviderId::ChatGptPlus,
            model: label("gpt-5.4"),
            project: label("pace"),
            tokens: TokenCounts {
                input: 500_000,
                output: 100_000,
                cache_read: 1_000_000,
                cache_write: 0,
                reasoning: 50_000,
            },
            cache_write_1h_tokens: 0,
            reported_cost_microusd: None,
            reported_cost_exact: None,
            estimated_date: false,
        },
    ];
    let spend = build_spend_snapshot(1_765_000_000, 0, 14, &entries);
    let mut state = TuiState {
        mode: UiMode::Spend,
        spend_refreshing: true,
        ..TuiState::default()
    };
    let mut term = Terminal::new(TestBackend::new(98, 22))?;
    // While quota refresh is already idle, an in-flight spend worker still shows scanning state.
    term.draw(|frame| render_dashboard_with_spend(frame, &snapshot, None, &mut state))?;
    let loading = buffer_to_string(&term);
    assert!(
        loading.contains("syncing…"),
        "missing spend syncing tag:\n{loading}"
    );
    assert!(
        loading.contains("Scanning local session logs"),
        "missing spend scanning status:\n{loading}"
    );

    state.spend_refreshing = false;
    term.draw(|frame| render_dashboard_with_spend(frame, &snapshot, None, &mut state))?;
    let unloaded = buffer_to_string(&term);
    assert!(
        unloaded.contains("No local token spend telemetry loaded yet."),
        "missing unloaded spend status:\n{unloaded}"
    );

    term.draw(|frame| render_dashboard_with_spend(frame, &snapshot, Some(&spend), &mut state))?;
    let rendered = buffer_to_string(&term);
    assert!(
        rendered.contains("[SPEND]"),
        "missing SPEND tag:\n{rendered}"
    );
    assert!(rendered.contains("Today"), "missing Today KPI:\n{rendered}");
    assert!(
        rendered.contains("By Provider"),
        "missing provider breakdown:\n{rendered}"
    );
    assert!(
        rendered.contains("Claude"),
        "missing Claude row:\n{rendered}"
    );
    assert!(
        rendered.contains("claude-sonnet-4-6 (Claude)"),
        "missing labeled model row:\n{rendered}"
    );
    assert!(
        rendered.contains("[s] Quotas"),
        "missing footer spend toggle:\n{rendered}"
    );

    // Narrow 40-column terminal keeps Today, 7d, period cost, and provider USD/tokens legible.
    let mut narrow_term = Terminal::new(TestBackend::new(40, 20))?;
    narrow_term
        .draw(|frame| render_dashboard_with_spend(frame, &snapshot, Some(&spend), &mut state))?;
    let narrow = buffer_to_string(&narrow_term);
    for needle in ["Today ", "7d ", "14d ", "Claude", "tok"] {
        assert!(
            narrow.contains(needle),
            "narrow missing {needle}:\n{narrow}"
        );
    }
    assert!(
        !narrow.contains("saved $"),
        "no counterfactual savings:\n{narrow}"
    );
    Ok(())
}

#[test]
fn spend_mode_wraps_large_kpis_at_76_columns_without_truncation() -> Result<(), Box<dyn Error>> {
    let snapshot = sample_snapshot();
    let mut state = TuiState {
        mode: UiMode::Spend,
        ..TuiState::default()
    };
    let large_entries = vec![SpendRollupEntry {
        date: "2025-12-06".to_owned(),
        provider: ProviderId::ClaudePro,
        model: label("claude-sonnet-4-6"),
        project: label("pace"),
        tokens: TokenCounts {
            input: 800_000_000,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            reasoning: 0,
        },
        cache_write_1h_tokens: 0,
        reported_cost_microusd: None,
        reported_cost_exact: None,
        estimated_date: false,
    }];
    let large_spend = build_spend_snapshot(1_765_000_000, 0, 30, &large_entries);
    let mut term_76 = Terminal::new(TestBackend::new(76, 20))?;
    term_76.draw(|frame| {
        render_dashboard_with_spend(frame, &snapshot, Some(&large_spend), &mut state);
    })?;
    let rendered_76 = buffer_to_string(&term_76);
    assert!(
        rendered_76.contains("30d 800M (est. $2,400)"),
        "expected untruncated 30d 800M (est. $2,400) KPI at 76 cols:\n{rendered_76}"
    );

    let partial_spend = pace_core::build_spend_snapshot_with_coverage(
        1_765_000_000,
        0,
        30,
        &[SpendRollupEntry {
            estimated_date: true,
            ..large_entries[0].clone()
        }],
        &[ProviderId::ClaudePro],
    );
    let mut term_partial = Terminal::new(TestBackend::new(98, 22))?;
    term_partial.draw(|frame| {
        render_dashboard_with_spend(frame, &snapshot, Some(&partial_spend), &mut state);
    })?;
    let rendered_partial = buffer_to_string(&term_partial);
    assert!(
        rendered_partial.contains("[partial]"),
        "expected [partial] tag in spend KPI:\n{rendered_partial}"
    );
    assert!(
        rendered_partial.contains("step-weighted"),
        "expected step-weighted qualifier in spend note:\n{rendered_partial}"
    );

    // Empty spend snapshot with a failed provider probe still surfaces partial coverage in TUI.
    let empty_partial = pace_core::build_spend_snapshot_with_coverage(
        1_765_000_000,
        0,
        30,
        &[],
        &[ProviderId::OpenCodeGo],
    );
    let mut term_empty_partial = Terminal::new(TestBackend::new(80, 16))?;
    term_empty_partial.draw(|frame| {
        render_dashboard_with_spend(frame, &snapshot, Some(&empty_partial), &mut state);
    })?;
    let rendered_empty_partial = buffer_to_string(&term_empty_partial);
    assert!(
        rendered_empty_partial.contains("Partial coverage"),
        "expected partial coverage notice on empty spend screen:\n{rendered_empty_partial}"
    );
    Ok(())
}

#[test]
fn spend_mode_handles_narrow_32_40_columns_and_empty_1d_window() -> Result<(), Box<dyn Error>> {
    let snapshot = sample_snapshot();
    let mut state = TuiState {
        mode: UiMode::Spend,
        ..TuiState::default()
    };

    // Narrow 32-col and 40-col terminals keep model readings and today's daily block visible.
    let narrow_entries = vec![SpendRollupEntry {
        date: "2025-12-06".to_owned(),
        provider: ProviderId::ClaudePro,
        model: label("claude-sonnet-4-6-20250929"),
        project: label("pace"),
        tokens: TokenCounts {
            input: 1_000_000,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            reasoning: 0,
        },
        cache_write_1h_tokens: 0,
        reported_cost_microusd: None,
        reported_cost_exact: None,
        estimated_date: false,
    }];
    let narrow_spend = build_spend_snapshot(1_765_000_000, 0, 30, &narrow_entries);
    for width in [32_u16, 40_u16] {
        let mut narrow_term = Terminal::new(TestBackend::new(width, 24))?;
        narrow_term.draw(|frame| {
            render_dashboard_with_spend(frame, &snapshot, Some(&narrow_spend), &mut state);
        })?;
        let rendered = buffer_to_string(&narrow_term);
        assert!(
            rendered.contains("1.0M · est. $3.00"),
            "expected unclipped token-first reading at {width} cols:\n{rendered}"
        );
        assert!(
            rendered.contains('█'),
            "expected today's daily block at {width} cols:\n{rendered}"
        );
    }

    // 32-col $30/10M wraps weekly spend cleanly, and empty 1d unpriced 7d shows 7d token count.
    let large_today = vec![SpendRollupEntry {
        date: "2025-12-06".to_owned(),
        provider: ProviderId::ClaudePro,
        model: label("claude-sonnet-4-6"),
        project: label("pace"),
        tokens: TokenCounts {
            input: 10_000_000,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            reasoning: 0,
        },
        cache_write_1h_tokens: 0,
        reported_cost_microusd: None,
        reported_cost_exact: None,
        estimated_date: false,
    }];
    let large_today_snap = build_spend_snapshot(1_765_000_000, 0, 30, &large_today);
    let mut wide_kpi_term = Terminal::new(TestBackend::new(32, 24))?;
    wide_kpi_term.draw(|frame| {
        render_dashboard_with_spend(frame, &snapshot, Some(&large_today_snap), &mut state);
    })?;
    let r32 = buffer_to_string(&wide_kpi_term);
    assert!(
        r32.contains("7d 10.0M (est. $30.00)"),
        "expected untruncated 7d KPI at 32 cols:\n{r32}"
    );

    let yday_unpriced = vec![SpendRollupEntry {
        date: "2025-12-05".to_owned(),
        provider: ProviderId::ClaudePro,
        model: label("local-custom-7b"),
        project: label("pace"),
        tokens: TokenCounts {
            input: 1_000_000,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            reasoning: 0,
        },
        cache_write_1h_tokens: 0,
        reported_cost_microusd: None,
        reported_cost_exact: None,
        estimated_date: false,
    }];
    let yday_snap = build_spend_snapshot(1_765_000_000, 0, 1, &yday_unpriced);
    let mut empty_window_term = Terminal::new(TestBackend::new(40, 20))?;
    empty_window_term.draw(|frame| {
        render_dashboard_with_spend(frame, &snapshot, Some(&yday_snap), &mut state);
    })?;
    let r1d = buffer_to_string(&empty_window_term);
    assert!(
        r1d.contains("7d 1.0M (unpriced)"),
        "expected populated 7d tokens when 1d window is empty:\n{r1d}"
    );
    Ok(())
}

#[test]
fn spend_mode_wraps_pricing_note_and_keeps_unpriced_marker_at_60_cols() -> Result<(), Box<dyn Error>>
{
    let snapshot = sample_snapshot();
    let mut state = TuiState {
        mode: UiMode::Spend,
        ..TuiState::default()
    };
    let yday_unpriced = vec![SpendRollupEntry {
        date: "2025-12-05".to_owned(),
        provider: ProviderId::ClaudePro,
        model: label("local-custom-7b"),
        project: label("pace"),
        tokens: TokenCounts {
            input: 1_000_000,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            reasoning: 0,
        },
        cache_write_1h_tokens: 0,
        reported_cost_microusd: None,
        reported_cost_exact: None,
        estimated_date: false,
    }];
    let yday_snap = build_spend_snapshot(1_765_000_000, 0, 1, &yday_unpriced);
    let yday_30d = build_spend_snapshot(1_765_000_000, 0, 30, &yday_unpriced);

    // 32-col and 60-col terminals wrap the full unpriced-model pricing note instead of clipping.
    for width in [32_u16, 60_u16] {
        let mut term = Terminal::new(TestBackend::new(width, 24))?;
        term.draw(|frame| {
            render_dashboard_with_spend(frame, &snapshot, Some(&yday_snap), &mut state);
        })?;
        let normalized = buffer_to_string(&term)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            normalized.contains("(some unrecognized models counted at $0)"),
            "expected full wrapped pricing note at {width} cols:\n{}",
            buffer_to_string(&term)
        );
    }

    let mut term_60 = Terminal::new(TestBackend::new(60, 24))?;
    term_60.draw(|frame| {
        render_dashboard_with_spend(frame, &snapshot, Some(&yday_30d), &mut state);
    })?;
    let r60_model = buffer_to_string(&term_60);
    let model = r60_model
        .lines()
        .find(|row| row.contains("local-custom-7b"))
        .ok_or("missing model")?;
    assert_eq!(model.matches("unpriced").count(), 1, "{model}");
    Ok(())
}

#[test]
fn spend_mode_wide_unicode_project_and_model_keep_readings_visible() -> Result<(), Box<dyn Error>> {
    let snapshot = sample_snapshot();
    let mut state = TuiState {
        mode: UiMode::Spend,
        ..TuiState::default()
    };
    for sample in ["漢".repeat(32), "❤️".repeat(32)] {
        let entries = vec![SpendRollupEntry {
            date: "2025-12-06".to_owned(),
            provider: ProviderId::ClaudePro,
            model: label(&format!("claude-sonnet-4-6-{sample}")),
            project: label(&sample),
            tokens: TokenCounts {
                input: 1_000_000,
                output: 0,
                cache_read: 0,
                cache_write: 0,
                reasoning: 0,
            },
            cache_write_1h_tokens: 0,
            reported_cost_microusd: Some(3_000_000),
            reported_cost_exact: None,
            estimated_date: false,
        }];
        let spend = build_spend_snapshot(1_765_000_000, 0, 30, &entries);
        for width in [40_u16, 60_u16] {
            let mut term = Terminal::new(TestBackend::new(width, 28))?;
            term.draw(|frame| {
                render_dashboard_with_spend(frame, &snapshot, Some(&spend), &mut state);
            })?;
            let rendered = buffer_to_string(&term);
            let lines: Vec<&str> = rendered.lines().collect();
            for section in ["Top Models", "Top Projects"] {
                let row = lines
                    .iter()
                    .position(|l| l.contains(section))
                    .and_then(|i| lines.get(i + 1))
                    .copied()
                    .ok_or_else(|| format!("missing row under {section} at {width} cols"))?;
                if section == "Top Models" {
                    assert!(row.contains("… (Claude)"), "{row}");
                }
                assert!(
                    row.contains("$3.00") && row.contains("1.0M"),
                    "expected $3.00 and 1.0M on {section} row at {width} cols for {sample:?}:\n{row}\nfull:\n{rendered}"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn spend_mode_short_window_scopes_unpriced_qualifier_to_7d_not_period() -> Result<(), Box<dyn Error>>
{
    let snapshot = sample_snapshot();
    let mut state = TuiState {
        mode: UiMode::Spend,
        ..TuiState::default()
    };
    let entries = vec![
        SpendRollupEntry {
            date: "2025-12-06".to_owned(),
            provider: ProviderId::ChatGptPlus,
            model: label("gpt-5"),
            project: label("pace"),
            tokens: TokenCounts {
                input: 1_000_000,
                output: 0,
                cache_read: 0,
                cache_write: 0,
                reasoning: 0,
            },
            cache_write_1h_tokens: 0,
            reported_cost_microusd: None,
            reported_cost_exact: None,
            estimated_date: false,
        },
        SpendRollupEntry {
            date: "2025-12-01".to_owned(),
            provider: ProviderId::OpenCodeGo,
            model: label("local-custom-7b"),
            project: label("sandbox"),
            tokens: TokenCounts {
                input: 500_000,
                output: 0,
                cache_read: 0,
                cache_write: 0,
                reasoning: 0,
            },
            cache_write_1h_tokens: 0,
            reported_cost_microusd: None,
            reported_cost_exact: None,
            estimated_date: false,
        },
    ];
    let spend = build_spend_snapshot(1_765_000_000, 0, 3, &entries);
    let mut term = Terminal::new(TestBackend::new(100, 28))?;
    term.draw(|frame| {
        render_dashboard_with_spend(frame, &snapshot, Some(&spend), &mut state);
    })?;
    let rendered = buffer_to_string(&term);
    assert!(rendered.contains("7d 1.5M (est. $1.25+)"), "{rendered}");
    assert!(rendered.contains("3d 1.0M (est. $1.25)"), "{rendered}");
    assert!(!rendered.contains("3d 1.0M (est. $1.25+)"), "{rendered}");
    Ok(())
}

#[test]
fn spend_mode_preserves_provider_partial_marker_at_76_and_80_cols() -> Result<(), Box<dyn Error>> {
    let snapshot = sample_snapshot();
    let mut state = TuiState {
        mode: UiMode::Spend,
        ..TuiState::default()
    };
    let entries = vec![
        SpendRollupEntry {
            date: "2025-12-06".to_owned(),
            provider: ProviderId::OpenCodeGo,
            model: label("gpt-5"),
            project: label("pace"),
            tokens: TokenCounts {
                input: 1_800_000,
                output: 200_000,
                cache_read: 8_200_000,
                cache_write: 0,
                reasoning: 0,
            },
            cache_write_1h_tokens: 0,
            reported_cost_microusd: Some(102_450_000),
            reported_cost_exact: None,
            estimated_date: false,
        },
        SpendRollupEntry {
            date: "2025-12-06".to_owned(),
            provider: ProviderId::GoogleUltra,
            model: label("gemini-2.5-pro"),
            project: label("pace"),
            tokens: TokenCounts {
                input: 500_000,
                output: 100_000,
                cache_read: 4_500_000,
                cache_write: 0,
                reasoning: 0,
            },
            cache_write_1h_tokens: 0,
            reported_cost_microusd: Some(12_340_000),
            reported_cost_exact: None,
            estimated_date: false,
        },
    ];
    let spend = pace_core::build_spend_snapshot_with_coverage(
        1_765_000_000,
        0,
        30,
        &entries,
        &[ProviderId::OpenCodeGo, ProviderId::GoogleUltra],
    );
    for width in [76_u16, 80_u16] {
        let mut term = Terminal::new(TestBackend::new(width, 28))?;
        term.draw(|frame| {
            render_dashboard_with_spend(frame, &snapshot, Some(&spend), &mut state);
        })?;
        let rendered = buffer_to_string(&term);
        let oc_line = rendered
            .lines()
            .find(|l| l.contains("OpenCode"))
            .ok_or_else(|| format!("missing OpenCode row at {width} cols:\n{rendered}"))?;
        assert!(
            oc_line.contains("[partial]"),
            "OpenCode [partial] clipped at {width} cols:\n{oc_line}"
        );
        let google_line = rendered
            .lines()
            .find(|l| l.contains("Google AI"))
            .ok_or_else(|| format!("missing Google AI row at {width} cols:\n{rendered}"))?;
        assert!(
            google_line.contains("[partial]"),
            "Google AI [partial] clipped at {width} cols:\n{google_line}"
        );
    }
    Ok(())
}

#[test]
fn tui_renders_github_copilot_quota_and_spend() -> Result<(), Box<dyn std::error::Error>> {
    let copilot = ProviderSnapshot {
        id: ProviderId::GitHubCopilot,
        display_name: label("GitHub Copilot"),
        short_code: label("Copilot"),
        account_label: None,
        account_active: None,
        source_health: SourceHealth::LiveLocal,
        detected_path: Some("/home/demo/.copilot".to_owned()),
        state: ProviderState::Active {
            plan_label: label("Copilot Student"),
            windows: vec![make_quota_window(
                WindowKind::Monthly,
                Some(label("Premium")),
                Ratio::new(0.40)?,
                Some(Ratio::new(0.75)?),
                WindowDuration::new(31 * 86_400)?,
                Some(1_798_048_800),
                None,
                None,
            )],
            sparkline: Vec::new(),
            allowance_history: Vec::new(),
            top_attribution: None,
        },
        last_attempt: None,
        reset_tokens: None,
        quota_model: None,
        credit_balances: Vec::new(),
    };
    let snapshot = build_dashboard(1_798_048_800, vec![copilot]);
    let mut state = TuiState::default();
    let mut term = Terminal::new(TestBackend::new(96, 20))?;
    term.draw(|frame| {
        render_dashboard(frame, &snapshot, &mut state);
    })?;
    let rendered = buffer_to_string(&term);
    assert!(rendered.contains("Copilot 31d·Premium 40%"), "{rendered}");
    assert!(rendered.contains("Copilot Student"), "{rendered}");
    assert!(rendered.contains("  31d·Premium "), "{rendered}");

    state.mode = UiMode::Inspector;
    term.draw(|frame| {
        render_dashboard(frame, &snapshot, &mut state);
    })?;
    let inspector = buffer_to_string(&term);
    assert!(inspector.contains("GitHub Copilot"), "{inspector}");
    assert!(inspector.contains("/home/demo/.copilot"), "{inspector}");

    let spend = build_spend_snapshot(
        1_798_048_800,
        0,
        7,
        &[SpendRollupEntry {
            date: "2026-12-23".to_owned(),
            provider: ProviderId::GitHubCopilot,
            model: label("gpt-6.2-sol"),
            project: label("pace"),
            tokens: TokenCounts {
                input: 4_000,
                output: 500,
                cache_read: 1_000,
                cache_write: 0,
                reasoning: 0,
            },
            cache_write_1h_tokens: 0,
            reported_cost_microusd: None,
            reported_cost_exact: None,
            estimated_date: false,
        }],
    );
    state.mode = UiMode::Spend;
    term.draw(|frame| {
        render_dashboard_with_spend(frame, &snapshot, Some(&spend), &mut state);
    })?;
    let spend_rendered = buffer_to_string(&term);
    assert!(
        spend_rendered.contains("GitHub Copilot"),
        "{spend_rendered}"
    );
    Ok(())
}

#[test]
fn tui_renders_reset_tokens_and_hides_expired() -> Result<(), Box<dyn std::error::Error>> {
    let now = 1_798_048_800_u64;
    let mk_active = |id: ProviderId, name, short, plan, used, path: &str, reset_tokens| {
        Ok::<_, Box<dyn std::error::Error>>(ProviderSnapshot {
            id,
            display_name: label(name),
            short_code: label(short),
            account_label: None,
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: Some(path.to_owned()),
            state: ProviderState::Active {
                plan_label: label(plan),
                windows: vec![make_quota_window(
                    WindowKind::Rolling5h,
                    None,
                    Ratio::new(used)?,
                    Some(Ratio::new(0.5)?),
                    WindowDuration::ROLLING_5H,
                    Some(now),
                    None,
                    None,
                )],
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: Some(reset_tokens),
            quota_model: None,
            credit_balances: Vec::new(),
        })
    };
    let claude = mk_active(
        ProviderId::ClaudePro,
        "Claude Pro",
        "Claude",
        "Claude Pro",
        0.25,
        "/home/demo/.claude",
        pace_core::ResetTokensSummary {
            available_count: 1,
            usable_now: true,
            requires_limit: false,
            earliest_expires_at_unix_secs: Some(now + 2 * 86_400),
            scope_label: Some(label("5h & 7d")),
            redeem_hint: Some(label("Redeem in Claude Settings -> Usage")),
        },
    )?;
    let codex = mk_active(
        ProviderId::ChatGptPlus,
        "ChatGPT Plus",
        "Codex",
        "ChatGPT Pro",
        0.30,
        "/home/demo/.codex",
        pace_core::ResetTokensSummary {
            available_count: 2,
            usable_now: false,
            requires_limit: true,
            earliest_expires_at_unix_secs: Some(now - 10),
            scope_label: Some(label("Codex limits")),
            redeem_hint: Some(label("Redeem in ChatGPT Settings")),
        },
    )?;
    let snapshot = build_dashboard(now, vec![claude, codex]);
    let mut state = TuiState::default();
    let mut term = Terminal::new(TestBackend::new(96, 24))?;
    term.draw(|frame| {
        render_dashboard(frame, &snapshot, &mut state);
    })?;
    let hud = buffer_to_string(&term);
    assert!(
        hud.contains("1 reset available · 5h & 7d · exp 2d"),
        "{hud}"
    );
    assert!(!hud.contains("2 resets banked"), "{hud}");

    state.mode = UiMode::Inspector;
    term.draw(|frame| {
        render_dashboard(frame, &snapshot, &mut state);
    })?;
    let inspector = buffer_to_string(&term);
    assert!(
        inspector.contains("1 reset available · 5h & 7d · exp 2d"),
        "{inspector}"
    );
    assert!(
        inspector.contains("Redeem in Claude Settings -> Usage"),
        "{inspector}"
    );
    assert!(
        !inspector.contains("Redeem in ChatGPT Settings"),
        "{inspector}"
    );
    Ok(())
}

#[test]
fn spend_summary_keeps_cache_and_rate_at_title_width_boundary() -> Result<(), Box<dyn Error>> {
    let snapshot = sample_snapshot();
    let today = SpendRollupEntry {
        date: "2025-12-06".to_owned(),
        provider: ProviderId::ClaudePro,
        model: label("claude-sonnet-4-6"),
        project: label("pace"),
        tokens: TokenCounts {
            input: 64_000,
            cache_read: 336_000,
            ..TokenCounts::default()
        },
        cache_write_1h_tokens: 0,
        reported_cost_microusd: Some(400_000),
        reported_cost_exact: None,
        estimated_date: false,
    };
    let yesterday = SpendRollupEntry {
        date: "2025-12-05".to_owned(),
        tokens: TokenCounts {
            output: 750_000,
            ..TokenCounts::default()
        },
        reported_cost_microusd: Some(11_250_000),
        ..today.clone()
    };
    let entries = [today, yesterday];
    let reading = "cache 84% hit · 34.6K tok/min";
    for (days, count, first_wide) in [(7, 1, 81), (30, 2, 109), (90, 2, 109)] {
        let spend = build_spend_snapshot(1_765_000_000, 0, days, &entries[..count])
            .with_recent_tokens_per_min(Some(34_600));
        for width in [first_wide - 1, first_wide] {
            let mut term = Terminal::new(TestBackend::new(width, 24))?;
            let mut state = TuiState {
                mode: UiMode::Spend,
                ..TuiState::default()
            };
            term.draw(|frame| {
                render_dashboard_with_spend(frame, &snapshot, Some(&spend), &mut state);
            })?;
            let screen = buffer_to_string(&term);
            assert!(
                !screen.contains("…/min"),
                "{days}d at {width} cols:\n{screen}"
            );
            let row = screen
                .lines()
                .find(|line| line.contains(reading))
                .ok_or_else(|| format!("missing {reading} at {width} cols:\n{screen}"))?;
            assert_eq!(row.contains("Today"), width == first_wide, "{screen}");
        }
    }
    Ok(())
}

#[test]
fn spend_mode_renders_token_split_reasoning_active_rate_and_period_hint()
-> Result<(), Box<dyn Error>> {
    let snapshot = sample_snapshot();
    let entries = vec![SpendRollupEntry {
        date: "2025-12-06".to_owned(),
        provider: ProviderId::ChatGptPlus,
        model: label("gpt-5.4"),
        project: label("pace"),
        tokens: TokenCounts {
            input: 1_400_000,
            output: 310_000,
            cache_read: 16_200_000,
            cache_write: 420_000,
            reasoning: 80_000,
        },
        cache_write_1h_tokens: 0,
        reported_cost_microusd: None,
        reported_cost_exact: None,
        estimated_date: false,
    }];
    let active_spend = build_spend_snapshot(1_765_000_000, 0, 30, &entries)
        .with_recent_tokens_per_min(Some(14_200));
    let mut state = TuiState {
        mode: UiMode::Spend,
        ..TuiState::default()
    };

    let mut term = Terminal::new(TestBackend::new(108, 22))?;
    term.draw(|frame| {
        render_dashboard_with_spend(frame, &snapshot, Some(&active_spend), &mut state);
    })?;
    let wide = buffer_to_string(&term);
    assert!(
        wide.contains("14.2K tok/min"),
        "missing active rate:\n{wide}"
    );
    assert!(
        wide.contains("in 1.4M · out 310K · cache read 16.2M · cache write 420K · reasoning 80.0K"),
        "missing token split with reasoning:\n{wide}"
    );
    assert!(wide.contains("[w] Period"), "missing period hint:\n{wide}");

    // Narrow 40-col terminal splits token categories cleanly without dropping reasoning or active rate.
    let mut narrow = Terminal::new(TestBackend::new(40, 22))?;
    narrow.draw(|frame| {
        render_dashboard_with_spend(frame, &snapshot, Some(&active_spend), &mut state);
    })?;
    let narrow_text = buffer_to_string(&narrow);
    for needle in [
        "14.2K tok/min",
        "in 1.4M",
        "out 310K",
        "cache read 16.2M",
        "reasoning 80.0K",
    ] {
        assert!(
            narrow_text.contains(needle),
            "narrow missing {needle}:\n{narrow_text}"
        );
    }

    // Idle spend with zero reasoning omits both `tok/min` and `reasoning`.
    let idle_entries = vec![SpendRollupEntry {
        date: "2025-12-06".to_owned(),
        provider: ProviderId::ClaudePro,
        model: label("claude-sonnet-4-6"),
        project: label("pace"),
        tokens: TokenCounts {
            input: 500_000,
            output: 100_000,
            cache_read: 2_000_000,
            cache_write: 50_000,
            reasoning: 0,
        },
        cache_write_1h_tokens: 0,
        reported_cost_microusd: None,
        reported_cost_exact: None,
        estimated_date: false,
    }];
    let idle_spend = build_spend_snapshot(1_765_000_000, 0, 7, &idle_entries);
    term.draw(|frame| {
        render_dashboard_with_spend(frame, &snapshot, Some(&idle_spend), &mut state);
    })?;
    let idle_text = buffer_to_string(&term);
    assert!(
        !idle_text.contains("tok/min"),
        "idle must hide rate:\n{idle_text}"
    );
    assert!(
        !idle_text.contains("reasoning"),
        "zero reasoning must be omitted:\n{idle_text}"
    );
    assert!(
        idle_text.contains("in 500K · out 100K · cache read 2.0M · cache write 50.0K"),
        "missing idle token split:\n{idle_text}"
    );
    Ok(())
}

fn make_claude_acct_fixture(
    acct: &str,
    plan: &str,
    active: bool,
    health: SourceHealth,
    used: f64,
    elapsed: f64,
    sample: u8,
) -> ProviderSnapshot {
    ProviderSnapshot {
        id: ProviderId::ClaudePro,
        display_name: label("Claude Pro"),
        short_code: label("Claude"),
        account_label: Some(label(acct)),
        account_active: Some(active),
        source_health: health,
        detected_path: active.then(|| "/home/demo/.claude".to_owned()),
        state: ProviderState::Active {
            plan_label: label(plan),
            windows: vec![make_quota_window(
                WindowKind::Rolling5h,
                None,
                ratio(used),
                Some(ratio(elapsed)),
                WindowDuration::ROLLING_5H,
                Some(1_765_000_000),
                None,
                None,
            )],
            sparkline: vec![sample],
            allowance_history: Vec::new(),
            top_attribution: None,
        },
        last_attempt: None,
        reset_tokens: None,
        quota_model: None,
        credit_balances: Vec::new(),
    }
}

#[test]
fn tui_multi_account_focus_warning_and_sync_selection_anchor_exact_sibling()
-> Result<(), Box<dyn Error>> {
    let now = 1_765_000_000_u64;
    let personal = make_claude_acct_fixture(
        "Personal",
        "Claude Pro",
        false,
        SourceHealth::LiveLocal,
        0.20,
        0.50,
        20,
    );
    let work = make_claude_acct_fixture(
        "Work",
        "Claude Team",
        true,
        SourceHealth::SnapshotCache,
        0.95,
        0.40,
        95,
    );
    let snap = build_dashboard(now, vec![personal.clone(), work.clone()]);
    let expected_obs = snap
        .bottleneck
        .as_ref()
        .and_then(|b| b.observation_id.as_ref())
        .ok_or("missing obs id")?
        .as_str()
        .to_owned();

    let mut state = TuiState::default();
    assert!(state.focus_warning(&snap));
    assert_eq!(
        state.selected, 1,
        "expected secondary Work sibling selected"
    );
    assert_eq!(
        state.selected_provider,
        Some((ProviderId::ClaudePro, Some(label("Work"))))
    );

    let mut hud_state = TuiState::default();
    let mut hud_term = Terminal::new(TestBackend::new(98, 24))?;
    hud_term.draw(|frame| render_dashboard(frame, &snap, &mut hud_state))?;
    let hud_rendered = buffer_to_string(&hud_term);
    assert!(
        hud_rendered
            .lines()
            .next()
            .is_some_and(|line| line.contains("Claude (Work)")),
        "{hud_rendered}"
    );
    assert!(
        hud_rendered.contains("Claude Pro (Personal)")
            && hud_rendered.contains("Claude Team (Work)"),
        "expected disambiguated multi-account Compact HUD titles:\n{hud_rendered}"
    );

    let mut term = Terminal::new(TestBackend::new(98, 24))?;
    term.draw(|frame| render_dashboard(frame, &snap, &mut state))?;
    let rendered = buffer_to_string(&term);
    assert!(
        rendered.contains("Claude Pro (Personal)")
            && rendered.contains("Claude Pro (Work)")
            && rendered.contains("Claude Team"),
        "expected disambiguated multi-account Inspector titles:\n{rendered}"
    );
    assert!(
        rendered.contains(&expected_obs) && rendered.contains("acct Work"),
        "expected Work sibling observation highlighted:\n{rendered}"
    );
    assert!(
        rendered.contains("▸  5h"),
        "expected focused window marker on Work sibling:\n{rendered}"
    );

    // Reordering siblings on background refresh keeps Work selected instead of snapping to Personal.
    let reordered = vec![work, personal];
    state.sync_selection(&reordered);
    assert_eq!(state.selected, 0);
    assert_eq!(
        state.selected_provider,
        Some((ProviderId::ClaudePro, Some(label("Work"))))
    );
    Ok(())
}

fn assert_all_cells_color_reset(terminal: &Terminal<TestBackend>, label: &str) {
    let buf = terminal.backend().buffer();
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            if let Some(cell) = buf.cell((x, y)) {
                assert_eq!(
                    cell.fg,
                    Color::Reset,
                    "{label}: cell ({x},{y}) symbol={:?} had non-Reset fg {:?}",
                    cell.symbol(),
                    cell.fg
                );
                assert_eq!(
                    cell.bg,
                    Color::Reset,
                    "{label}: cell ({x},{y}) symbol={:?} had non-Reset bg {:?}",
                    cell.symbol(),
                    cell.bg
                );
            }
        }
    }
}

fn rich_anomaly_snapshot(now: u64) -> pace_core::DashboardSnapshot {
    let providers = vec![
        ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: label("Claude Pro"),
            short_code: label("Claude"),
            account_label: Some(label("Personal")),
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: Some("/home/demo/.claude".to_owned()),
            state: ProviderState::Active {
                plan_label: label("Claude Pro"),
                windows: vec![
                    make_quota_window(
                        WindowKind::Rolling5h,
                        None,
                        ratio(1.0),
                        Some(ratio(0.45)),
                        WindowDuration::ROLLING_5H,
                        Some(now),
                        None,
                        None,
                    ),
                    make_quota_window(
                        WindowKind::Weekly7d,
                        None,
                        ratio(0.78),
                        Some(ratio(0.40)),
                        WindowDuration::WEEKLY_7D,
                        Some(now),
                        None,
                        None,
                    ),
                ],
                sparkline: vec![12, 28, 45, 70, 92, 100],
                allowance_history: Vec::new(),
                top_attribution: Some(AttributionSummary {
                    top_project: label("pace"),
                    top_model: label("claude-sonnet-4-6"),
                    cache_hit_ratio: Some(ratio(0.84)),
                }),
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        },
        ProviderSnapshot {
            id: ProviderId::ChatGptPlus,
            display_name: label("ChatGPT Plus"),
            short_code: label("Codex"),
            account_label: None,
            account_active: None,
            source_health: SourceHealth::WebSession,
            detected_path: Some("/home/demo/.codex".to_owned()),
            state: ProviderState::Active {
                plan_label: label("ChatGPT Plus"),
                windows: vec![make_quota_window(
                    WindowKind::Rolling5h,
                    None,
                    ratio(0.30),
                    Some(ratio(0.55)),
                    WindowDuration::ROLLING_5H,
                    Some(now - 7_200),
                    None,
                    None,
                )],
                sparkline: vec![10, 20, 30],
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: Some(pace_core::RefreshAttempt {
                kind: pace_core::RefreshAttemptKind::NeedsAttention,
                attempted_at_unix_secs: now - 120,
                detail: Some(label("Session expired — reconnect")),
                retry_after_unix_secs: None,
            }),
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        },
        ProviderSnapshot {
            id: ProviderId::GrokUltra,
            display_name: label("Grok Ultra"),
            short_code: label("Grok"),
            account_label: None,
            account_active: None,
            source_health: SourceHealth::ParseError,
            detected_path: Some("/home/demo/.grok".to_owned()),
            state: ProviderState::Degraded {
                reason: label("CLI probe timed out"),
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        },
        sample_grok_unconfigured(),
    ];
    build_dashboard(now, providers)
}

#[test]
fn no_color_mode_emits_zero_terminal_colors_in_hud_and_inspector() -> Result<(), Box<dyn Error>> {
    let now = 1_765_003_600;
    let snap = rich_anomaly_snapshot(now);

    // 1. Compact HUD with exhausted, burning-hot, stale/needs-attention, degraded, syncing.
    let mut hud_state = TuiState {
        mode: UiMode::CompactHud,
        refreshing: true,
        color_mode: ColorMode::NoColor,
        ..TuiState::default()
    };
    let mut hud_term = Terminal::new(TestBackend::new(98, 22))?;
    hud_term.draw(|frame| render_dashboard_at(frame, &snap, &mut hud_state, now))?;
    assert_all_cells_color_reset(&hud_term, "compact_hud_no_color");

    let hud_text = buffer_to_string(&hud_term);
    assert!(hud_text.contains("! 1 degraded"), "{hud_text}");
    assert!(hud_text.contains("! 1 attn"), "{hud_text}");
    assert!(hud_text.contains("exhausted x"), "{hud_text}");
    assert!(
        hud_text.contains("out in ~") && hud_text.contains('!'),
        "{hud_text}"
    );
    assert!(hud_text.contains("CLI probe timed out"), "{hud_text}");
    assert!(hud_text.contains("syncing…"), "{hud_text}");

    // Verify non-color hierarchy modifiers remain active (REVERSED, BOLD, DIM).
    let hud_buf = hud_term.backend().buffer();
    assert!(
        hud_buf
            .content()
            .iter()
            .any(|c| c.modifier.contains(Modifier::REVERSED)),
        "expected REVERSED modifier in no-color HUD"
    );
    assert!(
        hud_buf
            .content()
            .iter()
            .any(|c| c.modifier.contains(Modifier::BOLD)),
        "expected BOLD modifier in no-color HUD"
    );
    assert!(
        hud_buf
            .content()
            .iter()
            .any(|c| c.modifier.contains(Modifier::DIM)),
        "expected DIM modifier in no-color HUD"
    );

    // 2. Inspector view with focused warning, sparklines, degraded, and unconfigured rows.
    let mut insp_state = TuiState {
        color_mode: ColorMode::NoColor,
        ..TuiState::default()
    };
    assert!(insp_state.focus_warning(&snap));
    let mut insp_term = Terminal::new(TestBackend::new(98, 28))?;
    insp_term.draw(|frame| render_dashboard_at(frame, &snap, &mut insp_state, now))?;
    assert_all_cells_color_reset(&insp_term, "inspector_no_color");

    let insp_text = buffer_to_string(&insp_term);
    assert!(insp_text.contains("[INSPECTOR]"), "{insp_text}");
    assert!(insp_text.contains("▸  5h"), "{insp_text}");
    assert!(insp_text.contains("trend"), "{insp_text}");
    assert!(
        insp_text.contains("degraded — CLI probe timed out"),
        "{insp_text}"
    );

    // 3. Contrast check: default ColorMode::Color still emits semantic colors.
    let mut colored_state = TuiState {
        mode: UiMode::CompactHud,
        color_mode: ColorMode::Color,
        ..TuiState::default()
    };
    let mut colored_term = Terminal::new(TestBackend::new(98, 22))?;
    colored_term.draw(|frame| render_dashboard_at(frame, &snap, &mut colored_state, now))?;
    let colored_cells = colored_term.backend().buffer().content();
    assert!(
        colored_cells.iter().any(|c| c.fg == Color::Red),
        "expected Color::Red for exhausted window in ColorMode::Color"
    );
    assert!(
        colored_cells.iter().any(|c| c.fg == Color::Yellow),
        "expected Color::Yellow for burning-hot/degraded in ColorMode::Color"
    );

    Ok(())
}

#[test]
fn no_color_mode_emits_zero_terminal_colors_in_spend_and_empty_views() -> Result<(), Box<dyn Error>>
{
    let now = 1_765_003_600;
    let snap = rich_anomaly_snapshot(now);

    // 1. Populated Spend view (with partial coverage + unpriced model warning rows).
    let spend = pace_core::build_spend_snapshot_with_coverage(
        now,
        0,
        30,
        &[SpendRollupEntry {
            date: "2025-12-06".to_owned(),
            provider: ProviderId::ClaudePro,
            model: label("unknown-experimental"),
            project: label("pace"),
            tokens: TokenCounts {
                input: 120_000,
                output: 30_000,
                cache_read: 400_000,
                cache_write: 50_000,
                reasoning: 0,
            },
            cache_write_1h_tokens: 0,
            reported_cost_microusd: None,
            reported_cost_exact: None,
            estimated_date: false,
        }],
        &[ProviderId::OpenCodeGo],
    );
    let mut spend_state = TuiState {
        mode: UiMode::Spend,
        color_mode: ColorMode::NoColor,
        ..TuiState::default()
    };
    let mut spend_term = Terminal::new(TestBackend::new(98, 24))?;
    spend_term
        .draw(|frame| render_dashboard_with_spend(frame, &snap, Some(&spend), &mut spend_state))?;
    assert_all_cells_color_reset(&spend_term, "spend_populated_no_color");
    let spend_text = buffer_to_string(&spend_term);
    assert!(spend_text.contains("[SPEND]"), "{spend_text}");
    assert!(spend_text.contains("[partial]"), "{spend_text}");
    assert!(spend_text.contains("(unpriced)"), "{spend_text}");

    // 2. Empty Spend view with partial coverage `▲` warning banner.
    let empty_partial =
        pace_core::build_spend_snapshot_with_coverage(now, 0, 30, &[], &[ProviderId::OpenCodeGo]);
    let mut empty_spend_term = Terminal::new(TestBackend::new(98, 16))?;
    empty_spend_term.draw(|frame| {
        render_dashboard_with_spend(frame, &snap, Some(&empty_partial), &mut spend_state);
    })?;
    assert_all_cells_color_reset(&empty_spend_term, "spend_empty_partial_no_color");
    assert!(
        buffer_to_string(&empty_spend_term).contains("▲ Partial coverage"),
        "expected ▲ partial coverage marker preserved in no-color Spend view"
    );

    // 3. Loading Spend view & empty HUD views (idle + probing).
    let mut loading_spend_term = Terminal::new(TestBackend::new(98, 14))?;
    spend_state.spend_refreshing = true;
    loading_spend_term
        .draw(|frame| render_dashboard_with_spend(frame, &snap, None, &mut spend_state))?;
    assert_all_cells_color_reset(&loading_spend_term, "spend_loading_no_color");

    let empty_snap = build_dashboard(now, Vec::new());
    for refreshing in [false, true] {
        let mut empty_hud_state = TuiState {
            mode: UiMode::CompactHud,
            refreshing,
            color_mode: ColorMode::NoColor,
            ..TuiState::default()
        };
        let mut empty_hud_term = Terminal::new(TestBackend::new(98, 14))?;
        empty_hud_term.draw(|frame| render_dashboard(frame, &empty_snap, &mut empty_hud_state))?;
        assert_all_cells_color_reset(&empty_hud_term, "empty_hud_no_color");
    }
    Ok(())
}

#[test]
fn inspector_renders_allowance_history_with_reset_and_offline_gap_markers()
-> Result<(), Box<dyn Error>> {
    let t0 = 1_764_990_000_u64;
    let history = vec![
        AllowanceHistoryPoint::new(t0, 42, Some(WindowKind::Rolling5h), false, false)?,
        AllowanceHistoryPoint::new(t0 + 900, 78, Some(WindowKind::Rolling5h), false, false)?,
        AllowanceHistoryPoint::new(t0 + 1_800, 6, Some(WindowKind::Rolling5h), true, false)?,
        AllowanceHistoryPoint::new(t0 + 4_500, 34, Some(WindowKind::Rolling5h), false, true)?,
        AllowanceHistoryPoint::new(t0 + 5_400, 72, Some(WindowKind::Rolling5h), false, false)?,
    ];

    let mut snap = sample_snapshot();
    if let ProviderState::Active {
        allowance_history, ..
    } = &mut snap.providers[0].state
    {
        *allowance_history = history;
    }

    let mut state = TuiState {
        mode: UiMode::Inspector,
        ..TuiState::default()
    };
    let mut term = Terminal::new(TestBackend::new(98, 24))?;
    term.draw(|frame| render_dashboard(frame, &snap, &mut state))?;
    let rendered = buffer_to_string(&term);

    assert!(
        rendered.contains("history"),
        "expected history row label in Inspector:\n{rendered}"
    );
    assert!(
        rendered.contains('│') && rendered.contains("↻1 reset"),
        "expected reset boundary glyph and summary in Inspector:\n{rendered}"
    );
    assert!(
        rendered.contains('⋯') && rendered.contains("⋯1 gap"),
        "expected offline gap glyph and summary in Inspector:\n{rendered}"
    );
    assert!(
        rendered.contains("5h 42%→72%"),
        "expected window cadence and percent span in Inspector:\n{rendered}"
    );
    assert!(
        rendered.contains("pace · claude-sonnet-4-6 · 89% cache"),
        "expected attribution retained alongside history row:\n{rendered}"
    );

    if let ProviderState::Active {
        allowance_history, ..
    } = &mut snap.providers[0].state
    {
        for i in 7..32 {
            allowance_history.push(AllowanceHistoryPoint::new(
                t0 + i * 900,
                75,
                Some(WindowKind::Rolling5h),
                false,
                false,
            )?);
        }
    }
    let mut narrow = Terminal::new(TestBackend::new(60, 20))?;
    narrow.draw(|frame| render_dashboard(frame, &snap, &mut state))?;

    let text = buffer_to_string(&narrow);
    assert!(
        text.contains("↻1 reset") && text.contains("⋯1 gap"),
        "{text}"
    );

    // Flat history without reset or gap markers does not render history row.
    if let ProviderState::Active {
        allowance_history,
        sparkline,
        ..
    } = &mut snap.providers[0].state
    {
        *allowance_history = vec![
            AllowanceHistoryPoint::new(t0, 42, Some(WindowKind::Rolling5h), false, false)?,
            AllowanceHistoryPoint::new(t0 + 300, 42, Some(WindowKind::Rolling5h), false, false)?,
        ];
        sparkline.clear();
    }
    let mut flat_term = Terminal::new(TestBackend::new(98, 24))?;
    flat_term.draw(|frame| render_dashboard(frame, &snap, &mut state))?;
    let flat_rendered = buffer_to_string(&flat_term);
    assert!(
        !flat_rendered.contains("history"),
        "flat history without resets/gaps should be omitted:\n{flat_rendered}"
    );
    Ok(())
}

#[test]
fn no_color_inspector_with_allowance_history_emits_zero_terminal_colors()
-> Result<(), Box<dyn Error>> {
    let t0 = 1_764_990_000_u64;
    let history = vec![
        AllowanceHistoryPoint::new(t0, 42, Some(WindowKind::Rolling5h), false, false)?,
        AllowanceHistoryPoint::new(t0 + 900, 78, Some(WindowKind::Rolling5h), false, false)?,
        AllowanceHistoryPoint::new(t0 + 1_800, 6, Some(WindowKind::Rolling5h), true, false)?,
        AllowanceHistoryPoint::new(t0 + 4_500, 34, Some(WindowKind::Rolling5h), false, true)?,
    ];
    let mut snap = sample_snapshot();
    if let ProviderState::Active {
        allowance_history, ..
    } = &mut snap.providers[0].state
    {
        *allowance_history = history;
    }
    let mut state = TuiState {
        mode: UiMode::Inspector,
        color_mode: ColorMode::NoColor,
        ..TuiState::default()
    };
    let mut term = Terminal::new(TestBackend::new(98, 24))?;
    term.draw(|frame| render_dashboard(frame, &snap, &mut state))?;
    assert_all_cells_color_reset(&term, "inspector_allowance_history_no_color");
    let rendered = buffer_to_string(&term);
    assert!(
        rendered.contains("history") && rendered.contains("⋯") && rendered.contains('│'),
        "expected history markers in no-color inspector:\n{rendered}"
    );
    Ok(())
}

#[test]
fn dashboard_keeps_keys_modes_and_quota_columns_at_pty_sizes() -> Result<(), Box<dyn Error>> {
    let mut snap = sample_snapshot();
    if let ProviderState::Active { windows, .. } = &mut snap.providers[2].state {
        windows[0].resets_in_secs = Some(15 * 86_400 - 3_600);
        windows[0].cost_usd = Some(usd(12.50));
        windows[0].budget_usd = Some(usd(100.0));
    }
    if let Some(b) = &mut snap.bottleneck {
        b.pool_label = Some(label("cLaUdE"));
    }
    let spend = build_spend_snapshot(snap.captured_at_unix_secs, 0, 30, &[]);
    for (width, height) in [(60, 20), (80, 24), (120, 40)] {
        let mut term = Terminal::new(TestBackend::new(width, height))?;
        for (mode, tag) in [
            (UiMode::CompactHud, "[HUD]"),
            (UiMode::Inspector, "[INSPECTOR]"),
            (UiMode::Spend, "[SPEND]"),
        ] {
            let mut state = TuiState {
                mode,
                ..TuiState::default()
            };
            term.draw(|frame| render_dashboard_with_spend(frame, &snap, Some(&spend), &mut state))?;
            let screen = buffer_to_string(&term);
            let header = screen.lines().next().ok_or("no header")?;
            let footer = screen.lines().last().ok_or("no footer")?;
            assert!(
                header.ends_with(tag) && footer.ends_with("[q] Quit"),
                "{screen}"
            );
            assert!(header.contains("Claude 5h 72%"), "{screen}");
            assert_eq!(header.chars().count(), footer.chars().count(), "{screen}");
            if mode == UiMode::Spend {
                assert!(footer.contains("[w] Period"), "{screen}");
                assert!(screen.contains("automatically."), "{screen}");
                continue;
            }
            assert!(footer.contains("[w] Warn"), "{screen}");
            let gemini = screen
                .lines()
                .find(|row| row.contains("5h·"))
                .ok_or("no Gemini row")?;
            let monthly = screen
                .lines()
                .find(|row| row.contains("30d"))
                .ok_or("no monthly row")?;
            let (axis, bar) = gemini.split_once(['█', '░', '│']).ok_or("no meter")?;
            assert!(
                axis.ends_with(' ') && (axis.contains("5h·Gemini") || axis.contains('…')),
                "{screen}"
            );
            let expected_suffix = if width >= 80 {
                "on pace (+8%)"
            } else {
                "on pace"
            };
            assert!(
                bar.contains("34%")
                    && monthly.contains("14d 23h  $12.50/$100")
                    && monthly.ends_with(expected_suffix),
                "{screen}"
            );
            assert_eq!(
                gemini.chars().position(|c| c == '%'),
                monthly.chars().position(|c| c == '%'),
                "{screen}"
            );
            if mode == UiMode::Inspector {
                assert!(screen.contains("Google AI Ultra"), "{screen}");
            }
        }
    }
    Ok(())
}

#[test]
fn narrow_inspector_keeps_account_path_and_stale_reason() -> Result<(), Box<dyn Error>> {
    let mut work = make_claude_acct_fixture(
        "Research and development",
        "Claude Max",
        true,
        SourceHealth::SnapshotCache,
        0.95,
        0.5,
        95,
    );
    work.detected_path = Some(format!("/home/{}/.claude", "long-directory/".repeat(8)));
    let personal = make_claude_acct_fixture(
        "Personal",
        "Claude Pro",
        false,
        SourceHealth::LiveLocal,
        0.1,
        0.5,
        10,
    );
    let snap = build_dashboard(1_765_000_000, vec![work, personal]);
    for (width, height) in [(60, 20), (80, 24), (120, 40)] {
        let mut term = Terminal::new(TestBackend::new(width, height))?;
        let mut state = TuiState {
            mode: UiMode::Inspector,
            ..TuiState::default()
        };
        term.draw(|frame| render_dashboard(frame, &snap, &mut state))?;
        let screen = buffer_to_string(&term);
        let title = screen.lines().nth(2).ok_or("no title")?;
        assert!(
            screen.contains("Claude Max")
                && title.contains("Claude Pro (Research and development)  ")
                && title.ends_with("/.claude")
                && title.contains('…'),
            "{screen}"
        );
        assert!(screen.contains("obs now · stale"), "{screen}");
    }
    Ok(())
}

#[test]
fn narrow_idle_and_diagnostic_copy_is_complete_and_not_repeated() -> Result<(), Box<dyn Error>> {
    let mut grok = sample_grok_unconfigured();
    let mut term = Terminal::new(TestBackend::new(60, 20))?;
    let idle = build_dashboard(1_765_000_000, vec![grok.clone(); 6]);
    term.draw(|frame| render_dashboard(frame, &idle, &mut TuiState::default()))?;
    let screen = buffer_to_string(&term);
    assert!(
        screen.contains("idle 6") && screen.contains("[q] Quit"),
        "{screen}"
    );
    assert!(screen.contains("`pace doctor`"), "{screen}");
    let detail =
        label("Unable to read the local usage file. Check the configured directory and try again.");
    grok.last_attempt = Some(pace_core::RefreshAttempt {
        kind: pace_core::RefreshAttemptKind::NeedsAttention,
        attempted_at_unix_secs: 1_765_000_000,
        detail: Some(detail.clone()),
        retry_after_unix_secs: None,
    });
    for provider_state in [
        ProviderState::Degraded {
            reason: detail.clone(),
        },
        ProviderState::Unconfigured {
            hint: detail.clone(),
        },
    ] {
        grok.state = provider_state;
        let snap = build_dashboard(1_765_000_000, vec![grok.clone()]);
        for mode in [UiMode::CompactHud, UiMode::Inspector] {
            let mut state = TuiState {
                mode,
                ..TuiState::default()
            };
            term.draw(|frame| render_dashboard(frame, &snap, &mut state))?;
            let screen = buffer_to_string(&term);
            let text = screen.split_whitespace().collect::<Vec<_>>().join(" ");
            assert_eq!(text.matches(detail.as_str()).count(), 1, "{screen}");
            assert_eq!(text.matches("Unable to read").count(), 1, "{screen}");
        }
    }
    Ok(())
}

#[test]
fn narrow_mixed_alerts_keep_both_counts_and_warning_key() -> Result<(), Box<dyn Error>> {
    let snap = rich_anomaly_snapshot(1_765_003_600);
    let spend = build_spend_snapshot(snap.captured_at_unix_secs, 0, 30, &[]);
    let mut term = Terminal::new(TestBackend::new(60, 20))?;
    for mode in [UiMode::CompactHud, UiMode::Inspector] {
        let mut state = TuiState {
            mode,
            refreshing: true,
            ..TuiState::default()
        };
        term.draw(|frame| render_dashboard_with_spend(frame, &snap, Some(&spend), &mut state))?;
        let screen = buffer_to_string(&term);
        let header = screen.lines().next().ok_or("no header")?;
        let footer = screen.lines().last().ok_or("no footer")?;
        assert!(
            header.contains("Claude")
                && header.contains("! 1 deg")
                && header.contains("! 1 attn")
                && header.ends_with(']'),
            "{screen}"
        );
        assert!(
            footer.contains("deg 1 attn 1")
                && footer.contains("[w] Warn")
                && footer.ends_with("[q] Quit"),
            "{screen}"
        );
    }
    Ok(())
}

#[test]
fn provider_filter_renders_compact_badge_and_isolates_rows_across_widths()
-> Result<(), Box<dyn Error>> {
    let snap = sample_snapshot();
    for (width, height) in [(60, 20), (80, 24), (120, 40)] {
        let mut term = Terminal::new(TestBackend::new(width, height))?;
        for mode in [UiMode::CompactHud, UiMode::Inspector] {
            let mut state = TuiState {
                mode,
                provider_filter: Some(ProviderId::GoogleUltra),
                ..TuiState::default()
            };
            term.draw(|frame| render_dashboard(frame, &snap, &mut state))?;
            let screen = buffer_to_string(&term);
            let header = screen.lines().next().ok_or("no header")?;
            let footer = screen.lines().last().ok_or("no footer")?;
            assert!(
                header.contains("filter: Gemini"),
                "{width}x{height}: {screen}"
            );
            assert!(screen.contains("Google"), "{width}x{height}: {screen}");
            assert!(
                !screen.contains("OpenCode Go"),
                "{width}x{height}: {screen}"
            );
            if width >= 80 {
                assert!(footer.contains("[f] Filter"), "{width}x{height}: {screen}");
                assert!(footer.contains("[a] All"), "{width}x{height}: {screen}");
            }
            assert!(footer.ends_with("[q] Quit"), "{width}x{height}: {screen}");
        }
    }
    Ok(())
}

#[test]
fn footer_compact_idle_omits_stray_colon() -> Result<(), Box<dyn Error>> {
    let grok = sample_grok_unconfigured();
    let snap = build_dashboard(1_765_000_000, vec![grok; 6]);
    let mut term = Terminal::new(TestBackend::new(60, 20))?;
    let mut state = TuiState::default();
    term.draw(|frame| render_dashboard(frame, &snap, &mut state))?;
    let screen = buffer_to_string(&term);
    let footer = screen.lines().last().ok_or("no footer")?;
    assert!(footer.contains("idle 6"), "{screen}");
    assert!(!footer.contains("idle:"), "{screen}");
    Ok(())
}

#[test]
fn filtered_mixed_alerts_preserve_bottleneck_pct_and_footer_counts() -> Result<(), Box<dyn Error>> {
    let snap = rich_anomaly_snapshot(1_765_003_600);
    let spend = build_spend_snapshot(snap.captured_at_unix_secs, 0, 30, &[]);
    for width in 60..=130 {
        let height = if width < 80 { 20 } else { 24 };
        let mut term = Terminal::new(TestBackend::new(width, height))?;
        for mode in [UiMode::CompactHud, UiMode::Inspector] {
            for refreshing in [false, true] {
                for filter in [
                    ProviderId::GrokUltra,
                    ProviderId::ClaudePro,
                    ProviderId::ChatGptPlus,
                ] {
                    let mut state = TuiState {
                        mode,
                        refreshing,
                        provider_filter: Some(filter),
                        ..TuiState::default()
                    };
                    term.draw(|frame| {
                        render_dashboard_with_spend(frame, &snap, Some(&spend), &mut state);
                    })?;
                    let screen = buffer_to_string(&term);
                    let header = screen.lines().next().ok_or("no header")?;
                    let footer = screen.lines().last().ok_or("no footer")?;
                    let deg_tag = if width >= 80 {
                        "! 1 degraded"
                    } else {
                        "! 1 deg"
                    };
                    assert!(
                        header.contains("Claude")
                            && header.contains("100%")
                            && !header.contains("10…")
                            && !header.contains("C…")
                            && !header.contains("… 100%")
                            && header.contains(deg_tag)
                            && header.contains("! 1 attn")
                            && header.ends_with(']'),
                        "{width}x{height} {mode:?} refreshing={refreshing} filter={filter:?}:\n{screen}"
                    );
                    assert!(
                        footer.contains("deg 1 attn 1")
                            && !footer.contains("deg …")
                            && !footer.contains("attn…")
                            && footer.contains("[a] All")
                            && footer.contains("[w] Warn")
                            && footer.ends_with("[q] Quit"),
                        "{width}x{height} {mode:?} refreshing={refreshing} filter={filter:?}:\n{screen}"
                    );
                    if width >= 80 {
                        assert!(
                            footer.contains("[f] Filter"),
                            "{width}x{height} {mode:?} refreshing={refreshing} filter={filter:?}:\n{screen}"
                        );
                    }
                }
            }
        }
    }

    let base = sample_snapshot();
    let stale_attempt = Some(pace_core::RefreshAttempt {
        kind: pace_core::RefreshAttemptKind::NeedsAttention,
        attempted_at_unix_secs: base.captured_at_unix_secs,
        detail: Some(label("stale")),
        retry_after_unix_secs: None,
    });
    let mut providers = base.providers;
    providers[1].last_attempt.clone_from(&stale_attempt);
    providers[2].last_attempt.clone_from(&stale_attempt);
    let mut extra_a = providers[1].clone();
    extra_a.id = ProviderId::ChatGptPlus;
    extra_a.short_code = label("Codex");
    extra_a.display_name = label("ChatGPT Plus");
    let mut extra_b = providers[1].clone();
    extra_b.id = ProviderId::GitHubCopilot;
    extra_b.short_code = label("Copilot");
    extra_b.display_name = label("GitHub Copilot");
    providers.push(extra_a);
    providers.push(extra_b);
    let full_like = build_dashboard(base.captured_at_unix_secs, providers);
    let mut term = Terminal::new(TestBackend::new(80, 24))?;
    let mut state = TuiState {
        mode: UiMode::CompactHud,
        provider_filter: Some(ProviderId::ClaudePro),
        ..TuiState::default()
    };
    term.draw(|frame| render_dashboard_with_spend(frame, &full_like, Some(&spend), &mut state))?;
    let screen = buffer_to_string(&term);
    let footer = screen.lines().last().ok_or("no footer")?;
    assert!(
        footer.contains("attn 4 idle 1") && !footer.contains("attn…"),
        "{screen}"
    );
    Ok(())
}

#[test]
fn multi_account_filtered_header_keeps_badge_provider_and_pct() -> Result<(), Box<dyn Error>> {
    let base = rich_anomaly_snapshot(1_765_003_600);
    let mut providers = base.providers;
    let mut work = providers[0].clone();
    work.account_label = Some(label("Work"));
    if let ProviderState::Active { windows, .. } = &mut work.state {
        windows[0] = make_quota_window(
            WindowKind::Rolling5h,
            None,
            ratio(0.35),
            Some(ratio(0.45)),
            WindowDuration::ROLLING_5H,
            Some(1_765_003_600),
            None,
            None,
        );
    }
    providers.insert(1, work);
    let snap = build_dashboard(base.captured_at_unix_secs, providers);
    let spend = build_spend_snapshot(snap.captured_at_unix_secs, 0, 30, &[]);
    for (width, height) in [(60, 20), (80, 24)] {
        let mut term = Terminal::new(TestBackend::new(width, height))?;
        for mode in [UiMode::CompactHud, UiMode::Inspector] {
            for refreshing in [false, true] {
                for filter in [ProviderId::GrokUltra, ProviderId::ChatGptPlus] {
                    let mut state = TuiState {
                        mode,
                        refreshing,
                        provider_filter: Some(filter),
                        ..TuiState::default()
                    };
                    term.draw(|frame| {
                        render_dashboard_with_spend(frame, &snap, Some(&spend), &mut state);
                    })?;
                    let screen = buffer_to_string(&term);
                    let header = screen.lines().next().ok_or("no header")?;
                    let footer = screen.lines().last().ok_or("no footer")?;
                    assert!(
                        (header.contains("f:") || header.contains("filter:"))
                            && header.contains("Claude")
                            && header.contains("100%")
                            && !header.contains("10…")
                            && !header.contains("C…"),
                        "{width}x{height} {mode:?} refreshing={refreshing} filter={filter:?}:\n{screen}"
                    );
                    assert!(
                        footer.contains("deg 1 attn 1") && footer.contains("[a] All"),
                        "{width}x{height} {mode:?} refreshing={refreshing} filter={filter:?}:\n{screen}"
                    );
                }
            }
        }
    }
    Ok(())
}

#[test]
fn narrow_multi_account_inspector_prefers_compact_badge_to_keep_account_label()
-> Result<(), Box<dyn Error>> {
    let now = 1_765_000_000;
    let personal = make_claude_acct_fixture(
        "Personal",
        "Claude Pro",
        true,
        SourceHealth::LiveLocal,
        0.72,
        0.40,
        72,
    );
    let work = make_claude_acct_fixture(
        "Work",
        "Claude Max",
        false,
        SourceHealth::LiveLocal,
        0.35,
        0.45,
        35,
    );
    let attn_attempt = || {
        Some(pace_core::RefreshAttempt {
            kind: pace_core::RefreshAttemptKind::NeedsAttention,
            attempted_at_unix_secs: now - 120,
            detail: Some(label("Session expired")),
            retry_after_unix_secs: None,
        })
    };
    let mut codex = sample_opencode_active();
    codex.id = ProviderId::ChatGptPlus;
    codex.display_name = label("ChatGPT Plus");
    codex.short_code = label("Codex");
    codex.last_attempt = attn_attempt();
    let mut grok = sample_grok_unconfigured();
    grok.last_attempt = attn_attempt();
    let snap = build_dashboard(now, vec![personal, work, codex, grok]);

    let mut term = Terminal::new(TestBackend::new(60, 20))?;
    let mut state = TuiState {
        mode: UiMode::Inspector,
        provider_filter: Some(ProviderId::ClaudePro),
        ..TuiState::default()
    };
    term.draw(|frame| render_dashboard(frame, &snap, &mut state))?;
    let screen = buffer_to_string(&term);
    let header = screen.lines().next().ok_or("no header")?;
    assert!(
        header.contains("f:Claude")
            && header.contains("Claude (Personal)")
            && header.contains("72%")
            && header.contains("! 2 attn")
            && !header.contains("filter: Claude"),
        "expected compact badge to preserve account label:\n{screen}"
    );
    Ok(())
}
