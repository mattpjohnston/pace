use pace_core::{DashboardSnapshot, PaceStatus, ProviderState};
use std::sync::Mutex;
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

struct TrayDebounce {
    last_blur: Mutex<Option<Instant>>,
}

impl TrayDebounce {
    const fn new() -> Self {
        Self {
            last_blur: Mutex::new(None),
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
            format!(
                "{} {}% · {}{}",
                b.provider_short,
                b.used_percent,
                format_compact_secs(b.resets_in_secs),
                marker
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

fn apply_tray_snapshot(app: &tauri::AppHandle, snapshot: &DashboardSnapshot) {
    let (title, tooltip) = format_tray_text(snapshot);
    if let Some(tray) = app.tray_by_id("pace-tray") {
        let _ = tray.set_tooltip(Some(&tooltip));
        let _ = tray.set_title(Some(&title));
    }
    let _ = app.emit("pace://snapshot", snapshot);
}

#[tauri::command]
async fn get_dashboard_snapshot(app: tauri::AppHandle) -> Result<DashboardSnapshot, String> {
    let snapshot = tauri::async_runtime::spawn_blocking(pace_providers::probe_local_system)
        .await
        .map_err(|err| err.to_string())?;
    apply_tray_snapshot(&app, &snapshot);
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
            let _ = win.move_window_constrained(Position::TrayCenter);
            let _ = win.show();
            let _ = win.set_focus();
        }
    }
}

fn refresh_async(app: tauri::AppHandle) {
    drop(tauri::async_runtime::spawn(async move {
        if let Ok(snapshot) =
            tauri::async_runtime::spawn_blocking(pace_providers::probe_local_system).await
        {
            apply_tray_snapshot(&app, &snapshot);
        }
    }));
}

/// Boots the Tauri v2 system tray and popover shell.
pub fn run() {
    let builder = tauri::Builder::default()
        .manage(TrayDebounce::new())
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
                    "refresh" => refresh_async(app.clone()),
                    "quit" => app.exit(0),
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    tauri_plugin_positioner::on_tray_event(tray.app_handle(), &event);
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        toggle_popover(tray.app_handle());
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
                    let snapshot = pace_providers::probe_local_system();
                    apply_tray_snapshot(&poll_app, &snapshot);
                    thread::sleep(POLL_INTERVAL);
                }
            });

            Ok(())
        });

    if let Err(err) = builder.run(tauri::generate_context!()) {
        eprintln!("pace-desktop failed to run: {err}");
    }
}
