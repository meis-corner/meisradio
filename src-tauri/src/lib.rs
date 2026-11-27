pub mod audio;
pub mod config;
pub mod db;
pub mod library;
pub mod online;
pub mod security;
pub mod server;
pub mod state;
pub mod system;
pub mod window;

use crate::audio::bass_manager::{
    bass_pause, bass_play, bass_preload_next, bass_resume, bass_seek, bass_set_bit_perfect,
    bass_set_equalizer, bass_set_gapless, bass_set_output_type, bass_set_volume, bass_stop,
    music_get_audio_devices, music_set_audio_device,
};
use crate::library::playlists::{
    music_add_track_to_playlist, music_add_tracks_to_user_playlist, music_auto_generate_playlists,
    music_create_playlist, music_create_user_playlist, music_delete_playlist,
    music_delete_smart_playlist, music_delete_track, music_delete_user_playlist,
    music_extract_playlist_thumbnail, music_get_advanced_stats, music_get_favorites,
    music_get_lyric_offsets, music_get_smart_playlists, music_get_user_playlists,
    music_pick_image, music_record_play_event, music_remove_track_from_user_playlist,
    music_rename_playlist, music_rename_user_playlist, music_reorder_user_playlist_tracks,
    music_save_smart_playlist, music_save_user_playlist, music_set_lyric_offset,
    music_set_playlist_thumbnail, music_set_user_playlist_thumbnail, music_toggle_favorite,
    music_update_play_event_duration, music_update_user_playlist,
};
use crate::library::scanner::{
    app_clear_memory_cache, cache_clear, cache_get_stats, metrics_append_renderer,
    metrics_log_now, music_add_library_folder, music_cache_theme_colors,
    music_convert_audio_track, music_force_gc, music_get_library, music_get_theme_colors_cache,
    music_get_waveform_peaks, music_import_local_files, music_read_audio_buffer,
    music_read_lyrics, music_remove_library_folder, music_select_image_file,
    music_set_library_folder, music_show_in_folder, music_update_library_folder,
    stop_library_watchers,
};
use crate::library::tag_writer::{music_get_track_details, music_update_tags};
use crate::online::drive::{
    music_download_cloud_file, music_download_multiple_files, music_fetch_drive_files,
};
use crate::online::lyrics::music_fetch_online_lyrics;
use crate::online::oauth_window::{
    music_sc_login, music_sc_logout, music_ytm_login, music_ytm_logout,
};
use crate::online::soulseek::{
    shutdown_soulseek_blocking, soulseek_cancel_download, soulseek_clear_completed_downloads,
    soulseek_download, soulseek_get_status, soulseek_login, soulseek_logout,
    soulseek_open_download_folder, soulseek_search, soulseek_select_download_folder,
    soulseek_set_download_folder,
};
use crate::online::soundcloud::{
    music_get_sc_dashboard, music_get_sc_playlist, music_get_sc_user, music_search_sc_online,
};
use crate::online::ytm::{
    music_download_online, music_get_home_dashboard, music_get_stream_url, music_get_up_next,
    music_get_ytm_artist, music_get_ytm_playlist, music_log_watch_history, music_preload_stream,
    music_search_online,
};
use crate::server::stream_server::{
    music_check_local_audio_file, music_get_original_track_cover, music_get_stream_port,
    music_get_track_cover, start_stream_server,
};
use crate::state::AppState;
use crate::system::discord_rpc::{
    discord_clear_presence, discord_get_status, discord_update_config, discord_update_presence,
    init_discord_rpc, shutdown_discord_rpc,
};
use crate::system::shortcuts::setup_shortcuts;
use crate::system::tray::{music_update_tray_config, setup_tray};
use crate::system::updater::{
    updater_check, updater_download, updater_get_status, updater_install,
};
use crate::window::{
    perform_deep_memory_trim, restore_window_bounds, schedule_save_window_state,
    toggle_mini_player,
};
use serde_json::{json, Value};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tauri::{Emitter, Manager, WebviewUrl, WebviewWindowBuilder};

#[tauri::command]
fn music_get_config(state: tauri::State<'_, Arc<AppState>>) -> Value {
    state.config.get_config()
}

#[tauri::command]
fn music_save_config(state: tauri::State<'_, Arc<AppState>>, data: Value) -> Value {
    let updated = state.config.save_config(&data);
    if let Some(bg) = data.get("customBgImage").and_then(|v| v.as_str()) {
        state.security.register_allowed_dropped_file(bg);
    }
    if data.get("libraryPaths").is_some()
        || data.get("libraryPath").is_some()
        || data.get("soulseekDownloadFolder").is_some()
    {
        state.security.invalidate_roots_cache();
    }
    let _ = updated;
    json!({ "success": true })
}

#[tauri::command]
fn music_register_dropped_files(
    state: tauri::State<'_, Arc<AppState>>,
    paths: Vec<String>,
) -> Value {
    for p in paths {
        state.security.register_allowed_dropped_file(&p);
    }
    json!({ "success": true })
}

#[tauri::command]
fn music_toggle_mini_player(
    app: tauri::AppHandle,
    state: tauri::State<'_, Arc<AppState>>,
    is_mini: bool,
) -> Value {
    toggle_mini_player(&app, &state, is_mini);
    json!({ "success": true })
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(win) = app.get_webview_window("main") {
                let _ = win.unminimize();
                let _ = win.show();
                let _ = win.set_focus();
            }
        }))
        .setup(|app| {
            let handle = app.handle().clone();
            let state = AppState::new(&handle);
            app.manage(state.clone());

            let cfg = state.config.get_config();
            if cfg.get("clearCacheOnStartup").and_then(|v| v.as_bool()) == Some(true) {
                state.covers.clear_covers();
                state.covers.clear_stream_urls();
            }

            // Initialize BASS Audio Engine with saved config
            let bp_enabled = cfg
                .get("bitPerfectEnabled")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let bp_type = cfg
                .get("bitPerfectType")
                .and_then(|v| v.as_str())
                .unwrap_or("wasapi");
            let raw_vol = cfg.get("volume").and_then(|v| v.as_f64()).unwrap_or(1.0);
            let init_gain = (raw_vol.clamp(0.0, 1.0).powi(2)) as f32;
            let audio_dev = cfg.get("audioDevice").and_then(|v| v.as_str());
            state.bass.init(audio_dev, bp_enabled, Some(init_gain), Some(bp_type));

            // Start Axum stream server synchronously before creating main window
            let port = tauri::async_runtime::block_on(start_stream_server(state.clone()));

            let main_win = WebviewWindowBuilder::new(
                app,
                "main",
                WebviewUrl::App("index.html".into()),
            )
            .title("MEI'S RADIO")
            .inner_size(1200.0, 800.0)
            .decorations(false)
            .visible(false)
            .additional_browser_args("--disable-features=msEdgeSidebar,msEdgeTranslate,msEdgeMiniMenu,msEdgeShopping,msEdgeCollections,msEdgeDiscover --disable-extensions --disable-background-networking --disable-component-update --disable-domain-reliability --disable-sync --metrics-recording-only --no-default-browser-check --no-first-run --renderer-process-limit=1 --js-flags=--max-old-space-size=256")
            .initialization_script(format!("window.__MEIS_STREAM_PORT__ = {port};"))
            .build()?;

            restore_window_bounds(&main_win, &state);
            let _ = main_win.show();
            let _ = handle.emit("stream:port-ready", port);

            setup_tray(&handle, &state);
            setup_shortcuts(&handle);
            init_discord_rpc(&state);
            crate::system::win32_utils::start_dev_resource_monitor(state.clone());
            std::thread::spawn(|| {
                std::thread::sleep(std::time::Duration::from_secs(10));
                crate::system::win32_utils::trim_native_memory();
            });

            let win_clone = main_win.clone();
            let app_clone = handle.clone();
            let state_clone = state.clone();
            main_win.on_window_event(move |event| match event {
                tauri::WindowEvent::Resized(_) | tauri::WindowEvent::Moved(_) => {
                    let minimized = win_clone.is_minimized().unwrap_or(false);
                    if !minimized {
                        schedule_save_window_state(app_clone.clone(), state_clone.clone());
                    } else if matches!(event, tauri::WindowEvent::Resized(_)) {
                        let app_bg = app_clone.clone();
                        let state_bg = state_clone.clone();
                        std::thread::spawn(move || {
                            let playing = state_bg.bass.is_playing.load(Ordering::Relaxed);
                            perform_deep_memory_trim(&app_bg, &state_bg, false, true, playing);
                        });
                    }
                }
                tauri::WindowEvent::Focused(true) => {
                    crate::system::win32_utils::set_webview_memory_level(&win_clone, false);
                }
                tauri::WindowEvent::Focused(false) => {
                    crate::system::win32_utils::set_webview_memory_level(&win_clone, true);
                }
                tauri::WindowEvent::CloseRequested { api, .. } => {
                    let close_to_tray = state_clone
                        .config
                        .get_config()
                        .get("closeToTray")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    if !state_clone.is_quitting.load(Ordering::SeqCst) && close_to_tray {
                        api.prevent_close();
                        let _ = win_clone.hide();
                        let playing = state_clone.bass.is_playing.load(Ordering::Relaxed);
                        perform_deep_memory_trim(&app_clone, &state_clone, true, true, playing);
                    } else {
                        state_clone.is_quitting.store(true, Ordering::SeqCst);
                        crate::window::save_window_state(&app_clone, &state_clone);
                        state_clone.bass.kill_sync();
                        state_clone.db.close();
                    }
                }
                _ => {}
            });

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            music_get_config,
            music_save_config,
            music_register_dropped_files,
            music_toggle_mini_player,
            music_get_stream_port,
            music_check_local_audio_file,
            music_get_track_cover,
            music_get_original_track_cover,
            bass_play,
            bass_set_gapless,
            bass_preload_next,
            bass_resume,
            bass_pause,
            bass_stop,
            bass_seek,
            bass_set_volume,
            bass_set_equalizer,
            bass_set_bit_perfect,
            bass_set_output_type,
            music_set_audio_device,
            music_get_audio_devices,
            // Library scanner, cache & audio tools
            music_set_library_folder,
            music_add_library_folder,
            music_remove_library_folder,
            music_update_library_folder,
            music_get_library,
            music_import_local_files,
            music_read_lyrics,
            music_read_audio_buffer,
            music_get_waveform_peaks,
            music_convert_audio_track,
            music_select_image_file,
            music_show_in_folder,
            music_get_theme_colors_cache,
            music_cache_theme_colors,
            cache_get_stats,
            cache_clear,
            app_clear_memory_cache,
            music_force_gc,
            metrics_append_renderer,
            metrics_log_now,
            // Tag writer
            music_update_tags,
            music_get_track_details,
            // Playlists, QoL & stats
            music_get_user_playlists,
            music_save_user_playlist,
            music_create_user_playlist,
            music_delete_user_playlist,
            music_rename_user_playlist,
            music_update_user_playlist,
            music_pick_image,
            music_set_user_playlist_thumbnail,
            music_add_tracks_to_user_playlist,
            music_remove_track_from_user_playlist,
            music_reorder_user_playlist_tracks,
            music_create_playlist,
            music_delete_playlist,
            music_rename_playlist,
            music_set_playlist_thumbnail,
            music_extract_playlist_thumbnail,
            music_auto_generate_playlists,
            music_add_track_to_playlist,
            music_delete_track,
            music_get_favorites,
            music_toggle_favorite,
            music_get_lyric_offsets,
            music_set_lyric_offset,
            music_get_smart_playlists,
            music_save_smart_playlist,
            music_delete_smart_playlist,
            music_record_play_event,
            music_update_play_event_duration,
            music_get_advanced_stats,
            // Online services, OAuth, Lyrics & Soulseek
            music_ytm_login,
            music_ytm_logout,
            music_sc_login,
            music_sc_logout,
            music_search_online,
            music_get_stream_url,
            music_download_online,
            music_get_home_dashboard,
            music_log_watch_history,
            music_get_up_next,
            music_get_ytm_playlist,
            music_get_ytm_artist,
            music_preload_stream,
            music_get_sc_user,
            music_get_sc_dashboard,
            music_search_sc_online,
            music_get_sc_playlist,
            music_fetch_drive_files,
            music_download_cloud_file,
            music_download_multiple_files,
            music_fetch_online_lyrics,
            soulseek_login,
            soulseek_logout,
            soulseek_get_status,
            soulseek_search,
            soulseek_download,
            soulseek_cancel_download,
            soulseek_select_download_folder,
            soulseek_set_download_folder,
            soulseek_open_download_folder,
            soulseek_clear_completed_downloads,
            // System Tray, Discord RPC & Updater
            music_update_tray_config,
            discord_update_presence,
            discord_clear_presence,
            discord_update_config,
            discord_get_status,
            updater_get_status,
            updater_check,
            updater_download,
            updater_install,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app_handle, event| {
            if let tauri::RunEvent::Exit = event {
                stop_library_watchers();
                shutdown_soulseek_blocking();
                shutdown_discord_rpc();
                if let Some(state) = app_handle.try_state::<Arc<AppState>>() {
                    state.is_quitting.store(true, Ordering::SeqCst);
                    state.bass.kill_sync();
                    state.db.close();
                }
            }
        });
}
