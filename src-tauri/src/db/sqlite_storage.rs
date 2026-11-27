use crate::security::{candidate_path_keys, normalize_path_key, normalize_virtual_path_key};
use chrono::{DateTime, Datelike, Local, Timelike};
use parking_lot::Mutex;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use url::Url;

const WAL_CHECKPOINT_THRESHOLD_BYTES: u64 = 16 * 1024 * 1024;
const WAL_CHECKPOINT_MIN_INTERVAL_MS: i64 = 60_000;

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThemeColors {
    pub primary60: String,
    pub secondary30: String,
    pub accent10: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TrackMetadata {
    pub mtime: f64,
    pub data: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryCacheData {
    pub library_path: String,
    pub library_paths: Vec<String>,
    pub multi_artist_version: i64,
    pub dsd_version: i64,
    pub tracks: Vec<Value>,
    pub playlists: Vec<Value>,
    pub pre_aggregated: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlayEventInput {
    pub file_path: String,
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub genre: Option<String>,
    pub format: Option<String>,
    pub sample_rate: Option<i64>,
    pub bit_depth: Option<i64>,
    pub is_lossless: Option<bool>,
    pub is_dsd: Option<bool>,
    pub audio_mode: Option<String>,
    pub duration_sec: Option<f64>,
    pub duration: Option<f64>,
    pub played_at: Option<i64>,
    pub timestamp: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct StatsOverview {
    pub total_plays: i64,
    pub total_listen_seconds: i64,
    pub unique_tracks: usize,
    pub unique_artists: usize,
    pub unique_albums: usize,
    pub lossless_ratio: f64,
    pub hi_res_ratio: f64,
    pub dsd_plays: i64,
    pub bit_perfect_ratio: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DailyActivityItem {
    pub date: String,
    pub plays: i64,
    pub minutes: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TopArtistItem {
    pub name: String,
    pub plays: i64,
    pub total_seconds: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TopAlbumItem {
    pub name: String,
    pub artist: String,
    pub plays: i64,
    pub total_seconds: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TopGenreItem {
    pub name: String,
    pub plays: i64,
    pub percentage: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FormatBreakdownItem {
    pub format: String,
    pub count: i64,
    pub percentage: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TopTrackItem {
    pub file_path: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub format: String,
    pub plays: i64,
    pub total_seconds: i64,
    pub last_played: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AdvancedListeningStats {
    pub overview: StatsOverview,
    pub hourly_distribution: Vec<i64>,
    pub weekday_distribution: Vec<i64>,
    pub daily_activity: Vec<DailyActivityItem>,
    pub top_artists: Vec<TopArtistItem>,
    pub top_albums: Vec<TopAlbumItem>,
    pub top_genres: Vec<TopGenreItem>,
    pub format_breakdown: Vec<FormatBreakdownItem>,
    pub top_tracks: Vec<TopTrackItem>,
}

pub struct SqliteStorage {
    data_folder: PathBuf,
    db_path: PathBuf,
    conn: Mutex<Option<Connection>>,
    last_checkpoint_check_at: Mutex<i64>,
}

impl SqliteStorage {
    pub fn open(data_folder: &Path) -> Result<Self, rusqlite::Error> {
        let _ = fs::create_dir_all(data_folder);
        let db_path = data_folder.join("library.db");
        let conn = Connection::open(&db_path)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        let storage = Self {
            data_folder: data_folder.to_path_buf(),
            db_path,
            conn: Mutex::new(Some(conn)),
            last_checkpoint_check_at: Mutex::new(0),
        };
        storage.init_database()?;
        Ok(storage)
    }

    fn init_database(&self) -> Result<(), rusqlite::Error> {
        let mut guard = self.conn.lock();
        let db = guard.as_mut().expect("db open");
        db.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA temp_store = MEMORY;
            PRAGMA cache_size = -2000;
            PRAGMA wal_autocheckpoint = 1000;

            CREATE TABLE IF NOT EXISTS metadata_cache (
                file_path TEXT PRIMARY KEY,
                mtime REAL NOT NULL,
                data_json TEXT NOT NULL,
                updated_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS theme_colors (
                key TEXT PRIMARY KEY,
                primary60 TEXT,
                secondary30 TEXT,
                accent10 TEXT,
                updated_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS library_cache (
                id TEXT PRIMARY KEY,
                library_path TEXT,
                library_paths_json TEXT,
                multi_artist_version INTEGER,
                dsd_version INTEGER,
                tracks_json TEXT,
                playlists_json TEXT,
                pre_aggregated_json TEXT,
                updated_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS library_tracks (
                id TEXT PRIMARY KEY,
                file_path TEXT UNIQUE,
                title TEXT,
                artist TEXT,
                album TEXT,
                genre TEXT,
                duration REAL,
                year INTEGER,
                format TEXT,
                bitrate INTEGER,
                sample_rate INTEGER,
                bit_depth INTEGER,
                is_dsd INTEGER DEFAULT 0,
                has_lyrics INTEGER DEFAULT 0,
                is_hi_res INTEGER DEFAULT 0,
                cover_art TEXT,
                theme_primary TEXT,
                theme_secondary TEXT,
                theme_accent TEXT,
                track_json TEXT NOT NULL,
                updated_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS waveform_cache (
                file_path TEXT PRIMARY KEY,
                mtime REAL,
                peaks_json TEXT,
                updated_at INTEGER
            );
            CREATE TABLE IF NOT EXISTS favorite_tracks (
                file_path TEXT PRIMARY KEY,
                added_at INTEGER
            );
            CREATE TABLE IF NOT EXISTS track_lyric_offsets (
                file_path TEXT PRIMARY KEY,
                offset_sec REAL NOT NULL,
                updated_at INTEGER
            );
            CREATE TABLE IF NOT EXISTS smart_playlists (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                rules_json TEXT NOT NULL,
                created_at INTEGER,
                updated_at INTEGER
            );
            CREATE TABLE IF NOT EXISTS user_playlists (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                description TEXT,
                tracks_json TEXT NOT NULL DEFAULT '[]',
                cover_art TEXT,
                created_at INTEGER,
                updated_at INTEGER
            );
            CREATE TABLE IF NOT EXISTS online_lyrics_cache (
                cache_key TEXT PRIMARY KEY,
                title TEXT,
                artist TEXT,
                lyrics TEXT NOT NULL,
                is_synced INTEGER NOT NULL DEFAULT 1,
                source TEXT NOT NULL DEFAULT 'lrclib',
                updated_at INTEGER
            );
            CREATE TABLE IF NOT EXISTS play_events (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                file_path TEXT NOT NULL,
                title TEXT,
                artist TEXT,
                album TEXT,
                genre TEXT,
                format TEXT,
                sample_rate INTEGER,
                bit_depth INTEGER,
                is_lossless INTEGER DEFAULT 0,
                is_dsd INTEGER DEFAULT 0,
                audio_mode TEXT DEFAULT 'webaudio',
                duration_sec REAL DEFAULT 0,
                played_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS play_stats (
                file_path TEXT PRIMARY KEY,
                play_count INTEGER DEFAULT 0,
                total_duration REAL DEFAULT 0,
                last_played INTEGER
            );
        ",
        )?;

        let alter_columns = [
            "ALTER TABLE library_tracks ADD COLUMN genre TEXT;",
            "ALTER TABLE library_tracks ADD COLUMN year INTEGER;",
            "ALTER TABLE library_tracks ADD COLUMN format TEXT;",
            "ALTER TABLE library_tracks ADD COLUMN bitrate INTEGER;",
            "ALTER TABLE library_tracks ADD COLUMN sample_rate INTEGER;",
            "ALTER TABLE library_tracks ADD COLUMN bit_depth INTEGER;",
            "ALTER TABLE library_tracks ADD COLUMN is_dsd INTEGER DEFAULT 0;",
            "ALTER TABLE library_tracks ADD COLUMN has_lyrics INTEGER DEFAULT 0;",
            "ALTER TABLE library_tracks ADD COLUMN is_hi_res INTEGER DEFAULT 0;",
            "ALTER TABLE library_tracks ADD COLUMN cover_art TEXT;",
            "ALTER TABLE library_tracks ADD COLUMN theme_primary TEXT;",
            "ALTER TABLE library_tracks ADD COLUMN theme_secondary TEXT;",
            "ALTER TABLE library_tracks ADD COLUMN theme_accent TEXT;",
            "ALTER TABLE library_cache ADD COLUMN library_paths_json TEXT;",
            "ALTER TABLE library_cache ADD COLUMN multi_artist_version INTEGER DEFAULT 2;",
            "ALTER TABLE library_cache ADD COLUMN dsd_version INTEGER DEFAULT 1;",
            "ALTER TABLE library_cache ADD COLUMN pre_aggregated_json TEXT;",
            "ALTER TABLE user_playlists ADD COLUMN tracks_json TEXT DEFAULT '[]';",
            "ALTER TABLE user_playlists ADD COLUMN description TEXT;",
            "ALTER TABLE user_playlists ADD COLUMN cover_art TEXT;",
            "ALTER TABLE user_playlists ADD COLUMN thumbnail TEXT;",
            "ALTER TABLE user_playlists ADD COLUMN created_at INTEGER;",
            "ALTER TABLE user_playlists ADD COLUMN updated_at INTEGER;",
            "ALTER TABLE smart_playlists ADD COLUMN created_at INTEGER;",
            "ALTER TABLE smart_playlists ADD COLUMN updated_at INTEGER;",
            "ALTER TABLE waveform_cache ADD COLUMN updated_at INTEGER;",
            "ALTER TABLE favorite_tracks ADD COLUMN added_at INTEGER;",
            "ALTER TABLE track_lyric_offsets ADD COLUMN updated_at INTEGER;",
        ];
        for sql in alter_columns {
            let _ = db.execute_batch(sql);
        }

        // Legacy user_playlist_tracks migration
        let has_old: i64 = db
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='user_playlist_tracks';",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if has_old > 0 {
            let ids: Vec<String> = {
                let mut stmt = db.prepare(
                    "SELECT id FROM user_playlists WHERE tracks_json IS NULL OR tracks_json = '' OR tracks_json = '[]';",
                )?;
                let mapped = stmt.query_map([], |r| r.get(0))?;
                mapped.filter_map(|x| x.ok()).collect()
            };
            for pid in ids {
                let track_ids: Vec<String> = {
                    let mut stmt = db.prepare(
                        "SELECT track_id FROM user_playlist_tracks WHERE playlist_id = ?1 ORDER BY position ASC;",
                    )?;
                    let mapped = stmt.query_map([&pid], |r| r.get(0))?;
                    mapped.filter_map(|x| x.ok()).collect()
                };
                if !track_ids.is_empty() {
                    if let Ok(json_str) = serde_json::to_string(&track_ids) {
                        let _ = db.execute(
                            "UPDATE user_playlists SET tracks_json = ?1 WHERE id = ?2;",
                            params![json_str, pid],
                        );
                    }
                }
            }
        }
        let _ = db.execute_batch(
            "UPDATE user_playlists SET tracks_json = '[]' WHERE tracks_json IS NULL;
             UPDATE user_playlists SET cover_art = thumbnail WHERE (cover_art IS NULL OR cover_art = '') AND (thumbnail IS NOT NULL AND thumbnail != '');",
        );

        let indexes = [
            "CREATE INDEX IF NOT EXISTS idx_metadata_mtime ON metadata_cache(mtime);",
            "CREATE INDEX IF NOT EXISTS idx_lib_tracks_artist ON library_tracks(artist);",
            "CREATE INDEX IF NOT EXISTS idx_lib_tracks_album ON library_tracks(album);",
            "CREATE INDEX IF NOT EXISTS idx_lib_tracks_genre ON library_tracks(genre);",
            "CREATE INDEX IF NOT EXISTS idx_lib_tracks_file ON library_tracks(file_path);",
            "CREATE INDEX IF NOT EXISTS idx_lib_tracks_lyrics ON library_tracks(has_lyrics);",
            "CREATE INDEX IF NOT EXISTS idx_lib_tracks_hires ON library_tracks(is_hi_res);",
            "CREATE INDEX IF NOT EXISTS idx_waveform_mtime ON waveform_cache(mtime);",
            "CREATE INDEX IF NOT EXISTS idx_fav_tracks_added ON favorite_tracks(added_at);",
            "CREATE INDEX IF NOT EXISTS idx_play_events_played_at ON play_events(played_at);",
            "CREATE INDEX IF NOT EXISTS idx_play_events_artist ON play_events(artist);",
            "CREATE INDEX IF NOT EXISTS idx_play_stats_count ON play_stats(play_count);",
        ];
        for idx in indexes {
            let _ = db.execute_batch(idx);
        }

        sanitize_legacy_play_events(db);
        drop(guard);
        self.migrate_legacy_json_files();
        Ok(())
    }

    fn migrate_legacy_json_files(&self) {
        let meta_json = self.data_folder.join("metadata-cache.json");
        if meta_json.exists() {
            if let Ok(raw) = fs::read_to_string(&meta_json) {
                if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) {
                    let mut items = Vec::with_capacity(map.len());
                    for (k, v) in map {
                        if let Some(mtime) = v.get("mtime").and_then(|m| m.as_f64()) {
                            let data = v.get("data").cloned().unwrap_or_else(|| json!({}));
                            items.push((k, mtime, data));
                        }
                    }
                    self.batch_set_metadata(&items);
                }
            }
            let _ = fs::rename(&meta_json, format!("{}.migrated", meta_json.display()));
        }

        let colors_json = self.data_folder.join("theme-colors-cache.json");
        if colors_json.exists() {
            if let Ok(raw) = fs::read_to_string(&colors_json) {
                if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) {
                    let mut items = Vec::with_capacity(map.len());
                    for (k, v) in map {
                        items.push((
                            k,
                            ThemeColors {
                                primary60: v.get("primary60").and_then(|s| s.as_str()).unwrap_or("").to_string(),
                                secondary30: v.get("secondary30").and_then(|s| s.as_str()).unwrap_or("").to_string(),
                                accent10: v.get("accent10").and_then(|s| s.as_str()).unwrap_or("").to_string(),
                            },
                        ));
                    }
                    self.batch_set_theme_colors(&items);
                }
            }
            let _ = fs::rename(&colors_json, format!("{}.migrated", colors_json.display()));
        }
    }

    pub fn checkpoint(&self, mode: &str) {
        let guard = self.conn.lock();
        if let Some(db) = guard.as_ref() {
            let safe_mode = match mode.to_uppercase().as_str() {
                "TRUNCATE" => "TRUNCATE",
                "FULL" => "FULL",
                "RESTART" => "RESTART",
                _ => "PASSIVE",
            };
            let _ = db.execute_batch(&format!("PRAGMA wal_checkpoint({safe_mode});"));
        }
    }

    pub fn checkpoint_if_needed(&self) {
        let now = now_ms();
        {
            let mut last = self.last_checkpoint_check_at.lock();
            if now - *last < WAL_CHECKPOINT_MIN_INTERVAL_MS {
                return;
            }
            *last = now;
        }
        let wal_path = PathBuf::from(format!("{}-wal", self.db_path.display()));
        if let Ok(meta) = fs::metadata(&wal_path) {
            if meta.len() >= WAL_CHECKPOINT_THRESHOLD_BYTES {
                self.checkpoint("PASSIVE");
            }
        }
    }

    pub fn shrink_memory(&self) {
        let guard = self.conn.lock();
        if let Some(db) = guard.as_ref() {
            let _ = db.execute_batch("PRAGMA shrink_memory;");
        }
    }

    pub fn close(&self) {
        self.checkpoint("TRUNCATE");
        let mut guard = self.conn.lock();
        let _ = guard.take();
    }

    // ==========================================
    // METADATA CACHE
    // ==========================================

    pub fn get_metadata(&self, file_path: &str) -> Option<TrackMetadata> {
        let guard = self.conn.lock();
        let db = guard.as_ref()?;
        let row: Option<(f64, String)> = db
            .query_row(
                "SELECT mtime, data_json FROM metadata_cache WHERE file_path = ?1;",
                [file_path],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .ok()
            .flatten();
        row.and_then(|(mtime, data_json)| {
            serde_json::from_str::<Value>(&data_json)
                .ok()
                .map(|data| TrackMetadata { mtime, data })
        })
    }

    pub fn set_metadata(&self, file_path: &str, mtime: f64, data: &Value) {
        let guard = self.conn.lock();
        if let Some(db) = guard.as_ref() {
            let json_str = serde_json::to_string(data).unwrap_or_else(|_| "{}".into());
            let _ = db.execute(
                "INSERT OR REPLACE INTO metadata_cache (file_path, mtime, data_json, updated_at) VALUES (?1, ?2, ?3, ?4);",
                params![file_path, mtime, json_str, now_ms()],
            );
        }
    }

    pub fn batch_set_metadata(&self, items: &[(String, f64, Value)]) {
        if items.is_empty() {
            return;
        }
        {
            let mut guard = self.conn.lock();
            if let Some(db) = guard.as_mut() {
                if let Ok(tx) = db.transaction() {
                    let now = now_ms();
                    if let Ok(mut stmt) = tx.prepare_cached(
                        "INSERT OR REPLACE INTO metadata_cache (file_path, mtime, data_json, updated_at) VALUES (?1, ?2, ?3, ?4);",
                    ) {
                        for (fp, mtime, data) in items {
                            let s = serde_json::to_string(data).unwrap_or_else(|_| "{}".into());
                            let _ = stmt.execute(params![fp, mtime, s, now]);
                        }
                    }
                    let _ = tx.commit();
                }
            }
        }
        self.checkpoint_if_needed();
    }

    pub fn get_all_metadata_mtimes(&self) -> HashMap<String, f64> {
        let mut map = HashMap::new();
        let guard = self.conn.lock();
        if let Some(db) = guard.as_ref() {
            if let Ok(mut stmt) = db.prepare("SELECT file_path, mtime FROM metadata_cache;") {
                if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?))) {
                    for row in rows.flatten() {
                        map.insert(row.0, row.1);
                    }
                }
            }
        }
        map
    }

    pub fn get_all_metadata_map(&self) -> HashMap<String, TrackMetadata> {
        let mut map = HashMap::new();
        let guard = self.conn.lock();
        if let Some(db) = guard.as_ref() {
            if let Ok(mut stmt) =
                db.prepare("SELECT file_path, mtime, data_json FROM metadata_cache;")
            {
                if let Ok(rows) = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, f64>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                }) {
                    for (path, mtime, data_json) in rows.flatten() {
                        if let Ok(data) = serde_json::from_str::<Value>(&data_json) {
                            map.insert(path, TrackMetadata { mtime, data });
                        }
                    }
                }
            }
        }
        map
    }

    pub fn cleanup_metadata_not_in(&self, existing_paths: &HashSet<String>) {
        let mut guard = self.conn.lock();
        if let Some(db) = guard.as_mut() {
            let to_delete: Vec<String> = {
                let Ok(mut stmt) = db.prepare("SELECT file_path FROM metadata_cache;") else {
                    return;
                };
                let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) else {
                    return;
                };
                rows.flatten().filter(|p| !existing_paths.contains(p)).collect()
            };
            if !to_delete.is_empty() {
                if let Ok(tx) = db.transaction() {
                    if let Ok(mut del) = tx.prepare_cached("DELETE FROM metadata_cache WHERE file_path = ?1;") {
                        for p in to_delete {
                            let _ = del.execute([p]);
                        }
                    }
                    let _ = tx.commit();
                }
            }
        }
    }

    // ==========================================
    // THEME COLORS CACHE
    // ==========================================

    pub fn get_theme_color(&self, key: &str) -> Option<ThemeColors> {
        let guard = self.conn.lock();
        let db = guard.as_ref()?;
        let row: Option<(Option<String>, Option<String>, Option<String>)> = db
            .query_row(
                "SELECT primary60, secondary30, accent10 FROM theme_colors WHERE key = ?1;",
                [key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .ok()
            .flatten();
        row.and_then(|(p, s, a)| {
            let p60 = p.unwrap_or_default();
            if p60.is_empty() {
                None
            } else {
                Some(ThemeColors {
                    primary60: p60,
                    secondary30: s.unwrap_or_default(),
                    accent10: a.unwrap_or_default(),
                })
            }
        })
    }

    pub fn get_all_theme_colors(&self) -> HashMap<String, ThemeColors> {
        let mut map = HashMap::new();
        let guard = self.conn.lock();
        if let Some(db) = guard.as_ref() {
            if let Ok(mut stmt) =
                db.prepare("SELECT key, primary60, secondary30, accent10 FROM theme_colors;")
            {
                if let Ok(rows) = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                        r.get::<_, Option<String>>(3)?,
                    ))
                }) {
                    for (key, p, s, a) in rows.flatten() {
                        let p60 = p.unwrap_or_default();
                        if !p60.is_empty() {
                            map.insert(
                                key,
                                ThemeColors {
                                    primary60: p60,
                                    secondary30: s.unwrap_or_default(),
                                    accent10: a.unwrap_or_default(),
                                },
                            );
                        }
                    }
                }
            }
        }
        map
    }

    pub fn set_theme_color(&self, key: &str, colors: &ThemeColors) {
        let guard = self.conn.lock();
        if let Some(db) = guard.as_ref() {
            let _ = db.execute(
                "INSERT OR REPLACE INTO theme_colors (key, primary60, secondary30, accent10, updated_at) VALUES (?1, ?2, ?3, ?4, ?5);",
                params![key, colors.primary60, colors.secondary30, colors.accent10, now_ms()],
            );
        }
    }

    pub fn batch_set_theme_colors(&self, items: &[(String, ThemeColors)]) {
        if items.is_empty() {
            return;
        }
        let mut guard = self.conn.lock();
        if let Some(db) = guard.as_mut() {
            if let Ok(tx) = db.transaction() {
                let now = now_ms();
                if let Ok(mut stmt) = tx.prepare_cached(
                    "INSERT OR REPLACE INTO theme_colors (key, primary60, secondary30, accent10, updated_at) VALUES (?1, ?2, ?3, ?4, ?5);",
                ) {
                    for (k, c) in items {
                        let _ = stmt.execute(params![k, c.primary60, c.secondary30, c.accent10, now]);
                    }
                }
                let _ = tx.commit();
            }
        }
    }

    // ==========================================
    // LIBRARY CACHE & LIBRARY TRACKS
    // ==========================================

    pub fn get_library_cache(&self) -> Option<LibraryCacheData> {
        let guard = self.conn.lock();
        let db = guard.as_ref()?;
        let row = db
            .query_row(
                "SELECT library_path, library_paths_json, multi_artist_version, dsd_version, tracks_json, playlists_json, pre_aggregated_json FROM library_cache WHERE id = 'current_library';",
                [],
                |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<i64>>(2)?,
                        r.get::<_, Option<i64>>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, Option<String>>(6)?,
                    ))
                },
            )
            .optional()
            .ok()
            .flatten()?;

        let tracks_raw = row.4?;
        let tracks: Vec<Value> = if tracks_raw == "__DEFERRED__" {
            let mut stmt = db.prepare("SELECT track_json FROM library_tracks;").ok()?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0)).ok()?;
            rows.flatten()
                .filter_map(|s| serde_json::from_str::<Value>(&s).ok())
                .collect()
        } else {
            serde_json::from_str::<Vec<Value>>(&tracks_raw).unwrap_or_default()
        };

        Some(LibraryCacheData {
            library_path: row.0.unwrap_or_default(),
            library_paths: row
                .1
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default(),
            multi_artist_version: row.2.unwrap_or(2),
            dsd_version: row.3.unwrap_or(1),
            tracks,
            playlists: row
                .5
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or_default(),
            pre_aggregated: row
                .6
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or(Value::Null),
        })
    }

    pub fn set_library_cache(&self, data: &LibraryCacheData) {
        {
            let mut guard = self.conn.lock();
            if let Some(db) = guard.as_mut() {
                if let Ok(tx) = db.transaction() {
                    let now = now_ms();
                    let _ = tx.execute(
                        "INSERT OR REPLACE INTO library_cache (id, library_path, library_paths_json, multi_artist_version, dsd_version, tracks_json, playlists_json, pre_aggregated_json, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9);",
                        params![
                            "current_library",
                            data.library_path,
                            serde_json::to_string(&data.library_paths).unwrap_or_else(|_| "[]".into()),
                            data.multi_artist_version,
                            data.dsd_version,
                            "__DEFERRED__",
                            serde_json::to_string(&data.playlists).unwrap_or_else(|_| "[]".into()),
                            serde_json::to_string(&data.pre_aggregated).unwrap_or_else(|_| "null".into()),
                            now
                        ],
                    );

                    let _ = tx.execute("DELETE FROM library_tracks;", []);
                    if let Ok(mut upsert) = tx.prepare_cached(
                        "INSERT OR REPLACE INTO library_tracks (id, file_path, title, artist, album, genre, duration, year, format, bitrate, sample_rate, bit_depth, is_dsd, has_lyrics, is_hi_res, cover_art, theme_primary, theme_secondary, theme_accent, track_json, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21);",
                    ) {
                        for t in &data.tracks {
                            let tid = t
                                .get("id")
                                .and_then(|v| v.as_str())
                                .or_else(|| t.get("filePath").and_then(|v| v.as_str()))
                                .unwrap_or("");
                            if tid.is_empty() {
                                continue;
                            }
                            let fp = t.get("filePath").and_then(|v| v.as_str()).unwrap_or(tid);
                            let (has_lyrics, is_hi_res) = track_flags(t);
                            let _ = upsert.execute(params![
                                tid,
                                fp,
                                t.get("title").and_then(|v| v.as_str()).unwrap_or(""),
                                t.get("artist").and_then(|v| v.as_str()).unwrap_or(""),
                                t.get("album").and_then(|v| v.as_str()).unwrap_or(""),
                                t.get("genre").and_then(|v| v.as_str()).unwrap_or(""),
                                t.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0),
                                t.get("year").and_then(|v| v.as_i64()),
                                t.get("format").and_then(|v| v.as_str()).unwrap_or(""),
                                t.get("bitrate").and_then(|v| v.as_i64()).unwrap_or(0),
                                t.get("sampleRate").and_then(|v| v.as_i64()).unwrap_or(0),
                                t.get("bitDepth").and_then(|v| v.as_i64()).unwrap_or(0),
                                if t.get("isDsd").and_then(|v| v.as_bool()).unwrap_or(false) { 1 } else { 0 },
                                has_lyrics,
                                is_hi_res,
                                t.get("coverArt").and_then(|v| v.as_str()),
                                t.pointer("/themeColors/primary60").and_then(|v| v.as_str()),
                                t.pointer("/themeColors/secondary30").and_then(|v| v.as_str()),
                                t.pointer("/themeColors/accent10").and_then(|v| v.as_str()),
                                serde_json::to_string(t).unwrap_or_else(|_| "{}".into()),
                                now
                            ]);
                        }
                    }
                    let _ = tx.commit();
                }
            }
        }
        self.checkpoint("PASSIVE");
        self.checkpoint_if_needed();
    }

    pub fn update_single_track<F>(&self, file_path: &str, update_fn: F) -> bool
    where
        F: FnOnce(&mut Value),
    {
        if file_path.is_empty() {
            return false;
        }
        let mut guard = self.conn.lock();
        let Some(db) = guard.as_mut() else {
            return false;
        };
        let now = now_ms();
        let candidate_keys = candidate_path_keys(file_path);

        let Ok(tx) = db.transaction() else {
            return false;
        };

        let matched = find_track_row_tx(&tx, file_path, &candidate_keys);
        let mut track_val: Value = matched
            .as_ref()
            .and_then(|(_, _, json_s)| serde_json::from_str::<Value>(json_s).ok())
            .unwrap_or_else(|| json!({ "id": file_path, "filePath": file_path }));

        update_fn(&mut track_val);
        let track_id = matched
            .as_ref()
            .map(|(id, _, _)| id.clone())
            .or_else(|| track_val.get("id").and_then(|v| v.as_str()).map(|s| s.to_string()))
            .unwrap_or_else(|| file_path.to_string());

        let (has_lyrics, is_hi_res) = track_flags(&track_val);
        let track_json = serde_json::to_string(&track_val).unwrap_or_else(|_| "{}".into());

        if let Some((matched_id, _, _)) = matched {
            let _ = tx.execute(
                "UPDATE library_tracks SET title = ?1, artist = ?2, album = ?3, duration = ?4, format = ?5, year = ?6, genre = ?7, has_lyrics = ?8, is_hi_res = ?9, sample_rate = ?10, bit_depth = ?11, cover_art = ?12, track_json = ?13, updated_at = ?14 WHERE id = ?15;",
                params![
                    track_val.get("title").and_then(|v| v.as_str()).unwrap_or(""),
                    track_val.get("artist").and_then(|v| v.as_str()).unwrap_or(""),
                    track_val.get("album").and_then(|v| v.as_str()).unwrap_or(""),
                    track_val.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0),
                    track_val.get("format").and_then(|v| v.as_str()).unwrap_or(""),
                    track_val.get("year").and_then(|v| v.as_i64()),
                    track_val.get("genre").and_then(|v| v.as_str()).unwrap_or(""),
                    has_lyrics,
                    is_hi_res,
                    track_val.get("sampleRate").and_then(|v| v.as_i64()).unwrap_or(0),
                    track_val.get("bitDepth").and_then(|v| v.as_i64()).unwrap_or(0),
                    track_val.get("coverArt").and_then(|v| v.as_str()),
                    track_json,
                    now,
                    matched_id
                ],
            );
        } else {
            let fp = track_val
                .get("filePath")
                .and_then(|v| v.as_str())
                .unwrap_or(&track_id);
            let _ = tx.execute(
                "INSERT OR REPLACE INTO library_tracks (id, file_path, title, artist, album, genre, duration, year, format, bitrate, sample_rate, bit_depth, is_dsd, has_lyrics, is_hi_res, cover_art, theme_primary, theme_secondary, theme_accent, track_json, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21);",
                params![
                    track_id,
                    fp,
                    track_val.get("title").and_then(|v| v.as_str()).unwrap_or(""),
                    track_val.get("artist").and_then(|v| v.as_str()).unwrap_or(""),
                    track_val.get("album").and_then(|v| v.as_str()).unwrap_or(""),
                    track_val.get("genre").and_then(|v| v.as_str()).unwrap_or(""),
                    track_val.get("duration").and_then(|v| v.as_f64()).unwrap_or(0.0),
                    track_val.get("year").and_then(|v| v.as_i64()),
                    track_val.get("format").and_then(|v| v.as_str()).unwrap_or(""),
                    track_val.get("bitrate").and_then(|v| v.as_i64()).unwrap_or(0),
                    track_val.get("sampleRate").and_then(|v| v.as_i64()).unwrap_or(0),
                    track_val.get("bitDepth").and_then(|v| v.as_i64()).unwrap_or(0),
                    if track_val.get("isDsd").and_then(|v| v.as_bool()).unwrap_or(false) { 1 } else { 0 },
                    has_lyrics,
                    is_hi_res,
                    track_val.get("coverArt").and_then(|v| v.as_str()),
                    track_val.pointer("/themeColors/primary60").and_then(|v| v.as_str()),
                    track_val.pointer("/themeColors/secondary30").and_then(|v| v.as_str()),
                    track_val.pointer("/themeColors/accent10").and_then(|v| v.as_str()),
                    track_json,
                    now
                ],
            );
        }

        // Keep library_cache deferred so next get_library_cache reads updated library_tracks cleanly
        let _ = tx.execute(
            "UPDATE library_cache SET tracks_json = '__DEFERRED__', pre_aggregated_json = NULL, updated_at = ?1 WHERE id = 'current_library';",
            params![now],
        );

        tx.commit().is_ok()
    }

    pub fn remove_library_tracks(&self, file_paths: &[String]) {
        if file_paths.is_empty() {
            return;
        }
        let mut guard = self.conn.lock();
        let Some(db) = guard.as_mut() else {
            return;
        };
        let Ok(tx) = db.transaction() else {
            return;
        };
        let mut keys_to_remove = HashSet::new();
        for fp in file_paths {
            for k in candidate_path_keys(fp) {
                keys_to_remove.insert(k);
            }
        }
        for k in &keys_to_remove {
            let _ = tx.execute("DELETE FROM library_tracks WHERE id = ?1 OR file_path = ?1;", [k]);
            let _ = tx.execute("DELETE FROM metadata_cache WHERE file_path = ?1;", [k]);
            let _ = tx.execute("DELETE FROM theme_colors WHERE key = ?1;", [k]);
            let _ = tx.execute("DELETE FROM waveform_cache WHERE file_path = ?1;", [k]);
            let _ = tx.execute("DELETE FROM favorite_tracks WHERE file_path = ?1;", [k]);
            let _ = tx.execute("DELETE FROM track_lyric_offsets WHERE file_path = ?1;", [k]);
        }
        let _ = tx.execute(
            "UPDATE library_cache SET tracks_json = '__DEFERRED__', pre_aggregated_json = NULL, updated_at = ?1 WHERE id = 'current_library';",
            params![now_ms()],
        );
        let _ = tx.commit();
    }

    pub fn remove_cue_track_from_library(&self, track_id: &str) {
        let Some(frag_idx) = track_id.find("#track-") else {
            return;
        };
        let base_id = &track_id[..frag_idx];
        let suffix = &track_id[frag_idx..];
        let mut keys_to_remove = HashSet::new();
        keys_to_remove.insert(track_id.to_string());
        for b in candidate_path_keys(base_id) {
            keys_to_remove.insert(format!("{b}{suffix}"));
        }

        let mut guard = self.conn.lock();
        let Some(db) = guard.as_mut() else {
            return;
        };
        let Ok(tx) = db.transaction() else {
            return;
        };
        for k in &keys_to_remove {
            let _ = tx.execute("DELETE FROM library_tracks WHERE id = ?1 OR file_path = ?1;", [k]);
            let _ = tx.execute("DELETE FROM metadata_cache WHERE file_path = ?1;", [k]);
            let _ = tx.execute("DELETE FROM theme_colors WHERE key = ?1;", [k]);
            let _ = tx.execute("DELETE FROM favorite_tracks WHERE file_path = ?1;", [k]);
            let _ = tx.execute("DELETE FROM track_lyric_offsets WHERE file_path = ?1;", [k]);
        }
        let _ = tx.execute(
            "UPDATE library_cache SET tracks_json = '__DEFERRED__', pre_aggregated_json = NULL, updated_at = ?1 WHERE id = 'current_library';",
            params![now_ms()],
        );
        let _ = tx.commit();
    }

    pub fn count_other_cue_siblings_for_audio(&self, audio_file_path: &str) -> i64 {
        let norm_audio = normalize_path_key(audio_file_path);
        if norm_audio.is_empty() {
            return -1;
        }
        let guard = self.conn.lock();
        let Some(db) = guard.as_ref() else {
            return -1;
        };
        let mut counted = HashSet::new();
        if let Ok(mut stmt) = db.prepare("SELECT id FROM library_tracks WHERE file_path = ?1;") {
            for k in candidate_path_keys(audio_file_path) {
                if let Ok(rows) = stmt.query_map([&k], |r| r.get::<_, String>(0)) {
                    for id in rows.flatten() {
                        if id.contains("#track-") {
                            counted.insert(normalize_virtual_path_key(&id));
                        }
                    }
                }
            }
        }
        counted.len() as i64
    }

    pub fn count_cue_tracks_using_cue_file(
        &self,
        cue_file_path: &str,
        exclude_audio_file: Option<&str>,
    ) -> i64 {
        let norm_cue = normalize_path_key(cue_file_path);
        if norm_cue.is_empty() {
            return -1;
        }
        let norm_exclude = exclude_audio_file.map(normalize_path_key).unwrap_or_default();
        let guard = self.conn.lock();
        let Some(db) = guard.as_ref() else {
            return -1;
        };
        let mut counted = HashSet::new();
        if let Ok(mut stmt) = db.prepare("SELECT id, file_path, track_json FROM library_tracks;") {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            }) {
                for (id, fp, tj) in rows.flatten() {
                    if !id.contains("#track-") && !fp.contains("#track-") {
                        continue;
                    }
                    if let Ok(obj) = serde_json::from_str::<Value>(&tj) {
                        let cue_ref = obj.get("cueFilePath").and_then(|v| v.as_str()).unwrap_or("");
                        if normalize_path_key(cue_ref) != norm_cue {
                            continue;
                        }
                        let audio_ref = obj.get("filePath").and_then(|v| v.as_str()).unwrap_or(&fp);
                        if !norm_exclude.is_empty() && normalize_path_key(audio_ref) == norm_exclude {
                            continue;
                        }
                        counted.insert(normalize_virtual_path_key(if id.is_empty() { &fp } else { &id }));
                    }
                }
            }
        }
        counted.len() as i64
    }

    pub fn remove_tracks_by_directory_prefix(&self, dir_path: &str) {
        let clean_dir = dir_path.trim().trim_end_matches(['/', '\\']);
        if clean_dir.is_empty() {
            return;
        }
        let prefix_slash = format!("{}/", clean_dir.replace('\\', "/"));
        let prefix_bslash = format!("{}\\", clean_dir.replace('/', "\\"));
        let prefix_url = Url::from_file_path(clean_dir)
            .map(|u| {
                let s = u.to_string();
                if s.ends_with('/') { s } else { format!("{s}/") }
            })
            .unwrap_or_default();

        let mut guard = self.conn.lock();
        let Some(db) = guard.as_mut() else {
            return;
        };
        let Ok(tx) = db.transaction() else {
            return;
        };
        let ps = format!("{prefix_slash}%");
        let pb = format!("{prefix_bslash}%");
        let pu = format!("{prefix_url}%");

        let _ = tx.execute(
            "DELETE FROM library_tracks WHERE file_path = ?1 OR id = ?1 OR file_path LIKE ?2 OR id LIKE ?2 OR file_path LIKE ?3 OR id LIKE ?3 OR (length(?4) > 0 AND (file_path LIKE ?5 OR id LIKE ?5));",
            params![clean_dir, ps, pb, prefix_url, pu],
        );
        for tbl in [
            "metadata_cache",
            "waveform_cache",
            "favorite_tracks",
            "track_lyric_offsets",
        ] {
            let sql = format!(
                "DELETE FROM {tbl} WHERE file_path = ?1 OR file_path LIKE ?2 OR file_path LIKE ?3 OR (length(?4) > 0 AND file_path LIKE ?5);"
            );
            let _ = tx.execute(&sql, params![clean_dir, ps, pb, prefix_url, pu]);
        }
        let _ = tx.execute(
            "DELETE FROM theme_colors WHERE key = ?1 OR key LIKE ?2 OR key LIKE ?3 OR (length(?4) > 0 AND key LIKE ?5);",
            params![clean_dir, ps, pb, prefix_url, pu],
        );
        let _ = tx.execute(
            "UPDATE library_cache SET tracks_json = '__DEFERRED__', pre_aggregated_json = NULL, updated_at = ?1 WHERE id = 'current_library';",
            params![now_ms()],
        );
        let _ = tx.commit();
    }

    // ==========================================
    // WAVEFORM, FAVORITES, LYRIC OFFSETS, PLAYLISTS, ONLINE LYRICS
    // ==========================================

    pub fn get_waveform_cache(&self, file_path: &str, mtime: Option<f64>) -> Option<Vec<f64>> {
        let guard = self.conn.lock();
        let db = guard.as_ref()?;
        for k in candidate_path_keys(file_path) {
            if let Ok(Some((row_mtime, peaks_json))) = db
                .query_row(
                    "SELECT mtime, peaks_json FROM waveform_cache WHERE file_path = ?1;",
                    [&k],
                    |r| Ok((r.get::<_, Option<f64>>(0)?, r.get::<_, String>(1)?)),
                )
                .optional()
            {
                if let (Some(req_m), Some(cached_m)) = (mtime, row_mtime) {
                    if (req_m - cached_m).abs() > 0.001 {
                        return None;
                    }
                }
                if let Ok(peaks) = serde_json::from_str::<Vec<f64>>(&peaks_json) {
                    return Some(peaks);
                }
            }
        }
        None
    }

    pub fn set_waveform_cache(&self, file_path: &str, mtime: f64, peaks: &[f64]) {
        let guard = self.conn.lock();
        if let Some(db) = guard.as_ref() {
            let peaks_json = serde_json::to_string(peaks).unwrap_or_else(|_| "[]".into());
            let _ = db.execute(
                "INSERT OR REPLACE INTO waveform_cache (file_path, mtime, peaks_json, updated_at) VALUES (?1, ?2, ?3, ?4);",
                params![file_path, mtime, peaks_json, now_ms()],
            );
        }
    }

    pub fn get_favorite_tracks(&self) -> Vec<String> {
        let guard = self.conn.lock();
        let Some(db) = guard.as_ref() else {
            return vec![];
        };
        let Ok(mut stmt) = db.prepare("SELECT file_path FROM favorite_tracks ORDER BY added_at ASC;") else {
            return vec![];
        };
        let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) else {
            return vec![];
        };
        rows.flatten().collect()
    }

    pub fn toggle_favorite_tracks(&self, paths: &[String], is_favorite: Option<bool>) -> bool {
        if paths.is_empty() {
            return false;
        }
        let mut guard = self.conn.lock();
        let Some(db) = guard.as_mut() else {
            return false;
        };
        let Ok(tx) = db.transaction() else {
            return false;
        };
        let now = now_ms();
        let mut last_status = is_favorite.unwrap_or(true);
        for p in paths {
            if p.is_empty() {
                continue;
            }
            let candidates = candidate_path_keys(p);
            let mut found_key: Option<String> = None;
            for k in &candidates {
                if let Ok(Some(row_k)) = tx
                    .query_row(
                        "SELECT file_path FROM favorite_tracks WHERE file_path = ?1 LIMIT 1;",
                        [k],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                {
                    found_key = Some(row_k);
                    break;
                }
            }
            let target = is_favorite.unwrap_or(found_key.is_none());
            last_status = target;
            if target {
                let _ = tx.execute(
                    "INSERT OR REPLACE INTO favorite_tracks (file_path, added_at) VALUES (?1, ?2);",
                    params![p, now],
                );
            } else {
                if let Some(fk) = found_key {
                    let _ = tx.execute("DELETE FROM favorite_tracks WHERE file_path = ?1;", [fk]);
                }
                let _ = tx.execute("DELETE FROM favorite_tracks WHERE file_path = ?1;", [p]);
            }
        }
        let _ = tx.commit();
        last_status
    }

    pub fn get_all_track_lyric_offsets(&self) -> HashMap<String, f64> {
        let mut map = HashMap::new();
        let guard = self.conn.lock();
        if let Some(db) = guard.as_ref() {
            if let Ok(mut stmt) = db.prepare("SELECT file_path, offset_sec FROM track_lyric_offsets;") {
                if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?))) {
                    for (fp, off) in rows.flatten() {
                        map.insert(fp, off);
                    }
                }
            }
        }
        map
    }

    pub fn set_track_lyric_offset(&self, file_path: &str, offset_sec: f64) {
        let guard = self.conn.lock();
        if let Some(db) = guard.as_ref() {
            let _ = db.execute(
                "INSERT OR REPLACE INTO track_lyric_offsets (file_path, offset_sec, updated_at) VALUES (?1, ?2, ?3);",
                params![file_path, offset_sec, now_ms()],
            );
        }
    }

    pub fn get_smart_playlists(&self) -> Vec<Value> {
        let guard = self.conn.lock();
        let Some(db) = guard.as_ref() else {
            return vec![];
        };
        let Ok(mut stmt) = db.prepare(
            "SELECT id, name, rules_json, created_at, updated_at FROM smart_playlists ORDER BY updated_at DESC;",
        ) else {
            return vec![];
        };
        let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<i64>>(3)?,
                r.get::<_, Option<i64>>(4)?,
            ))
        }) else {
            return vec![];
        };
        rows.flatten()
            .map(|(id, name, rules_json, created_at, updated_at)| {
                let rules: Value = serde_json::from_str(&rules_json).unwrap_or_else(|_| json!([]));
                json!({
                    "id": id,
                    "name": name,
                    "rules": rules,
                    "createdAt": created_at,
                    "updatedAt": updated_at
                })
            })
            .collect()
    }

    pub fn save_smart_playlist(&self, playlist: &Value) {
        let now = now_ms();
        let id = playlist
            .get("id")
            .and_then(|v| v.as_str())
            .or_else(|| playlist.get("name").and_then(|v| v.as_str()))
            .map(|s| s.to_string())
            .unwrap_or_else(|| now.to_string());
        let name = playlist
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("Untitled Playlist");
        let rules = playlist
            .get("rules")
            .or_else(|| playlist.get("rules_json"))
            .cloned()
            .unwrap_or_else(|| json!([]));
        let rules_json = match rules {
            Value::String(s) => s,
            other => serde_json::to_string(&other).unwrap_or_else(|_| "[]".into()),
        };
        let created_at = playlist
            .get("createdAt")
            .or_else(|| playlist.get("created_at"))
            .and_then(|v| v.as_i64())
            .unwrap_or(now);

        let guard = self.conn.lock();
        if let Some(db) = guard.as_ref() {
            let _ = db.execute(
                "INSERT OR REPLACE INTO smart_playlists (id, name, rules_json, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5);",
                params![id, name, rules_json, created_at, now],
            );
        }
    }

    pub fn delete_smart_playlist(&self, id: &str) {
        let guard = self.conn.lock();
        if let Some(db) = guard.as_ref() {
            let _ = db.execute("DELETE FROM smart_playlists WHERE id = ?1;", [id]);
        }
    }

    pub fn get_user_playlists(&self) -> Vec<Value> {
        let guard = self.conn.lock();
        let Some(db) = guard.as_ref() else {
            return vec![];
        };
        let Ok(mut stmt) = db.prepare(
            "SELECT id, name, description, tracks_json, cover_art, created_at, updated_at FROM user_playlists ORDER BY updated_at DESC;",
        ) else {
            return vec![];
        };
        let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<i64>>(5)?,
                r.get::<_, Option<i64>>(6)?,
            ))
        }) else {
            return vec![];
        };
        rows.flatten()
            .map(|(id, name, desc, tracks_json, cover_art, created_at, updated_at)| {
                let tracks: Value = serde_json::from_str(&tracks_json).unwrap_or_else(|_| json!([]));
                let now = now_ms();
                let upd = updated_at.unwrap_or(now);
                let cre = created_at.unwrap_or(upd);
                json!({
                    "id": id,
                    "name": name,
                    "description": desc.unwrap_or_default(),
                    "tracks": tracks,
                    "trackIds": tracks,
                    "coverArt": cover_art,
                    "thumbnail": cover_art,
                    "createdAt": cre,
                    "updatedAt": upd
                })
            })
            .collect()
    }

    pub fn save_user_playlist(&self, playlist: &Value) {
        let now = now_ms();
        let id = playlist
            .get("id")
            .and_then(|v| v.as_str())
            .or_else(|| playlist.get("name").and_then(|v| v.as_str()))
            .map(|s| s.to_string())
            .unwrap_or_else(|| now.to_string());
        let name = playlist
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("Untitled Playlist");
        let description = playlist
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let raw_tracks = playlist
            .get("trackIds")
            .or_else(|| playlist.get("tracks"))
            .or_else(|| playlist.get("tracks_json"))
            .cloned()
            .unwrap_or_else(|| json!([]));
        let tracks_json = match raw_tracks {
            Value::String(s) => s,
            other => serde_json::to_string(&other).unwrap_or_else(|_| "[]".into()),
        };
        let cover_art = playlist
            .get("thumbnail")
            .or_else(|| playlist.get("coverArt"))
            .or_else(|| playlist.get("cover_art"))
            .and_then(|v| v.as_str());
        let created_at = playlist
            .get("createdAt")
            .or_else(|| playlist.get("created_at"))
            .and_then(|v| v.as_i64())
            .unwrap_or(now);
        let updated_at = playlist
            .get("updatedAt")
            .or_else(|| playlist.get("updated_at"))
            .and_then(|v| v.as_i64())
            .unwrap_or(now);

        let guard = self.conn.lock();
        if let Some(db) = guard.as_ref() {
            let _ = db.execute(
                "INSERT OR REPLACE INTO user_playlists (id, name, description, tracks_json, cover_art, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7);",
                params![id, name, description, tracks_json, cover_art, created_at, updated_at],
            );
        }
    }

    pub fn delete_user_playlist(&self, id: &str) {
        let guard = self.conn.lock();
        if let Some(db) = guard.as_ref() {
            let _ = db.execute("DELETE FROM user_playlists WHERE id = ?1;", [id]);
        }
    }

    pub fn get_online_lyric(&self, key: &str) -> Option<(String, bool, String)> {
        let guard = self.conn.lock();
        let db = guard.as_ref()?;
        db.query_row(
            "SELECT lyrics, is_synced, source FROM online_lyrics_cache WHERE cache_key = ?1;",
            [key],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)? != 0,
                    r.get::<_, String>(2)?,
                ))
            },
        )
        .optional()
        .ok()
        .flatten()
    }

    pub fn set_online_lyric(
        &self,
        key: &str,
        title: &str,
        artist: &str,
        lyrics: &str,
        is_synced: bool,
        source: &str,
    ) {
        if key.is_empty() || lyrics.is_empty() {
            return;
        }
        let guard = self.conn.lock();
        if let Some(db) = guard.as_ref() {
            let _ = db.execute(
                "INSERT OR REPLACE INTO online_lyrics_cache (cache_key, title, artist, lyrics, is_synced, source, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7);",
                params![
                    key,
                    title,
                    artist,
                    lyrics,
                    if is_synced { 1 } else { 0 },
                    source,
                    now_ms()
                ],
            );
        }
    }

    pub fn clear_cache_table(&self, table: &str) {
        let guard = self.conn.lock();
        if let Some(db) = guard.as_ref() {
            let sql = match table {
                "waveform_cache" => "DELETE FROM waveform_cache;",
                "online_lyrics_cache" => "DELETE FROM online_lyrics_cache;",
                "theme_colors" => "DELETE FROM theme_colors;",
                "metadata_cache" => "DELETE FROM metadata_cache;",
                _ => return,
            };
            let _ = db.execute_batch(sql);
        }
    }

    pub fn delete_metadata_and_theme_keys(&self, keys: &[String]) {
        if keys.is_empty() {
            return;
        }
        let guard = self.conn.lock();
        if let Some(db) = guard.as_ref() {
            for k in keys {
                if k.is_empty() {
                    continue;
                }
                let _ = db.execute("DELETE FROM metadata_cache WHERE file_path = ?1;", params![k]);
                let _ = db.execute("DELETE FROM theme_colors WHERE key = ?1;", params![k]);
            }
        }
    }

    pub fn delete_theme_color(&self, key: &str) {
        if key.is_empty() {
            return;
        }
        let guard = self.conn.lock();
        if let Some(db) = guard.as_ref() {
            let _ = db.execute("DELETE FROM theme_colors WHERE key = ?1;", params![key]);
        }
    }

    pub fn get_cache_counts(&self) -> Value {
        let guard = self.conn.lock();
        let count_tbl = |tbl: &str| -> i64 {
            guard
                .as_ref()
                .and_then(|db| {
                    db.query_row(&format!("SELECT COUNT(*) FROM {tbl};"), [], |r| r.get(0))
                        .ok()
                })
                .unwrap_or(0)
        };
        json!({
            "metadata": count_tbl("metadata_cache"),
            "themeColors": count_tbl("theme_colors"),
            "waveform": count_tbl("waveform_cache"),
            "onlineLyrics": count_tbl("online_lyrics_cache"),
        })
    }

    // ==========================================
    // PLAY EVENTS & ANALYTICS
    // ==========================================

    pub fn record_play_event(&self, event: &PlayEventInput) -> i64 {
        if event.file_path.is_empty() {
            return 0;
        }
        let played_at = event
            .played_at
            .or(event.timestamp)
            .filter(|&t| t > 0)
            .unwrap_or_else(now_ms);
        let dur_raw = event.duration_sec.or(event.duration).unwrap_or(0.0);
        let duration_sec = if dur_raw.is_finite() && dur_raw > 0.0 {
            dur_raw
        } else {
            0.0
        };
        let is_lossless = if event.is_lossless.unwrap_or(false) { 1 } else { 0 };
        let is_dsd = if event.is_dsd.unwrap_or(false) { 1 } else { 0 };
        let audio_mode = event.audio_mode.as_deref().unwrap_or("webaudio");

        let mut guard = self.conn.lock();
        let Some(db) = guard.as_mut() else {
            return 0;
        };
        let Ok(tx) = db.transaction() else {
            return 0;
        };
        let res = tx.execute(
            "INSERT INTO play_events (file_path, title, artist, album, genre, format, sample_rate, bit_depth, is_lossless, is_dsd, audio_mode, duration_sec, played_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13);",
            params![
                event.file_path,
                event.title.as_deref().unwrap_or(""),
                event.artist.as_deref().unwrap_or(""),
                event.album.as_deref().unwrap_or(""),
                event.genre.as_deref().unwrap_or(""),
                event.format.as_deref().unwrap_or(""),
                event.sample_rate.unwrap_or(0),
                event.bit_depth.unwrap_or(0),
                is_lossless,
                is_dsd,
                audio_mode,
                duration_sec,
                played_at
            ],
        );
        if res.is_err() {
            return 0;
        }
        let inserted_id = tx.last_insert_rowid();
        let _ = tx.execute(
            "INSERT INTO play_stats (file_path, play_count, total_duration, last_played) VALUES (?1, 1, ?2, ?3) ON CONFLICT(file_path) DO UPDATE SET play_count = play_count + 1, total_duration = total_duration + excluded.total_duration, last_played = excluded.last_played;",
            params![event.file_path, duration_sec, now_ms()],
        );
        let _ = tx.commit();
        inserted_id
    }

    pub fn update_play_event_duration(
        &self,
        event_id: i64,
        duration_sec: f64,
        file_path: Option<&str>,
    ) {
        if event_id <= 0 {
            return;
        }
        let dur = if duration_sec.is_finite() && duration_sec > 0.0 {
            duration_sec
        } else {
            0.0
        };
        {
            let mut guard = self.conn.lock();
            let Some(db) = guard.as_mut() else {
                return;
            };
            let Ok(tx) = db.transaction() else {
                return;
            };
            let row: Option<(String, Option<f64>)> = tx
                .query_row(
                    "SELECT file_path, duration_sec FROM play_events WHERE id = ?1;",
                    [event_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .ok()
                .flatten();

            let (prev_dur, resolved_path) = match row {
                Some((fp, pd)) => (
                    pd.filter(|v| v.is_finite()).unwrap_or(0.0),
                    file_path.map(|s| s.to_string()).or(Some(fp)),
                ),
                None => (0.0, file_path.map(|s| s.to_string())),
            };

            let _ = tx.execute(
                "UPDATE play_events SET duration_sec = ?1 WHERE id = ?2;",
                params![dur, event_id],
            );

            if let Some(fp) = resolved_path {
                let delta = dur - prev_dur;
                if delta.abs() > f64::EPSILON {
                    let _ = tx.execute(
                        "UPDATE play_stats SET total_duration = MAX(0, total_duration + ?1), last_played = ?2 WHERE file_path = ?3;",
                        params![delta, now_ms(), fp],
                    );
                }
            }
            let _ = tx.commit();
        }
        self.checkpoint_if_needed();
    }

    pub fn get_advanced_listening_stats(&self, range_days: Option<i64>) -> AdvancedListeningStats {
        let num_days = range_days.filter(|&d| d > 0).map(|d| d.min(30)).unwrap_or(30);
        let since_time = range_days
            .filter(|&d| d > 0)
            .map(|d| now_ms() - d * 86_400 * 1000);

        let guard = self.conn.lock();
        let Some(db) = guard.as_ref() else {
            return empty_stats(num_days);
        };

        let rows: Vec<RawPlayRow> = if let Some(since) = since_time {
            let Ok(mut stmt) = db.prepare(
                "SELECT file_path, title, artist, album, genre, format, sample_rate, bit_depth, is_lossless, is_dsd, audio_mode, duration_sec, played_at FROM play_events WHERE played_at >= ?1 ORDER BY played_at ASC;",
            ) else {
                return empty_stats(num_days);
            };
            stmt.query_map([since], map_play_row)
                .ok()
                .map(|r| r.flatten().collect())
                .unwrap_or_default()
        } else {
            let Ok(mut stmt) = db.prepare(
                "SELECT file_path, title, artist, album, genre, format, sample_rate, bit_depth, is_lossless, is_dsd, audio_mode, duration_sec, played_at FROM play_events ORDER BY played_at ASC;",
            ) else {
                return empty_stats(num_days);
            };
            stmt.query_map([], map_play_row)
                .ok()
                .map(|r| r.flatten().collect())
                .unwrap_or_default()
        };

        if rows.is_empty() {
            let sql = if since_time.is_some() {
                "SELECT ps.file_path, ps.play_count, ps.total_duration, ps.last_played, lt.title, lt.artist, lt.album, lt.genre, lt.format, lt.sample_rate, lt.bit_depth, lt.is_dsd, lt.is_hi_res FROM play_stats ps LEFT JOIN library_tracks lt ON ps.file_path = lt.file_path WHERE ps.last_played >= ?1 ORDER BY ps.play_count DESC;"
            } else {
                "SELECT ps.file_path, ps.play_count, ps.total_duration, ps.last_played, lt.title, lt.artist, lt.album, lt.genre, lt.format, lt.sample_rate, lt.bit_depth, lt.is_dsd, lt.is_hi_res FROM play_stats ps LEFT JOIN library_tracks lt ON ps.file_path = lt.file_path ORDER BY ps.play_count DESC;"
            };
            if let Ok(mut stmt) = db.prepare(sql) {
                let fb_rows: Vec<FallbackStatRow> = if let Some(since) = since_time {
                    stmt.query_map([since], map_fallback_row)
                        .ok()
                        .map(|r| r.flatten().collect())
                        .unwrap_or_default()
                } else {
                    stmt.query_map([], map_fallback_row)
                        .ok()
                        .map(|r| r.flatten().collect())
                        .unwrap_or_default()
                };
                if !fb_rows.is_empty() {
                    return aggregate_fallback_stats(&fb_rows, num_days);
                }
            }
            return empty_stats(num_days);
        }

        aggregate_play_events(&rows, num_days)
    }
}

struct RawPlayRow {
    file_path: String,
    title: String,
    artist: String,
    album: String,
    genre: String,
    format: String,
    sample_rate: i64,
    bit_depth: i64,
    is_lossless: bool,
    is_dsd: bool,
    audio_mode: String,
    duration_sec: f64,
    played_at: i64,
}

struct FallbackStatRow {
    file_path: String,
    play_count: i64,
    duration_sec: f64,
    played_at: i64,
    title: String,
    artist: String,
    album: String,
    genre: String,
    format: String,
    sample_rate: i64,
    bit_depth: i64,
    is_dsd: bool,
    is_hi_res: bool,
}

fn map_play_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<RawPlayRow> {
    Ok(RawPlayRow {
        file_path: r.get::<_, String>(0)?,
        title: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
        artist: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
        album: r.get::<_, Option<String>>(3)?.unwrap_or_default(),
        genre: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
        format: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
        sample_rate: r.get::<_, Option<i64>>(6)?.unwrap_or(0),
        bit_depth: r.get::<_, Option<i64>>(7)?.unwrap_or(0),
        is_lossless: r.get::<_, Option<i64>>(8)?.unwrap_or(0) != 0,
        is_dsd: r.get::<_, Option<i64>>(9)?.unwrap_or(0) != 0,
        audio_mode: r.get::<_, Option<String>>(10)?.unwrap_or_default(),
        duration_sec: r.get::<_, Option<f64>>(11)?.unwrap_or(0.0),
        played_at: r.get::<_, i64>(12)?,
    })
}

fn map_fallback_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<FallbackStatRow> {
    Ok(FallbackStatRow {
        file_path: r.get::<_, String>(0)?,
        play_count: r.get::<_, Option<i64>>(1)?.unwrap_or(1),
        duration_sec: r.get::<_, Option<f64>>(2)?.unwrap_or(0.0),
        played_at: r.get::<_, Option<i64>>(3)?.unwrap_or(0),
        title: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
        artist: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
        album: r.get::<_, Option<String>>(6)?.unwrap_or_default(),
        genre: r.get::<_, Option<String>>(7)?.unwrap_or_default(),
        format: r.get::<_, Option<String>>(8)?.unwrap_or_default(),
        sample_rate: r.get::<_, Option<i64>>(9)?.unwrap_or(0),
        bit_depth: r.get::<_, Option<i64>>(10)?.unwrap_or(0),
        is_dsd: r.get::<_, Option<i64>>(11)?.unwrap_or(0) != 0,
        is_hi_res: r.get::<_, Option<i64>>(12)?.unwrap_or(0) != 0,
    })
}

fn find_track_row_tx(
    tx: &rusqlite::Transaction<'_>,
    file_path: &str,
    candidate_keys: &HashSet<String>,
) -> Option<(String, String, String)> {
    for key in candidate_keys {
        if let Ok(Some(row)) = tx
            .query_row(
                "SELECT id, file_path, track_json FROM library_tracks WHERE file_path = ?1 OR id = ?1 LIMIT 1;",
                [key],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)),
            )
            .optional()
        {
            return Some(row);
        }
    }

    if let Some(basename) = Path::new(file_path).file_name().and_then(|s| s.to_str()) {
        if !basename.is_empty() {
            let pat = format!("%{basename}%");
            if let Ok(mut stmt) = tx.prepare(
                "SELECT id, file_path, track_json FROM library_tracks WHERE file_path LIKE ?1 OR id LIKE ?1 LIMIT 10;",
            ) {
                let norm_target = normalize_path_key(file_path);
                if let Ok(rows) = stmt.query_map([&pat], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
                }) {
                    for (id, fp, tj) in rows.flatten() {
                        if normalize_path_key(&fp) == norm_target || normalize_path_key(&id) == norm_target {
                            return Some((id, fp, tj));
                        }
                    }
                }
            }
        }
    }
    None
}

fn track_flags(t: &Value) -> (i64, i64) {
    let has_lyrics = t
        .get("lyrics")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.trim().is_empty())
        || t.get("hasLyrics").and_then(|v| v.as_bool()).unwrap_or(false);
    let is_hi_res = t.get("isDsd").and_then(|v| v.as_bool()).unwrap_or(false)
        || t.get("sampleRate").and_then(|v| v.as_i64()).unwrap_or(0) >= 88_200
        || t.get("bitDepth").and_then(|v| v.as_i64()).unwrap_or(0) >= 24
        || t.get("isHiRes").and_then(|v| v.as_bool()).unwrap_or(false);
    (if has_lyrics { 1 } else { 0 }, if is_hi_res { 1 } else { 0 })
}

fn sanitize_legacy_play_events(db: &mut Connection) {
    let rows: Vec<(i64, f64, i64)> = {
        let Ok(mut stmt) =
            db.prepare("SELECT id, duration_sec, played_at FROM play_events ORDER BY played_at ASC;")
        else {
            return;
        };
        let Ok(mapped) = stmt.query_map([], |r| {
            Ok((r.get(0)?, r.get::<_, Option<f64>>(1)?.unwrap_or(0.0), r.get(2)?))
        }) else {
            return;
        };
        mapped.flatten().collect()
    };
    if rows.is_empty() {
        return;
    }

    let mut to_delete = Vec::new();
    let mut to_update = Vec::new();
    for i in 0..rows.len() {
        let (id, dur, played_at) = rows[i];
        if i + 1 < rows.len() {
            let next_played = rows[i + 1].2;
            let diff_sec = (next_played - played_at) as f64 / 1000.0;
            if diff_sec > 0.0 && diff_sec < dur - 1.0 {
                if diff_sec < 5.0 {
                    to_delete.push(id);
                } else {
                    to_update.push((id, diff_sec.round()));
                }
            }
        }
    }

    if to_delete.is_empty() && to_update.is_empty() {
        return;
    }
    if let Ok(tx) = db.transaction() {
        for id in to_delete {
            let _ = tx.execute("DELETE FROM play_events WHERE id = ?1;", [id]);
        }
        for (id, dur) in to_update {
            let _ = tx.execute("UPDATE play_events SET duration_sec = ?1 WHERE id = ?2;", params![dur, id]);
        }
        let _ = tx.execute("DELETE FROM play_stats;", []);
        let _ = tx.execute(
            "INSERT INTO play_stats (file_path, play_count, total_duration, last_played) SELECT file_path, COUNT(*), SUM(duration_sec), MAX(played_at) FROM play_events GROUP BY file_path;",
            [],
        );
        let _ = tx.commit();
    }
}

fn create_daily_map(num_days: i64) -> BTreeMap<String, (i64, f64)> {
    let mut map = BTreeMap::new();
    let today = Local::now().date_naive();
    for offset in (0..num_days).rev() {
        if let Some(d) = today.checked_sub_days(chrono::Days::new(offset as u64)) {
            map.insert(d.format("%Y-%m-%d").to_string(), (0, 0.0));
        }
    }
    map
}

fn empty_stats(num_days: i64) -> AdvancedListeningStats {
    let daily_activity = create_daily_map(num_days)
        .into_keys()
        .map(|date| DailyActivityItem {
            date,
            plays: 0,
            minutes: 0.0,
        })
        .collect();
    AdvancedListeningStats {
        overview: StatsOverview::default(),
        hourly_distribution: vec![0; 24],
        weekday_distribution: vec![0; 7],
        daily_activity,
        top_artists: vec![],
        top_albums: vec![],
        top_genres: vec![],
        format_breakdown: vec![],
        top_tracks: vec![],
    }
}

fn normalize_format(fmt: &str, is_dsd: bool, file_path: &str) -> String {
    if is_dsd {
        return "DSD/DSF".into();
    }
    let f = fmt.trim().to_uppercase();
    let ext = Path::new(file_path)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_uppercase();
    let target = if f.is_empty() { ext } else { f };
    match target.as_str() {
        "DSF" | "DFF" | "DSD" => "DSD/DSF".into(),
        "FLAC" => "FLAC".into(),
        "MP3" => "MP3".into(),
        "WAV" => "WAV".into(),
        "M4A" | "AAC" | "ALAC" | "MP4" => "M4A/AAC".into(),
        "OGG" | "OPUS" => "OGG/Opus".into(),
        "APE" | "WV" | "AIFF" | "AIF" => "Hi-Res Lossless".into(),
        _ if file_path.starts_with("http://") || file_path.starts_with("https://") => {
            "Online Stream".into()
        }
        "" => "Other".into(),
        other => other.to_string(),
    }
}

fn aggregate_play_events(rows: &[RawPlayRow], num_days: i64) -> AdvancedListeningStats {
    let total_plays = rows.len() as i64;
    let mut total_listen_seconds = 0.0;
    let mut lossless_count = 0i64;
    let mut hi_res_count = 0i64;
    let mut dsd_plays = 0i64;
    let mut bit_perfect_count = 0i64;

    let mut unique_tracks = HashSet::new();
    let mut unique_artists = HashSet::new();
    let mut unique_albums = HashSet::new();
    let mut hourly = vec![0i64; 24];
    let mut weekday = vec![0i64; 7];
    let mut daily_map = create_daily_map(num_days);

    let mut artist_map: HashMap<String, (i64, f64)> = HashMap::new();
    let mut album_map: HashMap<String, (String, String, i64, f64)> = HashMap::new();
    let mut genre_map: HashMap<String, i64> = HashMap::new();
    let mut total_genre_plays = 0i64;
    let mut format_map: HashMap<String, i64> = HashMap::new();
    let mut track_map: TrackStatsMap = HashMap::new();

    for r in rows {
        let dur = if r.duration_sec.is_finite() { r.duration_sec } else { 0.0 };
        total_listen_seconds += dur;

        if let Some(utc) = DateTime::from_timestamp_millis(r.played_at) {
            let local: DateTime<Local> = utc.with_timezone(&Local);
            let hr = local.hour() as usize;
            if hr < 24 {
                hourly[hr] += 1;
            }
            let wd = local.weekday().num_days_from_sunday() as usize;
            if wd < 7 {
                weekday[wd] += 1;
            }
            let date_key = local.format("%Y-%m-%d").to_string();
            if let Some(entry) = daily_map.get_mut(&date_key) {
                entry.0 += 1;
                entry.1 += dur;
            }
        }

        if !r.file_path.is_empty() {
            unique_tracks.insert(r.file_path.clone());
        }
        let clean_artist = r.artist.trim();
        let artist_known = !clean_artist.is_empty()
            && !clean_artist.eq_ignore_ascii_case("unknown artist")
            && !clean_artist.eq_ignore_ascii_case("unknown");
        if artist_known {
            unique_artists.insert(clean_artist.to_string());
        }

        let clean_album = r.album.trim();
        let album_known = !clean_album.is_empty()
            && !clean_album.eq_ignore_ascii_case("unknown album")
            && !clean_album.eq_ignore_ascii_case("unknown");
        if album_known {
            unique_albums.insert(format!("{clean_artist}:::{clean_album}"));
        }

        let fmt = normalize_format(&r.format, r.is_dsd, &r.file_path);
        *format_map.entry(fmt.clone()).or_insert(0) += 1;

        let fmt_upper = r.format.to_uppercase();
        let is_dsd = r.is_dsd || matches!(fmt_upper.as_str(), "DSF" | "DFF" | "DSD");
        if is_dsd {
            dsd_plays += 1;
        }
        let is_lossless = r.is_lossless
            || is_dsd
            || matches!(
                fmt_upper.as_str(),
                "FLAC" | "WAV" | "AIFF" | "APE" | "WV" | "ALAC"
            );
        if is_lossless {
            lossless_count += 1;
        }
        if is_dsd || r.sample_rate > 48_000 || r.bit_depth > 16 {
            hi_res_count += 1;
        }
        if matches!(
            r.audio_mode.as_str(),
            "bitperfect" | "wasapi" | "asio" | "bass"
        ) {
            bit_perfect_count += 1;
        }

        if artist_known {
            let e = artist_map.entry(clean_artist.to_string()).or_insert((0, 0.0));
            e.0 += 1;
            e.1 += dur;
        }
        if album_known {
            let key = format!("{clean_artist}:::{clean_album}");
            let e = album_map.entry(key).or_insert_with(|| {
                (
                    clean_album.to_string(),
                    if clean_artist.is_empty() {
                        "Unknown Artist".into()
                    } else {
                        clean_artist.to_string()
                    },
                    0,
                    0.0,
                )
            });
            e.2 += 1;
            e.3 += dur;
        }

        let clean_genre = r.genre.trim();
        if !clean_genre.is_empty()
            && !clean_genre.eq_ignore_ascii_case("unknown")
            && !clean_genre.eq_ignore_ascii_case("không rõ")
        {
            *genre_map.entry(clean_genre.to_string()).or_insert(0) += 1;
            total_genre_plays += 1;
        }

        let tk = if r.file_path.is_empty() {
            format!("{}-{}", r.title, clean_artist)
        } else {
            r.file_path.clone()
        };
        let entry = track_map.entry(tk).or_insert_with(|| {
            let title = if r.title.is_empty() {
                Path::new(&r.file_path)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Unknown")
                    .to_string()
            } else {
                r.title.clone()
            };
            (
                r.file_path.clone(),
                title,
                if clean_artist.is_empty() { "Unknown Artist".into() } else { clean_artist.to_string() },
                if clean_album.is_empty() { "Unknown Album".into() } else { clean_album.to_string() },
                fmt,
                0,
                0.0,
                r.played_at,
            )
        });
        entry.5 += 1;
        entry.6 += dur;
        if r.played_at > entry.7 {
            entry.7 = r.played_at;
        }
    }

    finalize_stats(
        total_plays,
        total_listen_seconds,
        unique_tracks.len(),
        unique_artists.len(),
        unique_albums.len(),
        lossless_count,
        hi_res_count,
        dsd_plays,
        bit_perfect_count,
        hourly,
        weekday,
        daily_map,
        artist_map,
        album_map,
        genre_map,
        total_genre_plays,
        format_map,
        track_map,
    )
}

fn aggregate_fallback_stats(rows: &[FallbackStatRow], num_days: i64) -> AdvancedListeningStats {
    let mut total_plays = 0i64;
    let mut total_listen_seconds = 0.0;
    let mut lossless_count = 0i64;
    let mut hi_res_count = 0i64;
    let mut dsd_plays = 0i64;
    let mut bit_perfect_count = 0i64;

    let mut unique_tracks = HashSet::new();
    let mut unique_artists = HashSet::new();
    let mut unique_albums = HashSet::new();
    let mut hourly = vec![0i64; 24];
    let mut weekday = vec![0i64; 7];
    let mut daily_map = create_daily_map(num_days);

    let mut artist_map: HashMap<String, (i64, f64)> = HashMap::new();
    let mut album_map: HashMap<String, (String, String, i64, f64)> = HashMap::new();
    let mut genre_map: HashMap<String, i64> = HashMap::new();
    let mut total_genre_plays = 0i64;
    let mut format_map: HashMap<String, i64> = HashMap::new();
    let mut track_map: TrackStatsMap = HashMap::new();

    for r in rows {
        let p = r.play_count.max(1);
        let dur = if r.duration_sec.is_finite() { r.duration_sec } else { 0.0 };
        total_plays += p;
        total_listen_seconds += dur;

        if r.played_at > 0 {
            if let Some(utc) = DateTime::from_timestamp_millis(r.played_at) {
                let local: DateTime<Local> = utc.with_timezone(&Local);
                let hr = local.hour() as usize;
                if hr < 24 {
                    hourly[hr] += p;
                }
                let wd = local.weekday().num_days_from_sunday() as usize;
                if wd < 7 {
                    weekday[wd] += p;
                }
                let date_key = local.format("%Y-%m-%d").to_string();
                if let Some(entry) = daily_map.get_mut(&date_key) {
                    entry.0 += p;
                    entry.1 += dur;
                }
            }
        }

        if !r.file_path.is_empty() {
            unique_tracks.insert(r.file_path.clone());
        }
        let clean_artist = r.artist.trim();
        let artist_known = !clean_artist.is_empty()
            && !clean_artist.eq_ignore_ascii_case("unknown artist")
            && !clean_artist.eq_ignore_ascii_case("unknown");
        if artist_known {
            unique_artists.insert(clean_artist.to_string());
        }
        let clean_album = r.album.trim();
        let album_known = !clean_album.is_empty()
            && !clean_album.eq_ignore_ascii_case("unknown album")
            && !clean_album.eq_ignore_ascii_case("unknown");
        if album_known {
            unique_albums.insert(format!("{clean_artist}:::{clean_album}"));
        }

        let fmt = normalize_format(&r.format, r.is_dsd, &r.file_path);
        *format_map.entry(fmt.clone()).or_insert(0) += p;

        let fmt_upper = r.format.to_uppercase();
        let is_dsd = r.is_dsd || matches!(fmt_upper.as_str(), "DSF" | "DFF" | "DSD");
        if is_dsd {
            dsd_plays += p;
        }
        if is_dsd
            || matches!(
                fmt_upper.as_str(),
                "FLAC" | "WAV" | "AIFF" | "APE" | "WV" | "ALAC"
            )
        {
            lossless_count += p;
        }
        let is_hi_res = r.is_hi_res || is_dsd || r.sample_rate > 48_000 || r.bit_depth > 16;
        if is_hi_res {
            hi_res_count += p;
        }
        if is_dsd || is_hi_res {
            bit_perfect_count += p;
        }

        if artist_known {
            let e = artist_map.entry(clean_artist.to_string()).or_insert((0, 0.0));
            e.0 += p;
            e.1 += dur;
        }
        if album_known {
            let key = format!("{clean_artist}:::{clean_album}");
            let e = album_map.entry(key).or_insert_with(|| {
                (
                    clean_album.to_string(),
                    if clean_artist.is_empty() {
                        "Unknown Artist".into()
                    } else {
                        clean_artist.to_string()
                    },
                    0,
                    0.0,
                )
            });
            e.2 += p;
            e.3 += dur;
        }
        let clean_genre = r.genre.trim();
        if !clean_genre.is_empty()
            && !clean_genre.eq_ignore_ascii_case("unknown")
            && !clean_genre.eq_ignore_ascii_case("không rõ")
        {
            *genre_map.entry(clean_genre.to_string()).or_insert(0) += p;
            total_genre_plays += p;
        }
        let title = if r.title.is_empty() {
            Path::new(&r.file_path)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("Unknown")
                .to_string()
        } else {
            r.title.clone()
        };
        track_map.insert(
            r.file_path.clone(),
            (
                r.file_path.clone(),
                title,
                if clean_artist.is_empty() { "Unknown Artist".into() } else { clean_artist.to_string() },
                if clean_album.is_empty() { "Unknown Album".into() } else { clean_album.to_string() },
                fmt,
                p,
                dur,
                r.played_at,
            ),
        );
    }

    finalize_stats(
        total_plays,
        total_listen_seconds,
        unique_tracks.len(),
        unique_artists.len(),
        unique_albums.len(),
        lossless_count,
        hi_res_count,
        dsd_plays,
        bit_perfect_count,
        hourly,
        weekday,
        daily_map,
        artist_map,
        album_map,
        genre_map,
        total_genre_plays,
        format_map,
        track_map,
    )
}

type TrackStatsMap = HashMap<String, (String, String, String, String, String, i64, f64, i64)>;

#[allow(clippy::too_many_arguments)]
fn finalize_stats(
    total_plays: i64,
    total_listen_seconds: f64,
    unique_tracks: usize,
    unique_artists: usize,
    unique_albums: usize,
    lossless_count: i64,
    hi_res_count: i64,
    dsd_plays: i64,
    bit_perfect_count: i64,
    hourly_distribution: Vec<i64>,
    weekday_distribution: Vec<i64>,
    daily_map: BTreeMap<String, (i64, f64)>,
    artist_map: HashMap<String, (i64, f64)>,
    album_map: HashMap<String, (String, String, i64, f64)>,
    genre_map: HashMap<String, i64>,
    total_genre_plays: i64,
    format_map: HashMap<String, i64>,
    track_map: TrackStatsMap,
) -> AdvancedListeningStats {
    let ratio = |cnt: i64| -> f64 {
        if total_plays > 0 {
            ((cnt as f64 / total_plays as f64) * 1000.0).round() / 1000.0
        } else {
            0.0
        }
    };

    let mut top_artists: Vec<TopArtistItem> = artist_map
        .into_iter()
        .map(|(name, (plays, secs))| TopArtistItem {
            name,
            plays,
            total_seconds: secs.round() as i64,
        })
        .collect();
    top_artists.sort_by(|a, b| b.plays.cmp(&a.plays).then(b.total_seconds.cmp(&a.total_seconds)));
    top_artists.truncate(10);

    let mut top_albums: Vec<TopAlbumItem> = album_map
        .into_values()
        .map(|(name, artist, plays, secs)| TopAlbumItem {
            name,
            artist,
            plays,
            total_seconds: secs.round() as i64,
        })
        .collect();
    top_albums.sort_by(|a, b| b.plays.cmp(&a.plays).then(b.total_seconds.cmp(&a.total_seconds)));
    top_albums.truncate(10);

    let mut top_genres: Vec<TopGenreItem> = genre_map
        .into_iter()
        .map(|(name, plays)| TopGenreItem {
            name,
            plays,
            percentage: if total_genre_plays > 0 {
                ((plays as f64 / total_genre_plays as f64) * 1000.0).round() / 10.0
            } else {
                0.0
            },
        })
        .collect();
    top_genres.sort_by_key(|a| std::cmp::Reverse(a.plays));
    top_genres.truncate(8);

    let mut format_breakdown: Vec<FormatBreakdownItem> = format_map
        .into_iter()
        .map(|(format, count)| FormatBreakdownItem {
            format,
            count,
            percentage: if total_plays > 0 {
                ((count as f64 / total_plays as f64) * 1000.0).round() / 10.0
            } else {
                0.0
            },
        })
        .collect();
    format_breakdown.sort_by_key(|a| std::cmp::Reverse(a.count));

    let mut top_tracks: Vec<TopTrackItem> = track_map
        .into_values()
        .map(
            |(file_path, title, artist, album, format, plays, secs, last_played)| TopTrackItem {
                file_path,
                title,
                artist,
                album,
                format,
                plays,
                total_seconds: secs.round() as i64,
                last_played,
            },
        )
        .collect();
    top_tracks.sort_by(|a, b| b.plays.cmp(&a.plays).then(b.total_seconds.cmp(&a.total_seconds)));
    top_tracks.truncate(15);

    let daily_activity = daily_map
        .into_iter()
        .map(|(date, (plays, secs))| DailyActivityItem {
            date,
            plays,
            minutes: ((secs / 60.0) * 10.0).round() / 10.0,
        })
        .collect();

    AdvancedListeningStats {
        overview: StatsOverview {
            total_plays,
            total_listen_seconds: total_listen_seconds.round() as i64,
            unique_tracks,
            unique_artists,
            unique_albums,
            lossless_ratio: ratio(lossless_count),
            hi_res_ratio: ratio(hi_res_count),
            dsd_plays,
            bit_perfect_ratio: ratio(bit_perfect_count),
        },
        hourly_distribution,
        weekday_distribution,
        daily_activity,
        top_artists,
        top_albums,
        top_genres,
        format_breakdown,
        top_tracks,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sqlite_schema_and_play_events_roundtrip() {
        let dir = std::env::temp_dir().join(format!("meis_test_db_{}", now_ms()));
        let db = SqliteStorage::open(&dir).expect("open db");

        db.set_metadata("Z:\\music\\a.flac", 1234.0, &json!({"title": "Song A"}));
        let meta = db.get_metadata("Z:\\music\\a.flac").expect("meta");
        assert_eq!(meta.data["title"], "Song A");

        let meta_map = db.get_all_metadata_map();
        assert_eq!(meta_map.get("Z:\\music\\a.flac").unwrap().data["title"], "Song A");

        db.batch_set_theme_colors(&[(
            "Z:\\music\\a.flac".into(),
            ThemeColors {
                primary60: "rgb(10, 20, 30)".into(),
                secondary30: "rgb(40, 50, 60)".into(),
                accent10: "rgb(200, 100, 50)".into(),
            },
        )]);
        let theme_map = db.get_all_theme_colors();
        assert_eq!(theme_map.get("Z:\\music\\a.flac").unwrap().primary60, "rgb(10, 20, 30)");
        db.shrink_memory();

        let ev_id = db.record_play_event(&PlayEventInput {
            file_path: "Z:\\music\\a.flac".into(),
            title: Some("Song A".into()),
            artist: Some("Artist 1".into()),
            album: Some("Album 1".into()),
            genre: Some("Pop".into()),
            format: Some("FLAC".into()),
            sample_rate: Some(96000),
            bit_depth: Some(24),
            is_lossless: Some(true),
            is_dsd: Some(false),
            audio_mode: Some("wasapi".into()),
            duration_sec: Some(5.0),
            duration: None,
            played_at: None,
            timestamp: None,
        });
        assert!(ev_id > 0);
        db.update_play_event_duration(ev_id, 25.0, Some("Z:\\music\\a.flac"));

        let stats = db.get_advanced_listening_stats(Some(7));
        assert_eq!(stats.overview.total_plays, 1);
        assert_eq!(stats.overview.total_listen_seconds, 25);
        assert_eq!(stats.overview.lossless_ratio, 1.0);
        assert_eq!(stats.overview.bit_perfect_ratio, 1.0);

        db.close();
        let _ = fs::remove_dir_all(&dir);
    }
}
