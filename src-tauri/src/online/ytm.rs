use crate::library::scanner::path_to_file_url;
use crate::security::{sanitize_directory_name, sanitize_file_name};
use crate::state::AppState;
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, State};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogResult};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const YTM_ORIGIN: &str = "https://music.youtube.com";
const YTM_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36";

fn encode_q(s: &str) -> String {
    utf8_percent_encode(s, NON_ALPHANUMERIC).to_string()
}

pub fn generate_sapisid_hash(cookie: &str) -> Option<String> {
    let mut sapisid: Option<&str> = None;
    for part in cookie.split(';') {
        let p = part.trim();
        if let Some(v) = p.strip_prefix("SAPISID=") {
            sapisid = Some(v.trim());
            break;
        }
        if let Some(v) = p.strip_prefix("__Secure-3PAPISID=") {
            sapisid = Some(v.trim());
        }
    }
    let sap = sapisid?;
    if sap.is_empty() {
        return None;
    }
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let input = format!("{ts} {sap} {YTM_ORIGIN}");
    let mut hasher = Sha1::new();
    hasher.update(input.as_bytes());
    let digest = hasher.finalize();
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    Some(format!("SAPISIDHASH {ts}_{hex}"))
}

fn ytm_headers(cookie: Option<&str>) -> reqwest::header::HeaderMap {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert("Content-Type", "application/json".parse().unwrap());
    headers.insert("User-Agent", YTM_UA.parse().unwrap());
    headers.insert("Origin", YTM_ORIGIN.parse().unwrap());
    if let Some(c) = cookie.filter(|s| !s.trim().is_empty()) {
        if let Ok(hv) = c.parse() {
            headers.insert("Cookie", hv);
        }
        if let Some(auth) = generate_sapisid_hash(c) {
            if let Ok(av) = auth.parse() {
                headers.insert("Authorization", av);
            }
        }
    }
    headers
}

fn extract_covers(thumbnails: &[Value], video_id: Option<&str>) -> (Option<String>, Option<String>) {
    let fallback = video_id
        .filter(|id| !id.is_empty())
        .map(|id| format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg"));
    let first_url = thumbnails
        .first()
        .and_then(|t| t.get("url").and_then(|v| v.as_str()))
        .map(|s| s.to_string());
    let last_url = thumbnails
        .last()
        .and_then(|t| t.get("url").and_then(|v| v.as_str()))
        .map(|s| {
            if s.contains("lh3.googleusercontent.com") && !s.contains("w544-h544") {
                if let Some((base, _)) = s.rsplit_once('=') {
                    return format!("{base}=w544-h544-l90-rj");
                }
            }
            s.to_string()
        });
    (first_url.or_else(|| fallback.clone()), last_url.or(fallback))
}

fn runs_text(v: &Value) -> String {
    v.as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(|r| r.get("text").and_then(|t| t.as_str()))
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default()
}

fn parse_ytm_item(item: &Value) -> Option<Value> {
    if let Some(r) = item.get("musicResponsiveListItemRenderer") {
        let video_id = r
            .pointer("/playlistItemData/videoId")
            .or_else(|| {
                r.pointer("/overlay/musicItemThumbnailOverlayRenderer/content/musicPlayButtonRenderer/playNavigationEndpoint/watchEndpoint/videoId")
            })
            .or_else(|| {
                r.pointer("/flexColumns/0/musicResponsiveListItemFlexColumnRenderer/text/runs/0/navigationEndpoint/watchEndpoint/videoId")
            })
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        let browse_id = r
            .pointer("/navigationEndpoint/browseEndpoint/browseId")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        if video_id.is_none() && browse_id.is_none() {
            return None;
        }
        let is_artist = browse_id
            .as_deref()
            .is_some_and(|b| b.starts_with("UC") || b.starts_with("FE") || b.starts_with("MP"));
        let title = r
            .pointer("/flexColumns/0/musicResponsiveListItemFlexColumnRenderer/text/runs")
            .map(runs_text)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Unknown".into());
        let subtitle = r
            .pointer("/flexColumns/1/musicResponsiveListItemFlexColumnRenderer/text/runs")
            .map(runs_text)
            .filter(|s| !s.is_empty())
            .unwrap_or_default();
        let thumbs = r
            .pointer("/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails")
            .and_then(|v| v.as_array())
            .map(|v| v.as_slice())
            .unwrap_or(&[]);
        let (cover, cover_hi) = extract_covers(thumbs, video_id.as_deref());

        return Some(json!({
            "title": title,
            "subtitle": subtitle,
            "videoId": video_id,
            "playlistId": if is_artist { None } else { browse_id.clone() },
            "browseId": browse_id,
            "isArtist": is_artist,
            "thumbnails": cover.map(|u| vec![json!({ "url": u })]).unwrap_or_default(),
            "coverArtHighRes": cover_hi,
            "style": "LIST",
        }));
    }

    if let Some(r) = item.get("musicTwoRowItemRenderer") {
        let video_id = r
            .pointer("/navigationEndpoint/watchEndpoint/videoId")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let playlist_id = r
            .pointer("/navigationEndpoint/watchPlaylistEndpoint/playlistId")
            .or_else(|| r.pointer("/navigationEndpoint/browseEndpoint/browseId"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        if video_id.is_none() && playlist_id.is_none() {
            return None;
        }
        let is_artist = playlist_id
            .as_deref()
            .is_some_and(|b| b.starts_with("UC"));
        let title = runs_text(r.pointer("/title/runs").unwrap_or(&Value::Null));
        let subtitle = runs_text(r.pointer("/subtitle/runs").unwrap_or(&Value::Null));
        let thumbs = r
            .pointer("/thumbnailRenderer/musicThumbnailRenderer/thumbnail/thumbnails")
            .and_then(|v| v.as_array())
            .map(|v| v.as_slice())
            .unwrap_or(&[]);
        let (cover, cover_hi) = extract_covers(thumbs, video_id.as_deref());

        return Some(json!({
            "title": if title.is_empty() { "Unknown".into() } else { title },
            "subtitle": subtitle,
            "videoId": video_id,
            "playlistId": if is_artist { None } else { playlist_id.clone() },
            "browseId": playlist_id,
            "isArtist": is_artist,
            "thumbnails": cover.map(|u| vec![json!({ "url": u })]).unwrap_or_default(),
            "coverArtHighRes": cover_hi,
            "style": "CARD",
        }));
    }

    None
}

async fn ytm_browse_raw(
    state: &AppState,
    browse_id: &str,
) -> Result<Value, String> {
    let cfg = state.config.get_config();
    let cookie = cfg.get("ytCookie").and_then(|v| v.as_str());
    let body = json!({
        "context": {
            "client": {
                "clientName": "WEB_REMIX",
                "clientVersion": "1.20240108.01.00",
                "hl": "vi",
                "gl": "VN"
            }
        },
        "browseId": browse_id,
    });
    let resp = state
        .http_client
        .post("https://music.youtube.com/youtubei/v1/browse?prettyPrint=false")
        .headers(ytm_headers(cookie))
        .json(&body)
        .timeout(Duration::from_secs(12))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    resp.json::<Value>().await.map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn music_search_online(
    state: State<'_, Arc<AppState>>,
    query: String,
) -> Result<Value, String> {
    let q = query.trim().to_string();
    if q.is_empty() {
        return Ok(json!({ "success": true, "sections": [] }));
    }

    let cfg = state.config.get_config();
    let cookie = cfg
        .get("ytCookie")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let ytdlp = state.paths.ytdlp_path();
    let q_clone = q.clone();

    let ytdlp_fut = tokio::task::spawn_blocking(move || {
        let mut cmd = Command::new(ytdlp);
        cmd.args([
            &format!("ytsearch10:{q_clone}"),
            "--dump-single-json",
            "--flat-playlist",
            "--no-warnings",
        ]);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        let out = cmd.output().ok()?;
        if !out.status.success() {
            return None;
        }
        serde_json::from_slice::<Value>(&out.stdout).ok()
    });

    let ytm_body = json!({
        "context": {
            "client": {
                "clientName": "WEB_REMIX",
                "clientVersion": "1.20240108.01.00",
                "hl": "vi",
                "gl": "VN"
            }
        },
        "query": q,
    });
    let ytm_fut = state
        .http_client
        .post("https://music.youtube.com/youtubei/v1/search?prettyPrint=false")
        .headers(ytm_headers(cookie.as_deref()))
        .json(&ytm_body)
        .timeout(Duration::from_secs(12))
        .send();

    let (ytdlp_res, ytm_res) = tokio::join!(ytdlp_fut, ytm_fut);

    let mut sections: Vec<Value> = Vec::new();
    let mut seen_titles: HashSet<String> = HashSet::new();

    if let Ok(Some(output)) = ytdlp_res {
        let entries = output
            .get("entries")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_else(|| vec![output]);
        let tracks: Vec<Value> = entries
            .into_iter()
            .filter_map(|track| {
                let id = track.get("id").and_then(|v| v.as_str())?.to_string();
                let title = track.get("title").and_then(|v| v.as_str()).unwrap_or("Unknown");
                let sub = track
                    .get("channel")
                    .or_else(|| track.get("uploader"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("YouTube");
                let thumb_url = track
                    .pointer("/thumbnails/0/url")
                    .or_else(|| track.get("thumbnail"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg"));
                Some(json!({
                    "title": title,
                    "subtitle": sub,
                    "videoId": id,
                    "playlistId": Value::Null,
                    "isArtist": false,
                    "thumbnails": [{ "url": thumb_url }],
                    "coverArtHighRes": format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg"),
                    "style": "LIST",
                }))
            })
            .collect();
        if !tracks.is_empty() {
            seen_titles.insert("bài hát".into());
            sections.push(json!({ "title": "Bài hát (Mở rộng)", "contents": tracks }));
        }
    }

    if let Ok(resp) = ytm_res {
        if let Ok(data) = resp.json::<Value>().await {
            if let Some(sec_list) = data
                .pointer("/contents/tabbedSearchResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents")
                .and_then(|v| v.as_array())
            {
                for raw_sec in sec_list {
                    let sec = raw_sec
                        .pointer("/itemSectionRenderer/contents/0")
                        .unwrap_or(raw_sec);
                    let shelf = sec
                        .get("musicShelfRenderer")
                        .or_else(|| sec.get("musicCardShelfRenderer"))
                        .or_else(|| sec.get("musicCarouselShelfRenderer"));
                    let Some(shelf) = shelf else { continue };

                    let title = {
                        let t1 = runs_text(shelf.pointer("/title/runs").unwrap_or(&Value::Null));
                        if !t1.is_empty() {
                            t1
                        } else {
                            let t2 = runs_text(
                                shelf
                                    .pointer("/header/musicCardShelfHeaderBasicRenderer/title/runs")
                                    .unwrap_or(&Value::Null),
                            );
                            if t2.is_empty() {
                                format!("Kết quả {}", sections.len() + 1)
                            } else {
                                t2
                            }
                        }
                    };
                    let lower = title.to_lowercase();
                    if lower.contains("bài hát") || lower == "songs" || seen_titles.contains(&title) {
                        continue;
                    }
                    let mut items: Vec<Value> = shelf
                        .get("contents")
                        .and_then(|v| v.as_array())
                        .map(|arr| arr.iter().filter_map(parse_ytm_item).collect())
                        .unwrap_or_default();
                    if items.is_empty() {
                        if let Some(card) = sec.get("musicCardShelfRenderer") {
                            if let Some(parsed) = parse_ytm_item(&json!({
                                "musicResponsiveListItemRenderer": card
                            })) {
                                items.push(parsed);
                            }
                        }
                    }
                    if !items.is_empty() {
                        seen_titles.insert(title.clone());
                        sections.push(json!({ "title": title, "contents": items }));
                    }
                }
            }
        }
    }

    Ok(json!({ "success": true, "sections": sections }))
}

#[tauri::command]
pub fn music_get_stream_url(state: State<'_, Arc<AppState>>, track: Value) -> Value {
    let port = state
        .stream_port
        .load(std::sync::atomic::Ordering::Relaxed);
    let id = track.get("id").and_then(|v| v.as_str()).unwrap_or("");
    let orig_id = track
        .get("originalId")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let platform = track
        .get("platform")
        .and_then(|v| v.as_str())
        .unwrap_or("youtube");

    if platform == "drive" || id.starts_with("gd-") {
        let u = track.get("url").and_then(|v| v.as_str()).unwrap_or("");
        return json!({
            "success": true,
            "url": format!("http://127.0.0.1:{port}/play?id={}&platform=drive&url={}", encode_q(id), encode_q(u))
        });
    }
    if platform == "soundcloud" || id.starts_with("sc-") {
        let raw_id = if !orig_id.is_empty() {
            orig_id
        } else {
            id.strip_prefix("sc-").unwrap_or(id)
        };
        let pl = track
            .get("permalinkUrl")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        return json!({
            "success": true,
            "url": format!("http://127.0.0.1:{port}/play?id=sc-{raw_id}&platform=soundcloud&url={}", encode_q(pl))
        });
    }
    if platform == "youtube" {
        return json!({
            "success": true,
            "url": format!("http://127.0.0.1:{port}/play?id={orig_id}")
        });
    }
    json!({ "success": false, "error": "Chưa hỗ trợ nền tảng này" })
}

#[tauri::command]
pub async fn music_download_online(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    track: Value,
) -> Result<Value, String> {
    let cfg = state.config.get_config();
    let Some(root_str) = cfg.get("libraryPath").and_then(|v| v.as_str()) else {
        return Ok(json!({ "success": false, "error": "Chưa cấu hình Thư mục thư viện" }));
    };

    let album_raw = track
        .get("album")
        .and_then(|v| v.as_str())
        .unwrap_or("Singles");
    let mut safe_album = sanitize_directory_name(album_raw);
    if safe_album.is_empty() {
        safe_album = "Singles".into();
    }
    let album_path = Path::new(root_str).join(&safe_album);
    let _ = fs::create_dir_all(&album_path);

    let title_raw = track
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("Unknown");
    let mut safe_title = sanitize_file_name(title_raw);
    if safe_title.is_empty() {
        safe_title = "Unknown".into();
    }
    let mut dest_path = album_path.join(format!("{safe_title}.mp3"));

    if dest_path.exists() {
        let is_en = cfg.get("language").and_then(|v| v.as_str()) == Some("en");
        let app_clone = app.clone();
        let st = safe_title.clone();
        let sa = safe_album.clone();
        let choice = tokio::task::spawn_blocking(move || {
            let msg = if is_en {
                format!("Track \"{st}\" already exists in folder \"{sa}\".\nYes = Replace, No = Save as New File")
            } else {
                format!("Bài hát \"{st}\" đã có sẵn trong thư mục \"{sa}\".\nYes = Thay thế, No = Lưu thành tệp mới")
            };
            app_clone
                .dialog()
                .message(msg)
                .title(if is_en { "File Already Exists" } else { "Tệp đã tồn tại" })
                .buttons(MessageDialogButtons::YesNoCancel)
                .blocking_show_with_result()
        })
        .await
        .map_err(|e| e.to_string())?;

        match choice {
            MessageDialogResult::Cancel => return Ok(json!({ "success": false, "canceled": true })),
            MessageDialogResult::No => {
                let ts = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or(0);
                dest_path = album_path.join(format!("{safe_title}_{ts}.mp3"));
            }
            _ => {
                let _ = fs::remove_file(&dest_path);
            }
        }
    }

    let platform = track
        .get("platform")
        .and_then(|v| v.as_str())
        .unwrap_or("youtube");
    let orig_id = track
        .get("originalId")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let download_target = if platform == "soundcloud" {
        track
            .get("permalinkUrl")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("https://api.soundcloud.com/tracks/{orig_id}"))
    } else {
        orig_id
    };

    let ytdlp = state.paths.ytdlp_path();
    let bin_dir = state.paths.bin_dir.clone();
    let cookie = cfg
        .get("ytCookie")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let is_sc = platform == "soundcloud";
    let dest_clone = dest_path.clone();

    let _ = app.emit(
        "download-progress",
        json!({ "fileName": format!("{safe_title}.mp3"), "percent": 0 }),
    );

    let result = tokio::task::spawn_blocking(move || {
        let mut args = vec![
            "-x".into(),
            "--audio-format".into(),
            "mp3".into(),
            "--audio-quality".into(),
            "0".into(),
            "-o".into(),
            dest_clone.to_string_lossy().into_owned(),
            "--embed-metadata".into(),
            "--embed-thumbnail".into(),
            "--ffmpeg-location".into(),
            bin_dir.to_string_lossy().into_owned(),
            "--no-warnings".into(),
        ];
        if !is_sc {
            args.extend([
                "--extractor-args".into(),
                "youtube:player-client=android,web,ios".into(),
            ]);
            if let Some(c) = cookie.filter(|s| !s.is_empty()) {
                args.extend(["--add-header".into(), format!("Cookie: {c}")]);
            }
        }
        args.push(download_target);

        let mut cmd = Command::new(ytdlp);
        cmd.args(&args);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        let out = cmd.output().map_err(|e| e.to_string())?;
        if out.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).into_owned())
        }
    })
    .await
    .map_err(|e| e.to_string())?;

    let _ = app.emit(
        "download-progress",
        json!({ "fileName": format!("{safe_title}.mp3"), "percent": 100 }),
    );

    match result {
        Ok(()) => Ok(json!({ "success": true, "localPath": path_to_file_url(&dest_path) })),
        Err(e) => Ok(json!({ "success": false, "error": e })),
    }
}

#[tauri::command]
pub async fn music_get_home_dashboard(state: State<'_, Arc<AppState>>) -> Result<Value, String> {
    let cfg = state.config.get_config();
    let has_cookie = cfg
        .get("ytCookie")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.trim().is_empty());
    if !has_cookie {
        return Ok(json!({ "success": false, "error": "Chưa đăng nhập" }));
    }

    let data = match ytm_browse_raw(&state, "FEmusic_home").await {
        Ok(d) => d,
        Err(e) => return Ok(json!({ "success": false, "error": format!("Lỗi kết nối: {e}") })),
    };

    let Some(tabs) = data
        .pointer("/contents/singleColumnBrowseResultsRenderer/tabs")
        .and_then(|v| v.as_array())
    else {
        return Ok(json!({ "success": false, "error": "Cookie hết hạn hoặc bị Google từ chối" }));
    };

    let sec_list = tabs
        .first()
        .and_then(|t| t.pointer("/tabRenderer/content/sectionListRenderer/contents"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let mut sections = Vec::new();
    let mut seen = HashSet::new();

    for raw_sec in sec_list {
        let sec = raw_sec
            .pointer("/itemSectionRenderer/contents/0")
            .unwrap_or(&raw_sec);
        let carousel = sec
            .get("musicCarouselShelfRenderer")
            .or_else(|| sec.get("musicImmersiveCarouselShelfRenderer"))
            .or_else(|| sec.get("musicShelfRenderer"));
        let Some(car) = carousel else { continue };

        let header = car
            .pointer("/header/musicCarouselShelfBasicHeaderRenderer")
            .or_else(|| car.pointer("/header/musicImmersiveCarouselShelfBasicHeaderRenderer"));
        let title = header
            .and_then(|h| h.pointer("/title/runs"))
            .map(runs_text)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Gợi ý cho bạn".into());

        if !seen.insert(title.clone()) {
            continue;
        }
        let items: Vec<Value> = car
            .get("contents")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().filter_map(parse_ytm_item).collect())
            .unwrap_or_default();
        if !items.is_empty() {
            sections.push(json!({ "title": title, "contents": items }));
        }
    }

    Ok(json!({ "success": true, "data": sections }))
}

#[tauri::command]
pub async fn music_log_watch_history(
    state: State<'_, Arc<AppState>>,
    video_id: String,
) -> Result<Value, String> {
    let cfg = state.config.get_config();
    let Some(cookie) = cfg.get("ytCookie").and_then(|v| v.as_str()) else {
        return Ok(json!({ "success": false }));
    };
    let body = json!({
        "context": {
            "client": { "clientName": "WEB_REMIX", "clientVersion": "1.20240108.01.00", "hl": "vi", "gl": "VN" }
        },
        "videoId": video_id,
    });
    match state
        .http_client
        .post("https://music.youtube.com/youtubei/v1/player?prettyPrint=false")
        .headers(ytm_headers(Some(cookie)))
        .json(&body)
        .timeout(Duration::from_secs(10))
        .send()
        .await
    {
        Ok(_) => Ok(json!({ "success": true })),
        Err(e) => Ok(json!({ "success": false, "error": e.to_string() })),
    }
}

#[tauri::command]
pub async fn music_get_up_next(
    state: State<'_, Arc<AppState>>,
    video_id: String,
) -> Result<Value, String> {
    let cfg = state.config.get_config();
    let cookie = cfg.get("ytCookie").and_then(|v| v.as_str());
    let body = json!({
        "context": {
            "client": { "clientName": "WEB_REMIX", "clientVersion": "1.20240108.01.00", "hl": "vi", "gl": "VN" }
        },
        "videoId": video_id,
        "playlistId": format!("RDAMVM{video_id}"),
    });
    let resp = match state
        .http_client
        .post("https://music.youtube.com/youtubei/v1/next?prettyPrint=false")
        .headers(ytm_headers(cookie))
        .json(&body)
        .timeout(Duration::from_secs(12))
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => return Ok(json!({ "success": false, "error": e.to_string() })),
    };

    let data: Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => return Ok(json!({ "success": false, "error": e.to_string() })),
    };

    let tab_content = data
        .pointer("/contents/singleColumnMusicWatchNextResultsRenderer/tabbedRenderer/watchNextTabbedResultsRenderer/tabs/0/tabRenderer/content")
        .unwrap_or(&Value::Null);
    let contents = tab_content
        .pointer("/musicQueueRenderer/content/playlistPanelRenderer/contents")
        .or_else(|| tab_content.pointer("/playlistPanelRenderer/contents"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let tracks: Vec<Value> = contents
        .into_iter()
        .filter_map(|item| {
            let r = item.get("playlistPanelVideoRenderer")?;
            let vid = r.get("videoId").and_then(|v| v.as_str())?;
            let title = r
                .pointer("/title/runs/0/text")
                .and_then(|v| v.as_str())
                .unwrap_or("Unknown");
            let artist = runs_text(r.pointer("/longBylineText/runs").unwrap_or(&Value::Null));
            let thumbs = r
                .pointer("/thumbnail/thumbnails")
                .and_then(|v| v.as_array())
                .map(|v| v.as_slice())
                .unwrap_or(&[]);
            let (cover, cover_hi) = extract_covers(thumbs, Some(vid));
            Some(json!({
                "id": format!("yt-{vid}"),
                "originalId": vid,
                "title": title,
                "artist": if artist.is_empty() { "YouTube".into() } else { artist },
                "album": "YouTube Music",
                "duration": 0,
                "format": "STREAM",
                "isCloud": true,
                "isOnline": true,
                "platform": "youtube",
                "coverArt": cover,
                "coverArtHighRes": cover_hi,
            }))
        })
        .collect();

    Ok(json!({ "success": true, "tracks": tracks }))
}

#[tauri::command]
pub async fn music_get_ytm_playlist(
    state: State<'_, Arc<AppState>>,
    playlist_id: String,
) -> Result<Value, String> {
    let target = if playlist_id.starts_with("PL")
        || playlist_id.starts_with("RD")
        || playlist_id.starts_with("OL")
    {
        format!("VL{playlist_id}")
    } else {
        playlist_id
    };

    let data = match ytm_browse_raw(&state, &target).await {
        Ok(d) => d,
        Err(e) => return Ok(json!({ "success": false, "error": format!("Lỗi tải danh sách: {e}") })),
    };

    let two_col = data
        .pointer("/contents/twoColumnBrowseResultsRenderer/secondaryContents/sectionListRenderer/contents")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let one_col = data
        .pointer("/contents/singleColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let mut contents = Vec::new();
    for sec in two_col.into_iter().chain(one_col) {
        if let Some(arr) = sec
            .pointer("/musicPlaylistShelfRenderer/contents")
            .or_else(|| sec.pointer("/musicShelfRenderer/contents"))
            .and_then(|v| v.as_array())
        {
            contents = arr.clone();
            break;
        }
    }

    let tracks: Vec<Value> = contents
        .into_iter()
        .filter_map(|item| {
            let r = item.get("musicResponsiveListItemRenderer")?;
            let vid = r
                .pointer("/playlistItemData/videoId")
                .or_else(|| r.pointer("/overlay/musicItemThumbnailOverlayRenderer/content/musicPlayButtonRenderer/playNavigationEndpoint/watchEndpoint/videoId"))
                .or_else(|| r.pointer("/flexColumns/0/musicResponsiveListItemFlexColumnRenderer/text/runs/0/navigationEndpoint/watchEndpoint/videoId"))
                .and_then(|v| v.as_str())?;
            let title = runs_text(
                r.pointer("/flexColumns/0/musicResponsiveListItemFlexColumnRenderer/text/runs")
                    .unwrap_or(&Value::Null),
            );
            let artist = runs_text(
                r.pointer("/flexColumns/1/musicResponsiveListItemFlexColumnRenderer/text/runs")
                    .unwrap_or(&Value::Null),
            );
            let thumbs = r
                .pointer("/thumbnail/musicThumbnailRenderer/thumbnail/thumbnails")
                .and_then(|v| v.as_array())
                .map(|v| v.as_slice())
                .unwrap_or(&[]);
            let (cover, cover_hi) = extract_covers(thumbs, Some(vid));
            Some(json!({
                "id": format!("yt-{vid}"),
                "originalId": vid,
                "title": if title.is_empty() { "Unknown".into() } else { title },
                "artist": if artist.is_empty() { "YouTube".into() } else { artist },
                "album": "YouTube Music",
                "duration": 0,
                "format": "STREAM",
                "isCloud": true,
                "isOnline": true,
                "platform": "youtube",
                "coverArt": cover,
                "coverArtHighRes": cover_hi,
            }))
        })
        .collect();

    Ok(json!({ "success": true, "tracks": tracks }))
}

#[tauri::command]
pub async fn music_get_ytm_artist(
    state: State<'_, Arc<AppState>>,
    artist_id: String,
) -> Result<Value, String> {
    let data = match ytm_browse_raw(&state, &artist_id).await {
        Ok(d) => d,
        Err(e) => return Ok(json!({ "success": false, "error": format!("Lỗi tải nghệ sĩ: {e}") })),
    };

    let sections = data
        .pointer("/contents/singleColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let mut tracks = Vec::new();
    for sec in sections {
        let shelf = sec
            .get("musicShelfRenderer")
            .or_else(|| sec.get("musicCarouselShelfRenderer"));
        let Some(shelf) = shelf else { continue };
        for item in shelf
            .get("contents")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
        {
            if let Some(parsed) = parse_ytm_item(item) {
                let vid = parsed.get("videoId").and_then(|v| v.as_str());
                let is_art = parsed.get("isArtist").and_then(|v| v.as_bool()).unwrap_or(false);
                if let (Some(v), false) = (vid, is_art) {
                    tracks.push(json!({
                        "id": format!("yt-{v}"),
                        "originalId": v,
                        "title": parsed.get("title").cloned().unwrap_or(json!("Unknown")),
                        "artist": parsed.get("subtitle").cloned().unwrap_or(json!("Unknown")),
                        "album": "YouTube Music",
                        "duration": 0,
                        "format": "STREAM",
                        "isCloud": true,
                        "isOnline": true,
                        "platform": "youtube",
                        "coverArt": parsed.pointer("/thumbnails/0/url").cloned().unwrap_or(Value::Null),
                        "coverArtHighRes": parsed.get("coverArtHighRes").cloned().unwrap_or(Value::Null),
                    }));
                }
            }
        }
    }

    Ok(json!({ "success": true, "tracks": tracks }))
}

#[tauri::command]
pub async fn music_preload_stream(
    state: State<'_, Arc<AppState>>,
    target_id: String,
) -> Result<Value, String> {
    if state.covers.get_stream_url(&target_id).is_some() {
        return Ok(json!({ "success": true }));
    }
    let ytdlp = state.paths.ytdlp_path();
    let cookie = state
        .config
        .get_config()
        .get("ytCookie")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let tid = target_id.clone();
    let resolved = tokio::task::spawn_blocking(move || {
        let mut args = vec![
            "--dump-single-json".into(),
            "-f".into(),
            "bestaudio/best".into(),
            "--no-warnings".into(),
            "--extractor-args".into(),
            "youtube:player-client=android".into(),
        ];
        if let Some(c) = cookie.filter(|s| !s.is_empty()) {
            args.extend(["--add-header".into(), format!("Cookie: {c}")]);
        }
        args.push(tid);
        let mut cmd = Command::new(ytdlp);
        cmd.args(&args);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        let out = cmd.output().ok()?;
        if !out.status.success() {
            return None;
        }
        let info: Value = serde_json::from_slice(&out.stdout).ok()?;
        info.get("url").and_then(|v| v.as_str()).map(|s| s.to_string())
    })
    .await
    .ok()
    .flatten();

    if let Some(url) = resolved {
        state.covers.set_stream_url(target_id, url, 18_000);
        Ok(json!({ "success": true }))
    } else {
        Ok(json!({ "success": false }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_generate_sapisid_hash_format() {
        let h = generate_sapisid_hash("foo=1; SAPISID=abc123; bar=2").expect("hash");
        assert!(h.starts_with("SAPISIDHASH "));
        let parts: Vec<&str> = h.split('_').collect();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[1].len(), 40);
        assert!(generate_sapisid_hash("foo=1; bar=2").is_none());
    }
}
