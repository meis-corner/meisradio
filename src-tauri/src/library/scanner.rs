use crate::db::sqlite_storage::{now_ms, LibraryCacheData, ThemeColors};
use crate::library::cue_parser::{
    parse_cue_file, resolve_cue_sheet_durations,
};
use crate::library::fast_parser::{
    fast_extract_cover, find_folder_cover_image, parse_fast_audio_metadata, split_artist_names,
};
use crate::security::{normalize_path_key, sanitize_directory_name, sanitize_file_name, SUPPORTED_AUDIO_EXTS};
use crate::server::cover_service::resize_dynamic_image_to_jpeg;
use crate::state::AppState;
use crate::system::win32_utils::trim_native_memory;
use md5::{Digest, Md5};
use notify_debouncer_mini::notify::RecursiveMode;
use notify_debouncer_mini::{new_debouncer, DebounceEventResult, Debouncer};
use parking_lot::Mutex;
use percent_encoding::percent_decode_str;
use rayon::prelude::*;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, UNIX_EPOCH};
use tauri::ipc::Response;
use tauri::{Emitter, State};
use tauri_plugin_dialog::{DialogExt, FilePath};
use tokio::sync::Mutex as AsyncMutex;
use unicode_normalization::UnicodeNormalization;
use url::Url;
use walkdir::WalkDir;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static WATCHER_STORE: OnceLock<Mutex<Vec<Debouncer<notify_debouncer_mini::notify::RecommendedWatcher>>>> =
    OnceLock::new();
static WAVEFORM_LOCK: OnceLock<AsyncMutex<()>> = OnceLock::new();

fn waveform_mutex() -> &'static AsyncMutex<()> {
    WAVEFORM_LOCK.get_or_init(|| AsyncMutex::new(()))
}

fn hex_md5(input: &str) -> String {
    let mut hasher = Md5::new();
    hasher.update(input.as_bytes());
    format!("{:x}", hasher.finalize())
}

pub fn path_to_file_url(path: &Path) -> String {
    Url::from_file_path(path)
        .map(|u| u.to_string())
        .unwrap_or_else(|_| format!("file:///{}", path.to_string_lossy().replace('\\', "/")))
}

pub fn normalize_raw_local_path(input: &str) -> String {
    let mut raw = input.trim().to_string();
    if raw.contains("/local-audio?path=")
        || raw.contains("/local-file?path=")
        || raw.contains("/cover?path=")
    {
        if let Ok(parsed) = Url::parse(&raw) {
            if let Some((_, v)) = parsed.query_pairs().find(|(k, _)| k == "path") {
                raw = v.into_owned();
            }
        }
    }
    if let Some(idx) = raw.find("#track-") {
        raw.truncate(idx);
    }
    if let Some(rest) = raw
        .strip_prefix("file:///")
        .or_else(|| raw.strip_prefix("file://"))
    {
        raw = rest.to_string();
    }
    if let Ok(decoded) = percent_decode_str(&raw).decode_utf8() {
        raw = decoded.into_owned();
    }
    if cfg!(windows) {
        let bytes = raw.as_bytes();
        if bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' {
            raw = raw[1..].to_string();
        }
        raw = raw.replace('/', "\\");
    }
    raw
}

fn default_theme_colors() -> ThemeColors {
    ThemeColors {
        primary60: "rgb(24, 24, 27)".into(),
        secondary30: "rgb(39, 39, 42)".into(),
        accent10: "rgb(16, 185, 129)".into(),
    }
}

pub fn extract_theme_colors_from_bytes(img_bytes: &[u8]) -> ThemeColors {
    let Ok(img) = image::load_from_memory(img_bytes) else {
        return default_theme_colors();
    };
    extract_theme_colors_from_image(&img)
}

pub fn extract_theme_colors_from_image(img: &image::DynamicImage) -> ThemeColors {
    let thumb = img.resize_exact(24, 24, image::imageops::FilterType::Triangle);
    let rgba = thumb.to_rgba8();

    #[derive(Clone, Copy)]
    struct Pix {
        r: u8,
        g: u8,
        b: u8,
    }

    let mut pixels: Vec<Pix> = Vec::with_capacity(24 * 24);
    let mut max_sat = -1.0f32;
    let mut most_vibrant = Pix {
        r: 16,
        g: 185,
        b: 129,
    };

    for px in rgba.pixels() {
        if px[3] < 128 {
            continue;
        }
        let (r, g, b) = (px[0], px[1], px[2]);
        let max = r.max(g).max(b) as f32 / 255.0;
        let min = r.min(g).min(b) as f32 / 255.0;
        let l = (max + min) / 2.0;
        let s = if (max - min).abs() < f32::EPSILON {
            0.0
        } else {
            let d = max - min;
            if l > 0.5 {
                d / (2.0 - max - min)
            } else {
                d / (max + min)
            }
        };
        if s > max_sat && l > 0.25 && l < 0.8 {
            max_sat = s;
            most_vibrant = Pix { r, g, b };
        }
        pixels.push(Pix { r, g, b });
    }

    if pixels.is_empty() {
        return default_theme_colors();
    }

    let k = 3usize;
    let mut centroids = vec![
        pixels[0],
        pixels[pixels.len() / 2],
        pixels[pixels.len().saturating_sub(1)],
    ];
    let mut cluster_sizes = vec![0usize; k];

    for _ in 0..8 {
        let mut sums = vec![(0u64, 0u64, 0u64, 0usize); k];
        for &p in &pixels {
            let mut best_idx = 0usize;
            let mut min_dist = u64::MAX;
            for (i, c) in centroids.iter().enumerate() {
                let dr = p.r as i64 - c.r as i64;
                let dg = p.g as i64 - c.g as i64;
                let db = p.b as i64 - c.b as i64;
                let d = (dr * dr + dg * dg + db * db) as u64;
                if d < min_dist {
                    min_dist = d;
                    best_idx = i;
                }
            }
            sums[best_idx].0 += p.r as u64;
            sums[best_idx].1 += p.g as u64;
            sums[best_idx].2 += p.b as u64;
            sums[best_idx].3 += 1;
        }
        for i in 0..k {
            cluster_sizes[i] = sums[i].3;
            if sums[i].3 > 0 {
                centroids[i] = Pix {
                    r: (sums[i].0 / sums[i].3 as u64) as u8,
                    g: (sums[i].1 / sums[i].3 as u64) as u8,
                    b: (sums[i].2 / sums[i].3 as u64) as u8,
                };
            }
        }
    }

    let mut counts: Vec<(Pix, usize)> = centroids
        .into_iter()
        .zip(cluster_sizes)
        .filter(|(_, count)| *count > 0)
        .collect();
    counts.sort_by_key(|a| std::cmp::Reverse(a.1));

    let dom = counts.first().map(|x| x.0).unwrap_or(pixels[0]);
    let sec = counts.get(1).map(|x| x.0).unwrap_or(dom);

    let enforce_dark = |c: Pix, max_val: u8| -> Pix {
        let highest = c.r.max(c.g).max(c.b);
        if highest == 0 {
            return Pix { r: 18, g: 18, b: 24 };
        }
        if highest > max_val {
            let ratio = max_val as f32 / highest as f32;
            Pix {
                r: ((c.r as f32 * ratio).floor() as u8).max(10),
                g: ((c.g as f32 * ratio).floor() as u8).max(10),
                b: ((c.b as f32 * ratio).floor() as u8).max(10),
            }
        } else {
            Pix {
                r: c.r.max(10),
                g: c.g.max(10),
                b: c.b.max(10),
            }
        }
    };

    let enforce_accent = |c: Pix| -> Pix {
        let highest = c.r.max(c.g).max(c.b);
        if highest == 0 {
            return Pix {
                r: 16,
                g: 185,
                b: 129,
            };
        }
        let min_val = 190u8;
        if highest < min_val {
            let ratio = min_val as f32 / highest as f32;
            Pix {
                r: ((c.r as f32 * ratio).floor() as u16).min(255) as u8,
                g: ((c.g as f32 * ratio).floor() as u16).min(255) as u8,
                b: ((c.b as f32 * ratio).floor() as u16).min(255) as u8,
            }
        } else {
            c
        }
    };

    let c60 = enforce_dark(dom, 35);
    let c30 = enforce_dark(sec, 65);
    let c10_raw = if max_sat > 0.15 {
        most_vibrant
    } else {
        counts.get(2).map(|x| x.0).unwrap_or(sec)
    };
    let c10 = enforce_accent(c10_raw);

    ThemeColors {
        primary60: format!("rgb({}, {}, {})", c60.r, c60.g, c60.b),
        secondary30: format!("rgb({}, {}, {})", c30.r, c30.g, c30.b),
        accent10: format!("rgb({}, {}, {})", c10.r, c10.g, c10.b),
    }
}

fn decode_thumb_and_theme(img_bytes: &[u8], thumb_path: &Path) -> Option<(String, ThemeColors)> {
    let img = image::load_from_memory(img_bytes).ok()?;
    let jpeg = resize_dynamic_image_to_jpeg(&img, 128, 75)?;
    fs::write(thumb_path, &jpeg).ok()?;
    let tc = extract_theme_colors_from_image(&img);
    Some((path_to_file_url(thumb_path), tc))
}

pub fn build_pre_aggregated_data(tracks: &[Value]) -> Value {
    if tracks.is_empty() {
        return json!({ "artistsList": [], "alphabetGroups": [], "genresList": [] });
    }

    struct AlbumAgg {
        title: String,
        track_ids: Vec<String>,
        cover_art: Option<String>,
        year: Option<i64>,
    }

    struct ArtistAgg {
        name: String,
        track_ids: Vec<String>,
        album_map: HashMap<String, AlbumAgg>,
        cover_art: Option<String>,
    }

    struct GenreAgg {
        name: String,
        track_ids: Vec<String>,
        artists: HashSet<String>,
        album_set: HashSet<String>,
        cover_arts: Vec<String>,
    }

    let mut artist_map: HashMap<String, ArtistAgg> = HashMap::new();
    let mut genre_map: HashMap<String, GenreAgg> = HashMap::new();

    for track in tracks {
        let track_key = track
            .get("id")
            .or_else(|| track.get("filePath"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if track_key.is_empty() {
            continue;
        }
        let cover_art = track
            .get("coverArt")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let year = track.get("year").and_then(|v| v.as_i64());

        let parsed_artists: Vec<String> = track
            .get("artists")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                    .collect::<Vec<_>>()
            })
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| {
                let single = track.get("artist").and_then(|v| v.as_str()).unwrap_or("");
                split_artist_names(single)
            });

        let effective_artists = if parsed_artists.is_empty() {
            vec!["Unknown Artist".to_string()]
        } else {
            parsed_artists
        };

        let album_opt = track
            .get("album")
            .and_then(|v| v.as_str())
            .map(|s| s.trim())
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("unknown"))
            .map(|s| s.to_string());

        for raw_artist in &effective_artists {
            let clean = raw_artist.trim();
            let artist_name = if !clean.is_empty() && !clean.eq_ignore_ascii_case("unknown") {
                clean.to_string()
            } else {
                "Unknown Artist".to_string()
            };

            let agg = artist_map
                .entry(artist_name.clone())
                .or_insert_with(|| ArtistAgg {
                    name: artist_name,
                    track_ids: Vec::new(),
                    album_map: HashMap::new(),
                    cover_art: None,
                });
            agg.track_ids.push(track_key.clone());
            if agg.cover_art.is_none() {
                agg.cover_art = cover_art.clone();
            }

            if let Some(ref album_name) = album_opt {
                let alb = agg
                    .album_map
                    .entry(album_name.clone())
                    .or_insert_with(|| AlbumAgg {
                        title: album_name.clone(),
                        track_ids: Vec::new(),
                        cover_art: cover_art.clone(),
                        year,
                    });
                alb.track_ids.push(track_key.clone());
                if alb.cover_art.is_none() {
                    alb.cover_art = cover_art.clone();
                }
                if alb.year.is_none() {
                    alb.year = year;
                }
            }
        }

        let raw_genre = track.get("genre").and_then(|v| v.as_str()).unwrap_or("Unknown");
        let split_genres: Vec<String> = raw_genre
            .split([',', ';', '/', '|'])
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .collect();
        let genre_list = if split_genres.is_empty() {
            vec!["Unknown".to_string()]
        } else {
            split_genres
        };

        for g in genre_list {
            let norm_genre = if g.eq_ignore_ascii_case("unknown") {
                "Unknown".to_string()
            } else {
                g
            };
            let gm = genre_map
                .entry(norm_genre.clone())
                .or_insert_with(|| GenreAgg {
                    name: norm_genre,
                    track_ids: Vec::new(),
                    artists: HashSet::new(),
                    album_set: HashSet::new(),
                    cover_arts: Vec::new(),
                });
            gm.track_ids.push(track_key.clone());
            for raw_artist in &effective_artists {
                let trimmed = raw_artist.trim();
                if !trimmed.is_empty() && !trimmed.eq_ignore_ascii_case("unknown") {
                    gm.artists.insert(trimmed.to_string());
                }
            }
            if let Some(ref album_name) = album_opt {
                gm.album_set.insert(album_name.clone());
            }
            if let Some(ref cov) = cover_art {
                if !gm.cover_arts.contains(cov) && gm.cover_arts.len() < 4 {
                    gm.cover_arts.push(cov.clone());
                }
            }
        }
    }

    let mut artists_list: Vec<Value> = artist_map
        .into_values()
        .map(|a| {
            let mut albums: Vec<AlbumAgg> = a.album_map.into_values().collect();
            albums.sort_by(|x, y| {
                y.year
                    .unwrap_or(0)
                    .cmp(&x.year.unwrap_or(0))
                    .then_with(|| x.title.to_lowercase().cmp(&y.title.to_lowercase()))
            });
            let albums_json: Vec<Value> = albums
                .into_iter()
                .map(|alb| {
                    json!({
                        "title": alb.title,
                        "trackIds": alb.track_ids,
                        "trackCount": alb.track_ids.len(),
                        "coverArt": alb.cover_art,
                        "year": alb.year,
                    })
                })
                .collect();

            json!({
                "name": a.name,
                "trackIds": a.track_ids,
                "trackCount": a.track_ids.len(),
                "coverArt": a.cover_art,
                "albumCount": albums_json.len(),
                "albums": albums_json,
            })
        })
        .collect();

    artists_list.sort_by(|a, b| {
        let an = a.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let bn = b.get("name").and_then(|v| v.as_str()).unwrap_or("");
        match (an == "Unknown Artist", bn == "Unknown Artist") {
            (true, false) => std::cmp::Ordering::Greater,
            (false, true) => std::cmp::Ordering::Less,
            _ => an.to_lowercase().cmp(&bn.to_lowercase()),
        }
    });

    let mut groups_map: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for art in &artists_list {
        let name = art.get("name").and_then(|v| v.as_str()).unwrap_or("");
        if name == "Unknown Artist" {
            continue;
        }
        let first_ch = name.trim().chars().next().unwrap_or('#');
        let letter_upper = first_ch.to_uppercase().to_string();
        let letter = if letter_upper == "Đ" {
            "D".to_string()
        } else {
            let decomp: String = letter_upper
                .nfd()
                .filter(|c| !('\u{0300}'..='\u{036f}').contains(c))
                .collect();
            let base = decomp.chars().next().unwrap_or('#');
            if base.is_ascii_uppercase() {
                base.to_string()
            } else {
                "#".to_string()
            }
        };
        groups_map.entry(letter).or_default().push(art.clone());
    }

    let mut alphabet_keys: Vec<String> = groups_map.keys().cloned().collect();
    alphabet_keys.sort_by(|a, b| match (a == "#", b == "#") {
        (true, false) => std::cmp::Ordering::Greater,
        (false, true) => std::cmp::Ordering::Less,
        _ => a.cmp(b),
    });

    let alphabet_groups: Vec<Value> = alphabet_keys
        .into_iter()
        .map(|k| {
            let grp = groups_map.remove(&k).unwrap_or_default();
            json!({ "letter": k, "count": grp.len(), "artists": grp })
        })
        .collect();

    let mut genres_list: Vec<Value> = genre_map
        .into_values()
        .map(|gm| {
            let artists_vec: Vec<String> = gm.artists.into_iter().collect();
            json!({
                "name": gm.name,
                "trackIds": gm.track_ids,
                "trackCount": gm.track_ids.len(),
                "artistCount": artists_vec.len(),
                "albumCount": gm.album_set.len(),
                "coverArts": gm.cover_arts,
                "artists": artists_vec,
            })
        })
        .collect();

    genres_list.sort_by(|a, b| {
        let an = a.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let bn = b.get("name").and_then(|v| v.as_str()).unwrap_or("");
        match (an == "Unknown", bn == "Unknown") {
            (true, false) => std::cmp::Ordering::Greater,
            (false, true) => std::cmp::Ordering::Less,
            _ => {
                let ac = a.get("trackCount").and_then(|v| v.as_u64()).unwrap_or(0);
                let bc = b.get("trackCount").and_then(|v| v.as_u64()).unwrap_or(0);
                bc.cmp(&ac).then_with(|| an.cmp(bn))
            }
        }
    });

    json!({
        "artistsList": artists_list,
        "alphabetGroups": alphabet_groups,
        "genresList": genres_list,
    })
}

pub fn stop_library_watchers() {
    if let Some(mtx) = WATCHER_STORE.get() {
        mtx.lock().clear();
    }
}

pub fn setup_library_watchers(app: &tauri::AppHandle, paths: &[String]) {
    let store = WATCHER_STORE.get_or_init(|| Mutex::new(Vec::new()));
    let mut guard = store.lock();
    guard.clear();

    for dir in paths {
        let p = Path::new(dir);
        if !p.exists() || !p.is_dir() {
            continue;
        }
        let app_handle = app.clone();
        let Ok(mut debouncer) = new_debouncer(
            Duration::from_millis(2500),
            move |res: DebounceEventResult| {
                if let Ok(events) = res {
                    let relevant = events.iter().find(|ev| {
                        let lower = ev.path.to_string_lossy().to_lowercase();
                        SUPPORTED_AUDIO_EXTS.iter().any(|ext| lower.ends_with(ext))
                            || lower.ends_with(".cue")
                            || lower.ends_with(".lrc")
                    });
                    if let Some(ev) = relevant {
                        let filename = ev
                            .path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("")
                            .to_string();
                        let _ = app_handle.emit(
                            "library:fs-changed",
                            json!({ "eventType": "change", "filename": filename }),
                        );
                    }
                }
            },
        ) else {
            continue;
        };

        if debouncer.watcher().watch(p, RecursiveMode::Recursive).is_ok() {
            guard.push(debouncer);
        }
    }
}

fn get_configured_library_paths(state: &AppState) -> Vec<String> {
    let cfg = state.config.get_config();
    let mut paths: Vec<String> = Vec::new();
    if let Some(arr) = cfg.get("libraryPaths").and_then(|v| v.as_array()) {
        for v in arr {
            if let Some(s) = v.as_str() {
                if !s.trim().is_empty() && !paths.iter().any(|p| p == s) {
                    paths.push(s.to_string());
                }
            }
        }
    }
    if let Some(single) = cfg.get("libraryPath").and_then(|v| v.as_str()) {
        if !single.trim().is_empty() && !paths.iter().any(|p| p == single) {
            paths.push(single.to_string());
        }
    }
    paths
}

fn save_library_paths(state: &AppState, paths: &[String]) {
    let primary = paths.first().cloned();
    state.config.save_config(&json!({
        "libraryPaths": paths,
        "libraryPath": primary,
    }));
    state.security.invalidate_roots_cache();
}

fn mtime_ms_of(path: &Path) -> f64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

#[derive(Clone)]
struct FolderCoverInfo {
    cover_url: String,
    theme_colors: ThemeColors,
}

fn resolve_folder_cover(
    dir: &Path,
    image_cache_dir: &Path,
    existing_themes: &HashMap<String, ThemeColors>,
    new_themes: &mut Vec<(String, ThemeColors)>,
    cache: &mut HashMap<String, Option<FolderCoverInfo>>,
) -> Option<FolderCoverInfo> {
    let key = dir.to_string_lossy().into_owned();
    if let Some(existing) = cache.get(&key) {
        return existing.clone();
    }

    let img_path = find_folder_cover_image(dir);
    let info = img_path.and_then(|img| {
        let hash = hex_md5(&format!("folder_{}", img.to_string_lossy()));
        let central_path = image_cache_dir.join(format!("fc_{hash}.jpg"));
        let cover_url = path_to_file_url(&central_path);
        if central_path.is_file() {
            if let Some(tc) = existing_themes.get(&cover_url) {
                return Some(FolderCoverInfo {
                    cover_url,
                    theme_colors: tc.clone(),
                });
            }
        }
        let bytes = fs::read(&img).ok()?;
        let (url, tc) = decode_thumb_and_theme(&bytes, &central_path)?;
        if !existing_themes.contains_key(&url) {
            new_themes.push((url.clone(), tc.clone()));
        }
        Some(FolderCoverInfo {
            cover_url: url,
            theme_colors: tc,
        })
    });

    cache.insert(key, info.clone());
    info
}

fn is_audio_file(path: &Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .map(|ext| SUPPORTED_AUDIO_EXTS.contains(&format!(".{}", ext.to_lowercase()).as_str()))
        .unwrap_or(false)
}

fn parse_track_item(
    track_path: &Path,
    mtime: f64,
    cached_meta: Option<&Value>,
    cached_theme: Option<ThemeColors>,
    central_cache_dir: &Path,
    folder_cover: Option<&FolderCoverInfo>,
    skip_covers: bool,
) -> (Value, bool, Option<(String, ThemeColors)>) {
    let path_str = track_path.to_string_lossy().into_owned();
    let file_url = path_to_file_url(track_path);
    let file_name = track_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("Unknown")
        .to_string();

    if let Some(cached) = cached_meta {
        let mut obj = cached.clone();
        if let Some(map) = obj.as_object_mut() {
            map.insert("id".into(), Value::String(path_str.clone()));
            map.insert("filePath".into(), Value::String(file_url));
            if map.get("coverArt").map(|v| v.is_null()).unwrap_or(true) {
                if let Some(fc) = folder_cover {
                    map.insert("coverArt".into(), Value::String(fc.cover_url.clone()));
                    map.entry("themeColors").or_insert_with(|| json!(fc.theme_colors));
                }
            }
        }
        return (obj, false, None);
    }

    let meta = parse_fast_audio_metadata(track_path, skip_covers).unwrap_or_default();
    let stem = track_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(&file_name)
        .to_string();

    let title = meta
        .title
        .as_deref()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or(&stem)
        .to_string();

    let artists_vec: Vec<String> = meta
        .artists
        .clone()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| {
            meta.artist
                .as_deref()
                .map(split_artist_names)
                .unwrap_or_default()
        });
    let artist_display = if artists_vec.is_empty() {
        meta.artist
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("Unknown Artist")
            .to_string()
    } else if let Some(ref raw_art) = meta.artist {
        let lower_raw = raw_art.to_lowercase();
        if artists_vec.len() > 1 && artists_vec.iter().all(|a| lower_raw.contains(&a.to_lowercase()))
        {
            raw_art.clone()
        } else {
            artists_vec.join(", ")
        }
    } else {
        artists_vec.join(", ")
    };

    let ext = track_path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_uppercase();
    let is_dsd = matches!(ext.as_str(), "DSF" | "DFF" | "DSD") || meta.codec.as_deref() == Some("DSD");

    let mut cover_art = None;
    let mut theme_colors = cached_theme;
    let mut new_theme_pair: Option<(String, ThemeColors)> = None;

    if !skip_covers {
        if let Some(ref cover) = meta.cover {
            let hash = hex_md5(&format!("{path_str}_{mtime}"));
            let thumb_path = central_cache_dir.join(format!("tc_{hash}.jpg"));
            if let Some((url, tc)) = decode_thumb_and_theme(&cover.data, &thumb_path) {
                if theme_colors.is_none() {
                    new_theme_pair = Some((path_str.clone(), tc.clone()));
                    theme_colors = Some(tc);
                }
                cover_art = Some(url);
            }
        }
    }

    if cover_art.is_none() {
        if let Some(fc) = folder_cover {
            cover_art = Some(fc.cover_url.clone());
            if theme_colors.is_none() {
                theme_colors = Some(fc.theme_colors.clone());
            }
        }
    }

    let year_num = meta
        .year
        .as_deref()
        .and_then(|s| s.chars().take(4).collect::<String>().parse::<i64>().ok());
    let track_no = meta
        .track_number
        .as_deref()
        .and_then(|s| s.split('/').next()?.trim().parse::<u32>().ok());
    let disc_no = meta
        .disc_number
        .as_deref()
        .and_then(|s| s.split('/').next()?.trim().parse::<u32>().ok());

    let track_json = json!({
        "id": path_str,
        "filePath": file_url,
        "title": title,
        "artist": artist_display,
        "artists": if artists_vec.is_empty() { vec![artist_display.clone()] } else { artists_vec },
        "multiArtistVersion": 2,
        "album": meta.album.unwrap_or_else(|| "Unknown Album".into()),
        "albumArtist": meta.album_artist,
        "genre": meta.genre.unwrap_or_else(|| "Unknown".into()),
        "year": year_num,
        "trackNo": track_no,
        "trackNumber": track_no,
        "discNumber": disc_no,
        "duration": meta.duration,
        "format": meta.format.unwrap_or(ext),
        "bitrate": meta.bitrate,
        "sampleRate": meta.sample_rate,
        "bitDepth": meta.bits_per_sample,
        "lossless": meta.lossless.unwrap_or(false),
        "isDsd": is_dsd,
        "isCloud": false,
        "replayGainTrack": meta.replay_gain_track,
        "replayGainAlbum": meta.replay_gain_album,
        "coverArt": cover_art,
        "themeColors": theme_colors,
    });

    (track_json, true, new_theme_pair)
}

#[tauri::command]
pub async fn music_get_library(
    app: tauri::AppHandle,
    state: State<'_, Arc<AppState>>,
    force_refresh: Option<bool>,
    hard_rescan: Option<bool>,
) -> Result<Value, String> {
    let force_refresh = force_refresh.unwrap_or(false);
    let hard_rescan = hard_rescan.unwrap_or(false);
    let paths = get_configured_library_paths(&state);
    let valid_paths: Vec<String> = paths
        .into_iter()
        .filter(|p| Path::new(p).is_dir())
        .collect();

    if valid_paths.is_empty() {
        return Ok(json!({
            "success": false,
            "error": "Chưa cài đặt thư viện",
            "tracks": [],
            "playlists": [],
            "userPlaylists": state.db.get_user_playlists(),
            "libraryPaths": [],
        }));
    }

    let primary_root = valid_paths[0].clone();

    if !force_refresh && !hard_rescan {
        if let Some(cached) = state.db.get_library_cache() {
            let roots_match = cached.library_paths.len() == valid_paths.len()
                && cached
                    .library_paths
                    .iter()
                    .all(|p| valid_paths.contains(p));
            if roots_match && cached.multi_artist_version == 2 && cached.dsd_version >= 1 {
                let mut pre_agg = cached.pre_aggregated.clone();
                if pre_agg.get("artistsList").is_none() {
                    pre_agg = build_pre_aggregated_data(&cached.tracks);
                    let updated = LibraryCacheData {
                        pre_aggregated: pre_agg.clone(),
                        ..cached.clone()
                    };
                    state.db.set_library_cache(&updated);
                }
                setup_library_watchers(&app, &valid_paths);
                return Ok(json!({
                    "success": true,
                    "fromCache": true,
                    "libraryPath": primary_root,
                    "libraryPaths": valid_paths,
                    "tracks": cached.tracks,
                    "playlists": cached.playlists,
                    "userPlaylists": state.db.get_user_playlists(),
                    "preAggregated": pre_agg,
                }));
            }
        }
    }

    let app_clone = app.clone();
    let state_arc = Arc::clone(&state);
    tokio::task::spawn_blocking(move || scan_library_blocking(&app_clone, &state_arc, valid_paths, hard_rescan))
        .await
        .map_err(|e| e.to_string())
}

fn scan_library_blocking(
    app: &tauri::AppHandle,
    state: &Arc<AppState>,
    valid_paths: Vec<String>,
    hard_rescan: bool,
) -> Value {
    let primary_root = valid_paths[0].clone();
    let existing_meta_map = if hard_rescan {
        HashMap::new()
    } else {
        state.db.get_all_metadata_map()
    };
    let existing_theme_map = state.db.get_all_theme_colors();

    let mut folder_cover_cache: HashMap<String, Option<FolderCoverInfo>> = HashMap::new();
    let mut batch_theme: Vec<(String, ThemeColors)> = Vec::new();
    let mut playlists: Vec<Value> = Vec::new();
    let mut playlist_folder_covers: Vec<Option<FolderCoverInfo>> = Vec::new();
    let mut cue_jobs: Vec<(PathBuf, Option<usize>, Option<FolderCoverInfo>)> = Vec::new();
    let mut seen_audio_paths: HashSet<String> = HashSet::new();

    struct TrackWorkItem {
        path: PathBuf,
        path_str: String,
        mtime: f64,
        cached_meta: Option<Value>,
        cached_theme: Option<ThemeColors>,
        had_cached_theme: bool,
        folder_cover: Option<FolderCoverInfo>,
        playlist_idx: Option<usize>,
    }

    let mut work_items: Vec<TrackWorkItem> = Vec::new();

    let push_work_item = |af: PathBuf,
                          fc: Option<FolderCoverInfo>,
                          pl_idx: Option<usize>,
                          seen: &mut HashSet<String>,
                          items: &mut Vec<TrackWorkItem>| {
        let path_str = af.to_string_lossy().into_owned();
        seen.insert(path_str.clone());
        let mtime = mtime_ms_of(&af);
        let cached_meta = existing_meta_map.get(&path_str).and_then(|m| {
            if (m.mtime - mtime).abs() < 1.0 {
                Some(m.data.clone())
            } else {
                None
            }
        });
        let cached_theme = existing_theme_map.get(&path_str).cloned();
        let had_cached_theme = cached_theme.is_some();
        items.push(TrackWorkItem {
            path: af,
            path_str,
            mtime,
            cached_meta,
            cached_theme,
            had_cached_theme,
            folder_cover: fc,
            playlist_idx: pl_idx,
        });
    };

    for root_str in &valid_paths {
        let root_path = Path::new(root_str);
        let Ok(entries) = fs::read_dir(root_path) else {
            continue;
        };

        for entry in entries.flatten() {
            let item_path = entry.path();
            let item_name = entry.file_name().to_string_lossy().into_owned();
            if item_name == ".thumbnails" {
                continue;
            }

            if item_path.is_dir() {
                let pl_folder_cover = resolve_folder_cover(
                    &item_path,
                    &state.paths.image_cache_dir,
                    &existing_theme_map,
                    &mut batch_theme,
                    &mut folder_cover_cache,
                );
                let mut audio_files: Vec<PathBuf> = Vec::new();
                let mut sub_cues: Vec<PathBuf> = Vec::new();

                for w_entry in WalkDir::new(&item_path).follow_links(false).into_iter().filter_map(|e| e.ok()) {
                    if !w_entry.file_type().is_file() {
                        continue;
                    }
                    let wp = w_entry.path();
                    if wp
                        .extension()
                        .and_then(|s| s.to_str())
                        .map(|e| e.eq_ignore_ascii_case("cue"))
                        .unwrap_or(false)
                    {
                        sub_cues.push(wp.to_path_buf());
                    } else if is_audio_file(wp) {
                        audio_files.push(wp.to_path_buf());
                    }
                }

                // Resolve directory cover cache sequentially per unique subdir before parallel rayon parse
                let mut dir_covers: HashMap<PathBuf, Option<FolderCoverInfo>> = HashMap::new();
                for af in &audio_files {
                    let parent = af.parent().unwrap_or(&item_path).to_path_buf();
                    dir_covers.entry(parent.clone()).or_insert_with(|| {
                        resolve_folder_cover(
                            &parent,
                            &state.paths.image_cache_dir,
                            &existing_theme_map,
                            &mut batch_theme,
                            &mut folder_cover_cache,
                        )
                        .or_else(|| pl_folder_cover.clone())
                    });
                }

                let pl_idx = playlists.len();
                playlists.push(json!({
                    "name": item_name,
                    "path": item_path.to_string_lossy(),
                    "folderRoot": root_str,
                    "tracks": [],
                    "thumbnail": pl_folder_cover.as_ref().map(|c| c.cover_url.clone()),
                }));
                playlist_folder_covers.push(pl_folder_cover.clone());

                for af in audio_files {
                    let fc = af
                        .parent()
                        .and_then(|p| dir_covers.get(p))
                        .cloned()
                        .flatten()
                        .or_else(|| pl_folder_cover.clone());
                    push_work_item(af, fc, Some(pl_idx), &mut seen_audio_paths, &mut work_items);
                }

                for cp in sub_cues {
                    cue_jobs.push((cp, Some(pl_idx), pl_folder_cover.clone()));
                }
            } else if item_path
                .extension()
                .and_then(|s| s.to_str())
                .map(|e| e.eq_ignore_ascii_case("cue"))
                .unwrap_or(false)
            {
                let fc = resolve_folder_cover(
                    root_path,
                    &state.paths.image_cache_dir,
                    &existing_theme_map,
                    &mut batch_theme,
                    &mut folder_cover_cache,
                );
                cue_jobs.push((item_path, None, fc));
            } else if is_audio_file(&item_path) {
                let fc = resolve_folder_cover(
                    root_path,
                    &state.paths.image_cache_dir,
                    &existing_theme_map,
                    &mut batch_theme,
                    &mut folder_cover_cache,
                );
                push_work_item(item_path, fc, None, &mut seen_audio_paths, &mut work_items);
            }
        }
    }

    // Pass 1: Parallel metadata-only parse (skipping embedded covers) across both subfolder & root tracks
    struct Pass1Track {
        path: PathBuf,
        path_str: String,
        mtime: f64,
        val: Value,
        is_new: bool,
        had_cached_theme: bool,
        playlist_idx: Option<usize>,
    }

    let cache_dir = &state.paths.image_cache_dir;
    let mut parsed_tracks: Vec<Pass1Track> = work_items
        .into_par_iter()
        .map(|item| {
            let (val, is_new, _new_theme) = parse_track_item(
                &item.path,
                item.mtime,
                item.cached_meta.as_ref(),
                item.cached_theme,
                cache_dir,
                item.folder_cover.as_ref(),
                true,
            );
            Pass1Track {
                path: item.path,
                path_str: item.path_str,
                mtime: item.mtime,
                val,
                is_new,
                had_cached_theme: item.had_cached_theme,
                playlist_idx: item.playlist_idx,
            }
        })
        .collect();

    // Pass 2: Extract & resize embedded covers once per unique (parent_dir, album), or per-track if Unknown Album
    #[derive(Hash, Eq, PartialEq)]
    enum CoverDedupKey {
        Album(PathBuf, String),
        Single(usize),
    }

    let mut dedup_groups: HashMap<CoverDedupKey, Vec<usize>> = HashMap::new();
    for (idx, pt) in parsed_tracks.iter().enumerate() {
        if !pt.is_new {
            continue;
        }
        let album = pt.val.get("album").and_then(|v| v.as_str()).unwrap_or("");
        let key = if !album.is_empty() && !album.eq_ignore_ascii_case("Unknown Album") {
            CoverDedupKey::Album(
                pt.path.parent().unwrap_or(Path::new("")).to_path_buf(),
                album.to_lowercase(),
            )
        } else {
            CoverDedupKey::Single(idx)
        };
        dedup_groups.entry(key).or_default().push(idx);
    }

    type CoverJobResult = (Vec<usize>, Option<(String, ThemeColors)>);
    let cover_jobs: Vec<Vec<usize>> = dedup_groups.into_values().collect();
    let cover_results: Vec<CoverJobResult> = cover_jobs
        .into_par_iter()
        .map(|indices| {
            let rep = &parsed_tracks[indices[0]];
            let extracted = fast_extract_cover(&rep.path).and_then(|pic| {
                let hash = hex_md5(&format!("{}_{}", rep.path_str, rep.mtime));
                let thumb_path = cache_dir.join(format!("tc_{hash}.jpg"));
                decode_thumb_and_theme(&pic.data, &thumb_path)
            });
            (indices, extracted)
        })
        .collect();

    for (indices, extracted) in cover_results {
        if let Some((cover_url, tc)) = extracted {
            for idx in indices {
                let pt = &mut parsed_tracks[idx];
                if let Some(map) = pt.val.as_object_mut() {
                    map.insert("coverArt".into(), Value::String(cover_url.clone()));
                    if !pt.had_cached_theme {
                        map.insert("themeColors".into(), json!(tc));
                        batch_theme.push((pt.path_str.clone(), tc.clone()));
                    }
                }
            }
        }
    }

    let mut batch_meta: Vec<(String, f64, Value)> = Vec::new();
    let mut playlist_track_buckets: Vec<Vec<Value>> = vec![Vec::new(); playlists.len()];
    let mut all_tracks: Vec<Value> = Vec::with_capacity(parsed_tracks.len());

    for pt in parsed_tracks {
        if pt.is_new {
            batch_meta.push((pt.path_str, pt.mtime, pt.val.clone()));
        }
        if let Some(pl_idx) = pt.playlist_idx {
            if let Some(bucket) = playlist_track_buckets.get_mut(pl_idx) {
                bucket.push(pt.val.clone());
            }
        }
        all_tracks.push(pt.val);
    }

    for (pl_idx, pl_tracks) in playlist_track_buckets.into_iter().enumerate() {
        let fallback_thumb = playlist_folder_covers[pl_idx]
            .as_ref()
            .map(|c| c.cover_url.clone())
            .or_else(|| {
                pl_tracks
                    .first()
                    .and_then(|t| t.get("coverArt").and_then(|v| v.as_str()).map(|s| s.to_string()))
            });
        if let Some(obj) = playlists[pl_idx].as_object_mut() {
            obj.insert("tracks".into(), Value::Array(pl_tracks));
            obj.insert(
                "thumbnail".into(),
                fallback_thumb.map(Value::String).unwrap_or(Value::Null),
            );
        }
    }

    if !batch_meta.is_empty() {
        state.db.batch_set_metadata(&batch_meta);
    }
    if !batch_theme.is_empty() {
        state.db.batch_set_theme_colors(&batch_theme);
    }

    // Expand CUE virtual tracks and track which backing physical audio files should be hidden
    let mut replaced_audio: HashSet<String> = HashSet::new();
    for (cue_path, pl_idx_opt, fc) in cue_jobs {
        let Some(mut sheet) = parse_cue_file(&cue_path) else {
            continue;
        };
        resolve_cue_sheet_durations(&mut sheet, |audio_path| {
            let norm = normalize_path_key(audio_path);
            let found_dur = all_tracks.iter().find_map(|t| {
                let id_norm = normalize_path_key(t.get("id").and_then(|v| v.as_str()).unwrap_or(""));
                let fp_norm = normalize_path_key(t.get("filePath").and_then(|v| v.as_str()).unwrap_or(""));
                if id_norm == norm || fp_norm == norm {
                    t.get("duration").and_then(|v| v.as_f64())
                } else {
                    None
                }
            });
            found_dur.or_else(|| parse_fast_audio_metadata(Path::new(audio_path), true).and_then(|m| m.duration))
        });

        for ct in sheet.tracks {
            let Some(ref resolved_audio) = ct.resolved_file_path else {
                continue;
            };
            let norm_audio = normalize_path_key(resolved_audio);
            let parent = all_tracks.iter().find(|t| {
                let id_norm = normalize_path_key(t.get("id").and_then(|v| v.as_str()).unwrap_or(""));
                let fp_norm = normalize_path_key(t.get("filePath").and_then(|v| v.as_str()).unwrap_or(""));
                id_norm == norm_audio || fp_norm == norm_audio
            });

            replaced_audio.insert(norm_audio);
            if let Some(p) = parent {
                if let Some(id) = p.get("id").and_then(|v| v.as_str()) {
                    replaced_audio.insert(normalize_path_key(id));
                }
                if let Some(fp) = p.get("filePath").and_then(|v| v.as_str()) {
                    replaced_audio.insert(normalize_path_key(fp));
                }
            }

            let parent_dur = parent.and_then(|p| p.get("duration").and_then(|v| v.as_f64())).unwrap_or(0.0);
            let cue_end = ct.end_time.unwrap_or(parent_dur);
            let cue_dur = ct.duration.unwrap_or_else(|| (cue_end - ct.start_time).max(0.0));
            let is_bin = resolved_audio.to_lowercase().ends_with(".bin");

            let perf = ct
                .performer
                .as_deref()
                .or(sheet.album_performer.as_deref())
                .or_else(|| parent.and_then(|p| p.get("artist").and_then(|v| v.as_str())))
                .unwrap_or("Unknown Artist");
            let artists = split_artist_names(perf);
            let year_num = sheet
                .date
                .as_deref()
                .and_then(|s| s.chars().take(4).collect::<String>().parse::<i64>().ok())
                .or_else(|| parent.and_then(|p| p.get("year").and_then(|v| v.as_i64())));

            let audio_url = path_to_file_url(Path::new(resolved_audio));
            let cue_entry = json!({
                "id": format!("{audio_url}#track-{}", ct.track_number),
                "filePath": audio_url,
                "cueFilePath": sheet.cue_file_path,
                "startTime": ct.start_time,
                "endTime": cue_end,
                "duration": cue_dur,
                "title": ct.title,
                "artist": perf,
                "artists": if artists.is_empty() { vec![perf.to_string()] } else { artists },
                "multiArtistVersion": 2,
                "album": if !sheet.album.is_empty() { Value::String(sheet.album.clone()) } else { parent.and_then(|p| p.get("album")).cloned().unwrap_or(json!("Unknown")) },
                "albumArtist": sheet.album_performer.clone().or_else(|| parent.and_then(|p| p.get("albumArtist").and_then(|v| v.as_str()).map(|s| s.to_string()))),
                "genre": sheet.genre.clone().or_else(|| parent.and_then(|p| p.get("genre").and_then(|v| v.as_str()).map(|s| s.to_string()))).unwrap_or_else(|| "Unknown".into()),
                "year": year_num,
                "trackNo": ct.track_number,
                "trackNumber": ct.track_number,
                "discNumber": parent.and_then(|p| p.get("discNumber").cloned()).unwrap_or(Value::Null),
                "format": parent.and_then(|p| p.get("format").cloned()).unwrap_or_else(|| json!(if is_bin { "CD-DA (BIN)" } else { "AUDIO" })),
                "bitrate": parent.and_then(|p| p.get("bitrate").cloned()).unwrap_or_else(|| if is_bin { json!(1_411_200) } else { Value::Null }),
                "sampleRate": parent.and_then(|p| p.get("sampleRate").cloned()).unwrap_or_else(|| if is_bin { json!(44100) } else { Value::Null }),
                "bitDepth": parent.and_then(|p| p.get("bitDepth").cloned()).unwrap_or_else(|| if is_bin { json!(16) } else { Value::Null }),
                "lossless": parent.and_then(|p| p.get("lossless").cloned()).unwrap_or(json!(true)),
                "isDsd": parent.and_then(|p| p.get("isDsd").cloned()).unwrap_or(json!(false)),
                "isCloud": false,
                "isCueTrack": true,
                "replayGainTrack": parent.and_then(|p| p.get("replayGainTrack").cloned()).unwrap_or(Value::Null),
                "replayGainAlbum": parent.and_then(|p| p.get("replayGainAlbum").cloned()).unwrap_or(Value::Null),
                "coverArt": parent.and_then(|p| p.get("coverArt").cloned()).filter(|v| !v.is_null()).or_else(|| fc.as_ref().map(|c| json!(c.cover_url))),
                "themeColors": parent.and_then(|p| p.get("themeColors").cloned()).filter(|v| !v.is_null()).or_else(|| fc.as_ref().map(|c| json!(c.theme_colors))),
            });

            all_tracks.push(cue_entry.clone());
            if let Some(idx) = pl_idx_opt {
                if let Some(pl) = playlists.get_mut(idx) {
                    if let Some(arr) = pl.get_mut("tracks").and_then(|v| v.as_array_mut()) {
                        arr.push(cue_entry);
                    }
                }
            }
        }
    }

    if !replaced_audio.is_empty() {
        let should_keep = |t: &Value| -> bool {
            if t.get("isCueTrack").and_then(|v| v.as_bool()).unwrap_or(false) {
                return true;
            }
            let id_k = normalize_path_key(t.get("id").and_then(|v| v.as_str()).unwrap_or(""));
            let fp_k = normalize_path_key(t.get("filePath").and_then(|v| v.as_str()).unwrap_or(""));
            !replaced_audio.contains(&id_k) && !replaced_audio.contains(&fp_k)
        };
        all_tracks.retain(should_keep);
        for pl in &mut playlists {
            if let Some(arr) = pl.get_mut("tracks").and_then(|v| v.as_array_mut()) {
                arr.retain(should_keep);
            }
        }
    }

    state.db.cleanup_metadata_not_in(&seen_audio_paths);

    let user_playlists = state.db.get_user_playlists();
    let pre_aggregated = build_pre_aggregated_data(&all_tracks);

    state.db.set_library_cache(&LibraryCacheData {
        library_path: primary_root.clone(),
        library_paths: valid_paths.clone(),
        multi_artist_version: 2,
        dsd_version: 1,
        tracks: all_tracks.clone(),
        playlists: playlists.clone(),
        pre_aggregated: pre_aggregated.clone(),
    });

    setup_library_watchers(app, &valid_paths);
    state.db.shrink_memory();
    state.db.checkpoint_if_needed();
    trim_native_memory();

    json!({
        "success": true,
        "libraryPath": primary_root,
        "libraryPaths": valid_paths,
        "tracks": all_tracks,
        "playlists": playlists,
        "userPlaylists": user_playlists,
        "preAggregated": pre_aggregated,
    })
}

fn dialog_path_to_string(fp: FilePath) -> Option<String> {
    fp.into_path().ok().map(|p| p.to_string_lossy().into_owned())
}

#[tauri::command]
pub async fn music_set_library_folder(
    app: tauri::AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<Value, String> {
    let app_clone = app.clone();
    let picked = tokio::task::spawn_blocking(move || app_clone.dialog().file().blocking_pick_folder())
        .await
        .map_err(|e| e.to_string())?;
    let Some(selected) = picked.and_then(dialog_path_to_string) else {
        return Ok(json!({ "success": false }));
    };
    let mut paths = get_configured_library_paths(&state);
    if !paths.contains(&selected) {
        paths.push(selected.clone());
    }
    save_library_paths(&state, &paths);
    Ok(json!({ "success": true, "path": selected, "libraryPaths": paths }))
}

#[tauri::command]
pub async fn music_add_library_folder(
    app: tauri::AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<Value, String> {
    music_set_library_folder(app, state).await
}

#[tauri::command]
pub fn music_remove_library_folder(
    state: State<'_, Arc<AppState>>,
    folder_path: String,
) -> Value {
    let mut paths = get_configured_library_paths(&state);
    paths.retain(|p| p != &folder_path);
    save_library_paths(&state, &paths);
    json!({ "success": true, "libraryPaths": paths })
}

#[tauri::command]
pub async fn music_update_library_folder(
    app: tauri::AppHandle,
    state: State<'_, Arc<AppState>>,
    old_path: String,
) -> Result<Value, String> {
    let app_clone = app.clone();
    let picked = tokio::task::spawn_blocking(move || app_clone.dialog().file().blocking_pick_folder())
        .await
        .map_err(|e| e.to_string())?;
    let Some(new_path) = picked.and_then(dialog_path_to_string) else {
        return Ok(json!({ "success": false }));
    };
    let mut paths = get_configured_library_paths(&state);
    if let Some(pos) = paths.iter().position(|p| p == &old_path) {
        paths[pos] = new_path.clone();
    } else {
        paths.push(new_path.clone());
    }
    save_library_paths(&state, &paths);
    Ok(json!({
        "success": true,
        "oldPath": old_path,
        "newPath": new_path,
        "libraryPaths": paths,
    }))
}

#[tauri::command]
pub async fn music_import_local_files(
    app: tauri::AppHandle,
    state: State<'_, Arc<AppState>>,
    target_folder: Option<String>,
    _existing_tracks: Option<Value>,
) -> Result<Value, String> {
    let cfg = state.config.get_config();
    let Some(root_str) = cfg.get("libraryPath").and_then(|v| v.as_str()) else {
        return Ok(json!({
            "success": false,
            "error": "Chưa cấu hình thư mục Thư viện! Hãy vào Cài đặt để thiết lập."
        }));
    };
    let root_path = Path::new(root_str);
    if !root_path.exists() {
        return Ok(json!({
            "success": false,
            "error": "Chưa cấu hình thư mục Thư viện! Hãy vào Cài đặt để thiết lập."
        }));
    }

    let safe_sub = target_folder
        .as_deref()
        .map(sanitize_directory_name)
        .filter(|s| !s.is_empty());
    let dest_folder = match safe_sub {
        Some(sub) => root_path.join(sub),
        None => root_path.to_path_buf(),
    };
    let _ = fs::create_dir_all(&dest_folder);

    let exts: Vec<&str> = SUPPORTED_AUDIO_EXTS
        .iter()
        .map(|s| s.trim_start_matches('.'))
        .collect();
    let app_clone = app.clone();
    let picked = tokio::task::spawn_blocking(move || {
        app_clone
            .dialog()
            .file()
            .add_filter("Audio Files", &exts)
            .blocking_pick_files()
    })
    .await
    .map_err(|e| e.to_string())?;

    let Some(file_list) = picked else {
        return Ok(json!({ "success": false, "canceled": true }));
    };

    let mut imported = Vec::new();
    for fp in file_list {
        let Some(src_path) = fp.into_path().ok() else {
            continue;
        };
        let Some(fname) = src_path.file_name() else {
            continue;
        };
        let fname_str = fname.to_string_lossy().into_owned();
        let dest_path = dest_folder.join(fname);

        if src_path != dest_path {
            let _ = fs::copy(&src_path, &dest_path);
            let lrc_src = src_path.with_extension("lrc");
            let lrc_dst = dest_path.with_extension("lrc");
            if lrc_src.exists() && lrc_src != lrc_dst {
                let _ = fs::copy(&lrc_src, &lrc_dst);
            }
        }

        let meta = parse_fast_audio_metadata(&dest_path, true).unwrap_or_default();
        let stem = dest_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&fname_str)
            .to_string();
        let artists = meta
            .artists
            .clone()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| {
                meta.artist
                    .as_deref()
                    .map(split_artist_names)
                    .unwrap_or_default()
            });
        let artist_display = meta
            .artist
            .clone()
            .unwrap_or_else(|| if artists.is_empty() { "Unknown Artist".into() } else { artists.join(", ") });

        imported.push(json!({
            "id": dest_path.to_string_lossy(),
            "filePath": path_to_file_url(&dest_path),
            "title": meta.title.unwrap_or(stem),
            "artist": artist_display,
            "artists": if artists.is_empty() { vec![artist_display] } else { artists },
            "multiArtistVersion": 2,
            "album": meta.album.unwrap_or_else(|| "Unknown Album".into()),
            "duration": meta.duration,
            "format": meta.format,
            "bitrate": meta.bitrate,
            "sampleRate": meta.sample_rate,
            "bitDepth": meta.bits_per_sample,
            "lossless": meta.lossless,
            "coverArt": Value::Null,
            "isCloud": false,
        }));
    }

    Ok(json!({ "success": true, "tracks": imported }))
}

pub fn read_lyrics_for_audio(state: &AppState, audio_file_path: &str) -> Option<String> {
    if audio_file_path.trim().is_empty() || audio_file_path.starts_with("http") && !audio_file_path.contains("/local-audio?path=") {
        return None;
    }
    let raw_path = normalize_raw_local_path(audio_file_path);
    let cfg = state.config.get_config();
    if !state.security.is_allowed_local_path(&raw_path, false, &cfg) {
        return None;
    }

    let p = Path::new(&raw_path);
    for ext in ["lrc", "LRC"] {
        let lrc = p.with_extension(ext);
        if lrc.exists() {
            if let Ok(text) = fs::read_to_string(&lrc) {
                let clean = text.trim_start_matches('\u{FEFF}');
                if !clean.trim().is_empty() {
                    return Some(clean.to_string());
                }
            }
        }
    }

    if let Some(cached) = state.db.get_metadata(&raw_path) {
        if let Some(lyrics) = cached.data.get("lyrics").and_then(|v| v.as_str()) {
            if !lyrics.trim().is_empty() {
                return Some(lyrics.to_string());
            }
        }
    }

    if let Some(embedded) = parse_fast_audio_metadata(p, true).and_then(|m| m.lyrics) {
        if !embedded.trim().is_empty() {
            return Some(embedded);
        }
    }

    None
}

#[tauri::command]
pub fn music_read_lyrics(state: State<'_, Arc<AppState>>, file_path: String) -> Option<String> {
    read_lyrics_for_audio(&state, &file_path)
}

fn encode_audio_buffer_error(msg: &str) -> Response {
    let msg_bytes = msg.as_bytes();
    let mut buf = Vec::with_capacity(24 + msg_bytes.len());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&0u32.to_le_bytes());
    buf.extend_from_slice(&0.0f64.to_le_bytes());
    buf.extend_from_slice(msg_bytes);
    Response::new(buf)
}

#[tauri::command]
pub async fn music_read_audio_buffer(
    state: State<'_, Arc<AppState>>,
    file_path: String,
    start_time: Option<f64>,
    end_time: Option<f64>,
) -> Result<Response, String> {
    if file_path.is_empty() {
        return Ok(encode_audio_buffer_error("Đường dẫn rỗng"));
    }
    let raw_path = normalize_raw_local_path(&file_path);
    if raw_path.starts_with("http") {
        return Ok(encode_audio_buffer_error("Chỉ hỗ trợ file cục bộ"));
    }
    let cfg = state.config.get_config();
    if !state.security.is_allowed_local_path(&raw_path, false, &cfg) {
        return Ok(encode_audio_buffer_error("Access denied"));
    }

    let p = PathBuf::from(&raw_path);
    if !p.exists() {
        return Ok(encode_audio_buffer_error(&format!("Không tìm thấy file: {raw_path}")));
    }

    let file_len = fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
    let has_valid_seg = start_time.map(|v| v > 0.0).unwrap_or(false)
        || end_time.map(|v| v > 0.0).unwrap_or(false)
        || file_path.contains("#track-");
    const CUE_SEGMENT_THRESHOLD: u64 = 15 * 1024 * 1024;
    const MAX_FULL_READ: u64 = 150 * 1024 * 1024;
    let need_segment =
        (has_valid_seg && file_len > CUE_SEGMENT_THRESHOLD) || (!has_valid_seg && file_len > MAX_FULL_READ);

    if need_segment {
        let ffmpeg = state.paths.ffmpeg_path();
        let seg_start = start_time.filter(|v| *v > 0.0).unwrap_or(0.0);
        let seg_end = end_time.filter(|v| *v > seg_start).unwrap_or(0.0);
        let raw_clone = raw_path.clone();

        let output = tokio::task::spawn_blocking(move || {
            const SEG_CAP_SEC: f64 = 600.0;
            let mut args = vec!["-hide_banner".into(), "-loglevel".into(), "error".into()];
            if seg_start > 0.0 || seg_end > 0.0 {
                if seg_start > 0.0 {
                    args.push("-ss".into());
                    args.push(seg_start.to_string());
                }
                let seg_len = if seg_end > 0.0 {
                    (seg_end - seg_start).min(SEG_CAP_SEC)
                } else {
                    SEG_CAP_SEC
                };
                args.push("-t".into());
                args.push(seg_len.max(1.0).to_string());
            } else {
                args.push("-t".into());
                args.push("60".into());
            }
            if raw_clone.to_lowercase().ends_with(".bin") {
                args.extend(["-f".into(), "s16le".into(), "-ar".into(), "44100".into(), "-ac".into(), "2".into()]);
            }
            args.extend([
                "-i".into(),
                raw_clone,
                "-ar".into(),
                "44100".into(),
                "-ac".into(),
                "1".into(),
                "-f".into(),
                "wav".into(),
                "-".into(),
            ]);

            let mut cmd = Command::new(ffmpeg);
            cmd.args(&args);
            #[cfg(windows)]
            cmd.creation_flags(CREATE_NO_WINDOW);
            cmd.output()
        })
        .await;

        return Ok(match output {
            Ok(Ok(out)) if !out.stdout.is_empty() || out.status.success() => {
                let segmented = if seg_start > 0.0 || seg_end > 0.0 { 1u32 } else { 0u32 };
                let mut buf = Vec::with_capacity(24 + out.stdout.len());
                buf.extend_from_slice(&1u32.to_le_bytes());
                buf.extend_from_slice(&segmented.to_le_bytes());
                buf.extend_from_slice(&44100u32.to_le_bytes());
                buf.extend_from_slice(&16u32.to_le_bytes());
                buf.extend_from_slice(&seg_start.to_le_bytes());
                buf.extend_from_slice(&out.stdout);
                Response::new(buf)
            }
            _ => encode_audio_buffer_error("FFmpeg segment decode failed"),
        });
    }

    let meta = parse_fast_audio_metadata(&p, true).unwrap_or_default();
    let sample_rate = meta.sample_rate.unwrap_or(0);
    let bit_depth = meta.bits_per_sample.map(|b| b as u32).unwrap_or(0);
    Ok(match tokio::fs::read(&p).await {
        Ok(bytes) => {
            let mut buf = Vec::with_capacity(24 + bytes.len());
            buf.extend_from_slice(&1u32.to_le_bytes());
            buf.extend_from_slice(&0u32.to_le_bytes());
            buf.extend_from_slice(&sample_rate.to_le_bytes());
            buf.extend_from_slice(&bit_depth.to_le_bytes());
            buf.extend_from_slice(&0.0f64.to_le_bytes());
            buf.extend_from_slice(&bytes);
            Response::new(buf)
        }
        Err(e) => encode_audio_buffer_error(&e.to_string()),
    })
}

#[tauri::command]
pub async fn music_get_waveform_peaks(
    state: State<'_, Arc<AppState>>,
    file_path: String,
    num_peaks: Option<usize>,
    start_time: Option<f64>,
    end_time: Option<f64>,
) -> Result<Vec<f64>, String> {
    if file_path.trim().is_empty() {
        return Ok(Vec::new());
    }
    let raw_path = normalize_raw_local_path(&file_path);
    let p = PathBuf::from(&raw_path);
    if !p.exists() {
        return Ok(Vec::new());
    }
    let mtime = mtime_ms_of(&p);
    let cache_key = if start_time.is_some() || end_time.is_some() {
        format!(
            "{raw_path}#{}-{}",
            start_time.unwrap_or(0.0),
            end_time.unwrap_or(0.0)
        )
    } else {
        raw_path.clone()
    };

    if let Some(cached) = state.db.get_waveform_cache(&cache_key, Some(mtime)) {
        if !cached.is_empty() {
            return Ok(cached);
        }
    }

    let _guard = waveform_mutex().lock().await;
    if let Some(cached) = state.db.get_waveform_cache(&cache_key, Some(mtime)) {
        if !cached.is_empty() {
            return Ok(cached);
        }
    }

    let ffmpeg = state.paths.ffmpeg_path();
    let target_peaks = num_peaks.filter(|&n| n > 0).unwrap_or(180);
    let raw_clone = raw_path.clone();

    let peaks = tokio::task::spawn_blocking(move || {
        let mut args = vec!["-hide_banner".into(), "-loglevel".into(), "error".into()];
        if let Some(st) = start_time.filter(|v| *v > 0.0) {
            args.extend(["-ss".into(), st.to_string()]);
        }
        if let Some(et) = end_time.filter(|v| *v > 0.0) {
            if let Some(st) = start_time.filter(|v| *v > 0.0) {
                args.extend(["-t".into(), (et - st).max(0.1).to_string()]);
            } else {
                args.extend(["-to".into(), et.to_string()]);
            }
        }
        if raw_clone.to_lowercase().ends_with(".bin") {
            args.extend(["-f".into(), "s16le".into(), "-ar".into(), "44100".into(), "-ac".into(), "2".into()]);
        }
        args.extend([
            "-i".into(),
            raw_clone,
            "-vn".into(),
            "-ac".into(),
            "1".into(),
            "-ar".into(),
            "1000".into(),
            "-f".into(),
            "s16le".into(),
            "-".into(),
        ]);

        let mut cmd = Command::new(ffmpeg);
        cmd.args(&args);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        let Ok(out) = cmd.output() else {
            return Vec::new();
        };
        if !out.status.success() && out.stdout.is_empty() {
            return Vec::new();
        }
        let total_samples = out.stdout.len() / 2;
        if total_samples == 0 {
            return Vec::new();
        }
        let samples: Vec<i16> = out
            .stdout
            .as_chunks::<2>().0.iter()
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();
        let bucket_size = (total_samples / target_peaks).max(1);
        let mut raw_peaks = Vec::with_capacity(target_peaks);
        for i in 0..target_peaks {
            let start = i * bucket_size;
            let end = (start + bucket_size).min(total_samples);
            if start >= total_samples {
                raw_peaks.push(0.0f64);
                continue;
            }
            let mut sum_sq = 0.0f64;
            let mut max_amp = 0.0f64;
            for &s in &samples[start..end] {
                let v = (s as f64).abs();
                if v > max_amp {
                    max_amp = v;
                }
                sum_sq += v * v;
            }
            let rms = (sum_sq / (end - start) as f64).sqrt();
            raw_peaks.push(rms * 0.7 + max_amp * 0.3);
        }

        let max_peak = raw_peaks.iter().cloned().fold(1.0f64, f64::max);
        raw_peaks
            .into_iter()
            .map(|p| {
                let norm = (p / max_peak).clamp(0.08, 1.0);
                (norm * 1000.0).round() / 1000.0
            })
            .collect::<Vec<f64>>()
    })
    .await
    .unwrap_or_default();

    if !peaks.is_empty() {
        state.db.set_waveform_cache(&cache_key, mtime, &peaks);
    }
    Ok(peaks)
}

#[tauri::command]
pub async fn music_convert_audio_track(
    app: tauri::AppHandle,
    state: State<'_, Arc<AppState>>,
    track: Value,
    target_format: String,
) -> Result<Value, String> {
    let Some(file_path) = track.get("filePath").and_then(|v| v.as_str()) else {
        return Ok(json!({ "success": false, "error": "Source file path is required" }));
    };
    let raw_path = normalize_raw_local_path(file_path);
    let cfg = state.config.get_config();
    if !state.security.is_allowed_local_path(&raw_path, false, &cfg) {
        return Ok(json!({ "success": false, "error": "Access denied" }));
    }
    let src_path = PathBuf::from(&raw_path);
    if !src_path.exists() {
        return Ok(json!({ "success": false, "error": format!("Source audio file not found: {raw_path}") }));
    }

    let title = track
        .get("title")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| {
            src_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("track")
                .to_string()
        });
    let clean_title = sanitize_file_name(&title);
    let default_dir = src_path
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    let fmt_lower = target_format.to_lowercase();
    let default_name = format!("{clean_title}.{fmt_lower}");
    let filter_name = fmt_lower.to_uppercase();
    let fmt_clone = fmt_lower.clone();

    let app_clone = app.clone();
    let picked = tokio::task::spawn_blocking(move || {
        app_clone
            .dialog()
            .file()
            .set_title("Save Converted Audio File / Lưu tệp âm thanh chuyển đổi")
            .set_directory(default_dir)
            .set_file_name(&default_name)
            .add_filter(&filter_name, &[&fmt_clone])
            .blocking_save_file()
    })
    .await
    .map_err(|e| e.to_string())?;

    let Some(output_path) = picked.and_then(dialog_path_to_string) else {
        return Ok(json!({ "success": false, "canceled": true }));
    };

    let ffmpeg = state.paths.ffmpeg_path();
    let out_clone = output_path.clone();
    let res = tokio::task::spawn_blocking(move || {
        let mut args = vec!["-y".into(), "-hide_banner".into(), "-loglevel".into(), "error".into()];
        let start_time = track.get("startTime").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let end_time = track.get("endTime").and_then(|v| v.as_f64()).unwrap_or(0.0);
        if start_time > 0.0 {
            args.extend(["-ss".into(), start_time.to_string()]);
        }
        if end_time > start_time {
            args.extend(["-t".into(), (end_time - start_time).to_string()]);
        }
        if raw_path.to_lowercase().ends_with(".bin") {
            args.extend(["-f".into(), "s16le".into(), "-ar".into(), "44100".into(), "-ac".into(), "2".into()]);
        }
        args.extend(["-i".into(), raw_path]);
        match fmt_lower.as_str() {
            "mp3" => args.extend(["-c:a".into(), "libmp3lame".into(), "-b:a".into(), "320k".into()]),
            "flac" => args.extend(["-c:a".into(), "flac".into()]),
            _ => args.extend(["-c:a".into(), "pcm_s16le".into()]),
        }
        if let Some(t) = track.get("title").and_then(|v| v.as_str()).map(|s| s.trim()).filter(|s| !s.is_empty()) {
            args.extend(["-metadata".into(), format!("title={t}")]);
        }
        if let Some(a) = track.get("artist").and_then(|v| v.as_str()).map(|s| s.trim()).filter(|s| !s.is_empty()) {
            args.extend(["-metadata".into(), format!("artist={a}")]);
        }
        if let Some(al) = track.get("album").and_then(|v| v.as_str()).map(|s| s.trim()).filter(|s| !s.is_empty()) {
            args.extend(["-metadata".into(), format!("album={al}")]);
        }
        args.push(out_clone.clone());

        let mut cmd = Command::new(ffmpeg);
        cmd.args(&args);
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        let out = cmd.output().map_err(|e| e.to_string())?;
        if out.status.success() && Path::new(&out_clone).exists() {
            Ok(())
        } else {
            Err(format!(
                "FFmpeg exited with code {:?}: {}",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr)
            ))
        }
    })
    .await
    .map_err(|e| e.to_string())?;

    match res {
        Ok(()) => Ok(json!({ "success": true, "outputPath": output_path })),
        Err(e) => Ok(json!({ "success": false, "error": e })),
    }
}

#[tauri::command]
pub async fn music_select_image_file(
    app: tauri::AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<Option<String>, String> {
    let app_clone = app.clone();
    let picked = tokio::task::spawn_blocking(move || {
        app_clone
            .dialog()
            .file()
            .add_filter(
                "Images",
                &["jpg", "png", "jpeg", "webp", "jfif", "bmp", "gif", "avif", "svg"],
            )
            .blocking_pick_file()
    })
    .await
    .map_err(|e| e.to_string())?;

    let Some(path) = picked.and_then(dialog_path_to_string) else {
        return Ok(None);
    };
    state.security.register_allowed_dropped_file(&path);
    Ok(Some(path))
}

#[tauri::command]
pub fn music_show_in_folder(file_path: String) -> Value {
    let raw = normalize_raw_local_path(&file_path);
    let p = Path::new(&raw);
    if !p.exists() {
        return json!({ "success": false, "error": "Đường dẫn không tồn tại trên ổ đĩa" });
    }
    #[cfg(windows)]
    {
        let _ = Command::new("explorer.exe")
            .args(["/select,", &raw])
            .spawn();
    }
    json!({ "success": true })
}

#[tauri::command]
pub fn music_get_theme_colors_cache(
    state: State<'_, Arc<AppState>>,
    key: Option<String>,
) -> Value {
    if let Some(k) = key.filter(|s| !s.is_empty()) {
        return state
            .db
            .get_theme_color(&k)
            .map(|c| json!(c))
            .unwrap_or(Value::Null);
    }
    json!({})
}

#[tauri::command]
pub fn music_cache_theme_colors(
    state: State<'_, Arc<AppState>>,
    track_path: String,
    colors: ThemeColors,
) -> Value {
    if track_path.is_empty() {
        return json!({ "success": false });
    }
    let raw_path = normalize_raw_local_path(&track_path);
    state.db.set_theme_color(&raw_path, &colors);
    state.db.set_theme_color(&track_path, &colors);

    if let Some(mut existing) = state.db.get_metadata(&raw_path) {
        if let Some(obj) = existing.data.as_object_mut() {
            obj.insert("themeColors".into(), json!(colors));
        }
        state.db.set_metadata(&raw_path, existing.mtime, &existing.data);
    }
    json!({ "success": true })
}

fn dir_size_bytes(dir: &Path) -> u64 {
    WalkDir::new(dir)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .filter_map(|e| e.metadata().ok().map(|m| m.len()))
        .sum()
}

fn clear_dir_files(dir: &Path) {
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                let _ = fs::remove_dir_all(p);
            } else {
                let _ = fs::remove_file(p);
            }
        }
    }
}

#[tauri::command]
pub fn cache_get_stats(state: State<'_, Arc<AppState>>) -> Value {
    let counts = state.db.get_cache_counts();
    let mut db_bytes = 0u64;
    for f in ["library.db", "library.db-wal", "library.db-shm"] {
        if let Ok(m) = fs::metadata(state.paths.data_folder.join(f)) {
            db_bytes += m.len();
        }
    }
    let image_cache_bytes = dir_size_bytes(&state.paths.image_cache_dir);
    let mut thumbnails_bytes = 0u64;
    for root in get_configured_library_paths(&state) {
        let t = Path::new(&root).join(".thumbnails");
        if t.exists() {
            thumbnails_bytes += dir_size_bytes(&t);
        }
    }
    json!({
        "success": true,
        "counts": counts,
        "dbBytes": db_bytes,
        "imageCacheBytes": image_cache_bytes,
        "thumbnailsBytes": thumbnails_bytes,
    })
}

#[tauri::command]
pub fn cache_clear(state: State<'_, Arc<AppState>>, targets: Vec<String>) -> Value {
    if targets.iter().any(|t| t == "ram") {
        state.covers.clear_covers();
        state.covers.clear_stream_urls();
        trim_native_memory();
    }
    if targets.iter().any(|t| t == "images") {
        state.covers.clear_covers();
        state.covers.clear_stream_urls();
        clear_dir_files(&state.paths.image_cache_dir);
        for root in get_configured_library_paths(&state) {
            let t = Path::new(&root).join(".thumbnails");
            if t.exists() {
                clear_dir_files(&t);
            }
        }
    }
    if targets.iter().any(|t| t == "waveform") {
        state.db.clear_cache_table("waveform_cache");
    }
    if targets.iter().any(|t| t == "lyrics") {
        state.db.clear_cache_table("online_lyrics_cache");
    }
    if targets.iter().any(|t| t == "theme") {
        state.db.clear_cache_table("theme_colors");
    }
    if targets.iter().any(|t| t == "metadata") {
        state.db.clear_cache_table("metadata_cache");
    }
    state.db.checkpoint("TRUNCATE");
    json!({ "success": true })
}

#[tauri::command]
pub fn app_clear_memory_cache(state: State<'_, Arc<AppState>>) -> Value {
    state.covers.clear_covers();
    trim_native_memory();
    json!({ "success": true })
}

#[tauri::command]
pub fn music_force_gc() -> Value {
    trim_native_memory();
    json!({ "success": true })
}

#[tauri::command]
pub fn metrics_append_renderer(state: State<'_, Arc<AppState>>, payload: Value) -> Value {
    if std::env::var("MEIS_MEM_TRACE").as_deref() == Ok("1") {
        let log_path = state.paths.data_folder.join("mem-trace.jsonl");
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(log_path) {
            let line = json!({ "ts": now_ms(), "renderer": payload });
            let _ = writeln!(file, "{line}");
        }
    }
    json!({ "success": true })
}

#[tauri::command]
pub fn metrics_log_now(state: State<'_, Arc<AppState>>, reason: Option<String>) -> Value {
    if std::env::var("MEIS_MEM_TRACE").as_deref() == Ok("1") {
        let log_path = state.paths.data_folder.join("mem-trace.jsonl");
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(log_path) {
            let line = json!({
                "ts": now_ms(),
                "reason": reason.unwrap_or_else(|| "manual".into()),
                "covers": state.covers.counts(),
            });
            let _ = writeln!(file, "{line}");
        }
    }
    json!({ "success": true })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_pre_aggregated_vietnamese_alphabet() {
        let tracks = vec![
            json!({
                "id": "t1",
                "title": "Em",
                "artist": "Đen Vâu",
                "artists": ["Đen Vâu"],
                "album": "Show",
                "genre": "Rap, Hip-Hop",
                "year": 2021,
                "coverArt": "c1"
            }),
            json!({
                "id": "t2",
                "title": "X",
                "artist": "Ánh",
                "artists": ["Ánh"],
                "album": "A1",
                "genre": "Pop",
                "year": 2020,
                "coverArt": null
            }),
        ];
        let agg = build_pre_aggregated_data(&tracks);
        let groups = agg["alphabetGroups"].as_array().unwrap();
        let letters: Vec<&str> = groups
            .iter()
            .map(|g| g["letter"].as_str().unwrap())
            .collect();
        assert!(letters.contains(&"D"));
        assert!(letters.contains(&"A"));
        assert_eq!(agg["genresList"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn test_extract_theme_colors_fallback() {
        let tc = extract_theme_colors_from_bytes(b"not an image");
        assert_eq!(tc.primary60, "rgb(24, 24, 27)");
        assert_eq!(tc.accent10, "rgb(16, 185, 129)");
    }
}
