use pace_core::{DashboardSnapshot, PaceStatus, ProviderState};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};
use tauri::{
    Emitter, Manager, WindowEvent,
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
};
use tauri_plugin_positioner::{Position, WindowExt};

const BLUR_DEBOUNCE: Duration = Duration::from_millis(250);
const POLL_INTERVAL: Duration = Duration::from_secs(30);
const SNAPSHOT_FRESH_COALESCE: Duration = Duration::from_secs(5);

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

struct ProbeCoordinator {
    last_snapshot: Mutex<Option<(Instant, DashboardSnapshot)>>,
    in_flight: AtomicBool,
}

impl ProbeCoordinator {
    const fn new() -> Self {
        Self {
            last_snapshot: Mutex::new(None),
            in_flight: AtomicBool::new(false),
        }
    }

    fn cached_if_fresh(&self) -> Option<DashboardSnapshot> {
        self.last_snapshot
            .lock()
            .ok()
            .and_then(|guard| guard.clone())
            .and_then(|(ts, snap)| (ts.elapsed() < SNAPSHOT_FRESH_COALESCE).then_some(snap))
    }

    fn latest(&self) -> Option<DashboardSnapshot> {
        self.last_snapshot
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(|(_, snap)| snap.clone()))
    }

    fn store(&self, snapshot: DashboardSnapshot) {
        if let Ok(mut guard) = self.last_snapshot.lock() {
            *guard = Some((Instant::now(), snapshot));
        }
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

fn apply_tray_snapshot(app: &tauri::AppHandle, snapshot: DashboardSnapshot) {
    app.state::<ProbeCoordinator>().store(snapshot.clone());
    update_tray_widgets(app, &snapshot);
    let _ = app.emit("pace://snapshot", &snapshot);
}

#[tauri::command]
async fn get_dashboard_snapshot(app: tauri::AppHandle) -> Result<DashboardSnapshot, String> {
    if let Some(fresh) = app.state::<ProbeCoordinator>().cached_if_fresh() {
        return Ok(fresh);
    }

    let claimed = app
        .state::<ProbeCoordinator>()
        .in_flight
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok();

    if !claimed && let Some(existing) = app.state::<ProbeCoordinator>().latest() {
        return Ok(existing);
    }

    let res = tauri::async_runtime::spawn_blocking(pace_providers::probe_local_system).await;
    if claimed {
        app.state::<ProbeCoordinator>()
            .in_flight
            .store(false, Ordering::Release);
    }

    let snapshot = res.map_err(|err| err.to_string())?;
    app.state::<ProbeCoordinator>().store(snapshot.clone());
    update_tray_widgets(&app, &snapshot);
    Ok(snapshot)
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
    if app
        .state::<ProbeCoordinator>()
        .in_flight
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let app_handle = app.clone();
    drop(tauri::async_runtime::spawn(async move {
        let res = tauri::async_runtime::spawn_blocking(pace_providers::probe_local_system).await;
        app_handle
            .state::<ProbeCoordinator>()
            .in_flight
            .store(false, Ordering::Release);
        if let Ok(snapshot) = res {
            apply_tray_snapshot(&app_handle, snapshot);
        }
    }));
}

/// Boots the Tauri v2 system tray and popover shell.
pub fn run() {
    let builder = tauri::Builder::default()
        .manage(TrayDebounce::new())
        .manage(ProbeCoordinator::new())
        .plugin(tauri_plugin_positioner::init())
        .invoke_handler(tauri::generate_handler![
            get_dashboard_snapshot,
            hide_popover
        ])
        .setup(|app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            let toggle_item = MenuItem::with_id(app, "toggle", "Toggle pace", true, None::<&str>)?;
            let refresh_item =
                MenuItem::with_id(app, "refresh", "Refresh now", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&toggle_item, &refresh_item, &quit_item])?;

            let mut tray_builder = TrayIconBuilder::with_id("pace-tray")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .tooltip("pace — probing local AI quotas")
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "toggle" => toggle_popover(app),
                    "refresh" => refresh_async(app),
                    "quit" => app.exit(0),
                    _ => {}
                })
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
                    let coordinator = poll_app.state::<ProbeCoordinator>();
                    if coordinator
                        .in_flight
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                    {
                        let snapshot = pace_providers::probe_local_system();
                        coordinator.in_flight.store(false, Ordering::Release);
                        apply_tray_snapshot(&poll_app, snapshot);
                    }
                    thread::sleep(POLL_INTERVAL);
                }
            });

            Ok(())
        });

    if let Err(err) = builder.run(tauri::generate_context!()) {
        eprintln!("pace-desktop failed to run: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::{TrayDebounce, format_tray_text};
    use pace_core::{
        NonEmptyLabel, ProviderId, ProviderSnapshot, ProviderState, Ratio, SourceHealth,
        WindowDuration, WindowKind, build_dashboard, make_quota_window,
    };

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
}
