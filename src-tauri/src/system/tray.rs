use crate::state::AppState;
use crate::window::perform_deep_memory_trim;
use serde_json::{json, Value};
use std::sync::{atomic::Ordering, Arc};
use tauri::{
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Emitter, Manager, State,
};

fn build_tray_menu(app: &AppHandle, is_en: bool) -> tauri::Result<Menu<tauri::Wry>> {
    let show = MenuItem::with_id(
        app,
        "tray_show",
        if is_en { "Show / Hide Window" } else { "Hiện / Ẩn cửa sổ" },
        true,
        None::<&str>,
    )?;
    let play_pause = MenuItem::with_id(
        app,
        "tray_play_pause",
        if is_en { "Play / Pause" } else { "Phát / Tạm dừng" },
        true,
        None::<&str>,
    )?;
    let next = MenuItem::with_id(
        app,
        "tray_next",
        if is_en { "Next Track" } else { "Bài tiếp theo" },
        true,
        None::<&str>,
    )?;
    let prev = MenuItem::with_id(
        app,
        "tray_prev",
        if is_en { "Previous Track" } else { "Bài trước" },
        true,
        None::<&str>,
    )?;
    let quit = MenuItem::with_id(
        app,
        "tray_quit",
        if is_en { "Quit Mei's Radio" } else { "Thoát Mei's Radio" },
        true,
        None::<&str>,
    )?;
    Menu::with_items(app, &[&show, &play_pause, &next, &prev, &quit])
}

fn toggle_main_window_visibility(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let visible = win.is_visible().unwrap_or(false);
        if visible {
            let _ = win.hide();
            if let Some(st) = app.try_state::<Arc<AppState>>() {
                let playing = st.bass.is_playing.load(Ordering::Relaxed);
                perform_deep_memory_trim(app, &st, true, true, playing);
            }
        } else {
            let _ = win.show();
            let _ = win.unminimize();
            let _ = win.set_focus();
        }
    }
}

pub fn setup_tray(app: &AppHandle, state: &Arc<AppState>) {
    let cfg = state.config.get_config();
    let is_en = cfg.get("language").and_then(|v| v.as_str()) == Some("en");
    let Ok(menu) = build_tray_menu(app, is_en) else {
        return;
    };

    let mut builder = TrayIconBuilder::with_id("main-tray")
        .menu(&menu)
        .tooltip("Mei's Radio")
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "tray_show" => toggle_main_window_visibility(app),
            "tray_play_pause" => {
                let _ = app.emit("global-shortcut", "play-pause");
            }
            "tray_next" => {
                let _ = app.emit("global-shortcut", "next");
            }
            "tray_prev" => {
                let _ = app.emit("global-shortcut", "prev");
            }
            "tray_quit" => {
                if let Some(st) = app.try_state::<Arc<AppState>>() {
                    st.is_quitting.store(true, Ordering::SeqCst);
                    crate::window::save_window_state(app, &st);
                    crate::library::scanner::stop_library_watchers();
                    crate::online::soulseek::shutdown_soulseek_blocking();
                    crate::system::discord_rpc::shutdown_discord_rpc();
                    st.bass.kill_sync();
                    st.db.close();
                }
                app.exit(0);
            }
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                toggle_main_window_visibility(tray.app_handle());
            }
        });

    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    let _ = builder.build(app);
}

#[tauri::command]
pub fn music_update_tray_config(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    config: Value,
) -> Value {
    state.config.save_config(&config);
    let is_en = state
        .config
        .get_config()
        .get("language")
        .and_then(|v| v.as_str())
        == Some("en");
    if let Some(tray) = app.tray_by_id("main-tray") {
        if let Ok(menu) = build_tray_menu(&app, is_en) {
            let _ = tray.set_menu(Some(menu));
        }
    }
    json!({ "success": true })
}
