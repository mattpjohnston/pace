use pace_core::{
    AttributionSummary, NonEmptyLabel, ProviderId, ProviderSnapshot, ProviderState, Ratio,
    SourceHealth, UsdAmount, WindowDuration, WindowKind, build_dashboard, make_quota_window,
};
use pace_tui::{TuiState, UiMode, render_dashboard, render_dashboard_at};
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

fn sample_grok_unconfigured() -> ProviderSnapshot {
    ProviderSnapshot {
        id: ProviderId::GrokUltra,
        display_name: label("Grok Ultra"),
        short_code: label("Grok"),
        account_label: None,
        source_health: SourceHealth::DetectedNoApi,
        detected_path: Some("/home/demo/.grok".to_owned()),
        state: ProviderState::Unconfigured {
            hint: label("Run `grok login` or add grok_ultra to usage.json"),
        },
        last_attempt: None,
    }
}

fn sample_snapshot() -> pace_core::DashboardSnapshot {
    let providers = vec![
        ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: label("Claude Pro"),
            short_code: label("Claude"),
            account_label: None,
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
            last_attempt: None,
        },
        ProviderSnapshot {
            id: ProviderId::GoogleUltra,
            display_name: label("Google Ultra"),
            short_code: label("Gemini"),
            account_label: None,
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
            last_attempt: None,
        },
        ProviderSnapshot {
            id: ProviderId::OpenCodeGo,
            display_name: label("OpenCode Go"),
            short_code: label("OpenCode"),
            account_label: None,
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
            last_attempt: None,
        },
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
        selected_provider: None,
        focused_warning: None,
        scroll_offset: 0,
        refreshing: false,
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
        source_health: SourceHealth::LiveLocal,
        detected_path: Some("/home/demo/.codex".to_owned()),
        state: ProviderState::Active {
            plan_label: label("ChatGPT Plus"),
            windows: vec![idle_win],
            sparkline: vec![0, 0, 0],
            top_attribution: Some(AttributionSummary {
                top_project: label("pace"),
                top_model: label("gpt-5"),
                cache_hit_ratio: None,
            }),
        },
        last_attempt: None,
    };
    let snap = build_dashboard(1_765_000_000, vec![codex]);

    let mut state = TuiState {
        mode: UiMode::CompactHud,
        selected: 0,
        selected_provider: None,
        focused_warning: None,
        scroll_offset: 0,
        refreshing: true,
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
    assert_eq!(state.selected_provider, Some(ProviderId::ClaudePro));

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
    assert_eq!(state.selected_provider, Some(ProviderId::ClaudePro));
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
            source_health: SourceHealth::SnapshotCache,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: label("Claude Pro"),
                windows: vec![ticked_short, ticked_long],
                sparkline: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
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
            source_health: SourceHealth::LiveLocal,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: label("Claude Pro"),
                windows: vec![long_5h.clone(), short_1h],
                sparkline: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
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
        source_health: SourceHealth::LiveLocal,
        detected_path: None,
        state: ProviderState::Active {
            plan_label: label("Claude Pro"),
            windows: vec![long_5h],
            sparkline: Vec::new(),
            top_attribution: None,
        },
        last_attempt: None,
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
            source_health: SourceHealth::WebSession,
            detected_path: Some("/h/.claude".to_owned()),
            state: ProviderState::Active {
                plan_label: label("Claude Pro"),
                windows: vec![win],
                sparkline: Vec::new(),
                top_attribution: None,
            },
            last_attempt: Some(pace_core::RefreshAttempt {
                kind: pace_core::RefreshAttemptKind::NeedsAttention,
                attempted_at_unix_secs: now - 300,
                detail: Some(label("Session expired — click Reconnect")),
                retry_after_unix_secs: None,
            }),
        }],
    );

    let mut hud_state = TuiState::default();
    let mut hud_term = Terminal::new(TestBackend::new(98, 14))?;
    hud_term.draw(|frame| render_dashboard_at(frame, &snap, &mut hud_state, now))?;
    let hud_rendered = buffer_to_string(&hud_term);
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
            },
            ProviderSnapshot {
                id: ProviderId::GrokUltra,
                display_name: label("Grok Ultra"),
                short_code: label("Grok"),
                account_label: None,
                source_health: SourceHealth::LiveLocal,
                detected_path: Some("/h/.grok".to_owned()),
                state: ProviderState::Degraded {
                    reason: label("`grok usage --json` exited with status 1"),
                },
                last_attempt: None,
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
