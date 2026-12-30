use crate::domain::{
    DashboardSnapshot, DomainError, NonEmptyLabel, PaceStatus, ProviderId, ProviderSnapshot,
    ProviderState, Ratio, SourceHealth, WindowDuration, WindowKind,
};
use crate::pacing::{build_dashboard, evaluate_pace, make_quota_window, select_bottleneck_at};
use crate::ports::Clock;
use rand::{RngExt, SeedableRng};
use rand_chacha::ChaCha8Rng;
use std::collections::BTreeSet;
use thiserror::Error;

/// Deterministic virtual clock used in tests and `pace sim`.
#[derive(Debug, Clone)]
pub struct VirtualClock {
    now_secs: u64,
}

impl VirtualClock {
    /// Creates a [`VirtualClock`] anchored at `initial_unix_secs`.
    #[must_use]
    pub const fn new(initial_unix_secs: u64) -> Self {
        Self {
            now_secs: initial_unix_secs,
        }
    }

    /// Advances the virtual clock by `delta_secs`.
    pub const fn advance(&mut self, delta_secs: u64) {
        self.now_secs = self.now_secs.saturating_add(delta_secs);
    }
}

impl Clock for VirtualClock {
    fn now_unix_secs(&self) -> u64 {
        self.now_secs
    }
}

/// Configuration for a deterministic simulation run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SimConfig {
    /// Seed controlling `ChaCha8Rng`.
    pub seed: u64,
    /// Number of discrete simulation steps to execute.
    pub ticks: u64,
    /// Virtual seconds elapsed per tick.
    pub step_secs: u64,
}

impl Default for SimConfig {
    fn default() -> Self {
        Self {
            seed: 42,
            ticks: 240,
            step_secs: 300,
        }
    }
}

/// Summary produced after a violation-free deterministic simulation run.
#[derive(Debug, Clone, PartialEq)]
pub struct SimReport {
    /// Seed used for replay.
    pub seed: u64,
    /// Ticks simulated.
    pub ticks: u64,
    /// Number of `BurningHot` transitions observed.
    pub burning_hot_events: u64,
    /// Number of `Exhausted` transitions observed.
    pub exhausted_events: u64,
    /// Number of rolling window resets observed.
    pub resets_observed: u64,
    /// Final snapshot captured at the end of simulation.
    pub final_snapshot: DashboardSnapshot,
}

/// Invariant violation captured during deterministic simulation testing.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("simulation invariant violation (seed={seed}, tick={tick}): {reason}")]
pub struct SimViolation {
    /// Replay seed.
    pub seed: u64,
    /// Exact tick where the invariant failed.
    pub tick: u64,
    /// Human-readable description of the broken invariant.
    pub reason: String,
}

#[derive(Debug, Clone)]
struct SimProviderState {
    id: ProviderId,
    used_5h_ppm: u64,
    elapsed_5h_secs: u64,
    used_7d_ppm: u64,
    elapsed_7d_secs: u64,
    degraded_ticks: u64,
}

impl SimProviderState {
    const fn new(id: ProviderId, offset_secs: u64) -> Self {
        Self {
            id,
            used_5h_ppm: 150_000,
            elapsed_5h_secs: offset_secs % WindowDuration::ROLLING_5H.as_secs(),
            used_7d_ppm: 350_000,
            elapsed_7d_secs: offset_secs % WindowDuration::WEEKLY_7D.as_secs(),
            degraded_ticks: 0,
        }
    }

    fn step(&mut self, rng: &mut ChaCha8Rng, step_secs: u64) -> u64 {
        let mut resets = 0_u64;

        self.elapsed_5h_secs = self.elapsed_5h_secs.saturating_add(step_secs);
        if self.elapsed_5h_secs >= WindowDuration::ROLLING_5H.as_secs() {
            self.elapsed_5h_secs %= WindowDuration::ROLLING_5H.as_secs();
            self.used_5h_ppm = 0;
            resets += 1;
        }

        self.elapsed_7d_secs = self.elapsed_7d_secs.saturating_add(step_secs);
        if self.elapsed_7d_secs >= WindowDuration::WEEKLY_7D.as_secs() {
            self.elapsed_7d_secs %= WindowDuration::WEEKLY_7D.as_secs();
            self.used_7d_ppm = 0;
            resets += 1;
        }

        if self.degraded_ticks > 0 {
            self.degraded_ticks -= 1;
            return resets;
        }

        // Occasional brief outage (~1% chance) that self-recovers cleanly.
        if rng.random_range(0_u16..100) == 0 {
            self.degraded_ticks = 2;
            return resets;
        }

        // Burst or steady consumption so realistic runs exercise OnPace, BurningHot, and Exhausted.
        let burst_bps: u64 = if rng.random_range(0_u8..6) == 0 {
            u64::from(rng.random_range(1_000_u32..2_400))
        } else {
            u64::from(rng.random_range(120_u32..520))
        };
        let delta_5h_ppm = burst_bps.saturating_mul(100);
        self.used_5h_ppm = self.used_5h_ppm.saturating_add(delta_5h_ppm).min(1_000_000);
        self.used_7d_ppm = self
            .used_7d_ppm
            .saturating_add((delta_5h_ppm.saturating_mul(25)) / 100)
            .min(1_000_000);

        resets
    }

    fn to_snapshot(&self, tick: u64, now_secs: u64) -> Result<ProviderSnapshot, DomainError> {
        let display_name = NonEmptyLabel::new(self.id.display_name())?;
        let short_code = NonEmptyLabel::new(self.id.short_code())?;

        if self.degraded_ticks > 0 {
            return Ok(ProviderSnapshot {
                id: self.id,
                display_name,
                short_code,
                account_label: None,
                account_active: None,
                source_health: SourceHealth::ParseError,
                detected_path: Some(format!("sim://{}", self.id.cli_slug())),
                state: ProviderState::Degraded {
                    reason: NonEmptyLabel::new("Simulated transient rate-limit probe failure")?,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            });
        }

        let rolling_used = Ratio::from_parts(self.used_5h_ppm, 1_000_000)?;
        let rolling_elapsed = if self.id == ProviderId::GrokUltra && tick % 10 == 5 {
            None
        } else {
            Some(Ratio::from_parts(
                self.elapsed_5h_secs,
                WindowDuration::ROLLING_5H.as_secs(),
            )?)
        };
        let w5 = make_quota_window(
            WindowKind::Rolling5h,
            None,
            rolling_used,
            rolling_elapsed,
            WindowDuration::ROLLING_5H,
            Some(now_secs),
            None,
            None,
        );

        let weekly_used = Ratio::from_parts(self.used_7d_ppm, 1_000_000)?;
        let weekly_elapsed =
            Ratio::from_parts(self.elapsed_7d_secs, WindowDuration::WEEKLY_7D.as_secs())?;
        let w7 = make_quota_window(
            WindowKind::Weekly7d,
            None,
            weekly_used,
            Some(weekly_elapsed),
            WindowDuration::WEEKLY_7D,
            Some(now_secs),
            None,
            None,
        );

        let base = u8::try_from(tick % 15).unwrap_or(0);
        let sparkline = vec![
            10 + base,
            18 + base,
            25 + base,
            rolling_used.percent_rounded().min(100),
        ];

        Ok(ProviderSnapshot {
            id: self.id,
            display_name,
            short_code,
            account_label: None,
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: Some(format!("sim://{}", self.id.cli_slug())),
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new(self.id.display_name())?,
                windows: vec![w5, w7],
                sparkline,
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        })
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "2026-12-10: unified invariant verifier checks counts, bottleneck optimality, pacing agreement, and JSON round-trip in one pass"
)]
fn verify_snapshot_invariants(
    seed: u64,
    tick: u64,
    snapshot: &DashboardSnapshot,
) -> Result<(u64, u64), SimViolation> {
    if snapshot.providers.len() != ProviderId::ALL.len() {
        return Err(SimViolation {
            seed,
            tick,
            reason: format!(
                "expected {} providers, got {}",
                ProviderId::ALL.len(),
                snapshot.providers.len()
            ),
        });
    }

    let observed_ids: BTreeSet<ProviderId> = snapshot.providers.iter().map(|p| p.id).collect();
    if observed_ids.len() != ProviderId::ALL.len() {
        return Err(SimViolation {
            seed,
            tick,
            reason: "duplicate or missing ProviderId in snapshot".to_owned(),
        });
    }

    let actual_active = snapshot
        .providers
        .iter()
        .filter(|p| matches!(p.state, ProviderState::Active { .. }))
        .count();
    let actual_degraded = snapshot
        .providers
        .iter()
        .filter(|p| matches!(p.state, ProviderState::Degraded { .. }))
        .count();

    if usize::from(snapshot.active_count) != actual_active {
        return Err(SimViolation {
            seed,
            tick,
            reason: format!(
                "active_count mismatch: header={} actual={actual_active}",
                snapshot.active_count
            ),
        });
    }

    if usize::from(snapshot.degraded_count) != actual_degraded {
        return Err(SimViolation {
            seed,
            tick,
            reason: format!(
                "degraded_count mismatch: header={} actual={actual_degraded}",
                snapshot.degraded_count
            ),
        });
    }

    if snapshot.bottleneck
        != select_bottleneck_at(snapshot.captured_at_unix_secs, &snapshot.providers)
    {
        return Err(SimViolation {
            seed,
            tick,
            reason: "bottleneck disagrees with select_bottleneck optimality".to_owned(),
        });
    }

    let mut burning_hot = 0_u64;
    let mut exhausted = 0_u64;

    for provider in &snapshot.providers {
        if let ProviderState::Active {
            windows,
            allowance_history,
            ..
        } = &provider.state
        {
            if allowance_history.len() > crate::domain::MAX_ALLOWANCE_HISTORY_POINTS {
                return Err(SimViolation {
                    seed,
                    tick,
                    reason: format!(
                        "allowance_history len ({}) exceeds MAX_ALLOWANCE_HISTORY_POINTS",
                        allowance_history.len()
                    ),
                });
            }
            for pair in allowance_history.windows(2) {
                if pair[1].observed_at_unix_secs <= pair[0].observed_at_unix_secs {
                    return Err(SimViolation {
                        seed,
                        tick,
                        reason: "allowance_history timestamps are not strictly monotonic"
                            .to_owned(),
                    });
                }
            }
            for pt in allowance_history {
                if pt.used_percent > 100 {
                    return Err(SimViolation {
                        seed,
                        tick,
                        reason: format!(
                            "allowance_history used_percent out of bounds: {}",
                            pt.used_percent
                        ),
                    });
                }
            }
            for w in windows {
                if let Some(elapsed) = w.elapsed {
                    let expected_pace = evaluate_pace(w.used, elapsed, w.window_secs);
                    if w.pace != expected_pace {
                        return Err(SimViolation {
                            seed,
                            tick,
                            reason: "window pace disagrees with evaluate_pace".to_owned(),
                        });
                    }
                }
                if let Some(resets) = w.resets_in_secs
                    && resets > w.window_secs.as_secs()
                {
                    return Err(SimViolation {
                        seed,
                        tick,
                        reason: format!(
                            "resets_in_secs ({resets}) > window_secs ({})",
                            w.window_secs.as_secs()
                        ),
                    });
                }
                match w.pace {
                    PaceStatus::BurningHot {
                        overrun_ratio,
                        projected_exhaustion_secs,
                    } => {
                        burning_hot += 1;
                        match (overrun_ratio, projected_exhaustion_secs) {
                            (Some(ratio), Some(eta)) => {
                                if !ratio.is_finite() || ratio <= 1.0 || ratio > 99.99 {
                                    return Err(SimViolation {
                                        seed,
                                        tick,
                                        reason: format!(
                                            "invalid overrun_ratio in BurningHot: {ratio}"
                                        ),
                                    });
                                }
                                if let Some(resets) = w.resets_in_secs
                                    && resets > 0
                                    && eta >= resets
                                {
                                    return Err(SimViolation {
                                        seed,
                                        tick,
                                        reason: format!(
                                            "projected_exhaustion_secs ({eta}) >= resets_in_secs ({resets})"
                                        ),
                                    });
                                }
                            }
                            (None, None) => {}
                            (Some(_), None) | (None, Some(_)) => {
                                return Err(SimViolation {
                                    seed,
                                    tick,
                                    reason: "BurningHot overrun_ratio and projected_exhaustion_secs must both be present or both omitted".to_owned(),
                                });
                            }
                        }
                    }
                    PaceStatus::Exhausted => {
                        exhausted += 1;
                    }
                    PaceStatus::OnPace { .. } | PaceStatus::EarlyBurst | PaceStatus::Unknown => {}
                }
            }
        }
    }

    let encoded = serde_json::to_string(snapshot).map_err(|err| SimViolation {
        seed,
        tick,
        reason: format!("snapshot JSON serialize failed: {err}"),
    })?;
    let decoded: DashboardSnapshot =
        serde_json::from_str(&encoded).map_err(|err| SimViolation {
            seed,
            tick,
            reason: format!("snapshot JSON deserialize failed: {err}"),
        })?;
    if decoded != *snapshot {
        return Err(SimViolation {
            seed,
            tick,
            reason: "snapshot JSON round-trip mismatch".to_owned(),
        });
    }

    Ok((burning_hot, exhausted))
}

/// Runs a deterministic multi-provider quota simulation checking all domain invariants per tick.
///
/// # Errors
///
/// Returns [`SimViolation`] identifying the exact seed and tick if any invariant fails.
pub fn run_simulation(config: SimConfig) -> Result<SimReport, SimViolation> {
    let mut rng = ChaCha8Rng::seed_from_u64(config.seed);
    let mut clock = VirtualClock::new(1_765_000_000);
    let mut states = [
        SimProviderState::new(ProviderId::ClaudePro, 1_200),
        SimProviderState::new(ProviderId::GoogleUltra, 4_800),
        SimProviderState::new(ProviderId::ChatGptPlus, 9_600),
        SimProviderState::new(ProviderId::OpenCodeGo, 14_400),
        SimProviderState::new(ProviderId::GrokUltra, 21_600),
        SimProviderState::new(ProviderId::GitHubCopilot, 28_800),
    ];

    let mut resets_observed = 0_u64;
    let mut burning_hot_events = 0_u64;
    let mut exhausted_events = 0_u64;

    if config.ticks == 0 {
        let initial_snapshots = states
            .iter()
            .map(|s| s.to_snapshot(0, clock.now_unix_secs()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|err| SimViolation {
                seed: config.seed,
                tick: 0,
                reason: err.to_string(),
            })?;
        let final_snapshot = build_dashboard(clock.now_unix_secs(), initial_snapshots);
        let (bh, ex) = verify_snapshot_invariants(config.seed, 0, &final_snapshot)?;
        return Ok(SimReport {
            seed: config.seed,
            ticks: 0,
            burning_hot_events: bh,
            exhausted_events: ex,
            resets_observed: 0,
            final_snapshot,
        });
    }

    let mut final_snapshot = build_dashboard(clock.now_unix_secs(), Vec::new());
    for tick in 1..=config.ticks {
        clock.advance(config.step_secs);
        for state in &mut states {
            resets_observed += state.step(&mut rng, config.step_secs);
        }
        let now = clock.now_unix_secs();
        let provider_snapshots = states
            .iter()
            .map(|s| s.to_snapshot(tick, now))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|err| SimViolation {
                seed: config.seed,
                tick,
                reason: err.to_string(),
            })?;
        let snapshot = build_dashboard(now, provider_snapshots);
        let (bh, ex) = verify_snapshot_invariants(config.seed, tick, &snapshot)?;
        burning_hot_events += bh;
        exhausted_events += ex;
        final_snapshot = snapshot;
    }

    Ok(SimReport {
        seed: config.seed,
        ticks: config.ticks,
        burning_hot_events,
        exhausted_events,
        resets_observed,
        final_snapshot,
    })
}

fn make_fleet_provider(
    id: ProviderId,
    account_label: Option<&str>,
    account_active: Option<bool>,
    source_health: SourceHealth,
    windows: Vec<crate::domain::QuotaWindow>,
) -> Result<ProviderSnapshot, DomainError> {
    Ok(ProviderSnapshot {
        id,
        display_name: NonEmptyLabel::new(id.display_name())?,
        short_code: NonEmptyLabel::new(id.short_code())?,
        account_label: account_label.map(NonEmptyLabel::new).transpose()?,
        account_active,
        source_health,
        detected_path: Some(format!("sim://fleet/{}", id.cli_slug())),
        state: ProviderState::Active {
            plan_label: NonEmptyLabel::new(id.display_name())?,
            windows,
            sparkline: vec![10, 20, 30],
            allowance_history: Vec::new(),
            top_attribution: None,
        },
        last_attempt: None,
        reset_tokens: None,
        quota_model: None,
        credit_balances: Vec::new(),
    })
}

fn push_fleet_extras(
    providers: &mut Vec<ProviderSnapshot>,
    tick: u64,
    now: u64,
    rng: &mut ChaCha8Rng,
) -> Result<(), DomainError> {
    // Read-only inactive sibling that periodically hits Exhausted on SnapshotCache.
    let sib_used = if tick.is_multiple_of(3) {
        1_000_000
    } else {
        900_000
    };
    let sib_w = make_quota_window(
        WindowKind::Rolling5h,
        None,
        Ratio::from_parts(sib_used, 1_000_000)?,
        Some(Ratio::from_parts(300_000, 1_000_000)?),
        WindowDuration::ROLLING_5H,
        Some(now.saturating_sub(1_200)),
        None,
        None,
    )
    .with_resets_at(Some(now + 12_600));
    providers.push(make_fleet_provider(
        ProviderId::ClaudePro,
        Some("Sibling"),
        Some(false),
        SourceHealth::SnapshotCache,
        vec![sib_w],
    )?);

    // Balance-only provider without elapsed timing (0%..=100%).
    let bal_w = make_quota_window(
        WindowKind::Balance,
        Some(NonEmptyLabel::new("Credits")?),
        Ratio::from_parts(rng.random_range(0..=1_000_000_u64), 1_000_000)?,
        None,
        WindowDuration::MONTHLY_30D,
        Some(now),
        None,
        None,
    );
    providers.push(make_fleet_provider(
        ProviderId::OpenRouter,
        None,
        None,
        SourceHealth::LiveApi,
        vec![bal_w],
    )?);

    // Stale SnapshotCache provider with aged timestamp.
    let stale_w = make_quota_window(
        WindowKind::Weekly7d,
        None,
        Ratio::from_parts(rng.random_range(0..=1_000_000_u64), 1_000_000)?,
        Some(Ratio::from_parts(400_000, 1_000_000)?),
        WindowDuration::WEEKLY_7D,
        Some(now.saturating_sub(1_800)),
        None,
        None,
    )
    .with_resets_at(Some(now + 360_000));
    providers.push(make_fleet_provider(
        ProviderId::DeepSeek,
        None,
        None,
        SourceHealth::SnapshotCache,
        vec![stale_w],
    )?);
    Ok(())
}

fn build_fleet_snapshot(
    tick: u64,
    now: u64,
    core_states: &[SimProviderState],
    rng: &mut ChaCha8Rng,
) -> Result<DashboardSnapshot, SimViolation> {
    let err_map = |reason: DomainError| SimViolation {
        seed: 0,
        tick,
        reason: reason.to_string(),
    };
    let mut providers = Vec::with_capacity(core_states.len() + 3);
    for (idx, state) in core_states.iter().enumerate() {
        let mut snap = state.to_snapshot(tick, now).map_err(err_map)?;
        if idx == 0 {
            snap.account_label = Some(NonEmptyLabel::new("Primary").map_err(err_map)?);
            snap.account_active = Some(true);
            if let ProviderState::Active { windows, .. } = &mut snap.state {
                let b_ppm = rng.random_range(0..=1_000_000_u64);
                let budget_w = make_quota_window(
                    WindowKind::DailyApi,
                    Some(NonEmptyLabel::new("Daily budget").map_err(err_map)?),
                    Ratio::from_parts(b_ppm, 1_000_000).map_err(err_map)?,
                    Some(Ratio::from_parts(500_000, 1_000_000).map_err(err_map)?),
                    WindowDuration::DAILY_24H,
                    Some(now),
                    None,
                    None,
                )
                .with_resets_at(Some(now + 43_200))
                .with_local_budget(true)
                .with_local_budget_live(true);
                windows.push(budget_w);
            }
        }
        providers.push(snap);
    }
    push_fleet_extras(&mut providers, tick, now, rng).map_err(err_map)?;
    Ok(build_dashboard(now, providers))
}

fn count_pace_events(snapshot: &DashboardSnapshot) -> (u64, u64) {
    let mut burning_hot = 0_u64;
    let mut exhausted = 0_u64;
    for provider in &snapshot.providers {
        if let ProviderState::Active { windows, .. } = &provider.state {
            for w in windows {
                match w.pace {
                    PaceStatus::BurningHot { .. } => burning_hot += 1,
                    PaceStatus::Exhausted => exhausted += 1,
                    PaceStatus::OnPace { .. } | PaceStatus::EarlyBurst | PaceStatus::Unknown => {}
                }
            }
        }
    }
    (burning_hot, exhausted)
}

fn verify_fleet_invariants(
    seed: u64,
    tick: u64,
    snapshot: &DashboardSnapshot,
) -> Result<(u64, u64), SimViolation> {
    if snapshot.bottleneck
        != select_bottleneck_at(snapshot.captured_at_unix_secs, &snapshot.providers)
    {
        return Err(SimViolation {
            seed,
            tick,
            reason: "fleet bottleneck disagrees with select_bottleneck_at".to_owned(),
        });
    }
    if let Some(b) = &snapshot.bottleneck {
        if b.account_label.as_ref().map(NonEmptyLabel::as_str) == Some("Sibling") {
            return Err(SimViolation {
                seed,
                tick,
                reason: "inactive read-only sibling hijacked Layer 0 bottleneck".to_owned(),
            });
        }
        let any_eligible_nonzero = snapshot.providers.iter().any(|p| {
            p.account_active != Some(false)
                && matches!(
                    &p.state,
                    ProviderState::Active { windows, .. }
                        if windows.iter().any(|w| w.used.to_ppm() > 0)
                )
        });
        if any_eligible_nonzero && b.used_ppm == Some(0) {
            return Err(SimViolation {
                seed,
                tick,
                reason: "idle 0% window outranked non-zero eligible window".to_owned(),
            });
        }
    }
    let encoded = serde_json::to_string(snapshot).map_err(|err| SimViolation {
        seed,
        tick,
        reason: format!("fleet snapshot JSON serialize failed: {err}"),
    })?;
    let decoded: DashboardSnapshot =
        serde_json::from_str(&encoded).map_err(|err| SimViolation {
            seed,
            tick,
            reason: format!("fleet snapshot JSON deserialize failed: {err}"),
        })?;
    if decoded != *snapshot {
        return Err(SimViolation {
            seed,
            tick,
            reason: "fleet snapshot JSON round-trip mismatch".to_owned(),
        });
    }
    Ok(count_pace_events(snapshot))
}

/// Runs a deterministic fleet simulation covering multi-account siblings, `Balance`, local
/// budgets, and stale `SnapshotCache` entries to validate Layer 0 bottleneck invariants.
///
/// # Errors
///
/// Returns [`SimViolation`] identifying the exact seed and tick if any invariant fails.
pub fn run_fleet_simulation(config: SimConfig) -> Result<SimReport, SimViolation> {
    let mut rng = ChaCha8Rng::seed_from_u64(config.seed);
    let mut clock = VirtualClock::new(1_765_000_000);
    let mut states = [
        SimProviderState::new(ProviderId::ClaudePro, 1_200),
        SimProviderState::new(ProviderId::GoogleUltra, 4_800),
        SimProviderState::new(ProviderId::ChatGptPlus, 9_600),
        SimProviderState::new(ProviderId::OpenCodeGo, 14_400),
    ];
    let mut resets_observed = 0_u64;
    let mut burning_hot_events = 0_u64;
    let mut exhausted_events = 0_u64;
    let mut final_snapshot = build_fleet_snapshot(0, clock.now_unix_secs(), &states, &mut rng)
        .map_err(|v| SimViolation {
            seed: config.seed,
            ..v
        })?;
    let (bh0, ex0) = verify_fleet_invariants(config.seed, 0, &final_snapshot)?;
    burning_hot_events += bh0;
    exhausted_events += ex0;

    for tick in 1..=config.ticks {
        clock.advance(config.step_secs);
        for state in &mut states {
            resets_observed += state.step(&mut rng, config.step_secs);
        }
        final_snapshot = build_fleet_snapshot(tick, clock.now_unix_secs(), &states, &mut rng)
            .map_err(|v| SimViolation {
                seed: config.seed,
                ..v
            })?;
        let (bh, ex) = verify_fleet_invariants(config.seed, tick, &final_snapshot)?;
        burning_hot_events += bh;
        exhausted_events += ex;
    }

    Ok(SimReport {
        seed: config.seed,
        ticks: config.ticks,
        burning_hot_events,
        exhausted_events,
        resets_observed,
        final_snapshot,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::QuotaWindow;

    #[test]
    fn sim_provider_state_step_resets_degraded_and_consumption() {
        let mut s = SimProviderState::new(ProviderId::ClaudePro, 0);
        let mut rng = ChaCha8Rng::seed_from_u64(42);

        // No reset before 18_000 / 604_800.
        s.elapsed_5h_secs = 17_990;
        s.elapsed_7d_secs = 604_790;
        s.degraded_ticks = 2;
        assert_eq!(s.step(&mut rng, 5), 0);
        assert_eq!(s.elapsed_5h_secs, 17_995);
        assert_eq!(s.elapsed_7d_secs, 604_795);
        assert_eq!(s.degraded_ticks, 1);
        assert_eq!(s.used_5h_ppm, 150_000);

        // Next step hits 18_000 and 604_800 exactly while clearing degraded_ticks to 0.
        assert_eq!(s.step(&mut rng, 5), 2);
        assert_eq!(s.elapsed_5h_secs, 0);
        assert_eq!(s.elapsed_7d_secs, 0);
        assert_eq!(s.used_5h_ppm, 0);
        assert_eq!(s.used_7d_ppm, 0);
        assert_eq!(s.degraded_ticks, 0);

        // Wrap-past preserves remainder modulo window duration.
        s.elapsed_5h_secs = 17_800;
        s.elapsed_7d_secs = 604_700;
        assert_eq!(s.step(&mut rng, 500), 2);
        assert_eq!(s.elapsed_5h_secs, 300);
        assert_eq!(s.elapsed_7d_secs, 400);

        // Over 60 non-resetting steps, observe both burst and steady increments and 25% 7d tracking.
        let mut burst_count = 0_u32;
        let mut steady_count = 0_u32;
        for _ in 0..60 {
            s.elapsed_5h_secs = 0;
            s.elapsed_7d_secs = 0;
            s.used_5h_ppm = 0;
            s.used_7d_ppm = 0;
            s.degraded_ticks = 0;
            let _ = s.step(&mut rng, 1);
            if s.degraded_ticks > 0 {
                continue;
            }
            assert_eq!(s.used_7d_ppm, (s.used_5h_ppm * 25) / 100);
            if s.used_5h_ppm >= 100_000 {
                burst_count += 1;
            } else {
                steady_count += 1;
            }
        }
        assert!(burst_count > 0 && steady_count > burst_count);
    }

    #[test]
    fn sim_provider_state_to_snapshot_covers_degraded_grok_and_sparkline() -> Result<(), DomainError>
    {
        let mut s = SimProviderState::new(ProviderId::GrokUltra, 0);

        s.degraded_ticks = 2;
        let deg2 = s.to_snapshot(1, 1_765_000_000)?;
        assert!(matches!(deg2.state, ProviderState::Degraded { .. }));

        s.degraded_ticks = 1;
        let deg1 = s.to_snapshot(1, 1_765_000_000)?;
        assert!(matches!(deg1.state, ProviderState::Degraded { .. }));

        s.degraded_ticks = 0;
        let grok_t5 = s.to_snapshot(5, 1_765_000_000)?;
        let ProviderState::Active {
            windows, sparkline, ..
        } = grok_t5.state
        else {
            return Err(DomainError::EmptyLabel);
        };
        assert!(windows[0].elapsed.is_none());
        assert_eq!(sparkline[0..3], [15, 23, 30]);

        let grok_t4 = s.to_snapshot(4, 1_765_000_000)?;
        if let ProviderState::Active { windows, .. } = grok_t4.state {
            assert!(windows[0].elapsed.is_some());
        }

        // tick=20 exercises modulo arithmetic distinct from `/` and `+` (`20 % 15 == 5`).
        let grok_t20 = s.to_snapshot(20, 1_765_000_000)?;
        if let ProviderState::Active {
            windows, sparkline, ..
        } = grok_t20.state
        {
            assert!(windows[0].elapsed.is_some());
            assert_eq!(sparkline[0..3], [15, 23, 30]);
        }

        let claude_t5 = SimProviderState::new(ProviderId::ClaudePro, 0).to_snapshot(5, 100)?;
        if let ProviderState::Active { windows, .. } = claude_t5.state {
            assert!(windows[0].elapsed.is_some());
        }
        Ok(())
    }

    fn sample_hot_window() -> Result<QuotaWindow, DomainError> {
        Ok(QuotaWindow {
            kind: WindowKind::Rolling5h,
            pool_label: None,
            used: Ratio::from_parts(400_000, 1_000_000)?,
            elapsed: None,
            window_secs: WindowDuration::ROLLING_5H,
            resets_in_secs: Some(0),
            pace: PaceStatus::BurningHot {
                overrun_ratio: Some(2.0),
                projected_exhaustion_secs: Some(0),
            },
            observed_at_unix_secs: None,
            cost_usd: None,
            budget_usd: None,
            resets_at_unix_secs: None,
            is_local_budget: false,
            local_budget_live: false,
        })
    }

    fn make_test_sim_dash(
        first_win: &QuotaWindow,
        second_win: Option<&QuotaWindow>,
    ) -> Result<DashboardSnapshot, DomainError> {
        let mut providers = Vec::with_capacity(ProviderId::ALL.len());
        for (idx, id) in ProviderId::ALL.iter().copied().enumerate() {
            let state = match (idx, second_win) {
                (0, _) => ProviderState::Active {
                    plan_label: NonEmptyLabel::new(id.display_name())?,
                    windows: vec![first_win.clone()],
                    sparkline: vec![40],
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                (1, Some(w2)) => ProviderState::Active {
                    plan_label: NonEmptyLabel::new(id.display_name())?,
                    windows: vec![w2.clone()],
                    sparkline: vec![40],
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                _ => ProviderState::Degraded {
                    reason: NonEmptyLabel::new("inactive in unit test")?,
                },
            };
            providers.push(ProviderSnapshot {
                id,
                display_name: NonEmptyLabel::new(id.display_name())?,
                short_code: NonEmptyLabel::new(id.short_code())?,
                account_label: None,
                account_active: None,
                source_health: SourceHealth::LiveLocal,
                detected_path: None,
                state,
                last_attempt: None,
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            });
        }
        Ok(build_dashboard(1_765_000_000, providers))
    }

    #[test]
    fn verify_snapshot_invariants_counts_burning_hot_and_rejects_bad_bounds()
    -> Result<(), DomainError> {
        let valid_hot = sample_hot_window()?;
        let two_hot = make_test_sim_dash(&valid_hot, Some(&valid_hot))?;
        assert_eq!(verify_snapshot_invariants(1, 0, &two_hot), Ok((2, 0)));

        let mut max_valid_hot = valid_hot.clone();
        max_valid_hot.pace = PaceStatus::BurningHot {
            overrun_ratio: Some(99.99),
            projected_exhaustion_secs: Some(0),
        };
        assert_eq!(
            verify_snapshot_invariants(1, 0, &make_test_sim_dash(&max_valid_hot, None)?),
            Ok((1, 0))
        );

        for bad_overrun in [f64::INFINITY, 1.0, 100.0] {
            let mut bad_win = valid_hot.clone();
            bad_win.pace = PaceStatus::BurningHot {
                overrun_ratio: Some(bad_overrun),
                projected_exhaustion_secs: Some(0),
            };
            let bad_dash = make_test_sim_dash(&bad_win, None)?;
            assert!(matches!(
                verify_snapshot_invariants(1, 0, &bad_dash),
                Err(err) if err.reason.contains("invalid overrun_ratio")
            ));
        }

        let mut bad_eta = valid_hot;
        bad_eta.resets_in_secs = Some(5);
        bad_eta.pace = PaceStatus::BurningHot {
            overrun_ratio: Some(2.0),
            projected_exhaustion_secs: Some(5),
        };
        let bad_eta_dash = make_test_sim_dash(&bad_eta, None)?;
        assert!(matches!(
            verify_snapshot_invariants(1, 0, &bad_eta_dash),
            Err(err) if err.reason.contains("projected_exhaustion_secs")
        ));
        Ok(())
    }

    #[test]
    fn verify_snapshot_invariants_handles_optional_burst_fields() -> Result<(), DomainError> {
        let mut none_hot = sample_hot_window()?;
        none_hot.pace = PaceStatus::BurningHot {
            overrun_ratio: None,
            projected_exhaustion_secs: None,
        };
        assert_eq!(
            verify_snapshot_invariants(1, 0, &make_test_sim_dash(&none_hot, None)?),
            Ok((1, 0))
        );

        let mut mixed_hot = sample_hot_window()?;
        mixed_hot.pace = PaceStatus::BurningHot {
            overrun_ratio: Some(2.0),
            projected_exhaustion_secs: None,
        };
        assert!(matches!(
            verify_snapshot_invariants(1, 0, &make_test_sim_dash(&mixed_hot, None)?),
            Err(err) if err.reason.contains("both be present or both omitted")
        ));
        Ok(())
    }
}
