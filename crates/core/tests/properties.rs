use pace_core::{
    DashboardSnapshot, DomainError, NonEmptyLabel, PaceStatus, ProviderId, ProviderSnapshot,
    ProviderState, QuotaWindow, Ratio, Redacted, SimConfig, SourceHealth, WindowDuration,
    WindowKind, build_dashboard, evaluate_pace, remaining_secs, run_simulation, select_bottleneck,
};
use proptest::prelude::*;

fn label(s: &str) -> NonEmptyLabel {
    NonEmptyLabel::new(s).unwrap_or_else(|_| NonEmptyLabel::fallback())
}

#[test]
fn redacted_never_reveals_secret_in_debug_or_display() {
    let secret = Redacted::new("sk-ant-oat01-super-secret-token");
    assert_eq!(format!("{secret}"), "[REDACTED]");
    assert_eq!(format!("{secret:?}"), "[REDACTED]");
    assert!(secret.is_present());
}

#[test]
fn ratio_rejects_illegal_states_and_invalid_json() {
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

    let bad_json = serde_json::from_str::<Ratio>("1.5");
    assert!(bad_json.is_err());
    let blank_label = serde_json::from_str::<NonEmptyLabel>("\"   \"");
    assert!(blank_label.is_err());
}

#[test]
fn deterministic_simulation_is_reproducible_and_invariant_clean()
-> Result<(), Box<dyn std::error::Error>> {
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
        assert_eq!(report.final_snapshot.total_providers, 5);
    }
    Ok(())
}

#[test]
fn bottleneck_prefers_exhausted_then_smallest_eta_burning_hot()
-> Result<(), Box<dyn std::error::Error>> {
    let claude_w = QuotaWindow {
        kind: WindowKind::Rolling5h,
        used: Ratio::new(0.70)?,
        elapsed: Ratio::new(0.40)?,
        window_secs: 18_000,
        resets_in_secs: remaining_secs(Ratio::new(0.40)?, WindowDuration::ROLLING_5H),
        pace: evaluate_pace(
            Ratio::new(0.70)?,
            Ratio::new(0.40)?,
            WindowDuration::ROLLING_5H,
        ),
        cost_usd: None,
        budget_usd: None,
    };

    let codex_w = QuotaWindow {
        kind: WindowKind::Rolling5h,
        used: Ratio::new(0.85)?,
        elapsed: Ratio::new(0.90)?,
        window_secs: 18_000,
        resets_in_secs: remaining_secs(Ratio::new(0.90)?, WindowDuration::ROLLING_5H),
        pace: evaluate_pace(
            Ratio::new(0.85)?,
            Ratio::new(0.90)?,
            WindowDuration::ROLLING_5H,
        ),
        cost_usd: None,
        budget_usd: None,
    };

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
    Ok(())
}

proptest! {
    /// Differential oracle comparing floating-point `evaluate_pace` against exact `u128` rational math.
    #[test]
    fn evaluate_pace_matches_exact_rational_oracle(
        used_ppm in 0_u32..=1_000_000,
        elapsed_ppm in 0_u32..=1_000_000,
        window_secs in 60_u64..=2_592_000,
    ) {
        let used = Ratio::from_parts(u64::from(used_ppm), 1_000_000).unwrap_or(Ratio::ZERO);
        let elapsed = Ratio::from_parts(u64::from(elapsed_ppm), 1_000_000).unwrap_or(Ratio::ZERO);
        let window = WindowDuration::new(window_secs).unwrap_or(WindowDuration::ROLLING_5H);

        let actual = evaluate_pace(used, elapsed, window);
        let resets = remaining_secs(elapsed, window);
        prop_assert!(resets <= window_secs);

        if used_ppm == 1_000_000 {
            prop_assert_eq!(actual, PaceStatus::Exhausted);
        } else if elapsed_ppm == 0 {
            if used_ppm == 0 {
                match actual {
                    PaceStatus::OnPace { headroom } => prop_assert!(headroom.get() <= 0.000_001),
                    other => prop_assert!(false, "expected OnPace at (0,0), got {other:?}"),
                }
            } else {
                match actual {
                    PaceStatus::BurningHot { projected_exhaustion_secs, .. } => {
                        prop_assert_eq!(projected_exhaustion_secs, 0);
                    }
                    other => prop_assert!(false, "expected BurningHot at (u>0, 0), got {other:?}"),
                }
            }
        } else if used_ppm <= elapsed_ppm {
            match actual {
                PaceStatus::OnPace { headroom } => {
                    let expected_headroom = f64::from(elapsed_ppm - used_ppm) / 1_000_000.0;
                    prop_assert!((headroom.get() - expected_headroom).abs() < 1e-5);
                }
                other => prop_assert!(false, "expected OnPace, got {other:?}"),
            }
        } else {
            // Exact u128 rational ETA: floor(((1 - u) * e * W) / u)
            let num = u128::from(1_000_000 - used_ppm)
                * u128::from(elapsed_ppm)
                * u128::from(window_secs);
            let den = u128::from(used_ppm) * 1_000_000_u128;
            let exact_eta_u128 = num / den;
            let exact_eta = u64::try_from(exact_eta_u128).unwrap_or(u64::MAX).min(resets.saturating_sub(1));

            match actual {
                PaceStatus::BurningHot { overrun_ratio, projected_exhaustion_secs } => {
                    prop_assert!(overrun_ratio.is_finite() && overrun_ratio > 1.0);
                    prop_assert!(projected_exhaustion_secs <= resets);
                    // Allow +-1 second tolerance only from f64 rounding vs exact u128 integer division.
                    let diff = projected_exhaustion_secs.abs_diff(exact_eta);
                    prop_assert!(diff <= 1, "eta={projected_exhaustion_secs}, exact={exact_eta}");
                }
                other => prop_assert!(false, "expected BurningHot, got {other:?}"),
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
        let win = pace_core::pacing::make_quota_window(
            WindowKind::Rolling5h,
            used,
            elapsed,
            WindowDuration::ROLLING_5H,
            Some(1.25),
            Some(10.0),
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
