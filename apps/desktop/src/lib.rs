use pace_core::DashboardSnapshot;
use tauri::{
    Manager, WindowEvent,
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
};
use tauri_plugin_positioner::{Position, WindowExt};

#[tauri::command]
fn get_dashboard_snapshot() -> DashboardSnapshot {
    pace_providers::probe_local_system()
}

fn toggle_popover(app: &tauri::AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let visible = win.is_visible().unwrap_or(false);
        if visible {
            let _ = win.hide();
        } else {
            let _ = win.move_window(Position::TrayCenter);
            let _ = win.show();
            let _ = win.set_focus();
        }
    }
}

/// Boots the Tauri v2 system tray and popover shell.
///
/// # Panics
///
/// Panics only if Tauri fails to initialize platform windowing or icon resources.
pub fn run() {
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_positioner::init())
        .invoke_handler(tauri::generate_handler![get_dashboard_snapshot])
        .setup(|app| {
            let refresh_item = MenuItem::with_id(app, "toggle", "Toggle pace", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&refresh_item, &quit_item])?;

            let mut tray_builder = TrayIconBuilder::with_id("pace-tray")
                .menu(&menu)
                .show_menu_on_left_click(false)
                .tooltip("pace — AI quota monitor")
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "toggle" => toggle_popover(app),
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
                win.on_window_event(move |event| {
                    if let WindowEvent::Focused(false) = event {
                        let _ = win_handle.hide();
                    }
                });
            }

            Ok(())
        });

    if let Err(err) = builder.run(tauri::generate_context!()) {
        eprintln!("pace-desktop failed to run: {err}");
    }
}
