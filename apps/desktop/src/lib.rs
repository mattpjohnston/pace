use pace_core::{DashboardSnapshot, PaceStatus, ProviderState};
use pace_providers::update::{
    InAppUpdaterPolicyInput, InstallChannel, REPO_RELEASES_URL, UPDATE_CHECK_TTL_SECS,
    UPDATE_ERROR_BACKOFF_SECS, UpdateCheckOutcome, UpdateNotice, can_self_update_in_app,
    check_latest_release_cached_status, current_linux_exe_deleted, detect_current_install_channel,
    has_configured_updater_pubkey, is_allowed_release_url, is_current_in_app_target_writable,
    upgrade_guidance,
};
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
use tauri_plugin_positioner::{Position, WindowExt};
use tauri_plugin_updater::UpdaterExt;

const BLUR_DEBOUNCE: Duration = Duration::from_millis(250);
const POLL_INTERVAL: Duration = Duration::from_secs(30);
const UPDATE_INITIAL_DELAY: Duration = Duration::from_secs(60);
const UPDATE_POLL_INTERVAL: Duration = Duration::from_secs(300);
const SNAPSHOT_FRESH_COALESCE: Duration = Duration::from_secs(5);
const COLD_START_WAIT_TIMEOUT: Duration = Duration::from_secs(15);
const MACOS_SIGNED_UPDATER_ENABLED: bool = false;

struct UpdateInstallCoordinator {
    in_flight: Arc<AtomicBool>,
}

struct UpdateInstallGuard {
    in_flight: Arc<AtomicBool>,
}

impl Drop for UpdateInstallGuard {
    fn drop(&mut self) {
        self.in_flight.store(false, Ordering::Release);
    }
}

impl UpdateInstallCoordinator {
    fn new() -> Self {
        Self {
            in_flight: Arc::new(AtomicBool::new(false)),
        }
    }

    fn try_begin(&self) -> Option<UpdateInstallGuard> {
        if self
            .in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            Some(UpdateInstallGuard {
                in_flight: Arc::clone(&self.in_flight),
            })
        } else {
            None
        }
    }
}

struct UpdateState {
    notice: Mutex<Option<UpdateNotice>>,
}

impl UpdateState {
    const fn new() -> Self {
        Self {
            notice: Mutex::new(None),
        }
    }

    fn current(&self) -> Option<UpdateNotice> {
        let guard = self
            .notice
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cloned = guard.clone();
        drop(guard);
        cloned
    }

    fn set_if_changed(&self, next: Option<UpdateNotice>) -> bool {
        let mut guard = self
            .notice
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let changed = *guard != next;
        if changed {
            *guard = next;
        }
        drop(guard);
        changed
    }
}

struct TrayDebounce {
    last_blur: Mutex<Option<Instant>>,
    tray_anchor_seen: AtomicBool,
}

impl TrayDebounce {
    const fn new() -> Self {
        Self {
            last_blur: Mutex::new(None),
            tray_anchor_seen: AtomicBool::new(false),
        }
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

struct ProbeState {
    last_snapshot: Option<(Instant, DashboardSnapshot)>,
    in_flight: bool,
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
    fn finish(mut self, snapshot: DashboardSnapshot) {
        let mut state = self.coordinator.lock_state();
        state.last_snapshot = Some((Instant::now(), snapshot));
        state.in_flight = false;
        drop(state);
        self.completed = true;
        self.coordinator.done_cv.notify_all();
    }
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            let mut state = self.coordinator.lock_state();
            state.in_flight = false;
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
            }),
            done_cv: Condvar::new(),
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, ProbeState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn cached_if_fresh(&self) -> Option<DashboardSnapshot> {
        self.lock_state()
            .last_snapshot
            .as_ref()
            .and_then(|(ts, snap)| (ts.elapsed() < SNAPSHOT_FRESH_COALESCE).then(|| snap.clone()))
    }

    fn latest(&self) -> Option<DashboardSnapshot> {
        self.lock_state()
            .last_snapshot
            .as_ref()
            .map(|(_, snap)| snap.clone())
    }

    fn try_begin_probe(&self) -> Option<InFlightGuard<'_>> {
        let mut state = self.lock_state();
        if state.in_flight {
            return None;
        }
        state.in_flight = true;
        drop(state);
        Some(InFlightGuard {
            coordinator: self,
            completed: false,
        })
    }

    fn wait_for_in_flight(&self, timeout: Duration) -> Option<DashboardSnapshot> {
        let state = self
            .done_cv
            .wait_timeout_while(self.lock_state(), timeout, |s| s.in_flight)
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .0;
        let result = state.last_snapshot.as_ref().map(|(_, snap)| snap.clone());
        drop(state);
        result
    }
}

fn format_compact_secs(secs: Option<u64>) -> String {
    let Some(total) = secs else {
        return "—".to_owned();
    };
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

fn format_tray_text(snapshot: &DashboardSnapshot) -> (String, String) {
    let title = snapshot.bottleneck.as_ref().map_or_else(
        || {
            if snapshot.degraded_count > 0 {
                format!("! {} deg", snapshot.degraded_count)
            } else {
                "pace".to_owned()
            }
        },
        |b| {
            let marker = match b.pace {
                PaceStatus::BurningHot { .. } => " !",
                PaceStatus::Exhausted => " x",
                PaceStatus::OnPace { .. } => "",
                PaceStatus::Unknown => " ?",
            };
            let degraded = if snapshot.degraded_count > 0 {
                format!(" !{}", snapshot.degraded_count)
            } else {
                String::new()
            };
            format!(
                "{} {}% · {}{}{}",
                b.provider_short,
                b.used_percent,
                format_compact_secs(b.resets_in_secs),
                marker,
                degraded
            )
        },
    );

    let mut lines = Vec::new();
    for p in &snapshot.providers {
        match &p.state {
            ProviderState::Active { windows, .. } => {
                for w in windows {
                    let pool = w
                        .pool_label
                        .as_ref()
                        .map_or_else(String::new, |lbl| format!("·{lbl}"));
                    lines.push(format!(
                        "{} {}{}: {}% ({})",
                        p.short_code,
                        w.kind.short_label(),
                        pool,
                        w.used.percent_rounded(),
                        format_compact_secs(w.resets_in_secs)
                    ));
                }
            }
            ProviderState::Degraded { reason } => {
                lines.push(format!("! {} degraded: {reason}", p.short_code));
            }
            ProviderState::Unconfigured { .. } => {}
        }
    }
    let tooltip = if lines.is_empty() {
        "pace — no active AI providers configured".to_owned()
    } else {
        lines.join("\n")
    };

    (title, tooltip)
}

fn update_tray_widgets(app: &tauri::AppHandle, snapshot: &DashboardSnapshot) {
    let (title, tooltip) = format_tray_text(snapshot);
    if let Some(tray) = app.tray_by_id("pace-tray") {
        let _ = tray.set_tooltip(Some(&tooltip));
        let _ = tray.set_title(Some(&title));
    }
}

fn finish_tray_probe(
    app: &tauri::AppHandle,
    guard: InFlightGuard<'_>,
    snapshot: DashboardSnapshot,
) {
    update_tray_widgets(app, &snapshot);
    let _ = app.emit("pace://snapshot", &snapshot);
    guard.finish(snapshot);
}

fn run_guarded_probe(app: &tauri::AppHandle, guard: InFlightGuard<'_>) -> DashboardSnapshot {
    let snapshot = pace_providers::probe_local_system();
    update_tray_widgets(app, &snapshot);
    guard.finish(snapshot.clone());
    snapshot
}

#[tauri::command]
async fn get_dashboard_snapshot(
    app: tauri::AppHandle,
    force: Option<bool>,
) -> Result<DashboardSnapshot, String> {
    let force = force.unwrap_or(false);
    if !force && let Some(fresh) = app.state::<ProbeCoordinator>().cached_if_fresh() {
        return Ok(fresh);
    }

    tauri::async_runtime::spawn_blocking(move || {
        let coordinator = app.state::<ProbeCoordinator>();
        if let Some(guard) = coordinator.try_begin_probe() {
            return run_guarded_probe(&app, guard);
        }

        if !force && let Some(existing) = coordinator.latest() {
            return existing;
        }

        if let Some(waited) = coordinator.wait_for_in_flight(COLD_START_WAIT_TIMEOUT) {
            return waited;
        }

        if let Some(guard) = coordinator.try_begin_probe() {
            return run_guarded_probe(&app, guard);
        }

        coordinator
            .latest()
            .unwrap_or_else(pace_providers::probe_local_system)
    })
    .await
    .map_err(|err| err.to_string())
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
    reason = "2026-12-11: Tauri command extractor requires owned AppHandle"
)]
#[tauri::command]
fn get_update_notice(app: tauri::AppHandle) -> Option<UpdateNotice> {
    app.state::<UpdateState>().current()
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

async fn run_in_app_update(app: &tauri::AppHandle) -> Result<String, String> {
    let Some(install_guard) = app.state::<UpdateInstallCoordinator>().try_begin() else {
        return Ok("Update already in progress".to_owned());
    };
    let channel = detect_current_install_channel();
    if !in_app_update_eligible(app) {
        let guidance = upgrade_guidance(&channel, REPO_RELEASES_URL);
        return Err(format!(
            "in-app update unavailable for {} build; {guidance}",
            channel.display_name()
        ));
    }

    let updater = app
        .updater()
        .map_err(|err| format!("failed to initialize updater: {err}"))?;
    let Some(update) = updater
        .check()
        .await
        .map_err(|err| format!("failed to check signed update manifest: {err}"))?
    else {
        return Ok("Already up to date".to_owned());
    };

    let target_version = update.version.clone();
    update
        .download_and_install(|_, _| {}, || {})
        .await
        .map_err(|err| format!("failed to install signed update: {err}"))?;
    drop(install_guard);

    #[cfg(not(windows))]
    app.request_restart();

    Ok(format!("Installed v{target_version}"))
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "2026-12-11: Tauri command extractor requires owned AppHandle"
)]
#[tauri::command]
async fn install_in_app_update(app: tauri::AppHandle) -> Result<String, String> {
    run_in_app_update(&app).await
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

fn build_tray_menu(
    app: &tauri::AppHandle,
    notice: Option<&UpdateNotice>,
) -> tauri::Result<Menu<tauri::Wry>> {
    let toggle_item = MenuItem::with_id(app, "toggle", "Toggle pace", true, None::<&str>)?;
    let refresh_item = MenuItem::with_id(app, "refresh", "Refresh now", true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&toggle_item, &refresh_item])?;

    if let Some(n) = notice {
        if n.restart_required {
            let restart_item = MenuItem::with_id(
                app,
                "restart-update",
                "Restart pace to finish update",
                true,
                None::<&str>,
            )?;
            menu.append(&restart_item)?;
        } else if n.in_app_update_ready {
            let install_item = MenuItem::with_id(
                app,
                "install-update",
                format!("Install v{} & Restart", n.latest_version),
                true,
                None::<&str>,
            )?;
            menu.append(&install_item)?;
        } else {
            let update_item = MenuItem::with_id(
                app,
                "update-info",
                format!("Update available: v{}", n.latest_version),
                true,
                None::<&str>,
            )?;
            menu.append(&update_item)?;
        }
    }

    menu.append(&quit_item)?;
    Ok(menu)
}

fn rebuild_tray_menu(app: &tauri::AppHandle, notice: Option<&UpdateNotice>) {
    if let Some(tray) = app.tray_by_id("pace-tray")
        && let Ok(menu) = build_tray_menu(app, notice)
    {
        let _ = tray.set_menu(Some(menu));
    }
}

fn handle_menu_event(app: &tauri::AppHandle, menu_id: &str) {
    match menu_id {
        "toggle" => toggle_popover(app),
        "refresh" => refresh_async(app),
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

fn compute_update_notice_with<F>(
    last_remote: &mut Option<UpdateNotice>,
    check_remote: bool,
    linux_exe_deleted: bool,
    channel: &InstallChannel,
    in_app_eligible: bool,
    remote_checker: F,
) -> (Option<UpdateNotice>, Option<bool>)
where
    F: FnOnce() -> UpdateCheckOutcome,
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
        if outcome.checked_ok || outcome.notice.is_some() {
            *last_remote = outcome.notice.map(|mut n| {
                n.in_app_update_ready = in_app_eligible;
                n
            });
        }
        return (last_remote.clone(), Some(outcome.checked_ok));
    }
    (last_remote.clone(), None)
}

fn compute_update_notice(
    last_remote: &mut Option<UpdateNotice>,
    check_remote: bool,
    in_app_eligible: bool,
) -> (Option<UpdateNotice>, Option<bool>) {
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
        let mut last_remote: Option<UpdateNotice> = None;
        let mut last_remote_check: Option<Instant> = None;
        let mut remote_cooldown = Duration::from_secs(UPDATE_CHECK_TTL_SECS);

        loop {
            let check_remote =
                should_check_remote(last_remote_check, Instant::now(), remote_cooldown);
            let (notice, checked_ok) =
                compute_update_notice(&mut last_remote, check_remote, in_app_update_eligible(&app));
            if let Some(ok) = checked_ok {
                last_remote_check = Some(Instant::now());
                remote_cooldown = Duration::from_secs(if ok {
                    UPDATE_CHECK_TTL_SECS
                } else {
                    UPDATE_ERROR_BACKOFF_SECS
                });
            }
            if app.state::<UpdateState>().set_if_changed(notice.clone()) {
                rebuild_tray_menu(&app, notice.as_ref());
                let _ = app.emit("pace://update", &notice);
            }
            thread::sleep(UPDATE_POLL_INTERVAL);
        }
    });
}

fn toggle_popover(app: &tauri::AppHandle) {
    let debounce = app.state::<TrayDebounce>();
    if debounce.blurred_recently() {
        return;
    }

    if let Some(win) = app.get_webview_window("main") {
        let visible = win.is_visible().unwrap_or(false);
        if visible {
            let _ = win.hide();
        } else {
            if debounce.has_tray_anchor() {
                let _ = win.move_window_constrained(Position::TrayCenter);
            } else {
                let _ = win.center();
            }
            let _ = win.show();
            let _ = win.set_focus();
        }
    }
}

fn refresh_async(app: &tauri::AppHandle) {
    let app_handle = app.clone();
    drop(tauri::async_runtime::spawn_blocking(move || {
        if let Some(guard) = app_handle.state::<ProbeCoordinator>().try_begin_probe() {
            let snapshot = pace_providers::probe_local_system();
            finish_tray_probe(&app_handle, guard, snapshot);
        }
    }));
}

/// Boots the Tauri v2 system tray and popover shell.
pub fn run() {
    let mut updater_builder = tauri_plugin_updater::Builder::new();
    if let Some(pubkey) = resolve_updater_pubkey(option_env!("PACE_UPDATER_PUBKEY"), None) {
        updater_builder = updater_builder.pubkey(pubkey);
    }

    let builder = tauri::Builder::default()
        .manage(TrayDebounce::new())
        .manage(ProbeCoordinator::new())
        .manage(UpdateState::new())
        .manage(UpdateInstallCoordinator::new())
        .plugin(tauri_plugin_positioner::init())
        .plugin(updater_builder.build())
        .invoke_handler(tauri::generate_handler![
            get_dashboard_snapshot,
            hide_popover,
            get_update_notice,
            install_in_app_update
        ])
        .setup(|app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            let menu = build_tray_menu(app.handle(), None)?;

            let mut tray_builder = TrayIconBuilder::with_id("pace-tray")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .tooltip("pace — probing local AI quotas")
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

            if let Some(icon) = app.default_window_icon() {
                tray_builder = tray_builder.icon(icon.clone());
            }

            let _tray = tray_builder.build(app)?;

            if let Some(win) = app.get_webview_window("main") {
                let win_handle = win.clone();
                let app_handle = app.handle().clone();
                win.on_window_event(move |event| {
                    if matches!(event, WindowEvent::Focused(false)) {
                        app_handle.state::<TrayDebounce>().mark_blurred();
                        let _ = win_handle.hide();
                    }
                });
            }

            let poll_app = app.handle().clone();
            thread::spawn(move || {
                loop {
                    if let Some(guard) = poll_app.state::<ProbeCoordinator>().try_begin_probe() {
                        let snapshot = pace_providers::probe_local_system();
                        finish_tray_probe(&poll_app, guard, snapshot);
                    }
                    thread::sleep(POLL_INTERVAL);
                }
            });

            spawn_update_poller(app.handle().clone());

            Ok(())
        });

    if let Err(err) = builder.run(tauri::generate_context!()) {
        eprintln!("pace-desktop failed to run: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::{
        InstallChannel, ProbeCoordinator, TrayDebounce, UpdateCheckOutcome,
        UpdateInstallCoordinator, UpdateNotice, UpdateState, cgroup_is_pace_service,
        compute_update_notice_with, format_tray_text, open_url_command, resolve_updater_pubkey,
        should_check_remote,
    };
    use pace_core::{
        NonEmptyLabel, ProviderId, ProviderSnapshot, ProviderState, Ratio, SourceHealth,
        WindowDuration, WindowKind, build_dashboard, make_quota_window,
    };
    use std::time::{Duration, Instant};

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
        assert!(title.contains("Claude 20%"));
        assert!(title.contains("!1"));
        assert!(tooltip.contains("! Grok degraded: timeout"));
    }

    #[test]
    fn tray_debounce_tracks_anchor_and_blur() {
        let debounce = TrayDebounce::new();
        assert!(!debounce.has_tray_anchor());
        assert!(!debounce.blurred_recently());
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
        assert!(state.set_if_changed(Some(notice.clone())));
        assert!(!state.set_if_changed(Some(notice.clone())));
        assert_eq!(state.current(), Some(notice));
        assert!(state.set_if_changed(None));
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
            false,
            || UpdateCheckOutcome {
                notice: None,
                checked_ok: false,
            },
        );
        assert_eq!(failed.1, Some(false));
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
        let succeeded =
            compute_update_notice_with(&mut last_remote, true, false, &channel, false, || {
                UpdateCheckOutcome {
                    notice: Some(remote_notice),
                    checked_ok: true,
                }
            });
        assert_eq!(succeeded.1, Some(true));
        assert_eq!(
            succeeded.0.as_ref().map(|n| n.latest_version.as_str()),
            Some("1.2.0")
        );
        assert_eq!(
            succeeded.0.as_ref().map(|n| n.in_app_update_ready),
            Some(false)
        );

        let deleted_notice =
            compute_update_notice_with(&mut last_remote, false, true, &channel, true, || {
                UpdateCheckOutcome {
                    notice: None,
                    checked_ok: true,
                }
            });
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

        let transient_fail = compute_update_notice_with(
            &mut last_remote,
            true,
            false,
            &InstallChannel::WindowsDesktopBundle { msi: false },
            true,
            || UpdateCheckOutcome {
                notice: None,
                checked_ok: false,
            },
        );
        assert_eq!(transient_fail.1, Some(false));
        assert_eq!(
            transient_fail.0.as_ref().map(|n| n.latest_version.as_str()),
            Some("1.2.0")
        );

        let eligible_update = compute_update_notice_with(
            &mut last_remote,
            true,
            false,
            &InstallChannel::WindowsDesktopBundle { msi: false },
            true,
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
                checked_ok: true,
            },
        );
        assert_eq!(
            eligible_update.0.as_ref().map(|n| n.in_app_update_ready),
            Some(true)
        );

        let now_current = compute_update_notice_with(
            &mut last_remote,
            true,
            false,
            &InstallChannel::WindowsDesktopBundle { msi: false },
            true,
            || UpdateCheckOutcome {
                notice: None,
                checked_ok: true,
            },
        );
        assert_eq!(now_current.1, Some(true));
        assert!(now_current.0.is_none());
        assert!(last_remote.is_none());
    }

    #[test]
    fn update_install_coordinator_and_pubkey_resolution_work() {
        let coordinator = UpdateInstallCoordinator::new();
        {
            let guard = coordinator.try_begin();
            assert!(guard.is_some());
            assert!(coordinator.try_begin().is_none());
        }
        assert!(coordinator.try_begin().is_some());

        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let guard = coordinator.try_begin();
            assert!(guard.is_some());
            std::panic::resume_unwind(Box::new(()));
        }));
        assert!(unwound.is_err());
        assert!(coordinator.try_begin().is_some());

        let env_key = "RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3";
        let cfg_key = "RWT25c5d8d0L9fK3h2nQpRsTuVwXyZ1234567890abcdefghijklmnop";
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
        assert!(resolve_updater_pubkey(None, Some("REPLACE_WITH_KEY_1234567890")).is_none());
    }
}
