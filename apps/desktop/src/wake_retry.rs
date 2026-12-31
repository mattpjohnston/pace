use pace_core::{DashboardSnapshot, ProviderState};
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub(super) const WAKE_RETRY_DELAYS_SECS: [u64; 5] = [2, 4, 8, 16, 32];
pub(super) const WAKE_CLOCK_JUMP_SECS: u64 = 15;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WakePreProbeAction {
    ProbeNow,
    DeferWithoutProbe(Duration),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WakeRetryPhase {
    Idle,
    Retrying { next_delay_idx: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct WakeRetryController {
    phase: WakeRetryPhase,
}

impl WakeRetryController {
    #[must_use]
    pub(super) const fn new() -> Self {
        Self {
            phase: WakeRetryPhase::Idle,
        }
    }

    pub(super) const fn on_wake(&mut self) {
        self.phase = WakeRetryPhase::Retrying { next_delay_idx: 0 };
    }

    pub(super) const fn reset(&mut self) {
        self.phase = WakeRetryPhase::Idle;
    }

    #[must_use]
    pub(super) const fn is_retrying(&self) -> bool {
        matches!(self.phase, WakeRetryPhase::Retrying { .. })
    }

    #[must_use]
    pub(super) fn pre_probe(
        &mut self,
        has_retained_active: bool,
        has_network_path: bool,
    ) -> WakePreProbeAction {
        match self.phase {
            WakeRetryPhase::Idle => WakePreProbeAction::ProbeNow,
            WakeRetryPhase::Retrying { next_delay_idx } => {
                if !has_retained_active || has_network_path {
                    self.phase = WakeRetryPhase::Idle;
                    return WakePreProbeAction::ProbeNow;
                }
                if let Some(&secs) = WAKE_RETRY_DELAYS_SECS.get(next_delay_idx) {
                    self.phase = WakeRetryPhase::Retrying {
                        next_delay_idx: next_delay_idx + 1,
                    };
                    WakePreProbeAction::DeferWithoutProbe(Duration::from_secs(secs))
                } else {
                    self.phase = WakeRetryPhase::Idle;
                    WakePreProbeAction::ProbeNow
                }
            }
        }
    }
}

struct WakeRetryCoordinatorState {
    controller: WakeRetryController,
    last_clock: Option<(Instant, u64)>,
    notify_seq: u64,
}

pub(super) struct WakeRetryCoordinator {
    state: Mutex<WakeRetryCoordinatorState>,
    cv: Condvar,
}

impl WakeRetryCoordinator {
    #[must_use]
    pub(super) const fn new() -> Self {
        Self {
            state: Mutex::new(WakeRetryCoordinatorState {
                controller: WakeRetryController::new(),
                last_clock: None,
                notify_seq: 0,
            }),
            cv: Condvar::new(),
        }
    }

    fn lock_state(&self) -> MutexGuard<'_, WakeRetryCoordinatorState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn clock_jumped_since_last(
        state: &WakeRetryCoordinatorState,
        now_mono: Instant,
        now_wall_unix: u64,
    ) -> bool {
        state.last_clock.is_some_and(|(prev_mono, prev_wall)| {
            let mono_elapsed = now_mono.saturating_duration_since(prev_mono);
            detect_system_wake(prev_wall, now_wall_unix, mono_elapsed, None)
        })
    }

    pub(super) fn record_clock(&self, now_mono: Instant, now_wall_unix: u64) {
        self.lock_state().last_clock = Some((now_mono, now_wall_unix));
    }

    pub(super) fn record_clock_now(&self) {
        self.record_clock(Instant::now(), now_unix_secs());
    }

    pub(super) fn on_probe_completed(&self, now_mono: Instant, now_wall_unix: u64) {
        let mut state = self.lock_state();
        state.controller.reset();
        state.last_clock = Some((now_mono, now_wall_unix));
    }

    pub(super) fn on_probe_completed_now(&self) {
        self.on_probe_completed(Instant::now(), now_unix_secs());
    }

    #[must_use]
    pub(super) fn should_defer_idle_refresh_with(
        &self,
        latest: Option<&DashboardSnapshot>,
        now_mono: Instant,
        now_wall_unix: u64,
        has_network_path: impl FnOnce() -> bool,
    ) -> bool {
        let has_active = has_retained_active_provider(latest);
        {
            let mut state = self.lock_state();
            let woke = Self::clock_jumped_since_last(&state, now_mono, now_wall_unix);
            let retrying = state.controller.is_retrying();
            if !woke && !retrying {
                drop(state);
                return false;
            }
            if !has_active {
                if retrying {
                    state.controller.reset();
                    state.last_clock = Some((now_mono, now_wall_unix));
                }
                drop(state);
                return false;
            }
            drop(state);
        }

        let online = has_network_path();
        let mut state = self.lock_state();
        let woke = Self::clock_jumped_since_last(&state, now_mono, now_wall_unix);
        if woke && !online {
            state.last_clock = Some((now_mono, now_wall_unix));
            state.controller.on_wake();
            state.notify_seq = state.notify_seq.wrapping_add(1);
            drop(state);
            self.cv.notify_all();
            return true;
        }
        let defer = if state.controller.is_retrying() {
            if online {
                state.controller.reset();
                state.last_clock = Some((now_mono, now_wall_unix));
                false
            } else {
                true
            }
        } else {
            false
        };
        drop(state);
        defer
    }

    #[must_use]
    pub(super) fn should_defer_idle_refresh(&self, latest: Option<&DashboardSnapshot>) -> bool {
        self.should_defer_idle_refresh_with(
            latest,
            Instant::now(),
            now_unix_secs(),
            has_local_network_path,
        )
    }

    pub(super) fn wait_for_next_tick(&self, wait_duration: Duration) {
        let wait_start_mono = Instant::now();
        let wait_start_wall = now_unix_secs();
        let mut state = self.lock_state();
        state.last_clock = Some((wait_start_mono, wait_start_wall));
        let start_seq = state.notify_seq;

        let mut remaining = wait_duration;
        while !remaining.is_zero() {
            let (next_state, _) = self
                .cv
                .wait_timeout(state, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state = next_state;

            if state.notify_seq != start_seq {
                drop(state);
                return;
            }

            let now_mono = Instant::now();
            let now_wall = now_unix_secs();
            let (base_mono, base_wall) = state
                .last_clock
                .unwrap_or((wait_start_mono, wait_start_wall));
            let expected_from_base =
                wait_duration.saturating_sub(base_mono.saturating_duration_since(wait_start_mono));
            let elapsed_from_base = now_mono.saturating_duration_since(base_mono);
            if detect_system_wake(
                base_wall,
                now_wall,
                elapsed_from_base,
                Some(expected_from_base),
            ) {
                state.controller.on_wake();
                state.last_clock = Some((now_mono, now_wall));
                drop(state);
                return;
            }
            let mono_elapsed = now_mono.saturating_duration_since(wait_start_mono);
            if mono_elapsed >= wait_duration {
                state.last_clock = Some((now_mono, now_wall));
                drop(state);
                return;
            }
            remaining = wait_duration.saturating_sub(mono_elapsed);
        }
        drop(state);
    }

    #[must_use]
    pub(super) fn decide_poller_action_with(
        &self,
        latest: Option<&DashboardSnapshot>,
        has_network_path: impl FnOnce() -> bool,
    ) -> WakePreProbeAction {
        let has_active = has_retained_active_provider(latest);
        {
            let mut state = self.lock_state();
            if !state.controller.is_retrying() {
                return WakePreProbeAction::ProbeNow;
            }
            if !has_active {
                return state.controller.pre_probe(false, false);
            }
        }

        let online = has_network_path();
        let mut state = self.lock_state();
        state.controller.pre_probe(has_active, online)
    }

    #[cfg(test)]
    fn notify_seq(&self) -> u64 {
        self.lock_state().notify_seq
    }

    #[cfg(test)]
    fn is_retrying(&self) -> bool {
        self.lock_state().controller.is_retrying()
    }
}

#[must_use]
pub(super) fn detect_system_wake(
    prev_wall_unix: u64,
    now_wall_unix: u64,
    mono_elapsed: Duration,
    expected_sleep: Option<Duration>,
) -> bool {
    let wall_delta = now_wall_unix.saturating_sub(prev_wall_unix);
    let wall_exceeded_mono =
        wall_delta >= mono_elapsed.as_secs().saturating_add(WAKE_CLOCK_JUMP_SECS);
    let mono_exceeded_sleep = expected_sleep.is_some_and(|expected| {
        mono_elapsed >= expected.saturating_add(Duration::from_secs(WAKE_CLOCK_JUMP_SECS))
    });
    wall_exceeded_mono || mono_exceeded_sleep
}

#[must_use]
pub(super) fn classify_udp_probe_results(v4: io::Result<()>, v6: io::Result<()>) -> bool {
    // Fail open on PermissionDenied so restricted sandboxes never mask genuine outages.
    let usable = |res: io::Result<()>| {
        res.map_or_else(
            |err| err.kind() == io::ErrorKind::PermissionDenied,
            |()| true,
        )
    };
    usable(v4) || usable(v6)
}

#[must_use]
pub(super) fn has_local_network_path() -> bool {
    // Kernel routing-table lookup only: UDP connect on numeric SocketAddrs sends no packets or DNS queries.
    let v4_bind = SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0));
    let v4_peer = SocketAddr::from((Ipv4Addr::new(1, 1, 1, 1), 53));
    let v6_bind = SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0));
    let v6_peer = SocketAddr::from((
        Ipv6Addr::new(0x2606, 0x4700, 0x4700, 0, 0, 0, 0, 0x1111),
        53,
    ));
    let v4 = UdpSocket::bind(v4_bind).and_then(|sock| sock.connect(v4_peer));
    let v6 = UdpSocket::bind(v6_bind).and_then(|sock| sock.connect(v6_peer));
    classify_udp_probe_results(v4, v6)
}

#[must_use]
pub(super) fn has_retained_active_provider(snapshot: Option<&DashboardSnapshot>) -> bool {
    snapshot.is_some_and(|snap| {
        snap.providers
            .iter()
            .any(|provider| matches!(provider.state, ProviderState::Active { .. }))
    })
}

#[must_use]
pub(super) fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |dur| dur.as_secs())
}

#[cfg(test)]
mod tests {
    use super::{
        WAKE_CLOCK_JUMP_SECS, WAKE_RETRY_DELAYS_SECS, WakePreProbeAction, WakeRetryController,
        WakeRetryCoordinator, classify_udp_probe_results, detect_system_wake,
        has_retained_active_provider,
    };
    use pace_core::{
        DashboardSnapshot, NonEmptyLabel, ProviderId, ProviderSnapshot, ProviderState, Ratio,
        SourceHealth, WindowDuration, WindowKind, build_dashboard, make_quota_window,
    };
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    fn test_label(text: &str) -> NonEmptyLabel {
        NonEmptyLabel::new(text).unwrap_or_else(|_| NonEmptyLabel::fallback())
    }

    fn snapshot_with_state(state: ProviderState) -> DashboardSnapshot {
        let now = 1_765_000_000;
        build_dashboard(
            now,
            vec![ProviderSnapshot {
                id: ProviderId::ClaudePro,
                display_name: test_label("Claude"),
                short_code: test_label("Claude"),
                account_label: None,
                account_active: None,
                source_health: SourceHealth::LiveLocal,
                detected_path: None,
                state,
                last_attempt: None,
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            }],
        )
    }

    fn active_snapshot() -> DashboardSnapshot {
        let now = 1_765_000_000;
        let used = Ratio::new(0.40).unwrap_or(Ratio::ZERO);
        let elapsed = Ratio::new(0.50).unwrap_or(Ratio::ZERO);
        let window = make_quota_window(
            WindowKind::Rolling5h,
            None,
            used,
            Some(elapsed),
            WindowDuration::ROLLING_5H,
            Some(now),
            None,
            None,
        );
        snapshot_with_state(ProviderState::Active {
            plan_label: test_label("Pro"),
            windows: vec![window],
            sparkline: Vec::new(),
            allowance_history: Vec::new(),
            top_attribution: None,
        })
    }

    fn unconfigured_snapshot() -> DashboardSnapshot {
        snapshot_with_state(ProviderState::Unconfigured {
            hint: test_label("Sign in locally"),
        })
    }

    fn degraded_snapshot() -> DashboardSnapshot {
        snapshot_with_state(ProviderState::Degraded {
            reason: test_label("Offline"),
        })
    }

    #[test]
    fn retry_schedule_defers_exact_backoff_then_probes_after_exhaustion() {
        let mut ctrl = WakeRetryController::new();
        assert!(!ctrl.is_retrying());

        ctrl.on_wake();
        assert!(ctrl.is_retrying());

        for &secs in &WAKE_RETRY_DELAYS_SECS {
            assert_eq!(
                ctrl.pre_probe(true, false),
                WakePreProbeAction::DeferWithoutProbe(Duration::from_secs(secs))
            );
            assert!(ctrl.is_retrying());
        }

        assert_eq!(ctrl.pre_probe(true, false), WakePreProbeAction::ProbeNow);
        assert!(!ctrl.is_retrying());
    }

    #[test]
    fn recovery_mid_schedule_probes_immediately_and_resets_to_idle() {
        let mut ctrl = WakeRetryController::new();
        ctrl.on_wake();

        assert_eq!(
            ctrl.pre_probe(true, false),
            WakePreProbeAction::DeferWithoutProbe(Duration::from_secs(2))
        );
        assert_eq!(
            ctrl.pre_probe(true, false),
            WakePreProbeAction::DeferWithoutProbe(Duration::from_secs(4))
        );
        assert_eq!(ctrl.pre_probe(true, true), WakePreProbeAction::ProbeNow);
        assert!(!ctrl.is_retrying());
        assert_eq!(ctrl.pre_probe(true, false), WakePreProbeAction::ProbeNow);
    }

    #[test]
    fn wake_without_retained_active_provider_never_defers() {
        let unconfigured = unconfigured_snapshot();
        let degraded = degraded_snapshot();
        let active = active_snapshot();
        assert!(!has_retained_active_provider(None));
        assert!(!has_retained_active_provider(Some(&unconfigured)));
        assert!(!has_retained_active_provider(Some(&degraded)));
        assert!(has_retained_active_provider(Some(&active)));

        for snap in [None, Some(&unconfigured), Some(&degraded)] {
            let mut ctrl = WakeRetryController::new();
            ctrl.on_wake();
            assert_eq!(
                ctrl.pre_probe(has_retained_active_provider(snap), false),
                WakePreProbeAction::ProbeNow
            );
            assert!(!ctrl.is_retrying());
        }
    }

    #[test]
    fn idle_normal_tick_probes_immediately_even_when_offline() {
        let mut ctrl = WakeRetryController::new();
        assert_eq!(ctrl.pre_probe(true, false), WakePreProbeAction::ProbeNow);
        assert!(!ctrl.is_retrying());
    }

    #[test]
    fn second_wake_mid_retry_resets_backoff_to_two_seconds() {
        let mut ctrl = WakeRetryController::new();
        ctrl.on_wake();
        assert_eq!(
            ctrl.pre_probe(true, false),
            WakePreProbeAction::DeferWithoutProbe(Duration::from_secs(2))
        );
        assert_eq!(
            ctrl.pre_probe(true, false),
            WakePreProbeAction::DeferWithoutProbe(Duration::from_secs(4))
        );

        ctrl.on_wake();
        assert_eq!(
            ctrl.pre_probe(true, false),
            WakePreProbeAction::DeferWithoutProbe(Duration::from_secs(2))
        );
    }

    #[test]
    fn detect_system_wake_boundaries_cover_wall_and_monotonic_jumps() {
        let base_wall = 1_765_000_000_u64;
        let expected = Some(Duration::from_secs(30));

        assert!(!detect_system_wake(
            base_wall,
            base_wall + 30,
            Duration::from_secs(30),
            expected,
        ));

        assert!(!detect_system_wake(
            base_wall,
            base_wall + 30 + WAKE_CLOCK_JUMP_SECS - 1,
            Duration::from_secs(30),
            expected,
        ));
        assert!(detect_system_wake(
            base_wall,
            base_wall + 30 + WAKE_CLOCK_JUMP_SECS,
            Duration::from_secs(30),
            expected,
        ));

        assert!(!detect_system_wake(
            base_wall,
            base_wall + 30 + WAKE_CLOCK_JUMP_SECS - 1,
            Duration::from_secs(30 + WAKE_CLOCK_JUMP_SECS - 1),
            expected,
        ));
        assert!(detect_system_wake(
            base_wall,
            base_wall + 30 + WAKE_CLOCK_JUMP_SECS,
            Duration::from_secs(30 + WAKE_CLOCK_JUMP_SECS),
            expected,
        ));

        assert!(!detect_system_wake(
            base_wall,
            base_wall - 600,
            Duration::from_secs(30),
            expected,
        ));

        assert!(!detect_system_wake(
            base_wall,
            base_wall + 10,
            Duration::from_secs(10),
            None,
        ));
        assert!(detect_system_wake(
            base_wall,
            base_wall + 10 + WAKE_CLOCK_JUMP_SECS,
            Duration::from_secs(10),
            None,
        ));
    }

    #[test]
    fn classify_udp_probe_results_checks_dual_stack_and_sandbox_fail_open() {
        let unreachable = || io::Error::from(io::ErrorKind::NetworkUnreachable);
        let denied = || io::Error::from(io::ErrorKind::PermissionDenied);

        assert!(classify_udp_probe_results(Ok(()), Err(unreachable())));
        assert!(classify_udp_probe_results(Err(unreachable()), Ok(())));
        assert!(!classify_udp_probe_results(
            Err(unreachable()),
            Err(unreachable())
        ));
        assert!(classify_udp_probe_results(
            Err(denied()),
            Err(unreachable())
        ));
        assert!(classify_udp_probe_results(
            Err(unreachable()),
            Err(denied())
        ));
    }

    #[test]
    fn coordinator_idle_refresh_defers_on_linux_wake_without_resetting_backoff() {
        let coord = WakeRetryCoordinator::new();
        let active = active_snapshot();
        let t0 = Instant::now();
        let wall0 = 1_765_000_000_u64;
        coord.record_clock(t0, wall0);

        let calls = AtomicUsize::new(0);
        let normal = coord.should_defer_idle_refresh_with(Some(&active), t0, wall0 + 5, || {
            calls.fetch_add(1, Ordering::Relaxed);
            false
        });
        assert!(!normal);
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert_eq!(coord.notify_seq(), 0);
        assert!(!coord.is_retrying());

        let woken_wall = wall0 + 600;
        let first_defer =
            coord.should_defer_idle_refresh_with(Some(&active), t0, woken_wall, || false);
        assert!(first_defer);
        assert!(coord.is_retrying());
        assert_eq!(coord.notify_seq(), 1);

        let second_defer =
            coord.should_defer_idle_refresh_with(Some(&active), t0, woken_wall + 1, || false);
        assert!(second_defer);
        assert!(coord.is_retrying());
        assert_eq!(coord.notify_seq(), 1);

        let recovered =
            coord.should_defer_idle_refresh_with(Some(&active), t0, woken_wall + 2, || true);
        assert!(!recovered);
        assert!(!coord.is_retrying());
        assert_eq!(coord.notify_seq(), 1);
    }

    #[test]
    fn coordinator_probe_completion_and_poller_actions_stay_consistent() {
        let coord = WakeRetryCoordinator::new();
        let active = active_snapshot();
        let degraded = degraded_snapshot();
        let t0 = Instant::now();
        let wall0 = 1_765_000_000_u64;
        coord.record_clock(t0, wall0);

        let calls = AtomicUsize::new(0);
        let idle_action = coord.decide_poller_action_with(Some(&active), || {
            calls.fetch_add(1, Ordering::Relaxed);
            false
        });
        assert_eq!(idle_action, WakePreProbeAction::ProbeNow);
        assert_eq!(calls.load(Ordering::Relaxed), 0);

        assert!(coord.should_defer_idle_refresh_with(Some(&active), t0, wall0 + 300, || false));
        assert!(coord.is_retrying());
        coord.on_probe_completed(t0, wall0 + 301);
        assert!(!coord.is_retrying());

        assert!(coord.should_defer_idle_refresh_with(Some(&active), t0, wall0 + 900, || false));
        assert_eq!(
            coord.decide_poller_action_with(Some(&active), || false),
            WakePreProbeAction::DeferWithoutProbe(Duration::from_secs(2))
        );
        let degraded_calls = AtomicUsize::new(0);
        assert_eq!(
            coord.decide_poller_action_with(Some(&degraded), || {
                degraded_calls.fetch_add(1, Ordering::Relaxed);
                false
            }),
            WakePreProbeAction::ProbeNow
        );
        assert_eq!(degraded_calls.load(Ordering::Relaxed), 0);
        assert!(!coord.is_retrying());

        coord.wait_for_next_tick(Duration::ZERO);
    }
}
