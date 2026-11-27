use crate::config::DEFAULT_DISCORD_CLIENT_ID;
use crate::state::AppState;
use discord_rich_presence::{activity, DiscordIpc, DiscordIpcClient};
use parking_lot::Mutex;
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Sender},
    Arc, OnceLock,
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tauri::State;

enum RpcCmd {
    UpdatePresence(Value),
    ClearPresence,
    UpdateConfig(Value),
    Shutdown,
}

#[derive(Clone)]
struct RpcRuntimeStatus {
    is_connected: bool,
    is_connecting: bool,
    enabled: bool,
}

static RPC_SENDER: OnceLock<Mutex<Option<Sender<RpcCmd>>>> = OnceLock::new();
static RPC_STATUS: OnceLock<Mutex<RpcRuntimeStatus>> = OnceLock::new();
static RPC_SHUTDOWN: AtomicBool = AtomicBool::new(false);

fn status_store() -> &'static Mutex<RpcRuntimeStatus> {
    RPC_STATUS.get_or_init(|| {
        Mutex::new(RpcRuntimeStatus {
            is_connected: false,
            is_connecting: false,
            enabled: true,
        })
    })
}

fn sender_store() -> &'static Mutex<Option<Sender<RpcCmd>>> {
    RPC_SENDER.get_or_init(|| Mutex::new(None))
}

fn format_quality_str(payload: &Value, show_quality: bool) -> String {
    if !show_quality {
        return String::new();
    }
    let format = payload.get("format").and_then(|v| v.as_str()).unwrap_or("");
    let sample_rate = payload.get("sampleRate").and_then(|v| v.as_u64());
    let bit_depth = payload.get("bitDepth").and_then(|v| v.as_u64());
    let bitrate = payload.get("bitrate").and_then(|v| v.as_u64());

    let fmt_lower = format.to_lowercase();
    let is_dsd = fmt_lower.starts_with("dsd")
        || fmt_lower.starts_with("dsf")
        || fmt_lower.starts_with("dff")
        || sample_rate.is_some_and(|sr| sr >= 2_000_000)
        || bit_depth == Some(1);

    let mut parts: Vec<String> = Vec::new();
    if is_dsd {
        let label = match sample_rate {
            Some(sr) if sr >= 2_822_400 => format!("DSD{}", ((sr as f64) / 44100.0).round() as u64),
            _ => "DSD".to_string(),
        };
        parts.push(label);
        parts.push("1-bit".into());
        if let Some(sr) = sample_rate {
            parts.push(format!("{:.2}MHz", sr as f64 / 1_000_000.0));
        }
    } else {
        if !format.is_empty() {
            parts.push(format.to_uppercase());
        }
        if let Some(bd) = bit_depth.filter(|v| *v > 0) {
            parts.push(format!("{bd}-bit"));
        }
        if let Some(sr) = sample_rate.filter(|v| *v > 0) {
            if sr >= 1000 {
                let khz = format!("{:.1}", sr as f64 / 1000.0);
                parts.push(format!("{}kHz", khz.trim_end_matches(".0")));
            } else {
                parts.push(format!("{sr}Hz"));
            }
        }
        if let Some(br) = bitrate.filter(|v| *v > 0 && bit_depth.unwrap_or(0) == 0) {
            parts.push(format!("{}kbps", (br as f64 / 1000.0).round() as u64));
        }
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" • {}", parts.join("/"))
    }
}

fn truncate_str(s: &str, max_len: usize) -> String {
    if s.chars().count() <= max_len {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_len.saturating_sub(3)).collect();
        out.push_str("...");
        out
    }
}

pub fn init_discord_rpc(state: &AppState) {
    let cfg = state.config.get_config();
    let initial_cfg = cfg.get("discordRpc").cloned().unwrap_or_else(|| {
        json!({
            "enabled": true,
            "clientId": DEFAULT_DISCORD_CLIENT_ID,
            "showDetails": true,
            "showTime": true,
            "showCover": true,
            "showQuality": true,
            "showIdle": true,
            "showButtons": true,
        })
    });

    {
        let mut st = status_store().lock();
        st.enabled = initial_cfg
            .get("enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
    }

    let (tx, rx) = mpsc::channel::<RpcCmd>();
    *sender_store().lock() = Some(tx);

    let _ = std::thread::Builder::new()
        .name("discord-rpc-worker".into())
        .spawn(move || {
            let app_start = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let mut cur_cfg = initial_cfg;
            let mut client: Option<DiscordIpcClient> = None;
            let mut last_payload: Option<Value> = None;
            let mut last_send = Instant::now() - Duration::from_secs(5);
            let mut next_reconnect = Instant::now();
            let mut failures = 0u32;

            let try_connect = |cfg: &Value, cli: &mut Option<DiscordIpcClient>| -> bool {
                let enabled = cfg.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);
                if !enabled {
                    return false;
                }
                let cid = cfg
                    .get("clientId")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(DEFAULT_DISCORD_CLIENT_ID);
                if cli.is_none() {
                    if let Ok(c) = DiscordIpcClient::new(cid) {
                        *cli = Some(c);
                    }
                }
                if let Some(c) = cli.as_mut() {
                    status_store().lock().is_connecting = true;
                    let ok = c.connect().is_ok();
                    let mut st = status_store().lock();
                    st.is_connecting = false;
                    st.is_connected = ok;
                    if !ok {
                        *cli = None;
                    }
                    return ok;
                }
                false
            };

            let send_activity = |cli: &mut Option<DiscordIpcClient>, payload: &Value, cfg: &Value| {
                let Some(c) = cli.as_mut() else {
                    return;
                };
                let title = payload.get("title").and_then(|v| v.as_str()).unwrap_or("");
                let artist = payload.get("artist").and_then(|v| v.as_str()).unwrap_or("");
                let album = payload.get("album").and_then(|v| v.as_str()).unwrap_or("");
                let is_playing = payload
                    .get("isPlaying")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let cover_art = payload.get("coverArt").and_then(|v| v.as_str()).unwrap_or("");
                let show_details = cfg.get("showDetails").and_then(|v| v.as_bool()).unwrap_or(true);
                let show_time = cfg.get("showTime").and_then(|v| v.as_bool()).unwrap_or(true);
                let show_cover = cfg.get("showCover").and_then(|v| v.as_bool()).unwrap_or(true);
                let show_quality = cfg.get("showQuality").and_then(|v| v.as_bool()).unwrap_or(true);
                let show_buttons = cfg.get("showButtons").and_then(|v| v.as_bool()).unwrap_or(true);

                let (details_str, state_str) = if title.is_empty() && artist.is_empty() {
                    ("Browsing Library".to_string(), "Mei's Radio".to_string())
                } else if show_details {
                    let d = if title.is_empty() {
                        "Unknown Title".into()
                    } else {
                        truncate_str(title, 120)
                    };
                    let mut s = String::new();
                    if !artist.is_empty()
                        && !artist.eq_ignore_ascii_case("unknown")
                        && !artist.eq_ignore_ascii_case("unknown artist")
                    {
                        s = format!("by {artist}");
                    }
                    if !album.is_empty()
                        && !album.eq_ignore_ascii_case("unknown")
                        && !album.eq_ignore_ascii_case("unknown album")
                        && album != title
                    {
                        s = if s.is_empty() {
                            album.to_string()
                        } else {
                            format!("{s} • {album}")
                        };
                    }
                    if s.is_empty() {
                        s = "Mei's Radio".into();
                    }
                    if !is_playing {
                        s = format!("(Paused) {s}");
                    }
                    (d, truncate_str(&s, 120))
                } else {
                    ("Listening to Music".into(), "Mei's Radio".into())
                };

                let q_str = format_quality_str(payload, show_quality);
                let small_txt = format!(
                    "{}{}",
                    if is_playing { "Playing" } else { "Paused" },
                    q_str
                );
                let large_key = if show_cover
                    && (cover_art.starts_with("http://") || cover_art.starts_with("https://"))
                {
                    cover_art
                } else {
                    "icon"
                };

                let mut act = activity::Activity::new()
                    .details(&details_str)
                    .state(&state_str);

                let assets = activity::Assets::new()
                    .large_image(large_key)
                    .large_text(if !album.is_empty() { album } else { "Mei's Radio" })
                    .small_image(if is_playing { "play" } else { "pause" })
                    .small_text(&small_txt);
                act = act.assets(assets);

                if show_time {
                    act = act.timestamps(activity::Timestamps::new().start(app_start));
                }
                if show_buttons {
                    act = act.buttons(vec![activity::Button::new(
                        "Mei's Radio",
                        "https://github.com/subzerofroze/meisradio",
                    )]);
                }

                if c.set_activity(act).is_err() {
                    let _ = c.close();
                    *cli = None;
                    status_store().lock().is_connected = false;
                }
            };

            loop {
                if RPC_SHUTDOWN.load(Ordering::SeqCst) {
                    break;
                }
                match rx.recv_timeout(Duration::from_secs(2)) {
                    Ok(RpcCmd::Shutdown) => break,
                    Ok(RpcCmd::UpdateConfig(new_cfg)) => {
                        if let Some(obj) = cur_cfg.as_object_mut() {
                            if let Some(patch) = new_cfg.as_object() {
                                for (k, v) in patch {
                                    obj.insert(k.clone(), v.clone());
                                }
                            }
                        }
                        let enabled = cur_cfg.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);
                        status_store().lock().enabled = enabled;
                        if !enabled {
                            if let Some(mut c) = client.take() {
                                let _ = c.clear_activity();
                                let _ = c.close();
                            }
                            status_store().lock().is_connected = false;
                        } else if let Some(ref p) = last_payload {
                            if client.is_some() || try_connect(&cur_cfg, &mut client) {
                                send_activity(&mut client, p, &cur_cfg);
                            }
                        }
                    }
                    Ok(RpcCmd::ClearPresence) => {
                        last_payload = None;
                        if let Some(c) = client.as_mut() {
                            let _ = c.clear_activity();
                        }
                    }
                    Ok(RpcCmd::UpdatePresence(p)) => {
                        last_payload = Some(p);
                        let enabled = cur_cfg.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);
                        if !enabled {
                            continue;
                        }
                        if client.is_none() && Instant::now() >= next_reconnect {
                            if !try_connect(&cur_cfg, &mut client) {
                                failures = failures.saturating_add(1);
                                let backoff = match failures {
                                    1 => 15,
                                    2 => 30,
                                    _ => 60,
                                };
                                next_reconnect = Instant::now() + Duration::from_secs(backoff);
                                continue;
                            } else {
                                failures = 0;
                            }
                        }
                        if client.is_some() && last_send.elapsed() >= Duration::from_millis(1200) {
                            if let Some(ref lp) = last_payload {
                                send_activity(&mut client, lp, &cur_cfg);
                                last_send = Instant::now();
                            }
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        let enabled = cur_cfg.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true);
                        if enabled && client.is_none() && Instant::now() >= next_reconnect {
                            if try_connect(&cur_cfg, &mut client) {
                                failures = 0;
                                if let Some(ref lp) = last_payload {
                                    send_activity(&mut client, lp, &cur_cfg);
                                    last_send = Instant::now();
                                }
                            } else {
                                failures = failures.saturating_add(1);
                                next_reconnect = Instant::now() + Duration::from_secs(if failures > 2 { 60 } else { 20 });
                            }
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }

            if let Some(mut c) = client.take() {
                let _ = c.clear_activity();
                let _ = c.close();
            }
            status_store().lock().is_connected = false;
        });
}

pub fn shutdown_discord_rpc() {
    RPC_SHUTDOWN.store(true, Ordering::SeqCst);
    if let Some(tx) = sender_store().lock().take() {
        let _ = tx.send(RpcCmd::Shutdown);
    }
}

#[tauri::command]
pub fn discord_update_presence(payload: Value) -> Value {
    if let Some(tx) = sender_store().lock().as_ref() {
        let _ = tx.send(RpcCmd::UpdatePresence(payload));
    }
    json!({ "success": true })
}

#[tauri::command]
pub fn discord_clear_presence() -> Value {
    if let Some(tx) = sender_store().lock().as_ref() {
        let _ = tx.send(RpcCmd::ClearPresence);
    }
    json!({ "success": true })
}

#[tauri::command]
pub fn discord_update_config(state: State<'_, Arc<AppState>>, config: Value) -> Value {
    state.config.save_config(&json!({ "discordRpc": config }));
    if let Some(tx) = sender_store().lock().as_ref() {
        let _ = tx.send(RpcCmd::UpdateConfig(config));
    }
    json!({ "success": true })
}

#[tauri::command]
pub fn discord_get_status() -> Value {
    let st = status_store().lock();
    json!({
        "isConnected": st.is_connected,
        "isConnecting": st.is_connecting,
        "enabled": st.enabled,
    })
}
