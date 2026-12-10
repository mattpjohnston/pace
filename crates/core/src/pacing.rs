use crate::domain::{
    BottleneckSummary, DashboardSnapshot, NonEmptyLabel, PaceStatus, ProviderSnapshot,
    ProviderState, QuotaWindow, Ratio, SNAPSHOT_SCHEMA_VERSION, UsdAmount, WindowDuration,
    WindowKind,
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

#[must_use]
fn quantize_overrun(raw: f64) -> f64 {
    // Cap displayed burn multiplier at 99.99x so burst conditions stay human-readable.
    let bps = floor_nonneg_f64_to_u64((raw * 10_000.0).round(), 999_900).max(10_001);
    u64_to_f64(bps) / 10_000.0
}

/// Computes remaining seconds in the window using exact integer-ppm math matching `formal/pacing_invariants.smt2`.
#[must_use]
pub fn remaining_secs(elapsed: Ratio, window: WindowDuration) -> u64 {
    let e = elapsed.to_ppm();
    if e >= 1_000_000 {
        return 0;
    }
    let w = u128::from(window.as_secs());
    let elapsed_secs = u128::from(e).saturating_mul(w) / 1_000_000;
    u64::try_from(w.saturating_sub(elapsed_secs)).unwrap_or(u64::MAX)
}

/// Evaluates Stephen Few bullet-graph pacing status by comparing `used` quota against `elapsed` time.
///
/// Uses integer ppm representation (`0..=1_000_000`) aligned with `formal/pacing_invariants.smt2`.
#[must_use]
pub fn evaluate_pace(used: Ratio, elapsed: Ratio, window: WindowDuration) -> PaceStatus {
    let u = u64::from(used.to_ppm());
    let e = u64::from(elapsed.to_ppm());

    if u >= 1_000_000 {
        return PaceStatus::Exhausted;
    }

    if e == 0 {
        if u == 0 {
            return PaceStatus::OnPace {
                headroom: Ratio::ZERO,
            };
        }
        // Immediate burst at window start (`elapsed == 0`, `0 < used < 1`).
        let burst = (u64_to_f64(u) / 1_000_000.0) * 100.0;
        return PaceStatus::BurningHot {
            overrun_ratio: quantize_overrun(burst),
            projected_exhaustion_secs: 0,
        };
    }

    if u <= e {
        let headroom = Ratio::from_parts(e - u, 1_000_000).unwrap_or(Ratio::ZERO);
        return PaceStatus::OnPace { headroom };
    }

    let resets = remaining_secs(elapsed, window);
    let num = u128::from(1_000_000_u64 - u)
        .saturating_mul(u128::from(e))
        .saturating_mul(u128::from(window.as_secs()));
    let den = u128::from(u).saturating_mul(1_000_000_u128);
    let exact_eta = u64::try_from(num / den).unwrap_or(u64::MAX);
    let max_eta = resets.saturating_sub(1);
    let projected_exhaustion_secs = exact_eta.min(max_eta);
    let burn_rate = u64_to_f64(u) / u64_to_f64(e);

    PaceStatus::BurningHot {
        overrun_ratio: quantize_overrun(burn_rate),
        projected_exhaustion_secs,
    }
}

/// Constructs a complete [`QuotaWindow`] with explicit `Unknown` handling when `elapsed` is absent.
#[must_use]
#[allow(
    clippy::too_many_arguments,
    reason = "2026-12-10: explicit pure window constructor keeps optional fields typed without a builder indirection"
)]
pub fn make_quota_window(
    kind: WindowKind,
    pool_label: Option<NonEmptyLabel>,
    used: Ratio,
    elapsed: Option<Ratio>,
    window: WindowDuration,
    observed_at_unix_secs: Option<u64>,
    cost_usd: Option<UsdAmount>,
    budget_usd: Option<UsdAmount>,
) -> QuotaWindow {
    let (resets_in_secs, pace) = elapsed.map_or_else(
        || {
            let pace = if used.to_ppm() >= 1_000_000 {
                PaceStatus::Exhausted
            } else {
                PaceStatus::Unknown
            };
            (None, pace)
        },
        |e| {
            let resets = remaining_secs(e, window);
            let pace = evaluate_pace(used, e, window);
            (Some(resets), pace)
        },
    );

    QuotaWindow {
        kind,
        pool_label,
        used,
        elapsed,
        window_secs: window,
        resets_in_secs,
        pace,
        observed_at_unix_secs,
        cost_usd,
        budget_usd,
    }
}

fn bottleneck_sort_key(window: &QuotaWindow) -> (u8, u64, u64) {
    // Higher tuple value = higher urgency bottleneck.
    // Tier 3: Exhausted -> longest lockout remaining first
    // Tier 2: BurningHot -> smallest ETA first, tie-break highest used ppm
    // Tier 1: OnPace -> smallest headroom first, tie-break highest used ppm
    // Tier 0: Unknown -> highest used ppm first
    let used_ppm = u64::from(window.used.to_ppm());
    match window.pace {
        PaceStatus::Exhausted => (3, window.resets_in_secs.unwrap_or(0), used_ppm),
        PaceStatus::BurningHot {
            projected_exhaustion_secs,
            ..
        } => (
            2,
            u64::MAX.saturating_sub(projected_exhaustion_secs),
            used_ppm,
        ),
        PaceStatus::OnPace { headroom } => (
            1,
            u64::MAX.saturating_sub(u64::from(headroom.to_ppm())),
            used_ppm,
        ),
        PaceStatus::Unknown => (0, used_ppm, 0),
    }
}

/// Selects the single highest-pressure active window across all providers for Layer 0 display.
#[must_use]
pub fn select_bottleneck(providers: &[ProviderSnapshot]) -> Option<BottleneckSummary> {
    let mut best: Option<((u8, u64, u64), BottleneckSummary)> = None;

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
                            pool_label: window.pool_label.clone(),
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
    let degraded_count_usize = providers
        .iter()
        .filter(|p| matches!(p.state, ProviderState::Degraded { .. }))
        .count();
    let active_count = u8::try_from(active_count_usize).unwrap_or(u8::MAX);
    let degraded_count = u8::try_from(degraded_count_usize).unwrap_or(u8::MAX);
    let total_providers = u8::try_from(providers.len()).unwrap_or(u8::MAX);
    let bottleneck = select_bottleneck(&providers);

    DashboardSnapshot {
        schema_version: SNAPSHOT_SCHEMA_VERSION,
        captured_at_unix_secs,
        active_count,
        degraded_count,
        total_providers,
        bottleneck,
        providers,
    }
}
