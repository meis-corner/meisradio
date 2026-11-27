use lru::LruCache;
use parking_lot::RwLock;
use percent_encoding::percent_decode_str;
use serde_json::Value;
use std::collections::HashSet;
use std::net::IpAddr;
use std::num::NonZeroUsize;
use std::path::{Component, Path, PathBuf};
use tauri::Manager;
use url::Url;

pub const SUPPORTED_AUDIO_EXTS: &[&str] = &[
    ".mp3", ".flac", ".wav", ".m4a", ".opus", ".ogg", ".aac", ".alac", ".aiff", ".wma", ".dsf",
    ".dff", ".dsd", ".bin", ".ape",
];

pub const ALLOWED_AUDIO_EXTENSIONS: &[&str] = &[
    ".mp3", ".flac", ".wav", ".m4a", ".opus", ".ogg", ".aac", ".alac", ".aiff", ".wma", ".dsf",
    ".dff", ".dsd", ".bin", ".ape", ".cue", ".lrc",
];

pub const COMMON_IMAGE_EXTENSIONS: &[&str] = &[
    ".jpg", ".jpeg", ".png", ".webp", ".gif", ".bmp", ".jfif", ".svg", ".avif",
];

const MAX_DROPPED_FILES: usize = 500;
const MAX_REALPATH_CACHE: usize = 5000;

pub struct SecurityContext {
    allowed_dropped: RwLock<LruCache<String, ()>>,
    realpath_cache: RwLock<LruCache<String, String>>,
    system_roots_cache: RwLock<Option<Vec<String>>>,
    static_roots: Vec<PathBuf>,
}

impl SecurityContext {
    pub fn new(app: &tauri::AppHandle, image_cache_dir: &Path) -> Self {
        let mut roots = vec![image_cache_dir.to_path_buf(), std::env::temp_dir()];
        if let Ok(p) = app.path().data_dir() {
            roots.push(p.join("meisradio"));
        }
        if let Ok(p) = app.path().app_data_dir() {
            roots.push(p);
        }
        if let Ok(p) = app.path().audio_dir() {
            roots.push(p);
        }
        if let Ok(p) = app.path().download_dir() {
            roots.push(p.clone());
            roots.push(p.join("Mei's Radio").join("Soulseek"));
        }
        if let Ok(p) = app.path().desktop_dir() {
            roots.push(p);
        }
        if let Ok(p) = app.path().document_dir() {
            roots.push(p);
        }
        if let Ok(p) = app.path().picture_dir() {
            roots.push(p);
        }

        Self {
            allowed_dropped: RwLock::new(LruCache::new(
                NonZeroUsize::new(MAX_DROPPED_FILES).unwrap(),
            )),
            realpath_cache: RwLock::new(LruCache::new(
                NonZeroUsize::new(MAX_REALPATH_CACHE).unwrap(),
            )),
            system_roots_cache: RwLock::new(None),
            static_roots: roots,
        }
    }

    pub fn invalidate_roots_cache(&self) {
        *self.system_roots_cache.write() = None;
    }

    pub fn register_allowed_dropped_file(&self, file_path: &str) {
        let norm = normalize_local_path(file_path);
        if !norm.is_empty() {
            self.allowed_dropped.write().put(norm, ());
        }
    }

    pub fn dropped_count(&self) -> usize {
        self.allowed_dropped.read().len()
    }

    fn cached_realpath(&self, p: &str) -> String {
        if let Some(val) = self.realpath_cache.write().get(p).cloned() {
            return val;
        }
        let real = fs_canonicalize_clean(p);
        self.realpath_cache.write().put(p.to_string(), real.clone());
        real
    }

    pub fn is_allowed_local_path(
        &self,
        file_path: &str,
        allow_cover_or_folder: bool,
        config: &Value,
    ) -> bool {
        if file_path.is_empty() {
            return false;
        }
        let norm = normalize_local_path(file_path);
        if norm.is_empty() {
            return false;
        }
        let norm_lower = if cfg!(windows) {
            norm.to_lowercase()
        } else {
            norm.clone()
        };

        let p = Path::new(&norm);
        let base = p
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_lowercase();
        if base.starts_with(".env")
            || base == "config.json"
            || base == "music-config.json"
            || base == "settings.json"
            || base == "credentials.json"
            || base.ends_with(".pem")
            || base.ends_with(".key")
            || base.ends_with(".sqlite")
            || base.ends_with(".db")
            || base.ends_with(".id_rsa")
        {
            return false;
        }

        let ext = p
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| format!(".{}", s.to_lowercase()))
            .unwrap_or_default();

        if !allow_cover_or_folder {
            if !ALLOWED_AUDIO_EXTENSIONS.contains(&ext.as_str()) {
                return false;
            }
        } else {
            let is_dir = p.is_dir();
            let is_allowed_ext = ALLOWED_AUDIO_EXTENSIONS.contains(&ext.as_str())
                || COMMON_IMAGE_EXTENSIONS.contains(&ext.as_str());
            if !is_allowed_ext && !is_dir {
                return false;
            }
        }

        // Explicitly dropped/selected files
        {
            let dropped = self.allowed_dropped.read();
            for (d, _) in dropped.iter() {
                let d_norm = if cfg!(windows) {
                    clean_path_separators(d).to_lowercase()
                } else {
                    clean_path_separators(d)
                };
                if paths_match_or_under(&norm_lower, &d_norm) {
                    return true;
                }
            }
        }

        if let Some(bg) = config.get("customBgImage").and_then(|v| v.as_str()) {
            let bg_norm = normalize_local_path(bg);
            if !bg_norm.is_empty() {
                let bg_lower = if cfg!(windows) {
                    bg_norm.to_lowercase()
                } else {
                    bg_norm
                };
                if norm_lower == bg_lower {
                    return true;
                }
            }
        }

        let roots = self.get_or_build_roots(config);
        let target_real = self.cached_realpath(&norm);
        let target_real_lower = if cfg!(windows) {
            target_real.to_lowercase()
        } else {
            target_real
        };

        for root in roots {
            let r_real = self.cached_realpath(&root);
            let r_lower = if cfg!(windows) {
                r_real.to_lowercase()
            } else {
                r_real
            };
            if paths_match_or_under(&target_real_lower, &r_lower) {
                return true;
            }
        }

        false
    }

    fn get_or_build_roots(&self, config: &Value) -> Vec<String> {
        if let Some(cached) = self.system_roots_cache.read().as_ref() {
            return cached.clone();
        }
        let mut raw_dirs: Vec<String> = Vec::new();
        for sr in &self.static_roots {
            raw_dirs.push(sr.to_string_lossy().to_string());
        }
        if let Some(arr) = config.get("libraryPaths").and_then(|v| v.as_array()) {
            for item in arr {
                if let Some(s) = item.as_str() {
                    if !s.trim().is_empty() {
                        raw_dirs.push(s.to_string());
                    }
                }
            }
        }
        if let Some(lp) = config.get("libraryPath").and_then(|v| v.as_str()) {
            if !lp.trim().is_empty() {
                raw_dirs.push(lp.to_string());
            }
        }
        if let Some(slsk) = config.get("soulseekDownloadFolder").and_then(|v| v.as_str()) {
            if !slsk.trim().is_empty() {
                raw_dirs.push(slsk.to_string());
            }
        }

        let mut roots = Vec::with_capacity(raw_dirs.len());
        for rd in raw_dirs {
            roots.push(self.cached_realpath(&rd));
        }
        *self.system_roots_cache.write() = Some(roots.clone());
        roots
    }
}

fn paths_match_or_under(target: &str, dir: &str) -> bool {
    if target == dir {
        return true;
    }
    let sep = std::path::MAIN_SEPARATOR;
    let dir_with_sep = if dir.ends_with(sep) {
        dir.to_string()
    } else {
        format!("{dir}{sep}")
    };
    target.starts_with(&dir_with_sep)
}

fn fs_canonicalize_clean(p: &str) -> String {
    match std::fs::canonicalize(p) {
        Ok(c) => {
            let s = c.to_string_lossy().to_string();
            // Strip \\?\ UNC verbatim prefix on Windows so paths match regular drive paths
            if cfg!(windows) {
                if let Some(stripped) = s.strip_prefix(r"\\?\UNC\") {
                    format!(r"\\{stripped}")
                } else if let Some(stripped) = s.strip_prefix(r"\\?\") {
                    stripped.to_string()
                } else {
                    s
                }
            } else {
                s
            }
        }
        Err(_) => clean_path_separators(p),
    }
}

fn clean_path_separators(p: &str) -> String {
    let pb = PathBuf::from(p);
    let mut out = PathBuf::new();
    for comp in pb.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c.as_os_str()),
        }
    }
    out.to_string_lossy().to_string()
}

pub fn normalize_local_path(file_path: &str) -> String {
    if file_path.is_empty() {
        return String::new();
    }
    let mut clean = file_path.to_string();
    if clean.contains("/local-audio?path=")
        || clean.contains("/local-file?path=")
        || clean.contains("/cover?path=")
    {
        if let Ok(u) = Url::parse(&clean) {
            if let Some((_, val)) = u.query_pairs().find(|(k, _)| k == "path") {
                clean = val.into_owned();
            }
        }
    }

    if clean.starts_with("file://") {
        if let Ok(u) = Url::parse(&clean) {
            if let Ok(pb) = u.to_file_path() {
                return clean_path_separators(&pb.to_string_lossy());
            }
        }
        clean = clean
            .trim_start_matches("file:///")
            .trim_start_matches("file://")
            .split('?')
            .next()
            .unwrap_or("")
            .to_string();
        if let Ok(dec) = percent_decode_str(&clean).decode_utf8() {
            clean = dec.into_owned();
        }
        if cfg!(windows) {
            let bytes = clean.as_bytes();
            if bytes.len() >= 3 && bytes[0] == b'/' && bytes[2] == b':' {
                clean = clean[1..].to_string();
            }
            clean = clean.replace('/', "\\");
        }
    } else {
        clean = clean.split('?').next().unwrap_or("").to_string();
        if clean.contains('%') {
            if let Ok(dec) = percent_decode_str(&clean).decode_utf8() {
                clean = dec.into_owned();
            }
        }
        if cfg!(windows) {
            let bytes = clean.as_bytes();
            if bytes.len() >= 3 && bytes[0] == b'/' && bytes[2] == b':' {
                clean = clean[1..].to_string();
            }
            clean = clean.replace('/', "\\");
        }
    }

    clean_path_separators(&clean)
}

pub fn normalize_path_key(p: &str) -> String {
    if p.is_empty() {
        return String::new();
    }
    let mut normalized = p.trim().to_string();
    if normalized.starts_with("file://") {
        if let Ok(u) = Url::parse(&normalized) {
            let mut pathname = percent_decode_str(u.path())
                .decode_utf8_lossy()
                .into_owned();
            let b = pathname.as_bytes();
            if b.len() >= 3 && b[0] == b'/' && b[2] == b':' {
                pathname = pathname[1..].to_string();
            }
            normalized = pathname;
        } else {
            let stripped = normalized
                .trim_start_matches("file:///")
                .trim_start_matches("file://");
            normalized = percent_decode_str(stripped).decode_utf8_lossy().into_owned();
        }
    }
    normalized.replace('\\', "/").to_lowercase()
}

pub fn normalize_virtual_path_key(p: &str) -> String {
    if p.is_empty() {
        return String::new();
    }
    let trimmed = p.trim();
    if let Some(idx) = trimmed.find('#') {
        let base = normalize_path_key(&trimmed[..idx]);
        let suffix = trimmed[idx..].to_lowercase();
        if base.is_empty() {
            suffix
        } else {
            format!("{base}{suffix}")
        }
    } else {
        normalize_path_key(trimmed)
    }
}

pub fn candidate_path_keys(file_path: &str) -> HashSet<String> {
    let mut keys = HashSet::new();
    if file_path.is_empty() {
        return keys;
    }
    keys.insert(file_path.to_string());
    keys.insert(file_path.replace('\\', "/"));
    keys.insert(file_path.replace('/', "\\"));

    if file_path.starts_with("file://") {
        if let Ok(u) = Url::parse(file_path) {
            if let Ok(pb) = u.to_file_path() {
                let raw = pb.to_string_lossy().to_string();
                keys.insert(raw.clone());
                keys.insert(raw.replace('\\', "/"));
                keys.insert(raw.replace('/', "\\"));
            }
        }
    } else if let Ok(u) = Url::from_file_path(file_path) {
        keys.insert(u.to_string());
    }
    keys
}

pub fn sanitize_directory_name(name: &str) -> String {
    sanitize_win_name(name, "Untitled", "_folder")
}

pub fn sanitize_file_name(name: &str) -> String {
    sanitize_win_name(name, "track", "_file")
}

fn sanitize_win_name(name: &str, fallback: &str, reserved_suffix: &str) -> String {
    if name.is_empty() {
        return fallback.to_string();
    }
    let filtered: String = name
        .chars()
        .filter(|&c| {
            !matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
                && (c as u32) >= 0x20
        })
        .collect();
    let trimmed = filtered.trim().trim_end_matches([' ', '.']).trim();
    if trimmed.is_empty() {
        return fallback.to_string();
    }
    let upper = trimmed.to_ascii_uppercase();
    let is_reserved = matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ((upper.starts_with("COM") || upper.starts_with("LPT"))
            && upper.len() == 4
            && upper.as_bytes()[3].is_ascii_digit()
            && upper.as_bytes()[3] != b'0');
    if is_reserved {
        format!("{trimmed}{reserved_suffix}")
    } else {
        trimmed.to_string()
    }
}

pub fn is_blocked_ssrf_host(hostname: &str) -> bool {
    if hostname.trim().is_empty() {
        return true;
    }
    let host = hostname.trim().to_lowercase();
    let clean = host.trim_start_matches('[').trim_end_matches(']');

    if clean == "localhost"
        || clean.ends_with(".localhost")
        || clean == "0.0.0.0"
        || clean == "::1"
        || clean == "::"
    {
        return true;
    }

    if let Ok(ip) = clean.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => {
                v4.is_loopback()
                    || v4.is_private()
                    || v4.is_link_local()
                    || v4.is_unspecified()
                    || v4.is_broadcast()
                    || v4.octets()[0] == 0
                    || (v4.octets()[0] == 100 && (v4.octets()[1] & 0b1100_0000) == 64)
            }
            IpAddr::V6(v6) => {
                if let Some(mapped) = v6.to_ipv4_mapped() {
                    return mapped.is_loopback()
                        || mapped.is_private()
                        || mapped.is_link_local()
                        || mapped.is_unspecified();
                }
                let segs = v6.segments();
                v6.is_loopback()
                    || v6.is_unspecified()
                    || (segs[0] & 0xffc0) == 0xfe80 // link-local fe80::/10
                    || (segs[0] & 0xfe00) == 0xfc00 // ULA fc00::/7
            }
        };
    }

    if clean.starts_with("127.")
        || clean.starts_with("10.")
        || clean.starts_with("192.168.")
        || clean.starts_with("169.254.")
        || clean.starts_with("::ffff:")
        || clean.starts_with("fe80:")
        || clean.starts_with("fc00:")
        || clean.starts_with("fd")
    {
        return true;
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ssrf_blocking() {
        assert!(is_blocked_ssrf_host("localhost"));
        assert!(is_blocked_ssrf_host("127.0.0.1"));
        assert!(is_blocked_ssrf_host("10.0.0.1"));
        assert!(is_blocked_ssrf_host("172.16.5.4"));
        assert!(is_blocked_ssrf_host("172.31.255.1"));
        assert!(is_blocked_ssrf_host("192.168.1.1"));
        assert!(is_blocked_ssrf_host("169.254.169.254"));
        assert!(is_blocked_ssrf_host("[::1]"));
        assert!(is_blocked_ssrf_host("::ffff:127.0.0.1"));
        assert!(is_blocked_ssrf_host("0.0.0.0"));
        assert!(!is_blocked_ssrf_host("i.ytimg.com"));
        assert!(!is_blocked_ssrf_host("172.32.0.1"));
    }

    #[test]
    fn test_sanitize_win_names() {
        assert_eq!(sanitize_file_name("CON"), "CON_file");
        assert_eq!(sanitize_directory_name("aux"), "aux_folder");
        assert_eq!(sanitize_file_name("bad<>:\"/\\|?*name.. "), "badname");
        assert_eq!(sanitize_file_name("..."), "track");
    }

    #[test]
    fn test_virtual_path_key_preserves_cue_fragment() {
        let a = normalize_virtual_path_key("Z:\\Music\\Album.bin#track-1");
        let b = normalize_virtual_path_key("Z:\\Music\\Album.bin#track-2");
        assert_ne!(a, b);
        assert!(a.ends_with("#track-1"));
        assert!(b.ends_with("#track-2"));
    }
}
