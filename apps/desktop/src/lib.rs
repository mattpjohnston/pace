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
    reason = "2026-12-14: crate enforces unreachable_pub so internal module items use pub(super)"
)]
mod web_connectors;

use pace_core::{DashboardSnapshot, FileSystem as _, PaceStatus, ProviderId, ProviderState};
use pace_providers::RealFileSystem;
use pace_providers::setup::{
    ClaudeHookInstallMode, ClaudeHookInstallResult, ClaudeHookStatus, SetupActionResult,
    SetupStatus, bundled_cli_sibling, configure_claude_statusline_with_mode,
    detect_claude_installed, find_pace_in_path, inspect_bundled_cli_status,
    inspect_claude_statusline_at, install_bundled_cli_symlink_in_dirs, is_standard_shell_bin_dir,
    macos_cli_candidate_dirs, resolve_claude_statusline_command,
};
use pace_providers::update::{
    InAppUpdaterPolicyInput, InstallChannel, REPO_RELEASES_URL, UPDATE_CHECK_TTL_SECS,
    UPDATE_ERROR_BACKOFF_SECS, UpdateCheckOutcome, UpdateCheckStatus, UpdateNotice,
    can_self_update_in_app, check_latest_release_cached_status, current_linux_exe_deleted,
    detect_current_install_channel, has_configured_updater_pubkey, is_allowed_release_url,
    is_current_in_app_target_writable, upgrade_guidance,
};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tauri::{
    Emitter, Manager, WindowEvent,
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt as _};
use tauri_plugin_positioner::{Position, WindowExt};
use tauri_plugin_updater::UpdaterExt;

const BLUR_DEBOUNCE: Duration = Duration::from_millis(250);
const POLL_INTERVAL: Duration = Duration::from_secs(30);
const UPDATE_INITIAL_DELAY: Duration = Duration::from_secs(60);
const UPDATE_POLL_INTERVAL: Duration = Duration::from_secs(300);
const SNAPSHOT_FRESH_COALESCE: Duration = Duration::from_secs(5);
const COLD_START_WAIT_TIMEOUT: Duration = Duration::from_secs(20);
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

struct TrayDebounce {
    last_blur: Mutex<Option<Instant>>,
    tray_anchor_seen: AtomicBool,
    last_requested_height: Mutex<f64>,
}

impl TrayDebounce {
    const fn new() -> Self {
        Self {
            last_blur: Mutex::new(None),
            tray_anchor_seen: AtomicBool::new(false),
            last_requested_height: Mutex::new(460.0),
        }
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

    fn has_tray_anchor(&self) -> bool {
        self.tray_anchor_seen.load(Ordering::Acquire)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
struct ProbeStateSnapshot {
    probing: bool,
    seq: u64,
}

struct ProbeState {
    last_snapshot: Option<(Instant, DashboardSnapshot, bool)>,
    in_flight: bool,
    pending_refresh: bool,
    generation: u64,
    state_seq: u64,
}

struct ProbeCoordinator {
    state: Mutex<ProbeState>,
    done_cv: Condvar,
}

struct InFlightGuard<'a> {
    coordinator: &'a ProbeCoordinator,
    completed: bool,
}

impl InFlightGuard<'_> {
    fn publish_snapshot(&self, snapshot: DashboardSnapshot) {
        let mut state = self.coordinator.lock_state();
        state.last_snapshot = Some((Instant::now(), snapshot, true));
    }

    fn finish_published(mut self) {
        let mut state = self.coordinator.lock_state();
        state.in_flight = false;
        state.generation = state.generation.saturating_add(1);
        state.state_seq = state.state_seq.wrapping_add(1);
        drop(state);
        self.completed = true;
        self.coordinator.done_cv.notify_all();
    }

    fn finish(self, snapshot: DashboardSnapshot) {
        self.publish_snapshot(snapshot);
        self.finish_published();
    }
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            let mut state = self.coordinator.lock_state();
            state.in_flight = false;
            // Abandon any queued follow-up on unwind so probings never stay stuck active.
            state.pending_refresh = false;
            state.state_seq = state.state_seq.wrapping_add(1);
            drop(state);
            self.coordinator.done_cv.notify_all();
        }
    }
}

impl ProbeCoordinator {
    const fn new() -> Self {
        Self {
            state: Mutex::new(ProbeState {
                last_snapshot: None,
                in_flight: false,
                pending_refresh: false,
                generation: 0,
                state_seq: 0,
            }),
            done_cv: Condvar::new(),
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, ProbeState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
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

    fn generation(&self) -> u64 {
        self.lock_state().generation
    }

    fn has_pending_refresh(&self) -> bool {
        self.lock_state().pending_refresh
    }

    fn probe_state(&self) -> ProbeStateSnapshot {
        let state = self.lock_state();
        ProbeStateSnapshot {
            probing: state.in_flight || state.pending_refresh,
            seq: state.state_seq,
        }
    }

    #[cfg(test)]
    fn is_probing(&self) -> bool {
        self.probe_state().probing
    }

    fn try_begin_probe(&self) -> Option<InFlightGuard<'_>> {
        let mut state = self.lock_state();
        if state.in_flight {
            return None;
        }
        state.in_flight = true;
        state.pending_refresh = false;
        state.state_seq = state.state_seq.wrapping_add(1);
        drop(state);
        Some(InFlightGuard {
            coordinator: self,
            completed: false,
        })
    }

    fn request_or_begin_probe(&self) -> Option<InFlightGuard<'_>> {
        let mut state = self.lock_state();
        if state.in_flight {
            if !state.pending_refresh {
                state.pending_refresh = true;
                state.state_seq = state.state_seq.wrapping_add(1);
            }
            return None;
        }
        state.in_flight = true;
        state.pending_refresh = false;
        state.state_seq = state.state_seq.wrapping_add(1);
        drop(state);
        Some(InFlightGuard {
            coordinator: self,
            completed: false,
        })
    }

    fn take_pending_probe(&self) -> Option<InFlightGuard<'_>> {
        let mut state = self.lock_state();
        if !state.in_flight && state.pending_refresh {
            state.in_flight = true;
            state.pending_refresh = false;
            state.state_seq = state.state_seq.wrapping_add(1);
            drop(state);
            return Some(InFlightGuard {
                coordinator: self,
                completed: false,
            });
        }
        None
    }

    fn wait_for_in_flight(&self, timeout: Duration) -> Option<DashboardSnapshot> {
        let state = self
            .done_cv
            .wait_timeout_while(self.lock_state(), timeout, |s| s.in_flight)
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0;
        let result = state
            .last_snapshot
            .as_ref()
            .map(|(_, snap, _)| snap.clone());
        drop(state);
        result
    }

    fn wait_for_fresh_snapshot(
        &self,
        prior_generation: u64,
        timeout: Duration,
    ) -> Option<DashboardSnapshot> {
        let state = self
            .done_cv
            .wait_timeout_while(self.lock_state(), timeout, |s| {
                s.in_flight && s.generation <= prior_generation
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
        PaceStatus::OnPace { .. } | PaceStatus::Unknown => "",
    }
}

fn format_provider_tooltip_lines(p: &pace_core::ProviderSnapshot) -> Vec<String> {
    match &p.state {
        ProviderState::Active { windows, .. } => windows
            .iter()
            .map(|w| {
                let pool = w
                    .pool_label
                    .as_ref()
                    .map_or_else(String::new, |lbl| format!("·{lbl}"));
                let reset_part = w.resets_in_secs.map_or_else(String::new, |secs| {
                    format!(" ({})", format_compact_secs(secs))
                });
                format!(
                    "{} {}{}: {}%{reset_part}",
                    p.short_code,
                    w.kind.short_label(),
                    pool,
                    w.used.percent_rounded(),
                )
            })
            .collect(),
        ProviderState::Degraded { reason } => {
            vec![format!("! {} degraded: {reason}", p.short_code)]
        }
        ProviderState::Unconfigured { .. } => Vec::new(),
    }
}

fn format_bottleneck_title(b: &pace_core::BottleneckSummary, degraded_count: u8) -> String {
    let marker = pace_marker(&b.pace);
    let degraded = if degraded_count > 0 {
        format!(" !{degraded_count}")
    } else {
        String::new()
    };
    let reset_suffix = b.resets_in_secs.map_or_else(String::new, |secs| {
        format!(" · {}", format_compact_secs(secs))
    });
    format!(
        "{} {}%{reset_suffix}{marker}{degraded}",
        b.provider_short, b.used_percent,
    )
}

fn format_tray_text(snapshot: &DashboardSnapshot) -> (String, String) {
    let title = snapshot.bottleneck.as_ref().map_or_else(
        || {
            if snapshot.degraded_count > 0 {
                format!("! {} deg", snapshot.degraded_count)
            } else {
                "pace".to_owned()
            }
        },
        |b| format_bottleneck_title(b, snapshot.degraded_count),
    );

    let lines: Vec<String> = snapshot
        .providers
        .iter()
        .flat_map(format_provider_tooltip_lines)
        .collect();
    let tooltip = if lines.is_empty() {
        "pace — no active AI providers configured".to_owned()
    } else {
        lines.join("\n")
    };

    (title, tooltip)
}

fn format_tray_text_for_focus(
    snapshot: &DashboardSnapshot,
    focus: ui_prefs::TrayFocus,
) -> (String, String) {
    let Some(pinned_id) = focus.pinned_provider() else {
        return format_tray_text(snapshot);
    };
    let Some(provider) = snapshot.providers.iter().find(|p| p.id == pinned_id) else {
        return (
            pinned_id.short_code().to_owned(),
            format!("{} — unconfigured", pinned_id.display_name()),
        );
    };
    match &provider.state {
        ProviderState::Active { .. } => {
            let title = pace_core::select_bottleneck(std::slice::from_ref(provider)).map_or_else(
                || provider.short_code.to_string(),
                |b| format_bottleneck_title(&b, 0),
            );
            let lines = format_provider_tooltip_lines(provider);
            let tooltip = if lines.is_empty() {
                format!("{} — idle", provider.display_name)
            } else {
                lines.join("\n")
            };
            (title, tooltip)
        }
        ProviderState::Degraded { reason } => (
            format!("{} !", provider.short_code),
            format!("! {} degraded: {reason}", provider.short_code),
        ),
        ProviderState::Unconfigured { hint } => (
            provider.short_code.to_string(),
            format!("{} — {hint}", provider.display_name),
        ),
    }
}

fn format_tray_title(
    snapshot: &DashboardSnapshot,
    display: ui_prefs::MenuBarDisplay,
    focus: ui_prefs::TrayFocus,
) -> String {
    match display {
        ui_prefs::MenuBarDisplay::IconOnly => String::new(),
        ui_prefs::MenuBarDisplay::Percent => {
            if let Some(pinned_id) = focus.pinned_provider() {
                return snapshot
                    .providers
                    .iter()
                    .find(|p| p.id == pinned_id)
                    .map_or_else(String::new, |p| match &p.state {
                        ProviderState::Active { .. } => {
                            pace_core::select_bottleneck(std::slice::from_ref(p))
                                .map_or_else(String::new, |b| format!("{}%", b.used_percent))
                        }
                        ProviderState::Degraded { .. } => "!1".to_owned(),
                        ProviderState::Unconfigured { .. } => String::new(),
                    });
            }
            match (snapshot.bottleneck.as_ref(), snapshot.degraded_count) {
                (Some(b), 0) => format!("{}%", b.used_percent),
                (Some(b), count) => format!("{}% !{count}", b.used_percent),
                (None, 0) => String::new(),
                (None, count) => format!("!{count}"),
            }
        }
        ui_prefs::MenuBarDisplay::Full => format_tray_text_for_focus(snapshot, focus).0,
    }
}

fn tray_color_mode(app: &tauri::AppHandle) -> tray_icon::TrayIconColorMode {
    if cfg!(target_os = "macos") {
        return tray_icon::TrayIconColorMode::Template;
    }
    let is_light_system = app
        .get_webview_window("main")
        .and_then(|win| win.theme().ok())
        .is_some_and(|theme| theme == tauri::Theme::Light);
    tray_icon::TrayIconColorMode::Monochrome {
        dark_bar: is_light_system,
    }
}

fn apply_tray_widgets_on_main_thread(app: &tauri::AppHandle) {
    let Some(tray) = app.tray_by_id("pace-tray") else {
        return;
    };
    let latest = app.state::<ProbeCoordinator>().latest();
    let prefs_mgr = app.state::<ui_prefs::UiPrefsManager>();
    let display = prefs_mgr.menu_bar_display();
    let focus = prefs_mgr.tray_focus();
    let color_mode = tray_color_mode(app);
    let (meter, tooltip, title) = latest.as_ref().map_or_else(
        || {
            (
                tray_icon::TrayMeterState::IDLE,
                "pace — probing local AI quotas".to_owned(),
                String::new(),
            )
        },
        |snapshot| {
            let (_, tip) = format_tray_text_for_focus(snapshot, focus);
            let title = if ui_prefs::tray_title_supported() {
                format_tray_title(snapshot, display, focus)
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
    guard: InFlightGuard<'_>,
    snapshot: &DashboardSnapshot,
) {
    // Commit the live snapshot before emitting pace://snapshot so concurrent reads never see a stale seed.
    guard.publish_snapshot(snapshot.clone());
    sync_tray_widgets(app);
    let _ = app.emit("pace://snapshot", snapshot);
    guard.finish_published();
    maybe_auto_open_after_probe(app, snapshot);
}

fn run_refresh_loop(app: &tauri::AppHandle, initial_guard: InFlightGuard<'_>) {
    let _notifier = ProbeStateNotifier::start(app);
    let coordinator = app.state::<ProbeCoordinator>();
    // Keep guard declared after _notifier so panic unwinding drops the guard first and notifier emits probing=false.
    let mut current_guard = initial_guard;
    loop {
        let snapshot = pace_providers::probe_local_system_cached(0);
        finish_tray_probe(app, current_guard, &snapshot);
        let Some(next_guard) = coordinator.take_pending_probe() else {
            break;
        };
        current_guard = next_guard;
    }
}

fn run_guarded_probe(app: &tauri::AppHandle, guard: InFlightGuard<'_>) -> DashboardSnapshot {
    let _notifier = ProbeStateNotifier::start(app);
    // Move guard below _notifier so panic unwinding releases in_flight before emitting final probe state.
    let guard = guard;
    let snapshot = pace_providers::probe_local_system_cached(0);
    guard.finish(snapshot.clone());
    sync_tray_widgets(app);
    maybe_auto_open_after_probe(app, &snapshot);
    if app.state::<ProbeCoordinator>().has_pending_refresh() {
        let app_handle = app.clone();
        drop(tauri::async_runtime::spawn_blocking(move || {
            if let Some(pending_guard) = app_handle.state::<ProbeCoordinator>().take_pending_probe()
            {
                run_refresh_loop(&app_handle, pending_guard);
            }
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
    let prior_generation = {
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
        coordinator.generation()
    };

    tauri::async_runtime::spawn_blocking(move || {
        let coordinator = app.state::<ProbeCoordinator>();
        if let Some(guard) = coordinator.try_begin_probe() {
            return Ok(run_guarded_probe(&app, guard));
        }

        if force {
            if let Some(waited) =
                coordinator.wait_for_fresh_snapshot(prior_generation, COLD_START_WAIT_TIMEOUT)
            {
                return Ok(waited);
            }
            if let Some(guard) = coordinator.try_begin_probe() {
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

const fn clamp_popover_height_for_work_area(
    height: f64,
    work_area_logical_height: Option<f64>,
) -> f64 {
    let max_height = match work_area_logical_height {
        Some(avail) if avail.is_finite() => (avail - 32.0).clamp(120.0, 520.0),
        _ => 520.0,
    };
    let min_height = 220.0_f64.min(max_height);
    if height.is_finite() {
        height.clamp(min_height, max_height)
    } else {
        460.0_f64.min(max_height)
    }
}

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

fn apply_popover_size_and_position(
    app: &tauri::AppHandle,
    win: &tauri::WebviewWindow,
    requested_height: f64,
) {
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
    let _ = win.set_size(tauri::Size::Logical(tauri::LogicalSize::new(
        376.0, clamped,
    )));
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
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "2026-12-15: Tauri command extractor requires owned AppHandle"
)]
#[tauri::command]
fn resize_popover(app: tauri::AppHandle, height: f64) {
    app.state::<TrayDebounce>().set_requested_height(height);
    if let Some(win) = app.get_webview_window("main") {
        apply_popover_size_and_position(&app, &win, height);
    }
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "2026-12-10: Tauri command extractor requires owned AppHandle"
)]
#[tauri::command]
fn hide_popover(app: tauri::AppHandle) {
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

#[tauri::command]
async fn set_menu_bar_display(
    app: tauri::AppHandle,
    display: ui_prefs::MenuBarDisplay,
) -> Result<ui_prefs::UiAppearance, String> {
    let persist_app = app.clone();
    let appearance = tauri::async_runtime::spawn_blocking(move || {
        persist_app
            .state::<ui_prefs::UiPrefsManager>()
            .set_menu_bar_display(display)
    })
    .await
    .map_err(|err| format!("failed to join ui-prefs save task: {err}"))??;
    sync_tray_widgets(&app);
    let _ = app.emit("pace://ui-appearance", appearance);
    Ok(appearance)
}

async fn sync_window_material_on_main_thread(
    app: &tauri::AppHandle,
    fallback: ui_prefs::UiAppearance,
) -> ui_prefs::UiAppearance {
    let handle = app.clone();
    let latest = tauri::async_runtime::spawn_blocking(move || {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let main_handle = handle.clone();
        if handle
            .run_on_main_thread(move || {
                let prefs_mgr = main_handle.state::<ui_prefs::UiPrefsManager>();
                let appearance = main_handle.get_webview_window("main").map_or_else(
                    || prefs_mgr.appearance(),
                    |win| {
                        let wants_vibrancy =
                            prefs_mgr.effective_theme() == ui_prefs::host_platform();
                        let applied = if wants_vibrancy {
                            apply_native_window_material(&win)
                        } else {
                            clear_native_window_material(&win);
                            false
                        };
                        prefs_mgr.set_vibrancy(applied)
                    },
                );
                let _ = tx.send(appearance);
            })
            .is_err()
        {
            return fallback;
        }
        rx.recv().unwrap_or(fallback)
    })
    .await
    .unwrap_or(fallback);
    let _ = app.emit("pace://ui-appearance", latest);
    latest
}

#[tauri::command]
async fn set_platform_theme(
    app: tauri::AppHandle,
    theme: ui_prefs::PlatformTheme,
) -> Result<ui_prefs::UiAppearance, String> {
    let persist_app = app.clone();
    let persisted = tauri::async_runtime::spawn_blocking(move || {
        persist_app
            .state::<ui_prefs::UiPrefsManager>()
            .set_platform_theme(theme)
    })
    .await
    .map_err(|err| format!("failed to join ui-prefs save task: {err}"))??;
    Ok(sync_window_material_on_main_thread(&app, persisted).await)
}

#[tauri::command]
async fn set_tray_focus(
    app: tauri::AppHandle,
    focus: ui_prefs::TrayFocus,
) -> Result<ui_prefs::UiAppearance, String> {
    let persist_app = app.clone();
    let appearance = tauri::async_runtime::spawn_blocking(move || {
        persist_app
            .state::<ui_prefs::UiPrefsManager>()
            .set_tray_focus(focus)
    })
    .await
    .map_err(|err| format!("failed to join ui-prefs save task: {err}"))??;
    sync_tray_widgets(&app);
    let _ = app.emit("pace://ui-appearance", appearance);
    Ok(appearance)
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
    pending_open_setup: AtomicBool,
}

impl StartupOnboardingState {
    const fn new(launched_from_autostart: bool) -> Self {
        Self {
            pending_auto_open: AtomicBool::new(!launched_from_autostart),
            pending_open_setup: AtomicBool::new(false),
        }
    }

    fn cancel_auto_open(&self) {
        self.pending_auto_open.store(false, Ordering::Release);
    }

    fn consume_auto_open(&self, active_count: u8, degraded_count: u8) -> bool {
        let should_consider = self.pending_auto_open.swap(false, Ordering::AcqRel);
        should_consider && active_count == 0 && degraded_count == 0
    }

    fn mark_open_setup(&self) {
        self.pending_open_setup.store(true, Ordering::Release);
    }

    fn take_open_setup(&self) -> bool {
        self.pending_open_setup.swap(false, Ordering::AcqRel)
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

#[allow(
    clippy::needless_pass_by_value,
    reason = "2026-12-13: Tauri command extractor requires owned AppHandle"
)]
#[tauri::command]
fn take_pending_open_setup(app: tauri::AppHandle) -> bool {
    app.state::<StartupOnboardingState>().take_open_setup()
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
async fn connect_claude_code(
    app: tauri::AppHandle,
    force: bool,
    chain: Option<bool>,
) -> Result<SetupActionResult, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let fs_handle = RealFileSystem::from_env();
        let Some(home) = fs_handle.home_dir().map(PathBuf::from) else {
            return SetupActionResult {
                ok: false,
                message: "Unable to resolve home directory".to_owned(),
                status: collect_setup_status(&app),
            };
        };
        let path_var = std::env::var_os("PATH");
        let current_exe = std::env::current_exe().ok();
        let cmd = resolve_claude_statusline_command(
            current_exe.as_deref(),
            path_var.as_deref(),
            std::env::consts::OS,
        );
        let mode = if chain.unwrap_or(false) {
            ClaudeHookInstallMode::Chain
        } else if force {
            ClaudeHookInstallMode::Replace
        } else {
            ClaudeHookInstallMode::Safe
        };
        match configure_claude_statusline_with_mode(&home, &cmd, mode) {
            Ok(ClaudeHookInstallResult::Updated { path }) => {
                refresh_async(&app);
                let message = if mode == ClaudeHookInstallMode::Chain {
                    format!(
                        "Chained Claude Code hook (kept existing statusLine) in {}",
                        path.display()
                    )
                } else {
                    format!("Connected Claude Code hook in {}", path.display())
                };
                SetupActionResult {
                    ok: true,
                    message,
                    status: collect_setup_status(&app),
                }
            }
            Ok(ClaudeHookInstallResult::AlreadyConfigured { path }) => {
                refresh_async(&app);
                SetupActionResult {
                    ok: true,
                    message: format!("Claude Code hook already configured in {}", path.display()),
                    status: collect_setup_status(&app),
                }
            }
            Ok(ClaudeHookInstallResult::Conflict {
                existing_command, ..
            }) => SetupActionResult {
                ok: false,
                message: format!(
                    "Existing statusLine hook found ({existing_command}). Click Keep & connect to preserve it alongside pace, or Replace to overwrite."
                ),
                status: collect_setup_status(&app),
            },
            Err(err) => SetupActionResult {
                ok: false,
                message: err,
                status: collect_setup_status(&app),
            },
        }
    })
    .await
    .map_err(|err| format!("Claude Code setup task failed: {err}"))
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
    let setup_item = MenuItem::with_id(app, "setup", "Setup & Preferences", true, None::<&str>)?;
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

fn handle_menu_event(app: &tauri::AppHandle, menu_id: &str) {
    match menu_id {
        "toggle" => toggle_popover(app),
        "refresh" => refresh_async(app),
        "setup" => {
            app.state::<StartupOnboardingState>().mark_open_setup();
            show_popover(app);
            let _ = app.emit("pace://open-setup", ());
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
        "quit" => app.exit(0),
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

fn show_popover(app: &tauri::AppHandle) {
    app.state::<StartupOnboardingState>().cancel_auto_open();
    if let Some(win) = app.get_webview_window("main") {
        let height = app.state::<TrayDebounce>().last_requested_height();
        apply_popover_size_and_position(app, &win, height);
        let _ = win.show();
        let _ = win.set_focus();
    }
}

fn toggle_popover(app: &tauri::AppHandle) {
    app.state::<StartupOnboardingState>().cancel_auto_open();
    let debounce = app.state::<TrayDebounce>();
    if debounce.blurred_recently() {
        return;
    }

    if let Some(win) = app.get_webview_window("main") {
        let visible = win.is_visible().unwrap_or(false);
        if visible {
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
            .request_or_begin_probe()
        {
            run_refresh_loop(&app_handle, guard);
        }
    }));
}

fn refresh_if_idle_async(app: &tauri::AppHandle) {
    let app_handle = app.clone();
    drop(tauri::async_runtime::spawn_blocking(move || {
        let coordinator = app_handle.state::<ProbeCoordinator>();
        if coordinator.cached_if_fresh().is_none()
            && let Some(guard) = coordinator.try_begin_probe()
        {
            run_refresh_loop(&app_handle, guard);
        }
    }));
}

#[cfg(target_os = "macos")]
fn apply_native_window_material(win: &tauri::WebviewWindow) -> bool {
    let _ = window_vibrancy::clear_liquid_glass(win);
    let _ = window_vibrancy::clear_vibrancy(win);
    let glass =
        window_vibrancy::LiquidGlassOptions::new(window_vibrancy::NSGlassEffectViewStyle::Regular)
            .radius(14.0);
    match window_vibrancy::apply_liquid_glass(win, glass) {
        Ok(()) => true,
        Err(window_vibrancy::Error::UnsupportedPlatformVersion(_)) => {
            window_vibrancy::apply_vibrancy(
                win,
                window_vibrancy::NSVisualEffectMaterial::Popover,
                Some(window_vibrancy::NSVisualEffectState::Active),
                Some(14.0),
            )
            .is_ok()
        }
        Err(_) => false,
    }
}

#[cfg(target_os = "macos")]
fn clear_native_window_material(win: &tauri::WebviewWindow) {
    let _ = window_vibrancy::clear_liquid_glass(win);
    let _ = window_vibrancy::clear_vibrancy(win);
}

#[cfg(target_os = "windows")]
fn apply_native_window_material(win: &tauri::WebviewWindow) -> bool {
    let _ = window_vibrancy::clear_mica(win);
    window_vibrancy::apply_mica(win, None).is_ok()
}

#[cfg(target_os = "windows")]
fn clear_native_window_material(win: &tauri::WebviewWindow) {
    let _ = window_vibrancy::clear_mica(win);
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
const fn apply_native_window_material(_win: &tauri::WebviewWindow) -> bool {
    false
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
const fn clear_native_window_material(_win: &tauri::WebviewWindow) {}

fn attach_main_window_events(app: &tauri::App) {
    if let Some(win) = app.get_webview_window("main") {
        let prefs_mgr = app.state::<ui_prefs::UiPrefsManager>();
        let vibrancy = if prefs_mgr.effective_theme() == ui_prefs::host_platform() {
            apply_native_window_material(&win)
        } else {
            clear_native_window_material(&win);
            false
        };
        let initial_appearance = prefs_mgr.set_vibrancy(vibrancy);
        let _ = app.emit("pace://ui-appearance", initial_appearance);
        let win_handle = win.clone();
        let app_handle = app.handle().clone();
        win.on_window_event(move |event| match event {
            WindowEvent::Focused(false) => {
                app_handle.state::<TrayDebounce>().mark_blurred();
                let _ = win_handle.hide();
            }
            WindowEvent::ScaleFactorChanged { .. } => {
                let height = app_handle.state::<TrayDebounce>().last_requested_height();
                apply_popover_size_and_position(&app_handle, &win_handle, height);
            }
            WindowEvent::ThemeChanged(_) => {
                sync_tray_widgets(&app_handle);
            }
            _ => {}
        });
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
        .manage(StartupOnboardingState::new(launched_from_autostart))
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
            hide_popover,
            resize_popover,
            get_ui_appearance,
            set_menu_bar_display,
            set_platform_theme,
            set_tray_focus,
            get_update_notice,
            check_for_updates_now,
            get_update_install_state,
            install_in_app_update,
            get_setup_status,
            take_pending_open_setup,
            set_launch_at_login,
            connect_claude_code,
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
            app.manage(web_connectors::WebConnectorManager::load_or_default(
                &app_data_dir,
            ));
            attach_main_window_events(app);

            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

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
                    let app_handle = tray.app_handle();
                    app_handle.state::<TrayDebounce>().mark_tray_anchor();
                    tauri_plugin_positioner::on_tray_event(app_handle, &event);
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        toggle_popover(app_handle);
                    }
                });

            let _tray = tray_builder.build(app)?;

            let seed = pace_providers::probe_local_instant();
            app.state::<ProbeCoordinator>().seed(seed);
            apply_tray_widgets_on_main_thread(app.handle());

            let poll_app = app.handle().clone();
            thread::spawn(move || {
                loop {
                    if let Some(guard) = poll_app.state::<ProbeCoordinator>().try_begin_probe() {
                        run_refresh_loop(&poll_app, guard);
                    }
                    thread::sleep(POLL_INTERVAL);
                }
            });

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
        InstallChannel, LinuxAutostartBackend, ProbeCoordinator, ProbeStateSnapshot,
        StartupOnboardingState, TrayDebounce, TrayUpdateEntry, UpdateCheckOutcome,
        UpdateCheckStatus, UpdateInstallCoordinator, UpdateInstallState, UpdateNotice, UpdateState,
        cgroup_is_pace_service, clamp_popover_height_for_work_area, clamp_rect_to_work_area,
        compute_update_notice_with, fallback_app_data_dir_with, format_manual_update_check_message,
        format_tray_text, format_tray_title, matches_updater_bundle_type, open_url_command,
        parse_systemctl_is_enabled_output, resolve_updater_pubkey, select_linux_autostart_backend,
        should_check_remote, tray_update_entry,
        ui_prefs::{MenuBarDisplay, TrayFocus},
    };
    use pace_core::{
        NonEmptyLabel, ProviderId, ProviderSnapshot, ProviderState, Ratio, SourceHealth,
        WindowDuration, WindowKind, build_dashboard, make_quota_window,
    };
    use std::time::{Duration, Instant};
    use tauri_plugin_updater::UpdaterExt as _;

    #[test]
    fn startup_onboarding_state_consumes_auto_open_once_and_queues_open_setup() {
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

        assert!(!manual_idle.take_open_setup());
        manual_idle.mark_open_setup();
        assert!(manual_idle.take_open_setup());
        assert!(!manual_idle.take_open_setup());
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
                    source_health: SourceHealth::LiveLocal,
                    detected_path: None,
                    state: ProviderState::Active {
                        plan_label: NonEmptyLabel::fallback(),
                        windows: vec![win],
                        sparkline: vec![20],
                        top_attribution: None,
                    },
                },
                ProviderSnapshot {
                    id: ProviderId::GrokUltra,
                    display_name: NonEmptyLabel::fallback(),
                    short_code: NonEmptyLabel::new("Grok")
                        .unwrap_or_else(|_| NonEmptyLabel::fallback()),
                    source_health: SourceHealth::ParseError,
                    detected_path: None,
                    state: ProviderState::Degraded {
                        reason: NonEmptyLabel::new("timeout")
                            .unwrap_or_else(|_| NonEmptyLabel::fallback()),
                    },
                },
            ],
        );

        let (title, tooltip) = format_tray_text(&snapshot);
        assert_eq!(title, "Claude 20% · 2h30m !1");
        assert_eq!(tooltip, "Claude 5h: 20% (2h30m)\n! Grok degraded: timeout");
    }

    #[test]
    fn tray_text_formats_known_resets_and_burning_hot_marker() {
        let now = 1_765_000_000;
        let win = make_quota_window(
            WindowKind::Rolling5h,
            None,
            Ratio::new(0.72).unwrap_or(Ratio::ZERO),
            Some(Ratio::new(0.40).unwrap_or(Ratio::ZERO)),
            WindowDuration::ROLLING_5H,
            Some(now + 10_800),
            None,
            None,
        );
        let claude = ProviderSnapshot {
            id: ProviderId::ClaudePro,
            display_name: NonEmptyLabel::fallback(),
            short_code: NonEmptyLabel::new("Claude").unwrap_or_else(|_| NonEmptyLabel::fallback()),
            source_health: SourceHealth::LiveLocal,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::fallback(),
                windows: vec![win],
                sparkline: vec![72],
                top_attribution: None,
            },
        };
        let snapshot = build_dashboard(now, vec![claude]);
        let (title, tooltip) = format_tray_text(&snapshot);
        assert_eq!(title, "Claude 72% · 3h00m !");
        assert_eq!(tooltip, "Claude 5h: 72% (3h00m)");
        assert_eq!(
            format_tray_title(&snapshot, MenuBarDisplay::IconOnly, TrayFocus::Auto),
            ""
        );
        assert_eq!(
            format_tray_title(&snapshot, MenuBarDisplay::Percent, TrayFocus::Auto),
            "72%"
        );
        assert_eq!(
            format_tray_title(&snapshot, MenuBarDisplay::Full, TrayFocus::Auto),
            "Claude 72% · 3h00m !"
        );
        assert_eq!(
            format_tray_title(&snapshot, MenuBarDisplay::Percent, TrayFocus::ClaudePro),
            "72%"
        );
        assert_eq!(
            format_tray_title(&snapshot, MenuBarDisplay::Full, TrayFocus::ChatGptPlus),
            "Codex"
        );
        assert_eq!(
            format_tray_title(&snapshot, MenuBarDisplay::Percent, TrayFocus::ChatGptPlus),
            ""
        );

        let mut with_degraded = snapshot;
        with_degraded.degraded_count = 2;
        assert_eq!(
            format_tray_title(&with_degraded, MenuBarDisplay::Percent, TrayFocus::Auto),
            "72% !2"
        );
        assert_eq!(
            format_tray_title(&with_degraded, MenuBarDisplay::Percent, TrayFocus::Overall),
            "72% !2"
        );
        with_degraded.bottleneck = None;
        assert_eq!(
            format_tray_title(&with_degraded, MenuBarDisplay::Percent, TrayFocus::Auto),
            "!2"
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
            source_health: SourceHealth::LiveLocal,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::fallback(),
                windows: vec![weekly, rolling],
                sparkline: vec![80, 60],
                top_attribution: None,
            },
        };
        let snapshot = build_dashboard(now, vec![claude]);
        assert_eq!(
            format_tray_title(&snapshot, MenuBarDisplay::Percent, TrayFocus::ClaudePro),
            format_tray_title(&snapshot, MenuBarDisplay::Percent, TrayFocus::Auto),
        );
        assert_eq!(
            format_tray_title(&snapshot, MenuBarDisplay::Full, TrayFocus::ClaudePro),
            format_tray_title(&snapshot, MenuBarDisplay::Full, TrayFocus::Auto),
        );
        assert_eq!(
            format_tray_title(&snapshot, MenuBarDisplay::Percent, TrayFocus::ClaudePro),
            "60%"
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
            source_health: SourceHealth::LiveLocal,
            detected_path: Some("/Users/matt/.codex".to_owned()),
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("CLI").unwrap_or_else(|_| unreachable!()),
                windows: vec![win],
                sparkline: vec![0, 0, 0],
                top_attribution: None,
            },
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
            source_health: SourceHealth::LiveLocal,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("CLI").unwrap_or_else(|_| unreachable!()),
                windows: vec![exhausted_win],
                sparkline: vec![100],
                top_attribution: None,
            },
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
            source_health: SourceHealth::LiveLocal,
            detected_path: None,
            state: ProviderState::Active {
                plan_label: NonEmptyLabel::new("CLI").unwrap_or_else(|_| unreachable!()),
                windows: vec![idle_win],
                sparkline: vec![0],
                top_attribution: None,
            },
        };
        let grok_degraded = ProviderSnapshot {
            id: ProviderId::GrokUltra,
            display_name: NonEmptyLabel::new("Grok Ultra").unwrap_or_else(|_| unreachable!()),
            short_code: NonEmptyLabel::new("Grok").unwrap_or_else(|_| unreachable!()),
            source_health: SourceHealth::ParseError,
            detected_path: None,
            state: ProviderState::Degraded {
                reason: NonEmptyLabel::new("expired").unwrap_or_else(|_| unreachable!()),
            },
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

    #[test]
    fn probe_coordinator_seed_and_clamp_popover_height_work() {
        assert!((clamp_popover_height_for_work_area(100.0, None) - 220.0).abs() < f64::EPSILON);
        assert!((clamp_popover_height_for_work_area(380.0, None) - 380.0).abs() < f64::EPSILON);
        assert!((clamp_popover_height_for_work_area(900.0, None) - 520.0).abs() < f64::EPSILON);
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
}
