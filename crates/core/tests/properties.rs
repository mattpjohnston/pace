use pace_core::{
    DashboardSnapshot, DomainError, NonEmptyLabel, PaceStatus, ProviderId, ProviderSnapshot,
    ProviderState, QuotaWindow, Ratio, SimConfig, SourceHealth, UsdAmount, WindowDuration,
    WindowKind, build_dashboard, evaluate_pace, remaining_secs, run_simulation, select_bottleneck,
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

    // PaceStatus::BurningHot rejects illegal overrun_ratio on deserialize.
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

    // Sub-100% ratios never round up to 100% while not exhausted.
    let near_full = Ratio::new(0.996)?;
    assert_eq!(near_full.percent_rounded(), 99);
    assert_eq!(Ratio::ONE.percent_rounded(), 100);

    assert!(serde_json::from_str::<Ratio>("1.5").is_err());
    assert!(serde_json::from_str::<UsdAmount>("-1.0").is_err());
    assert!(serde_json::from_str::<WindowDuration>("0").is_err());
    assert!(serde_json::from_str::<NonEmptyLabel>("\"   \"").is_err());
    Ok(())
}

#[test]
fn edge_cases_for_zero_elapsed_one_sec_window_and_subsecond_eta() {
    // e == 0, u > 0 -> BurningHot with bounded overrun_ratio and eta == 0
    let burst = evaluate_pace(
        Ratio::from_parts(250_000, 1_000_000).unwrap_or(Ratio::ZERO),
        Ratio::ZERO,
        WindowDuration::MONTHLY_30D,
    );
    assert!(matches!(
        burst,
        PaceStatus::BurningHot {
            overrun_ratio,
            projected_exhaustion_secs: 0,
        } if overrun_ratio <= 99.99
    ));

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
            projected_exhaustion_secs: 0,
            ..
        }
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
            projected_exhaustion_secs: 0,
            ..
        }
    ));
}

#[test]
fn deterministic_simulation_is_reproducible_and_handles_zero_ticks()
-> Result<(), Box<dyn std::error::Error>> {
    let zero_tick = run_simulation(SimConfig {
        seed: 7,
        ticks: 0,
        step_secs: 300,
    })?;
    assert_eq!(zero_tick.final_snapshot.total_providers, 5);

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
        assert!(report.exhausted_events > 0);
        assert_eq!(report.final_snapshot.total_providers, 5);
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
            source_health: SourceHealth::LiveLocal,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: label("Plus"),
                windows: vec![codex_w],
                sparkline: vec![10, 40, 85],
                top_attribution: None,
            },
        },
        ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: label("Claude Pro"),
            short_code: label("Claude"),
            source_health: SourceHealth::LiveLocal,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: label("Pro"),
                windows: vec![claude_w],
                sparkline: vec![20, 50, 70],
                top_attribution: None,
            },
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
    };
    let weekly_exhausted = QuotaWindow {
        kind: WindowKind::Weekly7d,
        pool_label: Some(label("3P")),
        used: Ratio::ONE,
        elapsed: Some(Ratio::new(0.5)?),
        window_secs: WindowDuration::WEEKLY_7D,
        resets_in_secs: Some(302_400),
        pace: PaceStatus::Exhausted,
        observed_at_unix_secs: None,
        cost_usd: None,
        budget_usd: None,
    };
    let ex_pick = select_bottleneck(&[ProviderSnapshot {
        id: ProviderId::GoogleUltra,
        display_name: label("Google Ultra"),
        short_code: label("Gemini"),
        source_health: SourceHealth::LiveLocal,
        detected_path: None,
        state: ProviderState::Active {
            plan_label: label("Ultra"),
            windows: vec![rolling_exhausted, weekly_exhausted],
            sparkline: vec![100],
            top_attribution: None,
        },
    }]);
    assert_eq!(ex_pick.map(|b| b.window_kind), Some(WindowKind::Weekly7d));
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
            if elapsed_ppm == 0 {
                if used_ppm == 0 {
                    match actual {
                        PaceStatus::OnPace { headroom } => prop_assert_eq!(headroom.to_ppm(), 0),
                        other => prop_assert!(false, "expected OnPace at (0,0), got {other:?}"),
                    }
                } else {
                    match actual {
                        PaceStatus::BurningHot { overrun_ratio, projected_exhaustion_secs } => {
                            prop_assert!((1.0001..=99.99).contains(&overrun_ratio));
                            prop_assert_eq!(projected_exhaustion_secs, 0);
                        }
                        other => prop_assert!(false, "expected BurningHot at (u>0, 0), got {other:?}"),
                    }
                }
            } else if used_ppm <= elapsed_ppm {
                match actual {
                    PaceStatus::OnPace { headroom } => {
                        prop_assert_eq!(headroom.to_ppm(), elapsed_ppm - used_ppm);
                    }
                    other => prop_assert!(false, "expected OnPace, got {other:?}"),
                }
            } else {
                let num = u128::from(1_000_000 - used_ppm)
                    * u128::from(elapsed_ppm)
                    * u128::from(window_secs);
                let den = u128::from(used_ppm) * 1_000_000_u128;
                let exact_eta_u128 = num / den;
                let exact_eta = u64::try_from(exact_eta_u128).unwrap_or(u64::MAX).min(resets.saturating_sub(1));

                match actual {
                    PaceStatus::BurningHot { overrun_ratio, projected_exhaustion_secs } => {
                        prop_assert!(overrun_ratio.is_finite() && overrun_ratio > 1.0);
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
                source_health: SourceHealth::LiveLocal,
                detected_path: Some("/tmp/claude".to_owned()),
                state: ProviderState::Active {
                    plan_label: label("Pro"),
                    windows: vec![win],
                    sparkline: vec![10, 20, 30],
                    top_attribution: None,
                },
            }],
        );
        let encoded = serde_json::to_string(&snapshot).unwrap_or_default();
        let decoded_res = serde_json::from_str::<DashboardSnapshot>(&encoded);
        prop_assert!(decoded_res.is_ok());
        if let Ok(decoded) = decoded_res {
            prop_assert_eq!(decoded, snapshot);
        }
    }
}
