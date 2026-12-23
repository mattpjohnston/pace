use crate::domain::{
    BottleneckSummary, DashboardSnapshot, NonEmptyLabel, ObservedWarning, PaceStatus, ProviderId,
    ProviderSnapshot, ProviderState, QuotaWindow, Ratio, SNAPSHOT_SCHEMA_VERSION, UsdAmount,
    WindowDuration, WindowKind,
};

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

/// Resolves a specific `bottleneck` summary back to its exact active provider, account, and window observation.
#[must_use]
pub fn extract_observed_warning_for_bottleneck(
    snapshot: &DashboardSnapshot,
    bottleneck: &BottleneckSummary,
) -> Option<ObservedWarning> {
    let provider = snapshot
        .providers
        .iter()
        .find(|p| p.id == bottleneck.provider_id)?;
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

    for p in &snapshot.providers {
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
        if snapshot
            .bottleneck
            .as_ref()
            .is_some_and(|b| b.provider_id == p.id)
        {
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
