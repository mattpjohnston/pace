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
        // (u / 1_000_000) * 100 * 10_000 bps == u identically.
        return PaceStatus::BurningHot {
            overrun_ratio: overrun_from_bps(u128::from(u)),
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
    let bps = (u128::from(u).saturating_mul(10_000) + u128::from(e) / 2) / u128::from(e);

    PaceStatus::BurningHot {
        overrun_ratio: overrun_from_bps(bps),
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
        resets_at_unix_secs: None,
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
    .with_resets_at(Some(resets_at)))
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

/// Selects the single highest-pressure active window across all providers anchored to `captured_at_unix_secs`.
#[must_use]
pub fn select_bottleneck_at(
    captured_at_unix_secs: u64,
    providers: &[ProviderSnapshot],
) -> Option<BottleneckSummary> {
    let mut best: Option<((u8, u64, u64), BottleneckSummary)> = None;

    for provider in providers {
        if let ProviderState::Active {
            plan_label,
            windows,
            ..
        } = &provider.state
        {
            for window in windows {
                let key = bottleneck_sort_key(window);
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
                            source_health: Some(provider.source_health),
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
                .max_by_key(|w| bottleneck_sort_key(w))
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
        source_health: provider.source_health,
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
    if let ProviderState::Active { windows, .. } = &p.state {
        if p.source_health == crate::domain::SourceHealth::SnapshotCache {
            return Some("stale");
        }
        let oldest = windows
            .iter()
            .filter_map(|w| w.observed_at_unix_secs)
            .chain(
                p.credit_balances
                    .iter()
                    .filter_map(|b| b.observed_at_unix_secs),
            )
            .min()
            .unwrap_or(captured_at);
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
            Some("Work")
        );
        assert_eq!(bottleneck.used_percent, 92);

        let warning = extract_observed_warning(&snapshot).ok_or("missing warning")?;
        assert_eq!(
            warning.account_label.as_ref().map(NonEmptyLabel::as_str),
            Some("Work")
        );
        assert_eq!(warning.plan_label.as_str(), "Claude Max");
        assert_eq!(warning.source_health, SourceHealth::SnapshotCache);
        assert_eq!(warning.window.used.percent_rounded(), 92);

        // Bottleneck is SnapshotCache (stale), while Personal is LiveLocal (fresh).
        let freshness = summarize_snapshot_freshness(&snapshot);
        assert_eq!(freshness.bottleneck_tag, Some("stale"));
        assert_eq!(freshness.attention_count, 1);
        assert_eq!(freshness.other_attention_count, 0);

        // Flip order so fresh account is bottleneck and stale account appears after it.
        let mut flipped_providers = snapshot.providers;
        if let ProviderState::Active { windows, .. } = &mut flipped_providers[0].state {
            windows[0] = make_quota_window(
                WindowKind::Rolling5h,
                None,
                Ratio::ONE,
                Some(Ratio::new(0.30)?),
                WindowDuration::ROLLING_5H,
                Some(now),
                None,
                None,
            );
        }
        let flipped = build_dashboard(now, flipped_providers);
        let flipped_b = flipped.bottleneck.as_ref().ok_or("missing flipped b")?;
        let flipped_w = extract_observed_warning_for_bottleneck(&flipped, flipped_b)
            .ok_or("missing flipped warning")?;
        assert_eq!(
            flipped_w.account_label.as_ref().map(NonEmptyLabel::as_str),
            Some("Personal")
        );
        let flipped_freshness = summarize_snapshot_freshness(&flipped);
        assert_eq!(flipped_freshness.bottleneck_tag, None);
        assert_eq!(flipped_freshness.attention_count, 1);
        assert_eq!(flipped_freshness.other_attention_count, 1);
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
                overrun_ratio: 3.0,
                projected_exhaustion_secs: 600,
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
}
