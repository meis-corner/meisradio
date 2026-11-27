use crate::library::fast_parser::parse_fast_audio_metadata;
use crate::library::scanner::path_to_file_url;
use crate::security::{is_blocked_ssrf_host, sanitize_file_name, SUPPORTED_AUDIO_EXTS};
use crate::state::AppState;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, State};
use url::Url;

fn validate_public_https(url: &str) -> Result<Url, String> {
    let parsed = Url::parse(url).map_err(|_| "Access denied: Invalid or blocked cloud URL".to_string())?;
    let host = parsed.host_str().unwrap_or("");
    if parsed.scheme() == "https" && !is_blocked_ssrf_host(host) {
        return Ok(parsed);
    }
    Err("Access denied: Invalid or blocked cloud URL".into())
}

async fn download_stream_to_file(
    app: &AppHandle,
    client: &reqwest::Client,
    url: &str,
    dest_path: &Path,
    file_name: &str,
) -> Result<(), String> {
    validate_public_https(url)?;
    let mut resp = client.get(url).send().await.map_err(|e| e.to_string())?;
    validate_public_https(resp.url().as_str())?;
    if !resp.status().is_success() {
        return Err(format!("Google Drive từ chối tải file. Mã lỗi: {}", resp.status().as_u16()));
    }

    let total_bytes = resp.content_length().unwrap_or(0);
    let mut downloaded_bytes: u64 = 0;
    let mut file = File::create(dest_path).map_err(|e| e.to_string())?;
    let mut last_emit = Instant::now();

    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        file.write_all(&chunk).map_err(|e| e.to_string())?;
        downloaded_bytes += chunk.len() as u64;
        if last_emit.elapsed().as_millis() > 200 || (total_bytes > 0 && downloaded_bytes == total_bytes) {
            last_emit = Instant::now();
            let percent = downloaded_bytes
                .saturating_mul(100)
                .checked_div(total_bytes)
                .unwrap_or(0)
                .min(100);
            let _ = app.emit(
                "download-progress",
                json!({
                    "url": url,
                    "fileName": file_name,
                    "downloadedBytes": downloaded_bytes,
                    "totalBytes": total_bytes,
                    "percent": percent,
                }),
            );
        }
    }
    file.flush().map_err(|e| e.to_string())?;
    Ok(())
}

fn save_non_mp3_lrc_if_any(dest_path: &Path) {
    let ext = dest_path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_lowercase())
        .unwrap_or_default();
    if ext == "mp3" {
        return;
    }
    if let Some(meta) = parse_fast_audio_metadata(dest_path, true) {
        if let Some(lyrics) = meta.lyrics.filter(|s| !s.trim().is_empty()) {
            let _ = fs::write(dest_path.with_extension("lrc"), lyrics);
        }
    }
}

#[tauri::command]
pub async fn music_fetch_drive_files(
    state: State<'_, Arc<AppState>>,
    folder_id: String,
) -> Result<Value, String> {
    let cfg = state.config.get_config();
    let api_key = cfg
        .get("googleDriveApiKey")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if api_key.is_empty() {
        return Ok(json!({
            "success": false,
            "error": "Chưa cấu hình API Key! Vui lòng vào Cài đặt để thêm khóa API Google Drive của bạn."
        }));
    }

    let mut all_files: Vec<Value> = Vec::new();
    let mut page_token = String::new();
    loop {
        let mut url = format!(
            "https://www.googleapis.com/drive/v3/files?q='{}'+in+parents+and+trashed=false&pageSize=1000&fields=nextPageToken,files(id,name,mimeType)&key={}",
            folder_id, api_key
        );
        if !page_token.is_empty() {
            url.push_str(&format!("&pageToken={page_token}"));
        }
        let resp = match state.http_client.get(&url).send().await {
            Ok(r) => r,
            Err(e) => return Ok(json!({ "success": false, "error": e.to_string() })),
        };
        let data: Value = match resp.json().await {
            Ok(d) => d,
            Err(e) => return Ok(json!({ "success": false, "error": e.to_string() })),
        };
        if let Some(msg) = data.pointer("/error/message").and_then(|v| v.as_str()) {
            return Ok(json!({ "success": false, "error": msg }));
        }
        if let Some(arr) = data.get("files").and_then(|v| v.as_array()) {
            all_files.extend(arr.iter().cloned());
        }
        match data.get("nextPageToken").and_then(|v| v.as_str()) {
            Some(tok) if !tok.is_empty() => page_token = tok.to_string(),
            _ => break,
        }
    }

    let tracks: Vec<Value> = all_files
        .into_iter()
        .filter(|f| {
            let mime_ok = f
                .get("mimeType")
                .and_then(|v| v.as_str())
                .is_some_and(|m| m.starts_with("audio/"));
            let name_ok = f
                .get("name")
                .and_then(|v| v.as_str())
                .is_some_and(|n| {
                    let lower = n.to_lowercase();
                    SUPPORTED_AUDIO_EXTS.iter().any(|ext| lower.ends_with(ext))
                });
            mime_ok || name_ok
        })
        .filter_map(|file| {
            let id = file.get("id")?.as_str()?;
            let name = file.get("name")?.as_str()?;
            let ext = Path::new(name)
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("MP3")
                .to_uppercase();
            let stem = Path::new(name)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(name);
            Some(json!({
                "id": format!("gd-{id}"),
                "title": stem,
                "artist": "Google Drive",
                "album": "Cloud",
                "duration": 0,
                "format": ext,
                "isCloud": true,
                "isOnline": true,
                "platform": "drive",
                "url": format!("https://www.googleapis.com/drive/v3/files/{id}?alt=media&key={api_key}&acknowledgeAbuse=true"),
                "coverArt": Value::Null,
            }))
        })
        .collect();

    Ok(json!({ "success": true, "tracks": tracks }))
}

#[tauri::command]
pub async fn music_download_cloud_file(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    url: String,
    filename: String,
    _existing_tracks: Option<Vec<Value>>,
) -> Result<Value, String> {
    let cfg = state.config.get_config();
    let Some(root_str) = cfg.get("libraryPath").and_then(|v| v.as_str()) else {
        return Ok(json!({ "success": false, "error": "Chưa cấu hình thư mục Thư viện trong Cài đặt!" }));
    };
    let root = Path::new(root_str);
    if !root.exists() {
        return Ok(json!({ "success": false, "error": "Chưa cấu hình thư mục Thư viện trong Cài đặt!" }));
    }

    let mut safe_name = sanitize_file_name(if filename.trim().is_empty() {
        "cloud_track.mp3"
    } else {
        &filename
    });
    if safe_name.is_empty() {
        safe_name = "cloud_track.mp3".into();
    }
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let temp_path = root.join(format!("temp_cloud_{ts}_{safe_name}"));
    let save_path = root.join(&safe_name);

    match download_stream_to_file(&app, &state.ssrf_safe_client, &url, &temp_path, &safe_name).await {
        Ok(()) => {
            if save_path.exists() {
                let _ = fs::remove_file(&save_path);
            }
            if let Err(e) = fs::rename(&temp_path, &save_path) {
                let _ = fs::remove_file(&temp_path);
                return Ok(json!({ "success": false, "error": e.to_string() }));
            }
            save_non_mp3_lrc_if_any(&save_path);
            Ok(json!({ "success": true, "localPath": path_to_file_url(&save_path) }))
        }
        Err(e) => {
            let _ = fs::remove_file(&temp_path);
            Ok(json!({ "success": false, "error": e }))
        }
    }
}

#[tauri::command]
pub async fn music_download_multiple_files(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    files: Vec<Value>,
    existing_tracks: Option<Vec<Value>>,
) -> Result<Value, String> {
    let cfg = state.config.get_config();
    let Some(root_str) = cfg.get("libraryPath").and_then(|v| v.as_str()) else {
        return Ok(json!({ "success": false, "error": "Chưa cấu hình thư mục Thư viện trong Cài đặt!" }));
    };
    let root = Path::new(root_str);
    if !root.exists() {
        return Ok(json!({ "success": false, "error": "Chưa cấu hình thư mục Thư viện trong Cài đặt!" }));
    }

    let make_key = |t: &str, a: &str| format!("{}:::{}", t.trim().to_lowercase(), a.trim().to_lowercase());
    let mut existing_keys: HashSet<String> = HashSet::new();
    for tr in existing_tracks.unwrap_or_default() {
        if let (Some(t), Some(a)) = (
            tr.get("title").and_then(|v| v.as_str()),
            tr.get("artist").and_then(|v| v.as_str()),
        ) {
            existing_keys.insert(make_key(t, a));
        }
    }

    let mut downloaded_tracks = Vec::new();
    let total = files.len();
    for (i, file) in files.iter().enumerate() {
        let _ = app.emit(
            "download-progress",
            json!({
                "current": i + 1,
                "total": total,
                "fileName": file.get("title").and_then(|v| v.as_str()).unwrap_or("Đang tải..."),
            }),
        );
        if i > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        }

        let Some(url) = file.get("url").and_then(|v| v.as_str()) else {
            continue;
        };
        let raw_title = file
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("track")
            .trim_start_matches(|c: char| c.is_ascii_digit() || matches!(c, ' ' | '.' | '-' | '_'))
            .trim()
            .to_string();
        let safe_title = sanitize_file_name(if raw_title.is_empty() { "track" } else { &raw_title });
        let ext = file
            .get("format")
            .and_then(|v| v.as_str())
            .map(|s| s.to_lowercase())
            .unwrap_or_else(|| "mp3".into());
        let filename = format!("{safe_title}.{ext}");
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let temp_path = root.join(format!("temp_{ts}_{filename}"));
        let dest_path = root.join(&filename);

        if download_stream_to_file(&app, &state.ssrf_safe_client, url, &temp_path, &filename)
            .await
            .is_err()
        {
            let _ = fs::remove_file(&temp_path);
            continue;
        }

        let meta = parse_fast_audio_metadata(&temp_path, true).unwrap_or_default();
        let title = meta
            .title
            .as_deref()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| raw_title.clone());
        let artist = meta
            .artist
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "Unknown Artist".into());
        let album = meta
            .album
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "Unknown Album".into());

        if !existing_keys.insert(make_key(&title, &artist)) {
            let _ = fs::remove_file(&temp_path);
            continue;
        }

        if dest_path.exists() {
            let _ = fs::remove_file(&dest_path);
        }
        if fs::rename(&temp_path, &dest_path).is_err() {
            let _ = fs::remove_file(&temp_path);
            continue;
        }
        save_non_mp3_lrc_if_any(&dest_path);

        let dest_str = dest_path.to_string_lossy().into_owned();
        let new_track = json!({
            "id": dest_str,
            "filePath": path_to_file_url(&dest_path),
            "title": title,
            "artist": artist,
            "album": album,
            "duration": meta.duration.unwrap_or(0.0),
            "format": meta.format.unwrap_or_else(|| ext.to_uppercase()),
            "bitrate": meta.bitrate,
            "sampleRate": meta.sample_rate,
            "bitDepth": meta.bits_per_sample,
            "lossless": meta.lossless,
            "replayGainTrack": meta.replay_gain_track,
            "replayGainAlbum": meta.replay_gain_album,
            "coverArt": Value::Null,
            "isCloud": false,
        });

        let mtime = fs::metadata(&dest_path)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs_f64() * 1000.0)
            .unwrap_or(0.0);
        state.db.set_metadata(&dest_str, mtime, &new_track);
        downloaded_tracks.push(new_track);
    }

    Ok(json!({ "success": true, "tracks": downloaded_tracks }))
}
