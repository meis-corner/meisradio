use crate::state::AppState;
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;
use tauri::{AppHandle, Manager, State, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent};
use tokio::sync::oneshot;

#[cfg(windows)]
fn read_webview_cookies(win: &WebviewWindow, uri: &str) -> tokio::sync::oneshot::Receiver<Vec<(String, String)>> {
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_2;
    use webview2_com::{take_pwstr, GetCookiesCompletedHandler};
    use windows::core::{Interface, HSTRING};

    let (tx, rx) = oneshot::channel();
    let tx_cell = std::sync::Mutex::new(Some(tx));
    let uri_h = HSTRING::from(uri);

    let scheduled = win.with_webview(move |wv| unsafe {
        let ok = (|| -> windows::core::Result<()> {
            let core = wv.controller().CoreWebView2()?;
            let core2: ICoreWebView2_2 = core.cast()?;
            let mgr = core2.CookieManager()?;
            let handler = GetCookiesCompletedHandler::create(Box::new(move |res, list_opt| {
                let mut out = Vec::new();
                if res.is_ok() {
                    if let Some(list) = list_opt {
                        let mut count = 0u32;
                        if list.Count(&mut count).is_ok() {
                            for i in 0..count {
                                if let Ok(c) = list.GetValueAtIndex(i) {
                                    let mut name_ptr = windows::core::PWSTR::null();
                                    let mut val_ptr = windows::core::PWSTR::null();
                                    if c.Name(&mut name_ptr).is_ok() && c.Value(&mut val_ptr).is_ok() {
                                        let name = take_pwstr(name_ptr);
                                        let val = take_pwstr(val_ptr);
                                        if !name.is_empty() {
                                            out.push((name, val));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                if let Some(sender) = tx_cell.lock().ok().and_then(|mut g| g.take()) {
                    let _ = sender.send(out);
                }
                Ok(())
            }));
            mgr.GetCookies(&uri_h, &handler)?;
            Ok(())
        })();
        if ok.is_err() {
            // Best-effort channel close if COM failed
        }
    });

    if scheduled.is_err() {
        let (ftx, frx) = oneshot::channel();
        let _ = ftx.send(Vec::new());
        return frx;
    }
    rx
}

#[cfg(not(windows))]
fn read_webview_cookies(_win: &WebviewWindow, _uri: &str) -> tokio::sync::oneshot::Receiver<Vec<(String, String)>> {
    let (tx, rx) = oneshot::channel();
    let _ = tx.send(Vec::new());
    rx
}

#[cfg(windows)]
fn clear_webview_cookies_for_domain(app: &AppHandle, uri: &str) {
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2_2;
    use windows::core::{Interface, HSTRING};

    if let Some(win) = app.get_webview_window("main") {
        let uri_h = HSTRING::from(uri);
        let _ = win.with_webview(move |wv| unsafe {
            if let Ok(core) = wv.controller().CoreWebView2() {
                if let Ok(core2) = core.cast::<ICoreWebView2_2>() {
                    if let Ok(mgr) = core2.CookieManager() {
                        let _ = mgr.DeleteCookiesWithDomainAndPath(&HSTRING::from("*"), &uri_h, &HSTRING::from("/"));
                    }
                }
            }
        });
    }
}

#[cfg(not(windows))]
fn clear_webview_cookies_for_domain(_app: &AppHandle, _uri: &str) {}

#[cfg(windows)]
fn attach_sc_header_sniffer(win: &WebviewWindow, captured_token: Arc<parking_lot::Mutex<Option<String>>>) {
    use webview2_com::Microsoft::Web::WebView2::Win32::COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL;
    use webview2_com::{take_pwstr, WebResourceRequestedEventHandler};
    use windows::core::HSTRING;

    let _ = win.with_webview(move |wv| unsafe {
        if let Ok(core) = wv.controller().CoreWebView2() {
            let filter = HSTRING::from("*://*.soundcloud.com/*");
            let _ = core.AddWebResourceRequestedFilter(&filter, COREWEBVIEW2_WEB_RESOURCE_CONTEXT_ALL);
            let handler = WebResourceRequestedEventHandler::create(Box::new(move |_, args_opt| {
                if let Some(args) = args_opt {
                    if let Ok(req) = args.Request() {
                        if let Ok(headers) = req.Headers() {
                            let mut val_ptr = windows::core::PWSTR::null();
                            if headers
                                .GetHeader(&HSTRING::from("Authorization"), &mut val_ptr)
                                .is_ok()
                            {
                                let auth = take_pwstr(val_ptr);
                                if let Some(tok) = auth
                                    .strip_prefix("OAuth ")
                                    .or_else(|| auth.strip_prefix("Bearer "))
                                {
                                    let trimmed = tok.trim();
                                    if !trimmed.is_empty() {
                                        *captured_token.lock() = Some(trimmed.to_string());
                                    }
                                }
                            }
                        }
                    }
                }
                Ok(())
            }));
            let _ = core.add_WebResourceRequested(&handler, &mut Default::default());
        }
    });
}

#[cfg(not(windows))]
fn attach_sc_header_sniffer(
    _win: &WebviewWindow,
    _captured_token: Arc<parking_lot::Mutex<Option<String>>>,
) {
}

#[tauri::command]
pub async fn music_ytm_login(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<Value, String> {
    if let Some(existing) = app.get_webview_window("ytm-login") {
        let _ = existing.set_focus();
        return Ok(json!({ "success": false, "error": "Cửa sổ đăng nhập đang mở" }));
    }

    let url = "https://accounts.google.com/ServiceLogin?continue=https://music.youtube.com/"
        .parse()
        .map_err(|e| format!("{e}"))?;

    let win = WebviewWindowBuilder::new(&app, "ytm-login", WebviewUrl::External(url))
        .title("Đăng nhập YouTube Music")
        .inner_size(820.0, 720.0)
        .user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:123.0) Gecko/20100101 Firefox/123.0")
        .build()
        .map_err(|e| e.to_string())?;

    let closed_flag = Arc::new(AtomicBool::new(false));
    let closed_clone = closed_flag.clone();
    win.on_window_event(move |ev| {
        if matches!(ev, WindowEvent::Destroyed | WindowEvent::CloseRequested { .. }) {
            closed_clone.store(true, Ordering::SeqCst);
        }
    });

    let mut latest_cookie: Option<String> = None;
    for _ in 0..360 {
        if closed_flag.load(Ordering::SeqCst) {
            break;
        }
        if let Ok(Ok(list)) = tokio::time::timeout(
            Duration::from_millis(900),
            read_webview_cookies(&win, "https://music.youtube.com"),
        )
        .await
        {
            let cookie_str = list
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("; ");
            if cookie_str.contains("SAPISID") || cookie_str.contains("__Secure-3PAPISID") {
                latest_cookie = Some(cookie_str);
                if win
                    .url()
                    .map(|u| u.host_str() == Some("music.youtube.com"))
                    .unwrap_or(false)
                {
                    break;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(800)).await;
    }

    let _ = win.close();

    if let Some(cookie) = latest_cookie {
        state.config.save_config(&json!({ "ytCookie": cookie }));
        Ok(json!({ "success": true }))
    } else {
        Ok(json!({
            "success": false,
            "error": "Chưa đăng nhập thành công hoặc thiếu Cookie định danh."
        }))
    }
}

#[tauri::command]
pub fn music_ytm_logout(app: AppHandle, state: State<'_, Arc<AppState>>) -> Value {
    state.config.save_config(&json!({ "ytCookie": Value::Null }));
    clear_webview_cookies_for_domain(&app, "https://music.youtube.com");
    json!({ "success": true })
}

#[tauri::command]
pub async fn music_sc_login(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<Value, String> {
    if let Some(existing) = app.get_webview_window("sc-login") {
        let _ = existing.set_focus();
        return Ok(json!({ "success": false, "error": "Cửa sổ đăng nhập đang mở" }));
    }

    let url = "https://soundcloud.com/signin"
        .parse()
        .map_err(|e| format!("{e}"))?;

    let win = WebviewWindowBuilder::new(&app, "sc-login", WebviewUrl::External(url))
        .title("Đăng nhập SoundCloud")
        .inner_size(820.0, 720.0)
        .build()
        .map_err(|e| e.to_string())?;

    let captured_token = Arc::new(parking_lot::Mutex::new(None::<String>));
    attach_sc_header_sniffer(&win, captured_token.clone());

    let closed_flag = Arc::new(AtomicBool::new(false));
    let closed_clone = closed_flag.clone();
    win.on_window_event(move |ev| {
        if matches!(ev, WindowEvent::Destroyed | WindowEvent::CloseRequested { .. }) {
            closed_clone.store(true, Ordering::SeqCst);
        }
    });

    let mut found_token: Option<String> = None;
    for _ in 0..360 {
        if closed_flag.load(Ordering::SeqCst) {
            break;
        }
        if let Some(tok) = captured_token.lock().clone() {
            found_token = Some(tok);
            break;
        }
        if let Ok(Ok(list)) = tokio::time::timeout(
            Duration::from_millis(800),
            read_webview_cookies(&win, "https://soundcloud.com"),
        )
        .await
        {
            if let Some((_, v)) = list.into_iter().find(|(k, v)| k == "oauth_token" && !v.is_empty()) {
                found_token = Some(v);
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(800)).await;
    }

    let _ = win.close();

    if let Some(tok) = found_token {
        state.config.save_config(&json!({ "scOAuthToken": tok }));
        Ok(json!({ "success": true }))
    } else {
        Ok(json!({
            "success": false,
            "error": "Chưa lấy được token SoundCloud (OAuth)."
        }))
    }
}

#[tauri::command]
pub fn music_sc_logout(app: AppHandle, state: State<'_, Arc<AppState>>) -> Value {
    state.config.save_config(&json!({ "scOAuthToken": Value::Null }));
    clear_webview_cookies_for_domain(&app, "https://soundcloud.com");
    json!({ "success": true })
}
