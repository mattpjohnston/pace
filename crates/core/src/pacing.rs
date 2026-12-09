use crate::domain::{
    BottleneckSummary, DashboardSnapshot, PaceStatus, ProviderSnapshot, ProviderState, QuotaWindow,
    Ratio, SNAPSHOT_SCHEMA_VERSION, WindowDuration, WindowKind,
};

#[must_use]
fn u64_to_f64(value: u64) -> f64 {
    let hi = u32::try_from(value >> 32).unwrap_or(u32::MAX);
    let lo = u32::try_from(value & u64::from(u32::MAX)).unwrap_or(u32::MAX);
    f64::mul_add(f64::from(hi), 4_294_967_296.0, f64::from(lo))
}

#[must_use]
fn floor_nonneg_f64_to_u64(value: f64, upper_bound: u64) -> u64 {
    if !value.is_finite() || value <= 0.0 {
        return 0;
    }
    if value >= u64_to_f64(upper_bound) {
        return upper_bound;
    }
    let mut lo = 0_u64;
    let mut hi = upper_bound;
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        if u64_to_f64(mid) <= value {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    lo
}

/// Computes remaining seconds in the window given `elapsed` fraction and `window` duration.
#[must_use]
pub fn remaining_secs(elapsed: Ratio, window: WindowDuration) -> u64 {
    let w = window.as_secs();
    if elapsed.get() >= 1.0 {
        return 0;
    }
    let elapsed_secs = floor_nonneg_f64_to_u64(elapsed.get() * u64_to_f64(w), w.saturating_sub(1));
    w.saturating_sub(elapsed_secs)
}

#[must_use]
fn quantize_overrun(raw: f64) -> f64 {
    let bps = floor_nonneg_f64_to_u64((raw * 10_000.0).round(), 1_000_000_000).max(10_001);
    u64_to_f64(bps) / 10_000.0
}

/// Evaluates Stephen Few bullet-graph pacing status by comparing `used` quota against `elapsed` time.
///
/// Matches the formal Z3 specification in `formal/pacing_invariants.smt2`.
#[must_use]
pub fn evaluate_pace(used: Ratio, elapsed: Ratio, window: WindowDuration) -> PaceStatus {
    let u = used.get();
    let e = elapsed.get();

    if u >= 1.0 {
        return PaceStatus::Exhausted;
    }

    if e <= 0.0 {
        if u <= 0.0 {
            return PaceStatus::OnPace {
                headroom: Ratio::ZERO,
            };
        }
        // Immediate burst at window start (`elapsed == 0`, `0 < used < 1`).
        let burst_factor = quantize_overrun(u * u64_to_f64(window.as_secs()));
        return PaceStatus::BurningHot {
            overrun_ratio: burst_factor,
            projected_exhaustion_secs: 0,
        };
    }

    if u <= e {
        let headroom_ppm = floor_nonneg_f64_to_u64(((e - u) * 1_000_000.0).round(), 1_000_000);
        let headroom = Ratio::from_parts(headroom_ppm, 1_000_000).unwrap_or(Ratio::ZERO);
        return PaceStatus::OnPace { headroom };
    }

    let burn_rate = u / e;
    let remaining_quota = 1.0 - u;
    let resets = remaining_secs(elapsed, window);
    let raw_eta = (remaining_quota / burn_rate) * u64_to_f64(window.as_secs());
    let max_eta = resets.saturating_sub(1);
    let projected_exhaustion_secs = floor_nonneg_f64_to_u64(raw_eta, max_eta);

    PaceStatus::BurningHot {
        overrun_ratio: quantize_overrun(burn_rate),
        projected_exhaustion_secs,
    }
}

/// Constructs a complete [`QuotaWindow`] with consistent remaining seconds and pacing verdict.
#[must_use]
pub fn make_quota_window(
    kind: WindowKind,
    used: Ratio,
    elapsed: Ratio,
    window: WindowDuration,
    cost_usd: Option<f64>,
    budget_usd: Option<f64>,
) -> QuotaWindow {
    let resets_in_secs = remaining_secs(elapsed, window);
    let pace = evaluate_pace(used, elapsed, window);

    debug_assert!(resets_in_secs <= window.as_secs());
    if let PaceStatus::BurningHot {
        overrun_ratio,
        projected_exhaustion_secs,
    } = pace
    {
        debug_assert!(overrun_ratio.is_finite() && overrun_ratio > 0.0);
        debug_assert!(projected_exhaustion_secs <= resets_in_secs);
    }

    QuotaWindow {
        kind,
        used,
        elapsed,
        window_secs: window.as_secs(),
        resets_in_secs,
        pace,
        cost_usd,
        budget_usd,
    }
}

fn bottleneck_sort_key(window: &QuotaWindow) -> (u8, u64, u8, u64) {
    // Higher tuple value = higher urgency bottleneck.
    // Tier 3: Exhausted
    // Tier 2: BurningHot (smaller ETA => larger inverted ETA)
    // Tier 1: OnPace (higher used% => higher urgency)
    // Tier 0: Unknown
    let used_pct = window.used.percent_rounded();
    match window.pace {
        PaceStatus::Exhausted => (3, u64::MAX, used_pct, u64::MAX),
        PaceStatus::BurningHot {
            projected_exhaustion_secs,
            ..
        } => (
            2,
            u64::MAX.saturating_sub(projected_exhaustion_secs),
            used_pct,
            u64::MAX.saturating_sub(window.resets_in_secs),
        ),
        PaceStatus::OnPace { .. } => (
            1,
            u64::from(used_pct),
            used_pct,
            u64::MAX.saturating_sub(window.resets_in_secs),
        ),
        PaceStatus::Unknown => (0, 0, used_pct, 0),
    }
}

/// Selects the single highest-pressure active window across all providers for Layer 0 display.
#[must_use]
pub fn select_bottleneck(providers: &[ProviderSnapshot]) -> Option<BottleneckSummary> {
    let mut best: Option<((u8, u64, u8, u64), BottleneckSummary)> = None;

    for provider in providers {
        if let ProviderState::Active { windows, .. } = &provider.state {
            for window in windows {
                let key = bottleneck_sort_key(window);
                let replace = best.as_ref().is_none_or(|(best_key, _)| key > *best_key);
                if replace {
                    best = Some((
                        key,
                        BottleneckSummary {
                            provider_id: provider.id,
                            provider_short: provider.short_code.clone(),
                            window_kind: window.kind,
                            used_percent: window.used.percent_rounded(),
                            resets_in_secs: window.resets_in_secs,
                            pace: window.pace,
                        },
                    ));
                }
            }
        }
    }

    best.map(|(_, summary)| summary)
}

/// Builds an immutable [`DashboardSnapshot`] from a list of probed provider snapshots.
#[must_use]
pub fn build_dashboard(
    captured_at_unix_secs: u64,
    providers: Vec<ProviderSnapshot>,
) -> DashboardSnapshot {
    let active_count_usize = providers
        .iter()
        .filter(|p| matches!(p.state, ProviderState::Active { .. }))
        .count();
    let active_count = u8::try_from(active_count_usize).unwrap_or(u8::MAX);
    let total_providers = u8::try_from(providers.len()).unwrap_or(u8::MAX);
    let bottleneck = select_bottleneck(&providers);

    DashboardSnapshot {
        schema_version: SNAPSHOT_SCHEMA_VERSION,
        captured_at_unix_secs,
        active_count,
        total_providers,
        bottleneck,
        providers,
    }
}
