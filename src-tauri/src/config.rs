use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use parking_lot::RwLock;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use tauri::Manager;

pub const DEFAULT_DISCORD_CLIENT_ID: &str = "1539993441851670589";

pub const SENSITIVE_CONFIG_KEYS: &[&str] = &[
    "googleDriveApiKey",
    "musixmatchApiKey",
    "ytCookie",
    "scOAuthToken",
    "soulseekPassword",
];

#[derive(Clone, Debug)]
pub struct AppPaths {
    pub data_folder: PathBuf,
    pub image_cache_dir: PathBuf,
    pub config_path: PathBuf,
    pub user_playlists_path: PathBuf,
    pub bin_dir: PathBuf,
    pub resource_dir: Option<PathBuf>,
}

impl AppPaths {
    pub fn resolve(app: &tauri::AppHandle) -> Self {
        let resource_dir = app.path().resource_dir().ok();
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

        let data_folder = resolve_data_folder(app, &exe_dir);
        let _ = fs::create_dir_all(&data_folder);
        let image_cache_dir = data_folder.join(".image_cache");
        let _ = fs::create_dir_all(&image_cache_dir);

        let bin_dir = resolve_bin_dir(resource_dir.as_deref(), &exe_dir);
        let config_path = data_folder.join("music-config.json");
        let user_playlists_path = data_folder.join("user-playlists.json");

        Self {
            data_folder,
            image_cache_dir,
            config_path,
            user_playlists_path,
            bin_dir,
            resource_dir,
        }
    }

    pub fn ffmpeg_path(&self) -> PathBuf {
        let name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
        self.bin_dir.join(name)
    }

    pub fn ytdlp_path(&self) -> PathBuf {
        let name = if cfg!(windows) { "yt-dlp.exe" } else { "yt-dlp" };
        let direct = self.bin_dir.join(name);
        if direct.exists() {
            return direct;
        }
        // Dev fallback from node_modules if resources/bin doesn't have it
        if let Ok(cwd) = std::env::current_dir() {
            let candidates = [
                cwd.join("resources").join("bin").join(name),
                cwd.join("..").join("resources").join("bin").join(name),
                cwd.join("node_modules").join("yt-dlp-exec").join("bin").join(name),
                cwd.join("..").join("node_modules").join("yt-dlp-exec").join("bin").join(name),
            ];
            for c in candidates {
                if c.exists() {
                    return c;
                }
            }
        }
        direct
    }
}

fn resolve_data_folder(app: &tauri::AppHandle, exe_dir: &Path) -> PathBuf {
    if !cfg!(debug_assertions) {
        let portable_marker = exe_dir.join("portable");
        let exe_data_dir = exe_dir.join("MeisRadioData");
        if (portable_marker.exists() || exe_data_dir.exists())
            && fs::create_dir_all(&exe_data_dir).is_ok() {
                let probe = exe_data_dir.join(".write_test");
                if fs::write(&probe, b"ok").is_ok() {
                    let _ = fs::remove_file(&probe);
                    return exe_data_dir;
                }
            }
    }

    // Match Electron's app.getPath('userData') (%APPDATA%\meisradio) so existing DB & config migrate seamlessly.
    if let Ok(roaming) = app.path().data_dir() {
        return roaming.join("meisradio");
    }
    if let Ok(app_data) = app.path().app_data_dir() {
        return app_data;
    }
    exe_dir.join("MeisRadioData")
}

fn resolve_bin_dir(resource_dir: Option<&Path>, exe_dir: &Path) -> PathBuf {
    let ffmpeg_name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(res) = resource_dir {
        candidates.push(res.join("bin"));
        candidates.push(res.join("resources").join("bin"));
    }
    candidates.push(exe_dir.join("resources").join("bin"));
    candidates.push(exe_dir.join("bin"));
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("resources").join("bin"));
        candidates.push(cwd.join("..").join("resources").join("bin"));
    }
    for dir in &candidates {
        if dir.join(ffmpeg_name).exists() {
            return dir.clone();
        }
    }
    for dir in &candidates {
        if dir.exists() {
            return dir.clone();
        }
    }
    candidates.into_iter().next().unwrap_or_else(|| PathBuf::from("resources/bin"))
}

pub struct ConfigManager {
    config_path: PathBuf,
    cache: RwLock<Option<Map<String, Value>>>,
    encrypted_cache: RwLock<HashMap<String, String>>,
}

impl ConfigManager {
    pub fn new(config_path: PathBuf) -> Self {
        Self {
            config_path,
            cache: RwLock::new(None),
            encrypted_cache: RwLock::new(HashMap::new()),
        }
    }

    pub fn invalidate(&self) {
        *self.cache.write() = None;
    }

    pub fn get_config(&self) -> Value {
        if let Some(cached) = self.cache.read().as_ref() {
            return Value::Object(cached.clone());
        }

        let mut obj = if self.config_path.exists() {
            fs::read_to_string(&self.config_path)
                .ok()
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_else(default_config_map)
        } else {
            default_config_map()
        };

        // Decrypt sensitive keys stored with ENC: prefix (DPAPI on Windows)
        let mut enc_map = self.encrypted_cache.write();
        for key in SENSITIVE_CONFIG_KEYS {
            if let Some(Value::String(s)) = obj.get(*key).cloned() {
                if let Some(b64) = s.strip_prefix("ENC:") {
                    if let Some(plain) = dpapi_decrypt_b64(b64) {
                        enc_map.insert(plain.clone(), s);
                        obj.insert((*key).to_string(), Value::String(plain));
                    } else {
                        // Electron Chromium safeStorage blobs use an AES-GCM envelope DPAPI doesn't unwrap directly;
                        // return empty/null rather than crashing so user can sign in once cleanly.
                        eprintln!("[Config] Could not decrypt '{key}' via native DPAPI; clearing stale token.");
                        obj.remove(*key);
                    }
                }
            }
        }
        drop(enc_map);

        normalize_library_paths(&mut obj);
        ensure_discord_defaults(&mut obj);

        *self.cache.write() = Some(obj.clone());
        Value::Object(obj)
    }

    pub fn save_config(&self, patch: &Value) -> Value {
        let mut current = match self.get_config() {
            Value::Object(m) => m,
            _ => default_config_map(),
        };

        if let Some(patch_obj) = patch.as_object() {
            for (k, v) in patch_obj {
                current.insert(k.clone(), v.clone());
            }
        }

        if let Some(patch_obj) = patch.as_object() {
            if patch_obj.contains_key("libraryPaths") {
                normalize_library_paths(&mut current);
            } else if let Some(lp) = patch_obj.get("libraryPath").and_then(|v| v.as_str()) {
                if !lp.trim().is_empty() {
                    let mut list = current
                        .get("libraryPaths")
                        .and_then(|v| v.as_array())
                        .cloned()
                        .unwrap_or_default();
                    let lp_val = Value::String(lp.to_string());
                    if !list.iter().any(|x| x.as_str() == Some(lp)) {
                        list.insert(0, lp_val);
                    }
                    current.insert("libraryPaths".to_string(), Value::Array(list));
                    current.insert("libraryPath".to_string(), Value::String(lp.to_string()));
                }
            }
        }
        normalize_library_paths(&mut current);
        ensure_discord_defaults(&mut current);

        *self.cache.write() = Some(current.clone());

        let mut disk_obj = current.clone();
        let mut enc_map = self.encrypted_cache.write();
        for key in SENSITIVE_CONFIG_KEYS {
            if let Some(Value::String(plain)) = disk_obj.get(*key).cloned() {
                if !plain.starts_with("ENC:") && !plain.is_empty() {
                    if let Some(cached_enc) = enc_map.get(&plain) {
                        disk_obj.insert((*key).to_string(), Value::String(cached_enc.clone()));
                    } else if let Some(enc) = dpapi_encrypt_to_prefixed(&plain) {
                        enc_map.insert(plain, enc.clone());
                        disk_obj.insert((*key).to_string(), Value::String(enc));
                    }
                }
            }
        }
        drop(enc_map);

        if let Some(parent) = self.config_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(serialized) = serde_json::to_string_pretty(&Value::Object(disk_obj)) {
            let _ = fs::write(&self.config_path, serialized);
        }

        Value::Object(current)
    }
}

fn default_config_map() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("libraryPath".into(), Value::Null);
    m.insert("libraryPaths".into(), Value::Array(vec![]));
    m.insert("crossfadeEnabled".into(), Value::Bool(false));
    m.insert("crossfadeDuration".into(), json!(3));
    m.insert("volume".into(), json!(1));
    m.insert("eqBands".into(), Value::Null);
    m.insert("bitPerfectEnabled".into(), Value::Bool(false));
    m.insert("bitPerfectType".into(), Value::String("wasapi".into()));
    m.insert("appMode".into(), Value::String("default".into()));
    ensure_discord_defaults(&mut m);
    m
}

fn ensure_discord_defaults(obj: &mut Map<String, Value>) {
    if !obj.get("discordRpc").is_some_and(|v| v.is_object()) {
        obj.insert(
            "discordRpc".into(),
            json!({
                "enabled": true,
                "clientId": DEFAULT_DISCORD_CLIENT_ID,
                "showDetails": true,
                "showTime": true,
                "showCover": true,
                "showQuality": true,
                "showButtons": true,
                "showIdle": true
            }),
        );
    }
}

fn normalize_library_paths(obj: &mut Map<String, Value>) {
    let raw: Vec<Value> = if let Some(arr) = obj.get("libraryPaths").and_then(|v| v.as_array()) {
        arr.iter()
            .filter_map(|v| v.as_str().map(|s| s.trim()).filter(|s| !s.is_empty()))
            .map(|s| Value::String(s.to_string()))
            .collect()
    } else if let Some(lp) = obj.get("libraryPath").and_then(|v| v.as_str()) {
        let trimmed = lp.trim();
        if trimmed.is_empty() {
            vec![]
        } else {
            vec![Value::String(trimmed.to_string())]
        }
    } else {
        vec![]
    };

    let first = raw.first().cloned().unwrap_or(Value::Null);
    obj.insert("libraryPaths".into(), Value::Array(raw));
    obj.insert("libraryPath".into(), first);
}

#[cfg(windows)]
fn dpapi_encrypt_to_prefixed(plain: &str) -> Option<String> {
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{CryptProtectData, CRYPT_INTEGER_BLOB};

    let bytes = plain.as_bytes();
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: bytes.len() as u32,
        pbData: bytes.as_ptr() as *mut u8,
    };
    let mut out_blob = CRYPT_INTEGER_BLOB::default();
    unsafe {
        if CryptProtectData(&in_blob, None, None, None, None, 0, &mut out_blob).is_ok() {
            let slice = std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize);
            let encoded = format!("ENC:{}", BASE64.encode(slice));
            let _ = LocalFree(Some(HLOCAL(out_blob.pbData as _)));
            return Some(encoded);
        }
    }
    None
}

#[cfg(windows)]
fn dpapi_decrypt_b64(b64: &str) -> Option<String> {
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{CryptUnprotectData, CRYPT_INTEGER_BLOB};

    let mut raw = BASE64.decode(b64).ok()?;
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: raw.len() as u32,
        pbData: raw.as_mut_ptr(),
    };
    let mut out_blob = CRYPT_INTEGER_BLOB::default();
    unsafe {
        if CryptUnprotectData(&in_blob, None, None, None, None, 0, &mut out_blob).is_ok() {
            let slice = std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize);
            let result = String::from_utf8(slice.to_vec()).ok();
            let _ = LocalFree(Some(HLOCAL(out_blob.pbData as _)));
            return result;
        }
    }
    None
}

#[cfg(not(windows))]
fn dpapi_encrypt_to_prefixed(_plain: &str) -> Option<String> {
    None
}

#[cfg(not(windows))]
fn dpapi_decrypt_b64(_b64: &str) -> Option<String> {
    None
}
