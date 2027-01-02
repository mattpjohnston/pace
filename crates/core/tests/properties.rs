use pace_core::{
    ALLOWANCE_HISTORY_FUTURE_SKEW_SECS, ALLOWANCE_HISTORY_OFFLINE_GAP_SECS,
    ALLOWANCE_HISTORY_RESET_DROP_PCT, ALLOWANCE_HISTORY_RESET_JITTER_SECS, AllowanceHistoryPoint,
    AllowanceHistoryRing, AllowanceObservation, BUDGET_CONFIG_SCHEMA_VERSION, BudgetConfig,
    BudgetPeriod, BudgetRule, Clock, CustomProviderId, DashboardSnapshot, DomainError,
    MAX_ALLOWANCE_HISTORY_POINTS, MAX_BUDGET_RULES, NonEmptyLabel, PaceStatus, ProviderId,
    ProviderSnapshot, ProviderState, QuotaModel, QuotaWindow, Ratio, SimConfig, SourceHealth,
    SpendRollupEntry, SpendSnapshot, TokenCounts, UsdAmount, VirtualClock, WindowDuration,
    WindowKind, budget_used_ratio, build_dashboard, build_spend_snapshot, calendar_day_window,
    calendar_month_window, days_since_epoch_to_ymd, evaluate_pace, format_on_pace_verdict,
    format_sustainable_burn_rate, make_budget_quota_window, remaining_secs, run_simulation,
    select_bottleneck, sustainable_burn_rate, unix_secs_to_ymd, warmup_secs_for_window,
    ymd_to_days_since_epoch,
};
use proptest::prelude::*;

fn label(s: &str) -> NonEmptyLabel {
    NonEmptyLabel::new(s).unwrap_or_else(|_| NonEmptyLabel::fallback())
}

#[test]
fn ratio_and_usd_reject_illegal_states_and_edge_cases() -> Result<(), Box<dyn std::error::Error>> {
    assert!(matches!(
        Ratio::new(-0.01),
        Err(DomainError::InvalidRatio(_))
    ));
    assert!(matches!(
        Ratio::new(1.01),
        Err(DomainError::InvalidRatio(_))
    ));
    assert!(matches!(
        Ratio::new(f64::NAN),
        Err(DomainError::InvalidRatio(_))
    ));
    assert!(matches!(
        Ratio::new(f64::INFINITY),
        Err(DomainError::InvalidRatio(_))
    ));
    assert!(matches!(
        Ratio::from_parts(1, 0),
        Err(DomainError::ZeroDenominator)
    ));
    assert!(matches!(
        WindowDuration::new(0),
        Err(DomainError::ZeroDuration)
    ));
    assert!(matches!(
        NonEmptyLabel::new("   \t\n "),
        Err(DomainError::EmptyLabel)
    ));
    assert!(matches!(
        UsdAmount::new(-0.01),
        Err(DomainError::InvalidUsdAmount(_))
    ));

    // Negative zero must normalize to +0.0 on serialization.
    let neg_zero = Ratio::clamped(-0.0)?;
    assert_eq!(serde_json::to_string(&neg_zero)?, "0.0");

    // Early positive seconds of a 30-day window must never truncate to 0.0 (false e==0 burst).
    let early_month = Ratio::from_parts(2, 2_592_000)?;
    assert!(early_month.get() > 0.0);

    // Near-100% floats below 1.0 stay strictly < 1_000_000 ppm and agree across all views.
    let almost_full = Ratio::clamped(0.999_999_6)?;
    assert_eq!(almost_full.to_ppm(), 999_999);
    assert_eq!(almost_full.percent_rounded(), 99);
    let unknown_near_full = pace_core::make_quota_window(
        WindowKind::Rolling5h,
        None,
        almost_full,
        None,
        WindowDuration::ROLLING_5H,
        Some(1_765_000_000),
        None,
        None,
    );
    assert_eq!(unknown_near_full.pace, PaceStatus::Unknown);

    // UsdAmount quantizes to $0.0001 cleanly.
    let quantized = UsdAmount::new(12.34567)?;
    assert_eq!(serde_json::to_string(&quantized)?, "12.3457");

    // PaceStatus::BurningHot rejects illegal overrun_ratio and mixed optional fields on deserialize.
    assert!(
        serde_json::from_str::<PaceStatus>(
            r#"{"kind":"burning_hot","overrun_ratio":0.5,"projected_exhaustion_secs":10}"#
        )
        .is_err()
    );
    assert!(
        serde_json::from_str::<PaceStatus>(
            r#"{"kind":"burning_hot","overrun_ratio":100.5,"projected_exhaustion_secs":10}"#
        )
        .is_err()
    );
    assert!(
        serde_json::from_str::<PaceStatus>(r#"{"kind":"burning_hot","overrun_ratio":2.0}"#)
            .is_err()
    );
    assert!(
        serde_json::from_str::<PaceStatus>(
            r#"{"kind":"burning_hot","projected_exhaustion_secs":10}"#
        )
        .is_err()
    );
    assert_eq!(
        serde_json::from_str::<PaceStatus>(r#"{"kind":"burning_hot"}"#)?,
        PaceStatus::BurningHot {
            overrun_ratio: None,
            projected_exhaustion_secs: None,
        }
    );
    assert_eq!(
        serde_json::from_str::<PaceStatus>(r#"{"kind":"early_burst"}"#)?,
        PaceStatus::EarlyBurst
    );

    // Sub-100% ratios never round up to 100% while not exhausted.
    let near_full = Ratio::new(0.996)?;
    assert_eq!(near_full.percent_rounded(), 99);
    assert_eq!(Ratio::ONE.percent_rounded(), 100);
    assert_eq!(Ratio::ZERO.percent_rounded(), 0);
    assert_eq!(Ratio::new(0.0049)?.percent_rounded(), 0);
    assert_eq!(Ratio::new(0.005)?.percent_rounded(), 1);
    assert_eq!(Ratio::new(0.25)?.percent_rounded(), 25);
    assert_eq!(Ratio::new(0.50)?.percent_rounded(), 50);

    assert!(serde_json::from_str::<Ratio>("1.5").is_err());
    assert!(serde_json::from_str::<UsdAmount>("-1.0").is_err());
    assert!(serde_json::from_str::<WindowDuration>("0").is_err());
    assert!(serde_json::from_str::<NonEmptyLabel>("\"   \"").is_err());
    Ok(())
}

#[test]
fn domain_accessors_and_virtual_clock_match_canonical_names()
-> Result<(), Box<dyn std::error::Error>> {
    let lbl = NonEmptyLabel::new("  Claude Pro  ")?;
    assert_eq!(lbl.as_str(), "Claude Pro");

    assert_eq!(ProviderId::GoogleUltra.display_name(), "Google AI");
    assert_eq!(ProviderId::ChatGptPlus.display_name(), "ChatGPT");
    assert_eq!(ProviderId::ClaudePro.display_name(), "Claude");
    assert_eq!(ProviderId::OpenCodeGo.display_name(), "OpenCode");
    assert_eq!(ProviderId::GrokUltra.display_name(), "Grok");
    assert_eq!(ProviderId::GitHubCopilot.display_name(), "GitHub Copilot");

    assert_eq!(
        serde_json::to_string(&ProviderId::ClaudePro)?,
        "\"claude_pro\""
    );
    assert_eq!(
        serde_json::to_string(&ProviderId::GoogleUltra)?,
        "\"google_ultra\""
    );
    assert_eq!(
        serde_json::to_string(&ProviderId::ChatGptPlus)?,
        "\"chat_gpt_plus\""
    );
    assert_eq!(
        serde_json::to_string(&ProviderId::OpenCodeGo)?,
        "\"open_code_go\""
    );
    assert_eq!(
        serde_json::to_string(&ProviderId::GrokUltra)?,
        "\"grok_ultra\""
    );
    assert_eq!(
        serde_json::to_string(&ProviderId::GitHubCopilot)?,
        "\"git_hub_copilot\""
    );

    assert_eq!(ProviderId::GoogleUltra.short_code(), "Gemini");
    assert_eq!(ProviderId::ChatGptPlus.short_code(), "Codex");
    assert_eq!(ProviderId::ClaudePro.short_code(), "Claude");
    assert_eq!(ProviderId::OpenCodeGo.short_code(), "OpenCode");
    assert_eq!(ProviderId::GrokUltra.short_code(), "Grok");
    assert_eq!(ProviderId::GitHubCopilot.short_code(), "Copilot");

    assert_eq!(ProviderId::GoogleUltra.cli_slug(), "google-ultra");
    assert_eq!(ProviderId::ChatGptPlus.cli_slug(), "chatgpt-plus");
    assert_eq!(ProviderId::ClaudePro.cli_slug(), "claude-pro");
    assert_eq!(ProviderId::OpenCodeGo.cli_slug(), "opencode-go");
    assert_eq!(ProviderId::GrokUltra.cli_slug(), "grok-ultra");
    assert_eq!(ProviderId::GitHubCopilot.cli_slug(), "github-copilot");

    assert_eq!(WindowKind::Rolling5h.short_label(), "5h");
    assert_eq!(WindowKind::Weekly7d.short_label(), "7d");
    assert_eq!(WindowKind::Monthly.short_label(), "30d");
    assert_eq!(WindowKind::DailyApi.short_label(), "Day");
    assert_eq!(WindowKind::Rolling5h.duration_label(None), "5h");
    assert_eq!(WindowKind::Rolling5h.duration_label(Some(18_000)), "5h");
    assert_eq!(WindowKind::Rolling5h.duration_label(Some(3_600)), "1h");
    assert_eq!(WindowKind::Rolling5h.duration_label(Some(5_400)), "1h30m");
    assert_eq!(WindowKind::Rolling5h.duration_label(Some(1_800)), "30m");
    assert_eq!(WindowKind::Weekly7d.duration_label(Some(604_800)), "7d");
    assert_eq!(WindowKind::Weekly7d.duration_label(Some(1_209_600)), "14d");
    assert_eq!(WindowKind::DailyApi.duration_label(Some(43_200)), "12h");

    let mut clock = VirtualClock::new(1_765_000_000);
    assert_eq!(clock.now_unix_secs(), 1_765_000_000);
    clock.advance(60);
    assert_eq!(clock.now_unix_secs(), 1_765_000_060);
    Ok(())
}

#[test]
fn missing_reset_timing_only_reports_exhaustion_at_the_limit()
-> Result<(), Box<dyn std::error::Error>> {
    let limit = 1_000_000;
    for used in [0, 1, limit - 1, limit, limit + 1] {
        let window = pace_core::make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::from_parts(used, limit)?,
            None,
            WindowDuration::ROLLING_5H,
            Some(1_765_000_000),
            None,
            None,
        );
        let expected = if used < limit {
            PaceStatus::Unknown
        } else {
            PaceStatus::Exhausted
        };
        assert_eq!(window.pace, expected, "used {used}/{limit}");
        assert_eq!(window.elapsed, None);
        assert_eq!(window.resets_in_secs, None);
        assert_eq!(window.resets_at_unix_secs, None);
    }
    Ok(())
}

#[test]
fn edge_cases_for_zero_elapsed_one_sec_window_and_subsecond_eta() {
    // e == 0, 0 < u < 50% -> EarlyBurst (warm-up guard suppresses premature alarm)
    let low_burst = evaluate_pace(
        Ratio::from_parts(250_000, 1_000_000).unwrap_or(Ratio::ZERO),
        Ratio::ZERO,
        WindowDuration::MONTHLY_30D,
    );
    assert_eq!(low_burst, PaceStatus::EarlyBurst);

    let tiny_burst = evaluate_pace(
        Ratio::from_parts(1, 1_000_000).unwrap_or(Ratio::ZERO),
        Ratio::ZERO,
        WindowDuration::MONTHLY_30D,
    );
    assert_eq!(tiny_burst, PaceStatus::EarlyBurst);

    // e == 0, u >= 50% -> BurningHot with omitted overrun_ratio and projected_exhaustion_secs
    let high_burst = evaluate_pace(
        Ratio::from_parts(500_000, 1_000_000).unwrap_or(Ratio::ZERO),
        Ratio::ZERO,
        WindowDuration::ROLLING_5H,
    );
    assert_eq!(
        high_burst,
        PaceStatus::BurningHot {
            overrun_ratio: None,
            projected_exhaustion_secs: None,
        }
    );

    // w == 1 second -> projected_exhaustion_secs < resets_in_secs == 1 (so 0)
    let one_sec = WindowDuration::new(1).unwrap_or(WindowDuration::ROLLING_5H);
    let pace_1s = evaluate_pace(
        Ratio::from_parts(800_000, 1_000_000).unwrap_or(Ratio::ZERO),
        Ratio::from_parts(400_000, 1_000_000).unwrap_or(Ratio::ZERO),
        one_sec,
    );
    assert!(matches!(
        pace_1s,
        PaceStatus::BurningHot {
            overrun_ratio: Some(overrun_ratio),
            projected_exhaustion_secs: Some(0),
        } if (overrun_ratio - 2.0).abs() < 1e-9
    ));

    // Half-up rounding tie check past 5h warm-up (e = 10% = 30m): 150_005 / 100_000 = 1.50005 -> 1.5001x.
    let half_up = evaluate_pace(
        Ratio::from_parts(150_005, 1_000_000).unwrap_or(Ratio::ZERO),
        Ratio::from_parts(100_000, 1_000_000).unwrap_or(Ratio::ZERO),
        WindowDuration::ROLLING_5H,
    );
    assert!(matches!(
        half_up,
        PaceStatus::BurningHot {
            overrun_ratio: Some(overrun_ratio),
            ..
        } if (overrun_ratio - 1.5001).abs() < 1e-9
    ));

    let max_overrun = evaluate_pace(
        Ratio::from_parts(999_999, 1_000_000).unwrap_or(Ratio::ZERO),
        Ratio::from_parts(1, 1_000_000).unwrap_or(Ratio::ZERO),
        WindowDuration::ROLLING_5H,
    );
    assert!(matches!(
        max_overrun,
        PaceStatus::BurningHot {
            overrun_ratio: Some(overrun_ratio),
            ..
        } if (overrun_ratio - 99.99).abs() < 1e-9
    ));

    // raw_eta < 1.0s -> floors cleanly to 0 without exceeding resets_in_secs
    let subsec = evaluate_pace(
        Ratio::from_parts(999_950, 1_000_000).unwrap_or(Ratio::ZERO),
        Ratio::from_parts(500_000, 1_000_000).unwrap_or(Ratio::ZERO),
        WindowDuration::ROLLING_5H,
    );
    assert!(matches!(
        subsec,
        PaceStatus::BurningHot {
            projected_exhaustion_secs: Some(0),
            ..
        }
    ));
}

#[test]
fn warmup_boundaries_and_fifty_percent_override() -> Result<(), DomainError> {
    let cases = [
        (WindowDuration::ROLLING_5H, 900_u64, 49_999_u64, 50_000_u64),
        (WindowDuration::DAILY_24H, 900_u64, 10_416_u64, 10_417_u64),
        (
            WindowDuration::WEEKLY_7D,
            21_600_u64,
            35_714_u64,
            35_715_u64,
        ),
        (
            WindowDuration::MONTHLY_30D,
            86_400_u64,
            33_333_u64,
            33_334_u64,
        ),
    ];
    for (window, expected_warmup, before_ppm, at_ppm) in cases {
        assert_eq!(warmup_secs_for_window(window), expected_warmup);
        let below_override = Ratio::from_parts(499_999, 1_000_000)?;
        let at_override = Ratio::from_parts(500_000, 1_000_000)?;
        assert_eq!(
            evaluate_pace(
                below_override,
                Ratio::from_parts(before_ppm, 1_000_000)?,
                window
            ),
            PaceStatus::EarlyBurst
        );
        assert!(matches!(
            evaluate_pace(
                below_override,
                Ratio::from_parts(at_ppm, 1_000_000)?,
                window
            ),
            PaceStatus::BurningHot {
                overrun_ratio: Some(_),
                projected_exhaustion_secs: Some(_),
            }
        ));
        assert!(matches!(
            evaluate_pace(
                at_override,
                Ratio::from_parts(before_ppm, 1_000_000)?,
                window
            ),
            PaceStatus::BurningHot {
                overrun_ratio: Some(_),
                projected_exhaustion_secs: Some(_),
            }
        ));
    }
    Ok(())
}

#[test]
fn deterministic_simulation_is_reproducible_and_handles_zero_ticks()
-> Result<(), Box<dyn std::error::Error>> {
    let zero_tick = run_simulation(SimConfig {
        seed: 7,
        ticks: 0,
        step_secs: 300,
    })?;
    assert_eq!(zero_tick.final_snapshot.total_providers, 6);

    let golden = run_simulation(SimConfig {
        seed: 42,
        ticks: 120,
        step_secs: 300,
    })?;
    assert_eq!(golden.resets_observed, 12);
    assert_eq!(golden.burning_hot_events, 471);
    assert_eq!(golden.exhausted_events, 791);

    for seed in [1_u64, 7, 42, 1337, 99_999] {
        let cfg = SimConfig {
            seed,
            ticks: 200,
            step_secs: 600,
        };
        let first = run_simulation(cfg);
        let second = run_simulation(cfg);
        assert_eq!(first, second);
        let report = first?;
        assert!(report.resets_observed > 0);
        assert!(report.burning_hot_events > 0);
        assert!(report.exhausted_events > 0);
        assert_eq!(report.final_snapshot.total_providers, 6);
    }
    Ok(())
}

#[test]
fn bottleneck_prefers_exhausted_longest_lockout_and_smallest_eta()
-> Result<(), Box<dyn std::error::Error>> {
    let claude_w = pace_core::make_quota_window(
        WindowKind::Rolling5h,
        None,
        Ratio::new(0.70)?,
        Some(Ratio::new(0.40)?),
        WindowDuration::ROLLING_5H,
        Some(1_765_000_000),
        None,
        None,
    );

    let codex_w = pace_core::make_quota_window(
        WindowKind::Rolling5h,
        None,
        Ratio::new(0.85)?,
        Some(Ratio::new(0.90)?),
        WindowDuration::ROLLING_5H,
        Some(1_765_000_000),
        None,
        None,
    );

    let providers = vec![
        ProviderSnapshot {
            id: ProviderId::ChatGptPlus,
            display_name: label("ChatGPT Plus"),
            short_code: label("Codex"),
            account_label: None,
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: label("Plus"),
                windows: vec![codex_w],
                sparkline: vec![10, 40, 85],
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        },
        ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: label("Claude Pro"),
            short_code: label("Claude"),
            account_label: Some(label("Personal")),
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: label("Pro"),
                windows: vec![claude_w],
                sparkline: vec![20, 50, 70],
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        },
    ];

    let bottleneck = select_bottleneck(&providers);
    assert!(bottleneck.is_some());
    if let Some(b) = bottleneck {
        assert_eq!(b.provider_id, ProviderId::ClaudePro);
    }

    let dash = build_dashboard(1_765_000_000, providers);
    assert_eq!(dash.active_count, 2);
    assert_eq!(dash.degraded_count, 0);
    Ok(())
}

#[test]
fn bottleneck_exhausted_prefers_longest_lockout() -> Result<(), Box<dyn std::error::Error>> {
    // Two Exhausted windows: prefer the one with longer reset lockout (7d > 5h).
    let rolling_exhausted = QuotaWindow {
        kind: WindowKind::Rolling5h,
        pool_label: None,
        used: Ratio::ONE,
        elapsed: Some(Ratio::new(0.5)?),
        window_secs: WindowDuration::ROLLING_5H,
        resets_in_secs: Some(9_000),
        pace: PaceStatus::Exhausted,
        observed_at_unix_secs: None,
        cost_usd: None,
        budget_usd: None,
        resets_at_unix_secs: None,
        is_local_budget: false,
        local_budget_live: false,
    };
    let weekly_exhausted = QuotaWindow {
        kind: WindowKind::Weekly7d,
        pool_label: Some(label("Claude & GPT")),
        used: Ratio::ONE,
        elapsed: Some(Ratio::new(0.5)?),
        window_secs: WindowDuration::WEEKLY_7D,
        resets_in_secs: Some(302_400),
        pace: PaceStatus::Exhausted,
        observed_at_unix_secs: None,
        cost_usd: None,
        budget_usd: None,
        resets_at_unix_secs: None,
        is_local_budget: false,
        local_budget_live: false,
    };
    let ex_pick = select_bottleneck(&[ProviderSnapshot {
        id: ProviderId::GoogleUltra,
        display_name: label("Google Ultra"),
        short_code: label("Gemini"),
        account_label: None,
        account_active: None,
        source_health: SourceHealth::LiveLocal,
        detected_path: None,
        state: ProviderState::Active {
            plan_label: label("Ultra"),
            windows: vec![rolling_exhausted, weekly_exhausted],
            sparkline: vec![100],
            allowance_history: Vec::new(),
            top_attribution: None,
        },
        last_attempt: None,
        reset_tokens: None,
        quota_model: None,
        credit_balances: Vec::new(),
    }]);
    assert_eq!(ex_pick.map(|b| b.window_kind), Some(WindowKind::Weekly7d));
    Ok(())
}

#[test]
fn bottleneck_tie_break_preserves_first_provider() -> Result<(), Box<dyn std::error::Error>> {
    let rolling_exhausted = QuotaWindow {
        kind: WindowKind::Rolling5h,
        pool_label: None,
        used: Ratio::ONE,
        elapsed: Some(Ratio::new(0.5)?),
        window_secs: WindowDuration::ROLLING_5H,
        resets_in_secs: Some(9_000),
        pace: PaceStatus::Exhausted,
        observed_at_unix_secs: None,
        cost_usd: None,
        budget_usd: None,
        resets_at_unix_secs: None,
        is_local_budget: false,
        local_budget_live: false,
    };

    // Stable tie-break: equal sort keys preserve the earlier provider (`>` rather than `>=`).
    let tied = vec![
        ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: label("Claude Pro"),
            short_code: label("Claude"),
            account_label: None,
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: label("Pro"),
                windows: vec![rolling_exhausted.clone()],
                sparkline: vec![100],
                allowance_history: Vec::new(),
                top_attribution: None,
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
            source_health: SourceHealth::LiveLocal,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: label("Plus"),
                windows: vec![rolling_exhausted],
                sparkline: vec![100],
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        },
    ];
    assert_eq!(
        select_bottleneck(&tied).map(|b| b.provider_id),
        Some(ProviderId::ClaudePro)
    );
    Ok(())
}

fn sample_grok_degraded_for_obs() -> ProviderSnapshot {
    ProviderSnapshot {
        id: ProviderId::GrokUltra,
        display_name: label("Grok Ultra"),
        short_code: label("Grok"),
        account_label: None,
        account_active: None,
        source_health: SourceHealth::ParseError,
        detected_path: Some("/secret/grok".to_owned()),
        state: ProviderState::Degraded {
            reason: label("timed out"),
        },
        last_attempt: None,
        reset_tokens: None,
        quota_model: None,
        credit_balances: Vec::new(),
    }
}

#[test]
fn observation_id_and_extracted_warning_bind_account_and_window()
-> Result<(), Box<dyn std::error::Error>> {
    let now = 1_765_000_000;
    let rolling_window = pace_core::make_quota_window(
        WindowKind::Rolling5h,
        None,
        Ratio::new(0.72)?,
        Some(Ratio::new(0.40)?),
        WindowDuration::ROLLING_5H,
        Some(now),
        None,
        None,
    );
    let weekly_window = pace_core::make_quota_window(
        WindowKind::Weekly7d,
        None,
        Ratio::new(0.25)?,
        Some(Ratio::new(0.50)?),
        WindowDuration::WEEKLY_7D,
        Some(now),
        None,
        None,
    );
    let personal = label("Personal");
    let id_personal = pace_core::compute_observation_id(
        ProviderId::ClaudePro,
        Some(&personal),
        &rolling_window,
        now,
    );
    let id_personal_again = pace_core::compute_observation_id(
        ProviderId::ClaudePro,
        Some(&personal),
        &rolling_window,
        now,
    );
    let id_work = pace_core::compute_observation_id(
        ProviderId::ClaudePro,
        Some(&label("Work")),
        &rolling_window,
        now,
    );
    assert_eq!(id_personal, id_personal_again);
    assert_ne!(id_personal, id_work);
    assert!(id_personal.as_str().starts_with("obs-") && id_personal.as_str().len() == 16);
    assert!(
        id_personal
            .as_str()
            .strip_prefix("obs-")
            .is_some_and(|hex| {
                hex.bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            })
    );
    let snap = build_dashboard(
        now,
        vec![
            ProviderSnapshot {
                id: ProviderId::ClaudePro,
                display_name: label("Claude Pro"),
                short_code: label("Claude"),
                account_label: Some(personal),
                account_active: None,
                source_health: SourceHealth::LiveLocal,
                detected_path: Some("/secret/local/path".to_owned()),
                state: ProviderState::Active {
                    plan_label: label("Claude Pro"),
                    windows: vec![rolling_window.clone(), weekly_window],
                    sparkline: vec![10, 72],
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            },
            sample_grok_degraded_for_obs(),
        ],
    );
    let warning = pace_core::extract_observed_warning(&snap).ok_or("missing warning")?;
    assert_eq!(
        (
            warning.observation_id.clone(),
            warning.provider_id,
            warning.source_health
        ),
        (id_personal, ProviderId::ClaudePro, SourceHealth::LiveLocal)
    );
    assert_eq!(
        warning.account_label.as_ref().map(NonEmptyLabel::as_str),
        Some("Personal")
    );
    let expected_reset = rolling_window.resets_in_secs.map(|r| now + r);
    assert_eq!(
        warning.window,
        rolling_window.with_resets_at(expected_reset)
    );
    assert_eq!(warning.degraded_providers, vec![label("Grok")]);
    assert!(!serde_json::to_string(&warning)?.contains("/secret/"));
    Ok(())
}

#[test]
fn extract_observed_warning_picks_exhausted_among_duplicate_windows()
-> Result<(), Box<dyn std::error::Error>> {
    // Duplicate (kind, pool_label: None) windows must extract the exhausted window, not the first one.
    let low_5h = pace_core::make_quota_window(
        WindowKind::Rolling5h,
        None,
        Ratio::new(0.20)?,
        Some(Ratio::new(0.40)?),
        WindowDuration::ROLLING_5H,
        Some(1_765_000_000),
        None,
        None,
    );
    let exhausted_5h = pace_core::make_quota_window(
        WindowKind::Rolling5h,
        None,
        Ratio::new(1.0)?,
        Some(Ratio::new(0.40)?),
        WindowDuration::ROLLING_5H,
        Some(1_765_000_000),
        None,
        None,
    );
    let dup_snap = build_dashboard(
        1_765_000_000,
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
                windows: vec![low_5h, exhausted_5h],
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
    let dup_warning =
        pace_core::extract_observed_warning(&dup_snap).ok_or("missing dup warning")?;
    assert_eq!(dup_warning.window.used.percent_rounded(), 100);
    assert_eq!(
        Some(dup_warning.observation_id),
        dup_snap.bottleneck.and_then(|b| b.observation_id)
    );
    Ok(())
}

#[test]
fn extract_observed_warning_distinguishes_duplicate_exhausted_lockouts()
-> Result<(), Box<dyn std::error::Error>> {
    // Two exhausted 5h windows with different lockouts get distinct IDs and extract the longer lockout.
    let short_exhausted = pace_core::make_quota_window(
        WindowKind::Rolling5h,
        None,
        Ratio::new(1.0)?,
        Some(Ratio::new(0.80)?),
        WindowDuration::ROLLING_5H,
        Some(1_765_000_000),
        None,
        None,
    );
    let long_exhausted = pace_core::make_quota_window(
        WindowKind::Rolling5h,
        None,
        Ratio::new(1.0)?,
        Some(Ratio::new(0.20)?),
        WindowDuration::ROLLING_5H,
        Some(1_765_000_000),
        None,
        None,
    );
    assert_ne!(
        pace_core::compute_observation_id(
            ProviderId::ClaudePro,
            Some(&label("Personal")),
            &short_exhausted,
            1_765_000_000,
        ),
        pace_core::compute_observation_id(
            ProviderId::ClaudePro,
            Some(&label("Personal")),
            &long_exhausted,
            1_765_000_000,
        )
    );
    let lockout_snap = build_dashboard(
        1_765_000_000,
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
                windows: vec![short_exhausted, long_exhausted.clone()],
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
    let lockout_warn =
        pace_core::extract_observed_warning(&lockout_snap).ok_or("missing lockout warning")?;
    assert_eq!(
        lockout_warn.window.resets_in_secs,
        long_exhausted.resets_in_secs
    );
    Ok(())
}

proptest! {
    /// Differential oracle comparing `evaluate_pace` against exact `u128` rational math.
    #[test]
    fn evaluate_pace_matches_exact_rational_oracle(
        used_raw in 0.0_f64..=1.0,
        elapsed_raw in 0.0_f64..=1.0,
        window_secs in 1_u64..=5_000_000,
    ) {
        let used = Ratio::clamped(used_raw).unwrap_or(Ratio::ZERO);
        let elapsed = Ratio::clamped(elapsed_raw).unwrap_or(Ratio::ZERO);
        let used_ppm = used.to_ppm();
        let elapsed_ppm = elapsed.to_ppm();
        let window = WindowDuration::new(window_secs).unwrap_or(WindowDuration::ROLLING_5H);

        let actual = evaluate_pace(used, elapsed, window);
        let resets = remaining_secs(elapsed, window);
        let expected_resets = if elapsed_ppm >= 1_000_000 {
            0
        } else {
            let w = u128::from(window_secs);
            u64::try_from(w - (u128::from(elapsed_ppm) * w) / 1_000_000).unwrap_or(u64::MAX)
        };
        prop_assert_eq!(resets, expected_resets);
        prop_assert!(resets <= window_secs);

        if used_ppm == 1_000_000 {
            prop_assert_eq!(actual, PaceStatus::Exhausted);
            prop_assert_eq!(used.percent_rounded(), 100);
        } else {
            prop_assert!(used.percent_rounded() <= 99);
            let warmup_secs = u128::from(warmup_secs_for_window(window));
            let in_warmup = elapsed_ppm == 0
                || u128::from(elapsed_ppm) * u128::from(window_secs) < warmup_secs * 1_000_000;
            if used_ppm <= elapsed_ppm {
                match actual {
                    PaceStatus::OnPace { headroom } => {
                        prop_assert_eq!(headroom.to_ppm(), elapsed_ppm - used_ppm);
                    }
                    other => prop_assert!(false, "expected OnPace, got {other:?}"),
                }
            } else if used_ppm < 500_000 && in_warmup {
                prop_assert_eq!(actual, PaceStatus::EarlyBurst);
            } else if elapsed_ppm == 0 {
                prop_assert_eq!(
                    actual,
                    PaceStatus::BurningHot {
                        overrun_ratio: None,
                        projected_exhaustion_secs: None,
                    }
                );
            } else {
                let num = u128::from(1_000_000 - used_ppm)
                    * u128::from(elapsed_ppm)
                    * u128::from(window_secs);
                let den = u128::from(used_ppm) * 1_000_000_u128;
                let exact_eta_u128 = num / den;
                let exact_eta = u64::try_from(exact_eta_u128).unwrap_or(u64::MAX).min(resets.saturating_sub(1));
                let raw_bps = (u128::from(used_ppm) * 10_000 + u128::from(elapsed_ppm) / 2)
                    / u128::from(elapsed_ppm);
                let expected_bps = u32::try_from(raw_bps.clamp(10_001, 999_900)).unwrap_or(999_900);
                let expected_overrun = f64::from(expected_bps) / 10_000.0;

                match actual {
                    PaceStatus::BurningHot {
                        overrun_ratio: Some(overrun_ratio),
                        projected_exhaustion_secs: Some(projected_exhaustion_secs),
                    } => {
                        prop_assert!((overrun_ratio - expected_overrun).abs() < 1e-12);
                        prop_assert_eq!(projected_exhaustion_secs, exact_eta);
                        if resets > 0 {
                            prop_assert!(projected_exhaustion_secs < resets);
                        }
                    }
                    other => prop_assert!(false, "expected BurningHot, got {other:?}"),
                }
            }
        }
    }

    #[test]
    fn dashboard_snapshot_json_roundtrip_preserves_equality(
        used_ppm in 0_u32..=1_000_000,
        elapsed_ppm in 0_u32..=1_000_000,
    ) {
        let used = Ratio::from_parts(u64::from(used_ppm), 1_000_000).unwrap_or(Ratio::ZERO);
        let elapsed = Ratio::from_parts(u64::from(elapsed_ppm), 1_000_000).unwrap_or(Ratio::ZERO);
        let win = pace_core::make_quota_window(
            WindowKind::Rolling5h,
            None,
            used,
            Some(elapsed),
            WindowDuration::ROLLING_5H,
            Some(1_765_000_000),
            Some(UsdAmount::new(1.25).unwrap_or(UsdAmount::ZERO)),
            Some(UsdAmount::new(10.0).unwrap_or(UsdAmount::ZERO)),
        );
        let snapshot = build_dashboard(
            1_765_000_000,
            vec![ProviderSnapshot {
                id: ProviderId::ClaudePro,
                display_name: label("Claude Pro"),
                short_code: label("Claude"),
                account_label: None,
                account_active: None,
                source_health: SourceHealth::LiveLocal,
                detected_path: Some("/tmp/claude".to_owned()),
                state: ProviderState::Active {
                    plan_label: label("Pro"),
                    windows: vec![win],
                    sparkline: vec![10, 20, 30],
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            }],
        );
        let encoded = serde_json::to_string(&snapshot).unwrap_or_default();
        let decoded_res = serde_json::from_str::<DashboardSnapshot>(&encoded);
        prop_assert!(decoded_res.is_ok());
        if let Ok(decoded) = decoded_res {
            prop_assert_eq!(decoded, snapshot);
        }
    }

    #[test]
    fn spend_snapshot_conserves_tokens_monotonic_windows_and_roundtrips(
        days_ago in prop::collection::vec(0_u8..45, 0..24),
        provider_idx in prop::collection::vec(0_usize..5, 24),
        input_k in prop::collection::vec(0_u64..50_000, 24),
        output_k in prop::collection::vec(0_u64..10_000, 24),
        cache_k in prop::collection::vec(0_u64..200_000, 24),
        cache_write_k in prop::collection::vec(0_u64..20_000, 24),
        reasoning_k in prop::collection::vec(0_u64..15_000, 24),
        recent_tokens in 0_u64..500_000,
    ) {
        let now_secs = 1_776_600_000_u64;
        let today_ymd = unix_secs_to_ymd(now_secs, 0);
        let today_days = ymd_to_days_since_epoch(&today_ymd).unwrap_or(20_560);
        let providers = ProviderId::ALL;
        let models = [
            "claude-sonnet-4-6",
            "gpt-5.4",
            "gemini-4-neon",
            "grok-4.7-build",
            "kimi-k2.5",
        ];

        let mut entries = Vec::with_capacity(days_ago.len());
        let mut expected_30d_tokens = 0_u64;
        let mut expected_7d_tokens = 0_u64;
        let mut expected_today_tokens = 0_u64;

        for (i, &ago) in days_ago.iter().enumerate() {
            let p_idx = provider_idx[i];
            let date = days_since_epoch_to_ymd(today_days - i64::from(ago));
            let tokens = TokenCounts {
                input: input_k[i] * 100,
                output: output_k[i] * 100,
                cache_read: cache_k[i] * 100,
                cache_write: cache_write_k[i] * 100,
                reasoning: reasoning_k[i] * 100,
            };
            if ago < 30 {
                expected_30d_tokens = expected_30d_tokens.saturating_add(tokens.total());
            }
            if ago < 7 {
                expected_7d_tokens = expected_7d_tokens.saturating_add(tokens.total());
            }
            if ago == 0 {
                expected_today_tokens = expected_today_tokens.saturating_add(tokens.total());
            }
            entries.push(SpendRollupEntry {
                date,
                provider: providers[p_idx],
                model: label(models[p_idx]),
                project: label("pace"),
                tokens,
                cache_write_1h_tokens: 0,
                reported_cost_microusd: None,
                reported_cost_exact: None,
                estimated_date: false,
            });
        }

        let rate = pace_core::tokens_per_min_over_recent_window(recent_tokens);
        let snap = build_spend_snapshot(now_secs, 0, 30, &entries).with_recent_tokens_per_min(rate);
        prop_assert_eq!(snap.daily.len(), 30);
        prop_assert_eq!(snap.recent_tokens_per_min, rate);
        prop_assert_ne!(snap.recent_tokens_per_min, Some(0));
        prop_assert_eq!(snap.today.total_tokens, expected_today_tokens);
        prop_assert_eq!(snap.last_7d.total_tokens, expected_7d_tokens);
        prop_assert_eq!(snap.period.total_tokens, expected_30d_tokens);
        prop_assert!(snap.today.total_tokens <= snap.last_7d.total_tokens);
        prop_assert!(snap.last_7d.total_tokens <= snap.period.total_tokens);
        prop_assert!(snap.today.cost_usd <= snap.last_7d.cost_usd + 1e-6);
        prop_assert!(snap.last_7d.cost_usd <= snap.period.cost_usd + 1e-6);

        let mut daily_tokens_sum = TokenCounts::default();
        for d in &snap.daily {
            prop_assert_eq!(d.tokens.total(), d.total_tokens);
            daily_tokens_sum = daily_tokens_sum.saturating_add(d.tokens);
        }
        prop_assert_eq!(daily_tokens_sum, snap.period.tokens);
        prop_assert_eq!(daily_tokens_sum.total(), snap.period.total_tokens);

        let sum_provider_tokens: u64 = snap.by_provider.iter().map(|p| p.tokens.total()).sum();
        prop_assert_eq!(sum_provider_tokens, snap.period.total_tokens);

        let encoded = serde_json::to_string(&snap).unwrap_or_default();
        let decoded = serde_json::from_str::<SpendSnapshot>(&encoded);
        prop_assert!(decoded.is_ok());
        if let Ok(d) = decoded {
            prop_assert_eq!(d, snap);
        }
    }
}

#[test]
fn elapsed_only_window_anchors_to_observed_at_across_captures()
-> Result<(), Box<dyn std::error::Error>> {
    let obs_ts = 1_765_000_000;
    let win = pace_core::pacing::make_quota_window(
        WindowKind::Rolling5h,
        None,
        Ratio::new(0.72)?,
        Some(Ratio::new(0.5)?),
        WindowDuration::ROLLING_5H,
        Some(obs_ts),
        None,
        None,
    );
    let provider = || ProviderSnapshot {
        id: ProviderId::ClaudePro,
        display_name: label("Claude Pro"),
        short_code: label("Claude"),
        account_label: Some(label("Personal")),
        account_active: None,
        source_health: SourceHealth::SnapshotCache,
        detected_path: Some("~/.claude".to_owned()),
        state: ProviderState::Active {
            plan_label: label("Claude Pro"),
            windows: vec![win.clone()],
            sparkline: Vec::new(),
            allowance_history: Vec::new(),
            top_attribution: None,
        },
        last_attempt: None,
        reset_tokens: None,
        quota_model: None,
        credit_balances: Vec::new(),
    };
    let s1 = build_dashboard(obs_ts, vec![provider()]);
    let s2 = build_dashboard(obs_ts + 60, vec![provider()]);
    let b1 = s1.bottleneck.as_ref().ok_or("missing b1")?;
    let b2 = s2.bottleneck.as_ref().ok_or("missing b2")?;
    assert_eq!(b1.resets_at_unix_secs, Some(obs_ts + 9_000));
    assert_eq!(b2.resets_at_unix_secs, Some(obs_ts + 9_000));
    assert_eq!(b1.observation_id, b2.observation_id);
    Ok(())
}

const fn obs(
    observed_at_unix_secs: u64,
    used_percent: u8,
    window_kind: Option<WindowKind>,
    resets_at_unix_secs: Option<u64>,
) -> AllowanceObservation {
    AllowanceObservation {
        observed_at_unix_secs,
        used_percent,
        window_kind,
        pool_label: None,
        resets_at_unix_secs,
    }
}

#[test]
fn allowance_history_ring_detects_resets_gaps_and_plateaus()
-> Result<(), Box<dyn std::error::Error>> {
    let mut ring = AllowanceHistoryRing::new();
    let t0 = 1_765_000_000;
    let w5 = Some(WindowKind::Rolling5h);

    // Invalid >100% rejected cleanly without mutating ring.
    assert_eq!(
        ring.record(obs(t0, 120, w5, Some(t0 + 18_000))),
        Err(DomainError::InvalidPercent(120))
    );
    assert!(ring.is_empty());

    // First sample has no reset or gap markers; non-increasing timestamps are ignored.
    assert!(ring.record(obs(t0, 25, w5, Some(t0 + 10_000)))?);
    assert!(!ring.record(obs(t0, 30, w5, Some(t0 + 10_000)))?);
    assert!(!ring.record(obs(t0 - 60, 10, w5, Some(t0 + 10_000)))?);
    assert_eq!(ring.len(), 1);
    assert!(!ring.points()[0].reset_boundary && !ring.points()[0].offline_gap);

    // Reset jitter within tolerance (<= 60s) does NOT falsely mark reset_boundary.
    assert!(ring.record(obs(
        t0 + 300,
        48,
        w5,
        Some(t0 + 10_000 + ALLOWANCE_HISTORY_RESET_JITTER_SECS),
    ))?);
    assert!(!ring.points()[1].reset_boundary && !ring.points()[1].offline_gap);

    // Steady plateau coalesces intermediate identical polls while preserving endpoints.
    assert!(ring.record(obs(t0 + 600, 48, w5, Some(t0 + 10_000)))?);
    assert!(ring.record(obs(t0 + 900, 48, w5, Some(t0 + 10_000)))?);
    assert_eq!(ring.len(), 3);
    assert_eq!(ring.points()[2].observed_at_unix_secs, t0 + 900);

    // Reset boundary detected when resets_at advances beyond jitter (>60s).
    assert!(ring.record(obs(t0 + 1_200, 5, w5, Some(t0 + 28_000)))?);
    assert!(ring.points()[3].reset_boundary && !ring.points()[3].offline_gap);

    // Offline gap detected strictly above ALLOWANCE_HISTORY_OFFLINE_GAP_SECS (> 30m).
    let after_gap = t0 + 1_200 + ALLOWANCE_HISTORY_OFFLINE_GAP_SECS + 1;
    assert!(ring.record(obs(after_gap, 18, w5, Some(t0 + 28_000)))?);
    assert!(!ring.points()[4].reset_boundary && ring.points()[4].offline_gap);

    // Sharp usage drop (>= 15%) marks reset_boundary even without resets_at metadata.
    let mut no_reset_ring = AllowanceHistoryRing::new();
    no_reset_ring.record(obs(t0, 60, w5, None))?;
    no_reset_ring.record(obs(
        t0 + 300,
        60 - ALLOWANCE_HISTORY_RESET_DROP_PCT,
        w5,
        None,
    ))?;
    assert!(no_reset_ring.points()[1].reset_boundary);

    // Switching window_kind does NOT falsely trigger reset_boundary.
    let mut switch_ring = AllowanceHistoryRing::new();
    switch_ring.record(obs(t0, 85, w5, Some(t0 + 5_000)))?;
    switch_ring.record(obs(
        t0 + 300,
        20,
        Some(WindowKind::Weekly7d),
        Some(t0 + 500_000),
    ))?;
    assert!(!switch_ring.points()[1].reset_boundary);
    Ok(())
}

#[test]
fn allowance_history_same_second_upgrade_replaces_matching_cycle_tail_in_place()
-> Result<(), Box<dyn std::error::Error>> {
    let mut ring = AllowanceHistoryRing::new();
    let t0 = 1_765_000_000;
    let reset = t0 + 10_000;
    let w5 = Some(WindowKind::Rolling5h);

    assert!(ring.record_at(obs(t0, 20, w5, Some(reset)), t0)?);
    // Standard record_at still ignores equal timestamps for unrelated providers/scopes.
    assert!(!ring.record_at(obs(t0, 80, w5, Some(reset)), t0)?);
    assert_eq!(ring.points()[0].used_percent, 20);

    // Validated same-second upgrade replaces tail in place within the same reset cycle.
    assert!(ring.record_at_allowing_same_second_upgrade(obs(t0, 80, w5, Some(reset)), t0)?);
    assert_eq!(ring.len(), 1);
    assert_eq!(ring.points()[0].observed_at_unix_secs, t0);
    assert_eq!(ring.points()[0].used_percent, 80);

    // Equal, lower, older, different-cycle, or different-window observations are ignored.
    assert!(!ring.record_at_allowing_same_second_upgrade(obs(t0, 80, w5, Some(reset)), t0)?);
    assert!(!ring.record_at_allowing_same_second_upgrade(obs(t0, 50, w5, Some(reset)), t0)?);
    assert!(!ring.record_at_allowing_same_second_upgrade(obs(t0 - 1, 95, w5, Some(reset)), t0)?);
    assert!(
        !ring.record_at_allowing_same_second_upgrade(obs(t0, 95, w5, Some(reset + 18_000)), t0,)?
    );
    assert!(!ring.record_at_allowing_same_second_upgrade(
        obs(t0, 95, Some(WindowKind::Weekly7d), Some(reset)),
        t0,
    )?);
    assert_eq!(ring.len(), 1);
    assert_eq!(ring.points()[0].used_percent, 80);

    // Strict monotonicity continues to hold on subsequent timestamps.
    assert!(
        ring.record_at_allowing_same_second_upgrade(obs(t0 + 60, 85, w5, Some(reset)), t0 + 60,)?
    );
    assert_eq!(ring.len(), 2);
    assert!(ring.points()[0].observed_at_unix_secs < ring.points()[1].observed_at_unix_secs);
    Ok(())
}

#[test]
fn allowance_history_ring_enforces_bounds_sanitization_and_wire_compat()
-> Result<(), Box<dyn std::error::Error>> {
    let t0 = 1_765_000_000;
    assert_eq!(
        AllowanceHistoryPoint::new(t0, 101, Some(WindowKind::Rolling5h), false, false),
        Err(DomainError::InvalidPercent(101))
    );
    assert!(
        serde_json::from_str::<AllowanceHistoryPoint>(
            r#"{"observed_at_unix_secs":1765000000,"used_percent":101}"#
        )
        .is_err()
    );
    let minimal: AllowanceHistoryPoint =
        serde_json::from_str(r#"{"observed_at_unix_secs":1765000000,"used_percent":42}"#)?;
    assert_eq!(minimal.window_kind, None);
    assert!(!minimal.reset_boundary && !minimal.offline_gap);

    // Wire compatibility: schema_version=2 Active state omits empty allowance_history and deserializes legacy JSON without it.
    let legacy_json = r#"{"status":"active","plan_label":"Claude Pro","windows":[],"sparkline":[10,20],"top_attribution":null}"#;
    let decoded: ProviderState = serde_json::from_str(legacy_json)?;
    assert_eq!(
        decoded,
        ProviderState::Active {
            plan_label: label("Claude Pro"),
            windows: Vec::new(),
            sparkline: vec![10, 20],
            allowance_history: Vec::new(),
            top_attribution: None,
        }
    );
    assert!(!serde_json::to_string(&decoded)?.contains("allowance_history"));

    // Ring bound enforcement + deserialization sanitization of out-of-order / duplicate payloads.
    let mut bounded = AllowanceHistoryRing::new();
    for idx in 0_u64..(MAX_ALLOWANCE_HISTORY_POINTS as u64 + 40) {
        let pct = u8::try_from((idx * 7) % 101).unwrap_or(0);
        bounded.record(obs(t0 + idx * 120, pct, Some(WindowKind::Rolling5h), None))?;
    }
    assert_eq!(bounded.len(), MAX_ALLOWANCE_HISTORY_POINTS);
    for pair in bounded.points().windows(2) {
        assert!(pair[1].observed_at_unix_secs > pair[0].observed_at_unix_secs);
    }

    let unsorted_json = r#"{"points":[
        {"observed_at_unix_secs":200,"used_percent":20},
        {"observed_at_unix_secs":150,"used_percent":10},
        {"observed_at_unix_secs":200,"used_percent":25},
        {"observed_at_unix_secs":300,"used_percent":35}
    ]}"#;
    let sanitized: AllowanceHistoryRing = serde_json::from_str(unsorted_json)?;
    assert_eq!(sanitized.len(), 2);
    assert_eq!(sanitized.points()[0].observed_at_unix_secs, 200);
    assert_eq!(sanitized.points()[1].observed_at_unix_secs, 300);
    Ok(())
}

#[test]
fn allowance_history_ring_ignores_idle_sliding_reset_advance()
-> Result<(), Box<dyn std::error::Error>> {
    let mut ring = AllowanceHistoryRing::new();
    let t0 = 1_765_000_000_u64;
    let w5 = Some(WindowKind::Rolling5h);
    let dur = WindowDuration::ROLLING_5H.as_secs();

    // Idle 0% window reporting a sliding `resets_at = now + 5h` on every poll must never
    // emit false reset boundaries and must coalesce steady 0% plateaus.
    assert!(ring.record(obs(t0, 0, w5, Some(t0 + dur)))?);
    assert!(ring.record(obs(t0 + 300, 0, w5, Some(t0 + 300 + dur)))?);
    assert!(ring.record(obs(t0 + 600, 0, w5, Some(t0 + 600 + dur)))?);
    assert!(ring.record(obs(t0 + 900, 0, w5, Some(t0 + 900 + dur)))?);
    assert_eq!(ring.len(), 2);
    assert!(ring.points().iter().all(|pt| !pt.reset_boundary));
    assert_eq!(ring.points()[1].observed_at_unix_secs, t0 + 900);

    // Even after sleeping past the previous idle `resets_at` while still at 0%, mark offline_gap
    // without a bogus reset_boundary.
    let after_sleep = t0 + dur + 3_600;
    assert!(ring.record(obs(after_sleep, 0, w5, Some(after_sleep + dur)))?);
    assert_eq!(ring.len(), 3);
    assert!(!ring.points()[2].reset_boundary);
    assert!(ring.points()[2].offline_gap);

    // First real usage starting from 0% with a fresh rolling anchor also must not mark a reset.
    let first_use = after_sleep + 300;
    assert!(ring.record(obs(first_use, 12, w5, Some(first_use + dur)))?);
    assert_eq!(ring.len(), 4);
    assert!(!ring.points()[3].reset_boundary);

    // Real reset from active usage (12% -> 0% with advanced resets_at) DOES mark reset_boundary.
    let after_reset = first_use + 600;
    assert!(ring.record(obs(after_reset, 0, w5, Some(after_reset + dur)))?);
    assert_eq!(ring.len(), 5);
    assert!(ring.points()[4].reset_boundary);
    Ok(())
}

#[test]
fn allowance_history_ring_recovers_from_forward_clock_skew()
-> Result<(), Box<dyn std::error::Error>> {
    let mut ring = AllowanceHistoryRing::new();
    let t0 = 1_765_000_000_u64;
    let w5 = Some(WindowKind::Rolling5h);

    assert!(ring.record_at(obs(t0, 20, w5, Some(t0 + 18_000)), t0)?);

    // Bogus future observation beyond skew tolerance is rejected without freezing the ring.
    let bogus_future = t0 + ALLOWANCE_HISTORY_FUTURE_SKEW_SECS + 1_000;
    assert!(!ring.record_at(obs(bogus_future, 90, w5, Some(bogus_future + 18_000)), t0)?);
    assert_eq!(ring.len(), 1);
    assert_eq!(
        ring.record_at(obs(t0 + 60, 101, w5, None), t0 + 60),
        Err(DomainError::InvalidPercent(101))
    );

    // Simulate a forward system clock jump recording a future point, then NTP moving clock back.
    let jumped_now = t0 + 7_200;
    assert!(ring.record_at(
        obs(jumped_now, 65, w5, Some(jumped_now + 18_000)),
        jumped_now
    )?);
    assert_eq!(ring.len(), 2);

    // Once the clock steps back to `t0 + 120`, the stale future point is pruned cleanly and new
    // observations resume recording without freezing or emitting a bogus reset boundary.
    let corrected_now = t0 + 120;
    assert!(ring.record_at(obs(corrected_now, 28, w5, Some(t0 + 18_000)), corrected_now)?);
    assert_eq!(ring.len(), 2);
    assert_eq!(ring.points()[0].observed_at_unix_secs, t0);
    assert_eq!(ring.points()[0].used_percent, 20);
    assert_eq!(ring.points()[1].observed_at_unix_secs, corrected_now);
    assert_eq!(ring.points()[1].used_percent, 28);
    assert!(!ring.points()[1].reset_boundary);
    Ok(())
}

proptest! {
    #[test]
    fn allowance_history_ring_always_bounded_monotonic_and_valid_percent(
        deltas in prop::collection::vec(0_u64..7_200, 1..180),
        percents in prop::collection::vec(0_u8..=100, 180),
    ) {
        let mut ring = AllowanceHistoryRing::new();
        let mut ts = 1_765_000_000_u64;
        for (idx, delta) in deltas.into_iter().enumerate() {
            ts = ts.saturating_add(delta);
            let pct = percents[idx];
            let res = ring.record(AllowanceObservation {
                observed_at_unix_secs: ts,
                used_percent: pct,
                window_kind: Some(WindowKind::Rolling5h),
                pool_label: None,
                resets_at_unix_secs: None,
            });
            prop_assert!(res.is_ok());
            prop_assert!(ring.len() <= MAX_ALLOWANCE_HISTORY_POINTS);
            for pt in ring.points() {
                prop_assert!(pt.used_percent <= 100);
            }
            for pair in ring.points().windows(2) {
                prop_assert!(pair[1].observed_at_unix_secs > pair[0].observed_at_unix_secs);
            }
        }
    }

    #[test]
    fn allowance_history_ring_record_at_preserves_invariants_under_clock_skew(
        steps in prop::collection::vec((-10_000_i64..10_000_i64, -5_000_i64..5_000_i64, 0_u8..=100_u8), 1..160),
    ) {
        let mut ring = AllowanceHistoryRing::new();
        let mut now = 1_765_000_000_u64;
        for (now_delta, obs_offset, pct) in steps {
            now = now.saturating_add_signed(now_delta).max(1_000_000);
            let obs_ts = now.saturating_add_signed(obs_offset);
            let res = ring.record_at(
                AllowanceObservation {
                    observed_at_unix_secs: obs_ts,
                    used_percent: pct,
                    window_kind: Some(WindowKind::Rolling5h),
                    pool_label: None,
                    resets_at_unix_secs: None,
                },
                now,
            );
            prop_assert!(res.is_ok());
            prop_assert!(ring.len() <= MAX_ALLOWANCE_HISTORY_POINTS);
            let max_allowed = now.saturating_add(ALLOWANCE_HISTORY_FUTURE_SKEW_SECS);
            for pt in ring.points() {
                prop_assert!(pt.used_percent <= 100);
                prop_assert!(pt.observed_at_unix_secs <= max_allowed);
            }
            for pair in ring.points().windows(2) {
                prop_assert!(pair[1].observed_at_unix_secs > pair[0].observed_at_unix_secs);
            }
        }
    }

    #[test]
    fn budget_used_ratio_bounds_and_monotonicity(
        sa in 0_u64..=10_000_000_000_000_u64,
        sb in 0_u64..=10_000_000_000_000_u64,
        budget in 1_u64..=10_000_000_000_000_u64,
    ) {
        let (lo, hi) = (sa.min(sb), sa.max(sb));
        let u_lo = UsdAmount::from_tenth_cents(lo).map_err(|e| TestCaseError::fail(e.to_string()))?;
        let u_hi = UsdAmount::from_tenth_cents(hi).map_err(|e| TestCaseError::fail(e.to_string()))?;
        let b = UsdAmount::from_tenth_cents(budget).map_err(|e| TestCaseError::fail(e.to_string()))?;
        let r_lo = budget_used_ratio(u_lo, b).map_err(|e| TestCaseError::fail(e.to_string()))?;
        let r_hi = budget_used_ratio(u_hi, b).map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert!(r_lo <= r_hi);
        prop_assert_eq!(r_lo.to_ppm() == 1_000_000, lo >= budget);
        prop_assert_eq!(r_lo.to_ppm() == 0, lo == 0);
    }

    #[test]
    fn calendar_windows_stay_bounded_and_reset_in_future(
        ts in 0_u64..4_102_444_800_u64,
        offset in -50_400_i32..=50_400_i32,
    ) {
        let (d_elapsed, d_dur, d_reset) = calendar_day_window(ts, offset);
        prop_assert_eq!(d_dur, WindowDuration::DAILY_24H);
        prop_assert!(d_elapsed.to_ppm() < 1_000_000);
        prop_assert!(d_reset > ts && d_reset - ts <= d_dur.as_secs());

        let (m_elapsed, m_dur, m_reset) = calendar_month_window(ts, offset);
        prop_assert!((28 * 86_400..=31 * 86_400).contains(&m_dur.as_secs()));
        prop_assert!(m_elapsed.to_ppm() < 1_000_000);
        prop_assert!(m_reset > ts && m_reset - ts <= m_dur.as_secs());
    }
}

#[test]
fn usd_tenth_cents_and_budget_period_validation() -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(
        UsdAmount::from_tenth_cents(123_456)?.to_tenth_cents(),
        123_456
    );
    assert!(UsdAmount::from_tenth_cents(UsdAmount::MAX_TENTH_CENTS + 1).is_err());

    assert_eq!(BudgetPeriod::parse_str("DAY"), Some(BudgetPeriod::Daily));
    assert_eq!(BudgetPeriod::parse_str("d"), Some(BudgetPeriod::Daily));
    assert_eq!(BudgetPeriod::parse_str("Daily"), Some(BudgetPeriod::Daily));
    assert_eq!(BudgetPeriod::parse_str("mo"), Some(BudgetPeriod::Monthly));
    assert_eq!(BudgetPeriod::parse_str("m"), Some(BudgetPeriod::Monthly));
    assert_eq!(
        BudgetPeriod::parse_str("Monthly"),
        Some(BudgetPeriod::Monthly)
    );
    assert_eq!(BudgetPeriod::parse_str("week"), None);
    assert_eq!(BudgetPeriod::Daily.window_kind(), WindowKind::DailyApi);
    assert_eq!(BudgetPeriod::Monthly.pool_label(), "Monthly budget");
    assert_eq!(BudgetPeriod::Daily.slug(), "day");

    assert_eq!(
        BudgetRule::new(
            ProviderId::ClaudePro,
            None,
            BudgetPeriod::Daily,
            UsdAmount::ZERO
        ),
        Err(DomainError::ZeroBudget)
    );
    assert!(
        serde_json::from_str::<BudgetRule>(
            r#"{"provider_id":"claude","period":"daily","limit_usd":0}"#
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn budget_config_precedence_remove_and_max_cap() -> Result<(), Box<dyn std::error::Error>> {
    let mut cfg = BudgetConfig::default();
    assert_eq!(cfg.schema_version, BUDGET_CONFIG_SCHEMA_VERSION);
    let unscoped_day = BudgetRule::new(
        ProviderId::ClaudePro,
        None,
        BudgetPeriod::Daily,
        UsdAmount::new(10.0)?,
    )?;
    let work_day = BudgetRule::new(
        ProviderId::ClaudePro,
        Some(label("Work")),
        BudgetPeriod::Daily,
        UsdAmount::new(25.0)?,
    )?;
    let unscoped_mo = BudgetRule::new(
        ProviderId::ClaudePro,
        None,
        BudgetPeriod::Monthly,
        UsdAmount::new(100.0)?,
    )?;
    cfg.upsert(unscoped_day)?;
    cfg.upsert(work_day)?;
    cfg.upsert(unscoped_mo)?;

    let work_rules = cfg.rules_for_provider(ProviderId::ClaudePro, Some("Work"));
    assert_eq!(work_rules.len(), 2);
    assert_eq!(work_rules[0].period, BudgetPeriod::Daily);
    assert_eq!(work_rules[0].limit_usd, UsdAmount::new(25.0)?);
    assert_eq!(work_rules[1].period, BudgetPeriod::Monthly);
    assert_eq!(work_rules[1].limit_usd, UsdAmount::new(100.0)?);

    assert_eq!(
        cfg.remove(
            ProviderId::ClaudePro,
            Some("Work"),
            Some(BudgetPeriod::Daily)
        ),
        1
    );
    assert_eq!(
        cfg.rules_for_provider(ProviderId::ClaudePro, Some("Work"))[0].limit_usd,
        UsdAmount::new(10.0)?
    );

    let mut capped = BudgetConfig::default();
    for i in 0..MAX_BUDGET_RULES {
        capped.upsert(BudgetRule::new(
            ProviderId::ClaudePro,
            Some(label(&format!("acct-{i}"))),
            BudgetPeriod::Daily,
            UsdAmount::new(5.0)?,
        )?)?;
    }
    assert!(
        capped
            .upsert(BudgetRule::new(
                ProviderId::ClaudePro,
                Some(label("overflow")),
                BudgetPeriod::Daily,
                UsdAmount::new(5.0)?,
            )?)
            .is_err()
    );
    let mut too_many = serde_json::to_value(&capped)?;
    if let Some(arr) = too_many
        .get_mut("rules")
        .and_then(serde_json::Value::as_array_mut)
    {
        arr.push(serde_json::json!({
            "provider_id": "claude",
            "account_label": "overflow",
            "period": "daily",
            "limit_usd": 5.0
        }));
    }
    assert!(serde_json::from_value::<BudgetConfig>(too_many).is_err());
    Ok(())
}

#[test]
fn provider_aliases_and_descriptors_preserve_wire_ids() -> Result<(), Box<dyn std::error::Error>> {
    let cases = [
        (
            ProviderId::ClaudePro,
            "\"claude_pro\"",
            &["claude", "claude-pro"][..],
        ),
        (
            ProviderId::GoogleUltra,
            "\"google_ultra\"",
            &["google", "gemini", "google-ultra"][..],
        ),
        (
            ProviderId::ChatGptPlus,
            "\"chat_gpt_plus\"",
            &["chatgpt", "codex", "chatgpt-plus", "chatgpt_plus"][..],
        ),
        (
            ProviderId::OpenCodeGo,
            "\"open_code_go\"",
            &["opencode", "opencode-go", "opencode_go"][..],
        ),
        (
            ProviderId::GrokUltra,
            "\"grok_ultra\"",
            &["grok", "grok-ultra"][..],
        ),
        (
            ProviderId::GitHubCopilot,
            "\"git_hub_copilot\"",
            &["copilot", "github-copilot", "github_copilot"][..],
        ),
    ];
    for (id, wire, aliases) in cases {
        assert_eq!(serde_json::to_string(&id)?, wire);
        for alias in aliases {
            assert_eq!(ProviderId::from_cli_slug_or_alias(alias), Some(id));
            assert_eq!(
                serde_json::from_str::<ProviderId>(&format!("\"{alias}\""))?,
                id
            );
        }
        let desc = id.descriptor();
        assert_eq!(
            desc.capabilities.quota_model,
            QuotaModel::SubscriptionWindow
        );
        assert!(desc.capabilities.always_present);
        assert!(desc.capabilities.supports_local_budget);
        assert_eq!(
            desc.capabilities.supports_web_connector,
            id != ProviderId::GitHubCopilot
        );
    }
    assert_eq!(ProviderId::from_cli_slug_or_alias("unknown"), None);
    assert_eq!(ProviderId::CORE, ProviderId::ALL);
    assert_eq!(ProviderId::BUILTIN.len(), 11);
    assert_eq!(ProviderId::OPTIONAL_BUILTIN.len(), 5);
    assert_eq!(&ProviderId::BUILTIN[..6], ProviderId::CORE.as_slice());
    assert_eq!(
        &ProviderId::BUILTIN[6..],
        ProviderId::OPTIONAL_BUILTIN.as_slice()
    );
    Ok(())
}

#[test]
fn optional_builtin_provider_ids_roundtrip_and_enforce_capabilities()
-> Result<(), Box<dyn std::error::Error>> {
    let optional_cases = [
        (
            ProviderId::OpenRouter,
            "openrouter",
            "OpenRouter",
            QuotaModel::CreditBalance,
            &["openrouter", "open-router"][..],
        ),
        (
            ProviderId::Kimi,
            "kimi",
            "Kimi",
            QuotaModel::CreditBalance,
            &["kimi", "kimi-code", "moonshot"][..],
        ),
        (
            ProviderId::DeepSeek,
            "deepseek",
            "DeepSeek",
            QuotaModel::CreditBalance,
            &["deepseek", "deep-seek"][..],
        ),
        (
            ProviderId::Cursor,
            "cursor",
            "Cursor",
            QuotaModel::LocalSessionOnly,
            &["cursor"][..],
        ),
        (
            ProviderId::Aider,
            "aider",
            "Aider",
            QuotaModel::LocalSessionOnly,
            &["aider"][..],
        ),
    ];
    for (id, wire, display, model, aliases) in optional_cases {
        assert_eq!(id.wire_id(), wire);
        assert_eq!(id.cli_slug(), wire);
        assert_eq!(id.display_name(), display);
        assert_eq!(id.short_code(), display);
        assert_eq!(serde_json::to_string(&id)?, format!("\"{wire}\""));
        assert_eq!(
            serde_json::from_str::<ProviderId>(&format!("\"{wire}\""))?,
            id
        );
        for alias in aliases {
            assert_eq!(ProviderId::from_cli_slug_or_alias(alias), Some(id));
        }
        let desc = id.descriptor();
        assert_eq!(desc.capabilities, id.capabilities());
        assert_eq!(desc.capabilities.quota_model, model);
        assert!(!desc.capabilities.always_present);
        assert!(!desc.capabilities.supports_web_connector);
        assert!(desc.capabilities.supports_multi_account);
        let expects_local_budget = matches!(
            id,
            ProviderId::Kimi | ProviderId::Cursor | ProviderId::Aider
        );
        assert_eq!(
            desc.capabilities.supports_local_budget,
            expects_local_budget
        );
    }
    Ok(())
}

#[test]
fn custom_provider_id_validates_roundtrips_and_rejects_bad_inputs()
-> Result<(), Box<dyn std::error::Error>> {
    let custom = CustomProviderId::new("my-api_2")?;
    assert_eq!(custom.slug(), "my-api_2");
    assert_eq!(custom.wire_id(), "custom:my-api_2");
    assert_eq!(custom.to_string(), "custom:my-api_2");
    assert_eq!(CustomProviderId::from_wire("custom:my-api_2")?, custom);
    assert_eq!(serde_json::to_string(&custom)?, "\"custom:my-api_2\"");
    assert_eq!(
        serde_json::from_str::<CustomProviderId>("\"custom:my-api_2\"")?,
        custom
    );
    let custom_id = ProviderId::Custom(custom);
    let copied = custom_id;
    assert_eq!(copied, custom_id);
    assert_eq!(custom_id.wire_id(), "custom:my-api_2");
    assert_eq!(custom_id.cli_slug(), "custom:my-api_2");
    assert_eq!(custom_id.display_name(), "my-api_2");
    assert_eq!(custom_id.short_code(), "my-api_2");
    assert_eq!(serde_json::to_string(&custom_id)?, "\"custom:my-api_2\"");
    assert_eq!(
        serde_json::from_str::<ProviderId>("\"custom:my-api_2\"")?,
        custom_id
    );
    assert_eq!(
        ProviderId::from_cli_slug_or_alias("custom:my-api_2"),
        Some(custom_id)
    );
    let custom_desc = custom_id.descriptor();
    assert_eq!(custom_desc.capabilities, custom_id.capabilities());
    assert_eq!(
        custom_desc.capabilities.quota_model,
        QuotaModel::CreditBalance
    );
    assert!(!custom_desc.capabilities.always_present);
    assert!(!custom_desc.capabilities.supports_web_connector);
    assert!(custom_desc.capabilities.supports_multi_account);
    assert!(!custom_desc.capabilities.supports_local_budget);
    assert_eq!(custom_desc.display_name.as_ref(), "my-api_2");
    assert_eq!(custom_desc.short_code.as_ref(), "my-api_2");
    assert_eq!(custom_desc.cli_slug.as_ref(), "custom:my-api_2");

    let bad_slugs = [
        "",
        "a",
        "-bad",
        "_bad",
        "Bad",
        "foo bar",
        "foo/bar",
        "../etc",
        "foo\\bar",
        "foo:bar",
        "foo.bar",
        "custom:nested",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        " my-api",
        "my-api ",
    ];
    for bad in bad_slugs {
        assert!(
            matches!(
                CustomProviderId::new(bad),
                Err(DomainError::InvalidProviderId(_))
            ),
            "expected slug `{bad}` to be rejected"
        );
        let wire = format!("custom:{bad}");
        assert!(
            matches!(
                CustomProviderId::from_wire(&wire),
                Err(DomainError::InvalidProviderId(_))
            ),
            "expected wire `{wire}` to be rejected"
        );
        assert_eq!(ProviderId::from_cli_slug_or_alias(&wire), None);
        assert!(serde_json::from_str::<ProviderId>(&format!("\"{wire}\"")).is_err());
    }
    assert!(CustomProviderId::from_wire("my-api").is_err());
    assert!(ProviderId::from_cli_slug_or_alias(" custom:my-api ").is_none());
    assert!(ProviderId::from_cli_slug_or_alias("CUSTOM:my-api").is_none());
    Ok(())
}

proptest! {
    #[test]
    fn custom_provider_id_accepts_valid_ascii_slugs(slug in "[a-z0-9][a-z0-9_-]{1,31}") {
        let parsed = CustomProviderId::new(&slug);
        prop_assert!(parsed.is_ok());
        if let Ok(id) = parsed {
            let expected_wire = format!("custom:{slug}");
            prop_assert_eq!(id.slug(), slug.as_str());
            prop_assert_eq!(id.wire_id(), expected_wire.as_str());
            prop_assert_eq!(CustomProviderId::from_wire(&expected_wire), Ok(id));
            prop_assert_eq!(ProviderId::from_cli_slug_or_alias(&expected_wire), Some(ProviderId::Custom(id)));
        }
    }
}

#[test]
fn calendar_windows_handle_leap_years_rollovers_offsets_and_u64_max()
-> Result<(), Box<dyn std::error::Error>> {
    let ymd_ts = |ymd: &str, hour: u64| -> Result<u64, Box<dyn std::error::Error>> {
        let days = ymd_to_days_since_epoch(ymd).ok_or("bad ymd")?;
        Ok(u64::try_from(days)? * 86_400 + hour * 3_600)
    };
    let (_, feb_2000, r_2000) = calendar_month_window(ymd_ts("2000-02-15", 0)?, 0);
    assert_eq!(feb_2000.as_secs(), 29 * 86_400);
    assert_eq!(unix_secs_to_ymd(r_2000, 0), "2000-03-01");

    let (_, feb_2024, r_2024) = calendar_month_window(ymd_ts("2024-02-28", 12)?, 0);
    assert_eq!(feb_2024.as_secs(), 29 * 86_400);
    assert_eq!(unix_secs_to_ymd(r_2024, 0), "2024-03-01");

    let (_, feb_2100, r_2100) = calendar_month_window(ymd_ts("2100-02-28", 12)?, 0);
    assert_eq!(feb_2100.as_secs(), 28 * 86_400);
    assert_eq!(unix_secs_to_ymd(r_2100, 0), "2100-03-01");

    let (_, jan_dur, jan_reset) = calendar_month_window(ymd_ts("2025-01-31", 23)?, 0);
    assert_eq!(jan_dur.as_secs(), 31 * 86_400);
    assert_eq!(unix_secs_to_ymd(jan_reset, 0), "2025-02-01");

    let (_, dec_dur, dec_reset) = calendar_month_window(ymd_ts("2025-12-31", 20)?, 0);
    assert_eq!(dec_dur.as_secs(), 31 * 86_400);
    assert_eq!(unix_secs_to_ymd(dec_reset, 0), "2026-01-01");

    // 2025-01-31 20:00 UTC in UTC+9 is 2025-02-01 05:00 local (28-day February).
    let (_, feb_shifted, _) = calendar_month_window(ymd_ts("2025-01-31", 20)?, 9 * 3_600);
    assert_eq!(feb_shifted.as_secs(), 28 * 86_400);
    // 2025-02-01 02:00 UTC in UTC-5 is 2025-01-31 21:00 local (31-day January).
    let (_, jan_shifted, _) = calendar_month_window(ymd_ts("2025-02-01", 2)?, -5 * 3_600);
    assert_eq!(jan_shifted.as_secs(), 31 * 86_400);

    // Extreme timestamp fallback never panics.
    let (ext_el, ext_dur, _) = calendar_month_window(u64::MAX, 0);
    assert_eq!(ext_dur, WindowDuration::MONTHLY_30D);
    assert!(ext_el.to_ppm() < 1_000_000);

    assert_eq!(
        budget_used_ratio(UsdAmount::new(1.0)?, UsdAmount::ZERO),
        Err(DomainError::ZeroDenominator)
    );
    let win = make_budget_quota_window(
        UsdAmount::new(5.0)?,
        UsdAmount::new(10.0)?,
        BudgetPeriod::Daily,
        None,
        ymd_ts("2025-06-10", 12)?,
        0,
        Some(ymd_ts("2025-06-10", 12)?),
    )?;
    assert_eq!(win.cost_usd, Some(UsdAmount::new(5.0)?));
    assert_eq!(win.budget_usd, Some(UsdAmount::new(10.0)?));
    assert_eq!(
        win.pool_label.as_ref().map(NonEmptyLabel::as_str),
        Some("Daily budget")
    );
    assert_eq!(win.resets_at_unix_secs, Some(ymd_ts("2025-06-11", 0)?));
    Ok(())
}

#[derive(serde::Deserialize)]
struct RankingFixtureWindow {
    kind: WindowKind,
    used_ppm: u64,
    elapsed_ppm: Option<u64>,
    window_secs: u64,
    resets_in_secs: Option<u64>,
    resets_at_unix_secs: Option<u64>,
    observed_at: u64,
    is_local_budget: bool,
    override_eta_secs: Option<u64>,
    override_overrun: Option<f64>,
}

#[derive(serde::Deserialize)]
struct RankingFixtureProvider {
    id: ProviderId,
    account_label: Option<String>,
    account_active: Option<bool>,
    source_health: SourceHealth,
    windows: Vec<RankingFixtureWindow>,
}

#[derive(serde::Deserialize)]
struct RankingFixtureCase {
    name: String,
    captured_at: u64,
    eval_now: u64,
    expected_provider: ProviderId,
    expected_account: Option<String>,
    expected_window_kind: WindowKind,
    providers: Vec<RankingFixtureProvider>,
}

#[test]
fn bottleneck_ranking_matches_shared_parity_fixture() -> Result<(), Box<dyn std::error::Error>> {
    let raw = include_str!("fixtures/bottleneck_ranking_cases.json");
    let cases: Vec<RankingFixtureCase> = serde_json::from_str(raw)?;
    assert_eq!(cases.len(), 19);

    for tc in cases {
        let mut snaps = Vec::with_capacity(tc.providers.len());
        for p in tc.providers {
            let mut wins = Vec::with_capacity(p.windows.len());
            for w in p.windows {
                let mut qw = pace_core::make_quota_window(
                    w.kind,
                    None,
                    Ratio::from_parts(w.used_ppm, 1_000_000)?,
                    w.elapsed_ppm
                        .map(|e| Ratio::from_parts(e, 1_000_000))
                        .transpose()?,
                    WindowDuration::new(w.window_secs)?,
                    Some(w.observed_at),
                    None,
                    None,
                )
                .with_local_budget(w.is_local_budget)
                .with_local_budget_live(w.is_local_budget);
                qw.resets_in_secs = w.resets_in_secs;
                qw.resets_at_unix_secs = w.resets_at_unix_secs;
                if let (Some(eta), Some(overrun)) = (w.override_eta_secs, w.override_overrun) {
                    qw.pace = PaceStatus::BurningHot {
                        overrun_ratio: Some(overrun),
                        projected_exhaustion_secs: Some(eta),
                    };
                }
                wins.push(qw);
            }
            snaps.push(ProviderSnapshot {
                id: p.id,
                display_name: label(p.id.display_name()),
                short_code: label(p.id.short_code()),
                account_label: p.account_label.as_deref().map(label),
                account_active: p.account_active,
                source_health: p.source_health,
                detected_path: None,
                state: ProviderState::Active {
                    plan_label: label(p.id.display_name()),
                    windows: wins,
                    sparkline: Vec::new(),
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            });
        }
        let picked = pace_core::select_bottleneck_evaluated_at(tc.captured_at, tc.eval_now, &snaps)
            .ok_or_else(|| format!("missing bottleneck for case {}", tc.name))?;
        assert_eq!(picked.provider_id, tc.expected_provider, "case {}", tc.name);
        assert_eq!(
            picked.account_label.as_ref().map(NonEmptyLabel::as_str),
            tc.expected_account.as_deref(),
            "case {}",
            tc.name
        );
        assert_eq!(
            picked.window_kind, tc.expected_window_kind,
            "case {}",
            tc.name
        );
    }
    Ok(())
}

#[test]
fn fleet_simulation_enforces_ranking_invariants_across_seeds()
-> Result<(), Box<dyn std::error::Error>> {
    for seed in [1_u64, 7, 42, 1337, 99_999] {
        let cfg = SimConfig {
            seed,
            ticks: 120,
            step_secs: 600,
        };
        let first = pace_core::run_fleet_simulation(cfg)?;
        let second = pace_core::run_fleet_simulation(cfg)?;
        assert_eq!(first, second);
        assert!(first.resets_observed > 0);
        assert_eq!(first.final_snapshot.total_providers, 7);
    }
    Ok(())
}

fn sample_rate_window(
    kind: WindowKind,
    used_ppm: u64,
    elapsed_ppm: Option<u64>,
    w_secs: u64,
    resets: Option<u64>,
) -> Result<QuotaWindow, DomainError> {
    let mut w = pace_core::make_quota_window(
        kind,
        None,
        Ratio::from_parts(used_ppm, 1_000_000)?,
        elapsed_ppm
            .map(|e| Ratio::from_parts(e, 1_000_000))
            .transpose()?,
        WindowDuration::new(w_secs)?,
        Some(1_765_000_000),
        None,
        None,
    );
    w.resets_in_secs = resets;
    Ok(w)
}

#[test]
fn format_sustainable_burn_rate_examples_match_ts() -> Result<(), Box<dyn std::error::Error>> {
    let now = 1_765_000_000;
    let formatted = [
        (
            WindowKind::Rolling5h,
            720_000,
            Some(400_000),
            18_000,
            Some(10_800),
            Some("9.3%/hr"),
        ),
        (
            WindowKind::DailyApi,
            500_000,
            Some(500_000),
            86_400,
            Some(43_200),
            Some("4.1%/hr"),
        ),
        (
            WindowKind::Weekly7d,
            390_000,
            Some(500_000),
            604_800,
            Some(302_400),
            Some("17%/d"),
        ),
        (
            WindowKind::Monthly,
            420_000,
            Some(500_000),
            2_592_000,
            Some(1_296_000),
            Some("3.8%/d"),
        ),
        (
            WindowKind::Weekly7d,
            800_000,
            Some(976_190),
            604_800,
            Some(14_400),
            Some("5%/hr"),
        ),
        (
            WindowKind::Rolling5h,
            700_000,
            Some(850_000),
            18_000,
            Some(2_700),
            None,
        ),
        (
            WindowKind::Rolling5h,
            999_500,
            Some(500_000),
            18_000,
            Some(9_000),
            Some("<0.1%/hr"),
        ),
        (WindowKind::Weekly7d, 500_000, None, 604_800, None, None),
        (WindowKind::Balance, 500_000, None, 2_592_000, None, None),
        (
            WindowKind::Rolling5h,
            1_000_000,
            Some(800_000),
            18_000,
            Some(3_600),
            None,
        ),
    ];
    for (kind, used, elapsed, w_secs, resets, expected) in formatted {
        let win = sample_rate_window(kind, used, elapsed, w_secs, resets)?;
        assert_eq!(format_sustainable_burn_rate(&win, now).as_deref(), expected);
    }
    assert_eq!(
        format_on_pace_verdict(Ratio::from_parts(8_000, 1_000_000)?),
        "on pace (+1%)"
    );
    assert_eq!(
        format_on_pace_verdict(Ratio::from_parts(4_000, 1_000_000)?),
        "on pace"
    );
    Ok(())
}

proptest! {
    #[test]
    fn sustainable_burn_rate_conserves_remaining_quota_and_never_fabricates(
        used_ppm in 0_u32..=1_000_000,
        window_secs in 1_u64..=5_000_000,
        resets in 0_u64..=5_000_000,
    ) {
        let used = Ratio::from_parts(u64::from(used_ppm), 1_000_000).unwrap_or(Ratio::ZERO);
        let window = WindowDuration::new(window_secs).unwrap_or(WindowDuration::ROLLING_5H);
        let clamped_resets = resets.min(window_secs);
        prop_assert_eq!(
            sustainable_burn_rate(used, None, Some(clamped_resets), window, WindowKind::Rolling5h),
            None
        );
        prop_assert_eq!(
            sustainable_burn_rate(used, Some(Ratio::ZERO), Some(clamped_resets), window, WindowKind::Balance),
            None
        );
        let actual = sustainable_burn_rate(
            used,
            Some(Ratio::ZERO),
            Some(clamped_resets),
            window,
            WindowKind::Rolling5h,
        );
        if used_ppm >= 1_000_000 || clamped_resets == 0 {
            prop_assert_eq!(actual, None);
        } else {
            let rate = actual.ok_or_else(|| proptest::test_runner::TestCaseError::fail("expected Some"))?;
            let remaining = u128::from(1_000_000_u32 - used_ppm);
            let eff_unit = u128::from(rate.unit.secs()).min(u128::from(clamped_resets));
            prop_assert!(u128::from(rate.ppm_per_unit) <= remaining);
            prop_assert!(
                u128::from(rate.ppm_per_unit) * u128::from(clamped_resets) <= remaining * eff_unit
            );
            if used_ppm + 1 < 1_000_000 {
                let higher = Ratio::from_parts(u64::from(used_ppm + 1), 1_000_000).unwrap_or(Ratio::ONE);
                if let Some(next_rate) = sustainable_burn_rate(
                    higher,
                    Some(Ratio::ZERO),
                    Some(clamped_resets),
                    window,
                    WindowKind::Rolling5h,
                ) {
                    prop_assert!(next_rate.ppm_per_unit <= rate.ppm_per_unit);
                }
            }
        }
    }
}
