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

#[derive(Clone, Copy, Debug)]
pub(super) struct ClockSample {
    mono: Instant,
    wall_unix: u64,
}

impl ClockSample {
    #[must_use]
    pub(super) fn now() -> Self {
        Self {
            mono: Instant::now(),
            wall_unix: now_unix_secs(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaitStep {
    Done,
    Continue(Duration),
}

struct WakeRetryCoordinatorState {
    controller: WakeRetryController,
    last_clock: Option<(Instant, u64)>,
    active_wait_deadline: Option<Instant>,
    notify_seq: u64,
}

fn expected_sleep_from_base(
    state: &WakeRetryCoordinatorState,
    prev_mono: Instant,
) -> Option<Duration> {
    state
        .active_wait_deadline
        .map(|deadline| deadline.saturating_duration_since(prev_mono))
}

fn evaluate_wait_wakeup(
    state: &mut WakeRetryCoordinatorState,
    wait_start_mono: Instant,
    wait_duration: Duration,
    now_mono: Instant,
    now_wall: u64,
    start_seq: u64,
) -> WaitStep {
    if state.notify_seq != start_seq {
        return WaitStep::Done;
    }

    let (base_mono, base_wall) = state.last_clock.unwrap_or((wait_start_mono, now_wall));
    let expected_from_base = expected_sleep_from_base(state, base_mono);
    let elapsed_from_base = now_mono.saturating_duration_since(base_mono);
    if detect_system_wake(base_wall, now_wall, elapsed_from_base, expected_from_base) {
        state.controller.on_wake();
        state.last_clock = Some((now_mono, now_wall));
        return WaitStep::Done;
    }

    let mono_elapsed = now_mono.saturating_duration_since(wait_start_mono);
    if mono_elapsed >= wait_duration {
        state.last_clock = Some((now_mono, now_wall));
        return WaitStep::Done;
    }
    WaitStep::Continue(wait_duration.saturating_sub(mono_elapsed))
}

pub(super) struct WakeRetryCoordinator {
    state: Mutex<WakeRetryCoordinatorState>,
    cv: Condvar,
    #[cfg(test)]
    wait_entered_cv: Condvar,
}

impl WakeRetryCoordinator {
    #[must_use]
    pub(super) const fn new() -> Self {
        Self {
            state: Mutex::new(WakeRetryCoordinatorState {
                controller: WakeRetryController::new(),
                last_clock: None,
                active_wait_deadline: None,
                notify_seq: 0,
            }),
            cv: Condvar::new(),
            #[cfg(test)]
            wait_entered_cv: Condvar::new(),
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
            let expected_sleep = expected_sleep_from_base(state, prev_mono);
            detect_system_wake(prev_wall, now_wall_unix, mono_elapsed, expected_sleep)
        })
    }

    #[cfg(test)]
    fn record_clock(&self, now_mono: Instant, now_wall_unix: u64) {
        self.lock_state().last_clock = Some((now_mono, now_wall_unix));
    }

    pub(super) fn on_probe_completed(
        &self,
        started_mono: Instant,
        started_wall_unix: u64,
        now_mono: Instant,
        now_wall_unix: u64,
        is_forced: bool,
    ) {
        let woke_mid_probe = !is_forced
            && detect_system_wake(
                started_wall_unix,
                now_wall_unix,
                now_mono.saturating_duration_since(started_mono),
                None,
            );
        let mut state = self.lock_state();
        if woke_mid_probe {
            state.controller.on_wake();
            state.notify_seq = state.notify_seq.wrapping_add(1);
        } else {
            state.controller.reset();
        }
        state.last_clock = Some((now_mono, now_wall_unix));
        drop(state);
        if woke_mid_probe {
            self.cv.notify_all();
        }
    }

    pub(super) fn on_probe_completed_now(&self, started: ClockSample, is_forced: bool) {
        self.on_probe_completed(
            started.mono,
            started.wall_unix,
            Instant::now(),
            now_unix_secs(),
            is_forced,
        );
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
        if wait_duration.is_zero() {
            state.active_wait_deadline = None;
            drop(state);
            return;
        }
        let start_seq = state.notify_seq;
        state.active_wait_deadline = wait_start_mono.checked_add(wait_duration);
        #[cfg(test)]
        self.wait_entered_cv.notify_all();

        let mut remaining = wait_duration;
        while !remaining.is_zero() {
            let (next_state, _) = self
                .cv
                .wait_timeout(state, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state = next_state;

            let now_mono = Instant::now();
            let now_wall = now_unix_secs();
            match evaluate_wait_wakeup(
                &mut state,
                wait_start_mono,
                wait_duration,
                now_mono,
                now_wall,
                start_seq,
            ) {
                WaitStep::Done => break,
                WaitStep::Continue(next_remaining) => remaining = next_remaining,
            }
        }
        state.active_wait_deadline = None;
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

    #[must_use]
    pub(super) fn is_retrying(&self) -> bool {
        self.lock_state().controller.is_retrying()
    }

    #[cfg(test)]
    fn notify_seq(&self) -> u64 {
        self.lock_state().notify_seq
    }

    #[cfg(test)]
    fn set_active_wait_deadline(&self, deadline: Option<Instant>) {
        self.lock_state().active_wait_deadline = deadline;
    }

    #[cfg(test)]
    fn wait_until_sleeping(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self.lock_state();
        while state.active_wait_deadline.is_none() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                drop(state);
                return false;
            }
            let (next_state, _) = self
                .wait_entered_cv
                .wait_timeout(state, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state = next_state;
        }
        drop(state);
        true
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
    // A present local route (such as a persistent VPN default route or Wi-Fi before DNS is ready) counts as reachable and does not guarantee upstream connectivity.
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
        WAKE_CLOCK_JUMP_SECS, WAKE_RETRY_DELAYS_SECS, WaitStep, WakePreProbeAction,
        WakeRetryController, WakeRetryCoordinator, WakeRetryCoordinatorState,
        classify_udp_probe_results, detect_system_wake, evaluate_wait_wakeup,
        has_retained_active_provider, now_unix_secs,
    };
    use pace_core::{
        DashboardSnapshot, NonEmptyLabel, ProviderId, ProviderSnapshot, ProviderState, Ratio,
        SourceHealth, WindowDuration, WindowKind, build_dashboard, make_quota_window,
    };
    use std::io;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;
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
        coord.on_probe_completed(t0, wall0 + 300, t0, wall0 + 301, false);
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

    #[test]
    fn wait_wakeup_handles_spurious_notify_mid_wait_probe_and_wake() {
        let t0 = Instant::now();
        let wall0 = 1_765_000_000_u64;
        let wait_duration = Duration::from_secs(30);
        let deadline = t0.checked_add(wait_duration);
        let mut state = WakeRetryCoordinatorState {
            controller: WakeRetryController::new(),
            last_clock: Some((t0, wall0)),
            active_wait_deadline: deadline,
            notify_seq: 3,
        };

        assert_eq!(
            evaluate_wait_wakeup(
                &mut state,
                t0,
                wait_duration,
                t0 + Duration::from_secs(10),
                wall0 + 10,
                3,
            ),
            WaitStep::Continue(Duration::from_secs(20))
        );
        assert!(!state.controller.is_retrying());
        assert_eq!(state.last_clock, Some((t0, wall0)));

        state.notify_seq = 4;
        assert_eq!(
            evaluate_wait_wakeup(
                &mut state,
                t0,
                wait_duration,
                t0 + Duration::from_secs(11),
                wall0 + 11,
                3,
            ),
            WaitStep::Done
        );

        let mid_mono = t0 + Duration::from_secs(12);
        let mid_wall = wall0 + 12;
        state.last_clock = Some((mid_mono, mid_wall));
        assert_eq!(
            evaluate_wait_wakeup(
                &mut state,
                t0,
                wait_duration,
                t0 + wait_duration,
                wall0 + 30,
                4,
            ),
            WaitStep::Done
        );
        assert!(!state.controller.is_retrying());
        assert_eq!(state.last_clock, Some((t0 + wait_duration, wall0 + 30)));

        state.last_clock = Some((mid_mono, mid_wall));
        let woken_mono = t0 + Duration::from_secs(20);
        let woken_wall = wall0 + 20 + WAKE_CLOCK_JUMP_SECS;
        assert_eq!(
            evaluate_wait_wakeup(&mut state, t0, wait_duration, woken_mono, woken_wall, 4),
            WaitStep::Done
        );
        assert!(state.controller.is_retrying());
        assert_eq!(state.last_clock, Some((woken_mono, woken_wall)));

        state.controller.reset();
        state.last_clock = Some((mid_mono, mid_wall));
        let win_woken_mono = t0 + Duration::from_secs(30 + WAKE_CLOCK_JUMP_SECS);
        let win_woken_wall = wall0 + 30 + WAKE_CLOCK_JUMP_SECS;
        assert_eq!(
            evaluate_wait_wakeup(
                &mut state,
                t0,
                wait_duration,
                win_woken_mono,
                win_woken_wall,
                4,
            ),
            WaitStep::Done
        );
        assert!(state.controller.is_retrying());
    }

    #[test]
    fn windows_popover_wake_uses_active_wait_deadline_when_clocks_advance_together() {
        let coord = WakeRetryCoordinator::new();
        let active = active_snapshot();
        let t0 = Instant::now();
        let wall0 = 1_765_000_000_u64;
        coord.record_clock(t0, wall0);
        coord.set_active_wait_deadline(t0.checked_add(Duration::from_secs(30)));

        let calls = AtomicUsize::new(0);
        let below_threshold = 30 + WAKE_CLOCK_JUMP_SECS - 1;
        assert!(!coord.should_defer_idle_refresh_with(
            Some(&active),
            t0 + Duration::from_secs(below_threshold),
            wall0 + below_threshold,
            || {
                calls.fetch_add(1, Ordering::Relaxed);
                false
            },
        ));
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        assert!(!coord.is_retrying());
        assert_eq!(coord.notify_seq(), 0);

        let at_threshold = 30 + WAKE_CLOCK_JUMP_SECS;
        assert!(coord.should_defer_idle_refresh_with(
            Some(&active),
            t0 + Duration::from_secs(at_threshold),
            wall0 + at_threshold,
            || false,
        ));
        assert!(coord.is_retrying());
        assert_eq!(coord.notify_seq(), 1);

        let idle_coord = WakeRetryCoordinator::new();
        idle_coord.record_clock(t0, wall0);
        assert!(!idle_coord.should_defer_idle_refresh_with(
            Some(&active),
            t0 + Duration::from_secs(at_threshold),
            wall0 + at_threshold,
            || false,
        ));
        assert!(!idle_coord.is_retrying());
    }

    #[test]
    fn mid_probe_suspend_arms_wake_retry_for_normal_probe_but_not_forced() {
        let coord = WakeRetryCoordinator::new();
        let active = active_snapshot();
        let t0 = Instant::now();
        let wall0 = 1_765_000_000_u64;

        coord.on_probe_completed(
            t0,
            wall0,
            t0 + Duration::from_secs(2),
            wall0 + 2 + WAKE_CLOCK_JUMP_SECS - 1,
            false,
        );
        assert!(!coord.is_retrying());

        coord.on_probe_completed(
            t0,
            wall0,
            t0 + Duration::from_secs(2),
            wall0 + 2 + WAKE_CLOCK_JUMP_SECS,
            false,
        );
        assert!(coord.is_retrying());
        assert_eq!(
            coord.decide_poller_action_with(Some(&active), || false),
            WakePreProbeAction::DeferWithoutProbe(Duration::from_secs(2))
        );

        coord.on_probe_completed(t0, wall0, t0 + Duration::from_secs(2), wall0 + 600, true);
        assert!(!coord.is_retrying());
        assert_eq!(
            coord.decide_poller_action_with(Some(&active), || false),
            WakePreProbeAction::ProbeNow
        );
    }

    #[test]
    fn wait_for_next_tick_wakes_early_when_idle_refresh_detects_wake() {
        let coord = Arc::new(WakeRetryCoordinator::new());
        let active = active_snapshot();
        let worker_coord = Arc::clone(&coord);
        let started = Instant::now();

        let worker = thread::spawn(move || {
            worker_coord.wait_for_next_tick(Duration::from_secs(30));
        });

        assert!(coord.wait_until_sleeping(Duration::from_secs(2)));
        let deferred = coord.should_defer_idle_refresh_with(
            Some(&active),
            Instant::now(),
            now_unix_secs().saturating_add(600),
            || false,
        );
        assert!(deferred);
        assert!(worker.join().is_ok());
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(coord.is_retrying());
        assert!(coord.lock_state().active_wait_deadline.is_none());
    }
}
