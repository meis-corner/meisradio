use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::OnceLock;
use tauri::{AppHandle, Emitter};
use tauri_plugin_updater::UpdaterExt;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdaterStatus {
    pub status: String,
    pub version: String,
    pub current_version: String,
    pub latest_version: Option<String>,
    pub release_notes: Option<String>,
    pub release_date: Option<String>,
    pub progress_percent: f64,
    pub bytes_per_second: u64,
    pub transferred: u64,
    pub total: u64,
    pub error: Option<String>,
}

static UPDATER_STATE: OnceLock<Mutex<UpdaterStatus>> = OnceLock::new();

fn status_store() -> &'static Mutex<UpdaterStatus> {
    UPDATER_STATE.get_or_init(|| {
        Mutex::new(UpdaterStatus {
            status: "idle".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            current_version: env!("CARGO_PKG_VERSION").into(),
            latest_version: None,
            release_notes: None,
            release_date: None,
            progress_percent: 0.0,
            bytes_per_second: 0,
            transferred: 0,
            total: 0,
            error: None,
        })
    })
}

fn broadcast(app: &AppHandle) {
    let snap = status_store().lock().clone();
    let _ = app.emit("updater:status-changed", snap);
}

#[tauri::command]
pub fn updater_get_status() -> Value {
    json!(status_store().lock().clone())
}

#[tauri::command]
pub async fn updater_check(app: AppHandle) -> Result<Value, String> {
    {
        let mut st = status_store().lock();
        st.status = "checking".into();
        st.error = None;
    }
    broadcast(&app);

    let updater_res = app.updater();
    let Ok(updater) = updater_res else {
        let mut st = status_store().lock();
        st.status = "not-available".into();
        st.error = if cfg!(debug_assertions) {
            None
        } else {
            Some("Updater endpoint is not configured".into())
        };
        let snap = st.clone();
        drop(st);
        broadcast(&app);
        return Ok(json!({ "success": cfg!(debug_assertions), "status": snap }));
    };

    match updater.check().await {
        Ok(Some(update)) => {
            let mut st = status_store().lock();
            st.status = "available".into();
            st.version = update.version.clone();
            st.latest_version = Some(update.version.clone());
            st.release_notes = update.body.clone();
            st.release_date = update.date.map(|d| d.to_string());
            let snap = st.clone();
            drop(st);
            broadcast(&app);
            Ok(json!({ "success": true, "status": snap }))
        }
        Ok(None) => {
            let mut st = status_store().lock();
            st.status = "not-available".into();
            let snap = st.clone();
            drop(st);
            broadcast(&app);
            Ok(json!({ "success": true, "status": snap }))
        }
        Err(e) => {
            let mut st = status_store().lock();
            st.status = if cfg!(debug_assertions) {
                "not-available".into()
            } else {
                "error".into()
            };
            st.error = if cfg!(debug_assertions) {
                None
            } else {
                Some(e.to_string())
            };
            let snap = st.clone();
            drop(st);
            broadcast(&app);
            Ok(json!({ "success": cfg!(debug_assertions), "error": e.to_string(), "status": snap }))
        }
    }
}

#[tauri::command]
pub async fn updater_download(app: AppHandle) -> Result<Value, String> {
    {
        let mut st = status_store().lock();
        st.status = "downloading".into();
        st.progress_percent = 0.0;
    }
    broadcast(&app);

    let updater = match app.updater() {
        Ok(u) => u,
        Err(e) => {
            let mut st = status_store().lock();
            st.status = "error".into();
            st.error = Some(e.to_string());
            drop(st);
            broadcast(&app);
            return Ok(json!({ "success": false, "error": e.to_string() }));
        }
    };

    match updater.check().await {
        Ok(Some(update)) => {
            let app_c = app.clone();
            let mut downloaded: usize = 0;
            let res = update
                .download_and_install(
                    move |chunk_len, content_len| {
                        downloaded += chunk_len;
                        let total = content_len.unwrap_or(0);
                        let pct = if total > 0 {
                            ((downloaded as f64 / total as f64) * 100.0).min(100.0)
                        } else {
                            0.0
                        };
                        {
                            let mut st = status_store().lock();
                            st.transferred = downloaded as u64;
                            st.total = total;
                            st.progress_percent = pct;
                        }
                        broadcast(&app_c);
                    },
                    || {},
                )
                .await;

            match res {
                Ok(()) => {
                    status_store().lock().status = "downloaded".into();
                    broadcast(&app);
                    Ok(json!({ "success": true }))
                }
                Err(e) => {
                    let mut st = status_store().lock();
                    st.status = "error".into();
                    st.error = Some(e.to_string());
                    drop(st);
                    broadcast(&app);
                    Ok(json!({ "success": false, "error": e.to_string() }))
                }
            }
        }
        Ok(None) => Ok(json!({ "success": false, "error": "Không có bản cập nhật mới" })),
        Err(e) => {
            let mut st = status_store().lock();
            st.status = "error".into();
            st.error = Some(e.to_string());
            drop(st);
            broadcast(&app);
            Ok(json!({ "success": false, "error": e.to_string() }))
        }
    }
}

#[tauri::command]
pub fn updater_install(app: AppHandle) -> Value {
    app.restart();
}
