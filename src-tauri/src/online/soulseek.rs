use crate::security::sanitize_file_name;
use crate::state::AppState;
use flate2::read::ZlibDecoder;
use md5::{Digest, Md5};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_dialog::DialogExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex};

const SLSK_HOST: &str = "server.slsknet.org:2242";
const ATTR_BITRATE: u32 = 0;
const ATTR_DURATION: u32 = 1;
const ATTR_VBR: u32 = 2;
const ATTR_SAMPLE_RATE: u32 = 4;
const ATTR_BIT_DEPTH: u32 = 5;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn check_is_lossless(filename: &str, attribs: &HashMap<u32, u32>) -> bool {
    let ext = Path::new(filename)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{}", s.to_lowercase()))
        .unwrap_or_default();
    if matches!(
        ext.as_str(),
        ".flac" | ".wav" | ".aiff" | ".aif" | ".ape" | ".wv" | ".dsf" | ".dff"
    ) {
        return true;
    }
    if ext == ".m4a" {
        let br = attribs.get(&ATTR_BITRATE).copied().unwrap_or(0);
        let bd = attribs.get(&ATTR_BIT_DEPTH).copied().unwrap_or(0);
        return bd >= 16 || br > 400;
    }
    false
}

pub fn get_file_quality_score(file: &str, attribs: &HashMap<u32, u32>, size: u64) -> i64 {
    let ext = Path::new(file)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{}", s.to_lowercase()))
        .unwrap_or_default();
    let is_lossless = check_is_lossless(file, attribs);
    let bit_depth = attribs.get(&ATTR_BIT_DEPTH).copied().unwrap_or(0) as i64;
    let sample_rate = attribs.get(&ATTR_SAMPLE_RATE).copied().unwrap_or(0) as i64;
    let mut bitrate = attribs.get(&ATTR_BITRATE).copied().unwrap_or(0) as i64;
    let duration = attribs.get(&ATTR_DURATION).copied().unwrap_or(0) as i64;

    if bitrate == 0 && duration > 0 && size > 0 {
        bitrate = ((size as f64 * 8.0) / (duration as f64 * 1000.0)).round() as i64;
    }

    if matches!(ext.as_str(), ".dsf" | ".dff") {
        return 10000;
    }
    if is_lossless {
        if bit_depth >= 24 || sample_rate > 48000 {
            return 9000;
        }
        return 8000 + bitrate.min(1999);
    }
    if bitrate >= 320 {
        return 5000 + bitrate.min(500);
    }
    if bitrate >= 256 {
        return 4000 + bitrate;
    }
    if bitrate >= 192 {
        return 3000 + bitrate;
    }
    bitrate
}

// ==========================================
// BINARY WIRE CODEC (SOULSEEK PROTOCOL)
// ==========================================

#[derive(Default)]
struct BufWriter(Vec<u8>);

impl BufWriter {
    fn u8(&mut self, v: u8) -> &mut Self {
        self.0.push(v);
        self
    }
    fn u32(&mut self, v: u32) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    #[cfg_attr(not(test), allow(dead_code))]
    fn u64(&mut self, v: u64) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn str(&mut self, s: &str) -> &mut Self {
        let bytes = s.as_bytes();
        self.u32(bytes.len() as u32);
        self.0.extend_from_slice(bytes);
        self
    }
    fn framed(self) -> Vec<u8> {
        let mut out = Vec::with_capacity(4 + self.0.len());
        out.extend_from_slice(&(self.0.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.0);
        out
    }
}

struct BufReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BufReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }
    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.pos)
    }
    fn u8(&mut self) -> Option<u8> {
        let b = *self.data.get(self.pos)?;
        self.pos += 1;
        Some(b)
    }
    fn u32(&mut self) -> Option<u32> {
        if self.remaining() < 4 {
            return None;
        }
        let v = u32::from_le_bytes(self.data[self.pos..self.pos + 4].try_into().ok()?);
        self.pos += 4;
        Some(v)
    }
    fn u64(&mut self) -> Option<u64> {
        if self.remaining() < 8 {
            return None;
        }
        let v = u64::from_le_bytes(self.data[self.pos..self.pos + 8].try_into().ok()?);
        self.pos += 8;
        Some(v)
    }
    fn str(&mut self) -> Option<String> {
        let len = self.u32()? as usize;
        if self.remaining() < len || len > 4 * 1024 * 1024 {
            return None;
        }
        let s = String::from_utf8_lossy(&self.data[self.pos..self.pos + len]).into_owned();
        self.pos += len;
        Some(s)
    }
    fn ip(&mut self) -> Option<Ipv4Addr> {
        if self.remaining() < 4 {
            return None;
        }
        let b = &self.data[self.pos..self.pos + 4];
        self.pos += 4;
        Some(Ipv4Addr::new(b[3], b[2], b[1], b[0]))
    }
}

#[derive(Clone, Debug)]
pub struct RawSearchHit {
    pub user: String,
    pub token: u32,
    pub file: String,
    pub size: u64,
    pub attribs: HashMap<u32, u32>,
    pub slots: bool,
    pub speed: u32,
    pub queue_length: u32,
}

pub fn parse_file_search_result(compressed: &[u8]) -> Option<Vec<RawSearchHit>> {
    let mut decoder = ZlibDecoder::new(compressed);
    let mut plain = Vec::new();
    decoder.read_to_end(&mut plain).ok()?;
    let mut r = BufReader::new(&plain);
    let user = r.str()?;
    let token = r.u32()?;
    let nb_files = r.u32()?.min(5000);
    let mut parsed_files: Vec<(String, u64, HashMap<u32, u32>)> = Vec::with_capacity(nb_files as usize);
    for _ in 0..nb_files {
        let _code = r.u8()?;
        let filename = r.str()?;
        let size = r.u64()?;
        let _ext = r.str()?;
        let nb_attrib = r.u32()?.min(32);
        let mut attribs = HashMap::new();
        for _ in 0..nb_attrib {
            let k = r.u32()?;
            let v = r.u32()?;
            attribs.insert(k, v);
        }
        parsed_files.push((filename, size, attribs));
    }
    let slots = r.u8().unwrap_or(0) == 1;
    let speed = r.u32().unwrap_or(0);
    let queue_length = r.u32().unwrap_or(0);

    Some(
        parsed_files
            .into_iter()
            .map(|(file, size, attribs)| RawSearchHit {
                user: user.clone(),
                token,
                file,
                size,
                attribs,
                slots,
                speed,
                queue_length,
            })
            .collect(),
    )
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SoulseekDownloadItem {
    pub id: String,
    pub user: String,
    pub file: String,
    pub filename: String,
    pub destination_path: String,
    pub size: u64,
    pub received_bytes: u64,
    pub progress: f64,
    pub speed: u64,
    pub status: String,
    pub queue_place: Option<u32>,
    pub error: Option<String>,
    pub started_at: i64,
    pub completed_at: Option<i64>,
}

struct DownloadControl {
    item: SoulseekDownloadItem,
    cancelled: bool,
    last_emit: Instant,
    last_bytes: u64,
    last_speed_time: Instant,
}

enum ServerCmd {
    Send(Vec<u8>),
    ResolveAddr {
        user: String,
        tx: oneshot::Sender<Option<(Ipv4Addr, u32)>>,
    },
    Shutdown,
}

type PeerAddrWaiters = HashMap<String, Vec<oneshot::Sender<Option<(Ipv4Addr, u32)>>>>;

pub struct SoulseekManager {
    connected: bool,
    is_connecting: bool,
    username: Option<String>,
    saved_password: Option<String>,
    download_folder: String,
    server_tx: Option<mpsc::UnboundedSender<ServerCmd>>,
    active_searches: HashMap<u32, mpsc::UnboundedSender<RawSearchHit>>,
    pending_peer_addrs: PeerAddrWaiters,
    downloads: HashMap<String, DownloadControl>,
    token_to_dl: HashMap<u32, String>,
    peer_file_to_dl: HashMap<(String, String), String>,
    listen_port: u32,
}

static SLSK_MGR: OnceLock<Arc<AsyncMutex<SoulseekManager>>> = OnceLock::new();

pub fn get_soulseek_manager(app: Option<&AppHandle>) -> Arc<AsyncMutex<SoulseekManager>> {
    SLSK_MGR
        .get_or_init(|| {
            let mut default_folder = dirs_download_folder(app);
            if let Some(a) = app {
                if let Some(st) = a.try_state::<Arc<AppState>>() {
                    let cfg = st.config.get_config();
                    if let Some(df) = cfg
                        .get("soulseekDownloadFolder")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                    {
                        default_folder = df.to_string();
                    }
                }
            }
            Arc::new(AsyncMutex::new(SoulseekManager {
                connected: false,
                is_connecting: false,
                username: None,
                saved_password: None,
                download_folder: default_folder,
                server_tx: None,
                active_searches: HashMap::new(),
                pending_peer_addrs: HashMap::new(),
                downloads: HashMap::new(),
                token_to_dl: HashMap::new(),
                peer_file_to_dl: HashMap::new(),
                listen_port: 0,
            }))
        })
        .clone()
}

fn dirs_download_folder(app: Option<&AppHandle>) -> String {
    if let Some(a) = app {
        if let Ok(dl) = a.path().download_dir() {
            return dl.join("Mei's Radio").join("Soulseek").to_string_lossy().into_owned();
        }
    }
    std::env::temp_dir().join("MeisRadioSoulseek").to_string_lossy().into_owned()
}

fn snapshot_status(mgr: &SoulseekManager) -> Value {
    let active_downloads: Vec<SoulseekDownloadItem> =
        mgr.downloads.values().map(|d| d.item.clone()).collect();
    json!({
        "connected": mgr.connected,
        "isConnecting": mgr.is_connecting,
        "username": mgr.username,
        "downloadFolder": mgr.download_folder,
        "activeDownloads": active_downloads,
    })
}

fn emit_status(app: &AppHandle, mgr: &SoulseekManager) {
    let _ = app.emit("soulseek:status-changed", snapshot_status(mgr));
}

pub fn shutdown_soulseek_blocking() {
    if let Some(mgr_arc) = SLSK_MGR.get() {
        if let Ok(mut mgr) = mgr_arc.try_lock() {
            if let Some(tx) = mgr.server_tx.take() {
                let _ = tx.send(ServerCmd::Shutdown);
            }
            mgr.connected = false;
            mgr.active_searches.clear();
            for dl in mgr.downloads.values_mut() {
                dl.cancelled = true;
            }
        }
    }
}

async fn read_frame(stream: &mut TcpStream) -> Option<(u32, Vec<u8>)> {
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).await.ok()?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if !(4..=32 * 1024 * 1024).contains(&len) {
        return None;
    }
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body).await.ok()?;
    let code = u32::from_le_bytes(body[0..4].try_into().ok()?);
    Some((code, body[4..].to_vec()))
}

async fn read_raw_msg(stream: &mut TcpStream) -> Option<Vec<u8>> {
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).await.ok()?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > 32 * 1024 * 1024 {
        return None;
    }
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body).await.ok()?;
    Some(body)
}

async fn receive_file_stream(
    app: AppHandle,
    mgr_arc: Arc<AsyncMutex<SoulseekManager>>,
    mut stream: TcpStream,
    peer_user: Option<String>,
    known_token: Option<u32>,
) {
    let token = match known_token {
        Some(t) => t,
        None => {
            let mut tbuf = [0u8; 4];
            if stream.read_exact(&mut tbuf).await.is_err() {
                return;
            }
            u32::from_le_bytes(tbuf)
        }
    };

    // Acknowledge start offset = 0 (u64 LE)
    if stream.write_all(&0u64.to_le_bytes()).await.is_err() {
        return;
    }

    let (dl_id, dest_path, total_size) = {
        let mut mgr = mgr_arc.lock().await;
        let dl_id = mgr.token_to_dl.get(&token).cloned().or_else(|| {
            peer_user.as_ref().and_then(|u| {
                mgr.downloads
                    .values()
                    .find(|d| &d.item.user == u && matches!(d.item.status.as_str(), "requested" | "queued" | "queued_peer" | "connected"))
                    .map(|d| d.item.id.clone())
            })
        });
        let Some(id) = dl_id else {
            return;
        };
        let Some(ctrl) = mgr.downloads.get_mut(&id) else {
            return;
        };
        ctrl.item.status = "downloading".into();
        let _ = app.emit("soulseek:download-progress", json!(ctrl.item));
        (id, ctrl.item.destination_path.clone(), ctrl.item.size)
    };

    let Ok(mut out_file) = File::create(&dest_path) else {
        let mut mgr = mgr_arc.lock().await;
        if let Some(ctrl) = mgr.downloads.get_mut(&dl_id) {
            ctrl.item.status = "error".into();
            ctrl.item.error = Some("Không thể tạo tệp đích".into());
            let _ = app.emit("soulseek:download-progress", json!(ctrl.item));
        }
        return;
    };

    let mut buf = vec![0u8; 64 * 1024];
    let mut received: u64 = 0;

    loop {
        let n = match tokio::time::timeout(Duration::from_secs(60), stream.read(&mut buf)).await {
            Ok(Ok(n)) => n,
            _ => break,
        };
        if n == 0 {
            break;
        }
        if out_file.write_all(&buf[..n]).is_err() {
            break;
        }
        received += n as u64;

        let mut mgr = mgr_arc.lock().await;
        let Some(ctrl) = mgr.downloads.get_mut(&dl_id) else {
            break;
        };
        if ctrl.cancelled {
            let _ = fs::remove_file(&dest_path);
            return;
        }
        ctrl.item.received_bytes = received;
        if ctrl.item.size > 0 {
            ctrl.item.progress = (received as f64 / ctrl.item.size as f64).min(1.0);
        }
        if ctrl.last_speed_time.elapsed().as_millis() >= 500 {
            let dt = ctrl.last_speed_time.elapsed().as_secs_f64();
            let diff = received.saturating_sub(ctrl.last_bytes);
            ctrl.item.speed = (diff as f64 / dt).round() as u64;
            ctrl.last_bytes = received;
            ctrl.last_speed_time = Instant::now();
        }
        if ctrl.last_emit.elapsed().as_millis() >= 350 {
            ctrl.last_emit = Instant::now();
            let _ = app.emit("soulseek:download-progress", json!(ctrl.item));
        }
        if total_size > 0 && received >= total_size {
            break;
        }
    }

    let _ = out_file.flush();
    let complete = total_size == 0 || received >= total_size;
    let mut mgr = mgr_arc.lock().await;
    if let Some(ctrl) = mgr.downloads.get_mut(&dl_id) {
        if ctrl.cancelled {
            return;
        }
        if complete && received > 0 {
            if let Some(st) = app.try_state::<Arc<AppState>>() {
                st.security.register_allowed_dropped_file(&dest_path);
            }
            ctrl.item.status = "complete".into();
            ctrl.item.progress = 1.0;
            ctrl.item.received_bytes = received;
            ctrl.item.completed_at = Some(now_ms());
            ctrl.item.speed = 0;
            let _ = app.emit("soulseek:download-progress", json!(ctrl.item));
            let _ = app.emit(
                "soulseek:download-completed",
                json!({
                    "id": dl_id,
                    "path": dest_path,
                    "filename": ctrl.item.filename,
                }),
            );
        } else {
            ctrl.item.status = "error".into();
            ctrl.item.error = Some("Kết nối truyền tải bị ngắt giữa chừng".into());
            ctrl.item.speed = 0;
            let _ = app.emit("soulseek:download-progress", json!(ctrl.item));
        }
    }
}

async fn handle_peer_p_loop(
    app: AppHandle,
    mgr_arc: Arc<AsyncMutex<SoulseekManager>>,
    mut stream: TcpStream,
    peer_user_hint: Option<String>,
) {
    while let Some((code, payload)) = read_frame(&mut stream).await {
        match code {
            9 => {
                if let Some(hits) = parse_file_search_result(&payload) {
                    if let Some(first) = hits.first() {
                        let tok = first.token;
                        let mgr = mgr_arc.lock().await;
                        if let Some(tx) = mgr.active_searches.get(&tok) {
                            for h in hits {
                                let _ = tx.send(h);
                            }
                        }
                    }
                }
            }
            40 => {
                // TransferRequest
                let mut r = BufReader::new(&payload);
                let Some(dir) = r.u32() else { continue };
                let Some(token) = r.u32() else { continue };
                let Some(file) = r.str() else { continue };
                let _size = if dir == 1 { r.u64() } else { None };
                if dir == 1 {
                    if let Some(ref u) = peer_user_hint {
                        let mut mgr = mgr_arc.lock().await;
                        if let Some(dl_id) = mgr.peer_file_to_dl.get(&(u.clone(), file.clone())).cloned() {
                            mgr.token_to_dl.insert(token, dl_id);
                        }
                    }
                    let mut w = BufWriter::default();
                    w.u32(41).u32(token).u8(1); // TransferResponse allowed=true
                    let _ = stream.write_all(&w.framed()).await;
                }
            }
            44 => {
                // PlaceInQueueResponse
                let mut r = BufReader::new(&payload);
                if let (Some(file), Some(place)) = (r.str(), r.u32()) {
                    if let Some(ref u) = peer_user_hint {
                        let mut mgr = mgr_arc.lock().await;
                        if let Some(dl_id) = mgr.peer_file_to_dl.get(&(u.clone(), file)).cloned() {
                            if let Some(ctrl) = mgr.downloads.get_mut(&dl_id) {
                                ctrl.item.status = "queued_peer".into();
                                ctrl.item.queue_place = Some(place);
                                let _ = app.emit("soulseek:download-progress", json!(ctrl.item));
                            }
                        }
                    }
                }
            }
            46 => {
                // UploadFailed
                let mut r = BufReader::new(&payload);
                if let Some(file) = r.str() {
                    if let Some(ref u) = peer_user_hint {
                        let mut mgr = mgr_arc.lock().await;
                        if let Some(dl_id) = mgr.peer_file_to_dl.get(&(u.clone(), file)).cloned() {
                            if let Some(ctrl) = mgr.downloads.get_mut(&dl_id) {
                                ctrl.item.status = "error".into();
                                ctrl.item.error = Some("Peer hủy truyền tải tệp".into());
                                let _ = app.emit("soulseek:download-progress", json!(ctrl.item));
                            }
                        }
                    }
                }
            }
            50 => {
                // UploadDenied
                let mut r = BufReader::new(&payload);
                if let (Some(file), Some(reason)) = (r.str(), r.str()) {
                    if let Some(ref u) = peer_user_hint {
                        let mut mgr = mgr_arc.lock().await;
                        if let Some(dl_id) = mgr.peer_file_to_dl.get(&(u.clone(), file)).cloned() {
                            if let Some(ctrl) = mgr.downloads.get_mut(&dl_id) {
                                ctrl.item.status = "error".into();
                                ctrl.item.error = Some(reason);
                                let _ = app.emit("soulseek:download-progress", json!(ctrl.item));
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

async fn handle_incoming_peer(
    app: AppHandle,
    mgr_arc: Arc<AsyncMutex<SoulseekManager>>,
    mut stream: TcpStream,
) {
    let Some(init_body) = read_raw_msg(&mut stream).await else {
        return;
    };
    let Some(&init_code) = init_body.first() else {
        return;
    };
    if init_code == 1 {
        let mut r = BufReader::new(&init_body[1..]);
        let Some(user) = r.str() else { return };
        let Some(ptype) = r.str() else { return };
        let token = r.u32().unwrap_or(0);
        if ptype == "P" {
            handle_peer_p_loop(app, mgr_arc, stream, Some(user)).await;
        } else if ptype == "F" {
            receive_file_stream(app, mgr_arc, stream, Some(user), if token != 0 { Some(token) } else { None }).await;
        }
    }
}

#[tauri::command]
pub async fn soulseek_login(
    app: AppHandle,
    credentials: Value,
) -> Result<Value, String> {
    let user = credentials
        .get("user")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let pass = credentials
        .get("pass")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let remember = credentials.get("remember").and_then(|v| v.as_bool()).unwrap_or(false);
    if user.is_empty() || pass.is_empty() {
        return Ok(json!({ "success": false, "error": "Tên đăng nhập và mật khẩu không được để trống" }));
    }

    let mgr_arc = get_soulseek_manager(Some(&app));
    {
        let mut mgr = mgr_arc.lock().await;
        if mgr.is_connecting {
            return Ok(json!({ "success": false, "error": "Đang trong quá trình kết nối đến máy chủ Soulseek..." }));
        }
        if let Some(old_tx) = mgr.server_tx.take() {
            let _ = old_tx.send(ServerCmd::Shutdown);
        }
        mgr.connected = false;
        mgr.is_connecting = true;
        emit_status(&app, &mgr);
    }

    let listener = TcpListener::bind("0.0.0.0:0").await.map_err(|e| e.to_string())?;
    let listen_port = listener.local_addr().map(|a| a.port() as u32).unwrap_or(0);

    let mut stream = match tokio::time::timeout(Duration::from_secs(12), TcpStream::connect(SLSK_HOST)).await {
        Ok(Ok(s)) => s,
        _ => {
            let mut mgr = mgr_arc.lock().await;
            mgr.is_connecting = false;
            mgr.connected = false;
            emit_status(&app, &mgr);
            return Ok(json!({
                "success": false,
                "error": "Hết thời gian chờ phản hồi từ máy chủ Soulseek (server.slsknet.org:2242)."
            }));
        }
    };

    let mut md5 = Md5::new();
    md5.update(format!("{user}{pass}").as_bytes());
    let md5_hex = format!("{:x}", md5.finalize());

    let mut login_w = BufWriter::default();
    login_w
        .u32(1)
        .str(&user)
        .str(&pass)
        .u32(160)
        .str(&md5_hex)
        .u32(17);
    if stream.write_all(&login_w.framed()).await.is_err() {
        let mut mgr = mgr_arc.lock().await;
        mgr.is_connecting = false;
        emit_status(&app, &mgr);
        return Ok(json!({ "success": false, "error": "Lỗi gửi gói đăng nhập tới Soulseek" }));
    }

    // Read Login response
    let (code, payload) = match tokio::time::timeout(Duration::from_secs(12), read_frame(&mut stream)).await {
        Ok(Some(res)) => res,
        _ => {
            let mut mgr = mgr_arc.lock().await;
            mgr.is_connecting = false;
            emit_status(&app, &mgr);
            return Ok(json!({ "success": false, "error": "Không nhận được phản hồi đăng nhập Soulseek" }));
        }
    };

    if code != 1 {
        let mut mgr = mgr_arc.lock().await;
        mgr.is_connecting = false;
        emit_status(&app, &mgr);
        return Ok(json!({ "success": false, "error": "Phản hồi đăng nhập không hợp lệ" }));
    }
    let mut r = BufReader::new(&payload);
    if r.u8().unwrap_or(0) != 1 {
        let reason = r.str().unwrap_or_else(|| "Đăng nhập thất bại".into());
        let friendly = if reason.contains("INVALIDPASS") {
            "Mật khẩu không chính xác cho tài khoản này (hoặc tên đăng nhập đã được người khác sử dụng).".to_string()
        } else if reason.contains("INVALIDUSERNAME") {
            "Tên đăng nhập không hợp lệ hoặc chứa ký tự đặc biệt.".to_string()
        } else {
            reason
        };
        let mut mgr = mgr_arc.lock().await;
        mgr.is_connecting = false;
        mgr.connected = false;
        emit_status(&app, &mgr);
        return Ok(json!({ "success": false, "error": friendly }));
    }

    // Post-login setup with Distributed Peer Routing disabled (HaveNoParent(true))
    for pkt in [
        {
            let mut w = BufWriter::default();
            w.u32(35).u32(0).u32(0); // SharedFoldersFiles
            w.framed()
        },
        {
            let mut w = BufWriter::default();
            w.u32(71).u8(1); // HaveNoParent(true) -> disable DHT Parent routing
            w.framed()
        },
        {
            let mut w = BufWriter::default();
            w.u32(28).u32(2); // SetStatus(online)
            w.framed()
        },
        {
            let mut w = BufWriter::default();
            w.u32(2).u32(listen_port); // SetWaitPort
            w.framed()
        },
    ] {
        let _ = stream.write_all(&pkt).await;
    }

    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<ServerCmd>();
    {
        let mut mgr = mgr_arc.lock().await;
        mgr.connected = true;
        mgr.is_connecting = false;
        mgr.username = Some(user.clone());
        mgr.saved_password = Some(pass.clone());
        mgr.listen_port = listen_port;
        mgr.server_tx = Some(cmd_tx);
        emit_status(&app, &mgr);
    }

    if remember {
        if let Some(st) = app.try_state::<Arc<AppState>>() {
            st.config.save_config(&json!({
                "soulseekUsername": user,
                "soulseekPassword": pass,
            }));
        }
    }

    // Spawn incoming peer listener loop
    let app_acc = app.clone();
    let mgr_acc = mgr_arc.clone();
    tokio::spawn(async move {
        while let Ok((p_stream, _)) = listener.accept().await {
            tokio::spawn(handle_incoming_peer(app_acc.clone(), mgr_acc.clone(), p_stream));
        }
    });

    // Spawn server duplex loop
    let app_srv = app.clone();
    let mgr_srv = mgr_arc.clone();
    let our_user = user.clone();
    tokio::spawn(async move {
        let (mut rd, mut wr) = stream.into_split();
        loop {
            tokio::select! {
                cmd_opt = cmd_rx.recv() => {
                    match cmd_opt {
                        Some(ServerCmd::Send(bytes)) => {
                            if wr.write_all(&bytes).await.is_err() {
                                break;
                            }
                        }
                        Some(ServerCmd::ResolveAddr { user, tx }) => {
                            {
                                let mut mgr = mgr_srv.lock().await;
                                mgr.pending_peer_addrs.entry(user.clone()).or_default().push(tx);
                            }
                            let mut w = BufWriter::default();
                            w.u32(3).str(&user);
                            if wr.write_all(&w.framed()).await.is_err() {
                                break;
                            }
                        }
                        Some(ServerCmd::Shutdown) | None => break,
                    }
                }
                res = async {
                    let mut len_buf = [0u8; 4];
                    rd.read_exact(&mut len_buf).await.ok()?;
                    let len = u32::from_le_bytes(len_buf) as usize;
                    if !(4..=32 * 1024 * 1024).contains(&len) {
                        return None;
                    }
                    let mut body = vec![0u8; len];
                    rd.read_exact(&mut body).await.ok()?;
                    let code = u32::from_le_bytes(body[0..4].try_into().ok()?);
                    Some((code, body[4..].to_vec()))
                } => {
                    let Some((code, payload)) = res else { break };
                    match code {
                        3 => {
                            let mut r = BufReader::new(&payload);
                            if let (Some(u), Some(ip), Some(port)) = (r.str(), r.ip(), r.u32()) {
                                let mut mgr = mgr_srv.lock().await;
                                if let Some(waiters) = mgr.pending_peer_addrs.remove(&u) {
                                    let val = if port > 0 { Some((ip, port)) } else { None };
                                    for wtx in waiters {
                                        let _ = wtx.send(val);
                                    }
                                }
                            }
                        }
                        18 => {
                            // ConnectToPeer (pierce firewall inbound request)
                            let mut r = BufReader::new(&payload);
                            if let (Some(p_user), Some(ptype), Some(ip), Some(port), Some(token)) =
                                (r.str(), r.str(), r.ip(), r.u32(), r.u32())
                            {
                                let app_p = app_srv.clone();
                                let mgr_p = mgr_srv.clone();
                                tokio::spawn(async move {
                                    if let Ok(Ok(mut p_stream)) = tokio::time::timeout(
                                        Duration::from_secs(8),
                                        TcpStream::connect((ip, port as u16)),
                                    ).await {
                                        let mut pf = BufWriter::default();
                                        pf.u8(0).u32(token); // PierceFireWall(0)
                                        if p_stream.write_all(&pf.framed()).await.is_ok() {
                                            if ptype == "P" {
                                                handle_peer_p_loop(app_p, mgr_p, p_stream, Some(p_user)).await;
                                            } else if ptype == "F" {
                                                receive_file_stream(app_p, mgr_p, p_stream, Some(p_user), Some(token)).await;
                                            }
                                        }
                                    }
                                });
                            }
                        }
                        41 => break, // Relogged
                        22 => {
                            // Ack private message so server stops re-sending
                            let mut r = BufReader::new(&payload);
                            if let Some(msg_id) = r.u32() {
                                let mut w = BufWriter::default();
                                w.u32(23).u32(msg_id);
                                let _ = wr.write_all(&w.framed()).await;
                            }
                        }
                        _ => {}
                    }
                    let _ = &our_user;
                }
            }
        }
        let mut mgr = mgr_srv.lock().await;
        mgr.connected = false;
        mgr.server_tx = None;
        emit_status(&app_srv, &mgr);
    });

    Ok(json!({ "success": true, "username": user }))
}

async fn ensure_connected(app: &AppHandle) -> bool {
    let (connected, creds) = {
        let mgr_arc = get_soulseek_manager(Some(app));
        let mgr = mgr_arc.lock().await;
        if mgr.connected {
            return true;
        }
        (
            false,
            mgr.username.clone().zip(mgr.saved_password.clone()),
        )
    };
    let _ = connected;
    if let Some((u, p)) = creds {
        if let Ok(res) = soulseek_login(app.clone(), json!({ "user": u, "pass": p })).await {
            return res.get("success").and_then(|v| v.as_bool()).unwrap_or(false);
        }
    } else if let Some(st) = app.try_state::<Arc<AppState>>() {
        let cfg = st.config.get_config();
        if let (Some(u), Some(p)) = (
            cfg.get("soulseekUsername").and_then(|v| v.as_str()),
            cfg.get("soulseekPassword").and_then(|v| v.as_str()),
        ) {
            if !u.is_empty() && !p.is_empty() {
                if let Ok(res) = soulseek_login(app.clone(), json!({ "user": u, "pass": p })).await {
                    return res.get("success").and_then(|v| v.as_bool()).unwrap_or(false);
                }
            }
        }
    }
    false
}

#[tauri::command]
pub async fn soulseek_logout(app: AppHandle) -> Result<Value, String> {
    let mgr_arc = get_soulseek_manager(Some(&app));
    let mut mgr = mgr_arc.lock().await;
    if let Some(tx) = mgr.server_tx.take() {
        let _ = tx.send(ServerCmd::Shutdown);
    }
    mgr.connected = false;
    mgr.username = None;
    mgr.saved_password = None;
    emit_status(&app, &mgr);
    Ok(json!({ "success": true }))
}

#[tauri::command]
pub async fn soulseek_get_status(app: AppHandle) -> Result<Value, String> {
    let mgr_arc = get_soulseek_manager(Some(&app));
    let mgr = mgr_arc.lock().await;
    Ok(snapshot_status(&mgr))
}

#[tauri::command]
pub async fn soulseek_search(
    app: AppHandle,
    query: String,
    timeout: Option<u64>,
) -> Result<Value, String> {
    if !ensure_connected(&app).await {
        return Ok(json!({
            "success": false,
            "error": "Chưa kết nối đến mạng Soulseek. Vui lòng đăng nhập trước khi tìm kiếm."
        }));
    }
    let clean_query = query.trim().to_string();
    if clean_query.is_empty() {
        return Ok(json!({ "success": true, "results": [] }));
    }

    let token: u32 = rand::random();
    let (hit_tx, mut hit_rx) = mpsc::unbounded_channel::<RawSearchHit>();
    let cmd_tx = {
        let mgr_arc = get_soulseek_manager(Some(&app));
        let mut mgr = mgr_arc.lock().await;
        mgr.active_searches.insert(token, hit_tx);
        mgr.server_tx.clone()
    };

    if let Some(tx) = cmd_tx {
        let mut w = BufWriter::default();
        w.u32(26).u32(token).str(&clean_query);
        let _ = tx.send(ServerCmd::Send(w.framed()));
    }

    let wait_ms = timeout.unwrap_or(4000).clamp(1000, 15000);
    let mut collected: Vec<RawSearchHit> = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(wait_ms);
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => break,
            hit_opt = hit_rx.recv() => {
                match hit_opt {
                    Some(h) => {
                        collected.push(h);
                        if collected.len() >= 1200 {
                            break;
                        }
                    }
                    None => break,
                }
            }
        }
    }

    {
        let mgr_arc = get_soulseek_manager(Some(&app));
        mgr_arc.lock().await.active_searches.remove(&token);
    }

    let audio_exts: HashSet<&str> = [
        ".flac", ".mp3", ".wav", ".alac", ".m4a", ".aac", ".ogg", ".opus", ".aiff", ".aif",
        ".wma", ".ape", ".wv", ".dsf", ".dff",
    ]
    .into_iter()
    .collect();

    let mut audio_only: Vec<RawSearchHit> = collected
        .into_iter()
        .filter(|r| {
            let ext = Path::new(&r.file)
                .extension()
                .and_then(|s| s.to_str())
                .map(|s| format!(".{}", s.to_lowercase()))
                .unwrap_or_default();
            audio_exts.contains(ext.as_str()) && r.size > 100_000
        })
        .collect();

    audio_only.sort_by(|a, b| {
        b.slots
            .cmp(&a.slots)
            .then_with(|| {
                get_file_quality_score(&b.file, &b.attribs, b.size)
                    .cmp(&get_file_quality_score(&a.file, &a.attribs, a.size))
            })
            .then_with(|| b.speed.cmp(&a.speed))
    });

    let results: Vec<Value> = audio_only
        .into_iter()
        .take(250)
        .map(|r| {
            let parts: Vec<&str> = r.file.split(['\\', '/']).collect();
            let filename = parts.last().copied().unwrap_or(&r.file).to_string();
            let ext = Path::new(&filename)
                .extension()
                .and_then(|s| s.to_str())
                .map(|s| format!(".{}", s.to_lowercase()))
                .unwrap_or_default();
            let is_lossless = check_is_lossless(&r.file, &r.attribs);
            let duration = r.attribs.get(&ATTR_DURATION).copied();
            let sample_rate = r.attribs.get(&ATTR_SAMPLE_RATE).copied();
            let bit_depth = r.attribs.get(&ATTR_BIT_DEPTH).copied();
            let is_vbr = r.attribs.get(&ATTR_VBR).copied() == Some(1);
            let mut bitrate = r.attribs.get(&ATTR_BITRATE).copied().unwrap_or(0);
            if bitrate == 0 {
                if let Some(d) = duration.filter(|d| *d > 0) {
                    bitrate = ((r.size as f64 * 8.0) / (d as f64 * 1000.0)).round() as u32;
                }
            }
            if !is_lossless && ext == ".mp3" && bitrate > 320 {
                bitrate = 320;
            }
            let ext_label = if is_lossless && ext == ".m4a" {
                "ALAC".to_string()
            } else {
                ext.trim_start_matches('.').to_uppercase()
            };
            let folder_artist = if parts.len() >= 3 {
                parts[parts.len() - 3]
            } else {
                ""
            };
            let folder_album = if parts.len() >= 2 {
                parts[parts.len() - 2]
            } else {
                ""
            };

            json!({
                "id": format!("{}::{}", r.user, r.file),
                "user": r.user,
                "file": r.file,
                "filename": filename,
                "ext": ext_label,
                "size": r.size,
                "slots": r.slots,
                "speed": r.speed,
                "queueLength": r.queue_length,
                "bitrate": if bitrate > 0 { Some(bitrate) } else { None },
                "duration": duration,
                "sampleRate": sample_rate,
                "bitDepth": bit_depth,
                "isVbr": is_vbr,
                "isLossless": is_lossless,
                "folderArtist": folder_artist,
                "folderAlbum": folder_album,
            })
        })
        .collect();

    Ok(json!({ "success": true, "results": results }))
}

#[tauri::command]
pub async fn soulseek_download(app: AppHandle, item: Value) -> Result<Value, String> {
    if !ensure_connected(&app).await {
        return Ok(json!({ "success": false, "error": "Chưa kết nối đến mạng Soulseek" }));
    }

    let user = item.get("user").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let file = item.get("file").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let size = item.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
    if user.is_empty() || file.is_empty() {
        return Ok(json!({ "success": false, "error": "Thiếu thông tin người dùng hoặc tệp" }));
    }

    let dl_id = item
        .get("id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("{user}::{file}"));

    let mgr_arc = get_soulseek_manager(Some(&app));
    let (our_user, cmd_tx, dest_path) = {
        let mut mgr = mgr_arc.lock().await;
        if let Some(ex) = mgr.downloads.get(&dl_id) {
            if matches!(
                ex.item.status.as_str(),
                "requested" | "queued" | "queued_peer" | "connected" | "downloading"
            ) {
                return Ok(json!({
                    "success": false,
                    "id": dl_id,
                    "error": "Tệp này đang trong hàng đợi hoặc đang tải xuống"
                }));
            }
        }
        let folder = PathBuf::from(&mgr.download_folder);
        let _ = fs::create_dir_all(&folder);
        let raw_name = file.split(['\\', '/']).next_back().unwrap_or("downloaded_track");
        let ext = Path::new(raw_name)
            .extension()
            .and_then(|s| s.to_str())
            .map(|e| format!(".{e}"))
            .unwrap_or_default();
        let stem = Path::new(raw_name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("downloaded_track");
        let base_name = sanitize_file_name(stem);

        let mut dest_filename = format!("{base_name}{ext}");
        let mut dest_path = folder.join(&dest_filename);
        let mut counter = 1u32;
        while dest_path.exists() {
            dest_filename = format!("{base_name} ({counter}){ext}");
            dest_path = folder.join(&dest_filename);
            counter += 1;
        }

        let record = SoulseekDownloadItem {
            id: dl_id.clone(),
            user: user.clone(),
            file: file.clone(),
            filename: dest_filename,
            destination_path: dest_path.to_string_lossy().into_owned(),
            size,
            received_bytes: 0,
            progress: 0.0,
            speed: 0,
            status: "requested".into(),
            queue_place: None,
            error: None,
            started_at: now_ms(),
            completed_at: None,
        };
        let _ = app.emit("soulseek:download-progress", json!(record));
        mgr.peer_file_to_dl.insert((user.clone(), file.clone()), dl_id.clone());
        mgr.downloads.insert(
            dl_id.clone(),
            DownloadControl {
                item: record,
                cancelled: false,
                last_emit: Instant::now(),
                last_bytes: 0,
                last_speed_time: Instant::now(),
            },
        );
        (
            mgr.username.clone().unwrap_or_default(),
            mgr.server_tx.clone(),
            dest_path,
        )
    };

    let Some(tx) = cmd_tx else {
        return Ok(json!({ "success": false, "error": "Mất kết nối máy chủ Soulseek" }));
    };

    let app_c = app.clone();
    let mgr_c = mgr_arc.clone();
    let dl_id_c = dl_id.clone();
    let dest_str = dest_path.to_string_lossy().into_owned();
    tokio::spawn(async move {
        let (addr_tx, addr_rx) = oneshot::channel();
        if tx
            .send(ServerCmd::ResolveAddr {
                user: user.clone(),
                tx: addr_tx,
            })
            .is_err()
        {
            return;
        }
        let Ok(Ok(Some((ip, port)))) =
            tokio::time::timeout(Duration::from_secs(10), addr_rx).await
        else {
            let mut mgr = mgr_c.lock().await;
            if let Some(ctrl) = mgr.downloads.get_mut(&dl_id_c) {
                ctrl.item.status = "error".into();
                ctrl.item.error = Some("Không thể lấy địa chỉ Peer".into());
                let _ = app_c.emit("soulseek:download-progress", json!(ctrl.item));
            }
            let _ = fs::remove_file(&dest_str);
            return;
        };

        let Ok(Ok(mut peer_stream)) = tokio::time::timeout(
            Duration::from_secs(10),
            TcpStream::connect((ip, port as u16)),
        )
        .await
        else {
            let mut mgr = mgr_c.lock().await;
            if let Some(ctrl) = mgr.downloads.get_mut(&dl_id_c) {
                ctrl.item.status = "error".into();
                ctrl.item.error = Some("Không thể kết nối trực tiếp tới Peer".into());
                let _ = app_c.emit("soulseek:download-progress", json!(ctrl.item));
            }
            return;
        };

        let mut init_w = BufWriter::default();
        init_w.u8(1).str(&our_user).str("P").u32(0);
        let _ = peer_stream.write_all(&init_w.framed()).await;

        let mut q_w = BufWriter::default();
        q_w.u32(43).str(&file);
        let _ = peer_stream.write_all(&q_w.framed()).await;

        let mut p_w = BufWriter::default();
        p_w.u32(51).str(&file);
        let _ = peer_stream.write_all(&p_w.framed()).await;

        handle_peer_p_loop(app_c, mgr_c, peer_stream, Some(user)).await;
    });

    Ok(json!({ "success": true, "id": dl_id }))
}

#[tauri::command]
pub async fn soulseek_cancel_download(app: AppHandle, id: String) -> Result<bool, String> {
    let mgr_arc = get_soulseek_manager(Some(&app));
    let mut mgr = mgr_arc.lock().await;
    let Some(ctrl) = mgr.downloads.get_mut(&id) else {
        return Ok(false);
    };
    ctrl.cancelled = true;
    ctrl.item.status = "cancelled".into();
    ctrl.item.speed = 0;
    let _ = app.emit("soulseek:download-progress", json!(ctrl.item));
    Ok(true)
}

#[tauri::command]
pub async fn soulseek_select_download_folder(app: AppHandle) -> Result<Option<String>, String> {
    let mgr_arc = get_soulseek_manager(Some(&app));
    let current = mgr_arc.lock().await.download_folder.clone();
    let app_clone = app.clone();
    let picked = tokio::task::spawn_blocking(move || {
        let mut b = app_clone
            .dialog()
            .file()
            .set_title("Chọn thư mục lưu nhạc Soulseek");
        if Path::new(&current).exists() {
            b = b.set_directory(Path::new(&current));
        }
        b.blocking_pick_folder()
    })
    .await
    .map_err(|e| e.to_string())?;

    let Some(selected) = picked.and_then(|p| p.into_path().ok()).map(|p| p.to_string_lossy().into_owned()) else {
        return Ok(None);
    };
    {
        let mut mgr = mgr_arc.lock().await;
        mgr.download_folder = selected.clone();
        emit_status(&app, &mgr);
    }
    if let Some(st) = app.try_state::<Arc<AppState>>() {
        st.config.save_config(&json!({ "soulseekDownloadFolder": selected }));
        st.security.invalidate_roots_cache();
    }
    Ok(Some(selected))
}

#[tauri::command]
pub async fn soulseek_set_download_folder(app: AppHandle, folder: String) -> Result<Value, String> {
    if !folder.trim().is_empty() {
        let mgr_arc = get_soulseek_manager(Some(&app));
        let mut mgr = mgr_arc.lock().await;
        mgr.download_folder = folder.clone();
        emit_status(&app, &mgr);
        if let Some(st) = app.try_state::<Arc<AppState>>() {
            st.config.save_config(&json!({ "soulseekDownloadFolder": folder }));
            st.security.invalidate_roots_cache();
        }
    }
    Ok(json!({ "success": true }))
}

#[tauri::command]
pub async fn soulseek_open_download_folder(app: AppHandle) -> Result<Value, String> {
    let mgr_arc = get_soulseek_manager(Some(&app));
    let folder = mgr_arc.lock().await.download_folder.clone();
    let _ = fs::create_dir_all(&folder);
    #[cfg(windows)]
    {
        let _ = Command::new("explorer.exe").arg(&folder).spawn();
    }
    Ok(json!({ "success": true }))
}

#[tauri::command]
pub async fn soulseek_clear_completed_downloads(app: AppHandle) -> Result<Value, String> {
    let mgr_arc = get_soulseek_manager(Some(&app));
    let mut mgr = mgr_arc.lock().await;
    mgr.downloads.retain(|_, ctrl| {
        !matches!(
            ctrl.item.status.as_str(),
            "complete" | "completed" | "failed" | "error" | "cancelled"
        )
    });
    emit_status(&app, &mgr);
    let list: Vec<SoulseekDownloadItem> = mgr.downloads.values().map(|d| d.item.clone()).collect();
    Ok(json!(list))
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::ZlibEncoder, Compression};

    #[test]
    fn test_lossless_and_quality_scoring() {
        let mut hi_res = HashMap::new();
        hi_res.insert(ATTR_BIT_DEPTH, 24);
        hi_res.insert(ATTR_SAMPLE_RATE, 96_000);
        assert!(check_is_lossless("01. Track.flac", &hi_res));
        assert_eq!(get_file_quality_score("01. Track.dsf", &hi_res, 50_000_000), 10000);
        assert_eq!(get_file_quality_score("01. Track.flac", &hi_res, 50_000_000), 9000);

        let mut mp3_320 = HashMap::new();
        mp3_320.insert(ATTR_BITRATE, 320);
        assert!(!check_is_lossless("01. Track.mp3", &mp3_320));
        assert_eq!(get_file_quality_score("01. Track.mp3", &mp3_320, 8_000_000), 5320);
    }

    #[test]
    fn test_parse_file_search_result_zlib() {
        let mut raw = BufWriter::default();
        raw.str("audiophile_peer")
            .u32(42)
            .u32(1)
            .u8(1)
            .str("Music\\Artist\\Album\\01 - Song.flac")
            .u64(32_000_000)
            .str("flac")
            .u32(2)
            .u32(ATTR_SAMPLE_RATE)
            .u32(44_100)
            .u32(ATTR_BIT_DEPTH)
            .u32(16)
            .u8(1)
            .u32(1_500_000)
            .u32(0);

        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&raw.0).unwrap();
        let zipped = enc.finish().unwrap();

        let hits = parse_file_search_result(&zipped).expect("parsed search result");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].user, "audiophile_peer");
        assert_eq!(hits[0].token, 42);
        assert!(hits[0].slots);
        assert!(check_is_lossless(&hits[0].file, &hits[0].attribs));
    }
}
