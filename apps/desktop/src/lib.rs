pub mod notifications;
#[allow(
    clippy::redundant_pub_crate,
    reason = "2026-12-15: crate enforces unreachable_pub so internal module items use pub(super)"
)]
mod tray_icon;
#[allow(
    clippy::redundant_pub_crate,
    reason = "2026-12-15: crate enforces unreachable_pub so internal module items use pub(super)"
)]
mod ui_prefs;
#[allow(
    clippy::redundant_pub_crate,
    reason = "2026-12-31: crate enforces unreachable_pub so internal module items use pub(super)"
)]
mod wake_retry;
#[allow(
    clippy::redundant_pub_crate,
    reason = "2026-12-14: crate enforces unreachable_pub so internal module items use pub(super)"
)]
mod web_connectors;

use pace_core::{
    DEFAULT_SPEND_WINDOW_DAYS, DashboardSnapshot, FileSystem as _, MAX_SPEND_WINDOW_DAYS,
    PaceStatus, ProviderId, ProviderState, SpendSnapshot,
};
use pace_providers::RealFileSystem;
use pace_providers::setup::{
    ClaudeHookStatus, SetupActionResult, SetupStatus, bundled_cli_sibling, detect_claude_installed,
    find_pace_in_path, inspect_bundled_cli_status, inspect_claude_statusline_at,
    install_bundled_cli_symlink_in_dirs, is_standard_shell_bin_dir, macos_cli_candidate_dirs,
};
use pace_providers::update::{
    InAppUpdaterPolicyInput, InstallChannel, REPO_RELEASES_URL, UPDATE_CHECK_TTL_SECS,
    UPDATE_ERROR_BACKOFF_SECS, UpdateCheckOutcome, UpdateCheckStatus, UpdateNotice,
    can_self_update_in_app, check_latest_release_cached_status, current_linux_exe_deleted,
    detect_current_install_channel, has_configured_updater_pubkey, is_allowed_release_url,
    is_current_in_app_target_writable, upgrade_guidance,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tauri::{
    Emitter, Manager, WebviewUrl, WindowEvent,
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    webview::WebviewWindowBuilder,
};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt as _};
#[cfg(not(target_os = "macos"))]
use tauri_plugin_positioner::{Position, WindowExt};
use tauri_plugin_updater::UpdaterExt;

const BLUR_DEBOUNCE: Duration = Duration::from_millis(250);
const POLL_INTERVAL: Duration = Duration::from_secs(30);
const SPEND_POLL_INITIAL_DELAY: Duration = Duration::from_secs(2);
const SPEND_POLL_INTERVAL: Duration = Duration::from_secs(60);
const SPEND_FRESH_COALESCE: Duration = Duration::from_secs(15);
const UPDATE_INITIAL_DELAY: Duration = Duration::from_secs(60);
const UPDATE_POLL_INTERVAL: Duration = Duration::from_secs(300);
const SNAPSHOT_FRESH_COALESCE: Duration = Duration::from_secs(5);
const COLD_START_WAIT_TIMEOUT: Duration = Duration::from_secs(25);
const UPDATER_CHECK_TIMEOUT: Duration = Duration::from_secs(30);
const UPDATER_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
const MACOS_SIGNED_UPDATER_ENABLED: bool = false;

#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
struct UpdateInstallState {
    installing: bool,
    message: Option<String>,
}

struct UpdateInstallCoordinator {
    in_flight: Arc<AtomicBool>,
    last_message: Mutex<Option<String>>,
}

struct UpdateInstallGuard {
    in_flight: Arc<AtomicBool>,
    disarmed: bool,
}

impl UpdateInstallGuard {
    fn disarm(mut self) {
        self.disarmed = true;
    }
}

impl Drop for UpdateInstallGuard {
    fn drop(&mut self) {
        if !self.disarmed {
            self.in_flight.store(false, Ordering::Release);
        }
    }
}

impl UpdateInstallCoordinator {
    fn new() -> Self {
        Self {
            in_flight: Arc::new(AtomicBool::new(false)),
            last_message: Mutex::new(None),
        }
    }

    fn try_begin(&self) -> Option<UpdateInstallGuard> {
        if self
            .in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.set_message(None);
            Some(UpdateInstallGuard {
                in_flight: Arc::clone(&self.in_flight),
                disarmed: false,
            })
        } else {
            None
        }
    }

    fn is_in_flight(&self) -> bool {
        self.in_flight.load(Ordering::Acquire)
    }

    fn set_message(&self, message: Option<String>) {
        let mut guard = self
            .last_message
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = message;
    }

    fn snapshot(&self) -> UpdateInstallState {
        let message = {
            let guard = self
                .last_message
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.clone()
        };
        UpdateInstallState {
            installing: self.is_in_flight(),
            message,
        }
    }
}

struct UpdateStateInner {
    current: Option<UpdateNotice>,
    last_remote: Option<UpdateNotice>,
    next_poll_seq: u64,
    committed_seq: u64,
}

struct UpdateState {
    inner: Mutex<UpdateStateInner>,
    /// Serializes remote release checks + disk cache writes so an older failed background check
    /// cannot clobber a newer manual check's cache or outpace its publication.
    check_lock: Mutex<()>,
    /// Serializes state commit + tray/event publication from live state so an older commit can
    /// never overwrite the tray or event stream after a newer commit.
    publish_lock: Mutex<()>,
}

impl UpdateState {
    const fn new() -> Self {
        Self {
            inner: Mutex::new(UpdateStateInner {
                current: None,
                last_remote: None,
                next_poll_seq: 0,
                committed_seq: 0,
            }),
            check_lock: Mutex::new(()),
            publish_lock: Mutex::new(()),
        }
    }

    fn lock_remote_check(&self) -> std::sync::MutexGuard<'_, ()> {
        self.check_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_publish(&self) -> std::sync::MutexGuard<'_, ()> {
        self.publish_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn current(&self) -> Option<UpdateNotice> {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cloned = guard.current.clone();
        drop(guard);
        cloned
    }

    fn snapshot_for_poll(&self) -> (u64, Option<UpdateNotice>) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.next_poll_seq = guard.next_poll_seq.saturating_add(1);
        let snap = (guard.next_poll_seq, guard.last_remote.clone());
        drop(guard);
        snap
    }

    fn clear_all(&self) -> bool {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.next_poll_seq = guard.next_poll_seq.saturating_add(1);
        guard.committed_seq = guard.next_poll_seq;
        guard.last_remote = None;
        guard.current.take().is_some()
    }

    fn commit_poll_result(
        &self,
        poll_seq: u64,
        next_current: Option<UpdateNotice>,
        next_remote: Option<UpdateNotice>,
        update_remote: bool,
    ) -> bool {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if poll_seq < guard.committed_seq {
            return false;
        }
        let is_restart_override = next_current.as_ref().is_some_and(|n| n.restart_required);
        if !update_remote && !is_restart_override {
            return false;
        }
        guard.committed_seq = poll_seq;
        if update_remote {
            guard.last_remote = next_remote;
        }
        let changed = guard.current != next_current;
        if changed {
            guard.current = next_current;
        }
        drop(guard);
        changed
    }

    fn commit_and_publish<P>(
        &self,
        poll_seq: u64,
        next_current: Option<UpdateNotice>,
        next_remote: Option<UpdateNotice>,
        update_remote: bool,
        publish: P,
    ) -> bool
    where
        P: FnOnce(Option<&UpdateNotice>),
    {
        let _publish_guard = self.lock_publish();
        if !self.commit_poll_result(poll_seq, next_current, next_remote, update_remote) {
            return false;
        }
        let live = self.current();
        publish(live.as_ref());
        true
    }

    fn clear_all_and_publish<P>(&self, publish: P) -> bool
    where
        P: FnOnce(Option<&UpdateNotice>),
    {
        let _publish_guard = self.lock_publish();
        if !self.clear_all() {
            return false;
        }
        let live = self.current();
        publish(live.as_ref());
        true
    }
}

#[cfg(any(target_os = "macos", test))]
#[derive(Clone, Copy, Debug, PartialEq)]
struct MacosScreenGeometry {
    display_id: u32,
    frame_x: f64,
    frame_y: f64,
    frame_w: f64,
    frame_h: f64,
    visible_x: f64,
    visible_y: f64,
    visible_w: f64,
    visible_h: f64,
    scale: f64,
}

#[cfg(any(target_os = "macos", test))]
#[derive(Clone, Copy, Debug, PartialEq)]
struct MacosPinnedAnchor {
    display_id: u32,
    tray_offset_from_right: f64,
    tray_top_inset: f64,
    tray_height: f64,
}

#[cfg(any(target_os = "macos", test))]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum MacosPresentation {
    #[default]
    Closed,
    Centered,
    Anchored(MacosPinnedAnchor),
}

struct ProgrammaticResizeGuard<'a> {
    debounce: &'a TrayDebounce,
}

impl Drop for ProgrammaticResizeGuard<'_> {
    fn drop(&mut self) {
        self.debounce
            .programmatic_resize_depth
            .fetch_sub(1, Ordering::AcqRel);
    }
}

struct TrayDebounce {
    last_blur: Mutex<Option<Instant>>,
    tray_anchor_seen: AtomicBool,
    popover_pinned: AtomicBool,
    #[cfg(any(target_os = "macos", test))]
    hover_macos_anchor: Mutex<Option<MacosPinnedAnchor>>,
    #[cfg(any(target_os = "macos", test))]
    pending_click_macos_anchor: Mutex<Option<MacosPinnedAnchor>>,
    #[cfg(any(target_os = "macos", test))]
    macos_presentation: Mutex<MacosPresentation>,
    #[cfg(any(target_os = "macos", test))]
    last_positioned_macos_screens: Mutex<Option<Vec<MacosScreenGeometry>>>,
    last_requested_height: Mutex<f64>,
    programmatic_resize_depth: AtomicUsize,
    pending_programmatic_heights: Mutex<Vec<f64>>,
    last_observed_height: Mutex<Option<f64>>,
}

impl TrayDebounce {
    const fn new() -> Self {
        Self {
            last_blur: Mutex::new(None),
            tray_anchor_seen: AtomicBool::new(false),
            popover_pinned: AtomicBool::new(false),
            #[cfg(any(target_os = "macos", test))]
            hover_macos_anchor: Mutex::new(None),
            #[cfg(any(target_os = "macos", test))]
            pending_click_macos_anchor: Mutex::new(None),
            #[cfg(any(target_os = "macos", test))]
            macos_presentation: Mutex::new(MacosPresentation::Closed),
            #[cfg(any(target_os = "macos", test))]
            last_positioned_macos_screens: Mutex::new(None),
            last_requested_height: Mutex::new(460.0),
            programmatic_resize_depth: AtomicUsize::new(0),
            pending_programmatic_heights: Mutex::new(Vec::new()),
            last_observed_height: Mutex::new(None),
        }
    }

    fn begin_programmatic_resize(
        &self,
        expected_height: Option<f64>,
    ) -> ProgrammaticResizeGuard<'_> {
        if let Some(height) = expected_height
            && height.is_finite()
            && height > 0.0
            && let Ok(mut pending) = self.pending_programmatic_heights.lock()
        {
            // Keep pending targets pairwise distinct (latest occurrence wins) so coalesced
            // repeated heights like [420, 520, 420] -> 420 retire all obsolete entries cleanly.
            pending.retain(|h| (*h - height).abs() > 2.0);
            pending.push(height);
            if pending.len() > 8 {
                let excess = pending.len() - 8;
                pending.drain(0..excess);
            }
        }
        self.programmatic_resize_depth
            .fetch_add(1, Ordering::AcqRel);
        ProgrammaticResizeGuard { debounce: self }
    }

    /// Classifies a native `WindowEvent::Resized` event. Returns `true` ONLY for genuine
    /// user/manual resizes; consumes matching programmatic targets (sync or delayed async)
    /// and ignores duplicate notifications reporting the already-settled height.
    fn classify_window_resize(&self, logical_height: f64, in_live_resize: bool) -> bool {
        let prev_observed = self.last_observed_height.lock().ok().and_then(|mut guard| {
            let prev = *guard;
            *guard = Some(logical_height);
            prev
        });
        if in_live_resize {
            if let Ok(mut pending) = self.pending_programmatic_heights.lock() {
                pending.clear();
            }
            return true;
        }
        let in_programmatic = self.programmatic_resize_depth.load(Ordering::Acquire) > 0;
        if let Ok(mut pending) = self.pending_programmatic_heights.lock() {
            if let Some(idx) = pending
                .iter()
                .rposition(|h| (*h - logical_height).abs() <= 2.0)
            {
                pending.drain(0..=idx);
                return false;
            }
            if in_programmatic {
                return false;
            }
            if prev_observed.is_some_and(|prev| (prev - logical_height).abs() <= 1.0) {
                return false;
            }
            pending.clear();
        } else if in_programmatic
            || prev_observed.is_some_and(|prev| (prev - logical_height).abs() <= 1.0)
        {
            return false;
        }
        true
    }

    fn set_requested_height(&self, height: f64) {
        if height.is_finite()
            && height > 0.0
            && let Ok(mut guard) = self.last_requested_height.lock()
        {
            *guard = height;
        }
    }

    fn last_requested_height(&self) -> f64 {
        self.last_requested_height
            .lock()
            .map_or(460.0, |guard| *guard)
    }

    fn mark_blurred(&self) {
        if let Ok(mut guard) = self.last_blur.lock() {
            *guard = Some(Instant::now());
        }
    }

    fn blurred_recently(&self) -> bool {
        self.last_blur
            .lock()
            .ok()
            .and_then(|guard| *guard)
            .is_some_and(|ts| ts.elapsed() < BLUR_DEBOUNCE)
    }

    fn mark_tray_anchor(&self) {
        self.tray_anchor_seen.store(true, Ordering::Release);
    }

    #[cfg(any(not(target_os = "macos"), test))]
    fn has_tray_anchor(&self) -> bool {
        self.tray_anchor_seen.load(Ordering::Acquire)
    }

    #[cfg(any(not(target_os = "macos"), test))]
    fn is_popover_pinned(&self) -> bool {
        self.popover_pinned.load(Ordering::Acquire)
    }

    #[cfg(any(target_os = "macos", test))]
    fn record_macos_click_anchor(&self, anchor: MacosPinnedAnchor) {
        self.mark_tray_anchor();
        if let Ok(mut guard) = self.pending_click_macos_anchor.lock() {
            *guard = Some(anchor);
        }
        if let Ok(mut guard) = self.hover_macos_anchor.lock() {
            *guard = Some(anchor);
        }
    }

    #[cfg(any(target_os = "macos", test))]
    fn record_macos_hover_anchor(&self, anchor: MacosPinnedAnchor) {
        self.mark_tray_anchor();
        if let Ok(mut guard) = self.hover_macos_anchor.lock() {
            *guard = Some(anchor);
        }
    }

    #[cfg(any(target_os = "macos", test))]
    fn discard_pending_click(&self) {
        if let Ok(mut guard) = self.pending_click_macos_anchor.lock() {
            *guard = None;
        }
    }

    fn begin_presentation(&self) {
        self.popover_pinned.store(true, Ordering::Release);
        #[cfg(any(target_os = "macos", test))]
        {
            let chosen = self
                .pending_click_macos_anchor
                .lock()
                .ok()
                .and_then(|mut g| g.take())
                .or_else(|| self.hover_macos_anchor.lock().ok().and_then(|g| *g));
            if let Ok(mut pres) = self.macos_presentation.lock() {
                *pres = chosen.map_or(MacosPresentation::Centered, MacosPresentation::Anchored);
            }
        }
    }

    #[cfg(any(target_os = "macos", test))]
    fn macos_presentation(&self) -> MacosPresentation {
        self.macos_presentation
            .lock()
            .map_or(MacosPresentation::Closed, |guard| *guard)
    }

    #[cfg(any(target_os = "macos", test))]
    fn record_positioned_macos_screens(&self, screens: Vec<MacosScreenGeometry>) {
        if let Ok(mut guard) = self.last_positioned_macos_screens.lock() {
            *guard = Some(screens);
        }
    }

    #[cfg(any(target_os = "macos", test))]
    fn macos_screens_changed_since_position(&self, fresh: &[MacosScreenGeometry]) -> bool {
        self.last_positioned_macos_screens
            .lock()
            .ok()
            .is_none_or(|guard| guard.as_deref() != Some(fresh))
    }

    fn clear_active_presentation(&self) {
        self.popover_pinned.store(false, Ordering::Release);
        #[cfg(any(target_os = "macos", test))]
        {
            self.discard_pending_click();
            if let Ok(mut pres) = self.macos_presentation.lock() {
                *pres = MacosPresentation::Closed;
            }
            if let Ok(mut guard) = self.last_positioned_macos_screens.lock() {
                *guard = None;
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
struct ProbeStateSnapshot {
    probing: bool,
    seq: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProbeKind {
    Normal,
    Forced,
}

impl ProbeKind {
    const fn strongest(self, other: Self) -> Self {
        match (self, other) {
            (Self::Forced, _) | (_, Self::Forced) => Self::Forced,
            (Self::Normal, Self::Normal) => Self::Normal,
        }
    }
}

struct ProbeState {
    last_snapshot: Option<(Instant, DashboardSnapshot, bool)>,
    in_flight: Option<ProbeKind>,
    pending: Option<ProbeKind>,
    generation: u64,
    forced_generation: u64,
    state_seq: u64,
}

struct ProbeCoordinatorInner {
    state: Mutex<ProbeState>,
    done_cv: Condvar,
}

impl ProbeCoordinatorInner {
    fn lock_state(&self) -> std::sync::MutexGuard<'_, ProbeState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

struct ProbeCoordinator {
    inner: Arc<ProbeCoordinatorInner>,
}

struct InFlightGuard {
    coordinator: Arc<ProbeCoordinatorInner>,
    kind: ProbeKind,
    completed: bool,
}

impl InFlightGuard {
    fn publish_snapshot(&self, snapshot: DashboardSnapshot) {
        let mut state = self.coordinator.lock_state();
        state.last_snapshot = Some((Instant::now(), snapshot, true));
    }

    fn finish_published_and_take_pending(mut self) -> Option<Self> {
        let mut state = self.coordinator.lock_state();
        state.generation = state.generation.saturating_add(1);
        if self.kind == ProbeKind::Forced {
            state.forced_generation = state.forced_generation.saturating_add(1);
        }
        let next_kind = state.pending.take();
        state.in_flight = next_kind;
        state.state_seq = state.state_seq.wrapping_add(1);
        drop(state);
        self.completed = true;
        self.coordinator.done_cv.notify_all();
        next_kind.map(|kind| Self {
            coordinator: Arc::clone(&self.coordinator),
            kind,
            completed: false,
        })
    }

    fn finish_and_take_pending(self, snapshot: DashboardSnapshot) -> Option<Self> {
        self.publish_snapshot(snapshot);
        self.finish_published_and_take_pending()
    }

    #[cfg(test)]
    fn finish_published(mut self) {
        let mut state = self.coordinator.lock_state();
        state.in_flight = None;
        state.generation = state.generation.saturating_add(1);
        if self.kind == ProbeKind::Forced {
            state.forced_generation = state.forced_generation.saturating_add(1);
        }
        state.state_seq = state.state_seq.wrapping_add(1);
        drop(state);
        self.completed = true;
        self.coordinator.done_cv.notify_all();
    }

    #[cfg(test)]
    fn finish(self, snapshot: DashboardSnapshot) {
        self.publish_snapshot(snapshot);
        self.finish_published();
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if !self.completed {
            let mut state = self.coordinator.lock_state();
            state.in_flight = None;
            // Abandon any queued follow-up on unwind so probings never stay stuck active.
            state.pending = None;
            state.state_seq = state.state_seq.wrapping_add(1);
            drop(state);
            self.coordinator.done_cv.notify_all();
        }
    }
}

impl ProbeCoordinator {
    fn new() -> Self {
        Self {
            inner: Arc::new(ProbeCoordinatorInner {
                state: Mutex::new(ProbeState {
                    last_snapshot: None,
                    in_flight: None,
                    pending: None,
                    generation: 0,
                    forced_generation: 0,
                    state_seq: 0,
                }),
                done_cv: Condvar::new(),
            }),
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, ProbeState> {
        self.inner.lock_state()
    }

    fn seed(&self, snapshot: DashboardSnapshot) {
        let mut state = self.lock_state();
        if state.last_snapshot.is_none() {
            state.last_snapshot = Some((Instant::now(), snapshot, false));
        }
    }

    fn cached_if_fresh(&self) -> Option<DashboardSnapshot> {
        self.lock_state()
            .last_snapshot
            .as_ref()
            .and_then(|(ts, snap, is_live)| {
                (*is_live && ts.elapsed() < SNAPSHOT_FRESH_COALESCE).then(|| snap.clone())
            })
    }

    fn latest(&self) -> Option<DashboardSnapshot> {
        self.lock_state()
            .last_snapshot
            .as_ref()
            .map(|(_, snap, _)| snap.clone())
    }

    fn forced_generation(&self) -> u64 {
        self.lock_state().forced_generation
    }

    #[cfg(test)]
    fn has_pending_refresh(&self) -> bool {
        self.lock_state().pending.is_some()
    }

    fn probe_state(&self) -> ProbeStateSnapshot {
        let state = self.lock_state();
        ProbeStateSnapshot {
            probing: state.in_flight.is_some() || state.pending.is_some(),
            seq: state.state_seq,
        }
    }

    #[cfg(test)]
    fn is_probing(&self) -> bool {
        self.probe_state().probing
    }

    fn try_begin_probe(&self) -> Option<InFlightGuard> {
        self.try_begin_probe_with_kind(ProbeKind::Normal)
    }

    fn try_begin_probe_with_kind(&self, kind: ProbeKind) -> Option<InFlightGuard> {
        let mut state = self.lock_state();
        if state.in_flight.is_some() {
            return None;
        }
        let effective_kind = state
            .pending
            .take()
            .map_or(kind, |pending| kind.strongest(pending));
        state.in_flight = Some(effective_kind);
        state.state_seq = state.state_seq.wrapping_add(1);
        drop(state);
        Some(InFlightGuard {
            coordinator: Arc::clone(&self.inner),
            kind: effective_kind,
            completed: false,
        })
    }

    #[cfg(test)]
    fn request_or_begin_probe(&self) -> Option<InFlightGuard> {
        self.request_or_begin_probe_with_kind(ProbeKind::Normal)
    }

    fn request_or_begin_probe_forced(&self) -> Option<InFlightGuard> {
        self.request_or_begin_probe_with_kind(ProbeKind::Forced)
    }

    fn request_or_begin_probe_with_kind(&self, kind: ProbeKind) -> Option<InFlightGuard> {
        let mut state = self.lock_state();
        if state.in_flight.is_some() {
            let upgraded = match (state.pending, kind) {
                (None, k) => Some(k),
                (Some(ProbeKind::Normal), ProbeKind::Forced) => Some(ProbeKind::Forced),
                _ => None,
            };
            if let Some(next_pending) = upgraded {
                state.pending = Some(next_pending);
                state.state_seq = state.state_seq.wrapping_add(1);
            }
            return None;
        }
        let effective_kind = state
            .pending
            .take()
            .map_or(kind, |pending| kind.strongest(pending));
        state.in_flight = Some(effective_kind);
        state.state_seq = state.state_seq.wrapping_add(1);
        drop(state);
        Some(InFlightGuard {
            coordinator: Arc::clone(&self.inner),
            kind: effective_kind,
            completed: false,
        })
    }

    fn ensure_forced_followup_if_non_forced_in_flight(&self) {
        let mut state = self.lock_state();
        if state.in_flight == Some(ProbeKind::Normal) && state.pending != Some(ProbeKind::Forced) {
            state.pending = Some(ProbeKind::Forced);
            state.state_seq = state.state_seq.wrapping_add(1);
        }
    }

    #[cfg(test)]
    fn take_pending_probe(&self) -> Option<InFlightGuard> {
        let mut state = self.lock_state();
        if state.in_flight.is_none()
            && let Some(kind) = state.pending.take()
        {
            state.in_flight = Some(kind);
            state.state_seq = state.state_seq.wrapping_add(1);
            drop(state);
            return Some(InFlightGuard {
                coordinator: Arc::clone(&self.inner),
                kind,
                completed: false,
            });
        }
        None
    }

    fn wait_for_in_flight(&self, timeout: Duration) -> Option<DashboardSnapshot> {
        let state = self
            .inner
            .done_cv
            .wait_timeout_while(self.lock_state(), timeout, |s| s.in_flight.is_some())
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0;
        let result = state
            .last_snapshot
            .as_ref()
            .map(|(_, snap, _)| snap.clone());
        drop(state);
        result
    }

    fn wait_for_forced_snapshot(
        &self,
        prior_forced_generation: u64,
        timeout: Duration,
    ) -> Option<DashboardSnapshot> {
        let state = self
            .inner
            .done_cv
            .wait_timeout_while(self.lock_state(), timeout, |s| {
                (s.in_flight.is_some() || s.pending.is_some())
                    && s.forced_generation <= prior_forced_generation
            })
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0;
        let result = (state.forced_generation > prior_forced_generation)
            .then(|| {
                state
                    .last_snapshot
                    .as_ref()
                    .map(|(_, snap, _)| snap.clone())
            })
            .flatten();
        drop(state);
        result
    }

    #[cfg(test)]
    fn generation(&self) -> u64 {
        self.lock_state().generation
    }

    #[cfg(test)]
    fn wait_for_fresh_snapshot(
        &self,
        prior_generation: u64,
        timeout: Duration,
    ) -> Option<DashboardSnapshot> {
        let state = self
            .inner
            .done_cv
            .wait_timeout_while(self.lock_state(), timeout, |s| {
                s.in_flight.is_some() && s.generation <= prior_generation
            })
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0;
        let result = (state.generation > prior_generation)
            .then(|| {
                state
                    .last_snapshot
                    .as_ref()
                    .map(|(_, snap, _)| snap.clone())
            })
            .flatten();
        drop(state);
        result
    }
}

fn format_compact_secs(total: u64) -> String {
    if total < 60 {
        return "<1m".to_owned();
    }
    let days = total / 86_400;
    let hours = (total % 86_400) / 3_600;
    let mins = (total % 3_600) / 60;
    if days > 0 {
        format!("{days}d{hours}h")
    } else if hours > 0 {
        format!("{hours}h{mins:02}m")
    } else {
        format!("{mins}m")
    }
}

const fn pace_marker(pace: &PaceStatus) -> &'static str {
    match pace {
        PaceStatus::BurningHot { .. } => " !",
        PaceStatus::Exhausted => " x",
        PaceStatus::OnPace { .. } | PaceStatus::EarlyBurst | PaceStatus::Unknown => "",
    }
}

fn format_window_tooltip_line(
    short_code: &str,
    w: &pace_core::QuotaWindow,
    ref_now: u64,
    stale_suffix: &str,
) -> String {
    let pool = w
        .pool_label
        .as_ref()
        .map_or_else(String::new, |lbl| format!("·{lbl}"));
    let reset_part =
        pace_core::effective_resets_in_secs(w.resets_in_secs, w.resets_at_unix_secs, ref_now)
            .map_or_else(String::new, |secs| {
                format!(" ({})", format_compact_secs(secs))
            });
    format!(
        "{short_code} {}{pool}: {}%{reset_part}{stale_suffix}",
        w.kind.duration_label(Some(w.window_secs.as_secs())),
        w.used.percent_rounded(),
    )
}

fn format_degraded_tooltip_line(
    prefix: &str,
    p: &pace_core::ProviderSnapshot,
    reason: &pace_core::NonEmptyLabel,
) -> String {
    p.last_attempt
        .as_ref()
        .filter(|a| a.kind == pace_core::RefreshAttemptKind::DisconnectIncomplete)
        .map_or_else(
            || format!("! {prefix} degraded: {reason}"),
            |att| {
                let detail = att
                    .detail
                    .as_ref()
                    .map_or_else(String::new, |d| format!(": {d}"));
                format!("! {prefix}: {}{detail}", att.kind.slug())
            },
        )
}

fn format_failure_attempt_tooltip_line(prefix: &str, att: &pace_core::RefreshAttempt) -> String {
    let detail = att
        .detail
        .as_ref()
        .map_or_else(String::new, |d| format!(": {d}"));
    format!("! {prefix}: {}{detail}", att.kind.slug())
}

fn format_bottleneck_fallback_line(
    b: &pace_core::BottleneckSummary,
    ref_now: u64,
    stale_tag: Option<&str>,
) -> String {
    let pool = b
        .pool_label
        .as_ref()
        .map_or_else(String::new, |lbl| format!("·{lbl}"));
    let reset_part =
        pace_core::effective_resets_in_secs(b.resets_in_secs, b.resets_at_unix_secs, ref_now)
            .map_or_else(String::new, |secs| {
                format!(" ({})", format_compact_secs(secs))
            });
    let stale_suffix = stale_tag.map_or_else(String::new, |tag| format!(" [{tag}]"));
    format!(
        "{} {}{pool}: {}%{reset_part}{stale_suffix}",
        b.provider_short,
        b.window_kind.duration_label(b.window_secs),
        b.used_percent,
    )
}

fn format_anomaly_summary(
    degraded_names: &[&str],
    attention_names: &[&str],
    has_non_stale_attention: bool,
) -> Option<String> {
    let mut parts = Vec::new();
    if !degraded_names.is_empty() {
        parts.push(format!(
            "{} deg ({})",
            degraded_names.len(),
            degraded_names.join(", ")
        ));
    }
    if !attention_names.is_empty() {
        let label = if has_non_stale_attention {
            "attn"
        } else {
            "stale"
        };
        parts.push(format!(
            "{} {label} ({})",
            attention_names.len(),
            attention_names.join(", ")
        ));
    }
    (!parts.is_empty()).then(|| format!("! {}", parts.join(" · ")))
}

struct TrayTooltipSections {
    bottleneck: Option<String>,
    anomalies: Vec<String>,
    anomaly_summary: Option<String>,
    supplementary: Vec<String>,
    fallback: String,
}

impl TrayTooltipSections {
    fn all_lines(&self) -> Vec<&str> {
        let mut lines = Vec::with_capacity(
            usize::from(self.bottleneck.is_some())
                + self.anomalies.len()
                + self.supplementary.len(),
        );
        if let Some(b) = self.bottleneck.as_deref() {
            lines.push(b);
        }
        lines.extend(self.anomalies.iter().map(String::as_str));
        lines.extend(self.supplementary.iter().map(String::as_str));
        lines
    }

    fn render_full(&self) -> String {
        let lines = self.all_lines();
        if lines.is_empty() {
            self.fallback.clone()
        } else {
            lines.join("\n")
        }
    }
}

fn find_provider_limiting_window_idx(
    snapshot: &DashboardSnapshot,
    provider: &pace_core::ProviderSnapshot,
    windows: &[pace_core::QuotaWindow],
) -> Option<usize> {
    let bottleneck = pace_core::select_bottleneck_evaluated_at(
        snapshot.captured_at_unix_secs,
        pace_core::snapshot_ref_now(snapshot),
        std::slice::from_ref(provider),
    )?;
    let obs = pace_core::extract_observed_warning_for_bottleneck(snapshot, &bottleneck)?;
    windows.iter().position(|w| w == &obs.window)
}

struct PinnedProviderAggregate<'a> {
    bottleneck: Option<pace_core::BottleneckSummary>,
    bottleneck_stale: bool,
    degraded_count: u8,
    attention_count: u8,
    other_attention: u8,
    representative: &'a pace_core::ProviderSnapshot,
}

fn pick_preferred_account<'a>(
    accounts: &[&'a pace_core::ProviderSnapshot],
    predicate: impl Fn(&pace_core::ProviderSnapshot) -> bool,
) -> Option<&'a pace_core::ProviderSnapshot> {
    accounts
        .iter()
        .copied()
        .find(|p| p.account_active == Some(true) && predicate(p))
        .or_else(|| accounts.iter().copied().find(|p| predicate(p)))
}

fn aggregate_pinned_provider<'a>(
    snapshot: &'a DashboardSnapshot,
    pinned_id: ProviderId,
    ref_now: u64,
) -> Option<PinnedProviderAggregate<'a>> {
    let matching: Vec<&'a pace_core::ProviderSnapshot> = snapshot
        .providers
        .iter()
        .filter(|p| p.id == pinned_id)
        .collect();
    if matching.is_empty() {
        return None;
    }

    let owned_matching: Vec<pace_core::ProviderSnapshot> =
        matching.iter().map(|&p| p.clone()).collect();
    let bottleneck = pace_core::select_bottleneck_evaluated_at(
        snapshot.captured_at_unix_secs,
        ref_now,
        &owned_matching,
    );
    let bottleneck_idx = bottleneck.as_ref().and_then(|b| {
        matching
            .iter()
            .position(|p| {
                matches!(p.state, ProviderState::Active { .. })
                    && p.account_label == b.account_label
            })
            .or_else(|| {
                b.account_label.is_none().then(|| {
                    matching
                        .iter()
                        .position(|p| matches!(p.state, ProviderState::Active { .. }))
                })?
            })
    });

    let mut degraded_count = 0_u8;
    let mut attention_count = 0_u8;
    let mut bottleneck_stale = false;

    for (idx, provider) in matching.iter().enumerate() {
        if matches!(provider.state, ProviderState::Degraded { .. }) {
            degraded_count = degraded_count.saturating_add(1);
            continue;
        }
        let has_tag =
            pace_core::provider_freshness_tag(provider, snapshot.captured_at_unix_secs, ref_now)
                .is_some();
        if has_tag {
            attention_count = attention_count.saturating_add(1);
        }
        if bottleneck_idx == Some(idx) {
            bottleneck_stale = has_tag;
        }
    }

    let other_attention = if bottleneck_stale {
        attention_count.saturating_sub(1)
    } else {
        attention_count
    };

    let representative = bottleneck_idx
        .and_then(|idx| matching.get(idx).copied())
        .or_else(|| {
            pick_preferred_account(&matching, |p| {
                matches!(p.state, ProviderState::Active { .. })
            })
        })
        .or_else(|| {
            pick_preferred_account(&matching, |p| {
                matches!(p.state, ProviderState::Degraded { .. })
            })
        })
        .or_else(|| pick_preferred_account(&matching, |_| true))?;

    Some(PinnedProviderAggregate {
        bottleneck,
        bottleneck_stale,
        degraded_count,
        attention_count,
        other_attention,
        representative,
    })
}

fn tooltip_provider_prefix(
    provider: &pace_core::ProviderSnapshot,
    multi_account: bool,
) -> std::borrow::Cow<'_, str> {
    if multi_account && let Some(acct) = provider.account_label.as_ref() {
        return std::borrow::Cow::Owned(format!("{} ({})", provider.short_code, acct));
    }
    std::borrow::Cow::Borrowed(provider.short_code.as_str())
}

fn resolve_pinned_bottleneck_tooltip(
    snapshot: &DashboardSnapshot,
    matching: &[&pace_core::ProviderSnapshot],
    bottleneck: Option<&pace_core::BottleneckSummary>,
    captured_at: u64,
    ref_now: u64,
    multi_account: bool,
) -> (Option<(usize, usize)>, Option<String>) {
    let Some(obs) =
        bottleneck.and_then(|b| pace_core::extract_observed_warning_for_bottleneck(snapshot, b))
    else {
        return (None, None);
    };
    for (p_idx, p) in matching.iter().enumerate() {
        if p.account_label != obs.account_label {
            continue;
        }
        if let ProviderState::Active { windows, .. } = &p.state
            && let Some(w_idx) = windows.iter().position(|w| w == &obs.window)
        {
            let stale_suffix = pace_core::provider_freshness_tag(p, captured_at, ref_now)
                .map_or_else(String::new, |tag| format!(" [{tag}]"));
            let prefix = tooltip_provider_prefix(p, multi_account);
            let line = format_window_tooltip_line(
                prefix.as_ref(),
                &windows[w_idx],
                ref_now,
                &stale_suffix,
            );
            return (Some((p_idx, w_idx)), Some(line));
        }
    }
    (None, None)
}

fn format_credit_balances_tooltip_line(
    prefix: &str,
    balances: &[pace_core::CreditBalanceEntry],
    stale_suffix: &str,
) -> String {
    let joined: Vec<String> = balances
        .iter()
        .map(|b| {
            b.remaining.map_or_else(
                || {
                    b.note
                        .as_ref()
                        .map_or_else(|| format!("{} connected", b.currency), ToString::to_string)
                },
                |rem| pace_core::format_currency_balance(b.currency.as_str(), rem),
            )
        })
        .collect();
    format!("{prefix} {}{stale_suffix}", joined.join(" / "))
}

fn summarize_provider_balance(
    snapshot: &DashboardSnapshot,
    p: &pace_core::ProviderSnapshot,
) -> Option<String> {
    let (_, val) = pace_core::select_headline_credit_balance(std::slice::from_ref(p))?;
    let multi_account = snapshot
        .providers
        .iter()
        .filter(|other| other.id == p.id)
        .count()
        > 1;
    let prefix = tooltip_provider_prefix(p, multi_account);
    Some(format!("{prefix} {val}"))
}

fn summarize_tray_balance_title(snapshot: &DashboardSnapshot) -> Option<String> {
    let (p, val) = pace_core::select_headline_credit_balance(&snapshot.providers)?;
    let multi_account = snapshot
        .providers
        .iter()
        .filter(|other| other.id == p.id)
        .count()
        > 1;
    let prefix = tooltip_provider_prefix(p, multi_account);
    Some(format!("{prefix} {val}"))
}

fn active_balance_only_tooltip_item(
    p: &pace_core::ProviderSnapshot,
    prefix: &str,
    tag: Option<&'static str>,
    stale_suffix: &str,
) -> (String, bool, bool) {
    let line = format_credit_balances_tooltip_line(prefix, &p.credit_balances, stale_suffix);
    let non_stale = tag.is_some()
        && p.last_attempt
            .as_ref()
            .is_some_and(|a| a.is_failure() && a.kind != pace_core::RefreshAttemptKind::Stale);
    (line, tag.is_some(), non_stale)
}

fn format_pinned_tooltip_fallback(rep: &pace_core::ProviderSnapshot) -> String {
    match &rep.state {
        ProviderState::Active { .. } => format!("{} — idle", rep.display_name),
        ProviderState::Degraded { .. } => format!("{} — degraded", rep.display_name),
        ProviderState::Unconfigured { hint } => format!("{} — {hint}", rep.display_name),
    }
}

fn find_non_bottleneck_attention_idx(
    snapshot: &DashboardSnapshot,
    p: &pace_core::ProviderSnapshot,
    windows: &[pace_core::QuotaWindow],
    tag: Option<&'static str>,
    is_bottleneck_provider: bool,
) -> Option<(usize, bool)> {
    if tag.is_none() || is_bottleneck_provider || windows.is_empty() {
        return None;
    }
    let non_stale = p
        .last_attempt
        .as_ref()
        .is_some_and(|a| a.is_failure() && a.kind != pace_core::RefreshAttemptKind::Stale);
    Some((
        find_provider_limiting_window_idx(snapshot, p, windows).unwrap_or(0),
        non_stale,
    ))
}

struct TooltipSectionAcc<'a> {
    captured_at: u64,
    ref_now: u64,
    bottleneck_target: Option<(usize, usize)>,
    degraded_lines: Vec<String>,
    degraded_names: Vec<&'a str>,
    attention_lines: Vec<String>,
    attention_names: Vec<&'a str>,
    has_non_stale_attention: bool,
    supplementary: Vec<String>,
}

impl<'a> TooltipSectionAcc<'a> {
    const fn new(
        captured_at: u64,
        ref_now: u64,
        bottleneck_target: Option<(usize, usize)>,
    ) -> Self {
        Self {
            captured_at,
            ref_now,
            bottleneck_target,
            degraded_lines: Vec::new(),
            degraded_names: Vec::new(),
            attention_lines: Vec::new(),
            attention_names: Vec::new(),
            has_non_stale_attention: false,
            supplementary: Vec::new(),
        }
    }

    fn push_provider(
        &mut self,
        snapshot: &DashboardSnapshot,
        p_idx: usize,
        p: &'a pace_core::ProviderSnapshot,
        multi_account: bool,
    ) {
        let prefix = tooltip_provider_prefix(p, multi_account);
        match &p.state {
            ProviderState::Degraded { reason } => {
                self.degraded_lines
                    .push(format_degraded_tooltip_line(prefix.as_ref(), p, reason));
                self.degraded_names.push(p.short_code.as_str());
            }
            ProviderState::Unconfigured { .. } => {
                if let Some(att) = p.last_attempt.as_ref().filter(|a| a.is_failure()) {
                    self.attention_lines
                        .push(format_failure_attempt_tooltip_line(prefix.as_ref(), att));
                    self.attention_names.push(p.short_code.as_str());
                    if att.kind != pace_core::RefreshAttemptKind::Stale {
                        self.has_non_stale_attention = true;
                    }
                }
            }
            ProviderState::Active { windows, .. } => {
                let tag = pace_core::provider_freshness_tag(p, self.captured_at, self.ref_now);
                let stale_suffix = tag.map_or_else(String::new, |t| format!(" [{t}]"));
                if windows.is_empty() && !p.credit_balances.is_empty() {
                    let (line, is_attn, non_stale) =
                        active_balance_only_tooltip_item(p, prefix.as_ref(), tag, &stale_suffix);
                    if is_attn {
                        self.attention_names.push(p.short_code.as_str());
                        self.has_non_stale_attention |= non_stale;
                        self.attention_lines.push(line);
                    } else {
                        self.supplementary.push(line);
                    }
                    return;
                }
                let is_bottleneck_provider =
                    self.bottleneck_target.is_some_and(|(bp, _)| bp == p_idx);
                let attention_idx = find_non_bottleneck_attention_idx(
                    snapshot,
                    p,
                    windows,
                    tag,
                    is_bottleneck_provider,
                )
                .map(|(idx, non_stale)| {
                    self.attention_names.push(p.short_code.as_str());
                    self.has_non_stale_attention |= non_stale;
                    idx
                });
                for (w_idx, w) in windows.iter().enumerate() {
                    if self.bottleneck_target == Some((p_idx, w_idx)) {
                        continue;
                    }
                    let line =
                        format_window_tooltip_line(prefix.as_ref(), w, self.ref_now, &stale_suffix);
                    if attention_idx == Some(w_idx) {
                        self.attention_lines.push(line);
                    } else {
                        self.supplementary.push(line);
                    }
                }
            }
        }
    }

    fn finish(mut self, bottleneck: Option<String>, fallback: String) -> TrayTooltipSections {
        let anomaly_summary = format_anomaly_summary(
            &self.degraded_names,
            &self.attention_names,
            self.has_non_stale_attention,
        );
        self.degraded_lines.extend(self.attention_lines);
        TrayTooltipSections {
            bottleneck,
            anomalies: self.degraded_lines,
            anomaly_summary,
            supplementary: self.supplementary,
            fallback,
        }
    }
}

fn build_pinned_tooltip_sections(
    snapshot: &DashboardSnapshot,
    pinned_id: ProviderId,
) -> TrayTooltipSections {
    let captured_at = snapshot.captured_at_unix_secs;
    let ref_now = pace_core::snapshot_ref_now(snapshot);
    let matching: Vec<&pace_core::ProviderSnapshot> = snapshot
        .providers
        .iter()
        .filter(|p| p.id == pinned_id)
        .collect();
    let Some(agg) = aggregate_pinned_provider(snapshot, pinned_id, ref_now) else {
        return TrayTooltipSections {
            bottleneck: None,
            anomalies: Vec::new(),
            anomaly_summary: None,
            supplementary: Vec::new(),
            fallback: format!("{} — unconfigured", pinned_id.display_name()),
        };
    };

    let multi_account = matching.len() > 1;
    let (bottleneck_target, bottleneck_line) = resolve_pinned_bottleneck_tooltip(
        snapshot,
        &matching,
        agg.bottleneck.as_ref(),
        captured_at,
        ref_now,
        multi_account,
    );

    let mut acc = TooltipSectionAcc::new(captured_at, ref_now, bottleneck_target);
    for (p_idx, p) in matching.iter().enumerate() {
        acc.push_provider(snapshot, p_idx, p, multi_account);
    }
    acc.finish(
        bottleneck_line,
        format_pinned_tooltip_fallback(agg.representative),
    )
}

fn resolve_auto_bottleneck_tooltip(
    snapshot: &DashboardSnapshot,
    captured_at: u64,
    ref_now: u64,
    bottleneck_tag: Option<&'static str>,
) -> (Option<(usize, usize)>, Option<String>) {
    let limiting_obs = snapshot
        .bottleneck
        .as_ref()
        .and_then(|b| pace_core::extract_observed_warning_for_bottleneck(snapshot, b));
    if let Some(obs) = &limiting_obs {
        let exact_idx = snapshot
            .providers
            .iter()
            .position(|p| {
                matches!(p.state, ProviderState::Active { .. })
                    && (p.id, &p.account_label) == (obs.provider_id, &obs.account_label)
            })
            .or_else(|| {
                obs.account_label.is_none().then(|| {
                    snapshot.providers.iter().position(|p| {
                        matches!(p.state, ProviderState::Active { .. }) && p.id == obs.provider_id
                    })
                })?
            });
        if let Some(p_idx) = exact_idx
            && let Some(p) = snapshot.providers.get(p_idx)
            && let ProviderState::Active { windows, .. } = &p.state
            && let Some(w_idx) = windows.iter().position(|w| w == &obs.window)
        {
            let multi_account = snapshot
                .providers
                .iter()
                .filter(|other| other.id == p.id)
                .count()
                > 1;
            let stale_suffix = pace_core::provider_freshness_tag(p, captured_at, ref_now)
                .map_or_else(String::new, |tag| format!(" [{tag}]"));
            let prefix = tooltip_provider_prefix(p, multi_account);
            let line = format_window_tooltip_line(
                prefix.as_ref(),
                &windows[w_idx],
                ref_now,
                &stale_suffix,
            );
            return (Some((p_idx, w_idx)), Some(line));
        }
    }
    let fallback_line = snapshot
        .bottleneck
        .as_ref()
        .map(|b| format_bottleneck_fallback_line(b, ref_now, bottleneck_tag));
    (None, fallback_line)
}

fn build_auto_tooltip_sections(snapshot: &DashboardSnapshot) -> TrayTooltipSections {
    let captured_at = snapshot.captured_at_unix_secs;
    let ref_now = pace_core::snapshot_ref_now(snapshot);
    let fresh = pace_core::summarize_snapshot_freshness(snapshot);
    let (bottleneck_target, bottleneck_line) =
        resolve_auto_bottleneck_tooltip(snapshot, captured_at, ref_now, fresh.bottleneck_tag);

    let mut acc = TooltipSectionAcc::new(captured_at, ref_now, bottleneck_target);
    for (p_idx, p) in snapshot.providers.iter().enumerate() {
        let multi_account = snapshot
            .providers
            .iter()
            .filter(|other| other.id == p.id)
            .count()
            > 1;
        acc.push_provider(snapshot, p_idx, p, multi_account);
    }

    acc.finish(
        bottleneck_line,
        "pace — no active AI providers configured".to_owned(),
    )
}

fn build_tooltip_sections(
    snapshot: &DashboardSnapshot,
    focus: ui_prefs::TrayFocus,
) -> TrayTooltipSections {
    focus.pinned_provider().map_or_else(
        || build_auto_tooltip_sections(snapshot),
        |pinned_id| build_pinned_tooltip_sections(snapshot, pinned_id),
    )
}

fn format_bottleneck_title(
    b: &pace_core::BottleneckSummary,
    ref_now: u64,
    degraded_count: u8,
    bottleneck_stale: bool,
    other_attention: u8,
) -> String {
    let marker = pace_marker(&b.pace);
    let stale = if bottleneck_stale { " ~" } else { "" };
    let degraded = if degraded_count > 0 {
        format!(" !{degraded_count}")
    } else {
        String::new()
    };
    let other = if other_attention > 0 {
        format!(" ~{other_attention}")
    } else {
        String::new()
    };
    let reset_suffix =
        pace_core::effective_resets_in_secs(b.resets_in_secs, b.resets_at_unix_secs, ref_now)
            .map_or_else(String::new, |secs| {
                format!(" · {}", format_compact_secs(secs))
            });
    format!(
        "{} {}%{reset_suffix}{marker}{stale}{degraded}{other}",
        b.provider_short, b.used_percent,
    )
}

fn format_tray_text(snapshot: &DashboardSnapshot) -> (String, String) {
    let fresh = pace_core::summarize_snapshot_freshness(snapshot);
    let title = snapshot.bottleneck.as_ref().map_or_else(
        || {
            if snapshot.degraded_count > 0 {
                let extra = if fresh.attention_count > 0 {
                    format!(" ~{}", fresh.attention_count)
                } else {
                    String::new()
                };
                format!("! {} deg{extra}", snapshot.degraded_count)
            } else if fresh.attention_count > 0 {
                let label = if fresh.has_non_stale_failure {
                    "attn"
                } else {
                    "stale"
                };
                format!("! {} {label}", fresh.attention_count)
            } else {
                summarize_tray_balance_title(snapshot).unwrap_or_else(|| "pace".to_owned())
            }
        },
        |b| {
            let ref_now = pace_core::snapshot_ref_now(snapshot);
            format_bottleneck_title(
                b,
                ref_now,
                snapshot.degraded_count,
                fresh.bottleneck_tag.is_some(),
                fresh.other_attention_count,
            )
        },
    );

    let tooltip = build_auto_tooltip_sections(snapshot).render_full();
    (title, tooltip)
}

fn format_tray_text_for_focus(
    snapshot: &DashboardSnapshot,
    focus: ui_prefs::TrayFocus,
) -> (String, String) {
    let Some(pinned_id) = focus.pinned_provider() else {
        return format_tray_text(snapshot);
    };
    let tooltip = build_pinned_tooltip_sections(snapshot, pinned_id).render_full();
    let ref_now = pace_core::snapshot_ref_now(snapshot);
    let Some(agg) = aggregate_pinned_provider(snapshot, pinned_id, ref_now) else {
        return (pinned_id.short_code().to_owned(), tooltip);
    };
    let short = agg.representative.short_code.as_str();
    let title = agg.bottleneck.as_ref().map_or_else(
        || {
            if agg.degraded_count > 0 {
                format!("{short} !")
            } else if agg.attention_count > 0 {
                format!("{short} ~")
            } else {
                summarize_provider_balance(snapshot, agg.representative)
                    .unwrap_or_else(|| short.to_owned())
            }
        },
        |b| {
            format_bottleneck_title(
                b,
                ref_now,
                agg.degraded_count,
                agg.bottleneck_stale,
                agg.other_attention,
            )
        },
    );
    (title, tooltip)
}

fn format_percent_title(
    b: &pace_core::BottleneckSummary,
    degraded_count: u8,
    bottleneck_stale: bool,
    other_attention: u8,
) -> String {
    let marker = pace_marker(&b.pace);
    let stale = if bottleneck_stale { " ~" } else { "" };
    let degraded = if degraded_count > 0 {
        format!(" !{degraded_count}")
    } else {
        String::new()
    };
    let other = if other_attention > 0 {
        format!(" ~{other_attention}")
    } else {
        String::new()
    };
    format!("{}%{marker}{stale}{degraded}{other}", b.used_percent)
}

fn format_tray_title(
    snapshot: &DashboardSnapshot,
    display: ui_prefs::MenuBarDisplay,
    focus: ui_prefs::TrayFocus,
) -> String {
    match display {
        ui_prefs::MenuBarDisplay::IconOnly => String::new(),
        ui_prefs::MenuBarDisplay::Percent => {
            let ref_now = pace_core::snapshot_ref_now(snapshot);
            if let Some(pinned_id) = focus.pinned_provider() {
                return aggregate_pinned_provider(snapshot, pinned_id, ref_now).map_or_else(
                    String::new,
                    |agg| match (
                        agg.bottleneck.as_ref(),
                        agg.degraded_count,
                        agg.attention_count,
                    ) {
                        (Some(b), count, _) => format_percent_title(
                            b,
                            count,
                            agg.bottleneck_stale,
                            agg.other_attention,
                        ),
                        (None, 0, 0) => String::new(),
                        (None, 0, attn) => format!("~{attn}"),
                        (None, count, 0) => format!("!{count}"),
                        (None, count, attn) => format!("!{count} ~{attn}"),
                    },
                );
            }
            let fresh = pace_core::summarize_snapshot_freshness(snapshot);
            match (
                snapshot.bottleneck.as_ref(),
                snapshot.degraded_count,
                fresh.attention_count,
            ) {
                (Some(b), count, _) => format_percent_title(
                    b,
                    count,
                    fresh.bottleneck_tag.is_some(),
                    fresh.other_attention_count,
                ),
                (None, 0, 0) => String::new(),
                (None, 0, attn) => format!("~{attn}"),
                (None, count, 0) => format!("!{count}"),
                (None, count, attn) => format!("!{count} ~{attn}"),
            }
        }
        ui_prefs::MenuBarDisplay::Full => format_tray_text_for_focus(snapshot, focus).0,
        ui_prefs::MenuBarDisplay::Custom => format_custom_tray_title(
            snapshot,
            focus,
            &pace_core::default_menu_bar_rules(),
            None,
            0,
        ),
    }
}

fn extract_custom_sparkline_samples(
    snapshot: &DashboardSnapshot,
    focus: ui_prefs::TrayFocus,
    provider_id: Option<ProviderId>,
    account_label: Option<&pace_core::NonEmptyLabel>,
    spend: Option<&SpendSnapshot>,
) -> Vec<u64> {
    if let Some(spend) = spend
        && !spend.daily.is_empty()
    {
        if focus == ui_prefs::TrayFocus::Overall {
            return spend.daily.iter().map(|d| d.total_tokens).collect();
        }
        if let Some(pid) = provider_id {
            let has_provider_spend = spend
                .daily
                .iter()
                .any(|d| d.by_provider.iter().any(|p| p.provider_id == pid));
            if has_provider_spend {
                return spend
                    .daily
                    .iter()
                    .map(|d| {
                        d.by_provider
                            .iter()
                            .find(|p| p.provider_id == pid)
                            .map_or(0, |p| p.total_tokens)
                    })
                    .collect();
            }
        }
    }
    if let Some(pid) = provider_id
        && let Some(provider) = snapshot
            .providers
            .iter()
            .find(|p| {
                p.id == pid
                    && p.account_label.as_ref() == account_label
                    && matches!(p.state, ProviderState::Active { .. })
            })
            .or_else(|| {
                snapshot.providers.iter().find(|p| {
                    p.id == pid
                        && p.account_active == Some(true)
                        && matches!(p.state, ProviderState::Active { .. })
                })
            })
            .or_else(|| {
                snapshot
                    .providers
                    .iter()
                    .find(|p| p.id == pid && matches!(p.state, ProviderState::Active { .. }))
            })
        && let ProviderState::Active { sparkline, .. } = &provider.state
    {
        return sparkline.iter().map(|&v| u64::from(v)).collect();
    }
    Vec::new()
}

fn format_custom_tray_title(
    snapshot: &DashboardSnapshot,
    focus: ui_prefs::TrayFocus,
    rules: &[pace_core::MenuBarLayoutRule],
    spend: Option<&SpendSnapshot>,
    utc_offset_secs: i32,
) -> String {
    let ref_now = pace_core::snapshot_ref_now(snapshot);
    if let Some(pinned_id) = focus.pinned_provider() {
        return aggregate_pinned_provider(snapshot, pinned_id, ref_now).map_or_else(
            String::new,
            |agg| match (
                agg.bottleneck.as_ref(),
                agg.degraded_count,
                agg.attention_count,
            ) {
                (Some(b), count, _) => {
                    let samples = extract_custom_sparkline_samples(
                        snapshot,
                        focus,
                        Some(pinned_id),
                        b.account_label.as_ref(),
                        spend,
                    );
                    let input = pace_core::MenuBarEvalInput {
                        used_percent: b.used_percent,
                        pace: &b.pace,
                        resets_in_secs: b.resets_in_secs,
                        resets_at_unix_secs: b.resets_at_unix_secs,
                        ref_now_unix_secs: ref_now,
                        utc_offset_secs,
                        sparkline_samples: &samples,
                        degraded_count: count,
                        bottleneck_stale: agg.bottleneck_stale,
                        other_attention: agg.other_attention,
                    };
                    pace_core::render_menu_bar_rules(&input, rules)
                }
                (None, 0, 0) => String::new(),
                (None, 0, attn) => format!("~{attn}"),
                (None, count, 0) => format!("!{count}"),
                (None, count, attn) => format!("!{count} ~{attn}"),
            },
        );
    }

    let fresh = pace_core::summarize_snapshot_freshness(snapshot);
    match (
        snapshot.bottleneck.as_ref(),
        snapshot.degraded_count,
        fresh.attention_count,
    ) {
        (Some(b), count, _) => {
            let samples = extract_custom_sparkline_samples(
                snapshot,
                focus,
                Some(b.provider_id),
                b.account_label.as_ref(),
                spend,
            );
            let input = pace_core::MenuBarEvalInput {
                used_percent: b.used_percent,
                pace: &b.pace,
                resets_in_secs: b.resets_in_secs,
                resets_at_unix_secs: b.resets_at_unix_secs,
                ref_now_unix_secs: ref_now,
                utc_offset_secs,
                sparkline_samples: &samples,
                degraded_count: count,
                bottleneck_stale: fresh.bottleneck_tag.is_some(),
                other_attention: fresh.other_attention_count,
            };
            pace_core::render_menu_bar_rules(&input, rules)
        }
        (None, 0, 0) => String::new(),
        (None, 0, attn) => format!("~{attn}"),
        (None, count, 0) => format!("!{count}"),
        (None, count, attn) => format!("!{count} ~{attn}"),
    }
}

fn tray_today_tokens(spend: &SpendSnapshot, focus: ui_prefs::TrayFocus) -> u64 {
    focus
        .pinned_provider()
        .map_or(spend.today.total_tokens, |pinned_id| {
            spend
                .by_provider
                .iter()
                .find(|p| p.provider_id == pinned_id)
                .map_or(0, |p| p.today_tokens)
        })
}

fn format_tray_title_with_spend_and_offset(
    snapshot: &DashboardSnapshot,
    display: ui_prefs::MenuBarDisplay,
    focus: ui_prefs::TrayFocus,
    rules: &[pace_core::MenuBarLayoutRule],
    show_tray_tokens: bool,
    spend: Option<&SpendSnapshot>,
    utc_offset_secs: i32,
) -> String {
    let base = match display {
        ui_prefs::MenuBarDisplay::Custom => {
            format_custom_tray_title(snapshot, focus, rules, spend, utc_offset_secs)
        }
        other => format_tray_title(snapshot, other, focus),
    };
    if !show_tray_tokens {
        return base;
    }
    let Some(spend) = spend else {
        return base;
    };
    let tok_chunk = format!(
        "{} tok",
        pace_core::format_tokens_compact(tray_today_tokens(spend, focus))
    );
    if base.is_empty() {
        tok_chunk
    } else {
        format!("{base} · {tok_chunk}")
    }
}

fn format_tray_title_with_spend(
    snapshot: &DashboardSnapshot,
    display: ui_prefs::MenuBarDisplay,
    focus: ui_prefs::TrayFocus,
    rules: &[pace_core::MenuBarLayoutRule],
    show_tray_tokens: bool,
    spend: Option<&SpendSnapshot>,
) -> String {
    let utc_offset_secs = if display == ui_prefs::MenuBarDisplay::Custom {
        pace_providers::local_utc_offset_secs()
    } else {
        0
    };
    format_tray_title_with_spend_and_offset(
        snapshot,
        display,
        focus,
        rules,
        show_tray_tokens,
        spend,
        utc_offset_secs,
    )
}

/// Windows `NOTIFYICONDATAW.szTip` holds 128 UTF-16 code units including the trailing NUL
/// terminator appended by `tray-icon` 0.27.0 (`util::encode_wide`), leaving 127 usable units.
const WINDOWS_TRAY_TOOLTIP_MAX_UTF16: usize = 127;

fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn truncate_utf16_with_ellipsis(s: &str, max_units: usize, force_ellipsis: bool) -> String {
    if !force_ellipsis && utf16_len(s) <= max_units {
        return s.to_owned();
    }
    if max_units == 0 {
        return String::new();
    }
    // Single-character horizontal ellipsis U+2026 occupies 1 UTF-16 code unit.
    let content_budget = max_units.saturating_sub(1);
    let mut out = String::new();
    let mut used = 0usize;
    for ch in s.chars() {
        let ch_units = ch.len_utf16();
        if used + ch_units > content_budget {
            break;
        }
        out.push(ch);
        used += ch_units;
    }
    while out.ends_with([' ', '\n', '·']) {
        out.pop();
    }
    out.push('…');
    out
}

fn fit_tooltip_lines_utf16(lines: &[&str], max_units: usize) -> String {
    if max_units == 0 || lines.is_empty() {
        return String::new();
    }
    if lines.len() == 1 {
        return truncate_utf16_with_ellipsis(lines[0], max_units, false);
    }
    let mut kept = String::new();
    let mut kept_units = 0usize;
    let mut kept_count = 0usize;
    for (idx, line) in lines.iter().enumerate() {
        let line_units = utf16_len(line);
        let sep_units = usize::from(!kept.is_empty());
        let remaining_after = lines.len().saturating_sub(idx + 1);
        // Reserve "\n…" (2 UTF-16 units) whenever lower-priority lines follow.
        let tail_reserve = if remaining_after > 0 { 2 } else { 0 };
        if kept_units + sep_units + line_units + tail_reserve <= max_units {
            if !kept.is_empty() {
                kept.push('\n');
                kept_units += 1;
            }
            kept.push_str(line);
            kept_units += line_units;
            kept_count += 1;
        } else {
            break;
        }
    }
    if kept_count == 0 {
        return truncate_utf16_with_ellipsis(lines[0], max_units, true);
    }
    let omitted = lines.len().saturating_sub(kept_count);
    if omitted > 0 {
        let more = format!("+{omitted} more");
        let more_units = utf16_len(&more);
        if kept_units + 1 + more_units <= max_units {
            kept.push('\n');
            kept.push_str(&more);
        } else if kept_units + 2 <= max_units {
            kept.push_str("\n…");
        }
    }
    kept
}

fn fit_tooltip_lines_with_head_utf16(
    head: &[&str],
    tail: &[&str],
    max_units: usize,
) -> Option<String> {
    if head.is_empty() || max_units == 0 {
        return None;
    }
    let mut kept = String::new();
    let mut kept_units = 0usize;
    for line in head {
        let sep_units = usize::from(!kept.is_empty());
        let line_units = utf16_len(line);
        kept_units = kept_units.saturating_add(sep_units + line_units);
        if !kept.is_empty() {
            kept.push('\n');
        }
        kept.push_str(line);
    }
    let initial_tail_reserve = if tail.is_empty() { 0 } else { 2 };
    if kept_units + initial_tail_reserve > max_units {
        return None;
    }

    let mut kept_tail = 0usize;
    for (idx, line) in tail.iter().enumerate() {
        let line_units = utf16_len(line);
        let remaining_after = tail.len().saturating_sub(idx + 1);
        let tail_reserve = if remaining_after > 0 { 2 } else { 0 };
        if kept_units + 1 + line_units + tail_reserve <= max_units {
            kept.push('\n');
            kept.push_str(line);
            kept_units += 1 + line_units;
            kept_tail += 1;
        } else {
            break;
        }
    }
    let omitted = tail.len().saturating_sub(kept_tail);
    if omitted > 0 {
        let more = format!("+{omitted} more");
        let more_units = utf16_len(&more);
        if kept_units + 1 + more_units <= max_units {
            kept.push('\n');
            kept.push_str(&more);
        } else if kept_units + 2 <= max_units {
            kept.push_str("\n…");
        }
    }
    Some(kept)
}

fn fit_tooltip_sections_utf16(sections: &TrayTooltipSections, max_units: usize) -> String {
    if max_units == 0 {
        return String::new();
    }
    let all = sections.all_lines();
    if all.is_empty() {
        return truncate_utf16_with_ellipsis(&sections.fallback, max_units, false);
    }
    let full = all.join("\n");
    if utf16_len(&full) <= max_units {
        return full;
    }

    let supp_refs: Vec<&str> = sections.supplementary.iter().map(String::as_str).collect();
    let mut detailed_head =
        Vec::with_capacity(usize::from(sections.bottleneck.is_some()) + sections.anomalies.len());
    if let Some(b) = sections.bottleneck.as_deref() {
        detailed_head.push(b);
    }
    detailed_head.extend(sections.anomalies.iter().map(String::as_str));
    if let Some(fitted) = fit_tooltip_lines_with_head_utf16(&detailed_head, &supp_refs, max_units) {
        return fitted;
    }

    if sections.bottleneck.is_none()
        && sections.anomalies.len() == 1
        && sections.supplementary.is_empty()
    {
        return truncate_utf16_with_ellipsis(&sections.anomalies[0], max_units, true);
    }

    if let Some(summary) = sections.anomaly_summary.as_deref() {
        let mut compact_head = Vec::with_capacity(2);
        if let Some(b) = sections.bottleneck.as_deref() {
            compact_head.push(b);
        }
        compact_head.push(summary);
        if let Some(fitted) =
            fit_tooltip_lines_with_head_utf16(&compact_head, &supp_refs, max_units)
        {
            return fitted;
        }
        if let Some(fitted) = fit_tooltip_lines_with_head_utf16(&compact_head, &[], max_units) {
            return fitted;
        }
        return fit_tooltip_lines_utf16(&compact_head, max_units);
    }

    fit_tooltip_lines_utf16(&all, max_units)
}

fn format_tray_spend_tooltip_line(focus: ui_prefs::TrayFocus, spend: &SpendSnapshot) -> String {
    let tok = pace_core::format_tokens_compact(tray_today_tokens(spend, focus));
    let rate_suffix = if focus.pinned_provider().is_none() {
        spend
            .recent_tokens_per_min
            .filter(|&r| r > 0)
            .map_or_else(String::new, |r| {
                format!(" · {}", pace_core::format_tokens_per_min(r))
            })
    } else {
        String::new()
    };
    format!("Today: {tok} tok{rate_suffix}")
}

fn format_tray_tooltip_for_focus(
    snapshot: &DashboardSnapshot,
    focus: ui_prefs::TrayFocus,
    spend: Option<&SpendSnapshot>,
    max_utf16: Option<usize>,
) -> String {
    let sections = build_tooltip_sections(snapshot, focus);
    let spend_line = spend.map(|s| format_tray_spend_tooltip_line(focus, s));
    let Some(budget) = max_utf16 else {
        let base = sections.render_full();
        return match spend_line {
            None => base,
            Some(line) if base.is_empty() => line,
            Some(line) => format!("{base}\n{line}"),
        };
    };
    let Some(line) = spend_line else {
        return fit_tooltip_sections_utf16(&sections, budget);
    };
    let line_units = utf16_len(&line);
    if line_units >= budget {
        return truncate_utf16_with_ellipsis(&line, budget, false);
    }
    let base_budget = budget.saturating_sub(line_units + 1);
    let trimmed_base = fit_tooltip_sections_utf16(&sections, base_budget);
    if trimmed_base.is_empty() {
        line
    } else {
        format!("{trimmed_base}\n{line}")
    }
}

#[cfg(target_os = "windows")]
fn windows_system_uses_light_theme() -> Option<bool> {
    let key = winreg::HKCU
        .open_subkey(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize")
        .ok()?;
    let value: u32 = key.get_value("SystemUsesLightTheme").ok()?;
    Some(value != 0)
}

fn tray_color_mode(app: &tauri::AppHandle) -> tray_icon::TrayIconColorMode {
    if cfg!(target_os = "macos") {
        return tray_icon::TrayIconColorMode::Template;
    }
    #[cfg(target_os = "windows")]
    let is_light_system = windows_system_uses_light_theme().unwrap_or_else(|| {
        app.get_webview_window("main")
            .and_then(|win| win.theme().ok())
            .is_some_and(|theme| theme == tauri::Theme::Light)
    });
    // On Linux, `"main"` is frameless and never calls `set_theme`, so `main.theme()`
    // always queries the live XDG desktop portal theme even when Pace forces Light or Dark.
    #[cfg(not(target_os = "windows"))]
    let is_light_system = app
        .get_webview_window("main")
        .and_then(|win| win.theme().ok())
        .is_some_and(|theme| theme == tauri::Theme::Light);
    tray_icon::TrayIconColorMode::Monochrome {
        dark_bar: is_light_system,
    }
}

const fn to_ui_tray_color_mode(mode: tray_icon::TrayIconColorMode) -> ui_prefs::TrayColorMode {
    match mode {
        tray_icon::TrayIconColorMode::Template => ui_prefs::TrayColorMode::Template,
        tray_icon::TrayIconColorMode::Monochrome { dark_bar: true } => {
            ui_prefs::TrayColorMode::DarkBar
        }
        tray_icon::TrayIconColorMode::Monochrome { dark_bar: false } => {
            ui_prefs::TrayColorMode::LightBar
        }
    }
}

fn apply_tray_widgets_on_main_thread(app: &tauri::AppHandle) {
    let Some(tray) = app.tray_by_id("pace-tray") else {
        return;
    };
    let latest = app.state::<ProbeCoordinator>().latest();
    let prefs_mgr = app.state::<ui_prefs::UiPrefsManager>();
    let display = prefs_mgr.menu_bar_display();
    let rules = prefs_mgr.menu_bar_rules();
    let focus = prefs_mgr.tray_focus();
    let show_tray_tokens = prefs_mgr.show_tray_tokens();
    let latest_spend = if prefs_mgr.needs_tray_spend() {
        app.state::<SpendCoordinator>().latest_for_tray()
    } else {
        None
    };
    let color_mode = tray_color_mode(app);
    if let Some(updated_appearance) =
        prefs_mgr.set_tray_color_mode(to_ui_tray_color_mode(color_mode))
    {
        let _ = app.emit("pace://ui-appearance", updated_appearance);
    }
    let (meter, tooltip, title) = latest.as_ref().map_or_else(
        || {
            (
                tray_icon::TrayMeterState::IDLE,
                "pace — probing local AI quotas".to_owned(),
                String::new(),
            )
        },
        |snapshot| {
            let tip = format_tray_tooltip_for_focus(
                snapshot,
                focus,
                show_tray_tokens.then_some(latest_spend.as_ref()).flatten(),
                cfg!(target_os = "windows").then_some(WINDOWS_TRAY_TOOLTIP_MAX_UTF16),
            );
            let title = if ui_prefs::tray_title_supported() {
                format_tray_title_with_spend(
                    snapshot,
                    display,
                    focus,
                    &rules,
                    show_tray_tokens,
                    latest_spend.as_ref(),
                )
            } else {
                String::new()
            };
            (
                tray_icon::extract_tray_meter_state(snapshot, focus),
                tip,
                title,
            )
        },
    );
    let image = tray_icon::build_tray_image(meter, color_mode);
    let _ = tray.set_icon_templated(Some(image));
    let _ = tray.set_tooltip(Some(&tooltip));
    if ui_prefs::tray_title_supported() {
        let _ = tray.set_title(Some(&title));
    }
}

fn sync_tray_widgets(app: &tauri::AppHandle) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || apply_tray_widgets_on_main_thread(&handle));
}

struct ProbeStateNotifier<'a>(&'a tauri::AppHandle);

impl<'a> ProbeStateNotifier<'a> {
    fn start(app: &'a tauri::AppHandle) -> Self {
        let state = app.state::<ProbeCoordinator>().probe_state();
        let _ = app.emit("pace://probe-state", state);
        Self(app)
    }
}

impl Drop for ProbeStateNotifier<'_> {
    fn drop(&mut self) {
        let state = self.0.state::<ProbeCoordinator>().probe_state();
        let _ = self.0.emit("pace://probe-state", state);
    }
}

fn finish_tray_probe(
    app: &tauri::AppHandle,
    guard: InFlightGuard,
    snapshot: &DashboardSnapshot,
    probe_started: wake_retry::ClockSample,
    is_forced: bool,
) -> Option<InFlightGuard> {
    pace_providers::record_local_observation(snapshot);
    let prefs_mgr = app.state::<ui_prefs::UiPrefsManager>();
    let focus = prefs_mgr.tray_focus();
    let notify_on_reset = prefs_mgr.notify_on_reset();
    if focus.pinned_provider().is_some()
        && let Some((_, warning)) = focus_warning_for_snapshot(snapshot, focus)
    {
        pace_providers::record_local_warning(warning);
    }
    // Commit the live snapshot before emitting pace://snapshot so concurrent reads never see a stale seed.
    guard.publish_snapshot(snapshot.clone());
    if let Some(wake_retry) = app.try_state::<wake_retry::WakeRetryCoordinator>() {
        wake_retry.on_probe_completed_now(probe_started, is_forced);
    }
    sync_tray_widgets(app);
    let _ = app.emit("pace://snapshot", snapshot);
    if let Some(notifier) = app.try_state::<notifications::ResetNotificationManager>() {
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(snapshot.captured_at_unix_secs, |dur| dur.as_secs());
        let events = notifier.evaluate_and_persist(snapshot, now_secs, notify_on_reset);
        if notify_on_reset && !events.is_empty() {
            let notify_app = app.clone();
            drop(thread::spawn(move || {
                if let Some(mgr) = notify_app.try_state::<notifications::ResetNotificationManager>()
                {
                    let _ =
                        mgr.dispatch_and_finalize(events, &notifications::OsNotificationDispatcher);
                }
            }));
        }
    }
    let next_guard = guard.finish_published_and_take_pending();
    maybe_auto_open_after_probe(app, snapshot);
    next_guard
}

fn run_refresh_loop(app: &tauri::AppHandle, initial_guard: InFlightGuard) {
    let _notifier = ProbeStateNotifier::start(app);
    // Keep guard declared after _notifier so panic unwinding drops the guard first and notifier emits probing=false.
    let mut current_guard = initial_guard;
    loop {
        let is_forced = current_guard.kind == ProbeKind::Forced;
        let probe_started = wake_retry::ClockSample::now();
        let snapshot = if is_forced {
            pace_providers::probe_local_system_fresh()
        } else {
            pace_providers::probe_local_system_cached(0)
        };
        let Some(next_guard) =
            finish_tray_probe(app, current_guard, &snapshot, probe_started, is_forced)
        else {
            break;
        };
        current_guard = next_guard;
    }
}

fn run_guarded_probe(app: &tauri::AppHandle, guard: InFlightGuard) -> DashboardSnapshot {
    let _notifier = ProbeStateNotifier::start(app);
    // Move guard below _notifier so panic unwinding releases in_flight before emitting final probe state.
    let guard = guard;
    let is_forced = guard.kind == ProbeKind::Forced;
    let probe_started = wake_retry::ClockSample::now();
    let snapshot = if is_forced {
        pace_providers::probe_local_system_fresh()
    } else {
        pace_providers::probe_local_system_cached(0)
    };
    let next_guard = guard.finish_and_take_pending(snapshot.clone());
    if let Some(wake_retry) = app.try_state::<wake_retry::WakeRetryCoordinator>() {
        wake_retry.on_probe_completed_now(probe_started, is_forced);
    }
    sync_tray_widgets(app);
    maybe_auto_open_after_probe(app, &snapshot);
    if let Some(pending_guard) = next_guard {
        let app_handle = app.clone();
        drop(tauri::async_runtime::spawn_blocking(move || {
            run_refresh_loop(&app_handle, pending_guard);
        }));
    }
    snapshot
}

#[tauri::command]
async fn get_dashboard_snapshot(
    app: tauri::AppHandle,
    force: Option<bool>,
) -> Result<DashboardSnapshot, String> {
    let force = force.unwrap_or(false);
    let prior_forced_generation = {
        let coordinator = app.state::<ProbeCoordinator>();
        if !force {
            if let Some(fresh) = coordinator.cached_if_fresh() {
                return Ok(fresh);
            }
            if let Some(existing) = coordinator.latest() {
                refresh_if_idle_async(&app);
                return Ok(existing);
            }
        }
        coordinator.forced_generation()
    };

    tauri::async_runtime::spawn_blocking(move || {
        let coordinator = app.state::<ProbeCoordinator>();
        let kind = if force {
            ProbeKind::Forced
        } else {
            ProbeKind::Normal
        };
        if let Some(guard) = coordinator.try_begin_probe_with_kind(kind) {
            return Ok(run_guarded_probe(&app, guard));
        }

        if force {
            coordinator.ensure_forced_followup_if_non_forced_in_flight();
            if let Some(waited) = coordinator
                .wait_for_forced_snapshot(prior_forced_generation, COLD_START_WAIT_TIMEOUT)
            {
                return Ok(waited);
            }
            if let Some(guard) = coordinator.try_begin_probe_with_kind(ProbeKind::Forced) {
                return Ok(run_guarded_probe(&app, guard));
            }
            return Err("Refresh timed out while provider probe is still running".to_owned());
        }

        if let Some(existing) = coordinator.latest() {
            refresh_if_idle_async(&app);
            return Ok(existing);
        }

        if let Some(waited) = coordinator.wait_for_in_flight(COLD_START_WAIT_TIMEOUT) {
            return Ok(waited);
        }

        if let Some(guard) = coordinator.try_begin_probe() {
            return Ok(run_guarded_probe(&app, guard));
        }

        coordinator
            .latest()
            .ok_or_else(|| "Telemetry probe is still initializing".to_owned())
    })
    .await
    .map_err(|err| err.to_string())?
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "2026-12-15: Tauri command extractor requires owned AppHandle"
)]
#[tauri::command]
fn is_probe_in_flight(app: tauri::AppHandle) -> ProbeStateSnapshot {
    app.state::<ProbeCoordinator>().probe_state()
}

#[derive(Clone, Copy, Debug)]
struct PendingSpendRequest {
    is_force: bool,
    force_seq: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SpendPublishFlags {
    emit_spend: bool,
    sync_tray: bool,
}

struct SpendCoordinatorState {
    snapshots: BTreeMap<u16, (Instant, SpendSnapshot)>,
    latest_any: Option<(Instant, SpendSnapshot)>,
    last_published: Option<SpendSnapshot>,
    active_window_days: u16,
    in_flight: bool,
    in_flight_window_days: u16,
    pending: BTreeMap<u16, PendingSpendRequest>,
    generations: BTreeMap<u16, u64>,
    requested_force_seqs: BTreeMap<u16, u64>,
    completed_force_seqs: BTreeMap<u16, u64>,
}

enum BeginSpend<'a> {
    Acquired(SpendGuard<'a>),
    Wait {
        window_days: u16,
        target_seq: u64,
        require_force: bool,
    },
}

enum WaitRecovery<'a> {
    Completed(Box<SpendSnapshot>),
    Acquired(SpendGuard<'a>),
    StillRunning,
}

struct SpendCoordinator {
    state: Mutex<SpendCoordinatorState>,
    /// Serializes state commit + `pace://spend` event emission so older scans can never publish
    /// over a newer committed snapshot.
    publish_lock: Mutex<()>,
    done_cv: Condvar,
}

struct SpendGuard<'a> {
    coordinator: &'a SpendCoordinator,
    window_days: u16,
    is_force: bool,
    force_seq: u64,
    completed: bool,
}

impl SpendGuard<'_> {
    /// Commits `snapshot` and invokes `publish` under `publish_lock` in commit order.
    /// `emit_spend` is only set when `snapshot` matches `active_window_days` and differs from the
    /// last published snapshot so late superseded window scans never overwrite Popover or Settings.
    /// Returns `true` if another window or forced follow-up refresh was queued while this scan ran.
    fn commit_and_check_followup(
        &mut self,
        snapshot: &SpendSnapshot,
        publish: impl FnOnce(&SpendSnapshot, SpendPublishFlags),
    ) -> bool {
        let publish_guard = self.coordinator.lock_publish();
        let (flags, follow_up) = {
            let mut state = self.coordinator.lock_state();
            let win = self.window_days;
            let sync_tray = state
                .latest_any
                .as_ref()
                .is_none_or(|(_, prev)| prev != snapshot);
            let emit_spend = win == state.active_window_days
                && state
                    .last_published
                    .as_ref()
                    .is_none_or(|prev| prev != snapshot);
            let captured_at = Instant::now();
            state.snapshots.insert(win, (captured_at, snapshot.clone()));
            state.latest_any = Some((captured_at, snapshot.clone()));
            if emit_spend {
                state.last_published = Some(snapshot.clone());
            }
            let next_gen = state
                .generations
                .get(&win)
                .copied()
                .unwrap_or(0)
                .saturating_add(1);
            state.generations.insert(win, next_gen);
            if self.is_force {
                let prev_done = state.completed_force_seqs.get(&win).copied().unwrap_or(0);
                state
                    .completed_force_seqs
                    .insert(win, prev_done.max(self.force_seq));
            }
            let active = state.active_window_days;
            let next_pending = state
                .pending
                .remove_entry(&active)
                .or_else(|| state.pending.pop_first());
            let follow_up = if let Some((next_win, req)) = next_pending {
                state.in_flight_window_days = next_win;
                self.window_days = next_win;
                self.is_force = req.is_force;
                self.force_seq = req.force_seq;
                true
            } else {
                state.in_flight = false;
                self.completed = true;
                false
            };
            drop(state);
            (
                SpendPublishFlags {
                    emit_spend,
                    sync_tray,
                },
                follow_up,
            )
        };
        if flags.emit_spend || flags.sync_tray {
            publish(snapshot, flags);
        }
        drop(publish_guard);
        self.coordinator.done_cv.notify_all();
        follow_up
    }
}

impl Drop for SpendGuard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            let mut state = self.coordinator.lock_state();
            state.in_flight = false;
            state.pending.clear();
            drop(state);
            self.coordinator.done_cv.notify_all();
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum CachedSpendHit {
    /// Cached snapshot is within TTL and matches `current_today_date`.
    Fresh(Box<SpendSnapshot>),
    /// Cached snapshot is past TTL on the already-active period for today (`!wait_for_fresh`);
    /// caller may serve it immediately while kicking off a background refresh.
    StaleToday(Box<SpendSnapshot>),
    /// Caller must run or wait for a fresh scan (missing, expired on period switch, `wait_for_fresh`,
    /// `force`, or `today_date` rollover).
    MustScan,
}

#[derive(Debug, Clone, PartialEq)]
struct SpendRequestPlan {
    target_days: u16,
    require_fresh: bool,
    cached: CachedSpendHit,
}

fn current_local_clock() -> (u64, String) {
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let tz_offset = pace_providers::local_tz_offset_secs(now_secs);
    (now_secs, pace_core::unix_secs_to_ymd(now_secs, tz_offset))
}

fn current_local_today_date() -> String {
    current_local_clock().1
}

impl SpendCoordinator {
    const fn new() -> Self {
        Self {
            state: Mutex::new(SpendCoordinatorState {
                snapshots: BTreeMap::new(),
                latest_any: None,
                last_published: None,
                active_window_days: DEFAULT_SPEND_WINDOW_DAYS,
                in_flight: false,
                in_flight_window_days: DEFAULT_SPEND_WINDOW_DAYS,
                pending: BTreeMap::new(),
                generations: BTreeMap::new(),
                requested_force_seqs: BTreeMap::new(),
                completed_force_seqs: BTreeMap::new(),
            }),
            publish_lock: Mutex::new(()),
            done_cv: Condvar::new(),
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, SpendCoordinatorState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn lock_publish(&self) -> std::sync::MutexGuard<'_, ()> {
        self.publish_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn is_snapshot_fresh_at(
        captured_at: Instant,
        snap: &SpendSnapshot,
        now: Instant,
        current_today_date: &str,
    ) -> bool {
        now.saturating_duration_since(captured_at) < SPEND_FRESH_COALESCE
            && snap.today_date == current_today_date
    }

    /// Atomically updates `active_window_days`, evicts stale entries on period switch or local
    /// calendar rollover, and decides whether a cached snapshot may be served without scanning.
    fn prepare_request_at(
        &self,
        window_days: Option<u16>,
        force: bool,
        wait_for_fresh: bool,
        now: Instant,
        current_today_date: &str,
    ) -> SpendRequestPlan {
        let mut state = self.lock_state();
        let (target_days, switched_period) = if let Some(days) = window_days {
            let clamped = days.clamp(1, MAX_SPEND_WINDOW_DAYS);
            let switched = state.active_window_days != clamped;
            state.active_window_days = clamped;
            (clamped, switched)
        } else {
            (state.active_window_days, false)
        };

        let should_evict = state.snapshots.get(&target_days).is_some_and(|(ts, snap)| {
            snap.today_date != current_today_date
                || (switched_period
                    && !Self::is_snapshot_fresh_at(*ts, snap, now, current_today_date))
        });
        if should_evict {
            state.snapshots.remove(&target_days);
        }

        let require_fresh = force || wait_for_fresh || switched_period;
        let cached = if force {
            CachedSpendHit::MustScan
        } else if let Some((ts, snap)) = state.snapshots.get(&target_days) {
            if Self::is_snapshot_fresh_at(*ts, snap, now, current_today_date) {
                CachedSpendHit::Fresh(Box::new(snap.clone()))
            } else if !require_fresh && snap.today_date == current_today_date {
                CachedSpendHit::StaleToday(Box::new(snap.clone()))
            } else {
                CachedSpendHit::MustScan
            }
        } else {
            CachedSpendHit::MustScan
        };
        drop(state);
        SpendRequestPlan {
            target_days,
            require_fresh,
            cached,
        }
    }

    fn prepare_request(
        &self,
        window_days: Option<u16>,
        force: bool,
        wait_for_fresh: bool,
    ) -> SpendRequestPlan {
        let today = current_local_today_date();
        self.prepare_request_at(window_days, force, wait_for_fresh, Instant::now(), &today)
    }

    /// Resolves the target window for a fetch: explicit callers register a new active period,
    /// while omitted `window_days` inherits the coordinator's active period so reopened Settings
    /// and Popover stay synchronized with the background poller.
    #[cfg(test)]
    fn resolve_target_window_days(&self, window_days: Option<u16>) -> u16 {
        let mut state = self.lock_state();
        if let Some(days) = window_days {
            let clamped = days.clamp(1, MAX_SPEND_WINDOW_DAYS);
            state.active_window_days = clamped;
            clamped
        } else {
            state.active_window_days
        }
    }

    fn active_window_days(&self) -> u16 {
        self.lock_state().active_window_days
    }

    /// Emits `snapshot` under `publish_lock` when `window_days` is still the active period and
    /// differs from the last published snapshot (e.g. when switching back to a cached period).
    fn publish_if_active(
        &self,
        window_days: u16,
        snapshot: &SpendSnapshot,
        emit_spend: impl FnOnce(&SpendSnapshot),
    ) {
        let publish_guard = self.lock_publish();
        let should_emit = {
            let mut state = self.lock_state();
            let emit = state.active_window_days == window_days
                && state
                    .last_published
                    .as_ref()
                    .is_none_or(|prev| prev != snapshot);
            if emit {
                state.last_published = Some(snapshot.clone());
            }
            drop(state);
            emit
        };
        if should_emit {
            emit_spend(snapshot);
        }
        drop(publish_guard);
    }

    fn cached_if_fresh_at(
        &self,
        window_days: u16,
        now: Instant,
        current_today_date: &str,
    ) -> Option<SpendSnapshot> {
        self.lock_state()
            .snapshots
            .get(&window_days)
            .and_then(|(ts, snap)| {
                Self::is_snapshot_fresh_at(*ts, snap, now, current_today_date).then(|| snap.clone())
            })
    }

    fn cached_if_fresh(&self, window_days: u16) -> Option<SpendSnapshot> {
        let today = current_local_today_date();
        self.cached_if_fresh_at(window_days, Instant::now(), &today)
    }

    fn cached_if_today_at(
        &self,
        window_days: u16,
        current_today_date: &str,
    ) -> Option<SpendSnapshot> {
        self.lock_state()
            .snapshots
            .get(&window_days)
            .and_then(|(_, snap)| (snap.today_date == current_today_date).then(|| snap.clone()))
    }

    #[cfg(test)]
    fn latest(&self, window_days: u16) -> Option<SpendSnapshot> {
        self.lock_state()
            .snapshots
            .get(&window_days)
            .map(|(_, snap)| snap.clone())
    }

    #[cfg(test)]
    fn latest_any(&self) -> Option<SpendSnapshot> {
        self.lock_state()
            .latest_any
            .as_ref()
            .map(|(_, snap)| snap.clone())
    }

    /// Returns the most recently committed spend snapshot sanitized for the tray:
    /// drops previous-day snapshots after local midnight rollover, and clears
    /// `recent_tokens_per_min` once the snapshot is older than the 5-minute burn window.
    fn latest_for_tray_at(
        &self,
        now_instant: Instant,
        now_unix_secs: u64,
        current_today_date: &str,
    ) -> Option<SpendSnapshot> {
        let (captured_instant, mut snap) = self.lock_state().latest_any.clone()?;
        if snap.today_date != current_today_date {
            return None;
        }
        let wall_stale = now_unix_secs.saturating_sub(snap.captured_at_unix_secs)
            > pace_core::RECENT_RATE_WINDOW_SECS
            || snap.captured_at_unix_secs.saturating_sub(now_unix_secs)
                > pace_core::RECENT_RATE_WINDOW_SECS;
        let mono_stale = now_instant.saturating_duration_since(captured_instant)
            > Duration::from_secs(pace_core::RECENT_RATE_WINDOW_SECS);
        if wall_stale || mono_stale {
            snap.recent_tokens_per_min = None;
        }
        Some(snap)
    }

    fn latest_for_tray(&self) -> Option<SpendSnapshot> {
        let (now_unix_secs, today) = current_local_clock();
        self.latest_for_tray_at(Instant::now(), now_unix_secs, &today)
    }

    fn begin_or_queue(&self, window_days: u16, is_force: bool) -> BeginSpend<'_> {
        let mut state = self.lock_state();
        if state.in_flight {
            let (target_seq, require_force) = if is_force {
                let existing_force = state
                    .pending
                    .get(&window_days)
                    .filter(|e| e.is_force)
                    .map(|e| e.force_seq);
                let force_seq = existing_force.unwrap_or_else(|| {
                    let next_seq = state
                        .requested_force_seqs
                        .get(&window_days)
                        .copied()
                        .unwrap_or(0)
                        .saturating_add(1);
                    state.requested_force_seqs.insert(window_days, next_seq);
                    state.pending.insert(
                        window_days,
                        PendingSpendRequest {
                            is_force: true,
                            force_seq: next_seq,
                        },
                    );
                    next_seq
                });
                (force_seq, true)
            } else {
                if state.in_flight_window_days != window_days {
                    state
                        .pending
                        .entry(window_days)
                        .or_insert(PendingSpendRequest {
                            is_force: false,
                            force_seq: 0,
                        });
                }
                let next_gen = state
                    .generations
                    .get(&window_days)
                    .copied()
                    .unwrap_or(0)
                    .saturating_add(1);
                (next_gen, false)
            };
            drop(state);
            return BeginSpend::Wait {
                window_days,
                target_seq,
                require_force,
            };
        }
        state.in_flight = true;
        state.in_flight_window_days = window_days;
        state.pending.remove(&window_days);
        let force_seq = if is_force {
            let next_seq = state
                .requested_force_seqs
                .get(&window_days)
                .copied()
                .unwrap_or(0)
                .saturating_add(1);
            state.requested_force_seqs.insert(window_days, next_seq);
            next_seq
        } else {
            0
        };
        drop(state);
        BeginSpend::Acquired(SpendGuard {
            coordinator: self,
            window_days,
            is_force,
            force_seq,
            completed: false,
        })
    }

    fn wait_for_target(
        &self,
        window_days: u16,
        target_seq: u64,
        require_force: bool,
        timeout: Duration,
    ) -> Option<SpendSnapshot> {
        let deadline = Instant::now() + timeout;
        let mut state = self.lock_state();
        let reached = |s: &SpendCoordinatorState| {
            if require_force {
                s.completed_force_seqs
                    .get(&window_days)
                    .copied()
                    .unwrap_or(0)
                    >= target_seq
            } else {
                s.generations.get(&window_days).copied().unwrap_or(0) >= target_seq
            }
        };
        while state.in_flight && !reached(&state) {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            let (next_state, wait_res) = self
                .done_cv
                .wait_timeout(state, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state = next_state;
            if wait_res.timed_out() {
                break;
            }
        }
        let res = reached(&state)
            .then(|| state.snapshots.get(&window_days).map(|(_, s)| s.clone()))
            .flatten();
        drop(state);
        res
    }

    /// Atomically rechecks completion after a wait timeout or dropped guard, acquiring a fresh
    /// guard ONLY if idle — never enqueueing an extra pending scan when still in flight.
    fn recover_after_wait(
        &self,
        window_days: u16,
        target_seq: u64,
        require_force: bool,
    ) -> WaitRecovery<'_> {
        let mut state = self.lock_state();
        let reached = if require_force {
            state
                .completed_force_seqs
                .get(&window_days)
                .copied()
                .unwrap_or(0)
                >= target_seq
        } else {
            state.generations.get(&window_days).copied().unwrap_or(0) >= target_seq
        };
        if reached && let Some((_, snap)) = state.snapshots.get(&window_days) {
            let out = Box::new(snap.clone());
            drop(state);
            return WaitRecovery::Completed(out);
        }
        if state.in_flight {
            drop(state);
            return WaitRecovery::StillRunning;
        }
        state.in_flight = true;
        state.in_flight_window_days = window_days;
        state.pending.remove(&window_days);
        let force_seq = if require_force {
            let next_seq = state
                .requested_force_seqs
                .get(&window_days)
                .copied()
                .unwrap_or(0)
                .saturating_add(1);
            state.requested_force_seqs.insert(window_days, next_seq);
            next_seq
        } else {
            0
        };
        drop(state);
        WaitRecovery::Acquired(SpendGuard {
            coordinator: self,
            window_days,
            is_force: require_force,
            force_seq,
            completed: false,
        })
    }
}

fn run_guarded_spend_probe(app: &tauri::AppHandle, mut guard: SpendGuard<'_>) -> SpendSnapshot {
    let requested_window = guard.window_days;
    let mut requested_snapshot: Option<SpendSnapshot> = None;
    loop {
        let current_window = guard.window_days;
        let snapshot = pace_providers::probe_local_spend_cached(current_window, guard.is_force);
        if current_window == requested_window {
            requested_snapshot = Some(snapshot.clone());
        }
        let follow_up = guard.commit_and_check_followup(&snapshot, |committed, flags| {
            if flags.emit_spend {
                let _ = app.emit("pace://spend", committed);
            }
            if flags.sync_tray && app.state::<ui_prefs::UiPrefsManager>().needs_tray_spend() {
                sync_tray_widgets(app);
            }
        });
        if !follow_up {
            return requested_snapshot.unwrap_or(snapshot);
        }
    }
}

fn refresh_spend_if_idle_async(app: &tauri::AppHandle) {
    let handle = app.clone();
    drop(thread::spawn(move || {
        let coord = handle.state::<SpendCoordinator>();
        let target_days = coord.active_window_days();
        if let BeginSpend::Acquired(guard) = coord.begin_or_queue(target_days, false) {
            let _ = run_guarded_spend_probe(&handle, guard);
        }
    }));
}

fn spawn_spend_poller(app: tauri::AppHandle) {
    drop(thread::spawn(move || {
        thread::sleep(SPEND_POLL_INITIAL_DELAY);
        loop {
            let coord = app.state::<SpendCoordinator>();
            let target_days = coord.active_window_days();
            if let BeginSpend::Acquired(guard) = coord.begin_or_queue(target_days, false) {
                let _ = run_guarded_spend_probe(&app, guard);
            }
            thread::sleep(SPEND_POLL_INTERVAL);
        }
    }));
}

#[tauri::command]
async fn get_spend_snapshot(
    app: tauri::AppHandle,
    force: Option<bool>,
    wait_for_fresh: Option<bool>,
    window_days: Option<u16>,
) -> Result<SpendSnapshot, String> {
    let force = force.unwrap_or(false);
    let wait_for_fresh = wait_for_fresh.unwrap_or(false);
    let plan = app
        .state::<SpendCoordinator>()
        .prepare_request(window_days, force, wait_for_fresh);
    let target_days = plan.target_days;
    let require_fresh = plan.require_fresh;
    match plan.cached {
        CachedSpendHit::Fresh(fresh) => {
            let coordinator = app.state::<SpendCoordinator>();
            coordinator.publish_if_active(target_days, &fresh, |committed| {
                let _ = app.emit("pace://spend", committed);
            });
            return Ok(*fresh);
        }
        CachedSpendHit::StaleToday(existing) => {
            let coordinator = app.state::<SpendCoordinator>();
            coordinator.publish_if_active(target_days, &existing, |committed| {
                let _ = app.emit("pace://spend", committed);
            });
            refresh_spend_if_idle_async(&app);
            return Ok(*existing);
        }
        CachedSpendHit::MustScan => {}
    }

    tauri::async_runtime::spawn_blocking(move || {
        let coordinator = app.state::<SpendCoordinator>();
        if !force && let Some(fresh) = coordinator.cached_if_fresh(target_days) {
            coordinator.publish_if_active(target_days, &fresh, |committed| {
                let _ = app.emit("pace://spend", committed);
            });
            return Ok(fresh);
        }
        match coordinator.begin_or_queue(target_days, force) {
            BeginSpend::Acquired(guard) => Ok(run_guarded_spend_probe(&app, guard)),
            BeginSpend::Wait {
                window_days: wait_window,
                target_seq,
                require_force,
            } => {
                if let Some(waited) = coordinator.wait_for_target(
                    wait_window,
                    target_seq,
                    require_force,
                    COLD_START_WAIT_TIMEOUT,
                ) {
                    coordinator.publish_if_active(wait_window, &waited, |committed| {
                        let _ = app.emit("pace://spend", committed);
                    });
                    return Ok(waited);
                }
                match coordinator.recover_after_wait(wait_window, target_seq, require_force) {
                    WaitRecovery::Completed(snap) => {
                        coordinator.publish_if_active(wait_window, &snap, |committed| {
                            let _ = app.emit("pace://spend", committed);
                        });
                        return Ok(*snap);
                    }
                    WaitRecovery::Acquired(guard) => {
                        return Ok(run_guarded_spend_probe(&app, guard));
                    }
                    WaitRecovery::StillRunning => {}
                }
                if require_fresh {
                    return Err("Spend refresh timed out while scan is still running".to_owned());
                }
                let today = current_local_today_date();
                let fallback = coordinator
                    .cached_if_today_at(wait_window, &today)
                    .ok_or_else(|| "Spend scanner is still initializing".to_owned())?;
                coordinator.publish_if_active(wait_window, &fallback, |committed| {
                    let _ = app.emit("pace://spend", committed);
                });
                Ok(fallback)
            }
        }
    })
    .await
    .map_err(|err| err.to_string())?
}

const POPOVER_WIDTH: f64 = 376.0;
const POPOVER_MIN_LOGICAL_HEIGHT: f64 = 220.0;
const POPOVER_MAX_LOGICAL_HEIGHT: f64 = 860.0;

const fn popover_height_bounds_for_work_area(work_area_logical_height: Option<f64>) -> (f64, f64) {
    let max_height = match work_area_logical_height {
        Some(avail) if avail.is_finite() => (avail - 32.0).clamp(120.0, POPOVER_MAX_LOGICAL_HEIGHT),
        _ => POPOVER_MAX_LOGICAL_HEIGHT,
    };
    let min_height = POPOVER_MIN_LOGICAL_HEIGHT.min(max_height);
    (min_height, max_height)
}

const fn clamp_popover_height_for_work_area(
    height: f64,
    work_area_logical_height: Option<f64>,
) -> f64 {
    let (min_height, max_height) = popover_height_bounds_for_work_area(work_area_logical_height);
    if height.is_finite() {
        height.clamp(min_height, max_height)
    } else {
        460.0_f64.min(max_height)
    }
}

fn apply_popover_height_bounds(win: &tauri::WebviewWindow, min_height: f64, max_height: f64) {
    let _ = win.set_min_size(Some(tauri::Size::Logical(tauri::LogicalSize::new(
        POPOVER_WIDTH,
        min_height,
    ))));
    let _ = win.set_max_size(Some(tauri::Size::Logical(tauri::LogicalSize::new(
        POPOVER_WIDTH,
        max_height,
    ))));
}

fn apply_popover_size_constraints(
    win: &tauri::WebviewWindow,
    work_area_logical_height: Option<f64>,
) {
    let (min_height, max_height) = popover_height_bounds_for_work_area(work_area_logical_height);
    apply_popover_height_bounds(win, min_height, max_height);
}

#[cfg(any(not(target_os = "macos"), test))]
fn clamp_rect_to_work_area(
    pos: (i32, i32),
    size: (u32, u32),
    work_pos: (i32, i32),
    work_size: (u32, u32),
) -> (i32, i32) {
    let min_x = i64::from(work_pos.0);
    let min_y = i64::from(work_pos.1);
    let max_x = min_x + i64::from(work_size.0).saturating_sub(i64::from(size.0));
    let max_y = min_y + i64::from(work_size.1).saturating_sub(i64::from(size.1));
    let clamped_x = i64::from(pos.0).clamp(min_x, max_x.max(min_x));
    let clamped_y = i64::from(pos.1).clamp(min_y, max_y.max(min_y));
    (
        i32::try_from(clamped_x).unwrap_or(work_pos.0),
        i32::try_from(clamped_y).unwrap_or(work_pos.1),
    )
}

#[cfg(any(target_os = "macos", test))]
fn select_macos_screen_by_point(
    screens: &[MacosScreenGeometry],
    point: (f64, f64),
) -> Option<MacosScreenGeometry> {
    if screens.is_empty() {
        return None;
    }
    if let Some(&screen) = screens.iter().find(|s| {
        point.0 >= s.frame_x
            && point.0 < s.frame_x + s.frame_w
            && point.1 >= s.frame_y
            && point.1 < s.frame_y + s.frame_h
    }) {
        return Some(screen);
    }
    if let Some(&screen) = screens.iter().find(|s| {
        point.0 >= s.frame_x
            && point.0 <= s.frame_x + s.frame_w
            && point.1 >= s.frame_y
            && point.1 <= s.frame_y + s.frame_h
    }) {
        return Some(screen);
    }
    screens
        .iter()
        .copied()
        .min_by(|a, b| {
            let dist = |s: &MacosScreenGeometry| {
                let cx = point.0.clamp(s.frame_x, s.frame_x + s.frame_w);
                let cy = point.1.clamp(s.frame_y, s.frame_y + s.frame_h);
                (point.0 - cx).hypot(point.1 - cy)
            };
            dist(a).total_cmp(&dist(b))
        })
        .or_else(|| screens.first().copied())
}

#[cfg(any(target_os = "macos", test))]
#[derive(Clone, Copy, Debug)]
struct MacosCandidateScore {
    implausible_bar_h: u8,
    reveal_top_err: f64,
    bar_h_err: f64,
    top_err: f64,
    live_dist: f64,
}

#[cfg(any(target_os = "macos", test))]
impl MacosCandidateScore {
    fn cmp_rank(self, other: Self) -> std::cmp::Ordering {
        self.implausible_bar_h
            .cmp(&other.implausible_bar_h)
            .then_with(|| self.reveal_top_err.total_cmp(&other.reveal_top_err))
            .then_with(|| self.bar_h_err.total_cmp(&other.bar_h_err))
            .then_with(|| self.top_err.total_cmp(&other.top_err))
            .then_with(|| self.live_dist.total_cmp(&other.live_dist))
    }
}

#[cfg(any(target_os = "macos", test))]
fn score_macos_screen_candidate(
    screen: MacosScreenGeometry,
    primary_height: f64,
    phys_pos: (f64, f64),
    phys_size: (f64, f64),
    event_cursor_phys: (f64, f64),
    live_mouse_point: Option<(f64, f64)>,
) -> Option<(MacosCandidateScore, MacosPinnedAnchor)> {
    let scale = if screen.scale.is_finite() && screen.scale > 0.0 {
        screen.scale
    } else {
        1.0
    };
    let tray_x = phys_pos.0 / scale;
    let tray_w = phys_size.0 / scale;
    let tray_h = phys_size.1 / scale;
    if !tray_x.is_finite()
        || !tray_w.is_finite()
        || !tray_h.is_finite()
        || tray_w <= 0.0
        || tray_h <= 0.0
    {
        return None;
    }
    let tray_center_x = tray_x + tray_w / 2.0;
    let tray_top_y = primary_height - (phys_pos.1 / scale);
    let tray_bottom_y = tray_top_y - tray_h;
    let screen_top = screen.frame_y + screen.frame_h;
    let visible_top = screen.visible_y + screen.visible_h;
    if !tray_top_y.is_finite()
        || !tray_bottom_y.is_finite()
        || tray_center_x < screen.frame_x - 4.0
        || tray_center_x > screen.frame_x + screen.frame_w + 4.0
        || tray_bottom_y < screen.frame_y
        || tray_bottom_y > screen_top + 4.0
        || tray_top_y < visible_top - 4.0
        || tray_top_y > screen_top + tray_h + 4.0
    {
        return None;
    }

    let cursor_x = event_cursor_phys.0 / scale;
    let cursor_y = primary_height - (event_cursor_phys.1 / scale);
    let live_dist =
        live_mouse_point.map_or(0.0, |live| (cursor_x - live.0).hypot(cursor_y - live.1));
    let expected_bar_h = (screen_top - visible_top).max(24.0);
    // Treat a partially revealed fullscreen menu bar sliding down from above screen_top
    // ([screen_top, screen_top + tray_h]) as zero top-edge error so bar height decides mixed-DPI ties.
    let reveal_top_err = if tray_top_y >= screen_top && tray_top_y <= screen_top + tray_h {
        0.0
    } else if tray_top_y < screen_top {
        screen_top - tray_top_y
    } else {
        tray_top_y - (screen_top + tray_h)
    };
    let score = MacosCandidateScore {
        implausible_bar_h: u8::from(!(18.0..=56.0).contains(&tray_h)),
        reveal_top_err,
        bar_h_err: (tray_h - expected_bar_h).abs(),
        top_err: (tray_top_y - screen_top).abs(),
        live_dist,
    };
    let anchor = MacosPinnedAnchor {
        display_id: screen.display_id,
        tray_offset_from_right: (screen.frame_x + screen.frame_w) - tray_center_x,
        // Reserve full menu bar height from screen_top even if clicked mid-reveal animation.
        tray_top_inset: (screen_top - tray_bottom_y).max(tray_h),
        tray_height: tray_h,
    };
    Some((score, anchor))
}

#[cfg(any(target_os = "macos", test))]
fn resolve_macos_tray_anchor(
    screens: &[MacosScreenGeometry],
    primary_height: f64,
    phys_pos: (f64, f64),
    phys_size: (f64, f64),
    event_cursor_phys: (f64, f64),
    live_mouse_point: Option<(f64, f64)>,
) -> Option<MacosPinnedAnchor> {
    let best = screens
        .iter()
        .filter_map(|&screen| {
            score_macos_screen_candidate(
                screen,
                primary_height,
                phys_pos,
                phys_size,
                event_cursor_phys,
                live_mouse_point,
            )
        })
        .min_by(|(a, _), (b, _)| a.cmp_rank(*b));
    if let Some((_, anchor)) = best {
        return Some(anchor);
    }

    let fallback_point = live_mouse_point?;
    let screen = select_macos_screen_by_point(screens, fallback_point)?;
    let screen_top = screen.frame_y + screen.frame_h;
    let visible_top = screen.visible_y + screen.visible_h;
    let bar_h = (screen_top - visible_top).max(24.0);
    Some(MacosPinnedAnchor {
        display_id: screen.display_id,
        tray_offset_from_right: (screen.frame_x + screen.frame_w) - fallback_point.0,
        tray_top_inset: bar_h,
        tray_height: bar_h,
    })
}

#[cfg(any(target_os = "macos", test))]
fn compute_macos_centered_frame(
    screen: MacosScreenGeometry,
    width: f64,
    requested_height: f64,
) -> (f64, f64, f64, f64) {
    let height = clamp_popover_height_for_work_area(requested_height, Some(screen.visible_h));
    let origin_x = screen.visible_x + (screen.visible_w - width).max(0.0) / 2.0;
    let origin_y = screen.visible_y + (screen.visible_h - height).max(0.0) / 2.0;
    (origin_x, origin_y, width, height)
}

#[cfg(any(target_os = "macos", test))]
fn compute_macos_anchored_frame(
    screen: MacosScreenGeometry,
    anchor: MacosPinnedAnchor,
    width: f64,
    requested_height: f64,
) -> (f64, f64, f64, f64) {
    let screen_top = screen.frame_y + screen.frame_h;
    let visible_top = screen.visible_y + screen.visible_h;
    let bar_height = if anchor.tray_height.is_finite() && anchor.tray_height > 0.0 {
        anchor.tray_height
    } else {
        0.0
    };
    let top_inset = if anchor.tray_top_inset.is_finite() && anchor.tray_top_inset > 0.0 {
        anchor.tray_top_inset.max(bar_height)
    } else {
        bar_height
    };
    let max_top = visible_top
        .min(screen_top - top_inset)
        .clamp(screen.visible_y, screen_top);
    let avail_height = (max_top - screen.visible_y).max(0.0);
    let height = clamp_popover_height_for_work_area(requested_height, Some(avail_height));
    let origin_y = (max_top - height).max(screen.visible_y);
    let tray_center_x = (screen.frame_x + screen.frame_w) - anchor.tray_offset_from_right;
    let min_x = screen.visible_x;
    let max_x = (screen.visible_x + screen.visible_w - width).max(min_x);
    let origin_x = (tray_center_x - width / 2.0).clamp(min_x, max_x);
    (origin_x, origin_y, width, height)
}

#[cfg(any(target_os = "macos", test))]
fn resolve_macos_presentation_frame(
    presentation: MacosPresentation,
    fresh_screens: &[MacosScreenGeometry],
    main_display_id: Option<u32>,
    width: f64,
    requested_height: f64,
) -> Option<(f64, f64, f64, f64)> {
    let fallback_screen = || {
        main_display_id
            .and_then(|id| fresh_screens.iter().find(|s| s.display_id == id).copied())
            .or_else(|| fresh_screens.first().copied())
    };
    match presentation {
        MacosPresentation::Closed => None,
        MacosPresentation::Centered => {
            let screen = fallback_screen()?;
            Some(compute_macos_centered_frame(
                screen,
                width,
                requested_height,
            ))
        }
        MacosPresentation::Anchored(anchor) => {
            if let Some(&screen) = fresh_screens
                .iter()
                .find(|s| s.display_id == anchor.display_id)
            {
                Some(compute_macos_anchored_frame(
                    screen,
                    anchor,
                    width,
                    requested_height,
                ))
            } else {
                // Anchored display was disconnected; recenter on a live screen rather than stale coords.
                let screen = fallback_screen()?;
                Some(compute_macos_centered_frame(
                    screen,
                    width,
                    requested_height,
                ))
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn macos_screen_display_id(screen: &objc2_app_kit::NSScreen) -> u32 {
    use objc2_foundation::{NSNumber, NSString};

    let key = NSString::from_str("NSScreenNumber");
    screen
        .deviceDescription()
        .objectForKey(&key)
        .and_then(|val| val.downcast::<NSNumber>().ok())
        .map_or(0, |num| num.unsignedIntValue())
}

#[cfg(target_os = "macos")]
fn macos_screens_snapshot() -> (Vec<MacosScreenGeometry>, f64, Option<u32>) {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSScreen;

    let Some(mtm) = MainThreadMarker::new() else {
        return (Vec::new(), 0.0, None);
    };
    let screens: Vec<MacosScreenGeometry> = NSScreen::screens(mtm)
        .iter()
        .map(|screen| {
            let frame = screen.frame();
            let visible = screen.visibleFrame();
            MacosScreenGeometry {
                display_id: macos_screen_display_id(&screen),
                frame_x: frame.origin.x,
                frame_y: frame.origin.y,
                frame_w: frame.size.width,
                frame_h: frame.size.height,
                visible_x: visible.origin.x,
                visible_y: visible.origin.y,
                visible_w: visible.size.width,
                visible_h: visible.size.height,
                scale: screen.backingScaleFactor(),
            }
        })
        .collect();
    let primary_height = screens.first().map_or(0.0, |s| s.frame_h);
    let main_id = NSScreen::mainScreen(mtm).map(|s| macos_screen_display_id(&s));
    (screens, primary_height, main_id)
}

#[cfg(target_os = "macos")]
fn capture_macos_tray_anchor(
    rect: tauri::Rect,
    event_position: tauri::PhysicalPosition<f64>,
) -> Option<MacosPinnedAnchor> {
    use objc2_app_kit::NSEvent;

    let (screens, primary_height, _) = macos_screens_snapshot();
    let mouse = NSEvent::mouseLocation();
    let pos: tauri::PhysicalPosition<f64> = rect.position.to_physical(1.0);
    let size: tauri::PhysicalSize<f64> = rect.size.to_physical(1.0);
    resolve_macos_tray_anchor(
        &screens,
        primary_height,
        (pos.x, pos.y),
        (size.width, size.height),
        (event_position.x, event_position.y),
        Some((mouse.x, mouse.y)),
    )
}

#[cfg(target_os = "macos")]
fn resolve_macos_presentation_screen(
    presentation: MacosPresentation,
    fresh_screens: &[MacosScreenGeometry],
    main_display_id: Option<u32>,
) -> Option<MacosScreenGeometry> {
    let fallback_screen = || {
        main_display_id
            .and_then(|id| fresh_screens.iter().find(|s| s.display_id == id).copied())
            .or_else(|| fresh_screens.first().copied())
    };
    match presentation {
        MacosPresentation::Closed => None,
        MacosPresentation::Centered => fallback_screen(),
        MacosPresentation::Anchored(anchor) => fresh_screens
            .iter()
            .find(|s| s.display_id == anchor.display_id)
            .copied()
            .or_else(fallback_screen),
    }
}

#[cfg(target_os = "macos")]
fn apply_popover_size_and_position(
    app: &tauri::AppHandle,
    win: &tauri::WebviewWindow,
    requested_height: f64,
) -> Option<f64> {
    use objc2_foundation::{NSPoint, NSRect, NSSize};

    let presentation = app.state::<TrayDebounce>().macos_presentation();
    if presentation == MacosPresentation::Closed {
        return None;
    }
    let Some(ns_window) = find_macos_ns_window(win) else {
        let clamped = clamp_popover_height_for_work_area(requested_height, None);
        let scale = win.scale_factor().ok().filter(|s| *s > 0.0).unwrap_or(1.0);
        let cur_logical_h = win.inner_size().ok().map(|s| f64::from(s.height) / scale);
        let will_resize = cur_logical_h.is_none_or(|h| (h - clamped).abs() >= 0.5);
        if will_resize {
            let _ = app.emit("pace://popover-auto-height", clamped.round());
        }
        let debounce = app.state::<TrayDebounce>();
        let _resize_guard = debounce.begin_programmatic_resize(will_resize.then_some(clamped));
        let (min_h, max_h) = popover_height_bounds_for_work_area(None);
        let cur_h = cur_logical_h.unwrap_or(clamped);
        apply_popover_height_bounds(
            win,
            min_h.min(cur_h).min(clamped),
            max_h.max(cur_h).max(clamped),
        );
        let _ = win.set_size(tauri::Size::Logical(tauri::LogicalSize::new(
            POPOVER_WIDTH,
            clamped,
        )));
        apply_popover_height_bounds(win, min_h, max_h);
        let _ = win.center();
        return Some(clamped);
    };

    let (screens, _, main_display_id) = macos_screens_snapshot();
    let target_screen = resolve_macos_presentation_screen(presentation, &screens, main_display_id);
    let target_frame = resolve_macos_presentation_frame(
        presentation,
        &screens,
        main_display_id,
        POPOVER_WIDTH,
        requested_height,
    )?;
    let cur_before = ns_window.frame();
    let applied_height = target_frame.3;
    let will_resize = (cur_before.size.height - applied_height).abs() >= 0.5;
    if will_resize {
        let _ = app.emit("pace://popover-auto-height", applied_height.round());
    }
    let debounce = app.state::<TrayDebounce>();
    let _resize_guard = debounce.begin_programmatic_resize(will_resize.then_some(applied_height));
    let work_area_h = target_screen.map(|s| s.visible_h);
    let (min_h, max_h) = popover_height_bounds_for_work_area(work_area_h);
    // Widen bounds first so `set_max_size` never fires an intermediate clamp resize before `setFrame_display`.
    apply_popover_height_bounds(
        win,
        min_h.min(cur_before.size.height).min(applied_height),
        max_h.max(cur_before.size.height).max(applied_height),
    );
    debounce.record_positioned_macos_screens(screens);

    let changed = (cur_before.origin.x - target_frame.0).abs() >= 0.5
        || (cur_before.origin.y - target_frame.1).abs() >= 0.5
        || (cur_before.size.width - target_frame.2).abs() >= 0.5
        || will_resize;
    if changed {
        let rect = NSRect::new(
            NSPoint::new(target_frame.0, target_frame.1),
            NSSize::new(target_frame.2, target_frame.3),
        );
        ns_window.setFrame_display(rect, true);
    }
    apply_popover_height_bounds(win, min_h, max_h);
    Some(applied_height)
}

#[cfg(not(target_os = "macos"))]
fn apply_popover_size_and_position(
    app: &tauri::AppHandle,
    win: &tauri::WebviewWindow,
    requested_height: f64,
) -> f64 {
    let has_tray = app.state::<TrayDebounce>().has_tray_anchor();
    if has_tray {
        // Resolve the destination monitor anchored to the tray before sizing.
        let _ = win.move_window_constrained(Position::TrayCenter);
    }
    let monitor = win
        .current_monitor()
        .ok()
        .flatten()
        .or_else(|| win.primary_monitor().ok().flatten());
    let scale = monitor
        .as_ref()
        .map(tauri::Monitor::scale_factor)
        .filter(|s| *s > 0.0)
        .or_else(|| win.scale_factor().ok().filter(|s| *s > 0.0))
        .unwrap_or(1.0);
    let work_area = monitor.as_ref().map(|m| *m.work_area());
    let avail_logical = work_area.map(|wa| f64::from(wa.size.height) / scale);
    let clamped = clamp_popover_height_for_work_area(requested_height, avail_logical);
    let cur_logical_h = win.inner_size().ok().map(|s| f64::from(s.height) / scale);
    let will_resize = cur_logical_h.is_none_or(|h| (h - clamped).abs() >= 0.5);
    if will_resize {
        let _ = app.emit("pace://popover-auto-height", clamped.round());
    }
    let debounce = app.state::<TrayDebounce>();
    let _resize_guard = debounce.begin_programmatic_resize(will_resize.then_some(clamped));
    let (min_h, max_h) = popover_height_bounds_for_work_area(avail_logical);
    let cur_h = cur_logical_h.unwrap_or(clamped);
    // Widen bounds before `set_size` so tightening `set_max_size` never fires an intermediate clamp resize.
    apply_popover_height_bounds(
        win,
        min_h.min(cur_h).min(clamped),
        max_h.max(cur_h).max(clamped),
    );
    let _ = win.set_size(tauri::Size::Logical(tauri::LogicalSize::new(
        POPOVER_WIDTH,
        clamped,
    )));
    apply_popover_height_bounds(win, min_h, max_h);
    if has_tray {
        let _ = win.move_window_constrained(Position::TrayCenter);
    } else {
        let _ = win.center();
    }
    if let (Some(wa), Ok(pos), Ok(size)) = (work_area, win.outer_position(), win.outer_size()) {
        let (cx, cy) = clamp_rect_to_work_area(
            (pos.x, pos.y),
            (size.width, size.height),
            (wa.position.x, wa.position.y),
            (wa.size.width, wa.size.height),
        );
        if (cx, cy) != (pos.x, pos.y) {
            let _ = win.set_position(tauri::Position::Physical(tauri::PhysicalPosition::new(
                cx, cy,
            )));
        }
    }
    clamped
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "2026-12-15: Tauri command extractor requires owned AppHandle"
)]
#[tauri::command]
async fn resize_popover(app: tauri::AppHandle, height: f64) -> f64 {
    app.state::<TrayDebounce>().set_requested_height(height);
    let fallback = clamp_popover_height_for_work_area(height, None);
    #[cfg(target_os = "macos")]
    {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Option<f64>>(1);
        run_on_macos_main_thread(&app, move |app_handle| {
            let applied = app_handle.get_webview_window("main").and_then(|win| {
                let latest = app_handle.state::<TrayDebounce>().last_requested_height();
                apply_popover_size_and_position(app_handle, &win, latest)
            });
            let _ = tx.send(applied);
        });
        tauri::async_runtime::spawn_blocking(move || {
            rx.recv_timeout(Duration::from_secs(2))
                .ok()
                .flatten()
                .unwrap_or(fallback)
        })
        .await
        .unwrap_or(fallback)
    }
    #[cfg(not(target_os = "macos"))]
    {
        app.get_webview_window("main").map_or(fallback, |win| {
            apply_popover_size_and_position(&app, &win, height)
        })
    }
}

#[tauri::command]
async fn manual_resize_popover(app: tauri::AppHandle, height: f64) -> f64 {
    let applied = resize_popover(app.clone(), height).await;
    let _ = app.emit("pace://popover-manual-resize", applied.round());
    applied
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "2026-12-10: Tauri command extractor requires owned AppHandle"
)]
#[tauri::command]
fn hide_popover(app: tauri::AppHandle) {
    app.state::<TrayDebounce>().clear_active_presentation();
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.hide();
    }
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "2026-12-15: Tauri command extractor requires owned AppHandle"
)]
#[tauri::command]
fn get_ui_appearance(app: tauri::AppHandle) -> ui_prefs::UiAppearance {
    app.state::<ui_prefs::UiPrefsManager>().appearance()
}

const fn color_scheme_to_tauri_theme(scheme: ui_prefs::ColorScheme) -> Option<tauri::Theme> {
    match scheme {
        ui_prefs::ColorScheme::Auto => None,
        ui_prefs::ColorScheme::Light => Some(tauri::Theme::Light),
        ui_prefs::ColorScheme::Dark => Some(tauri::Theme::Dark),
    }
}

fn sanitize_settings_tab(tab: Option<&str>) -> &'static str {
    match tab.map(str::trim) {
        Some("menubar") => "menubar",
        Some("providers") => "providers",
        Some("spend") => "spend",
        Some("general") => "general",
        _ => "appearance",
    }
}

struct SettingsWindowState {
    pending_tab: Mutex<Option<&'static str>>,
}

impl SettingsWindowState {
    const fn new() -> Self {
        Self {
            pending_tab: Mutex::new(None),
        }
    }

    fn set_pending_tab(&self, tab: &'static str) {
        let mut guard = self
            .pending_tab
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some(tab);
    }

    fn take_pending_tab(&self) -> Option<&'static str> {
        let mut guard = self
            .pending_tab
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.take()
    }

    fn clear_pending_tab(&self) {
        let mut guard = self
            .pending_tab
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = None;
    }
}

#[cfg(target_os = "macos")]
fn present_settings_window_macos(app: &tauri::AppHandle) {
    run_on_macos_main_thread(app, |handle| {
        if let Some(win) = handle.get_webview_window("settings") {
            let _ = win.unminimize();
            if let Some(ns_window) = find_macos_ns_window(&win) {
                ns_window.orderFrontRegardless();
            }
            let _ = win.show();
            let _ = win.set_focus();
        }
    });
}

fn focus_settings_if_visible(app: &tauri::AppHandle) -> bool {
    let Some(existing) = app.get_webview_window("settings") else {
        return false;
    };
    if !existing.is_visible().unwrap_or(false) {
        return false;
    }
    #[cfg(target_os = "macos")]
    {
        let _ = existing;
        present_settings_window_macos(app);
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = existing.unminimize();
        let _ = existing.show();
        let _ = existing.set_focus();
    }
    true
}

fn hide_popover_if_visible(app: &tauri::AppHandle) {
    if let Some(main_win) = app.get_webview_window("main")
        && main_win.is_visible().unwrap_or(false)
    {
        app.state::<TrayDebounce>().clear_active_presentation();
        let _ = main_win.hide();
    }
}

async fn present_settings_window_checked(app: &tauri::AppHandle) -> Result<(), String> {
    let handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
        let run_present = move |app_handle: &tauri::AppHandle| {
            let outcome = app_handle.get_webview_window("settings").map_or_else(
                || Err("Pace Settings window closed before showing".to_string()),
                |win| {
                    let _ = win.unminimize();
                    #[cfg(target_os = "macos")]
                    if let Some(ns_window) = find_macos_ns_window(&win) {
                        ns_window.orderFrontRegardless();
                    }
                    win.show()
                        .map_err(|err| format!("failed to show Pace Settings window: {err}"))?;
                    let _ = win.set_focus();
                    Ok(())
                },
            );
            let _ = tx.send(outcome);
        };
        #[cfg(target_os = "macos")]
        run_on_macos_main_thread(&handle, run_present);
        #[cfg(not(target_os = "macos"))]
        {
            let main_handle = handle.clone();
            if let Err(err) = handle.run_on_main_thread(move || run_present(&main_handle)) {
                return Err(format!("failed to schedule Pace Settings show: {err}"));
            }
        }
        rx.recv_timeout(Duration::from_secs(2))
            .unwrap_or_else(|_| Err("timed out showing Pace Settings window".to_string()))
    })
    .await
    .map_err(|err| format!("failed to join settings show task: {err}"))?
}

async fn open_settings_window_inner(
    app: &tauri::AppHandle,
    tab: Option<&str>,
) -> Result<(), String> {
    let normalized = sanitize_settings_tab(tab);

    if app.get_webview_window("settings").is_some() {
        present_settings_window_checked(app).await?;
        app.state::<StartupOnboardingState>().cancel_auto_open();
        app.state::<SettingsWindowState>()
            .set_pending_tab(normalized);
        let _ = app.emit_to("settings", "pace://settings-tab", normalized);
        hide_popover_if_visible(app);
        return Ok(());
    }

    // Clear any stale pending tab left over from a previous Settings window before building
    // the new window; the URL query parameter already delivers its initial requested tab.
    app.state::<SettingsWindowState>().clear_pending_tab();

    let url = WebviewUrl::App(PathBuf::from(format!(
        "index.html?window=settings&tab={normalized}"
    )));
    let builder = WebviewWindowBuilder::new(app, "settings", url)
        .title("Pace Settings")
        .inner_size(720.0, 540.0)
        .min_inner_size(640.0, 460.0)
        .resizable(true)
        .center()
        .visible(false)
        .focused(true);
    #[cfg(target_os = "macos")]
    let builder = builder
        .title_bar_style(tauri::TitleBarStyle::Overlay)
        .hidden_title(true);

    let win = builder
        .build()
        .map_err(|err| format!("failed to open Pace Settings window: {err}"))?;
    let destroy_handle = app.clone();
    win.on_window_event(move |event| {
        if matches!(event, tauri::WindowEvent::Destroyed)
            && destroy_handle.get_webview_window("settings").is_none()
        {
            destroy_handle
                .state::<SettingsWindowState>()
                .clear_pending_tab();
        }
    });
    let scheme = app.state::<ui_prefs::UiPrefsManager>().color_scheme();
    let _ = win.set_theme(color_scheme_to_tauri_theme(scheme));

    if let Err(err) = present_settings_window_checked(app).await {
        let _ = win.close();
        return Err(err);
    }

    app.state::<StartupOnboardingState>().cancel_auto_open();
    hide_popover_if_visible(app);
    Ok(())
}

#[tauri::command]
async fn open_settings_window(app: tauri::AppHandle, tab: Option<String>) -> Result<(), String> {
    open_settings_window_inner(&app, tab.as_deref()).await
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "2026-12-19: Tauri command extractor requires owned AppHandle"
)]
#[tauri::command]
fn close_settings_window(app: tauri::AppHandle) {
    app.state::<SettingsWindowState>().clear_pending_tab();
    if let Some(win) = app.get_webview_window("settings") {
        // The Settings WebView listens for `tauri://close-requested` so it can save queued edits
        // first. `close()` would emit that event again and be prevented, so it would never close.
        let _ = win.destroy();
    }
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "2026-12-19: Tauri command extractor requires owned AppHandle"
)]
#[tauri::command]
fn take_pending_settings_tab(app: tauri::AppHandle) -> Option<&'static str> {
    app.state::<SettingsWindowState>().take_pending_tab()
}

async fn sync_window_theme_on_main_thread(
    app: &tauri::AppHandle,
    fallback: ui_prefs::UiAppearance,
) -> ui_prefs::UiAppearance {
    let handle = app.clone();
    let task_fallback = fallback.clone();
    let latest = tauri::async_runtime::spawn_blocking(move || {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let main_handle = handle.clone();
        if handle
            .run_on_main_thread(move || {
                let prefs_mgr = main_handle.state::<ui_prefs::UiPrefsManager>();
                let scheme = prefs_mgr.color_scheme();
                let target_theme = color_scheme_to_tauri_theme(scheme);
                if let Some(settings_win) = main_handle.get_webview_window("settings") {
                    let _ = settings_win.set_theme(target_theme);
                }
                let appearance = main_handle.get_webview_window("main").map_or_else(
                    || prefs_mgr.appearance(),
                    |win| {
                        #[cfg(any(target_os = "macos", target_os = "windows"))]
                        let _ = win.set_theme(target_theme);
                        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
                        let _ = win;
                        let ui_tray_mode = to_ui_tray_color_mode(tray_color_mode(&main_handle));
                        prefs_mgr.set_runtime_state(ui_tray_mode)
                    },
                );
                let _ = tx.send(appearance);
            })
            .is_err()
        {
            return task_fallback;
        }
        rx.recv().unwrap_or(task_fallback)
    })
    .await
    .unwrap_or(fallback);
    let _ = app.emit("pace://ui-appearance", latest.clone());
    latest
}

#[tauri::command]
async fn update_ui_preferences(
    app: tauri::AppHandle,
    patch: ui_prefs::UiPreferencesPatch,
) -> Result<ui_prefs::UiAppearance, String> {
    let affects_tray = patch.affects_tray();
    let affects_window_theme = patch.affects_window_theme();
    let persist_app = app.clone();
    let persisted = tauri::async_runtime::spawn_blocking(move || {
        persist_app
            .state::<ui_prefs::UiPrefsManager>()
            .apply_patch(patch)
    })
    .await
    .map_err(|err| format!("failed to join ui-prefs save task: {err}"))??;
    if affects_tray {
        sync_tray_widgets(&app);
        if app.state::<ui_prefs::UiPrefsManager>().needs_tray_spend()
            && app.state::<SpendCoordinator>().latest_for_tray().is_none()
        {
            refresh_spend_if_idle_async(&app);
        }
    }
    if affects_window_theme {
        Ok(sync_window_theme_on_main_thread(&app, persisted).await)
    } else {
        let _ = app.emit("pace://ui-appearance", persisted.clone());
        Ok(persisted)
    }
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "2026-12-11: Tauri command extractor requires owned AppHandle"
)]
#[tauri::command]
fn get_update_notice(app: tauri::AppHandle) -> Option<UpdateNotice> {
    app.state::<UpdateState>().current()
}

fn format_manual_update_check_message(
    notice: Option<&UpdateNotice>,
    status: Option<UpdateCheckStatus>,
) -> String {
    if notice.is_some_and(|n| n.restart_required) {
        return "Updated on disk — restart pace from the tray.".to_owned();
    }
    match status {
        Some(UpdateCheckStatus::Disabled) => {
            "Update checks are disabled (PACE_NO_UPDATE_CHECK).".to_owned()
        }
        Some(UpdateCheckStatus::Failed) | None => {
            "Unable to check for updates right now.".to_owned()
        }
        Some(UpdateCheckStatus::Checked) => notice.map_or_else(
            || format!("Up to date (v{})", env!("CARGO_PKG_VERSION")),
            |n| {
                format!(
                    "Update available: v{} → v{} ({})",
                    n.current_version, n.latest_version, n.channel_hint
                )
            },
        ),
    }
}

#[tauri::command]
async fn check_for_updates_now(app: tauri::AppHandle) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let update_state = app.state::<UpdateState>();
        let _remote_guard = update_state.lock_remote_check();
        let (poll_seq, mut last_remote) = update_state.snapshot_for_poll();
        let (notice, check_status) = compute_update_notice_with(
            &mut last_remote,
            true,
            current_linux_exe_deleted(),
            &detect_current_install_channel(),
            || in_app_update_eligible(&app),
            || check_latest_release_cached_status(env!("CARGO_PKG_VERSION"), 0, 8),
        );
        let update_remote = matches!(check_status, Some(UpdateCheckStatus::Checked));
        update_state.commit_and_publish(
            poll_seq,
            notice.clone(),
            last_remote,
            update_remote,
            |live| {
                let coordinator = app.state::<UpdateInstallCoordinator>();
                if !coordinator.is_in_flight() {
                    coordinator.set_message(None);
                    let state = coordinator.snapshot();
                    let _ = app.emit("pace://update-install", &state);
                }
                rebuild_tray_menu(&app, live);
                let _ = app.emit("pace://update", &live);
            },
        );
        format_manual_update_check_message(notice.as_ref(), check_status)
    })
    .await
    .map_err(|err| format!("update check task failed: {err}"))
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "2026-12-11: Tauri command extractor requires owned AppHandle"
)]
#[tauri::command]
fn get_update_install_state(app: tauri::AppHandle) -> UpdateInstallState {
    app.state::<UpdateInstallCoordinator>().snapshot()
}

fn publish_update_install_state(app: &tauri::AppHandle) {
    let update_state = app.state::<UpdateState>();
    let _publish_guard = update_state.lock_publish();
    let state = app.state::<UpdateInstallCoordinator>().snapshot();
    rebuild_tray_menu(app, update_state.current().as_ref());
    let _ = app.emit("pace://update-install", &state);
}

const fn matches_updater_bundle_type(
    channel: &InstallChannel,
    bundle_type: Option<&tauri::utils::config::BundleType>,
) -> bool {
    match channel {
        InstallChannel::WindowsDesktopBundle { msi: false } => {
            matches!(bundle_type, Some(tauri::utils::config::BundleType::Nsis))
        }
        InstallChannel::LinuxAppImage => {
            matches!(
                bundle_type,
                Some(tauri::utils::config::BundleType::AppImage)
            )
        }
        InstallChannel::MacOsAppBundle {
            homebrew_cask: false,
        } => matches!(bundle_type, Some(tauri::utils::config::BundleType::App)),
        InstallChannel::StandaloneCli
        | InstallChannel::CargoInstall
        | InstallChannel::HomebrewFormula
        | InstallChannel::MacOsAppBundle {
            homebrew_cask: true,
        }
        | InstallChannel::LinuxSystemPackage { .. }
        | InstallChannel::WindowsDesktopBundle { msi: true } => false,
    }
}

fn resolve_updater_pubkey(build_env: Option<&str>, config_pubkey: Option<&str>) -> Option<String> {
    build_env
        .into_iter()
        .chain(config_pubkey)
        .map(str::trim)
        .find(|raw| has_configured_updater_pubkey(raw))
        .map(str::to_owned)
}

fn runtime_updater_pubkey(app: &tauri::AppHandle) -> Option<String> {
    let config_pubkey = app
        .config()
        .plugins
        .0
        .get("updater")
        .and_then(|v| v.get("pubkey"))
        .and_then(serde_json::Value::as_str);
    resolve_updater_pubkey(option_env!("PACE_UPDATER_PUBKEY"), config_pubkey)
}

fn in_app_update_eligible(app: &tauri::AppHandle) -> bool {
    let channel = detect_current_install_channel();
    if !matches_updater_bundle_type(&channel, tauri::utils::platform::bundle_type().as_ref()) {
        return false;
    }
    let exe_path = std::env::current_exe().unwrap_or_default();
    let pubkey_configured = runtime_updater_pubkey(app).is_some();
    let writable_target = is_current_in_app_target_writable(&channel);
    can_self_update_in_app(&InAppUpdaterPolicyInput {
        channel: &channel,
        exe_path: &exe_path,
        writable_target,
        pubkey_configured,
        macos_signed_updater_enabled: MACOS_SIGNED_UPDATER_ENABLED,
    })
}

enum InAppUpdateOutcome {
    Installed(String),
    AlreadyUpToDate,
}

async fn execute_in_app_update(app: &tauri::AppHandle) -> Result<InAppUpdateOutcome, String> {
    let channel = detect_current_install_channel();
    if !in_app_update_eligible(app) {
        let guidance = upgrade_guidance(&channel, REPO_RELEASES_URL);
        return Err(format!(
            "in-app update unavailable for {} build; {guidance}",
            channel.display_name()
        ));
    }

    let updater = app
        .updater_builder()
        .timeout(UPDATER_CHECK_TIMEOUT)
        .build()
        .map_err(|err| format!("failed to initialize updater: {err}"))?;
    let Some(mut update) = updater
        .check()
        .await
        .map_err(|err| format!("failed to check signed update manifest: {err}"))?
    else {
        return Ok(InAppUpdateOutcome::AlreadyUpToDate);
    };

    update.timeout = Some(UPDATER_DOWNLOAD_TIMEOUT);
    let target_version = update.version.clone();
    update
        .download_and_install(|_, _| {}, || {})
        .await
        .map_err(|err| format!("failed to install signed update: {err}"))?;
    Ok(InAppUpdateOutcome::Installed(target_version))
}

async fn run_in_app_update(app: &tauri::AppHandle) -> Result<String, String> {
    let coordinator = app.state::<UpdateInstallCoordinator>();
    let Some(install_guard) = coordinator.try_begin() else {
        return Err("Update already in progress".to_owned());
    };
    publish_update_install_state(app);

    match execute_in_app_update(app).await {
        Ok(InAppUpdateOutcome::Installed(target_version)) => {
            install_guard.disarm();
            coordinator.set_message(Some(format!("Installed v{target_version}; restarting…")));
            publish_update_install_state(app);
            #[cfg(not(windows))]
            restart_for_update(app);
            Ok(format!("Installed v{target_version}"))
        }
        Ok(InAppUpdateOutcome::AlreadyUpToDate) => {
            app.state::<UpdateState>().clear_all_and_publish(|live| {
                rebuild_tray_menu(app, live);
                let _ = app.emit("pace://update", &live);
            });
            coordinator.set_message(Some("Already up to date".to_owned()));
            drop(install_guard);
            publish_update_install_state(app);
            Ok("Already up to date".to_owned())
        }
        Err(err) => {
            coordinator.set_message(Some(err.clone()));
            drop(install_guard);
            publish_update_install_state(app);
            Err(err)
        }
    }
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "2026-12-11: Tauri command extractor requires owned AppHandle"
)]
#[tauri::command]
async fn install_in_app_update(app: tauri::AppHandle) -> Result<String, String> {
    run_in_app_update(&app).await
}

struct StartupOnboardingState {
    pending_auto_open: AtomicBool,
}

impl StartupOnboardingState {
    const fn new(launched_from_autostart: bool) -> Self {
        Self {
            pending_auto_open: AtomicBool::new(!launched_from_autostart),
        }
    }

    fn cancel_auto_open(&self) {
        self.pending_auto_open.store(false, Ordering::Release);
    }

    fn consume_auto_open(&self, active_count: u8, degraded_count: u8) -> bool {
        let should_consider = self.pending_auto_open.swap(false, Ordering::AcqRel);
        should_consider && active_count == 0 && degraded_count == 0
    }
}

fn maybe_auto_open_after_probe(app: &tauri::AppHandle, snapshot: &DashboardSnapshot) {
    if app
        .state::<StartupOnboardingState>()
        .consume_auto_open(snapshot.active_count, snapshot.degraded_count)
    {
        show_popover(app);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LinuxAutostartBackend {
    SystemdUser,
    XdgAutostart,
}

const fn select_linux_autostart_backend(
    running_in_systemd_service: bool,
    systemd_unit_installed: bool,
) -> LinuxAutostartBackend {
    if running_in_systemd_service || systemd_unit_installed {
        LinuxAutostartBackend::SystemdUser
    } else {
        LinuxAutostartBackend::XdgAutostart
    }
}

fn running_in_pace_systemd_service() -> bool {
    cfg!(target_os = "linux")
        && std::fs::read_to_string("/proc/self/cgroup")
            .is_ok_and(|contents| cgroup_is_pace_service(&contents))
}

fn linux_systemd_unit_installed(home: Option<&Path>) -> bool {
    Path::new("/usr/lib/systemd/user/pace.service").is_file()
        || Path::new("/usr/local/lib/systemd/user/pace.service").is_file()
        || home.is_some_and(|h| h.join(".config/systemd/user/pace.service").is_file())
}

fn parse_systemctl_is_enabled_output(stdout: &str) -> Option<bool> {
    let trimmed = stdout.trim();
    match trimmed {
        "enabled" | "enabled-runtime" => Some(true),
        "disabled" | "static" | "indirect" | "linked" | "linked-runtime" | "masked" => Some(false),
        _ => None,
    }
}

fn query_systemd_autostart_enabled() -> Option<bool> {
    let output = Command::new("systemctl")
        .args(["--user", "is-enabled", "pace.service"])
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_systemctl_is_enabled_output(&stdout)
}

fn set_systemd_autostart(enabled: bool) -> Result<(), String> {
    let action = if enabled { "enable" } else { "disable" };
    let output = Command::new("systemctl")
        .args(["--user", action, "pace.service"])
        .stdin(Stdio::null())
        .output()
        .map_err(|err| format!("failed to invoke systemctl: {err}"))?;
    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        if stderr.is_empty() {
            Err(format!("systemctl exited with {}", output.status))
        } else {
            Err(stderr)
        }
    }
}

fn linux_uses_systemd_autostart(home: Option<&Path>) -> Option<bool> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let backend = select_linux_autostart_backend(
        running_in_pace_systemd_service(),
        linux_systemd_unit_installed(home),
    );
    if backend == LinuxAutostartBackend::SystemdUser {
        query_systemd_autostart_enabled()
    } else {
        None
    }
}

fn collect_setup_status(app: &tauri::AppHandle) -> SetupStatus {
    let fs_handle = RealFileSystem::from_env();
    let home = fs_handle.home_dir().map(PathBuf::from);
    let path_var = std::env::var_os("PATH");
    let current_exe = std::env::current_exe().ok();
    let (launch_at_login, launch_at_login_supported) =
        linux_uses_systemd_autostart(home.as_deref()).map_or_else(
            || {
                app.autolaunch()
                    .is_enabled()
                    .map_or((false, false), |enabled| (enabled, true))
            },
            |enabled| (enabled, true),
        );
    let claude_detected = detect_claude_installed(home.as_deref(), path_var.as_deref());
    let claude_hook = home.as_deref().map_or(
        ClaudeHookStatus::NotConfigured,
        inspect_claude_statusline_at,
    );
    let cli_link = inspect_bundled_cli_status(
        current_exe.as_deref(),
        path_var.as_deref(),
        home.as_deref(),
        std::env::consts::OS,
    );
    let web_connectors = app
        .state::<web_connectors::WebConnectorManager>()
        .status_list();
    SetupStatus {
        launch_at_login,
        launch_at_login_supported,
        claude_detected,
        claude_hook,
        cli_link,
        web_connectors,
    }
}

#[tauri::command]
async fn get_setup_status(app: tauri::AppHandle) -> Result<SetupStatus, String> {
    tauri::async_runtime::spawn_blocking(move || collect_setup_status(&app))
        .await
        .map_err(|err| format!("setup inspection task failed: {err}"))
}

#[tauri::command]
async fn set_launch_at_login(
    app: tauri::AppHandle,
    enabled: bool,
) -> Result<SetupActionResult, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let fs_handle = RealFileSystem::from_env();
        let home = fs_handle.home_dir().map(PathBuf::from);
        let outcome = if linux_uses_systemd_autostart(home.as_deref()).is_some() {
            let res = set_systemd_autostart(enabled);
            if res.is_ok() {
                // Prevent duplicate tray instances from any pre-existing XDG autostart file.
                let _ = app.autolaunch().disable();
            }
            res
        } else if enabled {
            app.autolaunch().enable().map_err(|err| err.to_string())
        } else {
            app.autolaunch().disable().map_err(|err| err.to_string())
        };
        let status = collect_setup_status(&app);
        match outcome {
            Ok(()) => {
                let message = if enabled {
                    "Launch at login enabled".to_owned()
                } else {
                    "Launch at login disabled".to_owned()
                };
                SetupActionResult {
                    ok: true,
                    message,
                    status,
                }
            }
            Err(err) => SetupActionResult {
                ok: false,
                message: format!("Unable to update Launch at login: {err}"),
                status,
            },
        }
    })
    .await
    .map_err(|err| format!("autostart update task failed: {err}"))
}

#[tauri::command]
async fn install_macos_cli(app: tauri::AppHandle) -> Result<SetupActionResult, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let fs_handle = RealFileSystem::from_env();
        let home = fs_handle.home_dir().map(PathBuf::from);
        let path_var = std::env::var_os("PATH");
        let current_exe = std::env::current_exe().ok();
        let Some(sibling) = bundled_cli_sibling(current_exe.as_deref(), std::env::consts::OS)
        else {
            let status = collect_setup_status(&app);
            if let Some(existing) = find_pace_in_path(path_var.as_deref(), std::env::consts::OS) {
                return SetupActionResult {
                    ok: true,
                    message: format!("pace CLI is already on PATH at {}", existing.display()),
                    status,
                };
            }
            return SetupActionResult {
                ok: false,
                message:
                    "Bundled pace CLI symlink is only available inside the macOS pace.app bundle."
                        .to_owned(),
                status,
            };
        };

        let candidates = macos_cli_candidate_dirs(home.as_deref());
        match install_bundled_cli_symlink_in_dirs(&sibling, &candidates) {
            Ok(target) => {
                let path_note = target.parent().map_or_else(String::new, |parent| {
                    if is_standard_shell_bin_dir(parent, path_var.as_deref(), std::env::consts::OS)
                    {
                        String::new()
                    } else {
                        format!(
                            " (add {} to PATH if `pace` is not found in new shells)",
                            parent.display()
                        )
                    }
                });
                SetupActionResult {
                    ok: true,
                    message: format!("Installed pace CLI at {}{path_note}", target.display()),
                    status: collect_setup_status(&app),
                }
            }
            Err(err) => SetupActionResult {
                ok: false,
                message: err,
                status: collect_setup_status(&app),
            },
        }
    })
    .await
    .map_err(|err| format!("CLI installation task failed: {err}"))
}

async fn collect_setup_status_blocking(app: tauri::AppHandle) -> Result<SetupStatus, String> {
    tauri::async_runtime::spawn_blocking(move || collect_setup_status(&app))
        .await
        .map_err(|err| format!("setup inspection task failed: {err}"))
}

#[tauri::command]
async fn connect_web_provider(
    app: tauri::AppHandle,
    provider: ProviderId,
) -> Result<SetupActionResult, String> {
    let label = provider.display_name();
    let open_app = app.clone();
    let outcome = tauri::async_runtime::spawn_blocking(move || {
        web_connectors::open_connector_window(&open_app, provider, true, false)
    })
    .await
    .map_err(|err| format!("web sign-in task failed: {err}"))?;
    let status = collect_setup_status_blocking(app).await?;
    Ok(match outcome {
        Ok(()) => SetupActionResult {
            ok: true,
            message: format!("Sign in to {label} in the opened window"),
            status,
        },
        Err(err) => SetupActionResult {
            ok: false,
            message: err,
            status,
        },
    })
}

#[tauri::command]
async fn refresh_web_provider(
    app: tauri::AppHandle,
    provider: ProviderId,
) -> Result<SetupActionResult, String> {
    let label = provider.display_name();
    let open_app = app.clone();
    let outcome = tauri::async_runtime::spawn_blocking(move || {
        web_connectors::open_connector_window(&open_app, provider, false, true)
    })
    .await
    .map_err(|err| format!("web refresh task failed: {err}"))?;
    let status = collect_setup_status_blocking(app).await?;
    Ok(match outcome {
        Ok(()) => {
            let still_syncing = status
                .web_connectors
                .iter()
                .find(|entry| entry.provider == provider)
                .is_some_and(|entry| entry.syncing);
            let message = if still_syncing {
                format!("Syncing {label} web usage…")
            } else {
                format!("Refreshed {label} web usage")
            };
            SetupActionResult {
                ok: true,
                message,
                status,
            }
        }
        Err(err) => SetupActionResult {
            ok: false,
            message: err,
            status,
        },
    })
}

#[tauri::command]
async fn disconnect_web_provider(
    app: tauri::AppHandle,
    provider: ProviderId,
) -> Result<SetupActionResult, String> {
    let label = provider.display_name();
    let outcome = web_connectors::disconnect_provider(&app, provider).await;
    let status = collect_setup_status_blocking(app).await?;
    Ok(match outcome {
        Ok(()) => SetupActionResult {
            ok: true,
            message: format!("Disconnected {label} and cleared its isolated session"),
            status,
        },
        Err(err) => SetupActionResult {
            ok: false,
            message: err,
            status,
        },
    })
}

fn open_url_command(url: &str, target_os: &str) -> Option<(&'static str, Vec<String>)> {
    if !is_allowed_release_url(url) {
        return None;
    }
    match target_os {
        "macos" => Some(("open", vec![url.to_owned()])),
        "windows" => Some((
            "rundll32.exe",
            vec!["url.dll,FileProtocolHandler".to_owned(), url.to_owned()],
        )),
        _ => Some(("xdg-open", vec![url.to_owned()])),
    }
}

fn open_release_url(url: &str) {
    if let Some((program, args)) = open_url_command(url, std::env::consts::OS) {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        if let Ok(mut child) = cmd.spawn() {
            thread::spawn(move || {
                let _ = child.wait();
            });
        }
    }
}

fn cgroup_is_pace_service(cgroup_contents: &str) -> bool {
    cgroup_contents.lines().any(|line| {
        line.split_once(':')
            .and_then(|(_, rest)| rest.split_once(':'))
            .is_some_and(|(_, path)| path.split('/').any(|seg| seg == "pace.service"))
    })
}

fn restart_for_update(app: &tauri::AppHandle) {
    if cfg!(target_os = "linux")
        && std::fs::read_to_string("/proc/self/cgroup")
            .is_ok_and(|contents| cgroup_is_pace_service(&contents))
    {
        let restarted = Command::new("systemctl")
            .args(["--user", "restart", "--no-block", "pace"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if restarted {
            return;
        }
    }
    app.request_restart();
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TrayUpdateEntry {
    id: &'static str,
    label: String,
    enabled: bool,
}

fn tray_update_entry(notice: Option<&UpdateNotice>, installing: bool) -> Option<TrayUpdateEntry> {
    let n = notice?;
    if n.restart_required {
        return Some(TrayUpdateEntry {
            id: "restart-update",
            label: "Restart pace to finish update".to_owned(),
            enabled: true,
        });
    }
    if n.in_app_update_ready {
        if installing {
            return Some(TrayUpdateEntry {
                id: "install-update",
                label: format!("Installing v{}…", n.latest_version),
                enabled: false,
            });
        }
        return Some(TrayUpdateEntry {
            id: "install-update",
            label: format!("Install v{} & Restart", n.latest_version),
            enabled: true,
        });
    }
    Some(TrayUpdateEntry {
        id: "update-info",
        label: format!("Update available: v{}", n.latest_version),
        enabled: true,
    })
}

fn build_tray_menu(
    app: &tauri::AppHandle,
    notice: Option<&UpdateNotice>,
    installing: bool,
) -> tauri::Result<Menu<tauri::Wry>> {
    let toggle_item = MenuItem::with_id(app, "toggle", "Toggle pace", true, None::<&str>)?;
    let refresh_item = MenuItem::with_id(app, "refresh", "Refresh now", true, None::<&str>)?;
    let setup_item = MenuItem::with_id(app, "setup", "Settings…", true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&toggle_item, &refresh_item, &setup_item])?;

    if let Some(entry) = tray_update_entry(notice, installing) {
        let item = MenuItem::with_id(app, entry.id, entry.label, entry.enabled, None::<&str>)?;
        menu.append(&item)?;
    }

    menu.append(&quit_item)?;
    Ok(menu)
}

fn rebuild_tray_menu(app: &tauri::AppHandle, notice: Option<&UpdateNotice>) {
    let installing = app.state::<UpdateInstallCoordinator>().is_in_flight();
    if let Some(tray) = app.tray_by_id("pace-tray")
        && let Ok(menu) = build_tray_menu(app, notice, installing)
    {
        let _ = tray.set_menu(Some(menu));
    }
}

const QUIT_FLUSH_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuitAction {
    ExitNow,
    FlushSettingsThenExit { timeout: Duration },
}

const fn resolve_quit_action(settings_window_open: bool) -> QuitAction {
    if settings_window_open {
        QuitAction::FlushSettingsThenExit {
            timeout: QUIT_FLUSH_TIMEOUT,
        }
    } else {
        QuitAction::ExitNow
    }
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "2026-12-27: Tauri command extractor requires owned AppHandle"
)]
#[tauri::command]
fn finish_app_quit(app: tauri::AppHandle) {
    app.exit(0);
}

fn handle_menu_event(app: &tauri::AppHandle, menu_id: &str) {
    match menu_id {
        "toggle" => toggle_popover(app),
        "refresh" => refresh_async(app),
        "setup" => {
            let handle = app.clone();
            drop(tauri::async_runtime::spawn(async move {
                if let Err(err) = open_settings_window_inner(&handle, Some("appearance")).await {
                    eprintln!("pace-desktop failed to open settings window: {err}");
                }
            }));
        }
        "update-info" => {
            if let Some(notice) = app.state::<UpdateState>().current() {
                open_release_url(&notice.release_url);
            }
        }
        "install-update" => {
            let handle = app.clone();
            drop(tauri::async_runtime::spawn(async move {
                if let Err(err) = run_in_app_update(&handle).await {
                    eprintln!("pace-desktop in-app update failed: {err}");
                }
            }));
        }
        "restart-update" => restart_for_update(app),
        "quit" => match resolve_quit_action(app.get_webview_window("settings").is_some()) {
            QuitAction::ExitNow => app.exit(0),
            QuitAction::FlushSettingsThenExit { timeout } => {
                if app
                    .emit_to("settings", "pace://quit-requested", ())
                    .is_err()
                {
                    app.exit(0);
                } else {
                    let fallback_app = app.clone();
                    thread::spawn(move || {
                        thread::sleep(timeout);
                        fallback_app.exit(0);
                    });
                }
            }
        },
        _ => {}
    }
}

fn should_check_remote(last_attempt: Option<Instant>, now: Instant, cooldown: Duration) -> bool {
    last_attempt.is_none_or(|t| now.saturating_duration_since(t) >= cooldown)
}

fn compute_update_notice_with<F, E>(
    last_remote: &mut Option<UpdateNotice>,
    check_remote: bool,
    linux_exe_deleted: bool,
    channel: &InstallChannel,
    in_app_eligible: E,
    remote_checker: F,
) -> (Option<UpdateNotice>, Option<UpdateCheckStatus>)
where
    F: FnOnce() -> UpdateCheckOutcome,
    E: FnOnce() -> bool,
{
    if linux_exe_deleted {
        let current = env!("CARGO_PKG_VERSION").to_owned();
        let release_url = REPO_RELEASES_URL.to_owned();
        let channel_hint = upgrade_guidance(channel, &release_url);
        return (
            Some(UpdateNotice {
                current_version: current.clone(),
                latest_version: last_remote
                    .as_ref()
                    .map_or(current, |n| n.latest_version.clone()),
                release_url,
                channel_hint,
                restart_required: true,
                in_app_update_ready: false,
            }),
            None,
        );
    }
    if check_remote {
        let outcome = remote_checker();
        if outcome.status == UpdateCheckStatus::Checked {
            *last_remote = outcome.notice.map(|mut n| {
                n.in_app_update_ready = in_app_eligible();
                n
            });
        }
        return (last_remote.clone(), Some(outcome.status));
    }
    (last_remote.clone(), None)
}

fn compute_update_notice<E>(
    last_remote: &mut Option<UpdateNotice>,
    check_remote: bool,
    in_app_eligible: E,
) -> (Option<UpdateNotice>, Option<UpdateCheckStatus>)
where
    E: FnOnce() -> bool,
{
    compute_update_notice_with(
        last_remote,
        check_remote,
        current_linux_exe_deleted(),
        &detect_current_install_channel(),
        in_app_eligible,
        || check_latest_release_cached_status(env!("CARGO_PKG_VERSION"), UPDATE_CHECK_TTL_SECS, 5),
    )
}

fn spawn_update_poller(app: tauri::AppHandle) {
    thread::spawn(move || {
        thread::sleep(UPDATE_INITIAL_DELAY);
        let mut last_remote_check: Option<Instant> = None;
        let mut remote_cooldown = Duration::from_secs(UPDATE_CHECK_TTL_SECS);

        loop {
            let check_remote =
                should_check_remote(last_remote_check, Instant::now(), remote_cooldown);
            let update_state = app.state::<UpdateState>();
            let remote_guard = check_remote.then(|| update_state.lock_remote_check());
            let (poll_seq, mut last_remote) = update_state.snapshot_for_poll();
            let (notice, check_status) =
                compute_update_notice(&mut last_remote, check_remote, || {
                    in_app_update_eligible(&app)
                });
            if let Some(status) = check_status {
                last_remote_check = Some(Instant::now());
                remote_cooldown = Duration::from_secs(match status {
                    UpdateCheckStatus::Checked | UpdateCheckStatus::Disabled => {
                        UPDATE_CHECK_TTL_SECS
                    }
                    UpdateCheckStatus::Failed => UPDATE_ERROR_BACKOFF_SECS,
                });
            }
            let update_remote = matches!(check_status, Some(UpdateCheckStatus::Checked));
            update_state.commit_and_publish(poll_seq, notice, last_remote, update_remote, |live| {
                let coordinator = app.state::<UpdateInstallCoordinator>();
                if !coordinator.is_in_flight() {
                    coordinator.set_message(None);
                    let state = coordinator.snapshot();
                    let _ = app.emit("pace://update-install", &state);
                }
                rebuild_tray_menu(&app, live);
                let _ = app.emit("pace://update", &live);
            });
            drop(remote_guard);
            thread::sleep(UPDATE_POLL_INTERVAL);
        }
    });
}

const fn should_accept_popover_blur(is_macos: bool, still_focused: bool) -> bool {
    !(is_macos && still_focused)
}

#[cfg(target_os = "macos")]
fn run_on_macos_main_thread<F>(app: &tauri::AppHandle, task: F)
where
    F: FnOnce(&tauri::AppHandle) + Send + 'static,
{
    if objc2::MainThreadMarker::new().is_some() {
        task(app);
    } else {
        let handle = app.clone();
        let _ = app.run_on_main_thread(move || task(&handle));
    }
}

#[cfg(target_os = "macos")]
fn find_macos_ns_window(
    win: &tauri::WebviewWindow,
) -> Option<objc2::rc::Retained<objc2_app_kit::NSWindow>> {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSWindow};

    let raw_ptr = win.ns_window().ok()?;
    let mtm = MainThreadMarker::new()?;
    let ns_app = NSApplication::sharedApplication(mtm);
    ns_app.windows().iter().find(|candidate| {
        std::ptr::from_ref::<NSWindow>(&**candidate).cast::<std::ffi::c_void>() == raw_ptr
    })
}

#[cfg(target_os = "macos")]
fn configure_macos_popover_window(win: &tauri::WebviewWindow) {
    use objc2_app_kit::{NSPopUpMenuWindowLevel, NSWindowCollectionBehavior};
    use objc2_foundation::NSProcessInfo;

    let Some(ns_window) = find_macos_ns_window(win) else {
        return;
    };
    let mut behavior = NSWindowCollectionBehavior::CanJoinAllSpaces
        | NSWindowCollectionBehavior::FullScreenAuxiliary
        | NSWindowCollectionBehavior::Transient
        | NSWindowCollectionBehavior::IgnoresCycle
        | NSWindowCollectionBehavior::FullScreenDisallowsTiling;
    if NSProcessInfo::processInfo()
        .operatingSystemVersion()
        .majorVersion
        >= 13
    {
        behavior |= NSWindowCollectionBehavior::CanJoinAllApplications;
    }
    ns_window.setCollectionBehavior(behavior);
    ns_window.setLevel(NSPopUpMenuWindowLevel);
    ns_window.setHidesOnDeactivate(false);
    ns_window.setCanHide(false);
}

#[cfg(not(target_os = "macos"))]
const fn configure_macos_popover_window(_win: &tauri::WebviewWindow) {}

#[cfg(target_os = "macos")]
fn present_popover_window(win: &tauri::WebviewWindow) {
    configure_macos_popover_window(win);
    if let Some(ns_window) = find_macos_ns_window(win) {
        // Order into the active Space (including fullscreen Spaces) before activating focus.
        ns_window.orderFrontRegardless();
    }
    let _ = win.show();
    let _ = win.set_focus();
}

#[cfg(not(target_os = "macos"))]
fn present_popover_window(win: &tauri::WebviewWindow) {
    let _ = win.show();
    let _ = win.set_focus();
}

fn present_popover_on_main_thread(app: &tauri::AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let debounce = app.state::<TrayDebounce>();
        debounce.begin_presentation();
        configure_macos_popover_window(&win);
        let height = debounce.last_requested_height();
        apply_popover_size_and_position(app, &win, height);
        present_popover_window(&win);
    }
}

const FOCUS_WARNING_EVENT: &str = "pace://focus-warning";

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
struct FocusWarningPayload {
    provider_id: ProviderId,
    account_label: Option<String>,
    window_kind: pace_core::WindowKind,
    pool_label: Option<String>,
    observation_id: Option<String>,
    used_percent: u8,
    used_ppm: Option<u32>,
    window_secs: Option<u64>,
    observed_at_unix_secs: Option<u64>,
    resets_at_unix_secs: Option<u64>,
    resets_in_secs: Option<u64>,
    pace_kind: &'static str,
}

const fn pace_kind_slug(pace: &PaceStatus) -> &'static str {
    match pace {
        PaceStatus::OnPace { .. } => "on_pace",
        PaceStatus::EarlyBurst => "early_burst",
        PaceStatus::BurningHot { .. } => "burning_hot",
        PaceStatus::Exhausted => "exhausted",
        PaceStatus::Unknown => "unknown",
    }
}

fn tray_bottleneck_for_focus(
    snapshot: &DashboardSnapshot,
    focus: ui_prefs::TrayFocus,
) -> Option<pace_core::BottleneckSummary> {
    let Some(pinned_id) = focus.pinned_provider() else {
        return snapshot.bottleneck.clone();
    };
    let matching: Vec<pace_core::ProviderSnapshot> = snapshot
        .providers
        .iter()
        .filter(|p| p.id == pinned_id)
        .cloned()
        .collect();
    pace_core::select_bottleneck_evaluated_at(
        snapshot.captured_at_unix_secs,
        pace_core::snapshot_ref_now(snapshot),
        &matching,
    )
}

fn focus_warning_for_snapshot(
    snapshot: &DashboardSnapshot,
    focus: ui_prefs::TrayFocus,
) -> Option<(FocusWarningPayload, pace_core::ObservedWarning)> {
    let b = tray_bottleneck_for_focus(snapshot, focus)?;
    if !matches!(
        b.pace,
        PaceStatus::BurningHot { .. } | PaceStatus::Exhausted
    ) {
        return None;
    }
    let warning = pace_core::extract_observed_warning_for_bottleneck(snapshot, &b)?;
    let payload = FocusWarningPayload {
        provider_id: b.provider_id,
        account_label: b.account_label.as_ref().map(|l| l.as_str().to_owned()),
        window_kind: b.window_kind,
        pool_label: b.pool_label.as_ref().map(|l| l.as_str().to_owned()),
        observation_id: Some(warning.observation_id.as_str().to_owned()),
        used_percent: b.used_percent,
        used_ppm: b.used_ppm,
        window_secs: b.window_secs,
        observed_at_unix_secs: b.observed_at_unix_secs,
        resets_at_unix_secs: b.resets_at_unix_secs,
        resets_in_secs: b.resets_in_secs,
        pace_kind: pace_kind_slug(&b.pace),
    };
    Some((payload, warning))
}

fn emit_focus_warning_if_active(app: &tauri::AppHandle) {
    let focus = app.state::<ui_prefs::UiPrefsManager>().tray_focus();
    if let Some(latest) = app.state::<ProbeCoordinator>().latest()
        && let Some((payload, warning)) = focus_warning_for_snapshot(&latest, focus)
    {
        pace_providers::record_local_warning(warning);
        let _ = app.emit_to("main", FOCUS_WARNING_EVENT, payload);
    }
}

fn show_popover(app: &tauri::AppHandle) {
    app.state::<StartupOnboardingState>().cancel_auto_open();
    emit_focus_warning_if_active(app);
    #[cfg(target_os = "macos")]
    {
        run_on_macos_main_thread(app, present_popover_on_main_thread);
    }
    #[cfg(not(target_os = "macos"))]
    {
        present_popover_on_main_thread(app);
    }
}

fn toggle_popover(app: &tauri::AppHandle) {
    app.state::<StartupOnboardingState>().cancel_auto_open();
    let debounce = app.state::<TrayDebounce>();
    if debounce.blurred_recently() {
        #[cfg(any(target_os = "macos", test))]
        debounce.discard_pending_click();
        return;
    }

    if let Some(win) = app.get_webview_window("main") {
        let visible = win.is_visible().unwrap_or(false);
        if visible {
            debounce.clear_active_presentation();
            let _ = win.hide();
        } else {
            show_popover(app);
        }
    }
}

fn sanitize_temp_user_label(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '-' || *ch == '_')
        .take(32)
        .collect();
    if cleaned.is_empty() {
        "local".to_owned()
    } else {
        cleaned
    }
}

fn ensure_restricted_temp_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};

        match std::fs::symlink_metadata(dir) {
            Ok(meta) => {
                if !meta.file_type().is_dir() || meta.file_type().is_symlink() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::AlreadyExists,
                        "temp fallback path is not a plain directory",
                    ));
                }
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
                let refreshed = std::fs::symlink_metadata(dir)?;
                if (refreshed.permissions().mode() & 0o077) != 0 {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "temp fallback directory permissions remain overly permissive",
                    ));
                }
                Ok(())
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                std::fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(dir)?;
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
                Ok(())
            }
            Err(err) => Err(err),
        }
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(dir)
    }
}

fn fallback_app_data_dir_with(
    data_dir: Option<&str>,
    cache_dir: Option<&str>,
    temp_root: &Path,
    user: Option<&str>,
    pid: u32,
) -> PathBuf {
    if let Some(data) = data_dir.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(data).join("pace");
    }
    if let Some(cache) = cache_dir.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(cache).join("pace");
    }
    let user_slug = user.map_or_else(|| "local".to_owned(), sanitize_temp_user_label);
    let primary = temp_root.join(format!("pace-{user_slug}"));
    if ensure_restricted_temp_dir(&primary).is_ok() {
        return primary;
    }
    let pid_fallback = temp_root.join(format!("pace-{user_slug}-{pid}"));
    let _ = ensure_restricted_temp_dir(&pid_fallback);
    pid_fallback
}

fn fallback_app_data_dir() -> PathBuf {
    let fs = RealFileSystem::from_env();
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .ok();
    fallback_app_data_dir_with(
        fs.data_dir().as_deref(),
        fs.cache_dir().as_deref(),
        &std::env::temp_dir(),
        user.as_deref(),
        std::process::id(),
    )
}

fn refresh_async(app: &tauri::AppHandle) {
    let app_handle = app.clone();
    drop(tauri::async_runtime::spawn_blocking(move || {
        if let Some(guard) = app_handle
            .state::<ProbeCoordinator>()
            .request_or_begin_probe_forced()
        {
            run_refresh_loop(&app_handle, guard);
        }
    }));
}

fn refresh_if_idle_async(app: &tauri::AppHandle) {
    let app_handle = app.clone();
    drop(tauri::async_runtime::spawn_blocking(move || {
        let coordinator = app_handle.state::<ProbeCoordinator>();
        if let Some(wake_retry) = app_handle.try_state::<wake_retry::WakeRetryCoordinator>()
            && wake_retry.should_defer_idle_refresh(coordinator.latest().as_ref())
        {
            return;
        }
        if coordinator.cached_if_fresh().is_none()
            && let Some(guard) = coordinator.try_begin_probe()
        {
            run_refresh_loop(&app_handle, guard);
        }
    }));
}

fn next_poller_wait_after_probe(
    app: &tauri::AppHandle,
    coordinator: &ProbeCoordinator,
    wake_retry: &wake_retry::WakeRetryCoordinator,
) -> Duration {
    if !wake_retry.is_retrying() {
        return POLL_INTERVAL;
    }
    match wake_retry.decide_poller_action_with(
        coordinator.latest().as_ref(),
        wake_retry::has_local_network_path,
    ) {
        wake_retry::WakePreProbeAction::DeferWithoutProbe(delay) => delay,
        wake_retry::WakePreProbeAction::ProbeNow => {
            if let Some(guard) = coordinator.try_begin_probe() {
                run_refresh_loop(app, guard);
            }
            POLL_INTERVAL
        }
    }
}

fn spawn_snapshot_poller(app: tauri::AppHandle) {
    drop(thread::spawn(move || {
        let coordinator = app.state::<ProbeCoordinator>();
        let wake_retry = app.state::<wake_retry::WakeRetryCoordinator>();
        if let Some(guard) = coordinator.try_begin_probe() {
            run_refresh_loop(&app, guard);
        }
        let mut wait_duration = next_poller_wait_after_probe(&app, &coordinator, &wake_retry);

        loop {
            wake_retry.wait_for_next_tick(wait_duration);

            match wake_retry.decide_poller_action_with(
                coordinator.latest().as_ref(),
                wake_retry::has_local_network_path,
            ) {
                wake_retry::WakePreProbeAction::DeferWithoutProbe(delay) => {
                    wait_duration = delay;
                }
                wake_retry::WakePreProbeAction::ProbeNow => {
                    if let Some(guard) = coordinator.try_begin_probe() {
                        run_refresh_loop(&app, guard);
                    }
                    wait_duration = next_poller_wait_after_probe(&app, &coordinator, &wake_retry);
                }
            }
        }
    }));
}

fn attach_main_window_events(app: &tauri::App) {
    if let Some(win) = app.get_webview_window("main") {
        let prefs_mgr = app.state::<ui_prefs::UiPrefsManager>();
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            let scheme = prefs_mgr.color_scheme();
            let _ = win.set_theme(color_scheme_to_tauri_theme(scheme));
        }
        let initial_appearance =
            prefs_mgr.set_runtime_state(to_ui_tray_color_mode(tray_color_mode(app.handle())));
        configure_macos_popover_window(&win);
        {
            let debounce = app.state::<TrayDebounce>();
            let _resize_guard = debounce.begin_programmatic_resize(None);
            apply_popover_size_constraints(&win, None);
        }
        let _ = app.emit("pace://ui-appearance", initial_appearance);
        let win_handle = win.clone();
        let app_handle = app.handle().clone();
        win.on_window_event(move |event| match event {
            WindowEvent::Focused(false) => {
                let still_focused = win_handle.is_focused().unwrap_or(false);
                if !should_accept_popover_blur(cfg!(target_os = "macos"), still_focused) {
                    return;
                }
                let debounce = app_handle.state::<TrayDebounce>();
                debounce.mark_blurred();
                debounce.clear_active_presentation();
                let _ = win_handle.hide();
            }
            WindowEvent::Resized(size) => {
                if size.height > 0 {
                    let scale = win_handle.scale_factor().unwrap_or(1.0);
                    if scale.is_finite() && scale > 0.0 {
                        let logical_h = f64::from(size.height) / scale;
                        let debounce = app_handle.state::<TrayDebounce>();
                        #[cfg(target_os = "macos")]
                        let in_live_resize = find_macos_ns_window(&win_handle)
                            .is_some_and(|ns_win| ns_win.inLiveResize());
                        #[cfg(not(target_os = "macos"))]
                        let in_live_resize = false;
                        let is_manual = debounce.classify_window_resize(logical_h, in_live_resize);
                        if is_manual && win_handle.is_visible().unwrap_or(false) {
                            debounce.set_requested_height(logical_h);
                            let _ =
                                app_handle.emit("pace://popover-manual-resize", logical_h.round());
                        }
                    }
                }
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                let height = app_handle.state::<TrayDebounce>().last_requested_height();
                apply_popover_size_and_position(&app_handle, &win_handle, height);
            }
            #[cfg(target_os = "macos")]
            WindowEvent::Moved(_) => {
                let debounce = app_handle.state::<TrayDebounce>();
                if debounce.macos_presentation() != MacosPresentation::Closed {
                    let (screens, _, _) = macos_screens_snapshot();
                    if debounce.macos_screens_changed_since_position(&screens) {
                        let height = debounce.last_requested_height();
                        apply_popover_size_and_position(&app_handle, &win_handle, height);
                    }
                }
            }
            WindowEvent::ThemeChanged(_) => {
                sync_tray_widgets(&app_handle);
            }
            _ => {}
        });
    }
}

fn handle_tray_icon_event(app_handle: &tauri::AppHandle, event: &TrayIconEvent) {
    let debounce = app_handle.state::<TrayDebounce>();
    #[cfg(target_os = "macos")]
    {
        match event {
            TrayIconEvent::Click { position, rect, .. }
            | TrayIconEvent::DoubleClick { position, rect, .. } => {
                if let Some(anchor) = capture_macos_tray_anchor(*rect, *position) {
                    debounce.record_macos_click_anchor(anchor);
                } else {
                    debounce.mark_tray_anchor();
                }
            }
            TrayIconEvent::Enter { position, rect, .. }
            | TrayIconEvent::Leave { position, rect, .. }
            | TrayIconEvent::Move { position, rect, .. } => {
                if let Some(anchor) = capture_macos_tray_anchor(*rect, *position) {
                    debounce.record_macos_hover_anchor(anchor);
                } else {
                    debounce.mark_tray_anchor();
                }
            }
            _ => debounce.mark_tray_anchor(),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        debounce.mark_tray_anchor();
        let is_click = matches!(
            event,
            TrayIconEvent::Click { .. } | TrayIconEvent::DoubleClick { .. }
        );
        if is_click || !debounce.is_popover_pinned() {
            tauri_plugin_positioner::on_tray_event(app_handle, event);
        }
    }
    if let TrayIconEvent::Click {
        button: MouseButton::Left,
        button_state: MouseButtonState::Up,
        ..
    } = event
    {
        toggle_popover(app_handle);
    }
}

/// Boots the Tauri v2 system tray and popover shell.
pub fn run() {
    let launched_from_autostart = std::env::args().any(|arg| arg == "--autostart");
    let mut updater_builder = tauri_plugin_updater::Builder::new();
    if let Some(pubkey) = resolve_updater_pubkey(option_env!("PACE_UPDATER_PUBKEY"), None) {
        updater_builder = updater_builder.pubkey(pubkey);
    }

    let builder = tauri::Builder::default()
        .manage(TrayDebounce::new())
        .manage(ProbeCoordinator::new())
        .manage(wake_retry::WakeRetryCoordinator::new())
        .manage(SpendCoordinator::new())
        .manage(StartupOnboardingState::new(launched_from_autostart))
        .manage(SettingsWindowState::new())
        .manage(UpdateState::new())
        .manage(UpdateInstallCoordinator::new())
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            Some(vec!["--autostart"]),
        ))
        .plugin(tauri_plugin_positioner::init())
        .plugin(updater_builder.build())
        .invoke_handler(tauri::generate_handler![
            get_dashboard_snapshot,
            is_probe_in_flight,
            get_spend_snapshot,
            hide_popover,
            resize_popover,
            manual_resize_popover,
            get_ui_appearance,
            update_ui_preferences,
            open_settings_window,
            close_settings_window,
            finish_app_quit,
            take_pending_settings_tab,
            get_update_notice,
            check_for_updates_now,
            get_update_install_state,
            install_in_app_update,
            get_setup_status,
            set_launch_at_login,
            install_macos_cli,
            connect_web_provider,
            refresh_web_provider,
            disconnect_web_provider
        ])
        .setup(move |app| {
            let app_data_dir = app
                .path()
                .app_data_dir()
                .unwrap_or_else(|_| fallback_app_data_dir());
            app.manage(ui_prefs::UiPrefsManager::load_or_default(&app_data_dir));
            app.manage(notifications::ResetNotificationManager::load_or_default(
                &app_data_dir,
            ));
            app.manage(web_connectors::WebConnectorManager::load_or_default(
                &app_data_dir,
            ));
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            attach_main_window_events(app);

            let menu = build_tray_menu(app.handle(), None, false)?;

            let tray_icon = tray_icon::build_tray_image(
                tray_icon::TrayMeterState::IDLE,
                tray_color_mode(app.handle()),
            );
            let tray_builder = TrayIconBuilder::with_id("pace-tray")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .tooltip("pace — probing local AI quotas")
                .icon_templated(tray_icon)
                .on_menu_event(|app, event| handle_menu_event(app, event.id.as_ref()))
                .on_tray_icon_event(|tray, event| {
                    handle_tray_icon_event(tray.app_handle(), &event);
                });

            let _tray = tray_builder.build(app)?;

            let seed = pace_providers::probe_local_instant();
            app.state::<ProbeCoordinator>().seed(seed);
            apply_tray_widgets_on_main_thread(app.handle());

            spawn_snapshot_poller(app.handle().clone());
            spawn_spend_poller(app.handle().clone());
            spawn_update_poller(app.handle().clone());
            web_connectors::spawn_web_connector_poller(app.handle().clone());

            Ok(())
        });

    if let Err(err) = builder.run(tauri::generate_context!()) {
        eprintln!("pace-desktop failed to run: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::{
        InstallChannel, LinuxAutostartBackend, MacosPresentation, MacosScreenGeometry,
        ProbeCoordinator, ProbeKind, ProbeStateSnapshot, SettingsWindowState,
        StartupOnboardingState, TrayDebounce, TrayUpdateEntry, UpdateCheckOutcome,
        UpdateCheckStatus, UpdateInstallCoordinator, UpdateInstallState, UpdateNotice, UpdateState,
        cgroup_is_pace_service, clamp_popover_height_for_work_area, clamp_rect_to_work_area,
        compute_update_notice_with, fallback_app_data_dir_with, format_manual_update_check_message,
        format_tray_text, format_tray_title, matches_updater_bundle_type, open_url_command,
        parse_systemctl_is_enabled_output, resolve_macos_presentation_frame,
        resolve_macos_tray_anchor, resolve_updater_pubkey, sanitize_settings_tab,
        select_linux_autostart_backend, should_accept_popover_blur, should_check_remote,
        tray_update_entry,
        ui_prefs::{MenuBarDisplay, TrayFocus},
    };
    use pace_core::{
        NonEmptyLabel, ProviderId, ProviderSnapshot, ProviderState, Ratio, SourceHealth,
        WindowDuration, WindowKind, build_dashboard, make_quota_window,
    };
    use std::time::{Duration, Instant};
    use tauri_plugin_updater::UpdaterExt as _;

    #[test]
    fn resolve_quit_action_waits_for_settings_window_only_when_open() {
        assert_eq!(
            super::resolve_quit_action(false),
            super::QuitAction::ExitNow
        );
        assert_eq!(
            super::resolve_quit_action(true),
            super::QuitAction::FlushSettingsThenExit {
                timeout: super::QUIT_FLUSH_TIMEOUT,
            }
        );
    }

    #[test]
    fn startup_onboarding_and_settings_tab_state_behave_cleanly() {
        let manual_idle = StartupOnboardingState::new(false);
        assert!(manual_idle.consume_auto_open(0, 0));
        assert!(!manual_idle.consume_auto_open(0, 0));

        let autostart_idle = StartupOnboardingState::new(true);
        assert!(!autostart_idle.consume_auto_open(0, 0));

        let manual_active = StartupOnboardingState::new(false);
        assert!(!manual_active.consume_auto_open(1, 0));
        assert!(!manual_active.consume_auto_open(0, 0));

        let manual_degraded = StartupOnboardingState::new(false);
        assert!(!manual_degraded.consume_auto_open(0, 1));

        let cancelled_before_probe = StartupOnboardingState::new(false);
        cancelled_before_probe.cancel_auto_open();
        assert!(!cancelled_before_probe.consume_auto_open(0, 0));

        assert_eq!(sanitize_settings_tab(None), "appearance");
        assert_eq!(sanitize_settings_tab(Some("unknown")), "appearance");
        assert_eq!(sanitize_settings_tab(Some(" motion ")), "appearance");
        assert_eq!(sanitize_settings_tab(Some("menubar")), "menubar");
        assert_eq!(sanitize_settings_tab(Some("providers")), "providers");
        assert_eq!(sanitize_settings_tab(Some("spend")), "spend");
        assert_eq!(sanitize_settings_tab(Some("general")), "general");

        // Verify SpendCoordinator force-queue semantics, Drop guard recovery, and serialized publish.
        let spend_coord = super::SpendCoordinator::new();
        assert!(spend_coord.latest(30).is_none());
        {
            let guard = spend_coord.begin_or_queue(30, false);
            assert!(matches!(guard, super::BeginSpend::Acquired(_)));
            assert!(matches!(
                spend_coord.begin_or_queue(30, true),
                super::BeginSpend::Wait {
                    window_days: 30,
                    target_seq: 1,
                    require_force: true
                }
            ));
            // Drop guard without finishing simulates unwind -> clears in_flight and pending queue.
        }
        let guard2 = spend_coord.begin_or_queue(30, false);
        assert!(matches!(guard2, super::BeginSpend::Acquired(_)));
        if let super::BeginSpend::Acquired(mut g) = guard2 {
            // Queue a forced refresh while the background scan is in flight.
            assert!(matches!(
                spend_coord.begin_or_queue(30, true),
                super::BeginSpend::Wait {
                    window_days: 30,
                    target_seq: 2,
                    require_force: true
                }
            ));
            let bg_snap = pace_core::build_spend_snapshot(1_765_000_000, 0, 30, &[]);
            let mut published = 0_u32;
            let follow_up = g.commit_and_check_followup(&bg_snap, |_, flags| {
                if flags.emit_spend {
                    published += 1;
                }
            });
            assert!(follow_up);
            assert_eq!(published, 1);

            let forced_snap = pace_core::build_spend_snapshot(1_765_000_010, 0, 30, &[]);
            let follow_up2 = g.commit_and_check_followup(&forced_snap, |_, flags| {
                if flags.emit_spend {
                    published += 1;
                }
            });
            assert!(!follow_up2);
            assert_eq!(published, 2);
        }
        let now_instant = std::time::Instant::now();
        assert!(
            spend_coord
                .cached_if_fresh_at(30, now_instant, "2025-12-06")
                .is_some()
        );
        assert!(
            spend_coord
                .cached_if_fresh_at(30, now_instant, "2025-12-07")
                .is_none()
        );
        assert!(
            spend_coord
                .cached_if_fresh_at(90, now_instant, "2025-12-06")
                .is_none()
        );

        let settings_state = SettingsWindowState::new();
        assert_eq!(settings_state.take_pending_tab(), None);
        settings_state.set_pending_tab("providers");
        assert_eq!(settings_state.take_pending_tab(), Some("providers"));
        assert_eq!(settings_state.take_pending_tab(), None);
        settings_state.set_pending_tab("general");
        settings_state.clear_pending_tab();
        assert_eq!(settings_state.take_pending_tab(), None);
    }

    #[test]
    fn linux_autostart_backend_prefers_systemd_when_unit_present_or_active() {
        assert_eq!(
            select_linux_autostart_backend(false, false),
            LinuxAutostartBackend::XdgAutostart
        );
        assert_eq!(
            select_linux_autostart_backend(true, false),
            LinuxAutostartBackend::SystemdUser
        );
        assert_eq!(
            select_linux_autostart_backend(false, true),
            LinuxAutostartBackend::SystemdUser
        );
        assert_eq!(parse_systemctl_is_enabled_output("enabled\n"), Some(true));
        assert_eq!(
            parse_systemctl_is_enabled_output("enabled-runtime\n"),
            Some(true)
        );
        assert_eq!(parse_systemctl_is_enabled_output("disabled\n"), Some(false));
        assert_eq!(parse_systemctl_is_enabled_output("static\n"), Some(false));
        assert_eq!(parse_systemctl_is_enabled_output(""), None);
    }

    #[test]
    fn tray_text_surfaces_degraded_count_alongside_bottleneck() {
        let win = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::new(0.20).unwrap_or(Ratio::ZERO),
            Some(Ratio::new(0.50).unwrap_or(Ratio::ZERO)),
            WindowDuration::ROLLING_5H,
            Some(1_765_000_000),
            None,
            None,
        );
        let snapshot = build_dashboard(
            1_765_000_000,
            vec![
                ProviderSnapshot {
                    id: ProviderId::ClaudePro,
                    display_name: NonEmptyLabel::fallback(),
                    short_code: NonEmptyLabel::new("Claude")
                        .unwrap_or_else(|_| NonEmptyLabel::fallback()),
                    account_label: None,
                    account_active: None,
                    source_health: SourceHealth::LiveLocal,
                    detected_path: None,
                    state: ProviderState::Active {
                        plan_label: NonEmptyLabel::fallback(),
                        windows: vec![win],
                        sparkline: vec![20],
                        allowance_history: Vec::new(),
                        top_attribution: None,
                    },
                    last_attempt: None,
                    reset_tokens: None,
                    quota_model: None,
                    credit_balances: Vec::new(),
                },
                ProviderSnapshot {
                    id: ProviderId::GrokUltra,
                    display_name: NonEmptyLabel::fallback(),
                    short_code: NonEmptyLabel::new("Grok")
                        .unwrap_or_else(|_| NonEmptyLabel::fallback()),
                    account_label: None,
                    account_active: None,
                    source_health: SourceHealth::ParseError,
                    detected_path: None,
                    state: ProviderState::Degraded {
                        reason: NonEmptyLabel::new("timeout")
                            .unwrap_or_else(|_| NonEmptyLabel::fallback()),
                    },
                    last_attempt: None,
                    reset_tokens: None,
                    quota_model: None,
                    credit_balances: Vec::new(),
                },
            ],
        );

        let (title, tooltip) = format_tray_text(&snapshot);
        assert_eq!(title, "Claude 20% · 2h30m !1");
        assert_eq!(tooltip, "Claude 5h: 20% (2h30m)\n! Grok degraded: timeout");
    }

    fn test_claude_5h_provider(
        now: u64,
        used: f64,
        elapsed: f64,
        reset_offset: u64,
    ) -> ProviderSnapshot {
        ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: NonEmptyLabel::fallback(),
            short_code: NonEmptyLabel::new("Claude").unwrap_or_else(|_| NonEmptyLabel::fallback()),
            account_label: None,
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::fallback(),
                windows: vec![make_quota_window(
                    WindowKind::Rolling5h,
                    None,
                    Ratio::new(used).unwrap_or(Ratio::ZERO),
                    Some(Ratio::new(elapsed).unwrap_or(Ratio::ZERO)),
                    WindowDuration::ROLLING_5H,
                    Some(now + reset_offset),
                    None,
                    None,
                )],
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

    #[test]
    fn tray_text_formats_known_resets_and_burning_hot_marker() {
        let now = 1_765_000_000;
        let snapshot = build_dashboard(now, vec![test_claude_5h_provider(now, 0.72, 0.40, 10_800)]);
        let (title, tooltip) = format_tray_text(&snapshot);
        assert_eq!(title, "Claude 72% · 3h00m !");
        assert_eq!(tooltip, "Claude 5h: 72% (3h00m)");
        assert_eq!(
            format_tray_title(&snapshot, MenuBarDisplay::IconOnly, TrayFocus::Auto),
            ""
        );
        assert_eq!(
            format_tray_title(&snapshot, MenuBarDisplay::Percent, TrayFocus::Auto),
            "72% !"
        );
        assert_eq!(
            format_tray_title(&snapshot, MenuBarDisplay::Full, TrayFocus::Auto),
            "Claude 72% · 3h00m !"
        );
        assert_eq!(
            format_tray_title(
                &snapshot,
                MenuBarDisplay::Percent,
                TrayFocus::Provider(ProviderId::ClaudePro)
            ),
            "72% !"
        );
        assert_eq!(
            format_tray_title(
                &snapshot,
                MenuBarDisplay::Full,
                TrayFocus::Provider(ProviderId::ChatGptPlus)
            ),
            "Codex"
        );
        assert_eq!(
            format_tray_title(
                &snapshot,
                MenuBarDisplay::Percent,
                TrayFocus::Provider(ProviderId::ChatGptPlus)
            ),
            ""
        );

        let mut with_degraded = snapshot;
        with_degraded.degraded_count = 2;
        assert_eq!(
            format_tray_title(&with_degraded, MenuBarDisplay::Percent, TrayFocus::Auto),
            "72% ! !2"
        );
        assert_eq!(
            format_tray_title(&with_degraded, MenuBarDisplay::Percent, TrayFocus::Overall),
            "72% ! !2"
        );
        with_degraded.bottleneck = None;
        assert_eq!(
            format_tray_title(&with_degraded, MenuBarDisplay::Percent, TrayFocus::Auto),
            "!2"
        );

        let healthy = build_dashboard(now, vec![test_claude_5h_provider(now, 0.25, 0.50, 9_000)]);
        assert_eq!(
            format_tray_title(&healthy, MenuBarDisplay::Percent, TrayFocus::Auto),
            "25%"
        );
    }

    #[test]
    fn tray_surfaces_stale_needs_attention_and_auth_expired_in_auto_and_pinned() {
        let now = 1_765_000_000;
        let mut stale_claude = test_claude_5h_provider(now, 0.20, 0.50, 9_000);
        stale_claude.source_health = SourceHealth::WebSession;
        stale_claude.last_attempt = Some(pace_core::RefreshAttempt {
            kind: pace_core::RefreshAttemptKind::NeedsAttention,
            attempted_at_unix_secs: now - 60,
            detail: NonEmptyLabel::new("Session expired").ok(),
            retry_after_unix_secs: None,
        });
        let snap = build_dashboard(now, vec![stale_claude]);
        let (title, tooltip) = format_tray_text(&snap);
        assert!(title.contains('~'), "{title}");
        assert!(tooltip.contains("[needs-attention]"), "{tooltip}");
        assert!(
            format_tray_title(
                &snap,
                MenuBarDisplay::Percent,
                TrayFocus::Provider(ProviderId::ClaudePro)
            )
            .contains('~')
        );

        let auth_failed = build_dashboard(
            now,
            vec![ProviderSnapshot {
                id: ProviderId::ClaudePro,
                display_name: NonEmptyLabel::new("Claude Pro")
                    .unwrap_or_else(|_| NonEmptyLabel::fallback()),
                short_code: NonEmptyLabel::new("Claude")
                    .unwrap_or_else(|_| NonEmptyLabel::fallback()),
                account_label: None,
                account_active: None,
                source_health: SourceHealth::DetectedNoApi,
                detected_path: Some("/h/.claude".to_owned()),
                state: ProviderState::Unconfigured {
                    hint: NonEmptyLabel::new("token expired")
                        .unwrap_or_else(|_| NonEmptyLabel::fallback()),
                },
                last_attempt: Some(pace_core::RefreshAttempt {
                    kind: pace_core::RefreshAttemptKind::AuthExpired,
                    attempted_at_unix_secs: now - 60,
                    detail: NonEmptyLabel::new("OAuth token expired").ok(),
                    retry_after_unix_secs: None,
                }),
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            }],
        );
        let (auto_title, auto_tip) = format_tray_text(&auth_failed);
        assert_eq!(auto_title, "! 1 attn");
        assert!(auto_tip.contains("! Claude: auth-expired"), "{auto_tip}");
        assert_eq!(
            format_tray_title(&auth_failed, MenuBarDisplay::Percent, TrayFocus::Auto),
            "~1"
        );
        assert_eq!(
            format_tray_title(
                &auth_failed,
                MenuBarDisplay::Full,
                TrayFocus::Provider(ProviderId::ClaudePro)
            ),
            "Claude ~"
        );
        assert_eq!(
            format_tray_title(
                &auth_failed,
                MenuBarDisplay::Percent,
                TrayFocus::Provider(ProviderId::ClaudePro)
            ),
            "~1"
        );
    }

    #[test]
    fn pinned_focus_ranks_windows_identically_to_select_bottleneck() {
        let now = 1_765_000_000;
        let weekly = make_quota_window(
            WindowKind::Weekly7d,
            None,
            Ratio::new(0.80).unwrap_or(Ratio::ZERO),
            Some(Ratio::new(0.50).unwrap_or(Ratio::ZERO)),
            WindowDuration::WEEKLY_7D,
            None,
            None,
            None,
        );
        let rolling = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::new(0.60).unwrap_or(Ratio::ZERO),
            Some(Ratio::new(0.20).unwrap_or(Ratio::ZERO)),
            WindowDuration::ROLLING_5H,
            None,
            None,
            None,
        );
        let claude = ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: NonEmptyLabel::fallback(),
            short_code: NonEmptyLabel::new("Claude").unwrap_or_else(|_| NonEmptyLabel::fallback()),
            account_label: None,
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::fallback(),
                windows: vec![weekly, rolling],
                sparkline: vec![80, 60],
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };
        let snapshot = build_dashboard(now, vec![claude]);
        assert_eq!(
            format_tray_title(
                &snapshot,
                MenuBarDisplay::Percent,
                TrayFocus::Provider(ProviderId::ClaudePro)
            ),
            format_tray_title(&snapshot, MenuBarDisplay::Percent, TrayFocus::Auto),
        );
        assert_eq!(
            format_tray_title(
                &snapshot,
                MenuBarDisplay::Full,
                TrayFocus::Provider(ProviderId::ClaudePro)
            ),
            format_tray_title(&snapshot, MenuBarDisplay::Full, TrayFocus::Auto),
        );
        assert_eq!(
            format_tray_title(
                &snapshot,
                MenuBarDisplay::Percent,
                TrayFocus::Provider(ProviderId::ClaudePro)
            ),
            "80% !"
        );
    }

    #[test]
    fn tray_text_omits_unknown_reset_and_question_mark_when_idle() {
        let win = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::ZERO,
            None,
            WindowDuration::ROLLING_5H,
            None,
            None,
            None,
        );
        let codex = ProviderSnapshot {
            id: ProviderId::ChatGptPlus,
            display_name: NonEmptyLabel::new("ChatGPT Plus").unwrap_or_else(|_| unreachable!()),
            short_code: NonEmptyLabel::new("Codex").unwrap_or_else(|_| unreachable!()),
            account_label: None,
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: Some("/Users/user/.codex".to_owned()),
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("CLI").unwrap_or_else(|_| unreachable!()),
                windows: vec![win],
                sparkline: vec![0, 0, 0],
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };
        let snapshot = build_dashboard(1_765_000_000, vec![codex]);
        let (title, tooltip) = format_tray_text(&snapshot);
        assert_eq!(title, "Codex 0%");
        assert!(!title.contains('?'));
        assert!(!title.contains('—'));
        assert_eq!(tooltip, "Codex 5h: 0%");
    }

    #[test]
    fn tray_text_handles_exhausted_and_degraded_without_reset() {
        let exhausted_win = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::ONE,
            None,
            WindowDuration::ROLLING_5H,
            None,
            None,
            None,
        );
        let codex_exhausted = ProviderSnapshot {
            id: ProviderId::ChatGptPlus,
            display_name: NonEmptyLabel::new("ChatGPT Plus").unwrap_or_else(|_| unreachable!()),
            short_code: NonEmptyLabel::new("Codex").unwrap_or_else(|_| unreachable!()),
            account_label: None,
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("CLI").unwrap_or_else(|_| unreachable!()),
                windows: vec![exhausted_win],
                sparkline: vec![100],
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };
        let exhausted_snap = build_dashboard(1_765_000_000, vec![codex_exhausted]);
        assert_eq!(format_tray_text(&exhausted_snap).0, "Codex 100% x");

        let idle_win = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::ZERO,
            None,
            WindowDuration::ROLLING_5H,
            None,
            None,
            None,
        );
        let codex_idle = ProviderSnapshot {
            id: ProviderId::ChatGptPlus,
            display_name: NonEmptyLabel::new("ChatGPT Plus").unwrap_or_else(|_| unreachable!()),
            short_code: NonEmptyLabel::new("Codex").unwrap_or_else(|_| unreachable!()),
            account_label: None,
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("CLI").unwrap_or_else(|_| unreachable!()),
                windows: vec![idle_win],
                sparkline: vec![0],
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };
        let grok_degraded = ProviderSnapshot {
            id: ProviderId::GrokUltra,
            display_name: NonEmptyLabel::new("Grok Ultra").unwrap_or_else(|_| unreachable!()),
            short_code: NonEmptyLabel::new("Grok").unwrap_or_else(|_| unreachable!()),
            account_label: None,
            account_active: None,
            source_health: SourceHealth::ParseError,
            detected_path: None,
            state: ProviderState::Degraded {
                reason: NonEmptyLabel::new("expired").unwrap_or_else(|_| unreachable!()),
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };
        let degraded_snap = build_dashboard(1_765_000_000, vec![codex_idle, grok_degraded]);
        assert_eq!(format_tray_text(&degraded_snap).0, "Codex 0% !1");
    }

    #[test]
    fn tray_debounce_tracks_anchor_and_blur() {
        let debounce = TrayDebounce::new();
        assert!(!debounce.has_tray_anchor());
        assert!(!debounce.blurred_recently());
        assert!((debounce.last_requested_height() - 460.0).abs() < f64::EPSILON);
        debounce.set_requested_height(520.0);
        assert!((debounce.last_requested_height() - 520.0).abs() < f64::EPSILON);
        debounce.set_requested_height(f64::NAN);
        debounce.set_requested_height(0.0);
        assert!((debounce.last_requested_height() - 520.0).abs() < f64::EPSILON);
        assert!(
            (clamp_popover_height_for_work_area(debounce.last_requested_height(), Some(360.0))
                - 328.0)
                .abs()
                < f64::EPSILON
        );
        debounce.mark_tray_anchor();
        assert!(debounce.has_tray_anchor());
        debounce.mark_blurred();
        assert!(debounce.blurred_recently());
    }

    #[test]
    fn probe_coordinator_drop_guard_resets_in_flight_on_early_drop_and_unwind() {
        let coordinator = ProbeCoordinator::new();
        {
            let guard = coordinator.try_begin_probe();
            assert!(guard.is_some());
            assert!(coordinator.try_begin_probe().is_none());
        }
        assert!(coordinator.try_begin_probe().is_some());

        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let guard = coordinator.try_begin_probe();
            assert!(guard.is_some());
            std::panic::resume_unwind(Box::new(()));
        }));
        assert!(unwound.is_err());
        assert!(coordinator.try_begin_probe().is_some());
    }

    #[test]
    fn probe_coordinator_unwind_clears_pending_refresh_and_stops_probing() {
        let coordinator = ProbeCoordinator::new();
        let initial = coordinator.probe_state();
        assert!(!initial.probing);

        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let guard = coordinator.try_begin_probe();
            assert!(guard.is_some());
            // Queue a follow-up refresh while the active probe is running.
            assert!(coordinator.request_or_begin_probe().is_none());
            assert!(coordinator.has_pending_refresh());
            std::panic::resume_unwind(Box::new(()));
        }));
        assert!(unwound.is_err());
        let after = coordinator.probe_state();
        assert!(!after.probing);
        assert!(!coordinator.has_pending_refresh());
        assert!(after.seq > initial.seq);
        assert!(coordinator.try_begin_probe().is_some());
    }

    #[test]
    fn probe_coordinator_coalesces_cold_start_waiter_and_caches_fresh_snapshot() {
        let coordinator = ProbeCoordinator::new();
        assert!(coordinator.cached_if_fresh().is_none());
        assert!(coordinator.latest().is_none());

        let guard = coordinator.try_begin_probe();
        assert!(guard.is_some());
        let Some(active_guard) = guard else {
            return;
        };

        std::thread::scope(|s| {
            let waiter =
                s.spawn(|| coordinator.wait_for_in_flight(std::time::Duration::from_secs(2)));
            std::thread::sleep(std::time::Duration::from_millis(25));
            let snap = build_dashboard(1_765_000_000, Vec::new());
            active_guard.finish(snap);
            let awaited = waiter.join().ok().flatten();
            assert_eq!(
                awaited.map(|d| d.captured_at_unix_secs),
                Some(1_765_000_000)
            );
        });

        assert_eq!(
            coordinator
                .cached_if_fresh()
                .map(|d| d.captured_at_unix_secs),
            Some(1_765_000_000)
        );
        assert_eq!(
            coordinator.latest().map(|d| d.captured_at_unix_secs),
            Some(1_765_000_000)
        );
    }

    #[test]
    fn open_url_command_validates_strict_allowlist_and_windows_launcher() {
        let valid = "https://github.com/mattpjohnston/pace/releases/tag/v1.2.0";
        assert_eq!(
            open_url_command(valid, "macos"),
            Some(("open", vec![valid.to_owned()]))
        );
        assert_eq!(
            open_url_command(valid, "linux"),
            Some(("xdg-open", vec![valid.to_owned()]))
        );
        assert_eq!(
            open_url_command(valid, "windows"),
            Some((
                "rundll32.exe",
                vec!["url.dll,FileProtocolHandler".to_owned(), valid.to_owned()]
            ))
        );
        for bad in [
            "http://github.com/mattpjohnston/pace/releases",
            "https://evil.example.com/pace",
            "https://github.com/mattpjohnston/pace/a b",
            "https://github.com/mattpjohnston/pace/releases&calc.exe",
            "https://github.com/mattpjohnston/pace/releases/tag/v1.2.0|calc.exe",
            "https://github.com/mattpjohnston/pace/releases/tag/v1.2.0^foo",
            "https://github.com/mattpjohnston/pace/releases/tag/v1.2.0%PATH%",
            "https://github.com/mattpjohnston/pace/releases/tag/v1.2.0\"",
            "https://github.com/mattpjohnston/pace/releases/tag/v1.2.0/../v1.0.0",
        ] {
            assert!(
                open_url_command(bad, "windows").is_none(),
                "expected Windows opener to reject `{bad}`"
            );
        }

        let state = UpdateState::new();
        assert!(state.current().is_none());
        let notice = UpdateNotice {
            current_version: "1.1.0".to_owned(),
            latest_version: "1.2.0".to_owned(),
            release_url: valid.to_owned(),
            channel_hint: "Run `pace update`".to_owned(),
            restart_required: false,
            in_app_update_ready: false,
        };
        assert!(state.commit_poll_result(0, Some(notice.clone()), Some(notice.clone()), true));
        assert!(!state.commit_poll_result(0, Some(notice.clone()), Some(notice.clone()), true));
        assert_eq!(state.current(), Some(notice));
        assert!(state.clear_all());
        assert!(state.current().is_none());
    }

    #[test]
    fn poller_schedule_notice_priority_and_cgroup_detection_work() {
        let now = Instant::now();
        let cooldown = Duration::from_secs(60);
        assert!(should_check_remote(None, now, cooldown));
        assert!(!should_check_remote(Some(now), now, cooldown));
        assert!(should_check_remote(
            Some(now),
            now + Duration::from_secs(60),
            cooldown
        ));

        let mut last_remote: Option<UpdateNotice> = None;
        let failed = compute_update_notice_with(
            &mut last_remote,
            true,
            false,
            &InstallChannel::StandaloneCli,
            || false,
            || UpdateCheckOutcome {
                notice: None,
                status: UpdateCheckStatus::Failed,
            },
        );
        assert_eq!(failed.1, Some(UpdateCheckStatus::Failed));
        assert!(failed.0.is_none());

        let remote_notice = UpdateNotice {
            current_version: "1.1.0".to_owned(),
            latest_version: "1.2.0".to_owned(),
            release_url: "https://github.com/mattpjohnston/pace/releases/tag/v1.2.0".to_owned(),
            channel_hint: "Download the latest .rpm from https://github.com/mattpjohnston/pace/releases/tag/v1.2.0 and run `sudo dnf install`".to_owned(),
            restart_required: false,
            in_app_update_ready: false,
        };
        let channel = InstallChannel::LinuxSystemPackage {
            manager: pace_providers::update::LinuxPkgManager::Rpm,
        };
        let succeeded = compute_update_notice_with(
            &mut last_remote,
            true,
            false,
            &channel,
            || false,
            || UpdateCheckOutcome {
                notice: Some(remote_notice),
                status: UpdateCheckStatus::Checked,
            },
        );
        assert_eq!(succeeded.1, Some(UpdateCheckStatus::Checked));
        assert_eq!(
            succeeded.0.as_ref().map(|n| n.latest_version.as_str()),
            Some("1.2.0")
        );
        assert_eq!(
            succeeded.0.as_ref().map(|n| n.in_app_update_ready),
            Some(false)
        );

        let deleted_notice = compute_update_notice_with(
            &mut last_remote,
            false,
            true,
            &channel,
            || true,
            || UpdateCheckOutcome {
                notice: None,
                status: UpdateCheckStatus::Checked,
            },
        );
        assert_eq!(deleted_notice.1, None);
        assert_eq!(
            deleted_notice.0.as_ref().map(|n| n.restart_required),
            Some(true)
        );
        assert_eq!(
            deleted_notice.0.as_ref().map(|n| n.in_app_update_ready),
            Some(false)
        );
        assert_eq!(
            deleted_notice.0.as_ref().map(|n| n.latest_version.as_str()),
            Some("1.2.0")
        );

        assert!(cgroup_is_pace_service(
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/pace.service\n"
        ));
        assert!(!cgroup_is_pace_service(
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-org.gnome.Terminal.scope\n"
        ));
        assert!(!cgroup_is_pace_service(
            "0::/user.slice/my-pace.service\n0::/user.slice/pace.service.bak\n"
        ));
    }

    #[test]
    fn compute_update_notice_preserves_on_failure_and_sets_in_app_flag_when_eligible() {
        let mut last_remote = Some(UpdateNotice {
            current_version: "1.1.0".to_owned(),
            latest_version: "1.2.0".to_owned(),
            release_url: "https://github.com/mattpjohnston/pace/releases/tag/v1.2.0".to_owned(),
            channel_hint: "Run `pace update`".to_owned(),
            restart_required: false,
            in_app_update_ready: false,
        });
        let eligibility_probes = std::cell::Cell::new(0_u32);
        let bump_probe = || {
            eligibility_probes.set(eligibility_probes.get() + 1);
            true
        };

        let cached_tick = compute_update_notice_with(
            &mut last_remote,
            false,
            false,
            &InstallChannel::WindowsDesktopBundle { msi: false },
            bump_probe,
            || UpdateCheckOutcome {
                notice: None,
                status: UpdateCheckStatus::Failed,
            },
        );
        assert_eq!(cached_tick.1, None);
        assert_eq!(eligibility_probes.get(), 0);

        let deleted_tick = compute_update_notice_with(
            &mut last_remote,
            true,
            true,
            &InstallChannel::WindowsDesktopBundle { msi: false },
            bump_probe,
            || UpdateCheckOutcome {
                notice: None,
                status: UpdateCheckStatus::Failed,
            },
        );
        assert_eq!(deleted_tick.1, None);
        assert_eq!(eligibility_probes.get(), 0);

        let transient_fail = compute_update_notice_with(
            &mut last_remote,
            true,
            false,
            &InstallChannel::WindowsDesktopBundle { msi: false },
            bump_probe,
            || UpdateCheckOutcome {
                notice: None,
                status: UpdateCheckStatus::Failed,
            },
        );
        assert_eq!(transient_fail.1, Some(UpdateCheckStatus::Failed));
        assert_eq!(eligibility_probes.get(), 0);
        assert_eq!(
            transient_fail.0.as_ref().map(|n| n.latest_version.as_str()),
            Some("1.2.0")
        );

        let eligible_update = compute_update_notice_with(
            &mut last_remote,
            true,
            false,
            &InstallChannel::WindowsDesktopBundle { msi: false },
            bump_probe,
            || UpdateCheckOutcome {
                notice: Some(UpdateNotice {
                    current_version: "1.1.0".to_owned(),
                    latest_version: "1.3.0".to_owned(),
                    release_url: "https://github.com/mattpjohnston/pace/releases/tag/v1.3.0"
                        .to_owned(),
                    channel_hint: "Download the latest NSIS installer".to_owned(),
                    restart_required: false,
                    in_app_update_ready: false,
                }),
                status: UpdateCheckStatus::Checked,
            },
        );
        assert_eq!(eligibility_probes.get(), 1);
        assert_eq!(
            eligible_update.0.as_ref().map(|n| n.in_app_update_ready),
            Some(true)
        );

        let now_current = compute_update_notice_with(
            &mut last_remote,
            true,
            false,
            &InstallChannel::WindowsDesktopBundle { msi: false },
            bump_probe,
            || UpdateCheckOutcome {
                notice: None,
                status: UpdateCheckStatus::Checked,
            },
        );
        assert_eq!(eligibility_probes.get(), 1);
        assert_eq!(now_current.1, Some(UpdateCheckStatus::Checked));
        assert!(now_current.0.is_none());
        assert!(last_remote.is_none());
    }

    #[test]
    fn update_install_coordinator_and_pubkey_resolution_work() {
        let coordinator = UpdateInstallCoordinator::new();
        assert_eq!(coordinator.snapshot(), UpdateInstallState::default());
        {
            let guard = coordinator.try_begin();
            assert!(guard.is_some());
            assert!(coordinator.is_in_flight());
            assert!(coordinator.try_begin().is_none());
        }
        assert!(!coordinator.is_in_flight());
        assert!(coordinator.try_begin().is_some());

        coordinator.set_message(Some("previous error".to_owned()));
        assert_eq!(
            coordinator.snapshot().message.as_deref(),
            Some("previous error")
        );
        if let Some(guard) = coordinator.try_begin() {
            assert!(coordinator.snapshot().message.is_none());
            guard.disarm();
        }
        assert!(coordinator.is_in_flight());

        let fresh = UpdateInstallCoordinator::new();
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let guard = fresh.try_begin();
            assert!(guard.is_some());
            std::panic::resume_unwind(Box::new(()));
        }));
        assert!(unwound.is_err());
        assert!(fresh.try_begin().is_some());

        let env_key = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDAxMjM0NTY3ODlBQkNERUYKUldRZjZMUkNHQTlpNTNtbFllY080SXpUNTFUR1Bwdld1Y05TQ2gxQ0JNMFFUYUxuNzNZN0dGTzMK";
        let cfg_key = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IEZFREMwOTg3NjU0MzIxMApSV1FmNkxSQ0dBOWk1M21sWWVjTzRJelQ1MVRHUHB2V3VjTlNDaDFDQk0wUVRhTG43M1k3R0ZPMwo=";
        assert_eq!(
            resolve_updater_pubkey(Some(env_key), Some(cfg_key)).as_deref(),
            Some(env_key)
        );
        assert_eq!(
            resolve_updater_pubkey(Some("   "), Some(cfg_key)).as_deref(),
            Some(cfg_key)
        );
        assert_eq!(
            resolve_updater_pubkey(None, Some(cfg_key)).as_deref(),
            Some(cfg_key)
        );
        assert!(resolve_updater_pubkey(Some(""), Some("")).is_none());
        assert!(
            resolve_updater_pubkey(
                None,
                Some("RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3")
            )
            .is_none()
        );
        assert!(resolve_updater_pubkey(None, Some("REPLACE_WITH_KEY_1234567890")).is_none());
    }

    #[test]
    fn matches_updater_bundle_type_gates_nsis_and_appimage_strictly() {
        use tauri::utils::config::BundleType;

        let win_nsis = InstallChannel::WindowsDesktopBundle { msi: false };
        assert!(matches_updater_bundle_type(
            &win_nsis,
            Some(&BundleType::Nsis)
        ));
        assert!(!matches_updater_bundle_type(
            &win_nsis,
            Some(&BundleType::Msi)
        ));
        assert!(!matches_updater_bundle_type(&win_nsis, None));

        assert!(matches_updater_bundle_type(
            &InstallChannel::LinuxAppImage,
            Some(&BundleType::AppImage)
        ));
        assert!(!matches_updater_bundle_type(
            &InstallChannel::LinuxAppImage,
            Some(&BundleType::Deb)
        ));
        assert!(!matches_updater_bundle_type(
            &InstallChannel::LinuxAppImage,
            Some(&BundleType::Rpm)
        ));
        assert!(!matches_updater_bundle_type(
            &InstallChannel::LinuxAppImage,
            None
        ));

        assert!(!matches_updater_bundle_type(
            &InstallChannel::WindowsDesktopBundle { msi: true },
            Some(&BundleType::Msi)
        ));
        assert!(matches_updater_bundle_type(
            &InstallChannel::MacOsAppBundle {
                homebrew_cask: false
            },
            Some(&BundleType::App)
        ));
        assert!(!matches_updater_bundle_type(
            &InstallChannel::MacOsAppBundle {
                homebrew_cask: true
            },
            Some(&BundleType::App)
        ));
    }

    #[test]
    fn tray_update_entry_prioritizes_restart_installing_install_and_info() {
        assert!(tray_update_entry(None, false).is_none());
        assert!(tray_update_entry(None, true).is_none());

        let base = UpdateNotice {
            current_version: "1.1.0".to_owned(),
            latest_version: "1.2.0".to_owned(),
            release_url: "https://github.com/mattpjohnston/pace/releases/tag/v1.2.0".to_owned(),
            channel_hint: "Download installer".to_owned(),
            restart_required: false,
            in_app_update_ready: false,
        };

        assert_eq!(
            tray_update_entry(Some(&base), false),
            Some(TrayUpdateEntry {
                id: "update-info",
                label: "Update available: v1.2.0".to_owned(),
                enabled: true,
            })
        );

        let in_app = UpdateNotice {
            in_app_update_ready: true,
            ..base.clone()
        };
        assert_eq!(
            tray_update_entry(Some(&in_app), false),
            Some(TrayUpdateEntry {
                id: "install-update",
                label: "Install v1.2.0 & Restart".to_owned(),
                enabled: true,
            })
        );
        assert_eq!(
            tray_update_entry(Some(&in_app), true),
            Some(TrayUpdateEntry {
                id: "install-update",
                label: "Installing v1.2.0…".to_owned(),
                enabled: false,
            })
        );

        let restart = UpdateNotice {
            restart_required: true,
            in_app_update_ready: true,
            ..base
        };
        assert_eq!(
            tray_update_entry(Some(&restart), true),
            Some(TrayUpdateEntry {
                id: "restart-update",
                label: "Restart pace to finish update".to_owned(),
                enabled: true,
            })
        );
    }

    struct TempDirGuard(std::path::PathBuf);

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn find_working_python() -> Option<&'static str> {
        ["python3", "python"].into_iter().find(|bin| {
            std::process::Command::new(bin)
                .args(["-B", "-c", "import sys"])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        })
    }

    #[test]
    fn render_tap_latest_json_roundtrips_into_tauri_remote_release()
    -> Result<(), Box<dyn std::error::Error>> {
        let Some(python) = find_working_python() else {
            return Err("expected working python interpreter in PATH".into());
        };
        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let script = manifest_dir.join("../../packaging/homebrew/render-tap.py");

        let tauri_conf_raw = std::fs::read_to_string(manifest_dir.join("tauri.conf.json"))?;
        let tauri_conf: serde_json::Value = serde_json::from_str(&tauri_conf_raw)?;
        assert_eq!(
            tauri_conf
                .pointer("/plugins/updater/requireSignedVersion")
                .and_then(serde_json::Value::as_bool),
            Some(true)
        );

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let scratch = std::env::temp_dir().join(format!(
            "pace-desktop-render-tap-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&scratch)?;
        let _cleanup = TempDirGuard(scratch.clone());

        let checksums = scratch.join("SHA256SUMS.txt");
        std::fs::write(
            &checksums,
            format!("{}  pace_1.2.0_amd64.AppImage\n", "a".repeat(64)),
        )?;
        let assets = scratch.join("assets");
        std::fs::create_dir_all(&assets)?;
        std::fs::write(assets.join("pace_1.2.0_amd64.AppImage"), b"appimage")?;
        std::fs::write(
            assets.join("pace_1.2.0_amd64.AppImage.sig"),
            "appimage-sig\n",
        )?;
        std::fs::write(assets.join("pace_1.2.0_x64-setup.exe"), b"nsis")?;
        std::fs::write(assets.join("pace_1.2.0_x64-setup.exe.sig"), "nsis-sig\n")?;

        let latest_json_path = scratch.join("latest.json");
        let overlay_path = scratch.join("updater.overlay.json");
        let pubkey = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDAxMjM0NTY3ODlBQkNERUYKUldRZjZMUkNHQTlpNTNtbFllY080SXpUNTFUR1Bwdld1Y05TQ2gxQ0JNMFFUYUxuNzNZN0dGTzMK";

        let status = std::process::Command::new(python)
            .arg("-B")
            .arg(&script)
            .args(["--version", "1.2.0", "--tag", "v1.2.0"])
            .arg("--checksums")
            .arg(&checksums)
            .arg("--assets-dir")
            .arg(&assets)
            .arg("--updater-manifest-out")
            .arg(&latest_json_path)
            .args(["--pub-date", "2026-12-11T00:00:00Z"])
            .arg("--emit-updater-config-out")
            .arg(&overlay_path)
            .env("PACE_UPDATER_PUBKEY", format!("  {pubkey}\n"))
            .status()?;
        assert!(status.success());

        let overlay_raw = std::fs::read_to_string(&overlay_path)?;
        let overlay: serde_json::Value = serde_json::from_str(&overlay_raw)?;
        assert_eq!(
            overlay
                .pointer("/bundle/createUpdaterArtifacts")
                .and_then(serde_json::Value::as_bool),
            Some(true)
        );
        assert_eq!(
            overlay
                .pointer("/plugins/updater/pubkey")
                .and_then(serde_json::Value::as_str),
            Some(pubkey)
        );

        let latest_raw = std::fs::read_to_string(&latest_json_path)?;
        let release: tauri_plugin_updater::RemoteRelease = serde_json::from_str(&latest_raw)?;
        assert_eq!(release.version.to_string(), "1.2.0");
        assert!(release.download_url("linux-x86_64-appimage").is_ok());
        assert_eq!(
            release.signature("linux-x86_64-appimage").ok(),
            Some(&"appimage-sig".to_owned())
        );
        assert!(release.download_url("windows-x86_64-nsis").is_ok());
        assert_eq!(
            release.signature("windows-x86_64-nsis").ok(),
            Some(&"nsis-sig".to_owned())
        );
        assert!(release.download_url("windows-x86_64-msi").is_err());
        assert!(release.download_url("windows-x86_64").is_err());

        Ok(())
    }

    #[test]
    fn update_state_clear_all_prevents_poller_resurrection() {
        let state = UpdateState::new();
        let notice = UpdateNotice {
            current_version: "1.1.0".to_owned(),
            latest_version: "1.2.0".to_owned(),
            release_url: "https://github.com/mattpjohnston/pace/releases/tag/v1.2.0".to_owned(),
            channel_hint: "Signed update ready".to_owned(),
            restart_required: false,
            in_app_update_ready: true,
        };

        let (gen0, mut remote0) = state.snapshot_for_poll();
        assert!(remote0.is_none());
        let (first_notice, check_status) = compute_update_notice_with(
            &mut remote0,
            true,
            false,
            &InstallChannel::LinuxAppImage,
            || true,
            || UpdateCheckOutcome {
                notice: Some(notice.clone()),
                status: UpdateCheckStatus::Checked,
            },
        );
        assert_eq!(check_status, Some(UpdateCheckStatus::Checked));
        assert!(state.commit_poll_result(gen0, first_notice, remote0, true));
        assert_eq!(state.current(), Some(notice.clone()));

        let (stale_gen, mut racing_remote) = state.snapshot_for_poll();
        assert!(state.clear_all());
        assert!(state.current().is_none());

        // A stale poll taken before `clear_all()` must never resurrect the notice.
        let (stale_notice, _) = compute_update_notice_with(
            &mut racing_remote,
            false,
            false,
            &InstallChannel::LinuxAppImage,
            || true,
            || UpdateCheckOutcome {
                notice: Some(notice.clone()),
                status: UpdateCheckStatus::Checked,
            },
        );
        assert!(!state.commit_poll_result(stale_gen, stale_notice, racing_remote, false));
        assert!(state.current().is_none());

        // Even a stale remote check finished after `clear_all()` must not resurrect it.
        assert!(!state.commit_poll_result(
            stale_gen,
            Some(notice.clone()),
            Some(notice.clone()),
            true
        ));
        assert!(state.current().is_none());

        // Subsequent cached ticks read `last_remote == None` and keep state cleared.
        let (gen_after, mut remote_after) = state.snapshot_for_poll();
        assert!(remote_after.is_none());
        let (next_notice, next_checked) = compute_update_notice_with(
            &mut remote_after,
            false,
            false,
            &InstallChannel::LinuxAppImage,
            || true,
            || UpdateCheckOutcome {
                notice: None,
                status: UpdateCheckStatus::Failed,
            },
        );
        assert_eq!(next_checked, None);
        assert!(next_notice.is_none());
        assert!(!state.commit_poll_result(gen_after, next_notice, remote_after, false));
        assert!(state.current().is_none());
    }

    #[test]
    fn manual_update_check_beats_older_background_poll_and_formats_distinct_statuses() {
        let state = UpdateState::new();
        let notice = UpdateNotice {
            current_version: "1.1.0".to_owned(),
            latest_version: "1.2.0".to_owned(),
            release_url: "https://github.com/mattpjohnston/pace/releases/tag/v1.2.0".to_owned(),
            channel_hint: "Signed update ready".to_owned(),
            restart_required: false,
            in_app_update_ready: true,
        };

        // Background poll starts with None, manual check succeeds with v1.2.0,
        // then background poll fails (or finishes later) and MUST NOT erase the manual notice.
        let (bg_seq, mut bg_remote) = state.snapshot_for_poll();
        let (manual_seq, mut manual_remote) = state.snapshot_for_poll();
        let (manual_notice, manual_status) = compute_update_notice_with(
            &mut manual_remote,
            true,
            false,
            &InstallChannel::LinuxAppImage,
            || true,
            || UpdateCheckOutcome {
                notice: Some(notice.clone()),
                status: UpdateCheckStatus::Checked,
            },
        );
        assert_eq!(manual_status, Some(UpdateCheckStatus::Checked));
        assert!(state.commit_poll_result(manual_seq, manual_notice, manual_remote, true));
        assert_eq!(state.current(), Some(notice.clone()));

        let (bg_notice, bg_status) = compute_update_notice_with(
            &mut bg_remote,
            true,
            false,
            &InstallChannel::LinuxAppImage,
            || true,
            || UpdateCheckOutcome {
                notice: None,
                status: UpdateCheckStatus::Failed,
            },
        );
        assert_eq!(bg_status, Some(UpdateCheckStatus::Failed));
        assert!(!state.commit_poll_result(bg_seq, bg_notice, bg_remote, false));
        assert_eq!(state.current(), Some(notice.clone()));

        // Even if the older background poll had succeeded with None, its lower seq cannot erase manual.
        assert!(!state.commit_poll_result(bg_seq, None, None, true));
        assert_eq!(state.current(), Some(notice.clone()));

        // Manual check message formatting distinguishes failed, disabled, up-to-date, and update available.
        assert!(
            format_manual_update_check_message(Some(&notice), Some(UpdateCheckStatus::Failed))
                .contains("Unable to check")
        );
        assert!(
            format_manual_update_check_message(Some(&notice), Some(UpdateCheckStatus::Disabled))
                .contains("disabled")
        );
        assert!(
            format_manual_update_check_message(None, Some(UpdateCheckStatus::Disabled))
                .contains("disabled")
        );
        assert!(
            format_manual_update_check_message(Some(&notice), Some(UpdateCheckStatus::Checked))
                .contains("Update available: v1.1.0 → v1.2.0")
        );
        assert!(
            format_manual_update_check_message(None, Some(UpdateCheckStatus::Checked))
                .contains("Up to date")
        );

        // Serialized commit_and_publish + clear_all_and_publish always publish live committed state.
        let mut published = Vec::new();
        assert!(state.clear_all_and_publish(|live| published.push(live.cloned())));
        assert_eq!(published, vec![None]);
        let (seq_a, _) = state.snapshot_for_poll();
        let (seq_b, _) = state.snapshot_for_poll();
        assert!(state.commit_and_publish(
            seq_b,
            Some(notice.clone()),
            Some(notice.clone()),
            true,
            |live| {
                published.push(live.cloned());
            }
        ));
        assert!(!state.commit_and_publish(seq_a, None, None, true, |live| {
            published.push(live.cloned());
        }));
        assert_eq!(published, vec![None, Some(notice)]);
    }

    fn build_mock_updater_for_test(
        pubkey: &str,
        target: &str,
    ) -> Result<tauri_plugin_updater::Updater, Box<dyn std::error::Error>> {
        let mut ctx = tauri::test::mock_context(tauri::test::noop_assets());
        ctx.config_mut().plugins.0.insert(
            "updater".to_owned(),
            serde_json::json!({
                "pubkey": pubkey,
                "requireSignedVersion": true,
                "endpoints": ["https://example.invalid/latest.json"]
            }),
        );
        let app = tauri::test::mock_builder()
            .plugin(tauri_plugin_updater::Builder::new().build())
            .build(ctx)?;
        Ok(app.updater_builder().target(target).build()?)
    }

    #[test]
    fn render_tap_latest_json_verifies_minisign_and_signed_version_offline()
    -> Result<(), Box<dyn std::error::Error>> {
        const PUB: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IEE0OUVGNDc0NkZBNkU2RDcKUldUWDVxWnZkUFNlcERHV2cyYno4bjZBclFuQk13Z1FLMWdlVm9zb3JjYkx6Y3VuRCtLSitjWWU=";
        const SIG: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZSBmcm9tIHRhdXJpIHNlY3JldCBrZXkKUlVUWDVxWnZkUFNlcFBGMnpzanZQL0wvVFF0QkxSbldSdmFxKzRvbUsxVUV1Z3RRcC9VU3JHaUkxdjc2MnNEeTNpZDNhb3I3YlJDOUVUeWVvdDZsTUhIcldvWjVoalVNMVFjPQp0cnVzdGVkIGNvbW1lbnQ6IHRpbWVzdGFtcDoxNzkxNjQ5MDUxCWZpbGU6cGF5bG9hZAl2ZXJzaW9uOjIuMC4wCkREcTJDTE9FbDVjUW1DMmVKUkhsblpQVlZpT1pzdTFDanBQS1FvZWk0QS9YQmZrRHFHTzBCK1FNcmNySGdFUTVxVjNtbmU3NXRkRldoSnBxVVhoOUFBPT0=";
        const UPUB: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXkgRTc2MjBGMTg0MkI0RTgxRgpSV1FmNkxSQ0dBOWk1M21sWWVjTzRJelQ1MVRHUHB2V3VjTlNDaDFDQk0wUVRhTG43M1k3R0ZPMw==";
        const USIG: &str = "dW50cnVzdGVkIGNvbW1lbnQ6IHNpZ25hdHVyZSBmcm9tIG1pbmlzaWduIHNlY3JldCBrZXkKUlVRZjZMUkNHQTlpNTU5cjNnN1YxcU55SkRBcEdpcDhNZnFjYWRJZ1Q5Q3VoVjNFTWhIb04xbUdUa1VpZEYvejdTcmxRZ1hkeThvZmpiN2JOSkp5bERPb2NyQ284S0x6WndvPQp0cnVzdGVkIGNvbW1lbnQ6IHRpbWVzdGFtcDoxNjMzNzAwODM1CWZpbGU6dGVzdAlwcmVoYXNoZWQKd0xNRGp5OUZMQXV4WjNxNE5sRXZrZ3R5aHJyMGd0VHU2S0M0S0JKZElUYmJPZUFpMXpCSVlvMHY0aVRndDhqSnBJaWRSSm5wOTRBQlFrSkFnQW9vQlE9PQ==";

        let Some(python) = find_working_python() else {
            return Err("expected working python interpreter in PATH".into());
        };
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../packaging/homebrew/render-tap.py");

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let scratch = std::env::temp_dir().join(format!(
            "pace-desktop-verify-latest-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&scratch)?;
        let _cleanup = TempDirGuard(scratch.clone());

        let checksums = scratch.join("SHA256SUMS.txt");
        std::fs::write(
            &checksums,
            format!("{}  pace_2.0.0_amd64.AppImage\n", "a".repeat(64)),
        )?;
        let assets = scratch.join("assets");
        std::fs::create_dir_all(&assets)?;
        std::fs::write(assets.join("pace_2.0.0_amd64.AppImage"), b"test")?;
        std::fs::write(
            assets.join("pace_2.0.0_amd64.AppImage.sig"),
            format!("{SIG}\n"),
        )?;
        std::fs::write(assets.join("pace_2.0.0_x64-setup.exe"), b"test")?;
        std::fs::write(
            assets.join("pace_2.0.0_x64-setup.exe.sig"),
            format!("{SIG}\n"),
        )?;

        let latest_json_path = scratch.join("latest.json");
        let overlay_path = scratch.join("updater.overlay.json");
        let status = std::process::Command::new(python)
            .arg("-B")
            .arg(&script)
            .args(["--version", "2.0.0", "--tag", "v2.0.0"])
            .arg("--checksums")
            .arg(&checksums)
            .arg("--assets-dir")
            .arg(&assets)
            .arg("--updater-manifest-out")
            .arg(&latest_json_path)
            .args(["--pub-date", "2026-12-11T00:00:00Z"])
            .arg("--emit-updater-config-out")
            .arg(&overlay_path)
            .env("PACE_UPDATER_PUBKEY", PUB)
            .status()?;
        assert!(status.success());

        let mut latest_json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&latest_json_path)?)?;
        let updater = build_mock_updater_for_test(PUB, "linux-x86_64-appimage")?;
        let Some(update) = updater.restore_update(latest_json.clone())? else {
            return Err("expected update for v2.0.0".into());
        };
        assert!(update.verify(b"test").is_ok());
        assert!(update.verify(b"tampered").is_err());

        latest_json["version"] = serde_json::json!("2.1.0");
        let Some(mismatched_update) = updater.restore_update(latest_json)? else {
            return Err("expected update object for v2.1.0 mismatch check".into());
        };
        assert!(mismatched_update.verify(b"test").is_err());

        let unversioned_updater = build_mock_updater_for_test(UPUB, "linux-x86_64-appimage")?;
        let unversioned_manifest = serde_json::json!({
            "version": "2.0.0",
            "platforms": {
                "linux-x86_64-appimage": {
                    "url": "https://example.invalid/pace_2.0.0_amd64.AppImage",
                    "signature": USIG
                }
            }
        });
        let Some(unversioned_update) = unversioned_updater.restore_update(unversioned_manifest)?
        else {
            return Err("expected update object for unversioned rejection check".into());
        };
        assert!(unversioned_update.verify(b"test").is_err());

        Ok(())
    }

    #[test]
    fn probe_coordinator_queues_pending_refresh_and_skips_pre_force_snapshot() {
        let coordinator = ProbeCoordinator::new();
        assert_eq!(coordinator.generation(), 0);

        let Some(guard) = coordinator.try_begin_probe() else {
            return;
        };
        assert!(coordinator.request_or_begin_probe().is_none());
        guard.finish(build_dashboard(1_765_000_001, Vec::new()));
        assert_eq!(coordinator.generation(), 1);

        let Some(pending) = coordinator.take_pending_probe() else {
            return;
        };
        assert!(coordinator.take_pending_probe().is_none());
        pending.finish(build_dashboard(1_765_000_002, Vec::new()));
        assert_eq!(coordinator.generation(), 2);

        let Some(active) = coordinator.try_begin_probe() else {
            return;
        };
        std::thread::scope(|s| {
            let waiter = s.spawn(|| {
                coordinator.wait_for_fresh_snapshot(2, std::time::Duration::from_secs(2))
            });
            std::thread::sleep(std::time::Duration::from_millis(20));
            active.finish(build_dashboard(1_765_000_003, Vec::new()));
            let fresh_snap = waiter.join().ok().flatten();
            assert_eq!(
                fresh_snap.map(|d| d.captured_at_unix_secs),
                Some(1_765_000_003)
            );
        });
        assert_eq!(coordinator.generation(), 3);

        // Dropped (aborted) probe does not increment generation or satisfy force waiter.
        let Some(aborted) = coordinator.try_begin_probe() else {
            return;
        };
        drop(aborted);
        assert_eq!(coordinator.generation(), 3);
        assert!(
            coordinator
                .wait_for_fresh_snapshot(3, std::time::Duration::from_millis(20))
                .is_none()
        );
    }

    fn assert_frame_close(actual: (f64, f64, f64, f64), expected: (f64, f64, f64, f64)) {
        assert!((actual.0 - expected.0).abs() < 1e-6);
        assert!((actual.1 - expected.1).abs() < 1e-6);
        assert!((actual.2 - expected.2).abs() < 1e-6);
        assert!((actual.3 - expected.3).abs() < 1e-6);
    }

    #[test]
    fn macos_popover_geometry_handles_mixed_dpi_negative_and_stacked_displays()
    -> Result<(), Box<dyn std::error::Error>> {
        let primary_2x =
            make_macos_screen(1, (0.0, 0.0, 1440.0, 900.0), (0.0, 0.0, 1440.0, 863.0), 2.0);
        let right_1x = make_macos_screen(
            2,
            (1440.0, 180.0, 1280.0, 720.0),
            (1440.0, 180.0, 1280.0, 696.0),
            1.0,
        );
        let screens_2x_1x = [primary_2x, right_1x];
        let anchor_2x_to_1x = resolve_macos_tray_anchor(
            &screens_2x_1x,
            primary_2x.frame_h,
            (2560.0, 0.0),
            (60.0, 24.0),
            (2590.0, 12.0),
            Some((2590.0, 888.0)),
        )
        .ok_or("expected 2x->1x anchor")?;
        assert_eq!(anchor_2x_to_1x.display_id, 2);
        assert_frame_close(
            resolve_macos_presentation_frame(
                MacosPresentation::Anchored(anchor_2x_to_1x),
                &screens_2x_1x,
                Some(1),
                376.0,
                460.0,
            )
            .ok_or("expected 2x->1x frame")?,
            (2344.0, 416.0, 376.0, 460.0),
        );

        // 1x primary + 2x left secondary with negative X (-1440..0, 180..1080).
        let primary_1x = make_macos_screen(
            10,
            (0.0, 0.0, 1920.0, 1080.0),
            (0.0, 0.0, 1920.0, 1056.0),
            1.0,
        );
        let left_2x = make_macos_screen(
            11,
            (-1440.0, 180.0, 1440.0, 900.0),
            (-1440.0, 180.0, 1440.0, 863.0),
            2.0,
        );
        let screens_1x_2x = [primary_1x, left_2x];
        let anchor_1x_to_2x = resolve_macos_tray_anchor(
            &screens_1x_2x,
            primary_1x.frame_h,
            (-400.0, 0.0),
            (120.0, 74.0),
            (-340.0, 40.0),
            Some((-170.0, 1060.0)),
        )
        .ok_or("expected 1x->2x anchor")?;
        assert_eq!(anchor_1x_to_2x.display_id, 11);
        assert_frame_close(
            resolve_macos_presentation_frame(
                MacosPresentation::Anchored(anchor_1x_to_2x),
                &screens_1x_2x,
                Some(10),
                376.0,
                460.0,
            )
            .ok_or("expected 1x->2x frame")?,
            (-376.0, 583.0, 376.0, 460.0),
        );

        // Delayed dispatch on mixed-DPI side-by-side displays (both 24pt menu bars):
        // primary 2x click at phys (2500, 0, 120, 48) with live mouse moved onto right 1x (2560, 876)
        // must still select primary 2x by captured geometry before live cursor proximity.
        let primary_2x_24 = make_macos_screen(
            30,
            (0.0, 0.0, 1440.0, 900.0),
            (0.0, 0.0, 1440.0, 876.0),
            2.0,
        );
        let right_1x_24 = make_macos_screen(
            31,
            (1440.0, 180.0, 1280.0, 720.0),
            (1440.0, 180.0, 1280.0, 696.0),
            1.0,
        );
        let delayed_anchor = resolve_macos_tray_anchor(
            &[primary_2x_24, right_1x_24],
            primary_2x_24.frame_h,
            (2500.0, 0.0),
            (120.0, 48.0),
            (2560.0, 24.0),
            Some((2560.0, 876.0)),
        )
        .ok_or("expected delayed mixed-DPI anchor")?;
        assert_eq!(delayed_anchor.display_id, 30);
        assert_frame_close(
            resolve_macos_presentation_frame(
                MacosPresentation::Anchored(delayed_anchor),
                &[primary_2x_24, right_1x_24],
                Some(30),
                376.0,
                460.0,
            )
            .ok_or("expected delayed mixed-DPI frame")?,
            (1064.0, 416.0, 376.0, 460.0),
        );
        Ok(())
    }

    #[test]
    fn macos_popover_partial_reveal_beats_vertically_offset_mixed_dpi_neighbor()
    -> Result<(), Box<dyn std::error::Error>> {
        // Primary 2x fullscreen (top=900) clicked mid-reveal (phys_y=-10 -> tray_top_y=905, tray_h=24pt)
        // adjacent to a 1x display shifted 10pt upward (top=910 -> decoded tray_h=48pt, bar_h_err=24pt).
        let primary_2x_fs = make_macos_screen(
            30,
            (0.0, 0.0, 1440.0, 900.0),
            (0.0, 0.0, 1440.0, 900.0),
            2.0,
        );
        let right_1x_offset = make_macos_screen(
            31,
            (1440.0, 190.0, 1280.0, 720.0),
            (1440.0, 190.0, 1280.0, 696.0),
            1.0,
        );
        let screens = [primary_2x_fs, right_1x_offset];
        let anchor = resolve_macos_tray_anchor(
            &screens,
            primary_2x_fs.frame_h,
            (2500.0, -10.0),
            (120.0, 48.0),
            (2560.0, 14.0),
            Some((1280.0, 893.0)),
        )
        .ok_or("expected partial-reveal mixed-DPI anchor")?;
        assert_eq!(anchor.display_id, 30);
        assert_frame_close(
            resolve_macos_presentation_frame(
                MacosPresentation::Anchored(anchor),
                &screens,
                Some(30),
                376.0,
                460.0,
            )
            .ok_or("expected partial-reveal mixed-DPI frame")?,
            (1064.0, 416.0, 376.0, 460.0),
        );
        Ok(())
    }

    #[test]
    fn macos_popover_stacked_boundary_and_delayed_dispatch_select_lower_display()
    -> Result<(), Box<dyn std::error::Error>> {
        let primary_2x = MacosScreenGeometry {
            display_id: 1,
            frame_x: 0.0,
            frame_y: 0.0,
            frame_w: 1440.0,
            frame_h: 900.0,
            visible_x: 0.0,
            visible_y: 0.0,
            visible_w: 1440.0,
            visible_h: 863.0,
            scale: 2.0,
        };
        let top_1x = MacosScreenGeometry {
            display_id: 3,
            frame_x: 0.0,
            frame_y: 900.0,
            frame_w: 1920.0,
            frame_h: 1080.0,
            visible_x: 0.0,
            visible_y: 900.0,
            visible_w: 1920.0,
            visible_h: 1056.0,
            scale: 1.0,
        };
        let stacked = [primary_2x, top_1x];
        // Shared boundary (y=900) and delayed dispatch after cursor crosses onto upper display.
        for live_mouse in [(800.0, 890.0), (800.0, 900.0), (800.0, 1400.0)] {
            let lower_anchor = resolve_macos_tray_anchor(
                &stacked,
                primary_2x.frame_h,
                (1540.0, 0.0),
                (120.0, 74.0),
                (1600.0, 20.0),
                Some(live_mouse),
            )
            .ok_or("expected lower display anchor")?;
            assert_eq!(lower_anchor.display_id, 1);
            assert_frame_close(
                resolve_macos_presentation_frame(
                    MacosPresentation::Anchored(lower_anchor),
                    &stacked,
                    Some(1),
                    376.0,
                    460.0,
                )
                .ok_or("expected lower display frame")?,
                (612.0, 403.0, 376.0, 460.0),
            );
        }
        let upper_anchor = resolve_macos_tray_anchor(
            &stacked,
            primary_2x.frame_h,
            (1600.0, -1080.0),
            (60.0, 24.0),
            (1630.0, -1068.0),
            Some((1630.0, 1968.0)),
        )
        .ok_or("expected upper display anchor")?;
        assert_eq!(upper_anchor.display_id, 3);
        assert_frame_close(
            resolve_macos_presentation_frame(
                MacosPresentation::Anchored(upper_anchor),
                &stacked,
                Some(1),
                376.0,
                460.0,
            )
            .ok_or("expected upper display frame")?,
            (1442.0, 1496.0, 376.0, 460.0),
        );
        Ok(())
    }

    #[test]
    fn macos_popover_presentation_pinning_reconfig_and_blur_guard()
    -> Result<(), Box<dyn std::error::Error>> {
        let fullscreen = MacosScreenGeometry {
            display_id: 20,
            frame_x: 0.0,
            frame_y: 0.0,
            frame_w: 1512.0,
            frame_h: 982.0,
            visible_x: 0.0,
            visible_y: 0.0,
            visible_w: 1512.0,
            visible_h: 982.0,
            scale: 2.0,
        };
        let display_b = MacosScreenGeometry {
            display_id: 21,
            frame_x: 1512.0,
            frame_y: 0.0,
            frame_w: 1920.0,
            frame_h: 1080.0,
            visible_x: 1512.0,
            visible_y: 0.0,
            visible_w: 1920.0,
            visible_h: 1056.0,
            scale: 1.0,
        };
        let screens = [fullscreen, display_b];

        // Clicked mid-reveal (phys_y = -10, height = 48px = 24pt): must reserve full 24pt from top (982-24=958).
        let partial_anchor = resolve_macos_tray_anchor(
            &screens,
            fullscreen.frame_h,
            (1900.0, -10.0),
            (120.0, 48.0),
            (1960.0, 14.0),
            Some((980.0, 975.0)),
        )
        .ok_or("expected valid fullscreen anchor")?;
        let hover_b = resolve_macos_tray_anchor(
            &screens,
            fullscreen.frame_h,
            (3070.0, -98.0),
            (60.0, 24.0),
            (3100.0, -86.0),
            Some((3100.0, 1068.0)),
        )
        .ok_or("expected valid secondary hover anchor")?;

        // First-run centered onboarding stays centered even if user hovers another display before resize.
        let debounce = TrayDebounce::new();
        assert!(!debounce.is_popover_pinned());
        debounce.begin_presentation();
        assert!(debounce.is_popover_pinned());
        assert_eq!(debounce.macos_presentation(), MacosPresentation::Centered);
        debounce.record_macos_hover_anchor(hover_b);
        assert_eq!(debounce.macos_presentation(), MacosPresentation::Centered);
        assert_frame_close(
            resolve_macos_presentation_frame(
                debounce.macos_presentation(),
                &screens,
                Some(20),
                376.0,
                460.0,
            )
            .ok_or("expected centered frame")?,
            (568.0, 261.0, 376.0, 460.0),
        );

        // Blur-suppressed click discards pending click so it cannot leak into later opens.
        debounce.clear_active_presentation();
        assert!(!debounce.is_popover_pinned());
        debounce.record_macos_click_anchor(partial_anchor);
        debounce.discard_pending_click();
        debounce.record_macos_hover_anchor(hover_b);
        debounce.begin_presentation();
        assert_eq!(
            debounce.macos_presentation(),
            MacosPresentation::Anchored(hover_b)
        );

        assert!(!should_accept_popover_blur(true, true));
        assert!(should_accept_popover_blur(true, false));
        assert!(should_accept_popover_blur(false, true));
        assert!(should_accept_popover_blur(false, false));
        Ok(())
    }

    const fn make_macos_screen(
        display_id: u32,
        frame: (f64, f64, f64, f64),
        visible: (f64, f64, f64, f64),
        scale: f64,
    ) -> MacosScreenGeometry {
        MacosScreenGeometry {
            display_id,
            frame_x: frame.0,
            frame_y: frame.1,
            frame_w: frame.2,
            frame_h: frame.3,
            visible_x: visible.0,
            visible_y: visible.1,
            visible_w: visible.2,
            visible_h: visible.3,
            scale,
        }
    }

    #[test]
    fn macos_popover_reconfig_and_unplug_use_fresh_screen_geometry()
    -> Result<(), Box<dyn std::error::Error>> {
        let fullscreen = make_macos_screen(
            20,
            (0.0, 0.0, 1512.0, 982.0),
            (0.0, 0.0, 1512.0, 982.0),
            2.0,
        );
        let display_b = make_macos_screen(
            21,
            (1512.0, 0.0, 1920.0, 1080.0),
            (1512.0, 0.0, 1920.0, 1056.0),
            1.0,
        );
        let screens = [fullscreen, display_b];
        let partial_anchor = resolve_macos_tray_anchor(
            &screens,
            fullscreen.frame_h,
            (1900.0, -10.0),
            (120.0, 48.0),
            (1960.0, 14.0),
            Some((980.0, 975.0)),
        )
        .ok_or("expected valid fullscreen anchor")?;
        let hover_b = resolve_macos_tray_anchor(
            &screens,
            fullscreen.frame_h,
            (3070.0, -98.0),
            (60.0, 24.0),
            (3100.0, -86.0),
            Some((3100.0, 1068.0)),
        )
        .ok_or("expected valid secondary hover anchor")?;

        let debounce = TrayDebounce::new();
        debounce.record_macos_click_anchor(partial_anchor);
        debounce.begin_presentation();
        debounce.record_macos_hover_anchor(hover_b);
        assert_eq!(
            debounce.macos_presentation(),
            MacosPresentation::Anchored(partial_anchor)
        );
        assert_frame_close(
            resolve_macos_presentation_frame(
                debounce.macos_presentation(),
                &screens,
                Some(20),
                376.0,
                460.0,
            )
            .ok_or("expected anchored frame")?,
            (792.0, 498.0, 376.0, 460.0),
        );
        // Display A resolution changes live to 1728x1117: right-aligned menu-bar offset tracks fresh geometry!
        let reconfigured_a = MacosScreenGeometry {
            frame_w: 1728.0,
            frame_h: 1117.0,
            visible_w: 1728.0,
            visible_h: 1117.0,
            ..fullscreen
        };
        assert_frame_close(
            resolve_macos_presentation_frame(
                debounce.macos_presentation(),
                &[reconfigured_a, display_b],
                Some(20),
                376.0,
                520.0,
            )
            .ok_or("expected reconfigured frame")?,
            (1008.0, 573.0, 376.0, 520.0),
        );
        // Display A unplugged: screen snapshot change triggers repositioning even at same DPI.
        debounce.record_positioned_macos_screens(screens.to_vec());
        assert!(!debounce.macos_screens_changed_since_position(&screens));
        assert!(debounce.macos_screens_changed_since_position(&[display_b]));
        assert_frame_close(
            resolve_macos_presentation_frame(
                debounce.macos_presentation(),
                &[display_b],
                Some(21),
                376.0,
                460.0,
            )
            .ok_or("expected fallback centered frame")?,
            (2284.0, 298.0, 376.0, 460.0),
        );
        debounce.clear_active_presentation();
        assert_eq!(
            resolve_macos_presentation_frame(
                debounce.macos_presentation(),
                &screens,
                Some(20),
                376.0,
                460.0
            ),
            None
        );
        Ok(())
    }

    #[test]
    fn probe_coordinator_seed_and_clamp_popover_height_work() {
        assert!((clamp_popover_height_for_work_area(100.0, None) - 220.0).abs() < f64::EPSILON);
        assert!((clamp_popover_height_for_work_area(380.0, None) - 380.0).abs() < f64::EPSILON);
        assert!((clamp_popover_height_for_work_area(900.0, None) - 860.0).abs() < f64::EPSILON);
        assert!((clamp_popover_height_for_work_area(f64::NAN, None) - 460.0).abs() < f64::EPSILON);
        // Short 360px display leaves a 32px safety margin -> max height 328px.
        assert!(
            (clamp_popover_height_for_work_area(460.0, Some(360.0)) - 328.0).abs() < f64::EPSILON
        );
        assert!(
            (clamp_popover_height_for_work_area(f64::NAN, Some(360.0)) - 328.0).abs()
                < f64::EPSILON
        );

        // Ultra-short displays must override the 220px floor so height fits within work area.
        assert!(
            (clamp_popover_height_for_work_area(300.0, Some(220.0)) - 188.0).abs() < f64::EPSILON
        );
        assert!(
            (clamp_popover_height_for_work_area(100.0, Some(220.0)) - 188.0).abs() < f64::EPSILON
        );
        assert_eq!(
            clamp_rect_to_work_area((1200, 10), (376, 460), (0, 25), (1440, 875)),
            (1064, 25)
        );
        assert_eq!(
            clamp_rect_to_work_area((500, 600), (376, 460), (0, 25), (1440, 875)),
            (500, 440)
        );
        assert_eq!(
            clamp_rect_to_work_area((-2000, -10), (376, 460), (-1920, 0), (1920, 1040)),
            (-1920, 0)
        );
        assert_eq!(
            clamp_rect_to_work_area((50, 50), (376, 260), (10, 20), (300, 200)),
            (10, 20)
        );

        let coordinator = ProbeCoordinator::new();
        assert_eq!(
            coordinator.probe_state(),
            ProbeStateSnapshot {
                probing: false,
                seq: 0
            }
        );
        coordinator.seed(build_dashboard(1_765_000_000, Vec::new()));
        assert_eq!(coordinator.generation(), 0);
        assert!(!coordinator.is_probing());
        assert!(coordinator.cached_if_fresh().is_none());
        assert_eq!(
            coordinator.latest().map(|d| d.captured_at_unix_secs),
            Some(1_765_000_000)
        );
        // Seeding is a no-op once any live probe completes.
        if let Some(guard) = coordinator.try_begin_probe() {
            let started = coordinator.probe_state();
            assert!(started.probing);
            assert!(started.seq > 0);
            guard.finish(build_dashboard(1_765_000_050, Vec::new()));
        }
        assert!(!coordinator.is_probing());
        coordinator.seed(build_dashboard(1_765_000_001, Vec::new()));
        assert_eq!(
            coordinator.latest().map(|d| d.captured_at_unix_secs),
            Some(1_765_000_050)
        );
    }

    #[test]
    fn probe_coordinator_state_seq_is_monotonic_across_transitions() {
        let coordinator = ProbeCoordinator::new();
        let s0 = coordinator.probe_state();
        assert_eq!(
            s0,
            ProbeStateSnapshot {
                probing: false,
                seq: 0
            }
        );

        let Some(guard) = coordinator.try_begin_probe() else {
            return;
        };
        let s1 = coordinator.probe_state();
        assert!(s1.probing);
        assert!(s1.seq > s0.seq);

        assert!(coordinator.request_or_begin_probe().is_none());
        let s2 = coordinator.probe_state();
        assert!(s2.probing);
        assert!(s2.seq > s1.seq);

        guard.finish(build_dashboard(1_765_000_010, Vec::new()));
        let s3 = coordinator.probe_state();
        assert!(s3.probing);
        assert!(s3.seq > s2.seq);

        let Some(pending) = coordinator.take_pending_probe() else {
            return;
        };
        let s4 = coordinator.probe_state();
        assert!(s4.probing);
        assert!(s4.seq > s3.seq);

        drop(pending);
        let s5 = coordinator.probe_state();
        assert!(!s5.probing);
        assert!(s5.seq > s4.seq);
    }

    #[test]
    fn probe_coordinator_publish_snapshot_commits_live_before_finish() {
        let coordinator = ProbeCoordinator::new();
        coordinator.seed(build_dashboard(1_765_000_000, Vec::new()));

        let Some(guard) = coordinator.try_begin_probe() else {
            return;
        };
        assert!(coordinator.cached_if_fresh().is_none());

        guard.publish_snapshot(build_dashboard(1_765_000_042, Vec::new()));
        assert!(coordinator.is_probing());
        assert_eq!(
            coordinator
                .cached_if_fresh()
                .map(|d| d.captured_at_unix_secs),
            Some(1_765_000_042)
        );
        assert_eq!(
            coordinator.latest().map(|d| d.captured_at_unix_secs),
            Some(1_765_000_042)
        );

        guard.finish_published();
        assert!(!coordinator.is_probing());
        assert_eq!(coordinator.generation(), 1);
    }

    #[test]
    fn probe_coordinator_preserves_queued_forced_refresh_across_handoff_and_normal_race()
    -> Result<(), Box<dyn std::error::Error>> {
        let coordinator = ProbeCoordinator::new();
        assert_eq!(coordinator.forced_generation(), 0);

        // 1. Atomic handoff transfers ownership under the mutex so a concurrent normal acquirer
        // can never slip in between releasing the slot and starting the queued forced probe.
        let normal_guard = coordinator
            .try_begin_probe()
            .ok_or("expected initial normal guard")?;
        assert_eq!(normal_guard.kind, ProbeKind::Normal);
        coordinator.ensure_forced_followup_if_non_forced_in_flight();
        assert!(coordinator.has_pending_refresh());

        let handed_off = normal_guard
            .finish_and_take_pending(build_dashboard(1_765_000_100, Vec::new()))
            .ok_or("expected atomic handoff to forced guard")?;
        assert_eq!(handed_off.kind, ProbeKind::Forced);
        assert!(coordinator.is_probing());
        assert!(!coordinator.has_pending_refresh());
        assert!(coordinator.try_begin_probe().is_none());

        assert!(
            handed_off
                .finish_and_take_pending(build_dashboard(1_765_000_101, Vec::new()))
                .is_none()
        );
        assert_eq!(coordinator.forced_generation(), 1);
        assert!(!coordinator.is_probing());

        // 2. Even if a normal acquirer claims an idle slot while a forced refresh is pending,
        // it must promote to ProbeKind::Forced rather than wiping the queued forced request.
        let normal_guard_2 = coordinator
            .try_begin_probe()
            .ok_or("expected second normal guard")?;
        assert!(coordinator.request_or_begin_probe_forced().is_none());
        let prior_forced = coordinator.forced_generation();

        std::thread::scope(|s| -> Result<(), Box<dyn std::error::Error>> {
            let waiter = s.spawn(|| {
                coordinator
                    .wait_for_forced_snapshot(prior_forced, std::time::Duration::from_secs(2))
            });
            // Release in_flight while leaving pending=Some(Forced), then race a Normal acquirer.
            normal_guard_2.finish(build_dashboard(1_765_000_102, Vec::new()));
            let raced_guard = coordinator
                .try_begin_probe()
                .ok_or("expected racing normal acquirer to take slot")?;
            assert_eq!(raced_guard.kind, ProbeKind::Forced);
            assert!(coordinator.take_pending_probe().is_none());

            raced_guard.finish(build_dashboard(1_765_000_103, Vec::new()));
            let awaited = waiter.join().ok().flatten();
            assert_eq!(
                awaited.map(|d| d.captured_at_unix_secs),
                Some(1_765_000_103)
            );
            Ok(())
        })?;
        assert_eq!(coordinator.forced_generation(), 2);

        // 3. Same promotion guarantee for `request_or_begin_probe` (Normal) racing a pending Forced.
        let normal_guard_3 = coordinator
            .try_begin_probe()
            .ok_or("expected third normal guard")?;
        coordinator.ensure_forced_followup_if_non_forced_in_flight();
        normal_guard_3.finish(build_dashboard(1_765_000_104, Vec::new()));
        let raced_req = coordinator
            .request_or_begin_probe()
            .ok_or("expected racing request_or_begin_probe to acquire slot")?;
        assert_eq!(raced_req.kind, ProbeKind::Forced);
        raced_req.finish(build_dashboard(1_765_000_105, Vec::new()));
        assert_eq!(coordinator.forced_generation(), 3);
        Ok(())
    }

    #[test]
    fn fallback_app_data_dir_prefers_data_then_cache_then_restricted_temp()
    -> Result<(), Box<dyn std::error::Error>> {
        assert_eq!(
            fallback_app_data_dir_with(
                Some("/home/alice/.local/share"),
                Some("/home/alice/.cache"),
                std::path::Path::new("/tmp"),
                Some("alice"),
                42,
            ),
            std::path::PathBuf::from("/home/alice/.local/share/pace")
        );
        assert_eq!(
            fallback_app_data_dir_with(
                None,
                Some("/home/alice/.cache"),
                std::path::Path::new("/tmp"),
                Some("alice"),
                42,
            ),
            std::path::PathBuf::from("/home/alice/.cache/pace")
        );

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let scratch = std::env::temp_dir().join(format!(
            "pace-desktop-fallback-data-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&scratch)?;
        let _cleanup = TempDirGuard(scratch.clone());

        let resolved = fallback_app_data_dir_with(None, None, &scratch, Some("../alice"), 99);
        assert_eq!(resolved, scratch.join("pace-alice"));
        assert!(resolved.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::symlink_metadata(&resolved)?.permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn fallback_app_data_dir_rejects_symlink_and_falls_back_to_pid_dir()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt as _;

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let scratch = std::env::temp_dir().join(format!(
            "pace-desktop-symlink-fallback-{}-{nanos}",
            std::process::id()
        ));
        let decoy = scratch.join("decoy-target");
        std::fs::create_dir_all(&decoy)?;
        let _cleanup = TempDirGuard(scratch.clone());

        std::os::unix::fs::symlink(&decoy, scratch.join("pace-alice"))?;
        let resolved = fallback_app_data_dir_with(None, None, &scratch, Some("alice"), 99);
        assert_eq!(resolved, scratch.join("pace-alice-99"));
        assert!(resolved.is_dir());
        let mode = std::fs::symlink_metadata(&resolved)?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        Ok(())
    }

    #[test]
    fn tray_debounce_classifies_programmatic_delayed_coalesced_and_manual_resizes() {
        let debounce = TrayDebounce::new();

        // 1. Synchronous resize + duplicate post-guard notification for the same settled height stay programmatic.
        {
            let _guard = debounce.begin_programmatic_resize(Some(420.0));
            assert!(!debounce.classify_window_resize(480.0, false));
            assert!(!debounce.classify_window_resize(420.0, false));
        }
        // Duplicate notification reporting the already-settled 420.0 must NOT lock manual sizing.
        assert!(!debounce.classify_window_resize(420.0, false));
        // Dragging away to 560.0 and back to 420.0 MUST both be classified as manual.
        assert!(debounce.classify_window_resize(560.0, false));
        assert!(debounce.classify_window_resize(420.0, false));

        // 2. Delayed async resize + duplicate notification after the guard drops stay programmatic.
        {
            let _guard = debounce.begin_programmatic_resize(Some(360.0));
        }
        assert!(!debounce.classify_window_resize(360.0, false));
        assert!(!debounce.classify_window_resize(360.0, false));
        assert!(debounce.classify_window_resize(510.0, false));

        // 3. Coalesced repeated heights [420, 520, 420] -> final 420 must retire obsolete 520.
        {
            let _g1 = debounce.begin_programmatic_resize(Some(420.0));
        }
        {
            let _g2 = debounce.begin_programmatic_resize(Some(520.0));
        }
        {
            let _g3 = debounce.begin_programmatic_resize(Some(420.0));
        }
        assert!(!debounce.classify_window_resize(420.0, false));
        // A genuine manual drag to 520.0 afterwards must NOT be swallowed by the obsolete target.
        assert!(debounce.classify_window_resize(520.0, false));

        // 4. Active native live-resize drag is always manual even if a target is pending.
        {
            let _guard = debounce.begin_programmatic_resize(Some(440.0));
        }
        assert!(debounce.classify_window_resize(440.0, true));
        assert!(debounce.classify_window_resize(720.0, false));
    }

    #[test]
    fn focus_warning_payload_emits_only_for_burning_hot_or_exhausted() {
        use super::{FocusWarningPayload, focus_warning_for_snapshot};
        use crate::ui_prefs::TrayFocus;

        let now = 1_765_000_000;
        let make_provider = |id: ProviderId,
                             name: &str,
                             short: &str,
                             pool: Option<&str>,
                             used: f64,
                             elapsed: Option<f64>| {
            let win = make_quota_window(
                WindowKind::Rolling5h,
                pool.and_then(|p| NonEmptyLabel::new(p).ok()),
                Ratio::new(used).unwrap_or(Ratio::ZERO),
                elapsed.and_then(|e| Ratio::new(e).ok()),
                WindowDuration::ROLLING_5H,
                Some(now),
                None,
                None,
            );
            ProviderSnapshot {
                id,
                display_name: NonEmptyLabel::new(name)
                    .unwrap_or_else(|_| NonEmptyLabel::fallback()),
                short_code: NonEmptyLabel::new(short).unwrap_or_else(|_| NonEmptyLabel::fallback()),
                account_label: NonEmptyLabel::new("Personal").ok(),
                account_active: None,
                source_health: SourceHealth::LiveLocal,
                detected_path: None,
                state: ProviderState::Active {
                    plan_label: NonEmptyLabel::new(name)
                        .unwrap_or_else(|_| NonEmptyLabel::fallback()),
                    windows: vec![win],
                    sparkline: Vec::new(),
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            }
        };
        let make_snap = |used: f64, elapsed: Option<f64>| {
            build_dashboard(
                now,
                vec![make_provider(
                    ProviderId::GoogleUltra,
                    "Google Ultra",
                    "Gemini",
                    Some("Gemini"),
                    used,
                    elapsed,
                )],
            )
        };

        let hot = make_snap(0.72, Some(0.40));
        let expected_hot_id = hot
            .bottleneck
            .as_ref()
            .and_then(|b| b.observation_id.as_ref())
            .map(|l| l.as_str().to_owned());
        let expected_reset_in = hot.bottleneck.as_ref().and_then(|b| b.resets_in_secs);
        let expected_reset_at = hot.bottleneck.as_ref().and_then(|b| b.resets_at_unix_secs);
        assert_eq!(
            focus_warning_for_snapshot(&hot, TrayFocus::Auto).map(|(p, _)| p),
            Some(FocusWarningPayload {
                provider_id: ProviderId::GoogleUltra,
                account_label: Some("Personal".to_owned()),
                window_kind: WindowKind::Rolling5h,
                pool_label: Some("Gemini".to_owned()),
                observation_id: expected_hot_id,
                used_percent: 72,
                used_ppm: Some(720_000),
                window_secs: Some(WindowDuration::ROLLING_5H.as_secs()),
                observed_at_unix_secs: Some(now),
                resets_at_unix_secs: expected_reset_at,
                resets_in_secs: expected_reset_in,
                pace_kind: "burning_hot",
            })
        );

        let exhausted = make_snap(1.0, Some(0.50));
        assert!(focus_warning_for_snapshot(&exhausted, TrayFocus::Auto).is_some());

        let on_pace = make_snap(0.25, Some(0.50));
        assert!(focus_warning_for_snapshot(&on_pace, TrayFocus::Auto).is_none());

        let unknown = make_snap(0.20, None);
        assert!(focus_warning_for_snapshot(&unknown, TrayFocus::Auto).is_none());

        let empty = build_dashboard(now, Vec::new());
        assert!(focus_warning_for_snapshot(&empty, TrayFocus::Auto).is_none());
    }

    fn test_active_provider(
        id: ProviderId,
        name: &str,
        short: &str,
        now: u64,
        used: f64,
        elapsed: f64,
    ) -> ProviderSnapshot {
        let win = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::new(used).unwrap_or(Ratio::ZERO),
            Ratio::new(elapsed).ok(),
            WindowDuration::ROLLING_5H,
            Some(now),
            None,
            None,
        );
        ProviderSnapshot {
            id,
            display_name: NonEmptyLabel::new(name).unwrap_or_else(|_| NonEmptyLabel::fallback()),
            short_code: NonEmptyLabel::new(short).unwrap_or_else(|_| NonEmptyLabel::fallback()),
            account_label: NonEmptyLabel::new("Personal").ok(),
            account_active: None,
            source_health: SourceHealth::LiveLocal,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new(name).unwrap_or_else(|_| NonEmptyLabel::fallback()),
                windows: vec![win],
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        }
    }

    #[test]
    fn pinned_tray_focus_resolves_and_retains_pinned_provider()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::focus_warning_for_snapshot;
        use crate::ui_prefs::TrayFocus;

        let now = 1_765_000_000;
        let mixed = build_dashboard(
            now,
            vec![
                test_active_provider(
                    ProviderId::ClaudePro,
                    "Claude Pro",
                    "Claude",
                    now,
                    0.82,
                    0.45,
                ),
                test_active_provider(
                    ProviderId::ChatGptPlus,
                    "ChatGPT Plus",
                    "Codex",
                    now,
                    1.0,
                    0.50,
                ),
            ],
        );
        let (pinned_payload, pinned_warning) =
            focus_warning_for_snapshot(&mixed, TrayFocus::Provider(ProviderId::ClaudePro))
                .ok_or("expected pinned Claude warning")?;
        assert_eq!(pinned_payload.provider_id, ProviderId::ClaudePro);
        assert_eq!(pinned_payload.used_percent, 82);
        assert_eq!(pinned_warning.provider_id, ProviderId::ClaudePro);
        let tmp = tempfile::TempDir::new()?;
        pace_providers::record_warning_in_cache(&tmp.path().join(".cache"), pinned_warning);
        let fs = pace_providers::RealFileSystem::with_home(tmp.path().to_string_lossy().as_ref());
        let retained_id = pinned_payload
            .observation_id
            .as_deref()
            .ok_or("pinned observation id")?;
        let retained = pace_providers::load_retained_observation(&fs, retained_id)
            .ok_or("pinned warning retained")?;
        assert_eq!(retained.provider_id, ProviderId::ClaudePro);

        assert_eq!(
            focus_warning_for_snapshot(&mixed, TrayFocus::Auto)
                .ok_or("expected global auto warning")?
                .0
                .provider_id,
            ProviderId::ChatGptPlus
        );
        assert_eq!(
            focus_warning_for_snapshot(&mixed, TrayFocus::Overall)
                .ok_or("expected global overall warning")?
                .0
                .provider_id,
            ProviderId::ChatGptPlus
        );
        Ok(())
    }

    #[test]
    fn pinned_tray_focus_returns_none_when_healthy_or_degraded() {
        use super::focus_warning_for_snapshot;
        use crate::ui_prefs::TrayFocus;

        let now = 1_765_000_000;
        let claude = TrayFocus::Provider(ProviderId::ClaudePro);
        let lbl = |s| NonEmptyLabel::new(s).unwrap_or_else(|_| NonEmptyLabel::fallback());
        let claude_healthy = build_dashboard(
            now,
            vec![
                test_active_provider(
                    ProviderId::ClaudePro,
                    "Claude Pro",
                    "Claude",
                    now,
                    0.20,
                    0.50,
                ),
                test_active_provider(
                    ProviderId::ChatGptPlus,
                    "ChatGPT Plus",
                    "Codex",
                    now,
                    1.0,
                    0.50,
                ),
            ],
        );
        assert!(focus_warning_for_snapshot(&claude_healthy, claude).is_none());

        let claude_degraded = build_dashboard(
            now,
            vec![
                ProviderSnapshot {
                    id: ProviderId::ClaudePro,
                    display_name: lbl("Claude Pro"),
                    short_code: lbl("Claude"),
                    account_label: None,
                    account_active: None,
                    source_health: SourceHealth::ParseError,
                    detected_path: None,
                    state: ProviderState::Degraded {
                        reason: lbl("offline"),
                    },
                    last_attempt: None,
                    reset_tokens: None,
                    quota_model: None,
                    credit_balances: Vec::new(),
                },
                test_active_provider(
                    ProviderId::ChatGptPlus,
                    "ChatGPT Plus",
                    "Codex",
                    now,
                    1.0,
                    0.50,
                ),
            ],
        );
        assert!(focus_warning_for_snapshot(&claude_degraded, claude).is_none());

        let disconnect_degraded = build_dashboard(
            now,
            vec![ProviderSnapshot {
                id: ProviderId::ClaudePro,
                display_name: lbl("Claude Pro"),
                short_code: lbl("Claude"),
                account_label: None,
                account_active: None,
                source_health: SourceHealth::WebSession,
                detected_path: None,
                state: ProviderState::Degraded {
                    reason: lbl("Web telemetry expired — sign in again"),
                },
                last_attempt: Some(pace_core::RefreshAttempt {
                    kind: pace_core::RefreshAttemptKind::DisconnectIncomplete,
                    attempted_at_unix_secs: now - 60,
                    detail: Some(lbl(
                        "Session cleanup incomplete — click Disconnect to retry",
                    )),
                    retry_after_unix_secs: None,
                }),
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            }],
        );
        let (_, auto_tip) = format_tray_text(&disconnect_degraded);
        let (_, pinned_tip) = super::format_tray_text_for_focus(&disconnect_degraded, claude);
        assert!(auto_tip.contains("disconnect-incomplete"), "{auto_tip}");
        assert!(!auto_tip.contains("sign in again"), "{auto_tip}");
        assert!(pinned_tip.contains("disconnect-incomplete"), "{pinned_tip}");
        assert!(!pinned_tip.contains("sign in again"), "{pinned_tip}");
    }

    #[test]
    fn spend_coordinator_waits_for_queued_followup_when_concurrent_force_arrives()
    -> Result<(), Box<dyn std::error::Error>> {
        let coord = std::sync::Arc::new(super::SpendCoordinator::new());

        // First forced scan acquires the single in-flight slot (seq = 1).
        let super::BeginSpend::Acquired(mut guard) = coord.begin_or_queue(30, true) else {
            return Err("expected first force to acquire guard".into());
        };
        assert_eq!(guard.force_seq, 1);

        // Second forced scan arrives while force #1 is running -> queues follow-up seq = 2.
        let super::BeginSpend::Wait {
            window_days: wait_win,
            target_seq,
            require_force,
        } = coord.begin_or_queue(30, true)
        else {
            return Err("expected second force to wait for queued follow-up".into());
        };
        assert_eq!(wait_win, 30);
        assert!(require_force);
        assert_eq!(target_seq, 2);

        // A third forced scan arriving before the queued follow-up starts shares seq = 2.
        let super::BeginSpend::Wait {
            window_days: coalesced_win,
            target_seq: coalesced_seq,
            require_force: coalesced_force,
        } = coord.begin_or_queue(30, true)
        else {
            return Err("expected third force to coalesce onto queued follow-up".into());
        };
        assert_eq!(coalesced_win, 30);
        assert!(coalesced_force);
        assert_eq!(coalesced_seq, 2);

        // Spawn waiter thread for seq = 2.
        let waiter_coord = std::sync::Arc::clone(&coord);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let res = waiter_coord.wait_for_target(
                wait_win,
                target_seq,
                require_force,
                Duration::from_secs(2),
            );
            let _ = done_tx.send(res);
        });

        let snap1 = pace_core::build_spend_snapshot(1_797_768_001, 0, 30, &[]);
        let snap2 = pace_core::build_spend_snapshot(1_797_768_002, 0, 30, &[]);

        // Committing scan #1 must request follow-up AND must NOT satisfy waiter for seq = 2!
        let mut published = Vec::new();
        let follow_up = guard.commit_and_check_followup(&snap1, |s, flags| {
            if flags.emit_spend {
                published.push(s.captured_at_unix_secs);
            }
        });
        assert!(follow_up);
        assert_eq!(guard.force_seq, 2);
        assert!(
            done_rx.recv_timeout(Duration::from_millis(60)).is_err(),
            "concurrent force waiter returned early on scan #1 before queued follow-up scan #2"
        );

        // A timed-out caller calling `recover_after_wait` while follow-up scan #2 is running
        // must see StillRunning and MUST NOT enqueue an unnecessary 3rd scan!
        assert!(matches!(
            coord.recover_after_wait(30, target_seq, true),
            super::WaitRecovery::StillRunning
        ));

        // Committing follow-up scan #2 releases the waiter with scan #2's snapshot (and NO 3rd scan!).
        let follow_up_2 = guard.commit_and_check_followup(&snap2, |s, flags| {
            if flags.emit_spend {
                published.push(s.captured_at_unix_secs);
            }
        });
        assert!(!follow_up_2);
        assert_eq!(published, vec![1_797_768_001, 1_797_768_002]);

        // Rechecking `recover_after_wait` after completion returns Completed without re-scanning.
        assert!(matches!(
            coord.recover_after_wait(30, target_seq, true),
            super::WaitRecovery::Completed(s) if s.captured_at_unix_secs == 1_797_768_002
        ));

        let received = done_rx
            .recv_timeout(Duration::from_secs(2))?
            .ok_or("waiter timed out after follow-up commit")?;
        assert_eq!(received.captured_at_unix_secs, 1_797_768_002);
        waiter.join().map_err(|_| "waiter thread panicked")?;
        Ok(())
    }

    #[test]
    fn spend_coordinator_queues_distinct_window_days() -> Result<(), Box<dyn std::error::Error>> {
        let coord = super::SpendCoordinator::new();
        let super::BeginSpend::Acquired(mut g30) = coord.begin_or_queue(30, false) else {
            return Err("expected 30d acquire".into());
        };
        let super::BeginSpend::Wait {
            window_days,
            target_seq,
            require_force,
        } = coord.begin_or_queue(90, false)
        else {
            return Err("expected 90d queued behind 30d".into());
        };
        assert_eq!(window_days, 90);
        assert_eq!(target_seq, 1);
        assert!(!require_force);

        let s30 = pace_core::build_spend_snapshot(1_797_768_000, 0, 30, &[]);
        assert!(g30.commit_and_check_followup(&s30, |_, _| {}));
        assert_eq!(g30.window_days, 90);

        let s90 = pace_core::build_spend_snapshot(1_797_768_005, 0, 90, &[]);
        assert!(!g30.commit_and_check_followup(&s90, |_, _| {}));
        assert_eq!(coord.latest(30).map(|s| s.window_days), Some(30));
        assert_eq!(coord.latest(90).map(|s| s.window_days), Some(90));
        assert_eq!(coord.latest_any().map(|s| s.window_days), Some(90));
        Ok(())
    }

    #[test]
    fn spend_coordinator_suppresses_late_superseded_scan_and_syncs_active_period()
    -> Result<(), Box<dyn std::error::Error>> {
        let coord = super::SpendCoordinator::new();
        let mut emitted = Vec::<u16>::new();

        // 1. Initial 30d scan commits and publishes.
        assert_eq!(coord.resolve_target_window_days(None), 30);
        let super::BeginSpend::Acquired(mut g30) = coord.begin_or_queue(30, false) else {
            return Err("expected 30d guard".into());
        };
        let s30 = pace_core::build_spend_snapshot(1_797_768_000, 0, 30, &[]);
        assert!(!g30.commit_and_check_followup(&s30, |snap, flags| {
            if flags.emit_spend {
                emitted.push(snap.window_days);
            }
        }));
        assert_eq!(emitted, vec![30]);

        // 2. Switch 30d -> 90d (starts in-flight scan) -> 30d (served from cache before 90d ends).
        assert_eq!(coord.resolve_target_window_days(Some(90)), 90);
        // Omitted window_days while 90d is active inherits 90d (reopened Settings / Popover).
        assert_eq!(coord.resolve_target_window_days(None), 90);
        let super::BeginSpend::Acquired(mut g90) = coord.begin_or_queue(90, false) else {
            return Err("expected 90d guard".into());
        };

        assert_eq!(coord.resolve_target_window_days(Some(30)), 30);
        coord.publish_if_active(30, &s30, |snap| emitted.push(snap.window_days));
        // Already published s30, so no duplicate emit.
        assert_eq!(emitted, vec![30]);

        // Late 90d scan finishes after active period returned to 30d: caches 90d, NEVER emits 90d!
        let s90 = pace_core::build_spend_snapshot(1_797_768_010, 0, 90, &[]);
        let mut late_sync_tray = false;
        assert!(!g90.commit_and_check_followup(&s90, |snap, flags| {
            late_sync_tray = flags.sync_tray;
            if flags.emit_spend {
                emitted.push(snap.window_days);
            }
        }));
        assert!(late_sync_tray);
        assert_eq!(emitted, vec![30]);
        assert_eq!(coord.latest(90).map(|s| s.window_days), Some(90));
        assert_eq!(coord.active_window_days(), 30);

        // 3. Switching back to cached 90d, then cached 30d, publishes each active switch to Popover.
        assert_eq!(coord.resolve_target_window_days(Some(90)), 90);
        coord.publish_if_active(90, &s90, |snap| emitted.push(snap.window_days));
        assert_eq!(emitted, vec![30, 90]);
        // Reopening Settings without window_days inherits 90d rather than resetting to 30d.
        assert_eq!(coord.resolve_target_window_days(None), 90);

        assert_eq!(coord.resolve_target_window_days(Some(30)), 30);
        coord.publish_if_active(30, &s30, |snap| emitted.push(snap.window_days));
        coord.publish_if_active(30, &s30, |snap| emitted.push(snap.window_days));
        assert_eq!(emitted, vec![30, 90, 30]);
        Ok(())
    }

    #[test]
    fn spend_coordinator_prioritizes_active_window_in_pending_queue()
    -> Result<(), Box<dyn std::error::Error>> {
        let coord = super::SpendCoordinator::new();
        let super::BeginSpend::Acquired(mut g30) = coord.begin_or_queue(30, false) else {
            return Err("expected 30d guard".into());
        };
        let _ = coord.begin_or_queue(7, false);
        assert_eq!(coord.resolve_target_window_days(Some(90)), 90);
        let _ = coord.begin_or_queue(90, false);

        let s30 = pace_core::build_spend_snapshot(1_797_768_000, 0, 30, &[]);
        assert!(g30.commit_and_check_followup(&s30, |_, _| {}));
        assert_eq!(g30.window_days, 90);
        let s90 = pace_core::build_spend_snapshot(1_797_768_005, 0, 90, &[]);
        assert!(g30.commit_and_check_followup(&s90, |_, _| {}));
        assert_eq!(g30.window_days, 7);
        let s7 = pace_core::build_spend_snapshot(1_797_768_006, 0, 7, &[]);
        assert!(!g30.commit_and_check_followup(&s7, |_, _| {}));
        Ok(())
    }

    fn make_tray_spend_entry(
        provider: pace_core::ProviderId,
        model: &str,
        input: u64,
        output: u64,
        cache_read: u64,
    ) -> Result<pace_core::SpendRollupEntry, Box<dyn std::error::Error>> {
        Ok(pace_core::SpendRollupEntry {
            date: "2026-12-20".to_owned(),
            provider,
            model: pace_core::NonEmptyLabel::new(model)?,
            project: pace_core::NonEmptyLabel::new("pace")?,
            tokens: pace_core::TokenCounts {
                input,
                output,
                cache_read,
                cache_write: 0,
                reasoning: 0,
            },
            cache_write_1h_tokens: 0,
            reported_cost_microusd: None,
            reported_cost_exact: None,
            estimated_date: false,
        })
    }

    #[test]
    fn tray_tokens_opt_in_formats_modes_pins_and_tooltip() -> Result<(), Box<dyn std::error::Error>>
    {
        let win = pace_core::make_quota_window(
            pace_core::WindowKind::Rolling5h,
            None,
            pace_core::Ratio::new(0.72)?,
            Some(pace_core::Ratio::new(0.40)?),
            pace_core::WindowDuration::ROLLING_5H,
            Some(1_797_768_000),
            None,
            None,
        );
        let dash = pace_core::build_dashboard(
            1_797_768_000,
            vec![pace_core::ProviderSnapshot {
                id: pace_core::ProviderId::ClaudePro,
                display_name: pace_core::NonEmptyLabel::new("Claude Pro")?,
                short_code: pace_core::NonEmptyLabel::new("Claude")?,
                account_label: None,
                account_active: None,
                source_health: pace_core::SourceHealth::LiveLocal,
                detected_path: None,
                state: pace_core::ProviderState::Active {
                    plan_label: pace_core::NonEmptyLabel::new("Claude Pro")?,
                    windows: vec![win],
                    sparkline: Vec::new(),
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            }],
        );
        let spend_entries = [
            make_tray_spend_entry(
                pace_core::ProviderId::ClaudePro,
                "claude-sonnet-4-6",
                1_000_000,
                200_000,
                9_400_000,
            )?,
            make_tray_spend_entry(
                pace_core::ProviderId::ChatGptPlus,
                "gpt-5.4",
                2_000_000,
                400_000,
                5_430_000,
            )?,
        ];
        let spend = pace_core::build_spend_snapshot(1_797_768_000, 0, 30, &spend_entries)
            .with_recent_tokens_per_min(Some(14_200));

        let default_rules = pace_core::default_menu_bar_rules();
        let title = |d, f, show, sp| {
            super::format_tray_title_with_spend(&dash, d, f, &default_rules, show, sp)
        };
        let (icon, pct, full) = (
            MenuBarDisplay::IconOnly,
            MenuBarDisplay::Percent,
            MenuBarDisplay::Full,
        );
        assert_eq!(title(icon, TrayFocus::Auto, false, Some(&spend)), "");
        assert_eq!(title(pct, TrayFocus::Auto, false, Some(&spend)), "72% !");
        assert_eq!(
            title(icon, TrayFocus::Auto, true, Some(&spend)),
            "18.4M tok"
        );
        assert_eq!(
            title(pct, TrayFocus::Auto, true, Some(&spend)),
            "72% ! · 18.4M tok"
        );
        assert_eq!(
            title(
                full,
                TrayFocus::Provider(ProviderId::ClaudePro),
                true,
                Some(&spend)
            ),
            "Claude 72% · 3h00m ! · 10.6M tok"
        );
        assert_eq!(title(pct, TrayFocus::Auto, true, None), "72% !");

        let tip = super::format_tray_tooltip_for_focus(&dash, TrayFocus::Auto, Some(&spend), None);
        assert!(tip.contains("Claude 5h: 72% (3h00m)"), "{tip}");
        assert!(tip.contains("Today: 18.4M tok · 14.2K tok/min"), "{tip}");
        Ok(())
    }

    #[test]
    fn spend_coordinator_requires_fresh_scan_when_switching_to_expired_or_prior_day_period()
    -> Result<(), Box<dyn std::error::Error>> {
        let coord = super::SpendCoordinator::new();
        let t0 = std::time::Instant::now();

        // 1. Seed 30d with an earlier Today reading and active burn rate on 2026-12-20.
        let s30_old = pace_core::build_spend_snapshot(1_797_768_000, 0, 30, &[])
            .with_recent_tokens_per_min(Some(14_200));
        let super::BeginSpend::Acquired(mut g30) = coord.begin_or_queue(30, false) else {
            return Err("expected 30d guard".into());
        };
        assert!(!g30.commit_and_check_followup(&s30_old, |_, _| {}));

        // 2. Switch to 90d and commit a newer snapshot on 2026-12-20 (idle burn rate).
        let plan_90 = coord.prepare_request_at(
            Some(90),
            false,
            true,
            t0 + Duration::from_secs(1),
            "2026-12-20",
        );
        assert_eq!(plan_90.target_days, 90);
        assert!(plan_90.require_fresh);
        assert_eq!(plan_90.cached, super::CachedSpendHit::MustScan);
        let s90_cur = pace_core::build_spend_snapshot(1_797_768_060, 0, 90, &[]);
        let super::BeginSpend::Acquired(mut g90) = coord.begin_or_queue(90, false) else {
            return Err("expected 90d guard".into());
        };
        assert!(!g90.commit_and_check_followup(&s90_cur, |_, _| {}));

        // 3. Switching back within TTL on the same local date still serves the fresh 30d entry.
        let plan_30_fresh = coord.prepare_request_at(
            Some(30),
            false,
            true,
            t0 + Duration::from_secs(5),
            "2026-12-20",
        );
        assert_eq!(
            plan_30_fresh.cached,
            super::CachedSpendHit::Fresh(Box::new(s30_old.clone()))
        );

        // Return to 90d while fresh, then advance past SPEND_FRESH_COALESCE TTL.
        let _ = coord.prepare_request_at(
            Some(90),
            false,
            true,
            t0 + Duration::from_secs(6),
            "2026-12-20",
        );
        let expired_now = t0 + super::SPEND_FRESH_COALESCE + Duration::from_secs(5);

        // 4. Switching back to expired inactive 30d (even with wait_for_fresh=false) MUST require a
        // fresh scan and evict the stale 30d snapshot so neither this caller nor any concurrent
        // caller can publish stale Today / burn rate while scanning.
        let plan_30_expired =
            coord.prepare_request_at(Some(30), false, false, expired_now, "2026-12-20");
        assert_eq!(plan_30_expired.target_days, 30);
        assert!(plan_30_expired.require_fresh);
        assert_eq!(plan_30_expired.cached, super::CachedSpendHit::MustScan);
        assert!(coord.latest(30).is_none());
        let concurrent_popover =
            coord.prepare_request_at(None, false, false, expired_now, "2026-12-20");
        assert_eq!(concurrent_popover.target_days, 30);
        assert_eq!(concurrent_popover.cached, super::CachedSpendHit::MustScan);
        // Tray latest_any remains populated with the latest committed 90d scan until 30d finishes.
        assert_eq!(coord.latest_any().map(|s| s.window_days), Some(90));

        // 5. Staying on the already-active 90d period past TTL on the SAME local date still allows
        // StaleToday fast return + background refresh when wait_for_fresh=false.
        let _ = coord.prepare_request_at(
            Some(90),
            false,
            false,
            t0 + Duration::from_secs(7),
            "2026-12-20",
        );
        let active_same_day =
            coord.prepare_request_at(None, false, false, expired_now, "2026-12-20");
        assert_eq!(active_same_day.target_days, 90);
        assert!(!active_same_day.require_fresh);
        assert_eq!(
            active_same_day.cached,
            super::CachedSpendHit::StaleToday(Box::new(s90_cur))
        );

        // 6. Crossing local midnight invalidates cached snapshots even within the 15s TTL — both
        // when switching back to an inactive period and when polling the active period.
        let super::BeginSpend::Acquired(mut g30_b) = coord.begin_or_queue(30, false) else {
            return Err("expected second 30d guard".into());
        };
        assert!(!g30_b.commit_and_check_followup(&s30_old, |_, _| {}));
        let rollover_now = t0 + Duration::from_secs(2);
        let plan_rollover_switch =
            coord.prepare_request_at(Some(30), false, false, rollover_now, "2026-12-21");
        assert_eq!(plan_rollover_switch.cached, super::CachedSpendHit::MustScan);
        assert!(coord.latest(30).is_none());

        let plan_rollover_active =
            coord.prepare_request_at(None, false, false, rollover_now, "2026-12-21");
        assert_eq!(plan_rollover_active.cached, super::CachedSpendHit::MustScan);
        Ok(())
    }

    fn make_active_tray_provider(
        id: pace_core::ProviderId,
        display_name: &str,
        short_code: &str,
        now: u64,
        specs: &[(pace_core::WindowKind, f64, f64, pace_core::WindowDuration)],
    ) -> Result<pace_core::ProviderSnapshot, Box<dyn std::error::Error>> {
        let mut windows = Vec::with_capacity(specs.len());
        for &(kind, used, elapsed, dur) in specs {
            windows.push(pace_core::make_quota_window(
                kind,
                None,
                pace_core::Ratio::new(used)?,
                Some(pace_core::Ratio::new(elapsed)?),
                dur,
                Some(now),
                None,
                None,
            ));
        }
        Ok(pace_core::ProviderSnapshot {
            id,
            display_name: pace_core::NonEmptyLabel::new(display_name)?,
            short_code: pace_core::NonEmptyLabel::new(short_code)?,
            account_label: None,
            account_active: None,
            source_health: pace_core::SourceHealth::LiveLocal,
            detected_path: None,
            state: pace_core::ProviderState::Active {
                plan_label: pace_core::NonEmptyLabel::new(display_name)?,
                windows,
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

    fn make_tray_test_spend(
        now: u64,
    ) -> Result<pace_core::SpendSnapshot, Box<dyn std::error::Error>> {
        let spend_entries = [
            make_tray_spend_entry(
                pace_core::ProviderId::ClaudePro,
                "claude-sonnet-4-6",
                1_000_000,
                200_000,
                9_400_000,
            )?,
            make_tray_spend_entry(
                pace_core::ProviderId::ChatGptPlus,
                "gpt-5.4",
                2_000_000,
                400_000,
                5_430_000,
            )?,
        ];
        Ok(pace_core::build_spend_snapshot(now, 0, 30, &spend_entries)
            .with_recent_tokens_per_min(Some(14_200)))
    }

    #[test]
    fn tray_tooltip_prioritizes_exhausted_bottleneck_and_anomalies_within_windows_128_utf16_budget()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000;
        let spend = make_tray_test_spend(now)?;
        let r5h = pace_core::WindowDuration::ROLLING_5H;
        let w7d = pace_core::WindowDuration::WEEKLY_7D;
        let claude = make_active_tray_provider(
            pace_core::ProviderId::ClaudePro,
            "Claude Pro",
            "Claude",
            now,
            &[
                (pace_core::WindowKind::Rolling5h, 0.20, 0.50, r5h),
                (pace_core::WindowKind::Weekly7d, 0.30, 0.50, w7d),
            ],
        )?;
        let codex = make_active_tray_provider(
            pace_core::ProviderId::ChatGptPlus,
            "ChatGPT Plus",
            "Codex",
            now,
            &[
                (pace_core::WindowKind::Rolling5h, 0.25, 0.50, r5h),
                (pace_core::WindowKind::Weekly7d, 0.40, 0.50, w7d),
            ],
        )?;
        let grok_exhausted = make_active_tray_provider(
            pace_core::ProviderId::GrokUltra,
            "Grok Ultra",
            "Grok",
            now,
            &[(pace_core::WindowKind::Rolling5h, 1.0, 0.60, r5h)],
        )?;

        // Four healthy Claude/Codex lines precede an exhausted Grok line with show_tray_tokens=true:
        // Windows 127 UTF-16 unit cap must prioritize Grok (exhausted) first and keep the opted-in
        // token summary completely intact.
        let dash = pace_core::build_dashboard(
            now,
            vec![claude.clone(), codex.clone(), grok_exhausted.clone()],
        );
        let win_exhausted = super::format_tray_tooltip_for_focus(
            &dash,
            TrayFocus::Auto,
            Some(&spend),
            Some(super::WINDOWS_TRAY_TOOLTIP_MAX_UTF16),
        );
        assert!(
            win_exhausted.encode_utf16().count() <= super::WINDOWS_TRAY_TOOLTIP_MAX_UTF16,
            "Windows tooltip exceeded 127 UTF-16 units: len={} tip={win_exhausted:?}",
            win_exhausted.encode_utf16().count()
        );
        assert!(
            win_exhausted.starts_with("Grok 5h: 100% (2h00m)\n"),
            "exhausted Grok bottleneck must appear first: {win_exhausted:?}"
        );
        assert!(
            win_exhausted.ends_with("\nToday: 18.4M tok · 14.2K tok/min"),
            "opted-in token summary must survive intact: {win_exhausted:?}"
        );

        // When a verbose degraded anomaly also competes within 127 UTF-16 units, BOTH the
        // exhausted bottleneck and degraded summary survive ahead of supplementary lines.
        let opencode_degraded = pace_core::ProviderSnapshot {
            id: pace_core::ProviderId::OpenCodeGo,
            display_name: pace_core::NonEmptyLabel::new("OpenCode Go")?,
            short_code: pace_core::NonEmptyLabel::new("OpenCode")?,
            account_label: None,
            account_active: None,
            source_health: pace_core::SourceHealth::ParseError,
            detected_path: None,
            state: pace_core::ProviderState::Degraded {
                reason: pace_core::NonEmptyLabel::new(
                    "Web telemetry expired — sign in again from Settings",
                )?,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };
        let dash_with_degraded =
            pace_core::build_dashboard(now, vec![claude, codex, opencode_degraded, grok_exhausted]);
        let win_with_degraded = super::format_tray_tooltip_for_focus(
            &dash_with_degraded,
            TrayFocus::Auto,
            Some(&spend),
            Some(super::WINDOWS_TRAY_TOOLTIP_MAX_UTF16),
        );
        assert!(
            win_with_degraded.encode_utf16().count() <= super::WINDOWS_TRAY_TOOLTIP_MAX_UTF16,
            "Windows tooltip with degraded anomaly exceeded 127 UTF-16 units: {win_with_degraded:?}"
        );
        assert!(
            win_with_degraded.starts_with("Grok 5h: 100% (2h00m)\n! 1 deg (OpenCode)\n"),
            "bottleneck and degraded summary must precede supplementary lines: {win_with_degraded:?}"
        );
        assert!(
            win_with_degraded.ends_with("\nToday: 18.4M tok · 14.2K tok/min"),
            "opted-in token summary must survive intact with degraded anomaly: {win_with_degraded:?}"
        );
        Ok(())
    }

    #[test]
    fn tray_tooltip_truncates_single_long_emoji_degraded_line_within_windows_budget()
    -> Result<(), Box<dyn std::error::Error>> {
        let now = 1_797_768_000;
        let spend = make_tray_test_spend(now)?;
        let long_reason = format!("{}🚀{}", "x".repeat(88), "y".repeat(60));
        let dash_long_single = pace_core::build_dashboard(
            now,
            vec![pace_core::ProviderSnapshot {
                id: pace_core::ProviderId::ClaudePro,
                display_name: pace_core::NonEmptyLabel::new("Claude Pro")?,
                short_code: pace_core::NonEmptyLabel::new("Claude")?,
                account_label: None,
                account_active: None,
                source_health: pace_core::SourceHealth::ParseError,
                detected_path: None,
                state: pace_core::ProviderState::Degraded {
                    reason: pace_core::NonEmptyLabel::new(long_reason)?,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: None,
                credit_balances: Vec::new(),
            }],
        );
        let win_single = super::format_tray_tooltip_for_focus(
            &dash_long_single,
            TrayFocus::Provider(ProviderId::ClaudePro),
            Some(&spend),
            Some(super::WINDOWS_TRAY_TOOLTIP_MAX_UTF16),
        );
        assert!(
            win_single.encode_utf16().count() <= super::WINDOWS_TRAY_TOOLTIP_MAX_UTF16,
            "single-line Windows tooltip exceeded 127 UTF-16 units: {win_single:?}"
        );
        assert!(
            win_single.starts_with("! Claude degraded: "),
            "single degraded line prefix should survive truncation: {win_single:?}"
        );
        assert!(
            win_single.ends_with("…\nToday: 10.6M tok"),
            "pinned token summary must survive single-line truncation: {win_single:?}"
        );
        Ok(())
    }

    #[test]
    fn tray_spend_drops_prior_day_and_clears_stale_recent_rate()
    -> Result<(), Box<dyn std::error::Error>> {
        let coord = super::SpendCoordinator::new();
        let captured_unix = 1_797_768_000;
        let spend = make_tray_test_spend(captured_unix)?;
        assert_eq!(spend.today_date, "2026-12-20");
        assert_eq!(spend.recent_tokens_per_min, Some(14_200));

        let t_before = std::time::Instant::now();
        let super::BeginSpend::Acquired(mut guard) = coord.begin_or_queue(30, false) else {
            return Err("expected spend guard".into());
        };
        assert!(!guard.commit_and_check_followup(&spend, |_, _| {}));
        let t_after = std::time::Instant::now();

        let claude = make_active_tray_provider(
            pace_core::ProviderId::ClaudePro,
            "Claude Pro",
            "Claude",
            captured_unix,
            &[(
                pace_core::WindowKind::Rolling5h,
                0.72,
                0.40,
                pace_core::WindowDuration::ROLLING_5H,
            )],
        )?;
        let dash = pace_core::build_dashboard(captured_unix, vec![claude]);

        // Within the 5-minute window (including the exact 300s wall-clock boundary) on the same
        // date, both today's token total and active rate remain intact.
        let at_boundary = coord
            .latest_for_tray_at(
                t_before + Duration::from_secs(pace_core::RECENT_RATE_WINDOW_SECS),
                captured_unix + pace_core::RECENT_RATE_WINDOW_SECS,
                "2026-12-20",
            )
            .ok_or("expected same-day spend at 5m boundary")?;
        assert_eq!(at_boundary.recent_tokens_per_min, Some(14_200));

        // Small backward NTP skew (-5s) does not spuriously clear recent_tokens_per_min.
        let ntp_back = coord
            .latest_for_tray_at(
                t_before + Duration::from_secs(5),
                captured_unix - 5,
                "2026-12-20",
            )
            .ok_or("expected same-day spend on small NTP skew")?;
        assert_eq!(ntp_back.recent_tokens_per_min, Some(14_200));

        // Waking from sleep on the same date (wall clock jumped > 5m while monotonic barely moved):
        // keep today's token total in title & tooltip, but clear pre-sleep tok/min.
        let after_sleep = coord
            .latest_for_tray_at(
                t_before + Duration::from_secs(2),
                captured_unix + pace_core::RECENT_RATE_WINDOW_SECS + 1,
                "2026-12-20",
            )
            .ok_or("expected same-day spend after sleep")?;
        assert_eq!(after_sleep.recent_tokens_per_min, None);
        let sleep_title = super::format_tray_title_with_spend(
            &dash,
            MenuBarDisplay::Percent,
            TrayFocus::Auto,
            &[],
            true,
            Some(&after_sleep),
        );
        assert_eq!(sleep_title, "72% ! · 18.4M tok");
        let sleep_tip =
            super::format_tray_tooltip_for_focus(&dash, TrayFocus::Auto, Some(&after_sleep), None);
        assert!(sleep_tip.contains("Today: 18.4M tok"), "{sleep_tip}");
        assert!(!sleep_tip.contains("tok/min"), "{sleep_tip}");

        // Awake monotonic staleness (> 5m) also clears recent_tokens_per_min even if wall clock
        // barely moved.
        let mono_stale = coord
            .latest_for_tray_at(
                t_after + Duration::from_secs(pace_core::RECENT_RATE_WINDOW_SECS + 1),
                captured_unix + 10,
                "2026-12-20",
            )
            .ok_or("expected same-day spend on monotonic staleness")?;
        assert_eq!(mono_stale.recent_tokens_per_min, None);

        // Large backward wall-clock jump (> 5m) clears recent_tokens_per_min.
        let wall_back = coord
            .latest_for_tray_at(
                t_before + Duration::from_secs(5),
                captured_unix - pace_core::RECENT_RATE_WINDOW_SECS - 1,
                "2026-12-20",
            )
            .ok_or("expected same-day spend on large backward clock jump")?;
        assert_eq!(wall_back.recent_tokens_per_min, None);

        // Local midnight rollover drops yesterday's snapshot completely so tray omits stale Today
        // tokens and rate until the next scan commits the new calendar day.
        let after_midnight = coord.latest_for_tray_at(
            t_before + Duration::from_secs(5),
            captured_unix + 5,
            "2026-12-21",
        );
        assert!(after_midnight.is_none());
        let midnight_title = super::format_tray_title_with_spend(
            &dash,
            MenuBarDisplay::Percent,
            TrayFocus::Auto,
            &[],
            true,
            after_midnight.as_ref(),
        );
        assert_eq!(midnight_title, "72% !");
        let midnight_tip = super::format_tray_tooltip_for_focus(&dash, TrayFocus::Auto, None, None);
        assert!(!midnight_tip.contains("Today:"), "{midnight_tip}");
        assert!(!midnight_tip.contains("tok/min"), "{midnight_tip}");
        Ok(())
    }

    #[test]
    fn custom_menu_bar_rules_format_deterministically_with_fixed_offset_and_sparkline()
    -> Result<(), Box<dyn std::error::Error>> {
        use pace_core::{MenuBarLayoutRule, MenuBarPredicate, MenuBarSeverity, MenuBarToken};

        let now = 1_797_768_000_u64; // 2026-12-20 12:00:00 UTC
        let claude = pace_core::ProviderSnapshot {
            id: pace_core::ProviderId::ClaudePro,
            display_name: pace_core::NonEmptyLabel::new("Claude Pro")?,
            short_code: pace_core::NonEmptyLabel::new("Claude")?,
            account_label: None,
            account_active: None,
            source_health: pace_core::SourceHealth::LiveLocal,
            detected_path: Some("~/.claude".to_owned()),
            state: pace_core::ProviderState::Active {
                plan_label: pace_core::NonEmptyLabel::new("Claude Pro")?,
                windows: vec![pace_core::make_quota_window(
                    pace_core::WindowKind::Rolling5h,
                    None,
                    pace_core::Ratio::new(0.72)?,
                    Some(pace_core::Ratio::new(0.40)?),
                    pace_core::WindowDuration::new(18_000)?,
                    Some(now),
                    None,
                    None,
                )],
                sparkline: vec![10, 25, 50, 75, 100],
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };
        let dash = pace_core::build_dashboard(now, vec![claude]);

        let rules = [
            MenuBarLayoutRule {
                token: MenuBarToken::Pace,
                when: MenuBarPredicate::WhenPaceAtLeast {
                    min_severity: MenuBarSeverity::BurningHot,
                },
            },
            MenuBarLayoutRule {
                token: MenuBarToken::ResetCountdown,
                when: MenuBarPredicate::WhenResetWithinSecs { max_secs: 14_400 },
            },
            MenuBarLayoutRule {
                token: MenuBarToken::ResetAbsolute,
                when: MenuBarPredicate::Always,
            },
            MenuBarLayoutRule {
                token: MenuBarToken::TokensSparkline,
                when: MenuBarPredicate::Always,
            },
        ];

        // Without spend, TokensSparkline falls back to provider sparkline [10, 25, 50, 75, 100].
        // Reset is now + 10_800 = 15:00 UTC; at UTC-5 (-18_000s) -> 10:00.
        let without_spend = super::format_tray_title_with_spend_and_offset(
            &dash,
            MenuBarDisplay::Custom,
            TrayFocus::Auto,
            &rules,
            false,
            None,
            -18_000,
        );
        assert_eq!(without_spend, "72% ▲ · 3h 00m · 10:00 · ▂▃▅▆█");

        // With spend containing Claude daily buckets, TokensSparkline uses spend daily tokens and
        // show_tray_tokens appends today's token total.
        let spend_entries = [make_tray_spend_entry(
            pace_core::ProviderId::ClaudePro,
            "claude-sonnet-4-6",
            1_000_000,
            200_000,
            9_400_000,
        )?];
        let spend = pace_core::build_spend_snapshot(now, 0, 7, &spend_entries);
        let with_spend = super::format_tray_title_with_spend_and_offset(
            &dash,
            MenuBarDisplay::Custom,
            TrayFocus::Provider(ProviderId::ClaudePro),
            &rules,
            true,
            Some(&spend),
            3_600, // UTC+1 -> 16:00
        );
        // 7-day window has 6 zero days followed by 10.6M today -> ▁▁▁▁▁▁█
        assert_eq!(with_spend, "72% ▲ · 3h 00m · 16:00 · ▁▁▁▁▁▁█ · 10.6M tok");

        // When no rules match and no anomalies exist, custom mode produces empty title cleanly.
        let strict_rules = [MenuBarLayoutRule {
            token: MenuBarToken::Pace,
            when: MenuBarPredicate::WhenUsedAtLeast {
                min_used_percent: 90,
            },
        }];
        let quiet = super::format_tray_title_with_spend_and_offset(
            &dash,
            MenuBarDisplay::Custom,
            TrayFocus::Auto,
            &strict_rules,
            false,
            None,
            0,
        );
        assert_eq!(quiet, "");
        Ok(())
    }

    fn make_claude_sibling_snap(
        display: &str,
        account: &str,
        plan: &str,
        active: bool,
        health: pace_core::SourceHealth,
        windows: Vec<pace_core::QuotaWindow>,
        sparkline: Vec<u8>,
    ) -> Result<pace_core::ProviderSnapshot, Box<dyn std::error::Error>> {
        Ok(pace_core::ProviderSnapshot {
            id: pace_core::ProviderId::ClaudePro,
            display_name: pace_core::NonEmptyLabel::new(display)?,
            short_code: pace_core::NonEmptyLabel::new("Claude")?,
            account_label: Some(pace_core::NonEmptyLabel::new(account)?),
            account_active: Some(active),
            source_health: health,
            detected_path: Some("/h/.claude".to_owned()),
            state: pace_core::ProviderState::Active {
                plan_label: pace_core::NonEmptyLabel::new(plan)?,
                windows,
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

    #[test]
    fn pinned_tray_focus_aggregates_sibling_accounts_and_targets_exact_warning()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{
            focus_warning_for_snapshot, format_tray_text_for_focus, format_tray_title,
            format_tray_title_with_spend_and_offset,
        };
        use crate::ui_prefs::{MenuBarDisplay, TrayFocus};
        use pace_core::{
            MenuBarLayoutRule, MenuBarPredicate, MenuBarToken, Ratio, SourceHealth, WindowDuration,
            WindowKind, build_dashboard, make_quota_window,
        };

        let now = 1_765_000_000_u64;
        let personal = make_claude_sibling_snap(
            "Claude Pro",
            "Personal",
            "Claude Pro",
            true,
            SourceHealth::LiveLocal,
            vec![make_quota_window(
                WindowKind::Rolling5h,
                None,
                Ratio::new(0.20)?,
                Some(Ratio::new(0.50)?),
                WindowDuration::ROLLING_5H,
                Some(now),
                None,
                None,
            )],
            vec![10, 20],
        )?;
        let work = make_claude_sibling_snap(
            "Claude Pro",
            "Work",
            "Claude Max",
            false,
            SourceHealth::SnapshotCache,
            vec![make_quota_window(
                WindowKind::Rolling5h,
                None,
                Ratio::new(0.92)?,
                Some(Ratio::new(0.30)?),
                WindowDuration::ROLLING_5H,
                Some(now),
                None,
                None,
            )],
            vec![40, 92],
        )?;
        let dash = build_dashboard(now, vec![personal, work]);

        let pct_title = format_tray_title(
            &dash,
            MenuBarDisplay::Percent,
            TrayFocus::Provider(ProviderId::ClaudePro),
        );
        assert!(pct_title.starts_with("20%"), "got: {pct_title}");
        let (full_title, tooltip) =
            format_tray_text_for_focus(&dash, TrayFocus::Provider(ProviderId::ClaudePro));
        assert!(full_title.starts_with("Claude 20%"), "got: {full_title}");
        assert!(tooltip.contains("Claude (Work) 5h: 92%"), "got: {tooltip}");
        assert!(
            tooltip.contains("Claude (Personal) 5h: 20%"),
            "got: {tooltip}"
        );

        let rules = [MenuBarLayoutRule {
            token: MenuBarToken::Pace,
            when: MenuBarPredicate::Always,
        }];
        let custom_title = format_tray_title_with_spend_and_offset(
            &dash,
            MenuBarDisplay::Custom,
            TrayFocus::Provider(ProviderId::ClaudePro),
            &rules,
            false,
            None,
            0,
        );
        assert!(custom_title.starts_with("20%"), "got: {custom_title}");

        assert!(
            focus_warning_for_snapshot(&dash, TrayFocus::Provider(ProviderId::ClaudePro)).is_none()
        );
        Ok(())
    }

    #[test]
    fn pinned_tray_focus_targets_active_burning_hot_sibling()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::focus_warning_for_snapshot;
        use crate::ui_prefs::TrayFocus;
        use pace_core::{
            NonEmptyLabel, ProviderId, Ratio, SourceHealth, WindowDuration, WindowKind,
            build_dashboard, make_quota_window,
        };

        let now = 1_765_000_000_u64;
        let personal = make_claude_sibling_snap(
            "Claude Pro",
            "Personal",
            "Claude Pro",
            true,
            SourceHealth::LiveLocal,
            vec![make_quota_window(
                WindowKind::Rolling5h,
                None,
                Ratio::new(0.85)?,
                Some(Ratio::new(0.40)?),
                WindowDuration::ROLLING_5H,
                Some(now),
                None,
                None,
            )],
            vec![20, 85],
        )?;
        let work = make_claude_sibling_snap(
            "Claude Pro",
            "Work",
            "Claude Max",
            false,
            SourceHealth::SnapshotCache,
            vec![make_quota_window(
                WindowKind::Rolling5h,
                None,
                Ratio::new(0.95)?,
                Some(Ratio::new(0.30)?),
                WindowDuration::ROLLING_5H,
                Some(now),
                None,
                None,
            )],
            vec![40, 95],
        )?;
        let hot_dash = build_dashboard(now, vec![personal, work]);
        let (payload, warning) =
            focus_warning_for_snapshot(&hot_dash, TrayFocus::Provider(ProviderId::ClaudePro))
                .ok_or("missing active warning")?;
        assert_eq!(payload.account_label.as_deref(), Some("Personal"));
        assert_eq!(payload.used_percent, 85);
        assert_eq!(
            warning.account_label.as_ref().map(NonEmptyLabel::as_str),
            Some("Personal")
        );
        assert_eq!(warning.plan_label.as_str(), "Claude Pro");
        Ok(())
    }

    #[test]
    fn pinned_tray_degraded_active_excludes_exhausted_inactive_sibling()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{
            aggregate_pinned_provider, focus_warning_for_snapshot, tray_bottleneck_for_focus,
        };
        use crate::tray_icon::{PillMeter, extract_tray_meter_state};
        use crate::ui_prefs::TrayFocus;
        use pace_core::{
            NonEmptyLabel, ProviderId, ProviderSnapshot, ProviderState, Ratio, SourceHealth,
            WindowDuration, WindowKind, build_dashboard, make_quota_window,
        };

        let now = 1_765_000_000_u64;
        let degraded_personal = ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: NonEmptyLabel::new("Claude Pro")?,
            short_code: NonEmptyLabel::new("Claude")?,
            account_label: Some(NonEmptyLabel::new("Personal")?),
            account_active: Some(true),
            source_health: SourceHealth::ParseError,
            detected_path: None,
            state: ProviderState::Degraded {
                reason: NonEmptyLabel::new("probe failed")?,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };
        let exhausted_work = make_claude_sibling_snap(
            "Claude Pro",
            "Work",
            "Claude Max",
            false,
            SourceHealth::SnapshotCache,
            vec![make_quota_window(
                WindowKind::Rolling5h,
                None,
                Ratio::ONE,
                Some(Ratio::new(0.40)?),
                WindowDuration::ROLLING_5H,
                Some(now),
                None,
                None,
            )],
            vec![80, 100],
        )?;
        let dash = build_dashboard(now, vec![degraded_personal, exhausted_work]);
        let focus = TrayFocus::Provider(ProviderId::ClaudePro);
        let agg =
            aggregate_pinned_provider(&dash, ProviderId::ClaudePro, now).ok_or("missing agg")?;
        assert!(agg.bottleneck.is_none());
        assert_eq!(agg.degraded_count, 1);
        let meter = extract_tray_meter_state(&dash, focus);
        assert_eq!(meter.top, PillMeter::EMPTY);
        assert_eq!(meter.bottom, PillMeter::EMPTY);
        assert!(tray_bottleneck_for_focus(&dash, focus).is_none());
        assert!(focus_warning_for_snapshot(&dash, focus).is_none());
        assert!(dash.bottleneck.is_none());
        Ok(())
    }

    #[test]
    fn pinned_tray_focus_prefers_active_account_when_idle() -> Result<(), Box<dyn std::error::Error>>
    {
        use super::build_pinned_tooltip_sections;
        use pace_core::{ProviderId, SourceHealth, build_dashboard};

        let now = 1_765_000_000_u64;
        let idle_dash = build_dashboard(
            now,
            vec![
                make_claude_sibling_snap(
                    "Claude Secondary",
                    "Work",
                    "Claude Max",
                    false,
                    SourceHealth::SnapshotCache,
                    vec![],
                    vec![],
                )?,
                make_claude_sibling_snap(
                    "Claude Primary",
                    "Personal",
                    "Claude Pro",
                    true,
                    SourceHealth::LiveLocal,
                    vec![],
                    vec![],
                )?,
            ],
        );
        let idle_sections = build_pinned_tooltip_sections(&idle_dash, ProviderId::ClaudePro);
        assert_eq!(idle_sections.fallback, "Claude Primary — idle");
        Ok(())
    }

    #[test]
    fn pinned_tooltip_surfaces_stale_and_failing_non_bottleneck_sibling_within_windows_budget()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{
            WINDOWS_TRAY_TOOLTIP_MAX_UTF16, build_pinned_tooltip_sections,
            format_tray_tooltip_for_focus, utf16_len,
        };
        use crate::ui_prefs::TrayFocus;
        use pace_core::{
            NonEmptyLabel, ProviderId, Ratio, RefreshAttempt, RefreshAttemptKind, SourceHealth,
            WindowDuration, WindowKind, build_dashboard, make_quota_window,
        };

        let now = 1_765_000_000_u64;
        // Personal is the fresh bottleneck with extra long-labelled supplementary windows that push
        // the total tooltip past Windows' 127 UTF-16 code unit cap.
        let personal = make_claude_sibling_snap(
            "Claude Pro",
            "Personal Workspace Primary Account",
            "Claude Pro",
            true,
            SourceHealth::LiveLocal,
            vec![
                make_quota_window(
                    WindowKind::Rolling5h,
                    Some(NonEmptyLabel::new("Primary Compute Pool")?),
                    Ratio::ONE,
                    Some(Ratio::new(0.40)?),
                    WindowDuration::ROLLING_5H,
                    Some(now),
                    None,
                    None,
                ),
                make_quota_window(
                    WindowKind::Weekly7d,
                    Some(NonEmptyLabel::new("Extended Weekly Pool")?),
                    Ratio::new(0.45)?,
                    Some(Ratio::new(0.50)?),
                    WindowDuration::WEEKLY_7D,
                    Some(now),
                    None,
                    None,
                ),
            ],
            vec![50, 100],
        )?;
        // Work is a non-bottleneck Active sibling with a non-stale refresh failure.
        let mut work = make_claude_sibling_snap(
            "Claude Pro",
            "Work Enterprise Secondary Account",
            "Claude Max",
            false,
            SourceHealth::SnapshotCache,
            vec![make_quota_window(
                WindowKind::Rolling5h,
                Some(NonEmptyLabel::new("Enterprise Pool")?),
                Ratio::new(0.20)?,
                Some(Ratio::new(0.50)?),
                WindowDuration::ROLLING_5H,
                Some(now),
                None,
                None,
            )],
            vec![10, 20],
        )?;
        work.last_attempt = Some(RefreshAttempt {
            kind: RefreshAttemptKind::AuthExpired,
            attempted_at_unix_secs: now,
            detail: Some(NonEmptyLabel::new("OAuth token expired")?),
            retry_after_unix_secs: None,
        });

        let dash = build_dashboard(now, vec![personal, work]);
        let sections = build_pinned_tooltip_sections(&dash, ProviderId::ClaudePro);
        assert!(
            sections
                .anomalies
                .iter()
                .any(|line| line.contains("Work Enterprise Secondary Account")
                    && line.contains("[auth-expired]")),
            "expected Work sibling in anomalies, got: {:?}",
            sections.anomalies
        );
        assert_eq!(
            sections.anomaly_summary.as_deref(),
            Some("! 1 attn (Claude)")
        );

        let win_tip = format_tray_tooltip_for_focus(
            &dash,
            TrayFocus::Provider(ProviderId::ClaudePro),
            None,
            Some(WINDOWS_TRAY_TOOLTIP_MAX_UTF16),
        );
        assert!(
            utf16_len(&win_tip) <= WINDOWS_TRAY_TOOLTIP_MAX_UTF16,
            "exceeded 127 UTF-16 units: len={} tip={win_tip:?}",
            utf16_len(&win_tip)
        );
        assert!(
            win_tip.contains("[auth-expired]") || win_tip.contains("! 1 attn (Claude)"),
            "expected sibling failure or compact anomaly summary within Windows 127 UTF-16 budget, got: {win_tip:?}"
        );
        Ok(())
    }

    #[test]
    fn multi_account_degraded_sibling_includes_account_label_in_pinned_and_auto_tooltips()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{build_auto_tooltip_sections, build_pinned_tooltip_sections};
        let now = 1_765_000_000_u64;
        let personal = make_claude_sibling_snap(
            "Claude Pro",
            "Personal",
            "Claude Pro",
            true,
            SourceHealth::LiveLocal,
            vec![make_quota_window(
                WindowKind::Rolling5h,
                None,
                Ratio::new(0.25)?,
                Some(Ratio::new(0.40)?),
                WindowDuration::ROLLING_5H,
                Some(now),
                None,
                None,
            )],
            vec![25],
        )?;
        let degraded_work = pace_core::ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: NonEmptyLabel::new("Claude Pro")?,
            short_code: NonEmptyLabel::new("Claude")?,
            account_label: Some(NonEmptyLabel::new("Work")?),
            account_active: Some(false),
            source_health: SourceHealth::ParseError,
            detected_path: None,
            state: ProviderState::Degraded {
                reason: NonEmptyLabel::new("expired cache")?,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: None,
            credit_balances: Vec::new(),
        };
        let dash = build_dashboard(now, vec![personal, degraded_work]);
        let pinned = build_pinned_tooltip_sections(&dash, ProviderId::ClaudePro);
        let auto = build_auto_tooltip_sections(&dash);
        assert!(
            pinned
                .anomalies
                .iter()
                .any(|l| l == "! Claude (Work) degraded: expired cache"),
            "pinned anomalies: {:?}",
            pinned.anomalies
        );
        assert!(
            auto.anomalies
                .iter()
                .any(|l| l == "! Claude (Work) degraded: expired cache"),
            "auto anomalies: {:?}",
            auto.anomalies
        );
        Ok(())
    }

    #[test]
    fn balance_only_provider_renders_in_auto_pinned_tooltips_and_tray_title()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::{build_auto_tooltip_sections, build_pinned_tooltip_sections, format_tray_text};
        let now = 1_765_000_000_u64;
        let bal_zero_usd =
            pace_core::CreditBalanceEntry::new("USD", Some(0.0), None, None, None, Some(now))?;
        let bal_cny =
            pace_core::CreditBalanceEntry::new("CNY", Some(50.0), None, None, None, Some(now))?;
        let ds = pace_core::ProviderSnapshot {
            id: ProviderId::DeepSeek,
            display_name: NonEmptyLabel::new("DeepSeek")?,
            short_code: NonEmptyLabel::new("DeepSeek")?,
            account_label: Some(NonEmptyLabel::new("default")?),
            account_active: None,
            source_health: SourceHealth::LiveApi,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("DeepSeek")?,
                windows: Vec::new(),
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: Some(pace_core::QuotaModel::CreditBalance),
            credit_balances: vec![bal_zero_usd, bal_cny],
        };
        let dash = build_dashboard(now, vec![ds]);
        let (title, tooltip) = format_tray_text(&dash);
        assert_eq!(title, "DeepSeek ¥50.00 CNY");
        assert!(tooltip.contains("¥50.00 CNY"), "{tooltip}");
        assert!(!tooltip.contains("no active AI providers"), "{tooltip}");
        let (pinned_title, _) = crate::format_tray_text_for_focus(
            &dash,
            crate::ui_prefs::TrayFocus::Provider(ProviderId::DeepSeek),
        );
        assert_eq!(pinned_title, "DeepSeek ¥50.00 CNY");
        let auto = build_auto_tooltip_sections(&dash).render_full();
        let pinned = build_pinned_tooltip_sections(&dash, ProviderId::DeepSeek).render_full();
        assert!(auto.contains("¥50.00 CNY"), "{auto}");
        assert!(pinned.contains("¥50.00 CNY"), "{pinned}");
        assert!(!pinned.contains("idle"), "{pinned}");
        Ok(())
    }

    #[test]
    fn verified_only_openrouter_skips_to_deepseek_and_abs_balance_reset_shows_countdown()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::format_tray_text;
        let now = 1_765_000_000_u64;
        let verified_or = pace_core::ProviderSnapshot {
            id: ProviderId::OpenRouter,
            display_name: NonEmptyLabel::new("OpenRouter")?,
            short_code: NonEmptyLabel::new("OpenRouter")?,
            account_label: Some(NonEmptyLabel::new("default")?),
            account_active: None,
            source_health: SourceHealth::LiveApi,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("OpenRouter")?,
                windows: Vec::new(),
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: Some(pace_core::QuotaModel::CreditBalance),
            credit_balances: pace_core::CreditBalanceEntry::new(
                "USD",
                None,
                None,
                None,
                Some(NonEmptyLabel::new("Key verified")?),
                Some(now),
            )
            .into_iter()
            .collect(),
        };
        let ds = pace_core::ProviderSnapshot {
            id: ProviderId::DeepSeek,
            display_name: NonEmptyLabel::new("DeepSeek")?,
            short_code: NonEmptyLabel::new("DeepSeek")?,
            account_label: Some(NonEmptyLabel::new("default")?),
            account_active: None,
            source_health: SourceHealth::LiveApi,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("DeepSeek")?,
                windows: Vec::new(),
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: Some(pace_core::QuotaModel::CreditBalance),
            credit_balances: vec![
                pace_core::CreditBalanceEntry::new("USD", Some(0.0), None, None, None, Some(now))?,
                pace_core::CreditBalanceEntry::new("CNY", Some(50.0), None, None, None, Some(now))?,
            ],
        };
        let dash = build_dashboard(now, vec![verified_or, ds]);
        assert_eq!(format_tray_text(&dash).0, "DeepSeek ¥50.00 CNY");

        let ts_win = pace_core::make_quota_window(
            WindowKind::Balance,
            Some(NonEmptyLabel::new("Key limit")?),
            pace_core::Ratio::clamped(0.25)?,
            None,
            WindowDuration::MONTHLY_30D,
            Some(now),
            None,
            None,
        )
        .with_resets_at(Some(now + 7200));
        let or_abs = pace_core::ProviderSnapshot {
            id: ProviderId::OpenRouter,
            display_name: NonEmptyLabel::new("OpenRouter")?,
            short_code: NonEmptyLabel::new("OpenRouter")?,
            account_label: Some(NonEmptyLabel::new("default")?),
            account_active: None,
            source_health: SourceHealth::LiveApi,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("OpenRouter")?,
                windows: vec![ts_win],
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: Some(pace_core::QuotaModel::CreditBalance),
            credit_balances: Vec::new(),
        };
        let abs_dash = build_dashboard(now, vec![or_abs]);
        let (abs_title, abs_tip) = format_tray_text(&abs_dash);
        assert!(abs_title.contains("2h"), "{abs_title}");
        assert!(abs_tip.contains("2h"), "{abs_tip}");
        Ok(())
    }

    #[test]
    fn pinned_focus_and_tooltip_rank_against_eval_now() -> Result<(), Box<dyn std::error::Error>> {
        let t0 = 1_765_000_000_u64;
        let api_win = pace_core::make_quota_window(
            WindowKind::Balance,
            Some(NonEmptyLabel::new("Key limit")?),
            pace_core::Ratio::ONE,
            None,
            WindowDuration::MONTHLY_30D,
            Some(t0),
            None,
            None,
        )
        .with_resets_at(Some(t0 + 120));
        let mut daily_win = pace_core::make_quota_window(
            WindowKind::DailyApi,
            Some(NonEmptyLabel::new("Daily")?),
            pace_core::Ratio::ONE,
            Some(pace_core::Ratio::from_parts(86_400 - 90, 86_400)?),
            WindowDuration::DAILY_24H,
            Some(t0),
            None,
            None,
        )
        .with_resets_at(Some(t0 + 150));
        daily_win.resets_in_secs = Some(90);
        assert_eq!(daily_win.resets_in_secs, Some(90));
        let mk_or =
            |acct: &str, active: bool, win: pace_core::QuotaWindow| pace_core::ProviderSnapshot {
                id: ProviderId::OpenRouter,
                display_name: NonEmptyLabel::new("OpenRouter").unwrap_or_else(|_| unreachable!()),
                short_code: NonEmptyLabel::new("OpenRouter").unwrap_or_else(|_| unreachable!()),
                account_label: Some(NonEmptyLabel::new(acct).unwrap_or_else(|_| unreachable!())),
                account_active: Some(active),
                source_health: SourceHealth::LiveApi,
                detected_path: None,
                state: ProviderState::Active {
                    plan_label: NonEmptyLabel::new("OpenRouter").unwrap_or_else(|_| unreachable!()),
                    windows: vec![win],
                    sparkline: Vec::new(),
                    allowance_history: Vec::new(),
                    top_attribution: None,
                },
                last_attempt: None,
                reset_tokens: None,
                quota_model: Some(pace_core::QuotaModel::CreditBalance),
                credit_balances: Vec::new(),
            };
        let mut dash = build_dashboard(
            t0,
            vec![
                mk_or("api", true, api_win.clone()),
                mk_or("cached", true, daily_win.clone()),
            ],
        );
        // At capture time t0, api (120s) outranks cached (90s).
        let at_capture = pace_core::select_bottleneck_evaluated_at(t0, t0, &dash.providers)
            .ok_or("missing capture bottleneck")?;
        assert_eq!(
            at_capture.account_label.as_ref().map(NonEmptyLabel::as_str),
            Some("api")
        );
        dash.evaluated_at_unix_secs = Some(t0 + 60);
        // At eval_now t0+60, cached (90s) outranks api (60s).
        let focus = crate::ui_prefs::TrayFocus::Provider(ProviderId::OpenRouter);
        let agg = super::aggregate_pinned_provider(&dash, ProviderId::OpenRouter, t0 + 60)
            .ok_or("missing agg")?;
        assert_eq!(
            agg.bottleneck
                .as_ref()
                .and_then(|b| b.account_label.as_ref().map(NonEmptyLabel::as_str)),
            Some("cached")
        );
        let (payload, _) =
            super::focus_warning_for_snapshot(&dash, focus).ok_or("missing focus warning")?;
        assert_eq!(payload.account_label.as_deref(), Some("cached"));
        assert_eq!(payload.window_kind, WindowKind::DailyApi);

        let mut single_prov = mk_or("api", true, api_win.clone());
        if let ProviderState::Active { windows, .. } = &mut single_prov.state {
            windows.push(daily_win.clone());
        }
        let mut single_dash = build_dashboard(t0, vec![single_prov]);
        single_dash.evaluated_at_unix_secs = Some(t0 + 60);
        assert_eq!(
            super::find_provider_limiting_window_idx(
                &single_dash,
                &single_dash.providers[0],
                &[api_win, daily_win]
            ),
            Some(1)
        );
        Ok(())
    }

    #[test]
    fn balance_only_tray_titles_keep_account_identity() {
        let t0 = 1_765_000_000_u64;
        let mk_ds = |acct: &str, active: bool, amt: f64| pace_core::ProviderSnapshot {
            id: ProviderId::DeepSeek,
            display_name: NonEmptyLabel::new("DeepSeek").unwrap_or_else(|_| unreachable!()),
            short_code: NonEmptyLabel::new("DeepSeek").unwrap_or_else(|_| unreachable!()),
            account_label: Some(NonEmptyLabel::new(acct).unwrap_or_else(|_| unreachable!())),
            account_active: Some(active),
            source_health: SourceHealth::LiveApi,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("DeepSeek").unwrap_or_else(|_| unreachable!()),
                windows: Vec::new(),
                sparkline: Vec::new(),
                allowance_history: Vec::new(),
                top_attribution: None,
            },
            last_attempt: None,
            reset_tokens: None,
            quota_model: Some(pace_core::QuotaModel::CreditBalance),
            credit_balances: pace_core::CreditBalanceEntry::new(
                "USD",
                Some(amt),
                None,
                None,
                None,
                Some(t0),
            )
            .into_iter()
            .collect(),
        };
        let ds_dash = build_dashboard(
            t0,
            vec![mk_ds("personal", true, 5.0), mk_ds("work", false, 10.0)],
        );
        assert_eq!(
            format_tray_text(&ds_dash).0,
            "DeepSeek (personal) $5.00 USD"
        );
        assert_eq!(
            super::format_tray_text_for_focus(
                &ds_dash,
                crate::ui_prefs::TrayFocus::Provider(ProviderId::DeepSeek)
            )
            .0,
            "DeepSeek (personal) $5.00 USD"
        );
    }
}
