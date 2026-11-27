use crate::state::AppState;
use crate::system::win32_utils::{set_webview_memory_level, trim_native_memory};
use serde_json::json;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, WebviewWindow};

static LAST_TRIM_AT: parking_lot::Mutex<Option<Instant>> = parking_lot::Mutex::new(None);
static IS_TRIMMING: AtomicBoolLock = AtomicBoolLock::new();

struct AtomicBoolLock(std::sync::atomic::AtomicBool);
impl AtomicBoolLock {
    const fn new() -> Self {
        Self(std::sync::atomic::AtomicBool::new(false))
    }
    fn try_acquire(&self) -> bool {
        self.0
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }
    fn release(&self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn is_valid_window_bounds(x: f64, y: f64, w: f64, h: f64) -> bool {
    x.is_finite()
        && y.is_finite()
        && w.is_finite()
        && h.is_finite()
        && w >= 500.0
        && h >= 360.0
        && x > -10000.0
        && y > -10000.0
        && x < 30000.0
        && y < 30000.0
}

fn bounds_visible_on_monitors(
    phys_x: i32,
    phys_y: i32,
    phys_w: u32,
    phys_h: u32,
    monitors: &[(i32, i32, u32, u32)],
) -> bool {
    if monitors.is_empty() {
        return true;
    }
    let wx1 = phys_x as i64;
    let wy1 = phys_y as i64;
    let wx2 = wx1 + phys_w as i64;
    let wy2 = wy1 + phys_h.min(80) as i64;
    monitors.iter().any(|&(mx, my, mw, mh)| {
        let mx1 = mx as i64;
        let my1 = my as i64;
        let mx2 = mx1 + mw as i64;
        let my2 = my1 + mh as i64;
        let ix = (wx2.min(mx2) - wx1.max(mx1)).max(0);
        let iy = (wy2.min(my2) - wy1.max(my1)).max(0);
        ix >= 50 && iy >= 30
    })
}

pub fn save_window_state(app: &AppHandle, state: &AppState) {
    if state.mini_player.lock().is_mini {
        return;
    }
    let Some(win) = app.get_webview_window("main") else {
        return;
    };
    if win.is_minimized().unwrap_or(false) || !win.is_visible().unwrap_or(true) {
        return;
    }
    let is_max = win.is_maximized().unwrap_or(false);
    if is_max {
        let cfg = state.config.get_config();
        let existing_valid = cfg
            .get("windowState")
            .and_then(|v| v.as_object())
            .and_then(|ws| {
                let x = ws.get("x").and_then(|v| v.as_f64())?;
                let y = ws.get("y").and_then(|v| v.as_f64())?;
                let w = ws.get("width").and_then(|v| v.as_f64())?;
                let h = ws.get("height").and_then(|v| v.as_f64())?;
                is_valid_window_bounds(x, y, w, h).then_some((x, y, w, h))
            });
        if let Some((x, y, w, h)) = existing_valid {
            state.config.save_config(&json!({
                "windowState": {
                    "x": x.round() as i64,
                    "y": y.round() as i64,
                    "width": w.round() as i64,
                    "height": h.round() as i64,
                    "isMaximized": true
                }
            }));
        } else {
            state.config.save_config(&json!({
                "windowState": {
                    "width": 1200,
                    "height": 800,
                    "isMaximized": true
                }
            }));
        }
        return;
    }
    let Ok(pos) = win.outer_position() else {
        return;
    };
    let Ok(size) = win.outer_size() else {
        return;
    };
    let scale = win.scale_factor().unwrap_or(1.0);
    let logical_w = (size.width as f64 / scale).round();
    let logical_h = (size.height as f64 / scale).round();
    let logical_x = (pos.x as f64 / scale).round();
    let logical_y = (pos.y as f64 / scale).round();
    if !is_valid_window_bounds(logical_x, logical_y, logical_w, logical_h) {
        return;
    }
    state.config.save_config(&json!({
        "windowState": {
            "x": logical_x as i64,
            "y": logical_y as i64,
            "width": logical_w as i64,
            "height": logical_h as i64,
            "isMaximized": false
        }
    }));
}

pub fn schedule_save_window_state(app: AppHandle, state: Arc<AppState>) {
    let mut timer = state.window_save_timer.lock();
    if let Some(handle) = timer.take() {
        handle.abort();
    }
    let state_clone = state.clone();
    *timer = Some(tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_millis(400)).await;
        save_window_state(&app, &state_clone);
    }));
}

pub fn perform_deep_memory_trim(
    app: &AppHandle,
    state: &AppState,
    notify_renderer: bool,
    low_webview: bool,
    is_audio_playing: bool,
) {
    if !IS_TRIMMING.try_acquire() {
        return;
    }
    {
        let mut last = LAST_TRIM_AT.lock();
        if let Some(prev) = *last {
            if prev.elapsed() < Duration::from_secs(15) {
                IS_TRIMMING.release();
                return;
            }
        }
        *last = Some(Instant::now());
    }

    let cfg = state.config.get_config();
    if cfg.get("autoDeepCleanOnHide").and_then(|v| v.as_bool()) == Some(false) {
        IS_TRIMMING.release();
        return;
    }

    if notify_renderer {
        let _ = app.emit("app:onDeepClean", ());
    }
    if let Some(win) = app.get_webview_window("main") {
        set_webview_memory_level(&win, low_webview);
    }
    let app_for_db = app.clone();
    std::thread::spawn(move || {
        if !is_audio_playing {
            std::thread::sleep(Duration::from_millis(300));
            trim_native_memory();
        }
        if let Some(st) = app_for_db.try_state::<Arc<AppState>>() {
            st.db.checkpoint("PASSIVE");
            st.db.shrink_memory();
        }
    });
    let _ = state;
    IS_TRIMMING.release();
}

pub fn restore_window_bounds(win: &WebviewWindow, state: &AppState) {
    let cfg = state.config.get_config();
    let scale = win.scale_factor().unwrap_or(1.0);
    let monitors: Vec<(i32, i32, u32, u32)> = win
        .available_monitors()
        .map(|list| {
            list.into_iter()
                .map(|m| (m.position().x, m.position().y, m.size().width, m.size().height))
                .collect()
        })
        .unwrap_or_default();

    let mut restored = false;
    if let Some(ws) = cfg.get("windowState").and_then(|v| v.as_object()) {
        let is_max = ws.get("isMaximized").and_then(|v| v.as_bool()) == Some(true);
        if let (Some(x), Some(y), Some(w), Some(h)) = (
            ws.get("x").and_then(|v| v.as_f64()),
            ws.get("y").and_then(|v| v.as_f64()),
            ws.get("width").and_then(|v| v.as_f64()),
            ws.get("height").and_then(|v| v.as_f64()),
        ) {
            if is_valid_window_bounds(x, y, w, h) {
                let pw = (w * scale).round() as u32;
                let ph = (h * scale).round() as u32;
                let px = (x * scale).round() as i32;
                let py = (y * scale).round() as i32;
                if bounds_visible_on_monitors(px, py, pw, ph, &monitors) {
                    let _ = win.set_size(PhysicalSize::new(pw, ph));
                    let _ = win.set_position(PhysicalPosition::new(px, py));
                    if is_max {
                        let _ = win.maximize();
                    }
                    restored = true;
                }
            }
        }
    }

    if !restored {
        let _ = win.unmaximize();
        let _ = win.set_size(PhysicalSize::new(
            (1200.0 * scale).round() as u32,
            (800.0 * scale).round() as u32,
        ));
        let _ = win.center();
        if let (Ok(pos), Ok(size)) = (win.outer_position(), win.outer_size()) {
            state.config.save_config(&json!({
                "windowState": {
                    "x": (pos.x as f64 / scale).round() as i64,
                    "y": (pos.y as f64 / scale).round() as i64,
                    "width": (size.width as f64 / scale).round() as i64,
                    "height": (size.height as f64 / scale).round() as i64,
                    "isMaximized": false
                }
            }));
        }
    }
    install_win32_window_hooks(win);
}

pub fn toggle_mini_player(app: &AppHandle, state: &AppState, is_mini: bool) {
    let Some(win) = app.get_webview_window("main") else {
        return;
    };
    let mut mini = state.mini_player.lock();
    if is_mini {
        mini.is_mini = true;
        let is_max = win.is_maximized().unwrap_or(false);
        let is_fs = win.is_fullscreen().unwrap_or(false);
        let pos = win.outer_position().unwrap_or(PhysicalPosition::new(100, 100));
        let size = win.outer_size().unwrap_or(PhysicalSize::new(1200, 800));
        mini.prev_bounds = Some((pos.x, pos.y, size.width, size.height, is_max, is_fs));

        if is_fs {
            let _ = win.set_fullscreen(false);
        }
        if is_max {
            let _ = win.unmaximize();
        }
        let scale = win.scale_factor().unwrap_or(1.0);
        let _ = win.set_size(PhysicalSize::new(
            (400.0 * scale).round() as u32,
            (120.0 * scale).round() as u32,
        ));
        let _ = win.set_always_on_top(true);
        let _ = win.set_resizable(false);
    } else {
        mini.is_mini = false;
        let _ = win.set_always_on_top(false);
        let _ = win.set_resizable(true);
        if let Some((x, y, w, h, is_max, is_fs)) = mini.prev_bounds.take() {
            let _ = win.set_position(PhysicalPosition::new(x, y));
            let _ = win.set_size(PhysicalSize::new(w, h));
            if is_max {
                let _ = win.maximize();
            } else if is_fs {
                let _ = win.set_fullscreen(true);
            }
        }
        drop(mini);
        save_window_state(app, state);
    }
}

#[cfg(windows)]
fn install_win32_window_hooks(win: &WebviewWindow) {
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::Graphics::Dwm::DwmExtendFrameIntoClientArea;
    use windows::Win32::UI::Controls::MARGINS;
    use windows::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, SetWindowLongPtrW, GWLP_WNDPROC, WM_APPCOMMAND,
    };

    const APPCOMMAND_BROWSER_BACKWARD: u16 = 1;
    const APPCOMMAND_BROWSER_FORWARD: u16 = 2;

    let Ok(raw_hwnd) = win.hwnd() else {
        return;
    };
    let hwnd = HWND(raw_hwnd.0);
    let app_handle = win.app_handle().clone();

    unsafe {
        // Restore subtle drop-shadow & Win11 rounded frame on borderless window
        let margins = MARGINS {
            cxLeftWidth: 0,
            cxRightWidth: 0,
            cyTopHeight: 1,
            cyBottomHeight: 0,
        };
        let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);

        let prev_proc = SetWindowLongPtrW(hwnd, GWLP_WNDPROC, custom_wnd_proc as *const () as isize);
        let boxed = Box::new(WndHookData {
            prev_proc,
            app: app_handle,
        });
        WINDOW_HOOK_DATA.lock().insert(hwnd.0 as usize, Box::into_raw(boxed) as usize);
    }

    unsafe extern "system" fn custom_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_APPCOMMAND {
            let cmd = ((lparam.0 >> 16) & 0x0FFF) as u16;
            if cmd == APPCOMMAND_BROWSER_BACKWARD || cmd == APPCOMMAND_BROWSER_FORWARD {
                if let Some(&ptr) = WINDOW_HOOK_DATA.lock().get(&(hwnd.0 as usize)) {
                    let data = &*(ptr as *const WndHookData);
                    let ev = if cmd == APPCOMMAND_BROWSER_BACKWARD {
                        "nav:back"
                    } else {
                        "nav:forward"
                    };
                    let _ = data.app.emit(ev, ());
                    return LRESULT(1);
                }
            }
        }
        let prev = WINDOW_HOOK_DATA
            .lock()
            .get(&(hwnd.0 as usize))
            .map(|&ptr| (*(ptr as *const WndHookData)).prev_proc)
            .unwrap_or(0);
        if prev != 0 {
            let proc_fn: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT =
                std::mem::transmute(prev);
            CallWindowProcW(Some(proc_fn), hwnd, msg, wparam, lparam)
        } else {
            windows::Win32::UI::WindowsAndMessaging::DefWindowProcW(hwnd, msg, wparam, lparam)
        }
    }
}

#[cfg(windows)]
struct WndHookData {
    prev_proc: isize,
    app: AppHandle,
}

#[cfg(windows)]
static WINDOW_HOOK_DATA: once_cell_shim::Map = once_cell_shim::Map::new();

#[cfg(windows)]
mod once_cell_shim {
    use parking_lot::Mutex;
    use std::collections::HashMap;
    pub struct Map(Mutex<Option<HashMap<usize, usize>>>);
    impl Map {
        pub const fn new() -> Self {
            Self(Mutex::new(None))
        }
        pub fn lock(&self) -> parking_lot::MappedMutexGuard<'_, HashMap<usize, usize>> {
            let guard = self.0.lock();
            parking_lot::MutexGuard::map(guard, |opt| opt.get_or_insert_with(HashMap::new))
        }
    }
}

#[cfg(not(windows))]
fn install_win32_window_hooks(_win: &WebviewWindow) {}

#[cfg(test)]
mod tests {
    use super::{bounds_visible_on_monitors, is_valid_window_bounds};

    #[test]
    fn test_window_bounds_validation() {
        // Windows minimized sentinel at 125% DPI (-32000 / 1.25)
        assert!(!is_valid_window_bounds(-25600.0, -25600.0, 203.0, 51.0));
        assert!(!is_valid_window_bounds(100.0, 100.0, 400.0, 300.0));
        assert!(is_valid_window_bounds(120.0, 80.0, 1200.0, 800.0));

        let monitors = vec![(0, 0, 1920, 1080)];
        assert!(bounds_visible_on_monitors(100, 100, 1200, 800, &monitors));
        assert!(!bounds_visible_on_monitors(-25600, -25600, 254, 64, &monitors));
        assert!(!bounds_visible_on_monitors(1900, 100, 1200, 800, &monitors));
    }
}
