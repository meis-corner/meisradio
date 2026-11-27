use crate::state::AppState;
use once_cell_shim::ScClientCache;
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use regex::Regex;
use reqwest::Client;
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::State;

const SC_API_V2: &str = "https://api-v2.soundcloud.com";
const FALLBACK_CLIENT_ID: &str = "IysGhRTI7AdLDwRrKw5hy3UqwhvyW3Vw";

mod once_cell_shim {
    use parking_lot::Mutex;
    use std::time::Instant;
    pub struct ScClientCache {
        pub inner: Mutex<Option<(String, Instant)>>,
    }
    impl ScClientCache {
        pub const fn new() -> Self {
            Self {
                inner: Mutex::new(None),
            }
        }
    }
}

static CLIENT_ID_CACHE: ScClientCache = ScClientCache::new();

pub async fn get_soundcloud_client_id(client: &Client) -> String {
    {
        let guard = CLIENT_ID_CACHE.inner.lock();
        if let Some((id, exp)) = guard.as_ref() {
            if *exp > Instant::now() {
                return id.clone();
            }
        }
    }

    if let Ok(resp) = client
        .get("https://soundcloud.com")
        .header(
            "User-Agent",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/122.0.0.0 Safari/537.36",
        )
        .timeout(Duration::from_secs(8))
        .send()
        .await
    {
        if let Ok(html) = resp.text().await {
            let script_re =
                Regex::new(r"https://a-v2\.sndcdn\.com/assets/[a-zA-Z0-9-]+\.js").unwrap();
            let cid_re = Regex::new(r#"client_id[:=]\s*["']([a-zA-Z0-9]{32})["']"#).unwrap();
            let urls: Vec<String> = script_re
                .find_iter(&html)
                .map(|m| m.as_str().to_string())
                .collect();
            for url in urls.into_iter().rev().take(10) {
                if let Ok(sr) = client.get(&url).timeout(Duration::from_secs(6)).send().await {
                    if let Ok(js) = sr.text().await {
                        if let Some(caps) = cid_re.captures(&js) {
                            if let Some(m) = caps.get(1) {
                                let found = m.as_str().to_string();
                                *CLIENT_ID_CACHE.inner.lock() =
                                    Some((found.clone(), Instant::now() + Duration::from_secs(12 * 3600)));
                                return found;
                            }
                        }
                    }
                }
            }
        }
    }

    let fb = FALLBACK_CLIENT_ID.to_string();
    *CLIENT_ID_CACHE.inner.lock() =
        Some((fb.clone(), Instant::now() + Duration::from_secs(4 * 3600)));
    fb
}

fn sc_request(client: &Client, url: &str, oauth_token: Option<&str>) -> reqwest::RequestBuilder {
    let mut rb = client
        .get(url)
        .header(
            "User-Agent",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/122.0.0.0 Safari/537.36",
        )
        .header("Origin", "https://soundcloud.com")
        .header("Referer", "https://soundcloud.com/")
        .timeout(Duration::from_secs(8));
    if let Some(tok) = oauth_token.filter(|s| !s.is_empty()) {
        rb = rb.header("Authorization", format!("OAuth {tok}"));
    }
    rb
}

pub async fn resolve_sc_stream_url(
    client: &Client,
    track_id: &str,
    permalink_url: Option<&str>,
    oauth_token: Option<&str>,
) -> Result<String, String> {
    let client_id = get_soundcloud_client_id(client).await;
    let track_url = format!("{SC_API_V2}/tracks/{track_id}?client_id={client_id}");

    if let Ok(resp) = sc_request(client, &track_url, oauth_token).send().await {
        if let Ok(data) = resp.json::<Value>().await {
            if let Some(transcodings) = data.pointer("/media/transcodings").and_then(|v| v.as_array()) {
                let pick = transcodings
                    .iter()
                    .find(|t| {
                        t.pointer("/format/protocol").and_then(|v| v.as_str()) == Some("progressive")
                            && t.pointer("/format/mime_type")
                                .and_then(|v| v.as_str())
                                .is_some_and(|m| m.contains("audio/mpeg"))
                    })
                    .or_else(|| {
                        transcodings.iter().find(|t| {
                            t.pointer("/format/protocol").and_then(|v| v.as_str()) == Some("hls")
                                && t.pointer("/format/mime_type")
                                    .and_then(|v| v.as_str())
                                    .is_some_and(|m| m.contains("audio/mpeg"))
                        })
                    })
                    .or_else(|| {
                        transcodings.iter().find(|t| {
                            t.pointer("/format/protocol").and_then(|v| v.as_str()) == Some("hls")
                                && t.pointer("/format/mime_type")
                                    .and_then(|v| v.as_str())
                                    .is_some_and(|m| m.contains("audio/ogg"))
                        })
                    })
                    .or_else(|| transcodings.first());

                if let Some(tc_url) = pick.and_then(|t| t.get("url")).and_then(|v| v.as_str()) {
                    let sep = if tc_url.contains('?') { '&' } else { '?' };
                    let full_tc = format!("{tc_url}{sep}client_id={client_id}");
                    if let Ok(sr) = sc_request(client, &full_tc, oauth_token).send().await {
                        if let Ok(sv) = sr.json::<Value>().await {
                            if let Some(u) = sv.get("url").and_then(|v| v.as_str()) {
                                return Ok(u.to_string());
                            }
                        }
                    }
                }
            }
        }
    }

    if let Some(pl) = permalink_url.filter(|s| !s.is_empty()) {
        return Ok(pl.to_string());
    }
    Err("Không tìm thấy luồng âm thanh phát cho bài hát này".into())
}

pub fn format_sc_track(item: &Value) -> Option<Value> {
    let track = item.get("track").unwrap_or(item);
    let id = track.get("id")?.as_i64()?;
    let title = track.get("title")?.as_str()?;
    let cover_url = track
        .get("artwork_url")
        .and_then(|v| v.as_str())
        .or_else(|| track.pointer("/user/avatar_url").and_then(|v| v.as_str()));
    let high_res = cover_url.map(|u| {
        u.replace("-large.", "-t500x500.")
            .replace("-badge.", "-t500x500.")
    });
    let dur_ms = track.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0);
    let duration_sec = (dur_ms / 1000.0).round() as i64;

    Some(json!({
        "id": format!("sc-{id}"),
        "originalId": id.to_string(),
        "title": title,
        "artist": track.pointer("/user/username").and_then(|v| v.as_str()).unwrap_or("SoundCloud Artist"),
        "album": track.get("genre").and_then(|v| v.as_str()).unwrap_or("SoundCloud Single"),
        "duration": duration_sec,
        "format": "STREAM",
        "isCloud": true,
        "isOnline": true,
        "platform": "soundcloud",
        "permalinkUrl": track.get("permalink_url").cloned().unwrap_or(Value::Null),
        "coverArt": high_res.clone().or_else(|| cover_url.map(|s| s.to_string())),
        "coverArtHighRes": high_res,
        "streamUrl": Value::Null,
        "playCount": track.get("playback_count").cloned().unwrap_or(Value::Null),
        "likesCount": track.get("likes_count").cloned().unwrap_or(Value::Null),
        "genre": track.get("genre").and_then(|v| v.as_str()).unwrap_or("SoundCloud"),
        "isArtist": false,
        "style": "LIST"
    }))
}

pub async fn get_sc_user_profile(client: &Client, oauth_token: &str) -> Result<Value, String> {
    let client_id = get_soundcloud_client_id(client).await;
    let url = format!("{SC_API_V2}/me?client_id={client_id}");
    let resp = sc_request(client, &url, Some(oauth_token))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let user: Value = resp.json().await.map_err(|e| e.to_string())?;
    let avatar = user
        .get("avatar_url")
        .and_then(|v| v.as_str())
        .map(|s| s.replace("-large.", "-t500x500."));
    Ok(json!({
        "id": user.get("id").cloned().unwrap_or(Value::Null),
        "username": user.get("username").cloned().unwrap_or(Value::Null),
        "fullName": user.get("full_name").or_else(|| user.get("username")).cloned().unwrap_or(Value::Null),
        "avatarUrl": avatar,
        "permalinkUrl": user.get("permalink_url").cloned().unwrap_or(Value::Null),
        "followersCount": user.get("followers_count").cloned().unwrap_or(Value::Null),
        "likesCount": user.get("public_favorites_count").or_else(|| user.get("likes_count")).cloned().unwrap_or(Value::Null),
        "trackCount": user.get("track_count").cloned().unwrap_or(Value::Null),
    }))
}

fn encode_sc_q(s: &str) -> String {
    utf8_percent_encode(s, NON_ALPHANUMERIC).to_string()
}

fn sc_genre_query(genre: &str) -> &str {
    match genre {
        "electronic" => "electronic edm house",
        "hiphoprap" => "hiphop rap trap",
        "pop" => "pop hits",
        "chill" => "lofi chill beats",
        "rbsoul" => "rnb soul",
        "rock" => "rock indie",
        "classical" => "classical piano",
        _ => genre,
    }
}

fn sc_genre_label(genre: &str) -> &str {
    match genre {
        "electronic" => "Electronic & EDM",
        "hiphoprap" => "Hip-Hop & Rap",
        "pop" => "Pop Hits",
        "chill" => "Lo-Fi Chill Beats",
        "rbsoul" => "R&B & Soul",
        "rock" => "Rock & Indie",
        _ => genre,
    }
}

async fn get_sc_trending_charts(
    client: &Client,
    genre: &str,
    limit: usize,
    oauth: Option<&str>,
) -> Vec<Value> {
    let cid = get_soundcloud_client_id(client).await;
    if genre.is_empty() || genre == "all-music" {
        let charts_url = format!(
            "{SC_API_V2}/charts?kind=top&genre=soundcloud%3Agenres%3Aall-music&limit={limit}&client_id={cid}"
        );
        if let Ok(r) = sc_request(client, &charts_url, oauth).send().await {
            if let Ok(v) = r.json::<Value>().await {
                if let Some(arr) = v.get("collection").and_then(|c| c.as_array()) {
                    let tracks: Vec<Value> = arr.iter().filter_map(format_sc_track).collect();
                    if !tracks.is_empty() {
                        return tracks;
                    }
                }
            }
        }
        let fb_url = format!(
            "{SC_API_V2}/search/tracks?q=popular%20hits%20trending&limit={limit}&client_id={cid}"
        );
        if let Ok(r) = sc_request(client, &fb_url, oauth).send().await {
            if let Ok(v) = r.json::<Value>().await {
                return v
                    .get("collection")
                    .and_then(|c| c.as_array())
                    .map(|arr| arr.iter().filter_map(format_sc_track).collect())
                    .unwrap_or_default();
            }
        }
        return Vec::new();
    }

    let q = sc_genre_query(genre);
    let url = format!(
        "{SC_API_V2}/search/tracks?q={}&limit={limit}&client_id={cid}",
        encode_sc_q(q)
    );
    if let Ok(r) = sc_request(client, &url, oauth).send().await {
        if let Ok(v) = r.json::<Value>().await {
            if let Some(arr) = v.get("collection").and_then(|c| c.as_array()) {
                let tracks: Vec<Value> = arr.iter().filter_map(format_sc_track).collect();
                if !tracks.is_empty() {
                    return tracks;
                }
            }
        }
    }
    Vec::new()
}

async fn get_sc_mixed_selections(client: &Client, oauth: Option<&str>) -> Vec<Value> {
    let cid = get_soundcloud_client_id(client).await;
    let url = format!("{SC_API_V2}/mixed-selections?client_id={cid}");
    let Ok(resp) = sc_request(client, &url, oauth).send().await else {
        return Vec::new();
    };
    let Ok(data) = resp.json::<Value>().await else {
        return Vec::new();
    };
    let mut sections = Vec::new();
    for sel in data
        .get("collection")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
    {
        let items: Vec<Value> = sel
            .pointer("/items/collection")
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
            .filter_map(|pl| {
                let id = pl.get("id")?.as_i64()?;
                let title = pl.get("title")?.as_str()?;
                let raw_cov = pl
                    .get("artwork_url")
                    .and_then(|v| v.as_str())
                    .or_else(|| pl.pointer("/user/avatar_url").and_then(|v| v.as_str()))
                    .unwrap_or("");
                let hi = raw_cov
                    .replace("-large.", "-t500x500.")
                    .replace("-badge.", "-t500x500.");
                let author = pl
                    .pointer("/user/username")
                    .and_then(|v| v.as_str())
                    .unwrap_or("SoundCloud");
                let count = pl.get("track_count").and_then(|v| v.as_u64()).unwrap_or(0);
                Some(json!({
                    "id": format!("sc-pl-{id}"),
                    "playlistId": id.to_string(),
                    "title": title,
                    "subtitle": format!("{author} • {count} bài hát"),
                    "thumbnails": [{ "url": hi }],
                    "coverArt": hi,
                    "isPlaylist": true,
                    "platform": "soundcloud",
                    "style": "CARD",
                }))
            })
            .collect();
        if !items.is_empty() {
            sections.push(json!({
                "title": sel.get("title").and_then(|v| v.as_str()).unwrap_or("SoundCloud Tuyển chọn"),
                "contents": items,
            }));
        }
    }
    sections
}

#[tauri::command]
pub async fn music_get_sc_user(state: State<'_, Arc<AppState>>) -> Result<Value, String> {
    let cfg = state.config.get_config();
    let Some(tok) = cfg.get("scOAuthToken").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
        return Ok(json!({ "success": false, "loggedIn": false }));
    };
    match get_sc_user_profile(&state.http_client, tok).await {
        Ok(user) => Ok(json!({ "success": true, "loggedIn": true, "user": user })),
        Err(e) => Ok(json!({ "success": false, "loggedIn": false, "error": e })),
    }
}

#[tauri::command]
pub async fn music_get_sc_dashboard(
    state: State<'_, Arc<AppState>>,
    genre: Option<String>,
) -> Result<Value, String> {
    let cfg = state.config.get_config();
    let oauth = cfg
        .get("scOAuthToken")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let g_name = genre.unwrap_or_else(|| "all-music".into());
    let cid = get_soundcloud_client_id(&state.http_client).await;

    let mut sections: Vec<Value> = Vec::new();
    if let Some(tok) = oauth.as_deref().filter(|s| !s.is_empty()) {
        if let Ok(profile) = get_sc_user_profile(&state.http_client, tok).await {
            if let Some(uid) = profile.get("id").and_then(|v| v.as_i64()) {
                let likes_url = format!("{SC_API_V2}/users/{uid}/likes?limit=25&client_id={cid}");
                if let Ok(r) = sc_request(&state.http_client, &likes_url, Some(tok)).send().await {
                    if let Ok(v) = r.json::<Value>().await {
                        let likes: Vec<Value> = v
                            .get("collection")
                            .and_then(|c| c.as_array())
                            .map(|arr| arr.iter().filter_map(format_sc_track).collect())
                            .unwrap_or_default();
                        if !likes.is_empty() {
                            sections.push(json!({ "title": "Bài hát đã thích (SoundCloud)", "contents": likes }));
                        }
                    }
                }
                let stream_url = format!("{SC_API_V2}/stream?limit=25&client_id={cid}");
                if let Ok(r) = sc_request(&state.http_client, &stream_url, Some(tok)).send().await {
                    if let Ok(v) = r.json::<Value>().await {
                        let stream_items: Vec<Value> = v
                            .get("collection")
                            .and_then(|c| c.as_array())
                            .map(|arr| arr.iter().filter_map(format_sc_track).collect())
                            .unwrap_or_default();
                        if !stream_items.is_empty() {
                            sections.push(json!({ "title": "Bảng tin SoundCloud", "contents": stream_items }));
                        }
                    }
                }
            }
        }
    }

    let (charts, mixed) = tokio::join!(
        get_sc_trending_charts(&state.http_client, &g_name, 30, oauth.as_deref()),
        get_sc_mixed_selections(&state.http_client, oauth.as_deref()),
    );
    if !charts.is_empty() {
        let title = if g_name == "all-music" {
            "Thịnh hành trên SoundCloud".to_string()
        } else {
            format!("SoundCloud {}", sc_genre_label(&g_name))
        };
        sections.push(json!({ "title": title, "contents": charts }));
    }
    sections.extend(mixed);

    if sections.len() < 3 {
        for extra_g in ["chill", "electronic", "pop", "hiphoprap"] {
            if extra_g == g_name {
                continue;
            }
            let extra = get_sc_trending_charts(&state.http_client, extra_g, 15, oauth.as_deref()).await;
            if !extra.is_empty() {
                sections.push(json!({
                    "title": format!("SoundCloud {}", sc_genre_label(extra_g)),
                    "contents": extra,
                }));
            }
        }
    }

    Ok(json!({ "success": true, "data": sections }))
}

#[tauri::command]
pub async fn music_search_sc_online(
    state: State<'_, Arc<AppState>>,
    query: String,
) -> Result<Value, String> {
    let cfg = state.config.get_config();
    let oauth = cfg.get("scOAuthToken").and_then(|v| v.as_str());
    let cid = get_soundcloud_client_id(&state.http_client).await;
    let url = format!(
        "{SC_API_V2}/search?q={}&limit=30&client_id={cid}",
        encode_sc_q(query.trim())
    );
    let resp = match sc_request(&state.http_client, &url, oauth).send().await {
        Ok(r) => r,
        Err(e) => return Ok(json!({ "success": false, "error": e.to_string() })),
    };
    let data: Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => return Ok(json!({ "success": false, "error": e.to_string() })),
    };

    let mut tracks = Vec::new();
    let mut playlists = Vec::new();
    for item in data
        .get("collection")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
    {
        match item.get("kind").and_then(|v| v.as_str()) {
            Some("track") => {
                if let Some(t) = format_sc_track(item) {
                    tracks.push(t);
                }
            }
            Some("playlist") => {
                if let Some(id) = item.get("id").and_then(|v| v.as_i64()) {
                    let title = item.get("title").and_then(|v| v.as_str()).unwrap_or("Playlist");
                    let author = item.pointer("/user/username").and_then(|v| v.as_str()).unwrap_or("SoundCloud");
                    let count = item.get("track_count").and_then(|v| v.as_u64()).unwrap_or(0);
                    let thumb = item
                        .get("artwork_url")
                        .and_then(|v| v.as_str())
                        .or_else(|| item.pointer("/user/avatar_url").and_then(|v| v.as_str()))
                        .unwrap_or("");
                    playlists.push(json!({
                        "id": format!("sc-pl-{id}"),
                        "playlistId": id.to_string(),
                        "title": title,
                        "subtitle": format!("{author} • {count} bài hát"),
                        "thumbnails": [{ "url": thumb }],
                        "isPlaylist": true,
                        "platform": "soundcloud",
                        "style": "CARD",
                    }));
                }
            }
            _ => {}
        }
    }
    Ok(json!({ "success": true, "tracks": tracks, "playlists": playlists }))
}

#[tauri::command]
pub async fn music_get_sc_playlist(
    state: State<'_, Arc<AppState>>,
    playlist_id: String,
) -> Result<Value, String> {
    let cfg = state.config.get_config();
    let oauth = cfg.get("scOAuthToken").and_then(|v| v.as_str());
    let cid = get_soundcloud_client_id(&state.http_client).await;
    let url = format!("{SC_API_V2}/playlists/{playlist_id}?client_id={cid}");
    let resp = match sc_request(&state.http_client, &url, oauth).send().await {
        Ok(r) => r,
        Err(e) => return Ok(json!({ "success": false, "error": e.to_string() })),
    };
    let pl: Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => return Ok(json!({ "success": false, "error": e.to_string() })),
    };

    let mut tracks: Vec<Value> = Vec::new();
    let mut missing_ids: Vec<i64> = Vec::new();
    for t in pl
        .get("tracks")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
    {
        if let Some(formatted) = format_sc_track(t) {
            tracks.push(formatted);
        } else if let Some(id) = t.get("id").and_then(|v| v.as_i64()) {
            missing_ids.push(id);
        }
    }

    if !missing_ids.is_empty() {
        for chunk in missing_ids.chunks(50) {
            let ids_str = chunk
                .iter()
                .map(|id| id.to_string())
                .collect::<Vec<_>>()
                .join(",");
            let batch_url = format!("{SC_API_V2}/tracks?ids={ids_str}&client_id={cid}");
            if let Ok(r) = sc_request(&state.http_client, &batch_url, oauth).send().await {
                if let Ok(arr) = r.json::<Vec<Value>>().await {
                    for item in arr {
                        if let Some(f) = format_sc_track(&item) {
                            tracks.push(f);
                        }
                    }
                }
            }
        }
    }

    Ok(json!({
        "success": true,
        "id": pl.get("id").and_then(|v| v.as_i64()).map(|n| n.to_string()).unwrap_or(playlist_id),
        "title": pl.get("title").cloned().unwrap_or(Value::Null),
        "description": pl.get("description").cloned().unwrap_or(Value::Null),
        "author": pl.pointer("/user/username").cloned().unwrap_or(Value::Null),
        "artworkUrl": pl.get("artwork_url").cloned().unwrap_or(Value::Null),
        "tracks": tracks,
    }))
}
