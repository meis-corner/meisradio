use crate::db::sqlite_storage::{now_ms, AdvancedListeningStats, PlayEventInput};
use crate::library::fast_parser::fast_extract_cover;
use crate::library::scanner::{normalize_raw_local_path, path_to_file_url};
use crate::security::{sanitize_directory_name, SUPPORTED_AUDIO_EXTS};
use crate::server::cover_service::resize_image_to_jpeg;
use crate::state::AppState;
use md5::{Digest, Md5};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use tauri::State;
use tauri_plugin_dialog::{DialogExt, FilePath};
use walkdir::WalkDir;

fn hex_md5(input: &str) -> String {
    let mut hasher = Md5::new();
    hasher.update(input.as_bytes());
    format!("{:x}", hasher.finalize())
}

fn is_valid_playlist_name(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return false;
    }
    !trimmed.contains('/') && !trimmed.contains('\\') && !trimmed.contains("..")
}

fn get_valid_library_roots(state: &AppState) -> Vec<String> {
    let cfg = state.config.get_config();
    let mut paths: Vec<String> = Vec::new();
    if let Some(arr) = cfg.get("libraryPaths").and_then(|v| v.as_array()) {
        for p in arr {
            if let Some(s) = p.as_str() {
                let t = s.trim();
                if !t.is_empty() && !paths.iter().any(|x| x == t) {
                    paths.push(t.to_string());
                }
            }
        }
    }
    if let Some(single) = cfg.get("libraryPath").and_then(|v| v.as_str()) {
        let t = single.trim();
        if !t.is_empty() && !paths.iter().any(|x| x == t) {
            paths.push(t.to_string());
        }
    }
    paths.into_iter().filter(|p| Path::new(p).exists()).collect()
}

fn find_existing_playlist_folder(state: &AppState, playlist_name: &str) -> Option<(PathBuf, PathBuf)> {
    if !is_valid_playlist_name(playlist_name) {
        return None;
    }
    let safe_name = sanitize_directory_name(playlist_name);
    if safe_name.is_empty() || safe_name == "Untitled" || !is_valid_playlist_name(&safe_name) {
        return None;
    }
    for root in get_valid_library_roots(state) {
        let root_path = PathBuf::from(&root);
        let mut candidates = vec![safe_name.clone()];
        let trimmed = playlist_name.trim().to_string();
        if trimmed != safe_name {
            candidates.push(trimmed);
        }
        for cand in candidates {
            let target = root_path.join(&cand);
            if target.starts_with(&root_path) && target.is_dir() {
                return Some((target, root_path));
            }
        }
    }
    None
}

fn clean_old_playlist_thumbs(cache_dir: &Path, prefix: &str) {
    if let Ok(entries) = fs::read_dir(cache_dir) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                if name.starts_with(prefix) {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }
}

fn trash_or_remove_file(path: &Path) {
    if !path.exists() {
        return;
    }
    if trash::delete(path).is_err() {
        let _ = fs::remove_file(path);
    }
}

fn trash_or_remove_dir(path: &Path) {
    if !path.exists() {
        return;
    }
    if trash::delete(path).is_err() {
        let _ = fs::remove_dir_all(path);
    }
}

pub fn cue_references_audio(cue_file: &Path, audio_file: &Path) -> bool {
    let Ok(bytes) = fs::read(cue_file) else {
        return true;
    };
    let text = crate::library::cue_parser::decode_cue_bytes(&bytes);
    let audio_norm = audio_file.to_string_lossy().replace('\\', "/").to_lowercase();
    let cue_dir = cue_file.parent().unwrap_or_else(|| Path::new("."));

    for line in text.lines() {
        let trimmed = line.trim();
        if !trimmed.to_ascii_uppercase().starts_with("FILE ") {
            continue;
        }
        let rest = trimmed[5..].trim();
        let target = if let Some(stripped) = rest.strip_prefix('"') {
            if let Some(end) = stripped.find('"') {
                stripped[..end].to_string()
            } else {
                continue;
            }
        } else {
            rest.split_whitespace().next().unwrap_or("").to_string()
        };
        if target.is_empty() {
            continue;
        }
        let target_path = if Path::new(&target).is_absolute() {
            PathBuf::from(&target)
        } else {
            cue_dir.join(&target)
        };
        let norm = target_path.to_string_lossy().replace('\\', "/").to_lowercase();
        if norm == audio_norm {
            return true;
        }
    }
    false
}

fn dialog_path_to_string(fp: FilePath) -> Option<String> {
    fp.into_path().ok().map(|p| p.to_string_lossy().into_owned())
}

// ==========================================
// USER PLAYLISTS
// ==========================================

#[tauri::command]
pub fn music_get_user_playlists(state: State<'_, std::sync::Arc<AppState>>) -> Vec<Value> {
    state.db.get_user_playlists()
}

#[tauri::command]
pub fn music_save_user_playlist(
    state: State<'_, std::sync::Arc<AppState>>,
    playlist: Value,
) -> Value {
    state.db.save_user_playlist(&playlist);
    json!({ "success": true })
}

#[tauri::command]
pub fn music_create_user_playlist(
    state: State<'_, std::sync::Arc<AppState>>,
    name: String,
    description: Option<String>,
    thumbnail: Option<String>,
) -> Value {
    if name.trim().is_empty() {
        return json!({ "success": false, "error": "Tên playlist không được để trống" });
    }
    let now = now_ms();
    let id = format!("pl_{now}_{}", rand::random::<u32>());
    let new_pl = json!({
        "id": id,
        "name": name.trim(),
        "description": description.unwrap_or_default().trim(),
        "thumbnail": thumbnail,
        "trackIds": [],
        "createdAt": now,
        "updatedAt": now,
    });
    state.db.save_user_playlist(&new_pl);
    let playlists = state.db.get_user_playlists();
    json!({ "success": true, "playlist": new_pl, "playlists": playlists })
}

#[tauri::command]
pub fn music_delete_user_playlist(
    state: State<'_, std::sync::Arc<AppState>>,
    playlist_id: String,
) -> Value {
    let playlists = state.db.get_user_playlists();
    if !playlists
        .iter()
        .any(|p| p.get("id").and_then(|v| v.as_str()) == Some(playlist_id.as_str()))
    {
        return json!({ "success": false, "error": "Không tìm thấy playlist" });
    }
    state.db.delete_user_playlist(&playlist_id);
    let updated = state.db.get_user_playlists();
    json!({ "success": true, "playlists": updated })
}

#[tauri::command]
pub fn music_rename_user_playlist(
    state: State<'_, std::sync::Arc<AppState>>,
    playlist_id: String,
    new_name: String,
) -> Value {
    if new_name.trim().is_empty() {
        return json!({ "success": false, "error": "Tên playlist mới không hợp lệ" });
    }
    let mut playlists = state.db.get_user_playlists();
    let Some(target) = playlists
        .iter_mut()
        .find(|p| p.get("id").and_then(|v| v.as_str()) == Some(playlist_id.as_str()))
    else {
        return json!({ "success": false, "error": "Không tìm thấy playlist" });
    };
    if let Some(obj) = target.as_object_mut() {
        obj.insert("name".into(), Value::String(new_name.trim().to_string()));
        obj.insert("updatedAt".into(), json!(now_ms()));
    }
    let cloned = target.clone();
    state.db.save_user_playlist(&cloned);
    json!({ "success": true, "playlist": cloned, "playlists": playlists })
}

#[tauri::command]
pub fn music_update_user_playlist(
    state: State<'_, std::sync::Arc<AppState>>,
    playlist_id: String,
    updates: Value,
) -> Value {
    let mut playlists = state.db.get_user_playlists();
    let Some(target) = playlists
        .iter_mut()
        .find(|p| p.get("id").and_then(|v| v.as_str()) == Some(playlist_id.as_str()))
    else {
        return json!({ "success": false, "error": "Không tìm thấy playlist" });
    };

    if let Some(obj) = target.as_object_mut() {
        if let Some(name) = updates.get("name").and_then(|v| v.as_str()) {
            if !name.trim().is_empty() {
                obj.insert("name".into(), Value::String(name.trim().to_string()));
            }
        }
        if let Some(desc) = updates.get("description").and_then(|v| v.as_str()) {
            obj.insert("description".into(), Value::String(desc.trim().to_string()));
        }
        if let Some(custom_path) = updates.get("customImagePath").and_then(|v| v.as_str()) {
            state.security.register_allowed_dropped_file(custom_path);
            let hash = hex_md5(&format!("user_pl_{playlist_id}"));
            let prefix = format!("upl_{hash}");
            clean_old_playlist_thumbs(&state.paths.image_cache_dir, &prefix);
            let thumb_path = state
                .paths
                .image_cache_dir
                .join(format!("upl_{hash}_{}.jpg", now_ms()));

            let thumb_url = if let Ok(raw_bytes) = fs::read(custom_path) {
                if let Some(resized) = resize_image_to_jpeg(&raw_bytes, 300, 85) {
                    if fs::write(&thumb_path, resized).is_ok() {
                        format!("{}?t={}", path_to_file_url(&thumb_path), now_ms())
                    } else {
                        format!("{}?t={}", path_to_file_url(Path::new(custom_path)), now_ms())
                    }
                } else {
                    format!("{}?t={}", path_to_file_url(Path::new(custom_path)), now_ms())
                }
            } else {
                format!("{}?t={}", path_to_file_url(Path::new(custom_path)), now_ms())
            };
            obj.insert("thumbnail".into(), Value::String(thumb_url.clone()));
            obj.insert("coverArt".into(), Value::String(thumb_url));
        } else if updates.get("thumbnail").is_some() {
            let thumb = updates.get("thumbnail").cloned().unwrap_or(Value::Null);
            obj.insert("thumbnail".into(), thumb.clone());
            obj.insert("coverArt".into(), thumb);
            if updates.get("thumbnail").map(|v| v.is_null()).unwrap_or(false) {
                let hash = hex_md5(&format!("user_pl_{playlist_id}"));
                clean_old_playlist_thumbs(&state.paths.image_cache_dir, &format!("upl_{hash}"));
            }
        }
        obj.insert("updatedAt".into(), json!(now_ms()));
    }
    let cloned = target.clone();
    state.db.save_user_playlist(&cloned);
    json!({ "success": true, "playlist": cloned, "playlists": playlists })
}

#[tauri::command]
pub async fn music_pick_image(
    app: tauri::AppHandle,
    state: State<'_, std::sync::Arc<AppState>>,
) -> Result<Value, String> {
    let app_clone = app.clone();
    let picked = tokio::task::spawn_blocking(move || {
        app_clone
            .dialog()
            .file()
            .add_filter("Images", &["jpg", "png", "jpeg", "webp"])
            .blocking_pick_file()
    })
    .await
    .map_err(|e| e.to_string())?;

    let Some(fp) = picked.and_then(dialog_path_to_string) else {
        return Ok(json!({ "success": false, "canceled": true }));
    };

    state.security.register_allowed_dropped_file(&fp);
    let preview_url = path_to_file_url(Path::new(&fp));
    let data_url = if let Ok(bytes) = fs::read(&fp) {
        if let Some(jpeg) = resize_image_to_jpeg(&bytes, 300, 85) {
            use base64::Engine;
            format!(
                "data:image/jpeg;base64,{}",
                base64::engine::general_purpose::STANDARD.encode(jpeg)
            )
        } else {
            preview_url.clone()
        }
    } else {
        preview_url.clone()
    };

    Ok(json!({
        "success": true,
        "filePath": fp,
        "dataUrl": data_url,
        "previewUrl": preview_url
    }))
}

#[tauri::command]
pub async fn music_set_user_playlist_thumbnail(
    app: tauri::AppHandle,
    state: State<'_, std::sync::Arc<AppState>>,
    playlist_id: String,
    custom_path: Option<String>,
) -> Result<Value, String> {
    let image_path = match custom_path {
        Some(p) if !p.trim().is_empty() => p,
        _ => {
            let app_clone = app.clone();
            let picked = tokio::task::spawn_blocking(move || {
                app_clone
                    .dialog()
                    .file()
                    .add_filter("Images", &["jpg", "png", "jpeg", "webp"])
                    .blocking_pick_file()
            })
            .await
            .map_err(|e| e.to_string())?;
            match picked.and_then(dialog_path_to_string) {
                Some(p) => p,
                None => return Ok(json!({ "success": false })),
            }
        }
    };

    let mut playlists = state.db.get_user_playlists();
    let Some(target) = playlists
        .iter_mut()
        .find(|p| p.get("id").and_then(|v| v.as_str()) == Some(playlist_id.as_str()))
    else {
        return Ok(json!({ "success": false, "error": "Không tìm thấy playlist" }));
    };

    state.security.register_allowed_dropped_file(&image_path);
    let hash = hex_md5(&format!("user_pl_{playlist_id}"));
    clean_old_playlist_thumbs(&state.paths.image_cache_dir, &format!("upl_{hash}"));
    let thumb_path = state
        .paths
        .image_cache_dir
        .join(format!("upl_{hash}_{}.jpg", now_ms()));

    let thumb_url = if let Ok(bytes) = fs::read(&image_path) {
        if let Some(jpeg) = resize_image_to_jpeg(&bytes, 300, 85) {
            if fs::write(&thumb_path, jpeg).is_ok() {
                format!("{}?t={}", path_to_file_url(&thumb_path), now_ms())
            } else {
                format!("{}?t={}", path_to_file_url(Path::new(&image_path)), now_ms())
            }
        } else {
            format!("{}?t={}", path_to_file_url(Path::new(&image_path)), now_ms())
        }
    } else {
        format!("{}?t={}", path_to_file_url(Path::new(&image_path)), now_ms())
    };

    if let Some(obj) = target.as_object_mut() {
        obj.insert("thumbnail".into(), Value::String(thumb_url.clone()));
        obj.insert("coverArt".into(), Value::String(thumb_url.clone()));
        obj.insert("updatedAt".into(), json!(now_ms()));
    }
    let cloned = target.clone();
    state.db.save_user_playlist(&cloned);
    Ok(json!({
        "success": true,
        "thumbnail": thumb_url,
        "playlists": playlists,
        "playlist": cloned
    }))
}

#[tauri::command]
pub fn music_add_tracks_to_user_playlist(
    state: State<'_, std::sync::Arc<AppState>>,
    playlist_id: String,
    track_paths: Vec<String>,
) -> Value {
    if track_paths.is_empty() {
        return json!({ "success": true, "playlists": state.db.get_user_playlists() });
    }
    let mut playlists = state.db.get_user_playlists();
    let Some(target) = playlists
        .iter_mut()
        .find(|p| p.get("id").and_then(|v| v.as_str()) == Some(playlist_id.as_str()))
    else {
        return json!({ "success": false, "error": "Không tìm thấy playlist" });
    };

    let existing: Vec<String> = target
        .get("trackIds")
        .or_else(|| target.get("tracks"))
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default();

    let mut existing_norm: HashSet<String> = existing
        .iter()
        .map(|s| s.replace('\\', "/").to_lowercase())
        .collect();
    let mut new_ids = existing;
    for tp in track_paths {
        if tp.is_empty() {
            continue;
        }
        let norm = tp.replace('\\', "/").to_lowercase();
        if existing_norm.insert(norm) {
            new_ids.push(tp);
        }
    }

    if let Some(obj) = target.as_object_mut() {
        obj.insert("trackIds".into(), json!(new_ids));
        obj.insert("tracks".into(), json!(new_ids));
        obj.insert("updatedAt".into(), json!(now_ms()));
    }
    let cloned = target.clone();
    state.db.save_user_playlist(&cloned);
    json!({ "success": true, "playlist": cloned, "playlists": playlists })
}

#[tauri::command]
pub fn music_remove_track_from_user_playlist(
    state: State<'_, std::sync::Arc<AppState>>,
    playlist_id: String,
    track_path: String,
) -> Value {
    let mut playlists = state.db.get_user_playlists();
    let Some(target) = playlists
        .iter_mut()
        .find(|p| p.get("id").and_then(|v| v.as_str()) == Some(playlist_id.as_str()))
    else {
        return json!({ "success": false, "error": "Không tìm thấy playlist" });
    };

    let norm_target = track_path.replace('\\', "/").to_lowercase();
    let current_ids: Vec<String> = target
        .get("trackIds")
        .or_else(|| target.get("tracks"))
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default();

    let updated_ids: Vec<String> = current_ids
        .into_iter()
        .filter(|id| id != &track_path && id.replace('\\', "/").to_lowercase() != norm_target)
        .collect();

    if let Some(obj) = target.as_object_mut() {
        obj.insert("trackIds".into(), json!(updated_ids));
        obj.insert("tracks".into(), json!(updated_ids));
        obj.insert("updatedAt".into(), json!(now_ms()));
    }
    let cloned = target.clone();
    state.db.save_user_playlist(&cloned);
    json!({ "success": true, "playlist": cloned, "playlists": playlists })
}

#[tauri::command]
pub fn music_reorder_user_playlist_tracks(
    state: State<'_, std::sync::Arc<AppState>>,
    playlist_id: String,
    track_ids: Vec<String>,
) -> Value {
    let mut playlists = state.db.get_user_playlists();
    let Some(target) = playlists
        .iter_mut()
        .find(|p| p.get("id").and_then(|v| v.as_str()) == Some(playlist_id.as_str()))
    else {
        return json!({ "success": false, "error": "Không tìm thấy playlist" });
    };

    if let Some(obj) = target.as_object_mut() {
        obj.insert("trackIds".into(), json!(track_ids));
        obj.insert("tracks".into(), json!(track_ids));
        obj.insert("updatedAt".into(), json!(now_ms()));
    }
    let cloned = target.clone();
    state.db.save_user_playlist(&cloned);
    json!({ "success": true, "playlist": cloned, "playlists": playlists })
}

// ==========================================
// FOLDER PLAYLISTS
// ==========================================

#[tauri::command]
pub fn music_create_playlist(
    state: State<'_, std::sync::Arc<AppState>>,
    playlist_name: String,
) -> Value {
    if !is_valid_playlist_name(&playlist_name) {
        return json!({ "success": false, "error": "Tên playlist không hợp lệ!" });
    }
    let safe_name = sanitize_directory_name(&playlist_name);
    if safe_name.is_empty() || safe_name == "Untitled" || !is_valid_playlist_name(&safe_name) {
        return json!({ "success": false, "error": "Tên playlist không hợp lệ!" });
    }
    if find_existing_playlist_folder(&state, &playlist_name).is_some() {
        return json!({ "success": false, "error": "Playlist đã tồn tại!" });
    }
    let roots = get_valid_library_roots(&state);
    let Some(root) = roots.first() else {
        return json!({ "success": false, "error": "Chưa cấu hình thư mục thư viện!" });
    };
    let root_path = PathBuf::from(root);
    let dir_path = root_path.join(&safe_name);
    if !dir_path.starts_with(&root_path) {
        return json!({ "success": false, "error": "Đường dẫn playlist không hợp lệ!" });
    }
    if dir_path.exists() {
        return json!({ "success": false, "error": "Playlist đã tồn tại!" });
    }
    match fs::create_dir_all(&dir_path) {
        Ok(()) => json!({ "success": true }),
        Err(e) => json!({ "success": false, "error": e.to_string() }),
    }
}

#[tauri::command]
pub fn music_add_track_to_playlist(
    state: State<'_, std::sync::Arc<AppState>>,
    playlist_name: String,
    track_path: Value,
) -> Value {
    if !is_valid_playlist_name(&playlist_name) {
        return json!({ "success": false, "error": "Tên playlist không hợp lệ!" });
    }

    let (paths, is_batch): (Vec<String>, bool) = match track_path {
        Value::Array(arr) => (
            arr.into_iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect(),
            true,
        ),
        Value::String(s) => (vec![s], false),
        _ => return json!({ "success": true }),
    };

    if paths.is_empty() {
        return json!({ "success": true });
    }

    let playlist_dir = if let Some((folder, _)) = find_existing_playlist_folder(&state, &playlist_name) {
        folder
    } else {
        let roots = get_valid_library_roots(&state);
        let Some(root) = roots.first() else {
            return json!({ "success": false, "error": "Chưa cấu hình thư viện!" });
        };
        let safe_name = sanitize_directory_name(&playlist_name);
        if safe_name.is_empty() || safe_name == "Untitled" || !is_valid_playlist_name(&safe_name) {
            return json!({ "success": false, "error": "Tên playlist không hợp lệ!" });
        }
        let root_path = PathBuf::from(root);
        let dir = root_path.join(&safe_name);
        if !dir.starts_with(&root_path) {
            return json!({ "success": false, "error": "Đường dẫn không hợp lệ!" });
        }
        let _ = fs::create_dir_all(&dir);
        dir
    };

    let mut last_note: Option<String> = None;
    let mut handled_count = 0usize;

    for tp in paths {
        if tp.is_empty() {
            continue;
        }
        let raw_path = normalize_raw_local_path(&tp);
        let src = Path::new(&raw_path);
        if !src.exists() {
            if !is_batch {
                return json!({ "success": false, "error": "File nguồn không tồn tại!" });
            }
            continue;
        }
        let Some(file_name) = src.file_name() else {
            continue;
        };
        let dest = playlist_dir.join(file_name);
        if dest.exists() {
            last_note = Some("Bài hát đã có trong playlist này rồi!".into());
            handled_count += 1;
            continue;
        }
        if fs::hard_link(src, &dest).or_else(|_| fs::copy(src, &dest).map(|_| ())).is_ok() {
            handled_count += 1;
            let lrc_src = src.with_extension("lrc");
            let lrc_dst = dest.with_extension("lrc");
            if lrc_src.exists() && !lrc_dst.exists() {
                let _ = fs::hard_link(&lrc_src, &lrc_dst).or_else(|_| fs::copy(&lrc_src, &lrc_dst).map(|_| ()));
            }
        } else if !is_batch {
            return json!({ "success": false, "error": "Không thể sao chép file vào playlist" });
        }
    }

    json!({
        "success": handled_count > 0 || is_batch,
        "note": last_note,
    })
}

#[tauri::command]
pub fn music_rename_playlist(
    state: State<'_, std::sync::Arc<AppState>>,
    old_name: String,
    new_name: String,
) -> Value {
    if !is_valid_playlist_name(&old_name) || !is_valid_playlist_name(&new_name) {
        return json!({ "success": false, "error": "Tên playlist không hợp lệ!" });
    }
    let safe_new = sanitize_directory_name(&new_name);
    if safe_new.is_empty() || safe_new == "Untitled" || !is_valid_playlist_name(&safe_new) {
        return json!({ "success": false, "error": "Tên playlist không hợp lệ!" });
    }
    let Some((old_dir, root_path)) = find_existing_playlist_folder(&state, &old_name) else {
        return json!({ "success": false, "error": "Không tìm thấy playlist cần đổi tên!" });
    };
    let new_dir = root_path.join(&safe_new);
    if !old_dir.starts_with(&root_path) || !new_dir.starts_with(&root_path) {
        return json!({ "success": false, "error": "Đường dẫn không hợp lệ!" });
    }

    if old_dir != new_dir {
        let same_ci = old_dir
            .to_string_lossy()
            .eq_ignore_ascii_case(&new_dir.to_string_lossy());
        if new_dir.exists() && !same_ci {
            return json!({ "success": false, "error": "Playlist với tên mới đã tồn tại!" });
        }
        if let Err(e) = fs::rename(&old_dir, &new_dir) {
            return json!({ "success": false, "error": e.to_string() });
        }
    }

    for ext in ["jpg", "png", "jpeg", "webp"] {
        let old_img = new_dir.join(format!("{old_name}.{ext}"));
        if old_img.exists() {
            let _ = fs::rename(&old_img, new_dir.join(format!("{safe_new}.{ext}")));
        }
    }
    json!({ "success": true })
}

#[tauri::command]
pub async fn music_set_playlist_thumbnail(
    app: tauri::AppHandle,
    state: State<'_, std::sync::Arc<AppState>>,
    playlist_name: String,
) -> Result<Value, String> {
    let Some((playlist_path, root_path)) = find_existing_playlist_folder(&state, &playlist_name) else {
        return Ok(json!({ "success": false, "error": "Không tìm thấy thư mục Playlist!" }));
    };
    if !playlist_path.starts_with(&root_path) {
        return Ok(json!({ "success": false, "error": "Đường dẫn không hợp lệ!" }));
    }

    let app_clone = app.clone();
    let picked = tokio::task::spawn_blocking(move || {
        app_clone
            .dialog()
            .file()
            .add_filter("Images", &["jpg", "png", "jpeg", "webp"])
            .blocking_pick_file()
    })
    .await
    .map_err(|e| e.to_string())?;

    let Some(source_str) = picked.and_then(dialog_path_to_string) else {
        return Ok(json!({ "success": false }));
    };

    let source_path = Path::new(&source_str);
    let ext = source_path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_lowercase())
        .unwrap_or_else(|| "jpg".into());
    let base_name = playlist_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&playlist_name);

    for e in ["jpg", "png", "jpeg", "webp"] {
        let old = playlist_path.join(format!("{base_name}.{e}"));
        if old.exists() {
            let _ = fs::remove_file(old);
        }
    }

    let hash = hex_md5(&format!("playlist_{}", playlist_path.to_string_lossy()));
    let thumb_path = state.paths.image_cache_dir.join(format!("pl_{hash}.jpg"));
    if let Ok(bytes) = fs::read(source_path) {
        if let Some(jpeg) = resize_image_to_jpeg(&bytes, 200, 80) {
            let _ = fs::write(&thumb_path, jpeg);
        }
    }

    let dest_path = playlist_path.join(format!("{base_name}.{ext}"));
    match fs::copy(source_path, &dest_path) {
        Ok(_) => Ok(json!({ "success": true })),
        Err(e) => Ok(json!({ "success": false, "error": e.to_string() })),
    }
}

#[tauri::command]
pub fn music_delete_playlist(
    state: State<'_, std::sync::Arc<AppState>>,
    playlist_name: String,
) -> Value {
    if !is_valid_playlist_name(&playlist_name) {
        return json!({ "success": false, "error": "Tên playlist không hợp lệ!" });
    }
    let safe_name = sanitize_directory_name(&playlist_name);
    if safe_name.is_empty() || safe_name == "Untitled" || !is_valid_playlist_name(&safe_name) {
        return json!({ "success": false, "error": "Tên playlist không hợp lệ!" });
    }

    let mut deleted = false;
    for root in get_valid_library_roots(&state) {
        let root_path = PathBuf::from(&root);
        let mut candidates = vec![safe_name.clone()];
        let trimmed = playlist_name.trim().to_string();
        if trimmed != safe_name {
            candidates.push(trimmed);
        }
        for cand in candidates {
            let folder = root_path.join(&cand);
            if !folder.starts_with(&root_path) || !folder.exists() {
                continue;
            }
            trash_or_remove_dir(&folder);
            deleted = true;
            state
                .db
                .remove_tracks_by_directory_prefix(&folder.to_string_lossy());
        }
    }

    if !deleted {
        return json!({ "success": false, "error": "Không tìm thấy thư mục Playlist" });
    }
    json!({ "success": true })
}

#[tauri::command]
pub fn music_extract_playlist_thumbnail(
    state: State<'_, std::sync::Arc<AppState>>,
    playlist_name: String,
) -> Value {
    let Some((playlist_path, root_path)) = find_existing_playlist_folder(&state, &playlist_name) else {
        return json!({ "success": false, "error": "Không tìm thấy thư mục Playlist!" });
    };
    if !playlist_path.starts_with(&root_path) {
        return json!({ "success": false, "error": "Đường dẫn không hợp lệ!" });
    }

    let first_audio = WalkDir::new(&playlist_path)
        .follow_links(false)
        .into_iter()
        .filter_map(|e| e.ok())
        .find(|e| {
            e.file_type().is_file()
                && e.path()
                    .extension()
                    .and_then(|s| s.to_str())
                    .map(|ext| SUPPORTED_AUDIO_EXTS.contains(&format!(".{}", ext.to_lowercase()).as_str()))
                    .unwrap_or(false)
        });

    let Some(first_entry) = first_audio else {
        return json!({ "success": false, "error": "Playlist đang trống, không có bài hát nào!" });
    };

    if let Some(cover) = fast_extract_cover(first_entry.path()) {
        if !cover.data.is_empty() {
            let ext = cover.format.split('/').nth(1).unwrap_or("jpg");
            let base = playlist_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&playlist_name);
            for e in ["jpg", "png", "jpeg", "webp"] {
                let old = playlist_path.join(format!("{base}.{e}"));
                if old.exists() {
                    let _ = fs::remove_file(old);
                }
            }
            let dest = playlist_path.join(format!("{base}.{ext}"));
            if fs::write(dest, cover.data).is_ok() {
                return json!({ "success": true });
            }
        }
    }
    json!({ "success": false, "error": "Bài hát đầu tiên trong thư mục không có thẻ ảnh bìa!" })
}

#[tauri::command]
pub fn music_auto_generate_playlists(state: State<'_, std::sync::Arc<AppState>>) -> Value {
    let cfg = state.config.get_config();
    let Some(root_str) = cfg.get("libraryPath").and_then(|v| v.as_str()) else {
        return json!({ "success": false, "error": "Chưa cấu hình thư mục thư viện!" });
    };
    let root_path = Path::new(root_str);
    if !root_path.exists() {
        return json!({ "success": false, "error": "Chưa cấu hình thư mục thư viện!" });
    }

    let Ok(entries) = fs::read_dir(root_path) else {
        return json!({ "success": false, "error": "Không thể đọc thư mục thư viện" });
    };

    let mut moved_count = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_audio = path
            .extension()
            .and_then(|s| s.to_str())
            .map(|e| SUPPORTED_AUDIO_EXTS.contains(&format!(".{}", e.to_lowercase()).as_str()))
            .unwrap_or(false);
        if !is_audio {
            continue;
        }

        let meta = crate::library::fast_parser::parse_fast_audio_metadata(&path, true)
            .unwrap_or_default();
        let Some(album_name) = meta.album.as_deref().map(|s| s.trim()).filter(|s| !s.is_empty()) else {
            continue;
        };

        let mut safe_album = sanitize_directory_name(album_name);
        if safe_album.is_empty() {
            safe_album = "Unknown Album".into();
        }
        let album_dir = root_path.join(&safe_album);
        let _ = fs::create_dir_all(&album_dir);

        let has_cover = [".jpg", ".jpeg", ".png", ".webp"]
            .iter()
            .any(|ext| album_dir.join(format!("{safe_album}{ext}")).exists());
        if !has_cover {
            if let Some(cover) = fast_extract_cover(&path) {
                let img_ext = cover.format.split('/').nth(1).unwrap_or("jpg");
                let _ = fs::write(album_dir.join(format!("{safe_album}.{img_ext}")), cover.data);
            }
        }

        if let Some(fname) = path.file_name() {
            let dest_audio = album_dir.join(fname);
            if !dest_audio.exists()
                && fs::rename(&path, &dest_audio).is_err()
                    && fs::copy(&path, &dest_audio).is_ok() {
                        let _ = fs::remove_file(&path);
                    }
        }

        let lrc_src = path.with_extension("lrc");
        if lrc_src.exists() {
            if let Some(lrc_name) = lrc_src.file_name() {
                let lrc_dest = album_dir.join(lrc_name);
                if !lrc_dest.exists()
                    && fs::rename(&lrc_src, &lrc_dest).is_err()
                        && fs::copy(&lrc_src, &lrc_dest).is_ok() {
                            let _ = fs::remove_file(&lrc_src);
                        }
            }
        }
        moved_count += 1;
    }

    json!({ "success": true, "movedCount": moved_count })
}

#[tauri::command]
pub fn music_delete_track(
    state: State<'_, std::sync::Arc<AppState>>,
    track_path: Value,
    _delete_permanently: Option<bool>,
) -> Value {
    let list: Vec<String> = match track_path {
        Value::Array(arr) => arr
            .into_iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .filter(|s| !s.is_empty())
            .collect(),
        Value::String(s) if !s.is_empty() => vec![s],
        _ => Vec::new(),
    };

    if list.is_empty() {
        return json!({ "success": false, "error": "Không có đường dẫn bài hát" });
    }

    let cfg = state.config.get_config();
    struct Target {
        track_path: String,
        base_no_frag: String,
        cue_suffix: String,
        raw_path: String,
        is_cue: bool,
    }

    let mut targets = Vec::with_capacity(list.len());
    for tp in list {
        let (base_no_frag, cue_suffix, is_cue) = match tp.find("#track-") {
            Some(idx) => (tp[..idx].to_string(), tp[idx..].to_string(), true),
            None => (tp.clone(), String::new(), false),
        };
        let raw_path = normalize_raw_local_path(&base_no_frag);
        if !state.security.is_allowed_local_path(&raw_path, false, &cfg) {
            return json!({ "success": false, "error": "Access denied" });
        }
        targets.push(Target {
            track_path: tp,
            base_no_frag,
            cue_suffix,
            raw_path,
            is_cue,
        });
    }

    let mut physical_paths_to_remove: Vec<String> = Vec::new();
    let mut keys_to_clear: Vec<String> = Vec::new();

    for t in targets {
        let raw_p = PathBuf::from(&t.raw_path);
        if t.is_cue {
            state.db.remove_cue_track_from_library(&t.track_path);
            let mut files_deleted = false;
            if raw_p.exists() {
                let remaining = state.db.count_other_cue_siblings_for_audio(&t.raw_path);
                if remaining == 0 {
                    trash_or_remove_file(&raw_p);
                    trash_or_remove_file(&raw_p.with_extension("lrc"));
                    let cue_p = raw_p.with_extension("cue");
                    if cue_p.exists() && cue_references_audio(&cue_p, &raw_p) {
                        let others = state
                            .db
                            .count_cue_tracks_using_cue_file(&cue_p.to_string_lossy(), Some(&t.raw_path));
                        if others == 0 {
                            trash_or_remove_file(&cue_p);
                        }
                    }
                    files_deleted = true;
                }
            }
            if files_deleted {
                physical_paths_to_remove.push(t.track_path.clone());
                physical_paths_to_remove.push(t.base_no_frag.clone());
                physical_paths_to_remove.push(t.raw_path.clone());
                keys_to_clear.push(t.raw_path.clone());
                keys_to_clear.push(t.base_no_frag.clone());
            }
            keys_to_clear.push(t.track_path.clone());
            keys_to_clear.push(format!("{}{}", t.raw_path, t.cue_suffix));
            keys_to_clear.push(format!("{}{}", t.raw_path.replace('\\', "/"), t.cue_suffix));
            keys_to_clear.push(format!("{}{}", path_to_file_url(&raw_p), t.cue_suffix));
            continue;
        }

        if raw_p.exists() {
            trash_or_remove_file(&raw_p);
            trash_or_remove_file(&raw_p.with_extension("lrc"));
        }
        let cue_p = raw_p.with_extension("cue");
        if cue_p.exists() && cue_references_audio(&cue_p, &raw_p) {
            let others = state
                .db
                .count_cue_tracks_using_cue_file(&cue_p.to_string_lossy(), Some(&t.raw_path));
            if others == 0 {
                trash_or_remove_file(&cue_p);
            }
        }

        physical_paths_to_remove.push(t.track_path.clone());
        physical_paths_to_remove.push(t.base_no_frag);
        physical_paths_to_remove.push(t.raw_path.clone());
        keys_to_clear.push(t.raw_path);
        keys_to_clear.push(t.track_path);
    }

    if !physical_paths_to_remove.is_empty() {
        state.db.remove_library_tracks(&physical_paths_to_remove);
    }
    state.db.delete_metadata_and_theme_keys(&keys_to_clear);
    json!({ "success": true })
}

// ==========================================
// FAVORITES, LYRIC OFFSETS, SMART PLAYLISTS & STATS
// ==========================================

#[tauri::command]
pub fn music_get_favorites(state: State<'_, std::sync::Arc<AppState>>) -> Vec<String> {
    state.db.get_favorite_tracks()
}

#[tauri::command]
pub fn music_toggle_favorite(
    state: State<'_, std::sync::Arc<AppState>>,
    file_path: Value,
    is_favorite: Option<bool>,
) -> Value {
    match file_path {
        Value::Array(arr) => {
            let paths: Vec<String> = arr
                .into_iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect();
            state.db.toggle_favorite_tracks(&paths, is_favorite);
            json!(state.db.get_favorite_tracks())
        }
        Value::String(s) => {
            let res = state.db.toggle_favorite_tracks(&[s], is_favorite);
            json!(res)
        }
        _ => json!(false),
    }
}

#[tauri::command]
pub fn music_get_lyric_offsets(state: State<'_, std::sync::Arc<AppState>>) -> HashMap<String, f64> {
    state.db.get_all_track_lyric_offsets()
}

#[tauri::command]
pub fn music_set_lyric_offset(
    state: State<'_, std::sync::Arc<AppState>>,
    file_path: String,
    offset_sec: f64,
) -> Value {
    state.db.set_track_lyric_offset(&file_path, offset_sec);
    json!({ "success": true })
}

#[tauri::command]
pub fn music_get_smart_playlists(state: State<'_, std::sync::Arc<AppState>>) -> Vec<Value> {
    state.db.get_smart_playlists()
}

#[tauri::command]
pub fn music_save_smart_playlist(
    state: State<'_, std::sync::Arc<AppState>>,
    playlist: Value,
) -> Value {
    state.db.save_smart_playlist(&playlist);
    json!({ "success": true })
}

#[tauri::command]
pub fn music_delete_smart_playlist(
    state: State<'_, std::sync::Arc<AppState>>,
    id: String,
) -> Value {
    state.db.delete_smart_playlist(&id);
    json!({ "success": true })
}

#[tauri::command]
pub fn music_record_play_event(
    state: State<'_, std::sync::Arc<AppState>>,
    event: PlayEventInput,
) -> Value {
    let event_id = state.db.record_play_event(&event);
    json!({ "success": true, "eventId": event_id })
}

#[tauri::command]
pub fn music_update_play_event_duration(
    state: State<'_, std::sync::Arc<AppState>>,
    data: Value,
) -> Value {
    let event_id = data.get("eventId").and_then(|v| v.as_i64());
    let duration_sec = data.get("durationSec").and_then(|v| v.as_f64());
    let file_path = data.get("filePath").and_then(|v| v.as_str());
    if let (Some(eid), Some(dur)) = (event_id, duration_sec) {
        state.db.update_play_event_duration(eid, dur, file_path);
        return json!({ "success": true });
    }
    json!({ "success": false })
}

#[tauri::command]
pub fn music_get_advanced_stats(
    state: State<'_, std::sync::Arc<AppState>>,
    range_days: Option<i64>,
) -> Option<AdvancedListeningStats> {
    Some(state.db.get_advanced_listening_stats(range_days))
}
