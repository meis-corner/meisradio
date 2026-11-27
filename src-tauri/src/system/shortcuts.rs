use tauri::{AppHandle, Emitter};
use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Shortcut};

pub fn setup_shortcuts(app: &AppHandle) {
    let mappings: &[(Code, &str)] = &[
        (Code::MediaPlayPause, "play-pause"),
        (Code::MediaTrackNext, "next"),
        (Code::MediaTrackPrevious, "prev"),
        (Code::MediaStop, "stop"),
    ];

    let gs = app.global_shortcut();
    for &(code, action) in mappings {
        let shortcut = Shortcut::new(None, code);
        let act = action.to_string();
        let _ = gs.on_shortcut(shortcut, move |app_handle, _sc, _ev| {
            let _ = app_handle.emit("global-shortcut", act.as_str());
        });
    }
}
