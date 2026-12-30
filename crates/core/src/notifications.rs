use crate::domain::{DashboardSnapshot, PaceStatus, ProviderId, ProviderState, WindowKind};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Schema version for persisted reset-notification tracking and receipt state.
pub const RESET_NOTIFICATIONS_SCHEMA_VERSION: u32 = 1;

/// Maximum number of deduplication receipts retained on disk.
pub const MAX_RESET_RECEIPTS: usize = 128;

/// Clock/API jitter tolerance (in seconds) when matching a reset boundary against receipts or tracked windows.
pub const RESET_BOUNDARY_JITTER_SECS: u64 = 60;

/// Minimum rounded usage percentage that qualifies a window as constrained for reset notification.
pub const RESET_NOTIFY_MIN_USED_PERCENT: u8 = 80;

/// Stable identity of one provider quota window across polls and restarts.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WindowIdentityKey {
    /// Closed provider identifier.
    pub provider_id: ProviderId,
    /// Optional non-secret account or workspace scope label.
    pub account_label: Option<String>,
    /// Quota window cadence (`5h`, `7d`, `30d`, `Day`).
    pub window_kind: WindowKind,
    /// Optional sub-pool label (e.g. `Gemini`, `Claude & GPT`).
    pub pool_label: Option<String>,
}

/// Last observed state of an active quota window used to detect reset transitions.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct TrackedResetWindow {
    /// Window identity.
    pub key: WindowIdentityKey,
    /// Optional configured short display label (used for custom providers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_short: Option<String>,
    /// Known UNIX timestamp when this quota cycle resets.
    pub resets_at_unix_secs: u64,
    /// Last rounded usage percentage observed in this cycle (`0..=100`).
    pub last_used_percent: u8,
    /// Sticky flag indicating the window reached a constrained state during this cycle.
    pub was_constrained: bool,
}

/// Durable receipt proving a reset notification was delivered for a specific window cycle.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct LimitResetNotificationReceipt {
    /// Closed provider identifier.
    pub provider_id: ProviderId,
    /// Optional non-secret account or workspace scope label.
    pub account_label: Option<String>,
    /// Quota window cadence.
    pub window_kind: WindowKind,
    /// Optional sub-pool label.
    pub pool_label: Option<String>,
    /// UNIX timestamp of the reset boundary that triggered this notification.
    pub reset_at_unix_secs: u64,
    /// UNIX timestamp when delivery succeeded.
    pub notified_at_unix_secs: u64,
}

impl LimitResetNotificationReceipt {
    /// Returns the [`WindowIdentityKey`] corresponding to this receipt.
    #[must_use]
    pub fn identity_key(&self) -> WindowIdentityKey {
        WindowIdentityKey {
            provider_id: self.provider_id,
            account_label: self.account_label.clone(),
            window_kind: self.window_kind,
            pool_label: self.pool_label.clone(),
        }
    }

    fn matches_key(&self, key: &WindowIdentityKey) -> bool {
        self.provider_id == key.provider_id
            && self.account_label == key.account_label
            && self.window_kind == key.window_kind
            && self.pool_label == key.pool_label
    }
}

/// Secret-free notification payload produced when a constrained quota window resets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResetNotificationEvent {
    /// Receipt to persist once OS delivery succeeds.
    pub receipt: LimitResetNotificationReceipt,
    /// Short notification title.
    pub title: String,
    /// Concise notification body.
    pub body: String,
}

/// Persisted state tracking active windows and delivered reset-notification receipts.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct ResetNotificationState {
    /// Schema version for safe forward/backward loading.
    pub schema_version: u32,
    /// Currently tracked windows with known reset timestamps.
    pub tracked: Vec<TrackedResetWindow>,
    /// Bounded list of delivered notification receipts.
    pub receipts: Vec<LimitResetNotificationReceipt>,
}

impl Default for ResetNotificationState {
    fn default() -> Self {
        Self {
            schema_version: RESET_NOTIFICATIONS_SCHEMA_VERSION,
            tracked: Vec::new(),
            receipts: Vec::new(),
        }
    }
}

/// Returns `true` when `state.receipts` already contains a receipt for `key` within `±RESET_BOUNDARY_JITTER_SECS`
/// of `reset_at_unix_secs`.
#[must_use]
pub fn has_receipt(
    state: &ResetNotificationState,
    key: &WindowIdentityKey,
    reset_at_unix_secs: u64,
) -> bool {
    state.receipts.iter().any(|receipt| {
        receipt.matches_key(key)
            && receipt.reset_at_unix_secs.abs_diff(reset_at_unix_secs) <= RESET_BOUNDARY_JITTER_SECS
    })
}

/// Inserts or deduplicates `receipt` by `(key, ±RESET_BOUNDARY_JITTER_SECS)` and bounds `state.receipts`
/// to [`MAX_RESET_RECEIPTS`] by evicting the oldest `notified_at_unix_secs`.
pub fn record_receipt(state: &mut ResetNotificationState, receipt: LimitResetNotificationReceipt) {
    let key = receipt.identity_key();
    if let Some(existing) = state.receipts.iter_mut().find(|entry| {
        entry.matches_key(&key)
            && entry
                .reset_at_unix_secs
                .abs_diff(receipt.reset_at_unix_secs)
                <= RESET_BOUNDARY_JITTER_SECS
    }) {
        existing.notified_at_unix_secs = existing
            .notified_at_unix_secs
            .max(receipt.notified_at_unix_secs);
    } else {
        state.receipts.push(receipt);
    }

    while state.receipts.len() > MAX_RESET_RECEIPTS {
        if let Some((oldest_idx, _)) = state
            .receipts
            .iter()
            .enumerate()
            .min_by_key(|(_, entry)| (entry.notified_at_unix_secs, entry.reset_at_unix_secs))
        {
            state.receipts.remove(oldest_idx);
        } else {
            break;
        }
    }
}

struct ActiveWindowSample {
    key: WindowIdentityKey,
    provider_short: Option<String>,
    resets_at_unix_secs: u64,
    used_percent: u8,
    is_constrained: bool,
}

fn format_reset_notification(
    key: &WindowIdentityKey,
    provider_short: Option<&str>,
) -> (String, String) {
    let display_short = provider_short
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| key.provider_id.short_code());
    let title = format!("{display_short} limit reset");
    let base_window = key.window_kind.short_label();
    let window_label = key
        .pool_label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(
            || base_window.to_owned(),
            |pool| format!("{pool} {base_window}"),
        );
    let body = key
        .account_label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(
            || format!("{window_label} allowance reset and is ready to use."),
            |account| format!("{window_label} ({account}) allowance reset and is ready to use."),
        );
    (title, body)
}

fn extract_active_windows(
    snapshot: &DashboardSnapshot,
    now_secs: u64,
) -> BTreeMap<WindowIdentityKey, ActiveWindowSample> {
    let mut active: BTreeMap<WindowIdentityKey, ActiveWindowSample> = BTreeMap::new();
    for provider in &snapshot.providers {
        let ProviderState::Active { windows, .. } = &provider.state else {
            continue;
        };
        let account_label = provider
            .account_label
            .as_ref()
            .map(|label| label.as_str().to_owned());
        let provider_short = matches!(provider.id, ProviderId::Custom(_))
            .then(|| provider.short_code.as_str().to_owned());
        for window in windows {
            let Some(resets_at_unix_secs) = window.resets_at_unix_secs.or_else(|| {
                let anchor = window
                    .observed_at_unix_secs
                    .unwrap_or(snapshot.captured_at_unix_secs);
                window.resets_in_secs.map(|rem| anchor.saturating_add(rem))
            }) else {
                continue;
            };
            if resets_at_unix_secs <= now_secs {
                continue;
            }
            let used_percent = window.used.percent_rounded();
            let is_constrained = matches!(
                window.pace,
                PaceStatus::BurningHot { .. } | PaceStatus::Exhausted
            ) || used_percent >= RESET_NOTIFY_MIN_USED_PERCENT;
            let key = WindowIdentityKey {
                provider_id: provider.id,
                account_label: account_label.clone(),
                window_kind: window.kind,
                pool_label: window
                    .pool_label
                    .as_ref()
                    .map(|label| label.as_str().to_owned()),
            };
            let candidate = ActiveWindowSample {
                key: key.clone(),
                provider_short: provider_short.clone(),
                resets_at_unix_secs,
                used_percent,
                is_constrained,
            };
            let should_insert = active.get(&key).is_none_or(|existing| {
                (
                    candidate.is_constrained,
                    candidate.used_percent,
                    candidate.resets_at_unix_secs,
                ) > (
                    existing.is_constrained,
                    existing.used_percent,
                    existing.resets_at_unix_secs,
                )
            });
            if should_insert {
                active.insert(key, candidate);
            }
        }
    }
    active
}

/// Evaluates `snapshot` at `now_secs` against `state`, updates `state.tracked`, and returns
/// deduplicated [`ResetNotificationEvent`] items for previously constrained windows that reset.
///
/// Cold starts (when `state.tracked` is empty) seed active future windows and emit zero events.
/// Callers persist receipts via [`record_receipt`] only after OS delivery succeeds.
#[must_use]
pub fn evaluate_reset_notifications(
    state: &mut ResetNotificationState,
    snapshot: &DashboardSnapshot,
    now_secs: u64,
) -> Vec<ResetNotificationEvent> {
    state.schema_version = RESET_NOTIFICATIONS_SCHEMA_VERSION;
    let active_by_key = extract_active_windows(snapshot, now_secs);

    if state.tracked.is_empty() {
        state.tracked = active_by_key
            .into_values()
            .map(|sample| TrackedResetWindow {
                key: sample.key,
                provider_short: sample.provider_short,
                resets_at_unix_secs: sample.resets_at_unix_secs,
                last_used_percent: sample.used_percent,
                was_constrained: sample.is_constrained,
            })
            .collect();
        return Vec::new();
    }

    let mut events: Vec<ResetNotificationEvent> = Vec::new();
    let mut next_tracked: BTreeMap<WindowIdentityKey, TrackedResetWindow> = BTreeMap::new();
    let previous_tracked = std::mem::take(&mut state.tracked);

    for prev in previous_tracked {
        let cur = active_by_key.get(&prev.key);
        let passed_boundary = prev.resets_at_unix_secs <= now_secs;
        let advanced_cycle_and_dropped = cur.is_some_and(|sample| {
            sample.resets_at_unix_secs
                > prev
                    .resets_at_unix_secs
                    .saturating_add(RESET_BOUNDARY_JITTER_SECS)
                && sample.used_percent < prev.last_used_percent
        });

        if prev.was_constrained
            && (passed_boundary || advanced_cycle_and_dropped)
            && !has_receipt(state, &prev.key, prev.resets_at_unix_secs)
            && !events.iter().any(|existing| {
                existing.receipt.matches_key(&prev.key)
                    && existing
                        .receipt
                        .reset_at_unix_secs
                        .abs_diff(prev.resets_at_unix_secs)
                        <= RESET_BOUNDARY_JITTER_SECS
            })
        {
            let display_short = cur
                .and_then(|s| s.provider_short.as_deref())
                .or(prev.provider_short.as_deref());
            let (title, body) = format_reset_notification(&prev.key, display_short);
            events.push(ResetNotificationEvent {
                receipt: LimitResetNotificationReceipt {
                    provider_id: prev.key.provider_id,
                    account_label: prev.key.account_label.clone(),
                    window_kind: prev.key.window_kind,
                    pool_label: prev.key.pool_label.clone(),
                    reset_at_unix_secs: prev.resets_at_unix_secs,
                    notified_at_unix_secs: now_secs,
                },
                title,
                body,
            });
        }

        if let Some(sample) = cur {
            let same_cycle = !passed_boundary
                && sample
                    .resets_at_unix_secs
                    .abs_diff(prev.resets_at_unix_secs)
                    <= RESET_BOUNDARY_JITTER_SECS;
            let was_constrained = sample.is_constrained || (same_cycle && prev.was_constrained);
            let resets_at_unix_secs = if same_cycle {
                prev.resets_at_unix_secs
            } else {
                sample.resets_at_unix_secs
            };
            next_tracked.insert(
                prev.key.clone(),
                TrackedResetWindow {
                    key: prev.key,
                    provider_short: sample.provider_short.clone().or(prev.provider_short),
                    resets_at_unix_secs,
                    last_used_percent: sample.used_percent,
                    was_constrained,
                },
            );
        } else if !passed_boundary {
            next_tracked.insert(prev.key.clone(), prev);
        }
    }

    for (key, sample) in active_by_key {
        next_tracked
            .entry(key)
            .or_insert_with(|| TrackedResetWindow {
                key: sample.key,
                provider_short: sample.provider_short,
                resets_at_unix_secs: sample.resets_at_unix_secs,
                last_used_percent: sample.used_percent,
                was_constrained: sample.is_constrained,
            });
    }

    state.tracked = next_tracked.into_values().collect();
    events
}

#[cfg(test)]
mod tests {
    use super::{
        LimitResetNotificationReceipt, MAX_RESET_RECEIPTS, RESET_BOUNDARY_JITTER_SECS,
        RESET_NOTIFICATIONS_SCHEMA_VERSION, ResetNotificationState, WindowIdentityKey,
        evaluate_reset_notifications, has_receipt, record_receipt,
    };
    use crate::{
        DashboardSnapshot, NonEmptyLabel, PaceStatus, ProviderId, ProviderSnapshot, ProviderState,
        QuotaWindow, Ratio, SourceHealth, WindowDuration, WindowKind, build_dashboard,
        make_quota_window,
    };

    fn label(s: &str) -> NonEmptyLabel {
        NonEmptyLabel::new(s).unwrap_or_else(|_| NonEmptyLabel::fallback())
    }

    fn ratio(v: f64) -> Ratio {
        Ratio::new(v).unwrap_or(Ratio::ZERO)
    }

    fn active_window(
        kind: WindowKind,
        pool: Option<&str>,
        used: f64,
        elapsed: f64,
        resets_at: u64,
        observed_at: u64,
    ) -> QuotaWindow {
        make_quota_window(
            kind,
            pool.map(label),
            ratio(used),
            Some(ratio(elapsed)),
            WindowDuration::new(kind.default_duration_secs()).unwrap_or(WindowDuration::ROLLING_5H),
            Some(observed_at),
            None,
            None,
        )
        .with_resets_at(Some(resets_at))
    }

    fn active_provider(
        id: ProviderId,
        account: Option<&str>,
        windows: Vec<QuotaWindow>,
    ) -> ProviderSnapshot {
        ProviderSnapshot {
            id,
            display_name: label(id.display_name()),
            short_code: label(id.short_code()),
            account_label: account.map(label),
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: label(id.display_name()),
                windows,
                sparkline: vec![],
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        }
    }

    fn degraded_provider(id: ProviderId, account: Option<&str>) -> ProviderSnapshot {
        ProviderSnapshot {
            id,
            display_name: label(id.display_name()),
            short_code: label(id.short_code()),
            account_label: account.map(label),
            account_active: None,
            source_health: SourceHealth::ParseError,
            detected_path: None,
            state: ProviderState::Degraded {
                reason: label("temporary refresh failure"),
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        }
    }

    fn snapshot_at(now: u64, providers: Vec<ProviderSnapshot>) -> DashboardSnapshot {
        build_dashboard(now, providers)
    }

    #[test]
    fn cold_start_seeds_future_windows_and_emits_nothing() {
        let mut state = ResetNotificationState::default();
        assert_eq!(state.schema_version, RESET_NOTIFICATIONS_SCHEMA_VERSION);

        let snap = snapshot_at(
            1_000,
            vec![active_provider(
                ProviderId::ClaudePro,
                Some("Personal"),
                vec![
                    active_window(WindowKind::Rolling5h, None, 0.95, 0.50, 10_000, 1_000),
                    // Already-expired stale window must not be seeded on cold start.
                    active_window(WindowKind::Weekly7d, None, 1.0, 1.0, 900, 900),
                ],
            )],
        );

        let events = evaluate_reset_notifications(&mut state, &snap, 1_000);
        assert_eq!(events, Vec::new());
        assert_eq!(state.tracked.len(), 1);
        assert_eq!(state.tracked[0].key.window_kind, WindowKind::Rolling5h);
        assert_eq!(state.tracked[0].resets_at_unix_secs, 10_000);
        assert!(state.tracked[0].was_constrained);
    }

    #[test]
    fn constrained_window_emits_once_on_passed_boundary_even_when_degraded() {
        let mut state = ResetNotificationState::default();
        let seed_snap = snapshot_at(
            1_000,
            vec![active_provider(
                ProviderId::ClaudePro,
                Some("Personal"),
                vec![active_window(
                    WindowKind::Rolling5h,
                    None,
                    0.85,
                    0.90,
                    2_000,
                    1_000,
                )],
            )],
        );
        assert_eq!(
            evaluate_reset_notifications(&mut state, &seed_snap, 1_000),
            Vec::new()
        );

        // Provider is transiently degraded before reset: window stays tracked.
        let degraded_before = snapshot_at(
            1_500,
            vec![degraded_provider(ProviderId::ClaudePro, Some("Personal"))],
        );
        assert_eq!(
            evaluate_reset_notifications(&mut state, &degraded_before, 1_500),
            Vec::new()
        );
        assert_eq!(state.tracked.len(), 1);

        // Sleep/wake past reset boundary while still degraded emits exactly once.
        let degraded_after = snapshot_at(
            2_100,
            vec![degraded_provider(ProviderId::ClaudePro, Some("Personal"))],
        );
        let events = evaluate_reset_notifications(&mut state, &degraded_after, 2_100);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].title, "Claude limit reset");
        assert_eq!(
            events[0].body,
            "5h (Personal) allowance reset and is ready to use."
        );
        assert_eq!(events[0].receipt.reset_at_unix_secs, 2_000);
        assert_eq!(events[0].receipt.notified_at_unix_secs, 2_100);
        assert_eq!(state.tracked, Vec::new());

        record_receipt(&mut state, events[0].receipt.clone());

        // Repeated polls and sleep/wake reload emit zero duplicates.
        let serialized = serde_json::to_string(&state).unwrap_or_default();
        let mut reloaded: ResetNotificationState =
            serde_json::from_str(&serialized).unwrap_or_default();
        let fresh_after = snapshot_at(
            2_200,
            vec![active_provider(
                ProviderId::ClaudePro,
                Some("Personal"),
                vec![active_window(
                    WindowKind::Rolling5h,
                    None,
                    0.0,
                    0.02,
                    20_000,
                    2_200,
                )],
            )],
        );
        assert_eq!(
            evaluate_reset_notifications(&mut reloaded, &fresh_after, 2_200),
            Vec::new()
        );
        assert_eq!(
            evaluate_reset_notifications(&mut reloaded, &fresh_after, 2_230),
            Vec::new()
        );
    }

    #[test]
    fn emits_on_new_later_reset_with_dropped_usage_and_dedups_jitter() {
        let mut state = ResetNotificationState::default();
        let seed = snapshot_at(
            1_000,
            vec![active_provider(
                ProviderId::ChatGptPlus,
                None,
                vec![active_window(
                    WindowKind::Rolling5h,
                    None,
                    0.92,
                    0.40,
                    10_000,
                    1_000,
                )],
            )],
        );
        assert_eq!(
            evaluate_reset_notifications(&mut state, &seed, 1_000),
            Vec::new()
        );

        // Early reset (e.g. reset token redeemed) at now=5_000: new cycle resets_at=23_000, usage dropped to 5%.
        let early_reset = snapshot_at(
            5_000,
            vec![active_provider(
                ProviderId::ChatGptPlus,
                None,
                vec![active_window(
                    WindowKind::Rolling5h,
                    None,
                    0.05,
                    0.01,
                    23_000,
                    5_000,
                )],
            )],
        );
        let events = evaluate_reset_notifications(&mut state, &early_reset, 5_000);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].title, "Codex limit reset");
        assert_eq!(events[0].body, "5h allowance reset and is ready to use.");
        assert_eq!(events[0].receipt.reset_at_unix_secs, 10_000);
        record_receipt(&mut state, events[0].receipt.clone());

        let key = WindowIdentityKey {
            provider_id: ProviderId::ChatGptPlus,
            account_label: None,
            window_kind: WindowKind::Rolling5h,
            pool_label: None,
        };
        assert!(has_receipt(&state, &key, 10_000));
        assert!(has_receipt(
            &state,
            &key,
            10_000 + RESET_BOUNDARY_JITTER_SECS
        ));
        assert!(has_receipt(
            &state,
            &key,
            10_000 - RESET_BOUNDARY_JITTER_SECS
        ));
        assert!(!has_receipt(
            &state,
            &key,
            10_000 + RESET_BOUNDARY_JITTER_SECS + 1
        ));

        // Simulate reload with slightly jittered tracked reset_at (+45s) — receipt suppresses duplicate.
        state.tracked = vec![super::TrackedResetWindow {
            key,
            provider_short: None,
            resets_at_unix_secs: 10_045,
            last_used_percent: 92,
            was_constrained: true,
        }];
        let after_jitter = snapshot_at(10_100, vec![]);
        assert_eq!(
            evaluate_reset_notifications(&mut state, &after_jitter, 10_100),
            Vec::new()
        );
    }

    #[test]
    fn was_constrained_is_sticky_within_same_cycle_even_if_pace_cools_down() {
        let mut state = ResetNotificationState::default();
        // 50% used at 20% elapsed -> BurningHot -> constrained.
        let burning = snapshot_at(
            1_000,
            vec![active_provider(
                ProviderId::ClaudePro,
                None,
                vec![active_window(
                    WindowKind::Rolling5h,
                    None,
                    0.50,
                    0.20,
                    15_000,
                    1_000,
                )],
            )],
        );
        assert_eq!(
            evaluate_reset_notifications(&mut state, &burning, 1_000),
            Vec::new()
        );
        assert!(state.tracked[0].was_constrained);

        // Later in the same cycle (within ±60s jitter), usage stayed 50% at 80% elapsed -> OnPace (< 80%).
        let cooled = snapshot_at(
            12_000,
            vec![active_provider(
                ProviderId::ClaudePro,
                None,
                vec![active_window(
                    WindowKind::Rolling5h,
                    None,
                    0.50,
                    0.80,
                    15_030,
                    12_000,
                )],
            )],
        );
        assert_eq!(
            evaluate_reset_notifications(&mut state, &cooled, 12_000),
            Vec::new()
        );
        assert!(state.tracked[0].was_constrained);

        // Once the cycle resets at 15_005, sticky was_constrained triggers the notification.
        let reset = snapshot_at(
            15_005,
            vec![active_provider(
                ProviderId::ClaudePro,
                None,
                vec![active_window(
                    WindowKind::Rolling5h,
                    None,
                    0.0,
                    0.0,
                    33_005,
                    15_005,
                )],
            )],
        );
        let events = evaluate_reset_notifications(&mut state, &reset, 15_005);
        assert_eq!(events.len(), 1);
        assert!(!state.tracked[0].was_constrained);
    }

    #[test]
    fn low_usage_unconstrained_window_reset_emits_nothing() {
        let mut state = ResetNotificationState::default();
        let low = snapshot_at(
            1_000,
            vec![active_provider(
                ProviderId::ClaudePro,
                None,
                vec![active_window(
                    WindowKind::Rolling5h,
                    None,
                    0.30,
                    0.60,
                    5_000,
                    1_000,
                )],
            )],
        );
        assert_eq!(
            evaluate_reset_notifications(&mut state, &low, 1_000),
            Vec::new()
        );
        assert!(!state.tracked[0].was_constrained);

        let reset = snapshot_at(
            5_100,
            vec![active_provider(
                ProviderId::ClaudePro,
                None,
                vec![active_window(
                    WindowKind::Rolling5h,
                    None,
                    0.0,
                    0.01,
                    23_100,
                    5_100,
                )],
            )],
        );
        assert_eq!(
            evaluate_reset_notifications(&mut state, &reset, 5_100),
            Vec::new()
        );
    }

    fn google_pool_snapshot(
        now: u64,
        work_gemini: (f64, f64, u64),
        work_claude: (f64, f64, u64),
        personal_gemini: (f64, f64, u64),
    ) -> DashboardSnapshot {
        snapshot_at(
            now,
            vec![
                active_provider(
                    ProviderId::GoogleUltra,
                    Some("Work"),
                    vec![
                        active_window(
                            WindowKind::Rolling5h,
                            Some("Gemini"),
                            work_gemini.0,
                            work_gemini.1,
                            work_gemini.2,
                            now,
                        ),
                        active_window(
                            WindowKind::Rolling5h,
                            Some("Claude & GPT"),
                            work_claude.0,
                            work_claude.1,
                            work_claude.2,
                            now,
                        ),
                    ],
                ),
                active_provider(
                    ProviderId::GoogleUltra,
                    Some("Personal"),
                    vec![active_window(
                        WindowKind::Rolling5h,
                        Some("Gemini"),
                        personal_gemini.0,
                        personal_gemini.1,
                        personal_gemini.2,
                        now,
                    )],
                ),
            ],
        )
    }

    #[test]
    fn isolates_multiple_accounts_and_pools() {
        let mut state = ResetNotificationState::default();
        let seed = google_pool_snapshot(
            1_000,
            (1.0, 0.50, 3_000),
            (0.20, 0.50, 3_000),
            (0.90, 0.95, 4_000),
        );
        assert_eq!(
            evaluate_reset_notifications(&mut state, &seed, 1_000),
            Vec::new()
        );
        assert_eq!(state.tracked.len(), 3);

        // At 3_050 only Work/Gemini resets (Work/Claude & GPT was unconstrained; Personal/Gemini resets at 4_000).
        let mid = google_pool_snapshot(
            3_050,
            (0.0, 0.01, 21_050),
            (0.0, 0.01, 21_050),
            (0.90, 0.98, 4_000),
        );
        let events_mid = evaluate_reset_notifications(&mut state, &mid, 3_050);
        assert_eq!(events_mid.len(), 1);
        assert_eq!(events_mid[0].receipt.account_label.as_deref(), Some("Work"));
        assert_eq!(events_mid[0].receipt.pool_label.as_deref(), Some("Gemini"));
        assert_eq!(
            events_mid[0].body,
            "Gemini 5h (Work) allowance reset and is ready to use."
        );
        record_receipt(&mut state, events_mid[0].receipt.clone());

        // At 4_050 Personal/Gemini resets independently.
        let later = snapshot_at(
            4_050,
            vec![active_provider(
                ProviderId::GoogleUltra,
                Some("Personal"),
                vec![active_window(
                    WindowKind::Rolling5h,
                    Some("Gemini"),
                    0.0,
                    0.01,
                    22_050,
                    4_050,
                )],
            )],
        );
        let events_later = evaluate_reset_notifications(&mut state, &later, 4_050);
        assert_eq!(events_later.len(), 1);
        assert_eq!(
            events_later[0].receipt.account_label.as_deref(),
            Some("Personal")
        );
        assert_eq!(
            events_later[0].receipt.pool_label.as_deref(),
            Some("Gemini")
        );
    }

    #[test]
    fn record_receipt_enforces_max_cap_by_evicting_oldest_notified() {
        let mut state = ResetNotificationState::default();
        for i in 0..u64::try_from(MAX_RESET_RECEIPTS + 5).unwrap_or(133) {
            record_receipt(
                &mut state,
                LimitResetNotificationReceipt {
                    provider_id: ProviderId::ClaudePro,
                    account_label: None,
                    window_kind: WindowKind::Rolling5h,
                    pool_label: None,
                    reset_at_unix_secs: 10_000 + i * 1_000,
                    notified_at_unix_secs: 20_000 + i * 10,
                },
            );
        }
        assert_eq!(state.receipts.len(), MAX_RESET_RECEIPTS);
        let key = WindowIdentityKey {
            provider_id: ProviderId::ClaudePro,
            account_label: None,
            window_kind: WindowKind::Rolling5h,
            pool_label: None,
        };
        // Oldest 5 entries (i = 0..5) were evicted; entry 5 onward remain.
        assert!(!has_receipt(&state, &key, 10_000));
        assert!(!has_receipt(&state, &key, 14_000));
        assert!(has_receipt(&state, &key, 15_000));
        assert!(has_receipt(
            &state,
            &key,
            10_000 + u64::try_from(MAX_RESET_RECEIPTS + 4).unwrap_or(132) * 1_000
        ));

        // Exhausted status without elapsed telemetry also counts as constrained if resets_at is set.
        let mut exhausted_win = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::ONE,
            None,
            WindowDuration::ROLLING_5H,
            Some(50_000),
            None,
            None,
        )
        .with_resets_at(Some(55_000));
        assert_eq!(exhausted_win.pace, PaceStatus::Exhausted);
        exhausted_win.resets_in_secs = Some(5_000);
        let mut s2 = ResetNotificationState::default();
        let snap = snapshot_at(
            50_000,
            vec![active_provider(
                ProviderId::ClaudePro,
                None,
                vec![exhausted_win],
            )],
        );
        assert_eq!(
            evaluate_reset_notifications(&mut s2, &snap, 50_000),
            Vec::new()
        );
        assert!(s2.tracked[0].was_constrained);
    }

    #[test]
    fn expired_or_negatively_jittered_sample_preserves_tracked_window() {
        let mut state = ResetNotificationState::default();
        let seed = snapshot_at(
            1_000,
            vec![active_provider(
                ProviderId::ClaudePro,
                Some("Personal"),
                vec![active_window(
                    WindowKind::Rolling5h,
                    None,
                    0.92,
                    0.80,
                    2_000,
                    1_000,
                )],
            )],
        );
        assert_eq!(
            evaluate_reset_notifications(&mut state, &seed, 1_000),
            Vec::new()
        );
        assert_eq!(state.tracked.len(), 1);
        assert_eq!(state.tracked[0].resets_at_unix_secs, 2_000);

        // Negatively-jittered sample (resets_at = 1_985 <= now = 1_990) must not drop prev.
        let jittered_past = snapshot_at(
            1_990,
            vec![active_provider(
                ProviderId::ClaudePro,
                Some("Personal"),
                vec![active_window(
                    WindowKind::Rolling5h,
                    None,
                    0.95,
                    0.99,
                    1_985,
                    1_990,
                )],
            )],
        );
        assert_eq!(
            evaluate_reset_notifications(&mut state, &jittered_past, 1_990),
            Vec::new()
        );
        assert_eq!(state.tracked.len(), 1);
        assert_eq!(state.tracked[0].resets_at_unix_secs, 2_000);
        assert!(state.tracked[0].was_constrained);

        // Stale sample using resets_in_secs = Some(0) (resets_at = 1_995 <= now = 1_995) preserves prev.
        let mut zero_rem = make_quota_window(
            WindowKind::Rolling5h,
            None,
            ratio(0.95),
            Some(ratio(0.99)),
            WindowDuration::ROLLING_5H,
            Some(1_995),
            None,
            None,
        );
        zero_rem.resets_at_unix_secs = None;
        zero_rem.resets_in_secs = Some(0);
        let stale_zero = snapshot_at(
            1_995,
            vec![active_provider(
                ProviderId::ClaudePro,
                Some("Personal"),
                vec![zero_rem],
            )],
        );
        assert_eq!(
            evaluate_reset_notifications(&mut state, &stale_zero, 1_995),
            Vec::new()
        );
        assert_eq!(state.tracked.len(), 1);
        assert_eq!(state.tracked[0].resets_at_unix_secs, 2_000);
        assert!(state.tracked[0].was_constrained);

        // Once now >= 2_000, prev emits exactly one notification.
        let reset = snapshot_at(
            2_000,
            vec![active_provider(
                ProviderId::ClaudePro,
                Some("Personal"),
                vec![active_window(
                    WindowKind::Rolling5h,
                    None,
                    0.0,
                    0.0,
                    20_000,
                    2_000,
                )],
            )],
        );
        let events = evaluate_reset_notifications(&mut state, &reset, 2_000);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].receipt.reset_at_unix_secs, 2_000);
        record_receipt(&mut state, events[0].receipt.clone());
        assert_eq!(
            evaluate_reset_notifications(&mut state, &reset, 2_010),
            Vec::new()
        );
    }

    #[test]
    fn expired_sample_does_not_shadow_valid_future_sample() {
        let mut state = ResetNotificationState::default();
        let mixed = snapshot_at(
            1_990,
            vec![active_provider(
                ProviderId::ClaudePro,
                Some("Personal"),
                vec![
                    active_window(WindowKind::Rolling5h, None, 1.0, 1.0, 1_985, 1_990),
                    active_window(WindowKind::Rolling5h, None, 0.85, 0.80, 2_500, 1_990),
                ],
            )],
        );
        assert_eq!(
            evaluate_reset_notifications(&mut state, &mixed, 1_990),
            Vec::new()
        );
        assert_eq!(state.tracked.len(), 1);
        assert_eq!(state.tracked[0].resets_at_unix_secs, 2_500);
        assert_eq!(state.tracked[0].last_used_percent, 85);
    }

    #[test]
    fn custom_provider_reset_notification_uses_short_code_not_slug()
    -> Result<(), Box<dyn std::error::Error>> {
        let custom_id = ProviderId::Custom(crate::CustomProviderId::new("my-proxy")?);
        let mut custom = active_provider(
            custom_id,
            None,
            vec![active_window(
                WindowKind::Rolling5h,
                None,
                0.95,
                0.50,
                2_000,
                1_000,
            )],
        );
        custom.short_code = label("Proxy");
        custom.display_name = label("My Proxy");

        let mut state = ResetNotificationState::default();
        assert_eq!(
            evaluate_reset_notifications(&mut state, &snapshot_at(1_000, vec![custom]), 1_000),
            Vec::new()
        );
        assert_eq!(state.tracked[0].provider_short.as_deref(), Some("Proxy"));

        let events = evaluate_reset_notifications(&mut state, &snapshot_at(2_050, vec![]), 2_050);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].title, "Proxy limit reset");
        Ok(())
    }

    #[test]
    fn legacy_tracked_window_without_provider_short_deserializes_and_falls_back()
    -> Result<(), Box<dyn std::error::Error>> {
        let raw = r#"{
            "schema_version": 1,
            "tracked": [{
                "key": {
                    "provider_id": "custom:my-proxy",
                    "account_label": null,
                    "window_kind": "rolling_5h",
                    "pool_label": null
                },
                "resets_at_unix_secs": 2000,
                "last_used_percent": 95,
                "was_constrained": true
            }],
            "receipts": []
        }"#;
        let mut state: ResetNotificationState = serde_json::from_str(raw)?;
        assert_eq!(state.tracked[0].provider_short, None);
        let events = evaluate_reset_notifications(&mut state, &snapshot_at(2_050, vec![]), 2_050);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].title, "my-proxy limit reset");

        // Fresh snapshot carrying configured `short_code` overrides missing legacy label.
        let mut legacy_state: ResetNotificationState = serde_json::from_str(raw)?;
        let custom_id = ProviderId::Custom(crate::CustomProviderId::new("my-proxy")?);
        let mut fresh = active_provider(
            custom_id,
            None,
            vec![active_window(
                WindowKind::Rolling5h,
                None,
                0.0,
                0.0,
                20_000,
                2_050,
            )],
        );
        fresh.short_code = label("Proxy");
        let fresh_events = evaluate_reset_notifications(
            &mut legacy_state,
            &snapshot_at(2_050, vec![fresh]),
            2_050,
        );
        assert_eq!(fresh_events.len(), 1);
        assert_eq!(fresh_events[0].title, "Proxy limit reset");
        Ok(())
    }

    #[test]
    fn early_burst_does_not_arm_sticky_reset_notification() {
        let mut state = ResetNotificationState::default();
        // 10% used at 1% elapsed (3m into 5h) -> EarlyBurst (< 50% during 15m warm-up).
        let burst = snapshot_at(
            1_000,
            vec![active_provider(
                ProviderId::ClaudePro,
                None,
                vec![active_window(
                    WindowKind::Rolling5h,
                    None,
                    0.10,
                    0.01,
                    18_820,
                    1_000,
                )],
            )],
        );
        assert!(matches!(
            &burst.providers[0].state,
            ProviderState::Active { windows, .. } if windows[0].pace == PaceStatus::EarlyBurst
        ));
        assert_eq!(
            evaluate_reset_notifications(&mut state, &burst, 1_000),
            Vec::new()
        );
        assert_eq!(state.tracked.len(), 1);
        assert!(!state.tracked[0].was_constrained);
    }

    #[test]
    fn high_usage_overriding_warmup_still_arms_reset_notification() {
        let mut state = ResetNotificationState::default();
        // 50% used at 1% elapsed (3m into 5h) overrides warm-up -> BurningHot -> constrained.
        let hot = snapshot_at(
            1_000,
            vec![active_provider(
                ProviderId::ClaudePro,
                None,
                vec![active_window(
                    WindowKind::Rolling5h,
                    None,
                    0.50,
                    0.01,
                    18_820,
                    1_000,
                )],
            )],
        );
        assert_eq!(
            evaluate_reset_notifications(&mut state, &hot, 1_000),
            Vec::new()
        );
        assert_eq!(state.tracked.len(), 1);
        assert!(state.tracked[0].was_constrained);
    }
}
