use crate::domain::{
    DashboardSnapshot, DomainError, NonEmptyLabel, PaceStatus, ProviderId, ProviderSnapshot,
    ProviderState, Ratio, SourceHealth, WindowDuration, WindowKind,
};
use crate::pacing::{build_dashboard, evaluate_pace, make_quota_window, select_bottleneck};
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
                source_health: SourceHealth::ParseError,
                detected_path: Some(format!("sim://{}", self.id.cli_slug())),
                state: ProviderState::Degraded {
                    reason: NonEmptyLabel::new("Simulated transient rate-limit probe failure")?,
                },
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
            source_health: SourceHealth::LiveLocal,
            detected_path: Some(format!("sim://{}", self.id.cli_slug())),
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new(self.id.display_name())?,
                windows: vec![w5, w7],
                sparkline,
                top_attribution: None,
            },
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
            reason: format!("expected 5 providers, got {}", snapshot.providers.len()),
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

    if snapshot.bottleneck != select_bottleneck(&snapshot.providers) {
        return Err(SimViolation {
            seed,
            tick,
            reason: "bottleneck disagrees with select_bottleneck optimality".to_owned(),
        });
    }

    let mut burning_hot = 0_u64;
    let mut exhausted = 0_u64;
    let mut active_windows = 0_usize;

    for provider in &snapshot.providers {
        if let ProviderState::Active { windows, .. } = &provider.state {
            for w in windows {
                active_windows += 1;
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
                        if !overrun_ratio.is_finite()
                            || overrun_ratio <= 1.0
                            || overrun_ratio > 99.99
                        {
                            return Err(SimViolation {
                                seed,
                                tick,
                                reason: format!(
                                    "invalid overrun_ratio in BurningHot: {overrun_ratio}"
                                ),
                            });
                        }
                        if let Some(resets) = w.resets_in_secs
                            && resets > 0
                            && projected_exhaustion_secs >= resets
                        {
                            return Err(SimViolation {
                                seed,
                                tick,
                                reason: format!(
                                    "projected_exhaustion_secs ({projected_exhaustion_secs}) >= resets_in_secs ({resets})"
                                ),
                            });
                        }
                    }
                    PaceStatus::Exhausted => {
                        exhausted += 1;
                    }
                    PaceStatus::OnPace { .. } | PaceStatus::Unknown => {}
                }
            }
        }
    }

    if active_windows > 0 && snapshot.bottleneck.is_none() {
        return Err(SimViolation {
            seed,
            tick,
            reason: "active windows exist but bottleneck is None".to_owned(),
        });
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
