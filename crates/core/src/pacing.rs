use crate::domain::{
    BottleneckSummary, BudgetPeriod, DashboardSnapshot, DomainError, NonEmptyLabel,
    ObservedWarning, PaceStatus, ProviderId, ProviderSnapshot, ProviderState, QuotaWindow, Ratio,
    SNAPSHOT_SCHEMA_VERSION, UsdAmount, WindowDuration, WindowKind,
};
use crate::spend::{civil_from_days, days_from_civil};

const SECS_PER_DAY_I128: i128 = 86_400;
const MIN_CIVIL_DAY: i64 = -719_528;
const MAX_CIVIL_DAY: i64 = 2_932_896;

const FNV1A_64_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV1A_64_PRIME: u64 = 0x0000_0100_0000_01b3;
const OBS_ID_MASK: u64 = 0x0000_ffff_ffff_ffff;

const fn fnv1a_update(mut hash: u64, bytes: &[u8]) -> u64 {
    let mut i = 0;
    while i < bytes.len() {
        hash ^= bytes[i] as u64;
        hash = hash.wrapping_mul(FNV1A_64_PRIME);
        i += 1;
    }
    hash
}

/// Computes a deterministic local opaque observation reference (`obs-<12 hex>`)
/// free of credentials, email addresses, and filesystem paths.
#[must_use]
pub fn compute_observation_id(
    provider_id: ProviderId,
    account_label: Option<&NonEmptyLabel>,
    window: &QuotaWindow,
    captured_at_unix_secs: u64,
) -> NonEmptyLabel {
    let mut h = FNV1A_64_OFFSET;
    h = fnv1a_update(h, provider_id.cli_slug().as_bytes());
    h = fnv1a_update(h, &[0]);
    if let Some(acct) = account_label {
        h = fnv1a_update(h, acct.as_str().as_bytes());
    }
    h = fnv1a_update(h, &[0]);
    h = fnv1a_update(h, window.kind.short_label().as_bytes());
    h = fnv1a_update(h, &[0]);
    if let Some(pool) = window.pool_label.as_ref() {
        h = fnv1a_update(h, pool.as_str().as_bytes());
    }
    h = fnv1a_update(h, &[0]);
    let ts = window
        .observed_at_unix_secs
        .unwrap_or(captured_at_unix_secs);
    h = fnv1a_update(h, &ts.to_be_bytes());
    h = fnv1a_update(h, &window.window_secs.as_secs().to_be_bytes());
    h = fnv1a_update(h, &window.used.to_ppm().to_be_bytes());
    let reset_anchor = window
        .resets_at_unix_secs
        .or_else(|| window.resets_in_secs.map(|r| ts.saturating_add(r)));
    h = fnv1a_update(h, &[u8::from(reset_anchor.is_some())]);
    h = fnv1a_update(h, &reset_anchor.unwrap_or(0).to_be_bytes());
    let id_str = format!("obs-{:012x}", h & OBS_ID_MASK);
    NonEmptyLabel::new(id_str).unwrap_or_else(|_| NonEmptyLabel::fallback())
}

#[must_use]
fn overrun_from_bps(bps: u128) -> f64 {
    // Cap displayed burn multiplier to [1.0001x, 99.99x] so burst conditions stay human-readable.
    let clamped = u32::try_from(bps.clamp(10_001, 999_900)).unwrap_or(999_900);
    f64::from(clamped) / 10_000.0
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

/// Consumed-quota threshold (`50%`, in ppm) at or above which warm-up suppression is overridden.
pub const WARMUP_OVERRIDE_USED_PPM: u32 = 500_000;

/// Display unit for conservative sustainable burn-rate guidance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SustainableRateUnit {
    /// Quota percentage per hour (used for shorter windows or `< 24h` remaining).
    PerHour,
    /// Quota percentage per day (used for multi-day windows with `>= 24h` remaining).
    PerDay,
}

impl SustainableRateUnit {
    /// Duration of this unit in seconds.
    #[must_use]
    pub const fn secs(self) -> u64 {
        match self {
            Self::PerHour => 3_600,
            Self::PerDay => 86_400,
        }
    }

    /// Compact display suffix (`"/hr"` or `"/d"`).
    #[must_use]
    pub const fn short_suffix(self) -> &'static str {
        match self {
            Self::PerHour => "/hr",
            Self::PerDay => "/d",
        }
    }
}

/// Exact integer-ppm sustainable burn rate that never exceeds remaining quota before reset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SustainableBurnRate {
    /// Conservative floor quota share (`0..=1_000_000`) usable per `unit`.
    pub ppm_per_unit: u32,
    /// Display unit matching window cadence and remaining reset time.
    pub unit: SustainableRateUnit,
}

/// Computes a conservative integer-ppm sustainable burn rate matching `formal/pacing_invariants.smt2`.
///
/// Returns `None` for non-recurring `Balance` windows, unknown elapsed ratios, exhausted windows,
/// or missing/expired reset countdowns.
#[must_use]
pub fn sustainable_burn_rate(
    used: Ratio,
    elapsed: Option<Ratio>,
    resets_in_secs: Option<u64>,
    window: WindowDuration,
    kind: WindowKind,
) -> Option<SustainableBurnRate> {
    if kind == WindowKind::Balance || elapsed.is_none() || used.to_ppm() >= 1_000_000 {
        return None;
    }
    let resets = resets_in_secs.filter(|&r| r > 0)?;
    let unit = if window.as_secs() >= 2 * 86_400 && resets >= 86_400 {
        SustainableRateUnit::PerDay
    } else {
        SustainableRateUnit::PerHour
    };
    let effective_unit = u128::from(unit.secs()).min(u128::from(resets));
    let remaining_ppm = u128::from(1_000_000_u32 - used.to_ppm());
    let ppm_per_unit =
        u32::try_from(remaining_ppm.saturating_mul(effective_unit) / u128::from(resets))
            .unwrap_or(1_000_000);
    Some(SustainableBurnRate { ppm_per_unit, unit })
}

/// Formats a compact conservative sustainable burn rate (`"9.3%/hr"`, `"17%/d"`, `"<0.1%/hr"`).
///
/// Returns `None` when reset timing is unavailable, remaining time is shorter than one display
/// unit, or the window is `Balance`, `Unknown`, or `Exhausted`.
#[must_use]
pub fn format_sustainable_burn_rate(window: &QuotaWindow, ref_now: u64) -> Option<String> {
    if window.kind == WindowKind::Balance
        || window.elapsed.is_none()
        || matches!(window.pace, PaceStatus::Unknown | PaceStatus::Exhausted)
    {
        return None;
    }
    let resets =
        effective_resets_in_secs(window.resets_in_secs, window.resets_at_unix_secs, ref_now)?;
    let rate = sustainable_burn_rate(
        window.used,
        window.elapsed,
        Some(resets),
        window.window_secs,
        window.kind,
    )?;
    if resets < rate.unit.secs() {
        return None;
    }
    let tenths = rate.ppm_per_unit / 1_000;
    let suffix = rate.unit.short_suffix();
    Some(if tenths == 0 {
        format!("<0.1%{suffix}")
    } else if tenths >= 100 || tenths.is_multiple_of(10) {
        format!("{}%{suffix}", tenths / 10)
    } else {
        format!("{}.{}%{suffix}", tenths / 10, tenths % 10)
    })
}

/// Formats an `OnPace` verdict with rounded headroom (`"on pace (+N%)"` when `>= 1%`).
#[must_use]
pub fn format_on_pace_verdict(headroom: Ratio) -> String {
    let pct = headroom.percent_rounded();
    if pct >= 1 {
        format!("on pace (+{pct}%)")
    } else {
        "on pace".to_owned()
    }
}

/// Returns the fixed warm-up duration in seconds before low-usage bursts escalate to `BurningHot`.
#[must_use]
pub const fn warmup_secs_for_window(window: WindowDuration) -> u64 {
    let w = window.as_secs();
    if w >= 28 * 86_400 {
        86_400
    } else if w >= 7 * 86_400 {
        21_600
    } else if w >= 18_000 {
        900
    } else {
        w / 20
    }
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

    if u <= e {
        let headroom = Ratio::from_parts(e - u, 1_000_000).unwrap_or(Ratio::ZERO);
        return PaceStatus::OnPace { headroom };
    }

    let w = u128::from(window.as_secs());
    let warmup_secs = u128::from(warmup_secs_for_window(window));
    let in_warmup =
        e == 0 || u128::from(e).saturating_mul(w) < warmup_secs.saturating_mul(1_000_000);
    if u < u64::from(WARMUP_OVERRIDE_USED_PPM) && in_warmup {
        return PaceStatus::EarlyBurst;
    }

    if e == 0 {
        // High burst (>= 50%) right at window reset: never fabricate a multiplier or zero ETA.
        return PaceStatus::BurningHot {
            overrun_ratio: None,
            projected_exhaustion_secs: None,
        };
    }

    let resets = remaining_secs(elapsed, window);
    let num = u128::from(1_000_000_u64 - u)
        .saturating_mul(u128::from(e))
        .saturating_mul(w);
    let den = u128::from(u).saturating_mul(1_000_000_u128);
    let exact_eta = u64::try_from(num / den).unwrap_or(u64::MAX);
    let max_eta = resets.saturating_sub(1);
    let projected_exhaustion_secs = exact_eta.min(max_eta);
    let bps = (u128::from(u).saturating_mul(10_000) + u128::from(e) / 2) / u128::from(e);

    PaceStatus::BurningHot {
        overrun_ratio: Some(overrun_from_bps(bps)),
        projected_exhaustion_secs: Some(projected_exhaustion_secs),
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
    // Non-recurring balance windows never carry fabricated elapsed pacing ratios.
    let effective_elapsed = if kind == WindowKind::Balance {
        None
    } else {
        elapsed
    };
    let (resets_in_secs, pace) = effective_elapsed.map_or_else(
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
        elapsed: effective_elapsed,
        window_secs: window,
        resets_in_secs,
        pace,
        observed_at_unix_secs,
        cost_usd,
        budget_usd,
        resets_at_unix_secs: None,
        is_local_budget: false,
        local_budget_live: false,
    }
}

/// Computes normalized budget consumption ratio from exact tenth-cent integer units.
///
/// # Errors
///
/// Returns [`DomainError::ZeroDenominator`] when `budget` is zero.
pub fn budget_used_ratio(spent: UsdAmount, budget: UsdAmount) -> Result<Ratio, DomainError> {
    Ratio::from_parts(spent.to_tenth_cents(), budget.to_tenth_cents())
}

/// Computes `(elapsed, duration, resets_at_unix_secs)` for the local calendar day containing `now_unix_secs`.
#[must_use]
pub fn calendar_day_window(
    now_unix_secs: u64,
    utc_offset_secs: i32,
) -> (Ratio, WindowDuration, u64) {
    let shifted = i128::from(now_unix_secs) + i128::from(utc_offset_secs);
    let elapsed_secs = u64::try_from(shifted.rem_euclid(SECS_PER_DAY_I128)).unwrap_or(0);
    let total_secs = WindowDuration::DAILY_24H.as_secs();
    let remaining = total_secs.saturating_sub(elapsed_secs);
    let elapsed = Ratio::from_parts(elapsed_secs, total_secs).unwrap_or(Ratio::ZERO);
    (
        elapsed,
        WindowDuration::DAILY_24H,
        now_unix_secs.saturating_add(remaining),
    )
}

/// Computes `(elapsed, duration, resets_at_unix_secs)` for the local calendar month containing `now_unix_secs`.
///
/// Handles 28/29/30/31-day months and leap years via shared Howard Hinnant civil-calendar helpers,
/// falling back cleanly to `WindowDuration::MONTHLY_30D` for extreme out-of-range timestamps.
#[must_use]
pub fn calendar_month_window(
    now_unix_secs: u64,
    utc_offset_secs: i32,
) -> (Ratio, WindowDuration, u64) {
    let shifted = i128::from(now_unix_secs) + i128::from(utc_offset_secs);
    let local_day_i128 = shifted.div_euclid(SECS_PER_DAY_I128);
    let Ok(local_day) = i64::try_from(local_day_i128) else {
        return monthly_fallback_window(now_unix_secs, shifted);
    };
    if !(MIN_CIVIL_DAY..=MAX_CIVIL_DAY).contains(&local_day) {
        return monthly_fallback_window(now_unix_secs, shifted);
    }
    let (year, month, _day) = civil_from_days(local_day);
    let start_day = days_from_civil(year, month, 1);
    let (next_year, next_month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    let end_day = days_from_civil(next_year, next_month, 1);
    let start_shifted = i128::from(start_day) * SECS_PER_DAY_I128;
    let end_shifted = i128::from(end_day) * SECS_PER_DAY_I128;
    let total_i128 = end_shifted - start_shifted;
    let elapsed_i128 = shifted - start_shifted;
    let remaining_i128 = end_shifted - shifted;
    let (Ok(total_secs), Ok(elapsed_secs), Ok(remaining_secs)) = (
        u64::try_from(total_i128),
        u64::try_from(elapsed_i128),
        u64::try_from(remaining_i128),
    ) else {
        return monthly_fallback_window(now_unix_secs, shifted);
    };
    let Ok(duration) = WindowDuration::new(total_secs) else {
        return monthly_fallback_window(now_unix_secs, shifted);
    };
    let elapsed = Ratio::from_parts(elapsed_secs, total_secs).unwrap_or(Ratio::ZERO);
    (
        elapsed,
        duration,
        now_unix_secs.saturating_add(remaining_secs),
    )
}

fn monthly_fallback_window(now_unix_secs: u64, shifted: i128) -> (Ratio, WindowDuration, u64) {
    let total = WindowDuration::MONTHLY_30D.as_secs();
    let elapsed_secs = u64::try_from(shifted.rem_euclid(i128::from(total))).unwrap_or(0);
    let remaining = total.saturating_sub(elapsed_secs);
    let elapsed = Ratio::from_parts(elapsed_secs, total).unwrap_or(Ratio::ZERO);
    (
        elapsed,
        WindowDuration::MONTHLY_30D,
        now_unix_secs.saturating_add(remaining),
    )
}

/// Builds a local spend budget [`QuotaWindow`] anchored to the current local calendar day or month.
///
/// # Errors
///
/// Returns [`DomainError::ZeroDenominator`] when `budget` is zero.
pub fn make_budget_quota_window(
    spent: UsdAmount,
    budget: UsdAmount,
    period: BudgetPeriod,
    pool_label: Option<NonEmptyLabel>,
    now_unix_secs: u64,
    utc_offset_secs: i32,
    observed_at_unix_secs: Option<u64>,
) -> Result<QuotaWindow, DomainError> {
    let used = budget_used_ratio(spent, budget)?;
    let (elapsed, duration, resets_at) = match period {
        BudgetPeriod::Daily => calendar_day_window(now_unix_secs, utc_offset_secs),
        BudgetPeriod::Monthly => calendar_month_window(now_unix_secs, utc_offset_secs),
    };
    let label = pool_label.or_else(|| NonEmptyLabel::new(period.pool_label()).ok());
    Ok(make_quota_window(
        period.window_kind(),
        label,
        used,
        Some(elapsed),
        duration,
        observed_at_unix_secs,
        Some(spent),
        Some(budget),
    )
    .with_resets_at(Some(resets_at))
    .with_local_budget(true)
    .with_local_budget_live(true))
}

/// Returns remaining seconds until reset using `resets_in_secs`, or deriving from an absolute
/// `resets_at_unix_secs` anchor relative to `ref_now` (preserving null elapsed/relative wire fields).
#[must_use]
pub const fn effective_resets_in_secs(
    resets_in_secs: Option<u64>,
    resets_at_unix_secs: Option<u64>,
    ref_now: u64,
) -> Option<u64> {
    if let Some(secs) = resets_in_secs {
        return Some(secs);
    }
    if let Some(ts) = resets_at_unix_secs
        && ts > ref_now
    {
        return Some(ts - ref_now);
    }
    None
}

/// Returns the earliest `observed_at_unix_secs` across `windows` and `credit_balances`, if any.
#[must_use]
pub fn windows_and_balances_min_observed_ts(
    windows: &[QuotaWindow],
    credit_balances: &[crate::domain::CreditBalanceEntry],
) -> Option<u64> {
    windows
        .iter()
        .filter_map(|w| w.observed_at_unix_secs)
        .chain(
            credit_balances
                .iter()
                .filter_map(|b| b.observed_at_unix_secs),
        )
        .min()
}

/// Returns the earliest `observed_at_unix_secs` across a provider's active quota windows and
/// credit balances, falling back to `fallback` when none carry timestamps.
#[must_use]
pub fn provider_min_observed_ts(p: &ProviderSnapshot, fallback: u64) -> u64 {
    let windows = match &p.state {
        ProviderState::Active { windows, .. } => windows.as_slice(),
        ProviderState::Unconfigured { .. } | ProviderState::Degraded { .. } => &[],
    };
    windows_and_balances_min_observed_ts(windows, &p.credit_balances).unwrap_or(fallback)
}

/// Returns `true` when `window` is a local spend budget window synthesized from `budgets.json`
/// for a provider that supports local budget rules.
#[must_use]
pub const fn is_attached_local_budget_window(
    provider_id: ProviderId,
    window: &QuotaWindow,
) -> bool {
    provider_id.capabilities().supports_local_budget && window.is_local_budget
}

/// Canonical lexicographic urgency key for Layer 0/1 window ranking (higher wins).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct WindowUrgencyKey {
    /// Severity tier (`4` Exhausted, `3` `BurningHot`, `2` active `OnPace`/`EarlyBurst`, `1` active Unknown, `0` idle).
    pub tier: u8,
    /// `1` for hard provider limits, `0` for soft local spend budget windows.
    pub hardness: u8,
    /// `1` for fresh observations, `0` for `SnapshotCache` or aged (`>= STALE_OBSERVATION_SECS`).
    pub freshness: u8,
    /// Primary integer metric within `(tier, hardness, freshness)`.
    pub primary: u64,
    /// Secondary integer tie-breaker (inverted ETA on equal lockout, otherwise `1_000_000 - headroom` or `used_ppm`).
    pub secondary: u64,
    /// Tertiary integer tie-breaker (`used_ppm` for `BurningHot`, otherwise `0`).
    pub tertiary: u64,
}

fn urgency_key_with_freshness(
    window: &QuotaWindow,
    ref_now: u64,
    freshness: u8,
) -> WindowUrgencyKey {
    // Higher tuple value = higher urgency bottleneck:
    // Tier 4: Exhausted -> longest lockout remaining (unreset Balance stays 0), then used_ppm
    // Tier 3: BurningHot -> longest projected lockout (resets - eta), smaller eta, used_ppm
    //         (unprojected burst at elapsed == 0 uses primary=0, secondary=0, tertiary=used_ppm)
    // Tier 2: Active OnPace / EarlyBurst (used > 0) -> highest used_ppm, then smallest headroom
    // Tier 1: Active Unknown (used > 0) -> highest used_ppm
    // Tier 0: Idle (used == 0) -> never outranks any non-zero usage window
    let used_ppm = u64::from(window.used.to_ppm());
    let hardness = u8::from(!window.is_local_budget);
    match window.pace {
        PaceStatus::Exhausted => WindowUrgencyKey {
            tier: 4,
            hardness,
            freshness,
            primary: effective_resets_in_secs(
                window.resets_in_secs,
                window.resets_at_unix_secs,
                ref_now,
            )
            .unwrap_or(0),
            secondary: used_ppm,
            tertiary: 0,
        },
        PaceStatus::BurningHot {
            projected_exhaustion_secs: Some(eta),
            ..
        } => {
            let lockout = effective_resets_in_secs(
                window.resets_in_secs,
                window.resets_at_unix_secs,
                ref_now,
            )
            .map_or(0, |r| r.saturating_sub(eta));
            WindowUrgencyKey {
                tier: 3,
                hardness,
                freshness,
                primary: lockout,
                secondary: u64::MAX.saturating_sub(eta),
                tertiary: used_ppm,
            }
        }
        PaceStatus::BurningHot {
            projected_exhaustion_secs: None,
            ..
        } => WindowUrgencyKey {
            tier: 3,
            hardness,
            freshness,
            primary: 0,
            secondary: 0,
            tertiary: used_ppm,
        },
        PaceStatus::EarlyBurst if used_ppm > 0 => WindowUrgencyKey {
            tier: 2,
            hardness,
            freshness,
            primary: used_ppm,
            secondary: 1_000_000,
            tertiary: 0,
        },
        PaceStatus::OnPace { headroom } if used_ppm > 0 => WindowUrgencyKey {
            tier: 2,
            hardness,
            freshness,
            primary: used_ppm,
            secondary: 1_000_000_u64.saturating_sub(u64::from(headroom.to_ppm())),
            tertiary: 0,
        },
        PaceStatus::Unknown if used_ppm > 0 => WindowUrgencyKey {
            tier: 1,
            hardness,
            freshness,
            primary: used_ppm,
            secondary: 0,
            tertiary: 0,
        },
        PaceStatus::EarlyBurst | PaceStatus::OnPace { .. } | PaceStatus::Unknown => {
            WindowUrgencyKey {
                tier: 0,
                hardness,
                freshness,
                primary: 0,
                secondary: 0,
                tertiary: 0,
            }
        }
    }
}

/// Ranks a quota window by urgency relative to `ref_now` assuming a fresh observation.
#[must_use]
pub fn window_urgency_sort_key_at(window: &QuotaWindow, ref_now: u64) -> WindowUrgencyKey {
    urgency_key_with_freshness(window, ref_now, 1)
}

/// Ranks a provider's quota window including effective source freshness relative to `eval_now_unix_secs`.
#[must_use]
pub fn provider_window_urgency_key_at(
    provider: &ProviderSnapshot,
    window: &QuotaWindow,
    captured_at_unix_secs: u64,
    eval_now_unix_secs: u64,
) -> WindowUrgencyKey {
    let source_health = effective_window_source_health(provider, window);
    let observed_at = window
        .observed_at_unix_secs
        .unwrap_or(captured_at_unix_secs);
    let is_stale = source_health == crate::domain::SourceHealth::SnapshotCache
        || eval_now_unix_secs.saturating_sub(observed_at) >= STALE_OBSERVATION_SECS;
    urgency_key_with_freshness(window, eval_now_unix_secs, u8::from(!is_stale))
}

const fn effective_window_source_health(
    provider: &ProviderSnapshot,
    window: &QuotaWindow,
) -> crate::domain::SourceHealth {
    if is_attached_local_budget_window(provider.id, window) {
        if matches!(
            provider.source_health,
            crate::domain::SourceHealth::SnapshotCache
        ) && !window.local_budget_live
        {
            crate::domain::SourceHealth::SnapshotCache
        } else {
            crate::domain::SourceHealth::LiveLocal
        }
    } else {
        provider.source_health
    }
}

/// Selects the single highest-pressure active window across all providers, ranking exhausted
/// lockouts against `eval_now_unix_secs` while anchoring observation IDs and reset bases to
/// `captured_at_unix_secs`.
#[must_use]
pub fn select_bottleneck_evaluated_at(
    captured_at_unix_secs: u64,
    eval_now_unix_secs: u64,
    providers: &[ProviderSnapshot],
) -> Option<BottleneckSummary> {
    let mut best: Option<(WindowUrgencyKey, BottleneckSummary)> = None;
    let skip_inactive_siblings = providers.iter().any(|p| p.account_active != Some(false));

    for provider in providers {
        if skip_inactive_siblings && provider.account_active == Some(false) {
            continue;
        }
        if let ProviderState::Active {
            plan_label,
            windows,
            ..
        } = &provider.state
        {
            for window in windows {
                let key = provider_window_urgency_key_at(
                    provider,
                    window,
                    captured_at_unix_secs,
                    eval_now_unix_secs,
                );
                let replace = best.as_ref().is_none_or(|(best_key, _)| key > *best_key);
                if replace {
                    let observation_id = compute_observation_id(
                        provider.id,
                        provider.account_label.as_ref(),
                        window,
                        captured_at_unix_secs,
                    );
                    let resets_at_unix_secs = window.resets_at_unix_secs.or_else(|| {
                        let anchor_base = window
                            .observed_at_unix_secs
                            .unwrap_or(captured_at_unix_secs);
                        window.resets_in_secs.map(|r| anchor_base.saturating_add(r))
                    });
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
                            plan_label: Some(plan_label.clone()),
                            account_label: provider.account_label.clone(),
                            source_health: Some(effective_window_source_health(provider, window)),
                            observed_at_unix_secs: window.observed_at_unix_secs,
                            observation_id: Some(observation_id),
                            resets_at_unix_secs,
                            used_ppm: Some(window.used.to_ppm()),
                            window_secs: Some(window.window_secs.as_secs()),
                        },
                    ));
                }
            }
        }
    }

    best.map(|(_, summary)| summary)
}

/// Selects the single highest-pressure active window across all providers anchored to `captured_at_unix_secs`.
#[must_use]
pub fn select_bottleneck_at(
    captured_at_unix_secs: u64,
    providers: &[ProviderSnapshot],
) -> Option<BottleneckSummary> {
    select_bottleneck_evaluated_at(captured_at_unix_secs, captured_at_unix_secs, providers)
}

/// Selects the single highest-pressure active window across all providers for Layer 0 display.
#[must_use]
pub fn select_bottleneck(providers: &[ProviderSnapshot]) -> Option<BottleneckSummary> {
    select_bottleneck_at(0, providers)
}

/// Locates the index of the active provider snapshot matching `bottleneck`.
///
/// Matches `(provider_id, account_label)` first and falls back to `provider_id`
/// only when `bottleneck.account_label` is `None`.
#[must_use]
pub fn find_bottleneck_provider_idx(
    providers: &[ProviderSnapshot],
    bottleneck: &BottleneckSummary,
) -> Option<usize> {
    providers
        .iter()
        .position(|p| {
            matches!(p.state, ProviderState::Active { .. })
                && (p.id, &p.account_label) == (bottleneck.provider_id, &bottleneck.account_label)
        })
        .or_else(|| {
            bottleneck.account_label.is_none().then(|| {
                providers.iter().position(|p| {
                    matches!(p.state, ProviderState::Active { .. })
                        && p.id == bottleneck.provider_id
                })
            })?
        })
}

/// Resolves a specific `bottleneck` summary back to its exact active provider, account, and window observation.
#[must_use]
pub fn extract_observed_warning_for_bottleneck(
    snapshot: &DashboardSnapshot,
    bottleneck: &BottleneckSummary,
) -> Option<ObservedWarning> {
    let provider_idx = find_bottleneck_provider_idx(&snapshot.providers, bottleneck)?;
    let provider = snapshot.providers.get(provider_idx)?;
    let ProviderState::Active {
        plan_label,
        windows,
        top_attribution,
        ..
    } = &provider.state
    else {
        return None;
    };
    let target_kind = bottleneck.window_kind;
    let target_pool = bottleneck.pool_label.as_ref();
    let target_reset_anchor = bottleneck.resets_at_unix_secs.or_else(|| {
        let base = bottleneck
            .observed_at_unix_secs
            .unwrap_or(snapshot.captured_at_unix_secs);
        bottleneck.resets_in_secs.map(|r| base.saturating_add(r))
    });
    let window = bottleneck
        .observation_id
        .as_ref()
        .and_then(|obs_id| {
            windows.iter().find(|w| {
                let win_reset_anchor = w.resets_at_unix_secs.or_else(|| {
                    let base = w
                        .observed_at_unix_secs
                        .unwrap_or(snapshot.captured_at_unix_secs);
                    w.resets_in_secs.map(|r| base.saturating_add(r))
                });
                w.kind == target_kind
                    && w.pool_label.as_ref() == target_pool
                    && win_reset_anchor == target_reset_anchor
                    && w.used.percent_rounded() == bottleneck.used_percent
                    && bottleneck.used_ppm.is_none_or(|ppm| w.used.to_ppm() == ppm)
                    && bottleneck
                        .window_secs
                        .is_none_or(|secs| w.window_secs.as_secs() == secs)
                    && w.observed_at_unix_secs == bottleneck.observed_at_unix_secs
                    && compute_observation_id(
                        provider.id,
                        provider.account_label.as_ref(),
                        w,
                        snapshot.captured_at_unix_secs,
                    ) == *obs_id
            })
        })
        .or_else(|| {
            windows
                .iter()
                .filter(|w| {
                    w.kind == target_kind
                        && w.pool_label.as_ref() == target_pool
                        && bottleneck
                            .window_secs
                            .is_none_or(|secs| w.window_secs.as_secs() == secs)
                })
                .max_by_key(|w| window_urgency_sort_key_at(w, snapshot_ref_now(snapshot)))
        })?;
    let observation_id = bottleneck.observation_id.clone().unwrap_or_else(|| {
        compute_observation_id(
            provider.id,
            provider.account_label.as_ref(),
            window,
            snapshot.captured_at_unix_secs,
        )
    });
    let degraded_providers = snapshot
        .providers
        .iter()
        .filter(|p| matches!(p.state, ProviderState::Degraded { .. }))
        .map(|p| p.short_code.clone())
        .collect();

    Some(ObservedWarning {
        observation_id,
        captured_at_unix_secs: snapshot.captured_at_unix_secs,
        evaluated_at_unix_secs: snapshot.evaluated_at_unix_secs,
        provider_id: provider.id,
        display_name: provider.display_name.clone(),
        short_code: provider.short_code.clone(),
        plan_label: plan_label.clone(),
        account_label: provider.account_label.clone(),
        source_health: effective_window_source_health(provider, window),
        window: window.clone(),
        top_attribution: top_attribution.clone(),
        degraded_providers,
        last_attempt: provider.last_attempt.clone(),
    })
}

/// Resolves `snapshot.bottleneck` back to its exact active provider, account, and window observation.
#[must_use]
pub fn extract_observed_warning(snapshot: &DashboardSnapshot) -> Option<ObservedWarning> {
    extract_observed_warning_for_bottleneck(snapshot, snapshot.bottleneck.as_ref()?)
}

/// Builds an immutable [`DashboardSnapshot`] from a list of probed provider snapshots.
#[must_use]
pub fn build_dashboard(
    captured_at_unix_secs: u64,
    mut providers: Vec<ProviderSnapshot>,
) -> DashboardSnapshot {
    for provider in &mut providers {
        if let ProviderState::Active { windows, .. } = &mut provider.state {
            for w in windows {
                if w.resets_at_unix_secs.is_none()
                    && let Some(rem) = w.resets_in_secs
                {
                    let anchor_base = w.observed_at_unix_secs.unwrap_or(captured_at_unix_secs);
                    w.resets_at_unix_secs = Some(anchor_base.saturating_add(rem));
                }
            }
        }
    }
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
    let bottleneck = select_bottleneck_at(captured_at_unix_secs, &providers);

    DashboardSnapshot {
        schema_version: SNAPSHOT_SCHEMA_VERSION,
        captured_at_unix_secs,
        evaluated_at_unix_secs: None,
        active_count,
        degraded_count,
        total_providers,
        bottleneck,
        providers,
    }
}

/// Builds a dashboard snapshot ranking exhausted windows at `evaluated_at_unix_secs` (falling back
/// to `captured_at_unix_secs`) while keeping `captured_at_unix_secs` as the observation anchor.
#[must_use]
pub fn build_dashboard_evaluated_at(
    captured_at_unix_secs: u64,
    evaluated_at_unix_secs: Option<u64>,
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
    let eval_now = evaluated_at_unix_secs.unwrap_or(captured_at_unix_secs);
    let bottleneck = select_bottleneck_evaluated_at(captured_at_unix_secs, eval_now, &providers);

    DashboardSnapshot {
        schema_version: SNAPSHOT_SCHEMA_VERSION,
        captured_at_unix_secs,
        evaluated_at_unix_secs,
        active_count,
        degraded_count,
        total_providers,
        bottleneck,
        providers,
    }
}

/// Age threshold in seconds after which an active observation is treated as stale.
pub const STALE_OBSERVATION_SECS: u64 = 600;

/// Returns the reference UNIX timestamp used to evaluate observation freshness.
#[must_use]
pub fn snapshot_ref_now(snapshot: &DashboardSnapshot) -> u64 {
    snapshot
        .evaluated_at_unix_secs
        .unwrap_or(snapshot.captured_at_unix_secs)
}

/// Returns a short machine-readable freshness or failure slug for `p`, if attention is needed.
#[must_use]
pub fn provider_freshness_tag(
    p: &ProviderSnapshot,
    captured_at: u64,
    ref_now: u64,
) -> Option<&'static str> {
    if let Some(att) = p.last_attempt.as_ref().filter(|a| a.is_failure()) {
        return Some(att.kind.slug());
    }
    if matches!(p.state, ProviderState::Active { .. }) {
        if p.source_health == crate::domain::SourceHealth::SnapshotCache {
            return Some("stale");
        }
        let oldest = provider_min_observed_ts(p, captured_at);
        if ref_now.saturating_sub(oldest) >= STALE_OBSERVATION_SECS {
            return Some("stale");
        }
    }
    None
}

/// Aggregate freshness summary shared by CLI Layer 0, TUI, and desktop tray surfaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotFreshnessSummary {
    /// Freshness/failure slug for `snapshot.bottleneck`, if stale or failing.
    pub bottleneck_tag: Option<&'static str>,
    /// Non-degraded providers that are stale or have a failed `last_attempt`.
    pub attention_count: u8,
    /// `attention_count` excluding the bottleneck provider when it is already counted.
    pub other_attention_count: u8,
    /// `true` when at least one attention provider has a failure kind other than `Stale`.
    pub has_non_stale_failure: bool,
}

/// Computes aggregate stale/failure metadata for `snapshot` without double-counting `Degraded` providers.
#[must_use]
pub fn summarize_snapshot_freshness(snapshot: &DashboardSnapshot) -> SnapshotFreshnessSummary {
    let ref_now = snapshot_ref_now(snapshot);
    let mut attention_count = 0_u8;
    let mut has_non_stale_failure = false;
    let mut bottleneck_tag = None;
    let bottleneck_idx = snapshot
        .bottleneck
        .as_ref()
        .and_then(|b| find_bottleneck_provider_idx(&snapshot.providers, b));

    for (idx, p) in snapshot.providers.iter().enumerate() {
        if matches!(p.state, ProviderState::Degraded { .. }) {
            continue;
        }
        let tag = provider_freshness_tag(p, snapshot.captured_at_unix_secs, ref_now);
        if tag.is_some() {
            attention_count = attention_count.saturating_add(1);
            if p.last_attempt.as_ref().is_some_and(|a| {
                a.is_failure() && a.kind != crate::domain::RefreshAttemptKind::Stale
            }) {
                has_non_stale_failure = true;
            }
        }
        if bottleneck_idx == Some(idx) {
            bottleneck_tag = tag;
        }
    }
    if bottleneck_tag.is_none()
        && let Some(b) = &snapshot.bottleneck
    {
        let b_obs = b
            .observed_at_unix_secs
            .unwrap_or(snapshot.captured_at_unix_secs);
        if b.source_health == Some(crate::domain::SourceHealth::SnapshotCache)
            || ref_now.saturating_sub(b_obs) >= STALE_OBSERVATION_SECS
        {
            bottleneck_tag = Some("stale");
        }
    }
    let other_attention_count = if bottleneck_tag.is_some() {
        attention_count.saturating_sub(1)
    } else {
        attention_count
    };
    SnapshotFreshnessSummary {
        bottleneck_tag,
        attention_count,
        other_attention_count,
        has_non_stale_failure,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        build_dashboard, extract_observed_warning, extract_observed_warning_for_bottleneck,
        make_quota_window, summarize_snapshot_freshness,
    };
    use crate::domain::{
        NonEmptyLabel, ProviderId, ProviderSnapshot, ProviderState, Ratio, SourceHealth,
        WindowDuration, WindowKind,
    };

    fn lbl(s: &str) -> NonEmptyLabel {
        NonEmptyLabel::new(s).unwrap_or_else(|_| NonEmptyLabel::fallback())
    }

    fn make_claude_sibling(
        account: &str,
        plan: &str,
        health: SourceHealth,
        used: f64,
        elapsed: f64,
        now: u64,
    ) -> Result<ProviderSnapshot, Box<dyn std::error::Error>> {
        let active = health == SourceHealth::LiveLocal;
        Ok(ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: lbl("Claude Pro"),
            short_code: lbl("Claude"),
            account_label: Some(lbl(account)),
            account_active: Some(active),
            source_health: health,
            detected_path: Some("/h/.claude".to_owned()),
            state: ProviderState::Active {
                plan_label: lbl(plan),
                windows: vec![make_quota_window(
                    WindowKind::Rolling5h,
                    None,
                    Ratio::new(used)?,
                    Some(Ratio::new(elapsed)?),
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
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        })
    }

    #[test]
    fn extract_observed_warning_matches_exact_sibling_account_and_freshness()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000;
        let personal = make_claude_sibling(
            "Personal",
            "Claude Pro",
            SourceHealth::LiveLocal,
            0.20,
            0.50,
            now,
        )?;
        let work = make_claude_sibling(
            "Work",
            "Claude Max",
            SourceHealth::SnapshotCache,
            0.92,
            0.30,
            now,
        )?;

        assert_eq!(personal.instance_key(), "claude-pro::Personal");
        assert_eq!(work.instance_key(), "claude-pro::Work");

        let snapshot = build_dashboard(now, vec![personal, work]);
        let bottleneck = snapshot.bottleneck.as_ref().ok_or("missing bottleneck")?;
        assert_eq!(
            bottleneck.account_label.as_ref().map(NonEmptyLabel::as_str),
            Some("Personal")
        );
        assert_eq!(bottleneck.used_percent, 20);

        let warning = extract_observed_warning(&snapshot).ok_or("missing warning")?;
        assert_eq!(
            warning.account_label.as_ref().map(NonEmptyLabel::as_str),
            Some("Personal")
        );
        assert_eq!(warning.plan_label.as_str(), "Claude Pro");
        assert_eq!(warning.source_health, SourceHealth::LiveLocal);
        assert_eq!(warning.window.used.percent_rounded(), 20);

        // Fresh active Personal wins Layer 0; stale inactive Work counts under attention/other.
        let freshness = summarize_snapshot_freshness(&snapshot);
        assert_eq!(freshness.bottleneck_tag, None);
        assert_eq!(freshness.attention_count, 1);
        assert_eq!(freshness.other_attention_count, 1);

        // Flip active flags so stale Work (92% BurningHot) becomes eligible and wins Layer 0.
        let mut flipped_providers = snapshot.providers;
        flipped_providers[0].account_active = Some(false);
        flipped_providers[1].account_active = Some(true);
        let flipped = build_dashboard(now, flipped_providers);
        let flipped_b = flipped.bottleneck.as_ref().ok_or("missing flipped b")?;
        let flipped_w = extract_observed_warning_for_bottleneck(&flipped, flipped_b)
            .ok_or("missing flipped warning")?;
        assert_eq!(
            flipped_w.account_label.as_ref().map(NonEmptyLabel::as_str),
            Some("Work")
        );
        assert_eq!(flipped_w.plan_label.as_str(), "Claude Max");
        assert_eq!(flipped_w.source_health, SourceHealth::SnapshotCache);
        assert_eq!(flipped_w.window.used.percent_rounded(), 92);
        let flipped_freshness = summarize_snapshot_freshness(&flipped);
        assert_eq!(flipped_freshness.bottleneck_tag, Some("stale"));
        assert_eq!(flipped_freshness.attention_count, 1);
        assert_eq!(flipped_freshness.other_attention_count, 0);
        Ok(())
    }

    #[test]
    fn named_account_bottleneck_does_not_fall_back_to_different_sibling()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000;
        let personal = ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: lbl("Claude Pro"),
            short_code: lbl("Claude"),
            account_label: Some(lbl("Personal")),
            account_active: Some(true),
            source_health: SourceHealth::SnapshotCache,
            detected_path: Some("/h/.claude".to_owned()),
            state: ProviderState::Active {
                plan_label: lbl("Claude Pro"),
                windows: vec![make_quota_window(
                    WindowKind::Rolling5h,
                    None,
                    Ratio::new(0.20)?,
                    Some(Ratio::new(0.50)?),
                    WindowDuration::ROLLING_5H,
                    Some(now),
                    None,
                    None,
                )],
                sparkline: vec![10, 20],
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };
        let mut snapshot = build_dashboard(now, vec![personal]);
        let work_bottleneck = crate::domain::BottleneckSummary {
            provider_id: ProviderId::ClaudePro,
            provider_short: lbl("Claude"),
            pool_label: None,
            window_kind: WindowKind::Rolling5h,
            used_percent: 92,
            resets_in_secs: Some(12_600),
            pace: crate::domain::PaceStatus::BurningHot {
                overrun_ratio: Some(3.0),
                projected_exhaustion_secs: Some(600),
            },
            plan_label: Some(lbl("Claude Max")),
            account_label: Some(lbl("Work")),
            source_health: Some(SourceHealth::LiveLocal),
            observed_at_unix_secs: Some(now),
            observation_id: Some(lbl("obs-work00000001")),
            resets_at_unix_secs: Some(now + 12_600),
            used_ppm: Some(920_000),
            window_secs: Some(WindowDuration::ROLLING_5H.as_secs()),
        };

        // Must return None instead of returning Personal stamped with Work's observation_id.
        assert!(extract_observed_warning_for_bottleneck(&snapshot, &work_bottleneck).is_none());

        // summarize_snapshot_freshness must also avoid binding Work's bottleneck to stale Personal.
        snapshot.bottleneck = Some(work_bottleneck.clone());
        let freshness = summarize_snapshot_freshness(&snapshot);
        assert_eq!(freshness.bottleneck_tag, None);
        assert_eq!(freshness.attention_count, 1);
        assert_eq!(freshness.other_attention_count, 1);

        // Unnamed bottleneck (account_label: None) still matches an Active provider by provider_id.
        let mut unnamed = work_bottleneck;
        unnamed.account_label = None;
        unnamed.observation_id = None;
        let resolved =
            extract_observed_warning_for_bottleneck(&snapshot, &unnamed).ok_or("expected match")?;
        assert_eq!(
            resolved.account_label.as_ref().map(NonEmptyLabel::as_str),
            Some("Personal")
        );
        Ok(())
    }

    #[test]
    fn balance_window_never_fabricates_elapsed_and_local_budget_uses_live_local_source()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let bal_win = make_quota_window(
            WindowKind::Balance,
            Some(NonEmptyLabel::new("Key limit")?),
            Ratio::new(0.25)?,
            Some(Ratio::new(0.80)?),
            WindowDuration::MONTHLY_30D,
            Some(now),
            None,
            None,
        );
        assert!(bal_win.elapsed.is_none());
        assert!(bal_win.resets_in_secs.is_none());
        assert_eq!(bal_win.pace, crate::PaceStatus::Unknown);

        let local_budget_win = make_quota_window(
            WindowKind::Monthly,
            Some(NonEmptyLabel::new("Monthly budget")?),
            Ratio::new(0.60)?,
            Some(Ratio::new(0.40)?),
            WindowDuration::MONTHLY_30D,
            Some(now),
            crate::domain::UsdAmount::new(12.0).ok(),
            crate::domain::UsdAmount::new(20.0).ok(),
        )
        .with_local_budget(true);
        let snap = build_dashboard(
            now,
            vec![ProviderSnapshot {
                id: ProviderId::Kimi,
                display_name: NonEmptyLabel::new("Kimi")?,
                short_code: NonEmptyLabel::new("Kimi")?,
                account_label: Some(NonEmptyLabel::new("default")?),
                account_active: None,
                source_health: SourceHealth::LiveApi,
                detected_path: None,
                state: ProviderState::Active {
                    plan_label: NonEmptyLabel::new("Moonshot (USD)")?,
                    windows: vec![local_budget_win],
                    sparkline: Vec::new(),
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: Some(crate::domain::QuotaModel::CreditBalance),
                credit_balances: Vec::new(),
            }],
        );
        let b = snap.bottleneck.as_ref().ok_or("expected bottleneck")?;
        assert_eq!(b.source_health, Some(SourceHealth::LiveLocal));
        let warning = extract_observed_warning(&snap).ok_or("expected warning")?;
        assert_eq!(warning.source_health, SourceHealth::LiveLocal);
        Ok(())
    }

    #[test]
    fn cached_and_legacy_local_budgets_report_snapshot_cache_source()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_765_000_000_u64;
        let bal_win = make_quota_window(
            WindowKind::Balance,
            Some(NonEmptyLabel::new("Key limit")?),
            Ratio::new(0.25)?,
            Some(Ratio::new(0.80)?),
            WindowDuration::MONTHLY_30D,
            Some(now),
            None,
            None,
        );
        let base_provider = ProviderSnapshot {
            id: ProviderId::Kimi,
            display_name: NonEmptyLabel::new("Kimi")?,
            short_code: NonEmptyLabel::new("Kimi")?,
            account_label: Some(NonEmptyLabel::new("default")?),
            account_active: None,
            source_health: SourceHealth::LiveApi,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("Plan")?,
                windows: vec![
                    bal_win
                        .clone()
                        .with_local_budget(true)
                        .with_local_budget_live(true),
                ],
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: Some(crate::domain::QuotaModel::CreditBalance),
            credit_balances: Vec::new(),
        };
        let with_window = |src, win: crate::domain::QuotaWindow| ProviderSnapshot {
            source_health: src,
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("Plan").unwrap_or_else(|_| unreachable!()),
                windows: vec![win],
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            ..base_provider.clone()
        };
        let stale_win = bal_win
            .clone()
            .with_local_budget(true)
            .with_local_budget_live(false);
        let legacy_win: crate::domain::QuotaWindow = serde_json::from_value(serde_json::json!({
            "kind": "daily_api", "pool_label": "Daily budget", "used": 0.4, "elapsed": 0.5,
            "window_secs": 86_400, "resets_in_secs": 43_200, "pace": { "kind": "on_pace", "headroom": 0.1 },
            "observed_at_unix_secs": now, "cost_usd": 4.0, "budget_usd": 10.0, "is_local_budget": true
        }))?;
        assert!(!legacy_win.local_budget_live);
        let non_local_win = bal_win.with_local_budget(false);
        let source_of =
            |s: &crate::DashboardSnapshot| s.bottleneck.as_ref().and_then(|x| x.source_health);
        for src in [
            SourceHealth::WebSession,
            SourceHealth::BrowserExtension,
            SourceHealth::LiveApi,
            SourceHealth::SnapshotCache,
        ] {
            let live = build_dashboard(
                now,
                vec![ProviderSnapshot {
                    source_health: src,
                    ..base_provider.clone()
                }],
            );
            assert_eq!(source_of(&live), Some(SourceHealth::LiveLocal));
            let stale = build_dashboard(now, vec![with_window(src, stale_win.clone())]);
            let exp = if src == SourceHealth::SnapshotCache {
                SourceHealth::SnapshotCache
            } else {
                SourceHealth::LiveLocal
            };
            assert_eq!(source_of(&stale), Some(exp));
            let ext = build_dashboard(now, vec![with_window(src, non_local_win.clone())]);
            assert_eq!(source_of(&ext), Some(src));
        }
        let legacy = build_dashboard(
            now,
            vec![with_window(SourceHealth::SnapshotCache, legacy_win)],
        );
        assert_eq!(source_of(&legacy), Some(SourceHealth::SnapshotCache));
        Ok(())
    }
}
