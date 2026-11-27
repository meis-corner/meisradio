use crate::audio::bass_manager::BassManager;
use crate::config::{AppPaths, ConfigManager};
use crate::db::sqlite_storage::SqliteStorage;
use crate::security::{is_blocked_ssrf_host, SecurityContext};
use crate::server::cover_service::CoverCacheState;
use crate::system::win32_utils::ChildJobGuard;
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU16};
use std::sync::Arc;
use std::time::Duration;

pub struct AppState {
    pub paths: AppPaths,
    pub config: ConfigManager,
    pub security: SecurityContext,
    pub db: SqliteStorage,
    pub covers: CoverCacheState,
    pub bass: Arc<BassManager>,
    pub http_client: reqwest::Client,
    pub ssrf_safe_client: reqwest::Client,
    pub child_job: Option<ChildJobGuard>,
    pub stream_port: AtomicU16,
    pub is_quitting: AtomicBool,
    pub mini_player: Mutex<MiniPlayerState>,
    pub window_save_timer: Mutex<Option<tauri::async_runtime::JoinHandle<()>>>,
}

#[derive(Default)]
pub struct MiniPlayerState {
    pub is_mini: bool,
    pub prev_bounds: Option<(i32, i32, u32, u32, bool, bool)>,
}

impl AppState {
    pub fn new(app: &tauri::AppHandle) -> Arc<Self> {
        let paths = AppPaths::resolve(app);
        let config = ConfigManager::new(paths.config_path.clone());
        let security = SecurityContext::new(app, &paths.image_cache_dir);
        let db = SqliteStorage::open(&paths.data_folder).expect("Failed to open SQLite library.db");
        let bass = BassManager::new(app.clone(), paths.clone());
        let child_job = ChildJobGuard::new();

        let http_client = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .build()
            .unwrap_or_default();

        let ssrf_safe_client = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() > 5 {
                    return attempt.error("Too many redirects");
                }
                if let Some(host) = attempt.url().host_str() {
                    if is_blocked_ssrf_host(host) {
                        return attempt.error("SSRF redirect blocked");
                    }
                }
                attempt.follow()
            }))
            .build()
            .unwrap_or_default();

        Arc::new(Self {
            paths,
            config,
            security,
            db,
            covers: CoverCacheState::new(),
            bass,
            http_client,
            ssrf_safe_client,
            child_job,
            stream_port: AtomicU16::new(0),
            is_quitting: AtomicBool::new(false),
            mini_player: Mutex::new(MiniPlayerState::default()),
            window_save_timer: Mutex::new(None),
        })
    }
}
