use crate::library::fast_parser::split_artist_names;
use crate::state::AppState;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use lru::LruCache;
use parking_lot::Mutex;
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use regex::Regex;
use serde_json::{json, Value};
use std::num::NonZeroUsize;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tauri::State;
use unicode_normalization::UnicodeNormalization;

const MXM_BASE: &str = "https://apic-desktop.musixmatch.com/ws/1.1";
const MXM_APP_ID: &str = "web-desktop-app-v1.0";
const MXM_DUMMY_LYRICS_ID: i64 = 35_776_330;

struct CachedLyric {
    at: Instant,
    res: Value,
    is_success: bool,
}

struct MxmTokenState {
    token: Option<String>,
    cooldown_until: Option<Instant>,
    lrclib_cooldown_until: Option<Instant>,
}

static LYRICS_CACHE: OnceLock<Mutex<LruCache<String, CachedLyric>>> = OnceLock::new();
static MXM_STATE: OnceLock<Mutex<MxmTokenState>> = OnceLock::new();

fn lyrics_cache() -> &'static Mutex<LruCache<String, CachedLyric>> {
    LYRICS_CACHE.get_or_init(|| Mutex::new(LruCache::new(NonZeroUsize::new(100).unwrap())))
}

fn mxm_state() -> &'static Mutex<MxmTokenState> {
    MXM_STATE.get_or_init(|| {
        Mutex::new(MxmTokenState {
            token: None,
            cooldown_until: None,
            lrclib_cooldown_until: None,
        })
    })
}

fn encode_q(s: &str) -> String {
    utf8_percent_encode(s, NON_ALPHANUMERIC).to_string()
}

pub fn has_lrc_timestamps(text: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\[\d{2,}:\d{2}(?:\.\d{1,3})?\]").unwrap())
        .is_match(text)
}

pub fn mxm_normalize(s: &str) -> String {
    static PAREN_RE: OnceLock<Regex> = OnceLock::new();
    static NON_ALNUM_RE: OnceLock<Regex> = OnceLock::new();
    let stripped = PAREN_RE
        .get_or_init(|| Regex::new(r"\([^)]*\)|\[[^\]]*\]").unwrap())
        .replace_all(s, " ");
    let nfkd: String = stripped
        .to_lowercase()
        .nfkd()
        .filter(|c| !('\u{0300}'..='\u{036f}').contains(c))
        .collect();
    NON_ALNUM_RE
        .get_or_init(|| Regex::new(r"[^\p{L}\p{N}]+").unwrap())
        .replace_all(&nfkd, " ")
        .trim()
        .to_string()
}

pub fn mxm_clean_title(title: &str) -> String {
    static BRACKET_RE: OnceLock<Regex> = OnceLock::new();
    static REMASTER_RE: OnceLock<Regex> = OnceLock::new();
    let step1 = BRACKET_RE
        .get_or_init(|| Regex::new(r"\([^)]*\)|\[[^\]]*\]").unwrap())
        .replace_all(title, "");
    REMASTER_RE
        .get_or_init(|| Regex::new(r"(?i)\s+-\s+.*(remaster|version|edit|live|mix|mono|stereo).*$").unwrap())
        .replace_all(&step1, "")
        .trim()
        .to_string()
}

fn mxm_clean_plain_lyrics(raw: &str) -> String {
    static FOOTER_RE: OnceLock<Regex> = OnceLock::new();
    let head = raw.split("*******").next().unwrap_or(raw);
    FOOTER_RE
        .get_or_init(|| Regex::new(r"\(\d{6,}\)\s*$").unwrap())
        .replace_all(head, "")
        .trim()
        .to_string()
}

async fn fetch_lrclib(
    state: &AppState,
    title: &str,
    artist: &str,
    album: Option<&str>,
    duration: Option<f64>,
) -> Option<Value> {
    if let Some(until) = mxm_state().lock().lrclib_cooldown_until {
        if Instant::now() < until {
            return None;
        }
    }

    let cfg = state.config.get_config();
    let base = cfg
        .get("lrclibBaseUrl")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
        .map(|s| {
            let trimmed = s.trim_end_matches('/');
            if trimmed.contains("/api") {
                trimmed.to_string()
            } else {
                format!("{trimmed}/api")
            }
        })
        .unwrap_or_else(|| "https://lrclib.net/api".into());

    let clean_title = {
        let c = mxm_clean_title(title);
        if c.is_empty() { title.to_string() } else { c }
    };
    let artists = split_artist_names(artist);
    let primary_artist = artists.first().map(|s| s.as_str()).unwrap_or(artist);

    let to_result = |item: &Value| -> Option<Value> {
        if item.get("instrumental").and_then(|v| v.as_bool()) == Some(true) {
            return None;
        }
        if let Some(synced) = item.get("syncedLyrics").and_then(|v| v.as_str()) {
            if !synced.trim().is_empty() && has_lrc_timestamps(synced) {
                return Some(json!({ "success": true, "lyrics": synced, "isSynced": true, "source": "lrclib" }));
            }
        }
        if let Some(plain) = item.get("plainLyrics").and_then(|v| v.as_str()).map(|s| s.trim()).filter(|s| !s.is_empty()) {
            return Some(json!({ "success": true, "lyrics": plain, "isSynced": false, "source": "lrclib" }));
        }
        None
    };

    let mut exact_url = format!(
        "{base}/get?track_name={}&artist_name={}",
        encode_q(&clean_title),
        encode_q(artist)
    );
    if let Some(alb) = album.filter(|a| !a.eq_ignore_ascii_case("unknown") && !a.eq_ignore_ascii_case("unknown album")) {
        exact_url.push_str(&format!("&album_name={}", encode_q(alb)));
    }
    if let Some(dur) = duration.filter(|d| d.is_finite() && *d > 0.0) {
        exact_url.push_str(&format!("&duration={}", dur.round() as i64));
    }

    if let Ok(resp) = state
        .http_client
        .get(&exact_url)
        .header("User-Agent", concat!("MeisRadio/", env!("CARGO_PKG_VERSION"), " (https://github.com/subzerofroze/meisradio)"))
        .header("Lrclib-Client", concat!("MeisRadio/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(8))
        .send()
        .await
    {
        if resp.status().as_u16() == 503 || resp.status().as_u16() == 429 {
            mxm_state().lock().lrclib_cooldown_until = Some(Instant::now() + Duration::from_secs(120));
            return None;
        }
        if resp.status().is_success() {
            if let Ok(v) = resp.json::<Value>().await {
                if let Some(res) = to_result(&v) {
                    return Some(res);
                }
            }
        }
    }

    let search_url = format!(
        "{base}/search?track_name={}&artist_name={}",
        encode_q(&clean_title),
        encode_q(primary_artist)
    );
    let resp = state
        .http_client
        .get(&search_url)
        .header("User-Agent", concat!("MeisRadio/", env!("CARGO_PKG_VERSION"), " (https://github.com/subzerofroze/meisradio)"))
        .timeout(Duration::from_secs(8))
        .send()
        .await
        .ok()?;
    let list: Vec<Value> = resp.json().await.ok()?;
    let want_title = mxm_normalize(&clean_title);
    let want_artists: Vec<String> = (if artists.is_empty() { vec![artist.to_string()] } else { artists })
        .iter()
        .map(|a| mxm_normalize(a))
        .filter(|a| !a.is_empty())
        .collect();

    let mut best: Option<Value> = None;
    let mut best_score = 0;
    for item in list {
        let got_title = mxm_normalize(&mxm_clean_title(item.get("trackName").and_then(|v| v.as_str()).unwrap_or("")));
        let got_artist = mxm_normalize(item.get("artistName").and_then(|v| v.as_str()).unwrap_or(""));
        if got_title.is_empty() || !(got_title == want_title || got_title.contains(&want_title) || want_title.contains(&got_title)) {
            continue;
        }
        if !want_artists.iter().any(|a| got_artist.contains(a) || (!got_artist.is_empty() && a.contains(&got_artist))) {
            continue;
        }
        if let (Some(want_d), Some(got_d)) = (duration.filter(|d| *d > 0.0), item.get("duration").and_then(|v| v.as_f64())) {
            if (got_d - want_d).abs() > 5.0 {
                continue;
            }
        }
        let Some(res) = to_result(&item) else { continue };
        let score = (if got_title == want_title { 3 } else { 1 })
            + (if item.get("syncedLyrics").and_then(|v| v.as_str()).is_some() { 2 } else { 0 });
        if score > best_score {
            best_score = score;
            best = Some(res);
        }
    }
    best
}

async fn fetch_netease(state: &AppState, title: &str, artist: &str, duration: Option<f64>) -> Option<Value> {
    let clean_title = {
        let c = mxm_clean_title(title);
        if c.is_empty() { title.to_string() } else { c }
    };
    let artists = split_artist_names(artist);
    let primary = artists.first().map(|s| s.as_str()).unwrap_or(artist);
    let query = format!("{clean_title} {primary}");
    let url = format!("https://music.163.com/api/cloudsearch/pc?s={}&type=1&offset=0&limit=5", encode_q(&query));

    let resp = state
        .http_client
        .get(&url)
        .header("Referer", "https://music.163.com/")
        .timeout(Duration::from_secs(6))
        .send()
        .await
        .ok()?;
    let data: Value = resp.json().await.ok()?;
    let songs = data.pointer("/result/songs")?.as_array()?;

    let want_title = mxm_normalize(&clean_title);
    let want_artists: Vec<String> = (if artists.is_empty() { vec![artist.to_string()] } else { artists })
        .iter()
        .map(|a| mxm_normalize(a))
        .filter(|a| !a.is_empty())
        .collect();

    let mut best_id: Option<i64> = None;
    let mut best_score = 0;
    for s in songs {
        let Some(id) = s.get("id").and_then(|v| v.as_i64()) else { continue };
        let got_title = mxm_normalize(&mxm_clean_title(s.get("name").and_then(|v| v.as_str()).unwrap_or("")));
        let title_score = if got_title == want_title {
            3
        } else if !got_title.is_empty() && (got_title.contains(&want_title) || want_title.contains(&got_title)) {
            1
        } else {
            continue;
        };
        let song_artists: Vec<String> = s
            .get("ar")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().filter_map(|a| a.get("name").and_then(|n| n.as_str()).map(mxm_normalize)).collect())
            .unwrap_or_default();
        if !want_artists.is_empty()
            && !want_artists
                .iter()
                .any(|wa| song_artists.iter().any(|sa| sa.contains(wa) || wa.contains(sa)))
        {
            continue;
        }
        if let (Some(wd), Some(dt_ms)) = (duration.filter(|d| *d > 0.0), s.get("dt").and_then(|v| v.as_f64())) {
            if (dt_ms / 1000.0 - wd).abs() > 8.0 {
                continue;
            }
        }
        let score = title_score + i32::from(s.get("dt").is_some());
        if score > best_score {
            best_score = score;
            best_id = Some(id);
        }
    }

    let id = best_id?;
    let lyr_url = format!("https://music.163.com/api/song/lyric?id={id}&lv=1&kv=1&tv=-1");
    let lyr: Value = state
        .http_client
        .get(&lyr_url)
        .header("Referer", "https://music.163.com/")
        .timeout(Duration::from_secs(6))
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    let raw_lrc = lyr.pointer("/lrc/lyric").and_then(|v| v.as_str())?.trim();
    if raw_lrc.is_empty() {
        return None;
    }
    Some(json!({
        "success": true,
        "lyrics": raw_lrc,
        "isSynced": has_lrc_timestamps(raw_lrc),
        "source": "netease",
    }))
}

async fn fetch_kugou(state: &AppState, title: &str, artist: &str, duration: Option<f64>) -> Option<Value> {
    let clean_title = {
        let c = mxm_clean_title(title);
        if c.is_empty() { title.to_string() } else { c }
    };
    let artists = split_artist_names(artist);
    let primary = artists.first().map(|s| s.as_str()).unwrap_or(artist);
    let query = format!("{clean_title} {primary}");
    let mut url = format!("https://lyrics.kugou.com/search?ver=1&man=yes&client=pc&keyword={}", encode_q(&query));
    if let Some(d) = duration.filter(|d| d.is_finite() && *d > 0.0) {
        url.push_str(&format!("&duration={}", (d * 1000.0).round() as i64));
    }

    let data: Value = state
        .http_client
        .get(&url)
        .timeout(Duration::from_secs(6))
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    let cands = data.get("candidates")?.as_array()?;
    let want_title = mxm_normalize(&clean_title);
    let want_artists: Vec<String> = (if artists.is_empty() { vec![artist.to_string()] } else { artists })
        .iter()
        .map(|a| mxm_normalize(a))
        .filter(|a| !a.is_empty())
        .collect();

    let mut best: Option<(String, String)> = None;
    let mut best_score = 0i64;
    for c in cands {
        let (Some(id), Some(key)) = (
            c.get("id").and_then(|v| v.as_str()).map(|s| s.to_string()).or_else(|| c.get("id").and_then(|v| v.as_i64()).map(|n| n.to_string())),
            c.get("accesskey").and_then(|v| v.as_str()),
        ) else {
            continue;
        };
        let got_song = mxm_normalize(&mxm_clean_title(c.get("song").and_then(|v| v.as_str()).unwrap_or("")));
        let got_singer = mxm_normalize(c.get("singer").and_then(|v| v.as_str()).unwrap_or(""));
        let title_score = if got_song == want_title {
            3
        } else if !got_song.is_empty() && (got_song.contains(&want_title) || want_title.contains(&got_song)) {
            1
        } else {
            continue;
        };
        if !want_artists.is_empty()
            && !want_artists
                .iter()
                .any(|wa| got_singer.contains(wa) || (!got_singer.is_empty() && wa.contains(&got_singer)))
        {
            continue;
        }
        let score = title_score + c.get("score").and_then(|v| v.as_i64()).unwrap_or(0);
        if score > best_score {
            best_score = score;
            best = Some((id, key.to_string()));
        }
    }

    let (id, key) = best?;
    let dl_url = format!(
        "https://lyrics.kugou.com/download?ver=1&client=pc&id={id}&accesskey={key}&fmt=lrc&charset=utf8"
    );
    let dl: Value = state
        .http_client
        .get(&dl_url)
        .timeout(Duration::from_secs(6))
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    let b64 = dl.get("content").and_then(|v| v.as_str())?;
    let raw_bytes = BASE64.decode(b64.trim()).ok()?;
    let decoded = String::from_utf8(raw_bytes).ok()?;
    let trimmed = decoded.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(json!({
        "success": true,
        "lyrics": trimmed,
        "isSynced": has_lrc_timestamps(trimmed),
        "source": "kugou",
    }))
}

async fn get_mxm_token(state: &AppState) -> Option<String> {
    {
        let g = mxm_state().lock();
        if let Some(ref tok) = g.token {
            return Some(tok.clone());
        }
        if let Some(until) = g.cooldown_until {
            if Instant::now() < until {
                return None;
            }
        }
    }

    let resp = state
        .http_client
        .get(format!("{MXM_BASE}/token.get?app_id={MXM_APP_ID}"))
        .header("User-Agent", "Musixmatch/3.14.4346-master-20200508")
        .timeout(Duration::from_secs(8))
        .send()
        .await
        .ok()?;
    let data: Value = resp.json().await.ok()?;
    let status = data.pointer("/message/header/status_code").and_then(|v| v.as_i64()).unwrap_or(0);
    let tok = data.pointer("/message/body/user_token").and_then(|v| v.as_str());
    let mut g = mxm_state().lock();
    if status == 200 {
        if let Some(t) = tok {
            if t.chars().all(|c| c == '0') {
                g.cooldown_until = Some(Instant::now() + Duration::from_secs(1800));
                return None;
            }
            if !t.is_empty() && t != "UpgradeOnlyUpgradeOnlyUpgradeOnlyUpgradeOnly" {
                g.token = Some(t.to_string());
                return Some(t.to_string());
            }
        }
    }
    if status == 401 || data.pointer("/message/header/hint").and_then(|v| v.as_str()) == Some("captcha") {
        g.cooldown_until = Some(Instant::now() + Duration::from_secs(120));
    }
    None
}

async fn fetch_musixmatch(state: &AppState, title: &str, artist: &str) -> Option<Value> {
    let tok = get_mxm_token(state).await?;
    let clean_title = mxm_clean_title(title);
    let artists = split_artist_names(artist);
    let primary = artists.first().map(|s| s.as_str()).unwrap_or(artist);

    let search_url = format!(
        "{MXM_BASE}/track.search?app_id={MXM_APP_ID}&q_track={}&q_artist={}&f_has_lyrics=1&s_track_rating=desc&page_size=5&page=1&usertoken={tok}",
        encode_q(&clean_title),
        encode_q(primary)
    );
    let sdata: Value = state
        .http_client
        .get(&search_url)
        .header("User-Agent", "Musixmatch/3.14.4346-master-20200508")
        .timeout(Duration::from_secs(8))
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    let list = sdata.pointer("/message/body/track_list")?.as_array()?;
    let want_title = mxm_normalize(&clean_title);
    let matched = list.iter().find_map(|item| {
        let t = item.get("track")?;
        let id = t.get("track_id").and_then(|v| v.as_i64())?;
        let gt = mxm_normalize(&mxm_clean_title(t.get("track_name").and_then(|v| v.as_str()).unwrap_or("")));
        if gt == want_title || gt.contains(&want_title) || want_title.contains(&gt) {
            Some((id, t.get("has_subtitles").and_then(|v| v.as_i64()).unwrap_or(0)))
        } else {
            None
        }
    })?;

    if matched.1 != 0 {
        let sub_url = format!(
            "{MXM_BASE}/track.subtitle.get?app_id={MXM_APP_ID}&track_id={}&subtitle_format=lrc&usertoken={tok}",
            matched.0
        );
        if let Ok(r) = state
            .http_client
            .get(&sub_url)
            .header("User-Agent", "Musixmatch/3.14.4346-master-20200508")
            .timeout(Duration::from_secs(8))
            .send()
            .await
        {
            if let Ok(v) = r.json::<Value>().await {
                if let Some(body) = v.pointer("/message/body/subtitle/subtitle_body").and_then(|x| x.as_str()) {
                    if has_lrc_timestamps(body) {
                        return Some(json!({ "success": true, "lyrics": body, "isSynced": true, "source": "musixmatch" }));
                    }
                }
            }
        }
    }

    let lyr_url = format!(
        "{MXM_BASE}/track.lyrics.get?app_id={MXM_APP_ID}&track_id={}&usertoken={tok}",
        matched.0
    );
    let lyr: Value = state
        .http_client
        .get(&lyr_url)
        .header("User-Agent", "Musixmatch/3.14.4346-master-20200508")
        .timeout(Duration::from_secs(8))
        .send()
        .await
        .ok()?
        .json()
        .await
        .ok()?;
    let lobj = lyr.pointer("/message/body/lyrics")?;
    if lobj.get("lyrics_id").and_then(|v| v.as_i64()) == Some(MXM_DUMMY_LYRICS_ID)
        || lobj.get("restricted").and_then(|v| v.as_i64()) == Some(1)
    {
        return None;
    }
    let body = lobj.get("lyrics_body").and_then(|v| v.as_str())?;
    let cleaned = mxm_clean_plain_lyrics(body);
    if cleaned.is_empty() {
        return None;
    }
    Some(json!({ "success": true, "lyrics": cleaned, "isSynced": false, "source": "musixmatch" }))
}

#[tauri::command]
pub async fn music_fetch_online_lyrics(
    state: State<'_, Arc<AppState>>,
    title: String,
    artist: String,
    album: Option<String>,
    duration: Option<f64>,
) -> Result<Value, String> {
    if title.trim().is_empty() || artist.trim().is_empty() {
        return Ok(json!({
            "success": false,
            "code": "NOT_FOUND",
            "error": "Thiếu tên bài hát hoặc nghệ sĩ"
        }));
    }

    let cache_key = format!("{}|{}", mxm_normalize(&title), mxm_normalize(&artist));
    {
        let mut cache = lyrics_cache().lock();
        if let Some(entry) = cache.get(&cache_key) {
            if entry.is_success || entry.at.elapsed() < Duration::from_secs(600) {
                return Ok(entry.res.clone());
            }
            cache.pop(&cache_key);
        }
    }

    if let Some((lyrics, is_synced, source)) = state.db.get_online_lyric(&cache_key) {
        if !lyrics.is_empty() {
            let res = json!({
                "success": true,
                "lyrics": lyrics,
                "isSynced": is_synced,
                "source": source,
            });
            lyrics_cache().lock().put(
                cache_key,
                CachedLyric {
                    at: Instant::now(),
                    res: res.clone(),
                    is_success: true,
                },
            );
            return Ok(res);
        }
    }

    let fetched = match fetch_lrclib(&state, &title, &artist, album.as_deref(), duration).await {
        Some(r) => Some(r),
        None => match fetch_netease(&state, &title, &artist, duration).await {
            Some(r) => Some(r),
            None => match fetch_kugou(&state, &title, &artist, duration).await {
                Some(r) => Some(r),
                None => fetch_musixmatch(&state, &title, &artist).await,
            },
        },
    };

    if let Some(res) = fetched {
        let lyrics_txt = res.get("lyrics").and_then(|v| v.as_str()).unwrap_or("");
        let is_synced = res.get("isSynced").and_then(|v| v.as_bool()).unwrap_or(false);
        let source = res.get("source").and_then(|v| v.as_str()).unwrap_or("lrclib");
        if !lyrics_txt.is_empty() {
            state
                .db
                .set_online_lyric(&cache_key, &title, &artist, lyrics_txt, is_synced, source);
        }
        lyrics_cache().lock().put(
            cache_key,
            CachedLyric {
                at: Instant::now(),
                res: res.clone(),
                is_success: true,
            },
        );
        return Ok(res);
    }

    let err_res = json!({
        "success": false,
        "code": "NOT_FOUND",
        "error": "Không tìm thấy lời bài hát trên các nguồn online (LRCLIB, NetEase, Kugou, Musixmatch)"
    });
    lyrics_cache().lock().put(
        cache_key,
        CachedLyric {
            at: Instant::now(),
            res: err_res.clone(),
            is_success: false,
        },
    );
    Ok(err_res)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_lyrics_normalization_and_lrc() {
        assert!(has_lrc_timestamps("[00:12.34] Hello world"));
        assert!(!has_lrc_timestamps("Plain lyrics without timestamps"));
        assert_eq!(mxm_clean_title("Song (Remastered 2020)"), "Song");
        assert_eq!(mxm_clean_title("Song - 2015 Remaster"), "Song");
        assert_eq!(mxm_normalize("Café (Live)"), "cafe");
    }
}
