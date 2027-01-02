use clap::ValueEnum;
use pace_core::{
    CustomProviderId, DashboardSnapshot, PaceStatus, ProviderId, ProviderState, QuotaWindow,
    summarize_snapshot_freshness,
};

/// Process exit code returned by `pace status` when an opt-in preflight gate trips.
pub const PREFLIGHT_TRIPPED_EXIT_CODE: u8 = 3;

/// Opt-in conditions passed to `pace status --fail-on`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum FailOnCondition {
    /// Trip when any eligible active quota window is `exhausted`.
    Exhausted,
    /// Trip when any eligible active quota window is `burning_hot` or `exhausted`.
    Hot,
    /// Trip when any provider is in the `degraded` state.
    Degraded,
    /// Trip when any non-degraded provider is stale or has a failing `last_attempt`.
    Stale,
}

/// Opt-in preflight evaluation policy for `pace status`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatusPreflightPolicy {
    /// Conditions that trigger exit code `3` when present (OR semantics).
    pub fail_on: Vec<FailOnCondition>,
    /// Inclusive percentage threshold (`1..=100`) triggering exit code `3` on eligible windows.
    pub max_used_pct: Option<u8>,
}

impl StatusPreflightPolicy {
    /// Returns `true` when at least one preflight gate is configured.
    #[must_use]
    pub const fn is_enabled(&self) -> bool {
        !self.fail_on.is_empty() || self.max_used_pct.is_some()
    }
}

/// First preflight gate tripped in deterministic severity order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreflightTripReason {
    /// At least one eligible active quota window is `exhausted`.
    Exhausted,
    /// At least one eligible active quota window is `burning_hot` (or `exhausted`).
    Hot,
    /// At least one provider is `degraded`.
    Degraded,
    /// At least one non-degraded provider is stale or has a failing `last_attempt`.
    Stale,
    /// At least one eligible active quota window met or exceeded `max_used_pct`.
    MaxUsedPct {
        /// Highest rounded consumed percentage (`0..=100`) observed across eligible windows.
        used_percent: u8,
        /// Configured inclusive threshold (`1..=100`).
        threshold: u8,
    },
}

fn eligible_active_windows(snapshot: &DashboardSnapshot) -> Vec<&QuotaWindow> {
    let skip_inactive_siblings = snapshot
        .providers
        .iter()
        .any(|p| p.account_active != Some(false));
    snapshot
        .providers
        .iter()
        .filter(|p| !skip_inactive_siblings || p.account_active != Some(false))
        .filter_map(|p| match &p.state {
            ProviderState::Active { windows, .. } => Some(windows.iter()),
            ProviderState::Degraded { .. } | ProviderState::Unconfigured { .. } => None,
        })
        .flatten()
        .collect()
}

fn has_budget_guard_failure(snapshot: &DashboardSnapshot) -> bool {
    snapshot.providers.iter().any(|p| {
        p.id == ProviderId::Custom(CustomProviderId::BUDGETS_CONFIG_ERROR)
            && matches!(p.state, ProviderState::Degraded { .. })
    })
}

/// Evaluates opt-in preflight gates against `snapshot` in deterministic severity order.
///
/// Mirrors `pace_core::select_bottleneck_evaluated_at` multi-account filtering by skipping
/// read-only sibling accounts (`account_active == Some(false)`) whenever an active or
/// single-account entry exists. When `snapshot.providers` is empty, pace and percentage checks
/// fall back to `snapshot.bottleneck`.
#[must_use]
pub fn evaluate_status_preflight(
    snapshot: &DashboardSnapshot,
    policy: &StatusPreflightPolicy,
) -> Option<PreflightTripReason> {
    if !policy.is_enabled() {
        return None;
    }

    let windows = eligible_active_windows(snapshot);
    let use_bottleneck_fallback = snapshot.providers.is_empty();

    if policy.fail_on.contains(&FailOnCondition::Exhausted) {
        let tripped = if use_bottleneck_fallback {
            snapshot
                .bottleneck
                .as_ref()
                .is_some_and(|b| matches!(b.pace, PaceStatus::Exhausted))
        } else {
            windows
                .iter()
                .any(|w| matches!(w.pace, PaceStatus::Exhausted))
        };
        if tripped {
            return Some(PreflightTripReason::Exhausted);
        }
    }

    if policy.fail_on.contains(&FailOnCondition::Hot) {
        let tripped = if use_bottleneck_fallback {
            snapshot.bottleneck.as_ref().is_some_and(|b| {
                matches!(
                    b.pace,
                    PaceStatus::BurningHot { .. } | PaceStatus::Exhausted
                )
            })
        } else {
            windows.iter().any(|w| {
                matches!(
                    w.pace,
                    PaceStatus::BurningHot { .. } | PaceStatus::Exhausted
                )
            })
        };
        if tripped {
            return Some(PreflightTripReason::Hot);
        }
    }

    if policy.fail_on.contains(&FailOnCondition::Degraded)
        && (snapshot.degraded_count > 0
            || snapshot
                .providers
                .iter()
                .any(|p| matches!(p.state, ProviderState::Degraded { .. })))
    {
        return Some(PreflightTripReason::Degraded);
    }

    if policy.fail_on.contains(&FailOnCondition::Stale) {
        let fresh = summarize_snapshot_freshness(snapshot);
        if fresh.attention_count > 0 || fresh.bottleneck_tag.is_some() {
            return Some(PreflightTripReason::Stale);
        }
    }

    if let Some(threshold) = policy.max_used_pct {
        let max_used = if use_bottleneck_fallback {
            snapshot.bottleneck.as_ref().map(|b| b.used_percent)
        } else {
            windows.iter().map(|w| w.used.percent_rounded()).max()
        };
        if let Some(used_percent) = max_used
            && used_percent >= threshold
        {
            return Some(PreflightTripReason::MaxUsedPct {
                used_percent,
                threshold,
            });
        }
    }

    if has_budget_guard_failure(snapshot) {
        return Some(PreflightTripReason::Degraded);
    }

    None
}

#[cfg(test)]
mod tests {
    use super::{
        FailOnCondition, PreflightTripReason, StatusPreflightPolicy, evaluate_status_preflight,
    };
    use pace_core::{
        NonEmptyLabel, ProviderId, ProviderSnapshot, ProviderState, Ratio, RefreshAttempt,
        RefreshAttemptKind, STALE_OBSERVATION_SECS, SourceHealth, WindowDuration, WindowKind,
        build_dashboard, pacing::make_quota_window,
    };
    use std::error::Error;

    const NOW: u64 = 1_765_000_000;

    fn active_provider(
        id: ProviderId,
        health: SourceHealth,
        windows: Vec<pace_core::QuotaWindow>,
        account_label: Option<&str>,
        account_active: Option<bool>,
        last_attempt: Option<RefreshAttempt>,
    ) -> Result<ProviderSnapshot, Box<dyn Error>> {
        Ok(ProviderSnapshot {
            id,
            display_name: NonEmptyLabel::new(id.display_name())?,
            short_code: NonEmptyLabel::new(id.short_code())?,
            account_label: account_label.map(NonEmptyLabel::new).transpose()?,
            account_active,
            source_health: health,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("Pro")?,
                windows,
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        })
    }

    fn degraded_provider(id: ProviderId) -> Result<ProviderSnapshot, Box<dyn Error>> {
        Ok(ProviderSnapshot {
            id,
            display_name: NonEmptyLabel::new(id.display_name())?,
            short_code: NonEmptyLabel::new(id.short_code())?,
            account_label: None,
            account_active: None,
            source_health: SourceHealth::ParseError,
            detected_path: None,
            state: ProviderState::Degraded {
                reason: NonEmptyLabel::new("parse failed")?,
            },
            last_attempt: Some(RefreshAttempt {
                kind: RefreshAttemptKind::TransientError,
                attempted_at_unix_secs: NOW,
                detail: Some(NonEmptyLabel::new("parse failed")?),
                retry_after_unix_secs: None,
            }),
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        })
    }

    fn unconfigured_provider(
        id: ProviderId,
        last_attempt: Option<RefreshAttempt>,
    ) -> Result<ProviderSnapshot, Box<dyn Error>> {
        Ok(ProviderSnapshot {
            id,
            display_name: NonEmptyLabel::new(id.display_name())?,
            short_code: NonEmptyLabel::new(id.short_code())?,
            account_label: None,
            account_active: None,
            source_health: SourceHealth::DetectedNoApi,
            detected_path: None,
            state: ProviderState::Unconfigured {
                hint: NonEmptyLabel::new("expired")?,
            },
            last_attempt,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        })
    }

    fn win_5h(
        used: f64,
        elapsed: Option<f64>,
        obs: Option<u64>,
    ) -> Result<pace_core::QuotaWindow, Box<dyn Error>> {
        Ok(make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::new(used)?,
            elapsed.map(Ratio::new).transpose()?,
            WindowDuration::ROLLING_5H,
            obs,
            None,
            None,
        ))
    }

    fn policy(fail_on: Vec<FailOnCondition>, max_used_pct: Option<u8>) -> StatusPreflightPolicy {
        StatusPreflightPolicy {
            fail_on,
            max_used_pct,
        }
    }

    #[test]
    fn empty_policy_never_trips_even_when_exhausted_degraded_and_stale()
    -> Result<(), Box<dyn Error>> {
        let exhausted = active_provider(
            ProviderId::ClaudePro,
            SourceHealth::SnapshotCache,
            vec![win_5h(1.0, Some(0.5), Some(NOW - STALE_OBSERVATION_SECS))?],
            None,
            None,
            Some(RefreshAttempt {
                kind: RefreshAttemptKind::TransientError,
                attempted_at_unix_secs: NOW,
                detail: None,
                retry_after_unix_secs: None,
            }),
        )?;
        let snap = build_dashboard(
            NOW,
            vec![exhausted, degraded_provider(ProviderId::GrokUltra)?],
        );
        assert_eq!(
            evaluate_status_preflight(&snap, &StatusPreflightPolicy::default()),
            None
        );
        Ok(())
    }

    #[test]
    fn exhausted_condition_matches_only_exhausted_windows() -> Result<(), Box<dyn Error>> {
        let hot = active_provider(
            ProviderId::ClaudePro,
            SourceHealth::LiveLocal,
            vec![win_5h(0.72, Some(0.40), Some(NOW))?],
            None,
            None,
            None,
        )?;
        let early = active_provider(
            ProviderId::ChatGptPlus,
            SourceHealth::LiveLocal,
            vec![win_5h(0.20, Some(0.02), Some(NOW))?],
            None,
            None,
            None,
        )?;
        let unknown = active_provider(
            ProviderId::GoogleUltra,
            SourceHealth::LiveLocal,
            vec![win_5h(0.80, None, Some(NOW))?],
            None,
            None,
            None,
        )?;
        let gate = policy(vec![FailOnCondition::Exhausted], None);
        assert_eq!(
            evaluate_status_preflight(
                &build_dashboard(
                    NOW,
                    vec![
                        hot,
                        early,
                        unknown,
                        degraded_provider(ProviderId::GrokUltra)?
                    ]
                ),
                &gate
            ),
            None
        );
        assert_eq!(
            evaluate_status_preflight(&build_dashboard(NOW, Vec::new()), &gate),
            None
        );

        let budget_exhausted = win_5h(1.0, Some(0.50), Some(NOW))?.with_local_budget(true);
        let snap = build_dashboard(
            NOW,
            vec![active_provider(
                ProviderId::OpenCodeGo,
                SourceHealth::LiveLocal,
                vec![budget_exhausted],
                None,
                None,
                None,
            )?],
        );
        assert_eq!(
            evaluate_status_preflight(&snap, &gate),
            Some(PreflightTripReason::Exhausted)
        );
        Ok(())
    }

    #[test]
    fn hot_condition_trips_on_burning_hot_and_exhausted_not_early_burst()
    -> Result<(), Box<dyn Error>> {
        let gate = policy(vec![FailOnCondition::Hot], None);
        let early = build_dashboard(
            NOW,
            vec![active_provider(
                ProviderId::ClaudePro,
                SourceHealth::LiveLocal,
                vec![win_5h(0.20, Some(0.02), Some(NOW))?],
                None,
                None,
                None,
            )?],
        );
        let on_pace = build_dashboard(
            NOW,
            vec![active_provider(
                ProviderId::ClaudePro,
                SourceHealth::LiveLocal,
                vec![win_5h(0.30, Some(0.50), Some(NOW))?],
                None,
                None,
                None,
            )?],
        );
        let unknown = build_dashboard(
            NOW,
            vec![active_provider(
                ProviderId::ClaudePro,
                SourceHealth::LiveLocal,
                vec![win_5h(0.85, None, Some(NOW))?],
                None,
                None,
                None,
            )?],
        );
        assert_eq!(evaluate_status_preflight(&early, &gate), None);
        assert_eq!(evaluate_status_preflight(&on_pace, &gate), None);
        assert_eq!(evaluate_status_preflight(&unknown, &gate), None);

        let hot = build_dashboard(
            NOW,
            vec![active_provider(
                ProviderId::ClaudePro,
                SourceHealth::LiveLocal,
                vec![win_5h(0.72, Some(0.40), Some(NOW))?],
                None,
                None,
                None,
            )?],
        );
        let exhausted = build_dashboard(
            NOW,
            vec![active_provider(
                ProviderId::ClaudePro,
                SourceHealth::LiveLocal,
                vec![win_5h(1.0, None, Some(NOW))?],
                None,
                None,
                None,
            )?],
        );
        assert_eq!(
            evaluate_status_preflight(&hot, &gate),
            Some(PreflightTripReason::Hot)
        );
        assert_eq!(
            evaluate_status_preflight(&exhausted, &gate),
            Some(PreflightTripReason::Hot)
        );
        Ok(())
    }

    #[test]
    fn degraded_and_stale_conditions_follow_domain_freshness() -> Result<(), Box<dyn Error>> {
        let degraded_gate = policy(vec![FailOnCondition::Degraded], None);
        let stale_gate = policy(vec![FailOnCondition::Stale], None);

        let degraded_only = build_dashboard(NOW, vec![degraded_provider(ProviderId::GrokUltra)?]);
        assert_eq!(
            evaluate_status_preflight(&degraded_only, &degraded_gate),
            Some(PreflightTripReason::Degraded)
        );
        assert_eq!(evaluate_status_preflight(&degraded_only, &stale_gate), None);

        let fresh_live = build_dashboard(
            NOW,
            vec![active_provider(
                ProviderId::ClaudePro,
                SourceHealth::LiveLocal,
                vec![win_5h(0.30, Some(0.50), Some(NOW))?],
                None,
                None,
                None,
            )?],
        );
        assert_eq!(evaluate_status_preflight(&fresh_live, &degraded_gate), None);
        assert_eq!(evaluate_status_preflight(&fresh_live, &stale_gate), None);

        let snapshot_cache = build_dashboard(
            NOW,
            vec![active_provider(
                ProviderId::ClaudePro,
                SourceHealth::SnapshotCache,
                vec![win_5h(0.30, Some(0.50), Some(NOW))?],
                None,
                None,
                None,
            )?],
        );
        let aged_live = build_dashboard(
            NOW,
            vec![active_provider(
                ProviderId::ClaudePro,
                SourceHealth::LiveLocal,
                vec![win_5h(
                    0.30,
                    Some(0.50),
                    Some(NOW - STALE_OBSERVATION_SECS),
                )?],
                None,
                None,
                None,
            )?],
        );
        let failed_attempt = build_dashboard(
            NOW,
            vec![active_provider(
                ProviderId::ClaudePro,
                SourceHealth::LiveLocal,
                vec![win_5h(0.30, Some(0.50), Some(NOW))?],
                None,
                None,
                Some(RefreshAttempt {
                    kind: RefreshAttemptKind::TransientError,
                    attempted_at_unix_secs: NOW,
                    detail: None,
                    retry_after_unix_secs: None,
                }),
            )?],
        );
        let expired_unconfigured = build_dashboard(
            NOW,
            vec![unconfigured_provider(
                ProviderId::ClaudePro,
                Some(RefreshAttempt {
                    kind: RefreshAttemptKind::Stale,
                    attempted_at_unix_secs: NOW,
                    detail: None,
                    retry_after_unix_secs: None,
                }),
            )?],
        );
        for snap in [
            snapshot_cache,
            aged_live,
            failed_attempt,
            expired_unconfigured,
        ] {
            assert_eq!(evaluate_status_preflight(&snap, &degraded_gate), None);
            assert_eq!(
                evaluate_status_preflight(&snap, &stale_gate),
                Some(PreflightTripReason::Stale)
            );
        }
        Ok(())
    }

    #[test]
    fn max_used_pct_checks_boundaries_and_rounding() -> Result<(), Box<dyn Error>> {
        let p72 = build_dashboard(
            NOW,
            vec![active_provider(
                ProviderId::ClaudePro,
                SourceHealth::LiveLocal,
                vec![win_5h(0.72, Some(0.40), Some(NOW))?],
                None,
                None,
                None,
            )?],
        );
        assert_eq!(
            evaluate_status_preflight(&p72, &policy(Vec::new(), Some(72))),
            Some(PreflightTripReason::MaxUsedPct {
                used_percent: 72,
                threshold: 72,
            })
        );
        assert_eq!(
            evaluate_status_preflight(&p72, &policy(Vec::new(), Some(73))),
            None
        );

        let p996 = build_dashboard(
            NOW,
            vec![active_provider(
                ProviderId::ClaudePro,
                SourceHealth::LiveLocal,
                vec![win_5h(0.996, Some(0.90), Some(NOW))?],
                None,
                None,
                None,
            )?],
        );
        assert_eq!(
            evaluate_status_preflight(&p996, &policy(Vec::new(), Some(100))),
            None
        );
        assert_eq!(
            evaluate_status_preflight(&p996, &policy(Vec::new(), Some(99))),
            Some(PreflightTripReason::MaxUsedPct {
                used_percent: 99,
                threshold: 99,
            })
        );

        let p_zero = build_dashboard(
            NOW,
            vec![active_provider(
                ProviderId::ClaudePro,
                SourceHealth::LiveLocal,
                vec![win_5h(0.0, Some(0.50), Some(NOW))?],
                None,
                None,
                None,
            )?],
        );
        let p_one = build_dashboard(
            NOW,
            vec![active_provider(
                ProviderId::ClaudePro,
                SourceHealth::LiveLocal,
                vec![win_5h(0.01, Some(0.50), Some(NOW))?],
                None,
                None,
                None,
            )?],
        );
        assert_eq!(
            evaluate_status_preflight(&p_zero, &policy(Vec::new(), Some(1))),
            None
        );
        assert_eq!(
            evaluate_status_preflight(&p_one, &policy(Vec::new(), Some(1))),
            Some(PreflightTripReason::MaxUsedPct {
                used_percent: 1,
                threshold: 1,
            })
        );
        Ok(())
    }

    #[test]
    fn max_used_pct_checks_non_bottleneck_windows() -> Result<(), Box<dyn Error>> {
        let non_bottleneck = build_dashboard(
            NOW,
            vec![
                active_provider(
                    ProviderId::ClaudePro,
                    SourceHealth::LiveLocal,
                    vec![win_5h(0.55, Some(0.20), Some(NOW))?],
                    None,
                    None,
                    None,
                )?,
                active_provider(
                    ProviderId::ChatGptPlus,
                    SourceHealth::LiveLocal,
                    vec![win_5h(0.85, Some(0.95), Some(NOW))?],
                    None,
                    None,
                    None,
                )?,
            ],
        );
        assert_eq!(
            evaluate_status_preflight(&non_bottleneck, &policy(Vec::new(), Some(80))),
            Some(PreflightTripReason::MaxUsedPct {
                used_percent: 85,
                threshold: 80,
            })
        );
        Ok(())
    }

    #[test]
    fn multi_account_read_only_sibling_is_skipped_and_priority_is_deterministic()
    -> Result<(), Box<dyn Error>> {
        let active_acct = active_provider(
            ProviderId::ClaudePro,
            SourceHealth::LiveLocal,
            vec![win_5h(0.20, Some(0.50), Some(NOW))?],
            Some("personal"),
            Some(true),
            None,
        )?;
        let readonly_sibling = active_provider(
            ProviderId::ClaudePro,
            SourceHealth::LiveLocal,
            vec![win_5h(1.0, Some(0.50), Some(NOW))?],
            Some("work"),
            Some(false),
            None,
        )?;
        let sibling_snap = build_dashboard(NOW, vec![active_acct, readonly_sibling]);
        assert_eq!(
            evaluate_status_preflight(
                &sibling_snap,
                &policy(
                    vec![FailOnCondition::Exhausted, FailOnCondition::Hot],
                    Some(50),
                ),
            ),
            None
        );

        let combo = build_dashboard(
            NOW,
            vec![
                active_provider(
                    ProviderId::ClaudePro,
                    SourceHealth::SnapshotCache,
                    vec![win_5h(1.0, Some(0.50), Some(NOW))?],
                    None,
                    None,
                    None,
                )?,
                degraded_provider(ProviderId::GrokUltra)?,
            ],
        );
        assert_eq!(
            evaluate_status_preflight(
                &combo,
                &policy(
                    vec![
                        FailOnCondition::Stale,
                        FailOnCondition::Degraded,
                        FailOnCondition::Hot,
                        FailOnCondition::Exhausted,
                    ],
                    Some(10),
                ),
            ),
            Some(PreflightTripReason::Exhausted)
        );
        assert_eq!(
            evaluate_status_preflight(
                &combo,
                &policy(
                    vec![FailOnCondition::Stale, FailOnCondition::Degraded],
                    Some(10),
                ),
            ),
            Some(PreflightTripReason::Degraded)
        );
        Ok(())
    }

    #[test]
    fn corrupt_and_unmatched_budgets_fail_closed_for_exhausted_preflight()
    -> Result<(), Box<dyn Error>> {
        let corrupt_budgets = ProviderSnapshot {
            id: ProviderId::Custom(pace_core::CustomProviderId::BUDGETS_CONFIG_ERROR),
            display_name: NonEmptyLabel::new("Local budgets")?,
            short_code: NonEmptyLabel::new("Budgets")?,
            account_label: None,
            account_active: None,
            source_health: SourceHealth::ParseError,
            detected_path: None,
            state: ProviderState::Degraded {
                reason: NonEmptyLabel::new("Local budgets.json error: syntax error")?,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };
        let corrupt_snap = build_dashboard(NOW, vec![corrupt_budgets]);
        assert_eq!(
            evaluate_status_preflight(&corrupt_snap, &StatusPreflightPolicy::default()),
            None
        );
        assert_eq!(
            evaluate_status_preflight(
                &corrupt_snap,
                &policy(vec![FailOnCondition::Exhausted], None)
            ),
            Some(PreflightTripReason::Degraded)
        );

        let auth_failed_active = active_provider(
            ProviderId::ClaudePro,
            SourceHealth::SnapshotCache,
            vec![win_5h(0.20, Some(0.50), Some(NOW))?],
            None,
            None,
            Some(RefreshAttempt {
                kind: RefreshAttemptKind::AuthExpired,
                attempted_at_unix_secs: NOW,
                detail: Some(NonEmptyLabel::new("OAuth token expired")?),
                retry_after_unix_secs: None,
            }),
        )?;
        let unmatched_diag = ProviderSnapshot {
            id: ProviderId::Custom(pace_core::CustomProviderId::BUDGETS_CONFIG_ERROR),
            display_name: NonEmptyLabel::new("Local budgets")?,
            short_code: NonEmptyLabel::new("Budgets")?,
            account_label: None,
            account_active: None,
            source_health: SourceHealth::ParseError,
            detected_path: None,
            state: ProviderState::Degraded {
                reason: NonEmptyLabel::new(
                    "Local budget account rule matched no detected account: claude ('Wrok')",
                )?,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };
        let unmatched_snap = build_dashboard(NOW, vec![auth_failed_active, unmatched_diag]);
        assert_eq!(
            evaluate_status_preflight(
                &unmatched_snap,
                &policy(vec![FailOnCondition::Exhausted], None),
            ),
            Some(PreflightTripReason::Degraded)
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn pruned_last_kimi_log_exceeded_budget_trips_exhausted_preflight() -> Result<(), Box<dyn Error>>
    {
        use pace_core::{BudgetConfig, BudgetPeriod, BudgetRule, UsdAmount, VirtualClock};
        use pace_providers::{NullCommandRunner, RealFileSystem, attach_local_budgets};
        use std::os::unix::fs::symlink;

        let ext = tempfile::TempDir::new()?;
        let ext_kimi = ext.path().join("kimi/sessions/proj/s1");
        std::fs::create_dir_all(&ext_kimi)?;
        let wire = ext_kimi.join("wire.jsonl");
        std::fs::write(
            &wire,
            format!(
                r#"{{"timestamp":{},"type":"StatusUpdate","message_id":"k1","model":"kimi-k2","token_usage":{{"input_other":2000000,"output":1000000,"input_cache_read":0,"input_cache_creation":0}}}}"#,
                NOW - 60
            ),
        )?;
        let home = tempfile::TempDir::new()?;
        let cache_dir = home.path().join(".cache");
        symlink(ext.path().join("kimi"), home.path().join(".kimi"))?;
        let fs = RealFileSystem::with_home(home.path().to_string_lossy().into_owned());
        let clock = VirtualClock::new(NOW);
        let mut kimi_cfg = BudgetConfig::default();
        kimi_cfg.upsert(BudgetRule::new(
            ProviderId::Kimi,
            None,
            BudgetPeriod::Daily,
            UsdAmount::new(1.0)?,
        )?)?;
        let mk_kimi = || -> Result<ProviderSnapshot, Box<dyn Error>> {
            Ok(ProviderSnapshot {
                id: ProviderId::Kimi,
                display_name: NonEmptyLabel::new("Kimi")?,
                short_code: NonEmptyLabel::new("Kimi")?,
                account_label: None,
                account_active: None,
                source_health: SourceHealth::DetectedNoApi,
                detected_path: None,
                state: ProviderState::Unconfigured {
                    hint: NonEmptyLabel::new("kimi")?,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            })
        };
        let mut live_provs = vec![mk_kimi()?];
        attach_local_budgets(
            &fs,
            &NullCommandRunner,
            &clock,
            0,
            Some(&cache_dir),
            &kimi_cfg,
            &mut live_provs,
        );
        std::fs::remove_file(&wire)?;
        let mut pruned_provs = vec![mk_kimi()?];
        attach_local_budgets(
            &fs,
            &NullCommandRunner,
            &clock,
            0,
            Some(&cache_dir),
            &kimi_cfg,
            &mut pruned_provs,
        );
        let pruned_snap = build_dashboard(NOW, pruned_provs);
        assert_eq!(
            evaluate_status_preflight(
                &pruned_snap,
                &policy(vec![FailOnCondition::Exhausted], None)
            ),
            Some(PreflightTripReason::Exhausted)
        );
        Ok(())
    }

    #[test]
    fn account_removal_orphaned_budget_trips_exhausted_preflight() -> Result<(), Box<dyn Error>> {
        use pace_core::{BudgetConfig, BudgetPeriod, BudgetRule, UsdAmount, VirtualClock};
        use pace_providers::{NullCommandRunner, RealFileSystem, attach_local_budgets};

        let home = tempfile::TempDir::new()?;
        let fs = RealFileSystem::with_home(home.path().to_string_lossy().into_owned());
        let mut acct_cfg = BudgetConfig::default();
        acct_cfg.upsert(BudgetRule::new(
            ProviderId::ClaudePro,
            Some(NonEmptyLabel::new("work-acct")?),
            BudgetPeriod::Daily,
            UsdAmount::new(1.0)?,
        )?)?;
        let mut post_removal_provs = vec![ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: NonEmptyLabel::new("Claude")?,
            short_code: NonEmptyLabel::new("Claude")?,
            account_label: None,
            account_active: None,
            source_health: SourceHealth::Missing,
            detected_path: None,
            state: ProviderState::Unconfigured {
                hint: NonEmptyLabel::new("Account changed; refreshing")?,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        }];
        attach_local_budgets(
            &fs,
            &NullCommandRunner,
            &VirtualClock::new(NOW),
            0,
            None,
            &acct_cfg,
            &mut post_removal_provs,
        );
        let post_removal_snap = build_dashboard(NOW, post_removal_provs);
        assert_eq!(
            evaluate_status_preflight(
                &post_removal_snap,
                &policy(vec![FailOnCondition::Exhausted], None),
            ),
            Some(PreflightTripReason::Degraded)
        );
        Ok(())
    }
}
