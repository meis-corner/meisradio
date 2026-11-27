use crate::audio::bass_ffi::{
    cstr_to_string, to_wide_null, BassAsioDeviceInfo, BassChannelInfo, BassLibraries,
    BassWasapiDeviceInfo, BassWasapiInfo, BASS_ACTIVE_STOPPED, BASS_ASIO_RESET_ENABLE,
    BASS_ASIO_RESET_JOIN, BASS_ASIO_RESET_PAUSE, BASS_ASIO_THREAD, BASS_ATTRIB_DSD_RATE,
    BASS_ATTRIB_FREQ, BASS_ATTRIB_VOL, BASS_ATTRIB_VOLDSP, BASS_DSD_DOP, BASS_DSD_RAW,
    BASS_POS_BYTE, BASS_SAMPLE_FLOAT, BASS_STREAM_DECODE, BASS_UNICODE, BASS_WASAPI_AUTOFORMAT,
    BASS_WASAPI_BUFFER, BASS_WASAPI_CURVE_LINEAR, BASS_WASAPI_EXCLUSIVE, WASAPIPROC_BASS,
};
use crate::audio::bin_stream::create_bin_stream;
use crate::config::AppPaths;
use crate::security::normalize_local_path;
use crate::state::AppState;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BassAudioDevice {
    pub id: String,
    pub name: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>,
    #[serde(rename = "type")]
    pub dev_type: String,
    pub is_default: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mixfreq: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PreloadTrackInfo {
    freq: u32,
    chans: u32,
    origres: u32,
    is_dsd: bool,
    dsd_rate: u32,
    start_time: f64,
    end_time: f64,
}

#[derive(Clone, Debug)]
struct TrackInfoSnapshot {
    freq: u32,
    chans: u32,
    origres: u32,
    is_dsd: bool,
    dsd_rate: u32,
    is_native_dsd: bool,
    is_dop: bool,
}

struct BassInner {
    libs: Option<Arc<BassLibraries>>,
    current_stream: u32,
    current_mode: String,       // "wasapi" | "asio"
    active_output_mode: String, // "wasapi" | "asio"
    current_device_id: String,
    current_volume: f32,
    is_paused: bool,
    current_asio_device: i32,
    wasapi_device_index: i32,
    gapless_enabled: bool,
    is_transitioning: bool,
    preloaded_stream: u32,
    preloaded_file_path: Option<String>,
    preloaded_info: Option<PreloadTrackInfo>,
    stream_epoch: u64,
    parked_streams: Vec<u32>,
    last_known_wasapi_devices: Vec<BassAudioDevice>,
    current_start_time: f64,
    current_end_time: f64,
    current_file_path: Option<String>,
    current_is_dsd: bool,
    current_track_info: Option<TrackInfoSnapshot>,
    last_time_emit: Option<Instant>,
}

impl Default for BassInner {
    fn default() -> Self {
        Self {
            libs: None,
            current_stream: 0,
            current_mode: "wasapi".into(),
            active_output_mode: "wasapi".into(),
            current_device_id: "auto".into(),
            current_volume: 1.0,
            is_paused: false,
            current_asio_device: -1,
            wasapi_device_index: -1,
            gapless_enabled: true,
            is_transitioning: false,
            preloaded_stream: 0,
            preloaded_file_path: None,
            preloaded_info: None,
            stream_epoch: 0,
            parked_streams: Vec::new(),
            last_known_wasapi_devices: Vec::new(),
            current_start_time: 0.0,
            current_end_time: 0.0,
            current_file_path: None,
            current_is_dsd: false,
            current_track_info: None,
            last_time_emit: None,
        }
    }
}

pub struct BassManager {
    paths: AppPaths,
    app: AppHandle,
    inner: Mutex<BassInner>,
    pub is_playing: AtomicBool,
    timer_started: AtomicBool,
}

impl BassManager {
    pub fn new(app: AppHandle, paths: AppPaths) -> Arc<Self> {
        Arc::new(Self {
            paths,
            app,
            inner: Mutex::new(BassInner::default()),
            is_playing: AtomicBool::new(false),
            timer_started: AtomicBool::new(false),
        })
    }

    pub fn start_event_loop(self: &Arc<Self>) {
        if self.timer_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let mgr = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(200));
            loop {
                interval.tick().await;
                if !mgr.is_playing.load(Ordering::Relaxed) {
                    continue;
                }
                mgr.poll_progress_tick();
            }
        });
    }

    fn poll_progress_tick(&self) {
        enum TickAction {
            None,
            EmitTime(f64),
            Transitioned(String, PreloadTrackInfo, f64),
            Ended,
        }

        let action = {
            let mut g = self.inner.lock();
            if g.current_stream == 0 || !self.is_playing.load(Ordering::Relaxed) {
                TickAction::None
            } else {
                let raw_pos = get_raw_position(&g);
                let cur_sec = if g.current_start_time > 0.0 {
                    (raw_pos - g.current_start_time).max(0.0)
                } else {
                    raw_pos
                };
                let raw_dur = get_raw_duration(&g);
                let end_cond = if g.current_end_time > 0.0 {
                    g.current_end_time
                } else {
                    raw_dur
                };

                if g.current_end_time > 0.0 && raw_pos >= g.current_end_time {
                    if let Some((np, ni, dur)) = try_gapless_transition(&mut g) {
                        TickAction::Transitioned(np, ni, dur)
                    } else {
                        stop_locked(&mut g, &self.is_playing);
                        TickAction::Ended
                    }
                } else {
                    let is_active = g
                        .libs
                        .as_ref()
                        .map(|l| unsafe { (l.BASS_ChannelIsActive)(g.current_stream) })
                        .unwrap_or(1);
                    if is_active == BASS_ACTIVE_STOPPED
                        || (end_cond > 0.0 && raw_pos >= end_cond - 0.1)
                    {
                        if let Some((np, ni, dur)) = try_gapless_transition(&mut g) {
                            TickAction::Transitioned(np, ni, dur)
                        } else {
                            stop_locked(&mut g, &self.is_playing);
                            TickAction::Ended
                        }
                    } else {
                        let near_end = end_cond > 0.0 && (end_cond - raw_pos) < 2.0;
                        let should_emit = near_end
                            || g.last_time_emit
                                .map(|t| t.elapsed() >= Duration::from_millis(500))
                                .unwrap_or(true);
                        if should_emit {
                            g.last_time_emit = Some(Instant::now());
                            TickAction::EmitTime(cur_sec)
                        } else {
                            TickAction::None
                        }
                    }
                }
            }
        };

        match action {
            TickAction::None => {}
            TickAction::EmitTime(sec) => {
                let _ = self.app.emit("bass:time", sec);
            }
            TickAction::Transitioned(next_path, next_info, dur) => {
                let _ = self.app.emit(
                    "bass:gapless-transition",
                    json!({ "nextPath": next_path, "nextInfo": next_info }),
                );
                if dur > 0.0 {
                    let _ = self.app.emit("bass:duration", dur);
                }
            }
            TickAction::Ended => {
                let _ = self.app.emit("bass:ended", ());
            }
        }
    }

    pub fn ensure_loaded(&self) -> bool {
        let mut g = self.inner.lock();
        if g.libs.is_some() {
            return true;
        }
        match BassLibraries::load(&self.paths) {
            Ok(libs) => {
                g.libs = Some(Arc::new(libs));
                true
            }
            Err(err) => {
                eprintln!("[BassManager] {err}");
                false
            }
        }
    }

    pub fn init(
        &self,
        audio_device: Option<&str>,
        bit_perfect: bool,
        initial_vol: Option<f32>,
        output_type: Option<&str>,
    ) {
        if !self.ensure_loaded() {
            return;
        }
        let mut g = self.inner.lock();
        let mode = output_type.unwrap_or("wasapi").to_string();
        g.current_mode = mode.clone();
        g.active_output_mode = mode;
        g.current_device_id = match audio_device {
            Some(d) if !d.is_empty() && d != "auto" && d != "default" => d.to_string(),
            _ => "auto".into(),
        };
        if let Some(v) = initial_vol {
            if v.is_finite() {
                g.current_volume = v.clamp(0.0, 1.0);
            }
        }
        if !bit_perfect {
            stop_locked(&mut g, &self.is_playing);
            release_devices_locked(&mut g);
        }
    }

    pub fn set_output_type(&self, output_type: &str) {
        let mut g = self.inner.lock();
        if g.current_mode != output_type {
            stop_locked(&mut g, &self.is_playing);
            release_devices_locked(&mut g);
            g.current_mode = output_type.to_string();
            g.active_output_mode = output_type.to_string();
        }
    }

    pub fn set_audio_device(&self, device_id: &str) {
        let new_dev = if device_id.is_empty() { "auto" } else { device_id };
        let mut g = self.inner.lock();
        if g.current_device_id != new_dev {
            g.current_device_id = new_dev.to_string();
            if self.is_playing.load(Ordering::Relaxed) {
                stop_locked(&mut g, &self.is_playing);
            }
            release_devices_locked(&mut g);
        }
    }

    pub fn get_audio_devices(&self, preferred_type: &str) -> Vec<BassAudioDevice> {
        if !self.ensure_loaded() {
            return vec![];
        }
        let g = self.inner.lock();
        let Some(ref libs) = g.libs else {
            return vec![];
        };
        enumerate_devices(libs, preferred_type)
    }

    pub async fn play_file(
        self: &Arc<Self>,
        file_path: &str,
        device_id: Option<&str>,
        start_time: Option<f64>,
        end_time: Option<f64>,
    ) -> bool {
        if !self.ensure_loaded() {
            return false;
        }
        self.start_event_loop();

        let target_path = normalize_local_path(file_path);
        let lower = target_path.to_lowercase();
        let is_dsd = lower.ends_with(".dsf") || lower.ends_with(".dff") || lower.ends_with(".dsd");
        let st = start_time.filter(|v| v.is_finite() && *v > 0.0).unwrap_or(0.0);
        let et = end_time.filter(|v| v.is_finite() && *v > 0.0).unwrap_or(0.0);

        let use_asio = {
            let mut g = self.inner.lock();
            stop_locked(&mut g, &self.is_playing);
            if let Some(d) = device_id {
                if !d.is_empty() && d != "auto" && d != "default" {
                    g.current_device_id = d.to_string();
                }
            }
            g.current_start_time = st;
            g.current_end_time = et;
            g.current_mode == "asio" && g.libs.as_ref().is_some_and(|l| l.has_asio())
        };

        if use_asio {
            if let Some(out_params) = self.try_play_asio(&target_path, is_dsd, st, et) {
                let dur = self.get_duration();
                let _ = self.app.emit("bass:audio-out-params", out_params);
                if dur > 0.0 {
                    let _ = self.app.emit("bass:duration", dur);
                }
                return true;
            }
        }

        self.play_wasapi(&target_path, is_dsd, st, et).await
    }

    fn try_play_asio(
        &self,
        file_path: &str,
        is_dsd: bool,
        start_time: f64,
        end_time: f64,
    ) -> Option<Value> {
        let mut g = self.inner.lock();
        let libs = g.libs.clone()?;
        let asio_devs = enumerate_devices(&libs, "asio");
        if asio_devs.is_empty() {
            return None;
        }
        let dev_idx = asio_devs
            .iter()
            .find(|d| d.id == g.current_device_id)
            .and_then(|d| d.id.parse::<i32>().ok())
            .unwrap_or(0);

        if g.current_asio_device != dev_idx {
            unsafe {
                if let Some(f) = libs.BASS_ASIO_Free {
                    f();
                }
                let ok = libs.BASS_ASIO_Init.map(|f| f(dev_idx, BASS_ASIO_THREAD)).unwrap_or(0) != 0;
                if !ok {
                    return None;
                }
            }
            g.current_asio_device = dev_idx;
        }

        let wide = to_wide_null(file_path);
        let mut chan = 0u32;
        let mut out_sr = 44100u32;
        let mut out_fmt = "PCM".to_string();
        let mut is_native_dsd = false;
        let mut is_dop = false;
        let mut dsd_rate = 0u32;

        unsafe {
            if is_dsd {
                if let Some(dsd_create) = libs.BASS_DSD_StreamCreateFile {
                    // 1. Native 1-bit DSD
                    chan = dsd_create(0, wide.as_ptr(), 0, 0, BASS_DSD_RAW | BASS_STREAM_DECODE | BASS_UNICODE, 0);
                    if chan != 0 {
                        let mut r = 0.0f32;
                        if (libs.BASS_ChannelGetAttribute)(chan, BASS_ATTRIB_DSD_RATE, &mut r) != 0 {
                            dsd_rate = r.round() as u32;
                        }
                        if dsd_rate == 0 {
                            dsd_rate = 2_822_400;
                        }
                        let dsd_ok = libs.BASS_ASIO_SetDSD.map(|f| f(1)).unwrap_or(0) != 0;
                        if dsd_ok {
                            if let Some(sr) = libs.BASS_ASIO_SetRate {
                                sr(dsd_rate as f64);
                            }
                            if let Some(rst) = libs.BASS_ASIO_ChannelReset {
                                rst(0, -1, BASS_ASIO_RESET_ENABLE | BASS_ASIO_RESET_JOIN);
                            }
                            let en = libs.BASS_ASIO_ChannelEnableBASS.map(|f| f(0, 0, chan, 1)).unwrap_or(0) != 0;
                            if en {
                                out_sr = dsd_rate;
                                let factor = (dsd_rate as f64 / 44100.0).round() as u32;
                                out_fmt = format!("DSD{factor} Native (1-bit)");
                                is_native_dsd = true;
                            } else {
                                (libs.BASS_StreamFree)(chan);
                                chan = 0;
                            }
                        } else {
                            (libs.BASS_StreamFree)(chan);
                            chan = 0;
                        }
                    }

                    // 2. DoP
                    if chan == 0 {
                        chan = dsd_create(
                            0,
                            wide.as_ptr(),
                            0,
                            0,
                            BASS_DSD_DOP | BASS_SAMPLE_FLOAT | BASS_STREAM_DECODE | BASS_UNICODE,
                            0,
                        );
                        if chan != 0 {
                            let mut ci = BassChannelInfo::default();
                            (libs.BASS_ChannelGetInfo)(chan, &mut ci);
                            if let Some(sd) = libs.BASS_ASIO_SetDSD {
                                sd(0);
                            }
                            if let Some(sr) = libs.BASS_ASIO_SetRate {
                                sr(ci.freq as f64);
                            }
                            if let Some(rst) = libs.BASS_ASIO_ChannelReset {
                                rst(0, -1, BASS_ASIO_RESET_ENABLE | BASS_ASIO_RESET_JOIN);
                            }
                            if libs.BASS_ASIO_ChannelEnableBASS.map(|f| f(0, 0, chan, 1)).unwrap_or(0) != 0 {
                                out_sr = ci.freq;
                                out_fmt = "DSD (DoP)".into();
                                is_dop = true;
                            } else {
                                (libs.BASS_StreamFree)(chan);
                                chan = 0;
                            }
                        }
                    }

                    // 3. DSD-to-PCM 176.4kHz
                    if chan == 0 {
                        chan = dsd_create(
                            0,
                            wide.as_ptr(),
                            0,
                            0,
                            BASS_SAMPLE_FLOAT | BASS_STREAM_DECODE | BASS_UNICODE,
                            176400,
                        );
                        if chan != 0 {
                            if let Some(sd) = libs.BASS_ASIO_SetDSD {
                                sd(0);
                            }
                            if let Some(sr) = libs.BASS_ASIO_SetRate {
                                sr(176400.0);
                            }
                            if let Some(rst) = libs.BASS_ASIO_ChannelReset {
                                rst(0, -1, BASS_ASIO_RESET_ENABLE | BASS_ASIO_RESET_JOIN);
                            }
                            if libs.BASS_ASIO_ChannelEnableBASS.map(|f| f(0, 0, chan, 1)).unwrap_or(0) != 0 {
                                out_sr = 176400;
                                out_fmt = "DSD-to-PCM (176.4kHz)".into();
                            } else {
                                (libs.BASS_StreamFree)(chan);
                                chan = 0;
                            }
                        }
                    }
                }
            } else {
                chan = if file_path.to_lowercase().ends_with(".bin") {
                    create_bin_stream(&libs, Path::new(file_path), BASS_STREAM_DECODE | BASS_SAMPLE_FLOAT)
                } else {
                    (libs.BASS_StreamCreateFile)(
                        0,
                        wide.as_ptr(),
                        0,
                        0,
                        BASS_STREAM_DECODE | BASS_SAMPLE_FLOAT | BASS_UNICODE,
                    )
                };
                if chan != 0 {
                    let mut ci = BassChannelInfo::default();
                    (libs.BASS_ChannelGetInfo)(chan, &mut ci);
                    if let Some(sd) = libs.BASS_ASIO_SetDSD {
                        sd(0);
                    }
                    if let Some(sr) = libs.BASS_ASIO_SetRate {
                        sr(ci.freq as f64);
                    }
                    if let Some(rst) = libs.BASS_ASIO_ChannelReset {
                        rst(0, -1, BASS_ASIO_RESET_ENABLE | BASS_ASIO_RESET_JOIN);
                    }
                    if libs.BASS_ASIO_ChannelEnableBASS.map(|f| f(0, 0, chan, 1)).unwrap_or(0) != 0 {
                        if ci.chans == 1 {
                            if let Some(mir) = libs.BASS_ASIO_ChannelEnableMirror {
                                mir(1, 0, 0);
                            }
                        }
                        out_sr = ci.freq;
                        out_fmt = if ci.origres > 0 {
                            format!("PCM Bit-Perfect ({}-bit)", ci.origres)
                        } else {
                            "PCM Bit-Perfect (Float)".into()
                        };
                    } else {
                        (libs.BASS_StreamFree)(chan);
                        chan = 0;
                    }
                }
            }

            if chan == 0 {
                return None;
            }
            if start_time > 0.0 {
                let b = (libs.BASS_ChannelSeconds2Bytes)(chan, start_time);
                (libs.BASS_ChannelSetPosition)(chan, b, BASS_POS_BYTE);
            }

            let mut ci = BassChannelInfo::default();
            (libs.BASS_ChannelGetInfo)(chan, &mut ci);

            g.active_output_mode = "asio".into();
            g.current_stream = chan;
            g.current_is_dsd = is_dsd || is_native_dsd;
            g.current_file_path = Some(file_path.to_string());
            g.current_start_time = start_time;
            g.current_end_time = end_time;
            g.current_track_info = Some(TrackInfoSnapshot {
                freq: out_sr,
                chans: ci.chans.max(2),
                origres: ci.origres,
                is_dsd: is_dsd || is_native_dsd,
                dsd_rate,
                is_native_dsd,
                is_dop,
            });
            apply_volume_locked(&g);
            self.is_playing.store(true, Ordering::SeqCst);
            g.is_paused = false;

            let started = libs.BASS_ASIO_Start.map(|f| f(0, 0)).unwrap_or(0) != 0;
            if !started {
                stop_locked(&mut g, &self.is_playing);
                return None;
            }

            Some(json!({
                "samplerate": out_sr,
                "format": out_fmt,
                "channels": format!("{} ch", ci.chans.max(2)),
                "mode": "ASIO",
                "isDsd": is_dsd || is_native_dsd,
            }))
        }
    }

    async fn play_wasapi(
        &self,
        file_path: &str,
        is_dsd: bool,
        start_time: f64,
        end_time: f64,
    ) -> bool {
        let (chan, stream_freq, chans, origres, expected_epoch) = {
            let g = self.inner.lock();
            let Some(ref libs) = g.libs else {
                return false;
            };
            let wide = to_wide_null(file_path);
            let chan = unsafe {
                if is_dsd {
                    libs.BASS_DSD_StreamCreateFile
                        .map(|f| {
                            f(
                                0,
                                wide.as_ptr(),
                                0,
                                0,
                                BASS_SAMPLE_FLOAT | BASS_STREAM_DECODE | BASS_UNICODE,
                                176400,
                            )
                        })
                        .unwrap_or(0)
                } else if file_path.to_lowercase().ends_with(".bin") {
                    create_bin_stream(libs, Path::new(file_path), BASS_STREAM_DECODE | BASS_SAMPLE_FLOAT)
                } else {
                    (libs.BASS_StreamCreateFile)(
                        0,
                        wide.as_ptr(),
                        0,
                        0,
                        BASS_STREAM_DECODE | BASS_SAMPLE_FLOAT | BASS_UNICODE,
                    )
                }
            };
            if chan == 0 {
                let code = unsafe { (libs.BASS_ErrorGetCode)() };
                let _ = self
                    .app
                    .emit("bass:error", format!("Cannot decode audio file (code {code})"));
                return false;
            }
            unsafe {
                if start_time > 0.0 {
                    let b = (libs.BASS_ChannelSeconds2Bytes)(chan, start_time);
                    (libs.BASS_ChannelSetPosition)(chan, b, BASS_POS_BYTE);
                }
                let mut ci = BassChannelInfo::default();
                (libs.BASS_ChannelGetInfo)(chan, &mut ci);
                let sr = if is_dsd { 176400 } else { ci.freq.max(44100) };
                (chan, sr, ci.chans.max(2), ci.origres, g.stream_epoch)
            }
        };

        // Enumerate WASAPI devices resiliently (3 x 50ms retries if USB DAC is churning)
        let mut devs = self.get_audio_devices("wasapi");
        for _ in 0..3 {
            if !devs.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            if self.inner.lock().stream_epoch != expected_epoch {
                let g = self.inner.lock();
                if let Some(ref libs) = g.libs {
                    unsafe {
                        (libs.BASS_StreamFree)(chan);
                    }
                }
                return false;
            }
            devs = self.get_audio_devices("wasapi");
        }
        if devs.is_empty() {
            devs = self.inner.lock().last_known_wasapi_devices.clone();
        } else {
            self.inner.lock().last_known_wasapi_devices = devs.clone();
        }

        if devs.is_empty() {
            let g = self.inner.lock();
            if let Some(ref libs) = g.libs {
                unsafe {
                    (libs.BASS_StreamFree)(chan);
                }
            }
            self.is_playing.store(false, Ordering::SeqCst);
            let _ = self.app.emit(
                "bass:error",
                "Không tìm thấy thiết bị xuất âm thanh khả dụng (DAC/Loa/Tai nghe chưa được kết nối hoặc đã bị ngắt).",
            );
            return false;
        }

        let res = {
            let mut g = self.inner.lock();
            if g.stream_epoch != expected_epoch {
                if let Some(ref libs) = g.libs {
                    unsafe {
                        (libs.BASS_StreamFree)(chan);
                    }
                }
                return false;
            }

            let dev_idx = devs
                .iter()
                .find(|d| d.id == g.current_device_id)
                .or_else(|| devs.iter().find(|d| d.is_default))
                .or_else(|| devs.first())
                .and_then(|d| d.id.parse::<i32>().ok())
                .unwrap_or(-1);

            let (ok, is_excl, active_freq) = {
                let Some(ref libs) = g.libs else {
                    return false;
                };
                init_wasapi_stream(libs, dev_idx, stream_freq, chans, chan)
            };

            if !ok {
                let err_code = g.libs.as_ref().map(|l| unsafe { (l.BASS_ErrorGetCode)() }).unwrap_or(0);
                if let Some(ref libs) = g.libs {
                    unsafe {
                        (libs.BASS_StreamFree)(chan);
                    }
                }
                self.is_playing.store(false, Ordering::SeqCst);
                Err(format_bass_error_msg(err_code, "wasapi"))
            } else {
                g.wasapi_device_index = dev_idx;
                g.active_output_mode = "wasapi".into();
                g.current_stream = chan;
                g.current_start_time = start_time;
                g.current_end_time = end_time;
                g.current_is_dsd = is_dsd;
                g.current_file_path = Some(file_path.to_string());
                g.current_track_info = Some(TrackInfoSnapshot {
                    freq: stream_freq,
                    chans,
                    origres,
                    is_dsd,
                    dsd_rate: 0,
                    is_native_dsd: false,
                    is_dop: false,
                });
                apply_volume_locked(&g);
                self.is_playing.store(true, Ordering::SeqCst);
                g.is_paused = false;

                let started = g
                    .libs
                    .as_ref()
                    .and_then(|l| l.BASS_WASAPI_Start)
                    .map(|f| unsafe { f() != 0 })
                    .unwrap_or(false);
                if !started {
                    let err_code =
                        g.libs.as_ref().map(|l| unsafe { (l.BASS_ErrorGetCode)() }).unwrap_or(0);
                    stop_locked(&mut g, &self.is_playing);
                    release_devices_locked(&mut g);
                    Err(format_bass_error_msg(err_code, "wasapi"))
                } else {
                    let fmt = if is_dsd {
                        "DSD-to-PCM (176.4kHz)"
                    } else if is_excl {
                        "WASAPI Exclusive"
                    } else {
                        "WASAPI Shared"
                    };
                    Ok(json!({
                        "samplerate": active_freq,
                        "format": fmt,
                        "channels": format!("{chans} ch"),
                        "mode": "WASAPI",
                        "isDsd": is_dsd,
                    }))
                }
            }
        };

        match res {
            Ok(params) => {
                let dur = self.get_duration();
                let _ = self.app.emit("bass:audio-out-params", params);
                if dur > 0.0 {
                    let _ = self.app.emit("bass:duration", dur);
                }
                true
            }
            Err(err_msg) => {
                let _ = self.app.emit("bass:error", err_msg);
                false
            }
        }
    }

    pub fn play(&self) {
        let mut g = self.inner.lock();
        if g.current_stream == 0 {
            return;
        }
        self.is_playing.store(true, Ordering::SeqCst);
        g.is_paused = false;
        let started = if let Some(ref libs) = g.libs {
            unsafe {
                if g.active_output_mode == "asio" {
                    libs.BASS_ASIO_ChannelReset
                        .map(|f| f(0, 0, BASS_ASIO_RESET_PAUSE) != 0)
                        .unwrap_or(true)
                } else {
                    libs.BASS_WASAPI_Start.map(|f| f() != 0).unwrap_or(false)
                }
            }
        } else {
            false
        };
        if !started {
            self.is_playing.store(false, Ordering::SeqCst);
            g.is_paused = true;
            drop(g);
            let _ = self.app.emit("bass:paused", true);
        } else {
            drop(g);
            let _ = self.app.emit("bass:paused", false);
        }
    }

    pub fn pause(&self) {
        let mut g = self.inner.lock();
        if g.current_stream == 0 {
            return;
        }
        if let Some(ref libs) = g.libs {
            unsafe {
                if g.active_output_mode == "asio" {
                    if let Some(f) = libs.BASS_ASIO_ChannelPause {
                        f(0, 0);
                    }
                } else if let Some(f) = libs.BASS_WASAPI_Stop {
                    f(0);
                }
            }
        }
        self.is_playing.store(false, Ordering::SeqCst);
        g.is_paused = true;
        drop(g);
        let _ = self.app.emit("bass:paused", true);
    }

    pub fn stop(&self) {
        let mut g = self.inner.lock();
        stop_locked(&mut g, &self.is_playing);
    }

    pub fn seek(&self, pos_seconds: f64, mode: &str) {
        let g = self.inner.lock();
        let Some(ref libs) = g.libs else {
            return;
        };
        if g.current_stream == 0 {
            return;
        }
        let cur_rel = if g.current_start_time > 0.0 {
            (get_raw_position(&g) - g.current_start_time).max(0.0)
        } else {
            get_raw_position(&g)
        };
        let base_sec = if mode == "relative" {
            cur_rel + pos_seconds
        } else {
            pos_seconds
        };
        let mut target_sec = g.current_start_time + base_sec.max(0.0);
        if g.current_end_time > 0.0 && target_sec > g.current_end_time {
            target_sec = g.current_end_time;
        }
        unsafe {
            let bytes = (libs.BASS_ChannelSeconds2Bytes)(g.current_stream, target_sec);
            (libs.BASS_ChannelSetPosition)(g.current_stream, bytes, BASS_POS_BYTE);
        }
    }

    pub fn set_volume(&self, vol: f32) {
        let mut g = self.inner.lock();
        g.current_volume = if vol.is_finite() {
            vol.clamp(0.0, 1.0)
        } else {
            1.0
        };
        apply_volume_locked(&g);
    }

    pub fn set_gapless(&self, enabled: bool) {
        let mut g = self.inner.lock();
        g.gapless_enabled = enabled;
        if !enabled && g.preloaded_stream != 0 {
            let h = g.preloaded_stream;
            if let Some(ref libs) = g.libs {
                unsafe {
                    (libs.BASS_StreamFree)(h);
                }
            }
            g.preloaded_stream = 0;
            g.preloaded_file_path = None;
            g.preloaded_info = None;
        }
    }

    pub fn preload_next_track(
        &self,
        file_path: &str,
        start_time: Option<f64>,
        end_time: Option<f64>,
    ) -> Value {
        let mut g = self.inner.lock();
        if !g.gapless_enabled {
            return json!({ "preloaded": false, "reason": "gapless-disabled" });
        }
        if g.libs.is_none() || g.current_stream == 0 || !self.is_playing.load(Ordering::Relaxed) {
            return json!({ "preloaded": false, "reason": "not-ready" });
        }
        if g.is_transitioning {
            return json!({ "preloaded": false, "reason": "transition-in-flight" });
        }
        let resolved = normalize_local_path(file_path);
        if resolved.is_empty() {
            return json!({ "preloaded": false, "reason": "invalid-path" });
        }
        let st = start_time.filter(|v| v.is_finite() && *v > 0.0).unwrap_or(0.0);
        let et = end_time.filter(|v| v.is_finite() && *v > 0.0).unwrap_or(0.0);

        if g.preloaded_stream != 0
            && g.preloaded_file_path.as_deref() == Some(resolved.as_str())
            && g.preloaded_info
                .as_ref()
                .is_some_and(|i| (i.start_time - st).abs() < 0.001 && (i.end_time - et).abs() < 0.001)
        {
            return json!({ "preloaded": true });
        }

        if g.preloaded_stream != 0 {
            let old = g.preloaded_stream;
            g.parked_streams.push(old);
            g.preloaded_stream = 0;
            g.preloaded_file_path = None;
            g.preloaded_info = None;
        }

        let lower = resolved.to_lowercase();
        let next_is_dsd =
            lower.ends_with(".dsf") || lower.ends_with(".dff") || lower.ends_with(".dsd");
        let wide = to_wide_null(&resolved);

        let cur_info = g.current_track_info.clone();
        let active_mode = g.active_output_mode.clone();
        let cur_stream = g.current_stream;
        let cur_is_dsd = g.current_is_dsd;

        let Some(libs) = g.libs.clone() else {
            return json!({ "preloaded": false, "reason": "not-ready" });
        };

        let next_chan = unsafe {
            if next_is_dsd {
                if let Some(dsd_create) = libs.BASS_DSD_StreamCreateFile {
                    if active_mode == "asio" && cur_info.as_ref().is_some_and(|i| i.is_native_dsd) {
                        dsd_create(0, wide.as_ptr(), 0, 0, BASS_DSD_RAW | BASS_STREAM_DECODE | BASS_UNICODE, 0)
                    } else if active_mode == "asio" && cur_info.as_ref().is_some_and(|i| i.is_dop) {
                        dsd_create(0, wide.as_ptr(), 0, 0, BASS_DSD_DOP | BASS_SAMPLE_FLOAT | BASS_STREAM_DECODE | BASS_UNICODE, 0)
                    } else {
                        let rate = cur_info.as_ref().map(|i| i.freq).unwrap_or(176400);
                        dsd_create(0, wide.as_ptr(), 0, 0, BASS_SAMPLE_FLOAT | BASS_STREAM_DECODE | BASS_UNICODE, rate)
                    }
                } else {
                    0
                }
            } else if lower.ends_with(".bin") {
                create_bin_stream(&libs, Path::new(&resolved), BASS_STREAM_DECODE | BASS_SAMPLE_FLOAT)
            } else {
                (libs.BASS_StreamCreateFile)(0, wide.as_ptr(), 0, 0, BASS_STREAM_DECODE | BASS_SAMPLE_FLOAT | BASS_UNICODE)
            }
        };

        if next_chan == 0 {
            let err = unsafe { (libs.BASS_ErrorGetCode)() };
            return json!({ "preloaded": false, "reason": format!("decode-failed-code-{err}") });
        }

        let mut next_ci = BassChannelInfo::default();
        let mut cur_ci = BassChannelInfo::default();
        let mut next_dsd_rate = 0u32;
        let mut cur_dsd_rate = 0u32;
        unsafe {
            (libs.BASS_ChannelGetInfo)(next_chan, &mut next_ci);
            (libs.BASS_ChannelGetInfo)(cur_stream, &mut cur_ci);
            if next_is_dsd {
                let mut r = 0.0f32;
                if (libs.BASS_ChannelGetAttribute)(next_chan, BASS_ATTRIB_DSD_RATE, &mut r) != 0 {
                    next_dsd_rate = r.round() as u32;
                }
            }
            if cur_is_dsd {
                let mut r = 0.0f32;
                if (libs.BASS_ChannelGetAttribute)(cur_stream, BASS_ATTRIB_DSD_RATE, &mut r) != 0 {
                    cur_dsd_rate = r.round() as u32;
                }
            }
        }

        let cur_freq = if cur_ci.freq > 0 {
            cur_ci.freq
        } else {
            cur_info.as_ref().map(|i| i.freq).unwrap_or(0)
        };
        let cur_chans = if cur_ci.chans > 0 {
            cur_ci.chans
        } else {
            cur_info.as_ref().map(|i| i.chans).unwrap_or(0)
        };
        let cur_origres = if cur_ci.origres > 0 {
            cur_ci.origres
        } else {
            cur_info.as_ref().map(|i| i.origres).unwrap_or(0)
        };
        let cur_dsdr = if cur_dsd_rate > 0 {
            cur_dsd_rate
        } else {
            cur_info.as_ref().map(|i| i.dsd_rate).unwrap_or(0)
        };

        let matches = next_ci.freq == cur_freq
            && next_ci.chans == cur_chans
            && next_ci.origres == cur_origres
            && next_is_dsd == cur_is_dsd
            && next_dsd_rate == cur_dsdr;

        if !matches {
            unsafe {
                (libs.BASS_StreamFree)(next_chan);
            }
            return json!({ "preloaded": false, "reason": "format-mismatch-no-resample" });
        }

        if st > 0.0 {
            unsafe {
                let b = (libs.BASS_ChannelSeconds2Bytes)(next_chan, st);
                (libs.BASS_ChannelSetPosition)(next_chan, b, BASS_POS_BYTE);
            }
        }

        g.preloaded_stream = next_chan;
        g.preloaded_file_path = Some(resolved);
        g.preloaded_info = Some(PreloadTrackInfo {
            freq: next_ci.freq,
            chans: next_ci.chans,
            origres: next_ci.origres,
            is_dsd: next_is_dsd,
            dsd_rate: next_dsd_rate,
            start_time: st,
            end_time: et,
        });

        json!({ "preloaded": true })
    }

    pub fn get_duration(&self) -> f64 {
        let g = self.inner.lock();
        get_effective_duration(&g)
    }

    pub fn kill_sync(&self) {
        let mut g = self.inner.lock();
        stop_locked(&mut g, &self.is_playing);
        // Flush twice so current stream also frees on shutdown
        let remaining = std::mem::take(&mut g.parked_streams);
        if let Some(ref libs) = g.libs {
            for h in remaining {
                if h != 0 {
                    unsafe {
                        (libs.BASS_StreamFree)(h);
                    }
                }
            }
        }
        release_devices_locked(&mut g);
        if let Some(ref libs) = g.libs {
            unsafe {
                (libs.BASS_Free)();
            }
        }
        g.libs = None;
    }
}

impl Drop for BassManager {
    fn drop(&mut self) {
        self.kill_sync();
    }
}

fn enumerate_devices(libs: &BassLibraries, preferred_type: &str) -> Vec<BassAudioDevice> {
    let mut devices = Vec::new();
    if preferred_type == "asio" {
        if let Some(get_info) = libs.BASS_ASIO_GetDeviceInfo {
            for i in 0u32..64 {
                let mut info = BassAsioDeviceInfo::default();
                if unsafe { get_info(i, &mut info) } == 0 {
                    break;
                }
                let name = unsafe { cstr_to_string(info.name) };
                if !name.is_empty() {
                    devices.push(BassAudioDevice {
                        id: i.to_string(),
                        description: format!("{name} (ASIO)"),
                        name,
                        driver: Some(unsafe { cstr_to_string(info.driver) }),
                        dev_type: "asio".into(),
                        is_default: i == 0,
                        mixfreq: None,
                    });
                }
            }
        }
        return devices;
    }

    if let Some(get_info) = libs.BASS_WASAPI_GetDeviceInfo {
        for i in 0u32..128 {
            let mut info = BassWasapiDeviceInfo::default();
            if unsafe { get_info(i, &mut info) } == 0 {
                break;
            }
            let is_input = (info.flags & 16) != 0;
            let is_enabled = (info.flags & 1) != 0;
            let name = unsafe { cstr_to_string(info.name) };
            if is_enabled && !is_input && !name.is_empty() {
                let desc = if info.mixfreq > 0 {
                    format!("{name} ({}kHz)", info.mixfreq as f64 / 1000.0)
                } else {
                    format!("{name} (WASAPI Exclusive)")
                };
                devices.push(BassAudioDevice {
                    id: i.to_string(),
                    name,
                    description: desc,
                    driver: None,
                    dev_type: "wasapi".into(),
                    is_default: (info.flags & 2) != 0,
                    mixfreq: Some(info.mixfreq),
                });
            }
        }
    }
    devices
}

fn init_wasapi_stream(
    libs: &BassLibraries,
    dev_idx: i32,
    stream_freq: u32,
    chans: u32,
    chan: u32,
) -> (bool, bool, u32) {
    unsafe {
        if let Some(stop_fn) = libs.BASS_WASAPI_Stop {
            stop_fn(1);
        }
        if let Some(free_fn) = libs.BASS_WASAPI_Free {
            free_fn();
        }
        let Some(init_fn) = libs.BASS_WASAPI_Init else {
            return (false, true, stream_freq);
        };

        let mut ok = init_fn(
            dev_idx,
            stream_freq,
            chans,
            BASS_WASAPI_EXCLUSIVE | BASS_WASAPI_BUFFER,
            0.4,
            0.05,
            WASAPIPROC_BASS,
            chan as usize,
        ) != 0;
        let mut is_excl = true;

        if !ok {
            ok = init_fn(
                dev_idx,
                0,
                0,
                BASS_WASAPI_BUFFER | BASS_WASAPI_AUTOFORMAT,
                0.4,
                0.05,
                WASAPIPROC_BASS,
                chan as usize,
            ) != 0;
            is_excl = false;
        }
        if !ok {
            return (false, is_excl, stream_freq);
        }

        let mut active_freq = stream_freq;
        if let Some(get_info) = libs.BASS_WASAPI_GetInfo {
            let mut wi = BassWasapiInfo::default();
            if get_info(&mut wi) != 0 && wi.freq > 0 {
                active_freq = wi.freq;
                if !is_excl && (wi.freq != stream_freq || (wi.chans > 0 && wi.chans != chans)) {
                    (libs.BASS_ChannelSetAttribute)(chan, BASS_ATTRIB_FREQ, wi.freq as f32);
                }
            }
        }
        (true, is_excl, active_freq)
    }
}

fn try_gapless_transition(g: &mut BassInner) -> Option<(String, PreloadTrackInfo, f64)> {
    if !g.gapless_enabled || g.is_transitioning || g.preloaded_stream == 0 || g.libs.is_none() {
        return None;
    }
    g.is_transitioning = true;
    let old_stream = g.current_stream;
    let next_stream = g.preloaded_stream;
    let next_path = g.preloaded_file_path.take()?;
    let next_info = g.preloaded_info.take()?;
    g.preloaded_stream = 0;

    g.current_stream = next_stream;
    g.current_start_time = next_info.start_time;
    g.current_end_time = next_info.end_time;
    g.current_is_dsd = next_info.is_dsd;
    g.current_file_path = Some(next_path.clone());
    if let Some(ref mut t) = g.current_track_info {
        t.freq = next_info.freq;
        t.chans = next_info.chans;
        t.origres = next_info.origres;
        t.is_dsd = next_info.is_dsd;
        t.dsd_rate = next_info.dsd_rate;
    }

    let ok = if g.active_output_mode == "asio" {
        let Some(ref libs) = g.libs else {
            g.is_transitioning = false;
            return None;
        };
        unsafe {
            if let Some(rst) = libs.BASS_ASIO_ChannelReset {
                rst(0, -1, BASS_ASIO_RESET_ENABLE | BASS_ASIO_RESET_JOIN);
            }
            libs.BASS_ASIO_ChannelEnableBASS
                .map(|f| f(0, 0, next_stream, 1) != 0)
                .unwrap_or(false)
        }
    } else {
        let dev_idx = if g.wasapi_device_index >= 0 {
            g.wasapi_device_index
        } else {
            -1
        };
        let (init_ok, _, _) = {
            let Some(ref libs) = g.libs else {
                g.is_transitioning = false;
                return None;
            };
            init_wasapi_stream(libs, dev_idx, next_info.freq.max(44100), next_info.chans.max(2), next_stream)
        };
        if !init_ok {
            false
        } else {
            apply_volume_locked(g);
            g.libs
                .as_ref()
                .and_then(|l| l.BASS_WASAPI_Start)
                .map(|f| unsafe { f() != 0 })
                .unwrap_or(false)
        }
    };

    if !ok {
        g.is_transitioning = false;
        return None;
    }

    if old_stream != 0 && old_stream != g.current_stream {
        if let Some(ref libs) = g.libs {
            unsafe {
                (libs.BASS_StreamFree)(old_stream);
            }
        }
    }
    apply_volume_locked(g);
    let dur = get_effective_duration(g);
    g.is_transitioning = false;
    Some((next_path, next_info, dur))
}

fn stop_locked(g: &mut BassInner, is_playing: &AtomicBool) {
    is_playing.store(false, Ordering::SeqCst);
    g.is_paused = false;
    g.stream_epoch = g.stream_epoch.wrapping_add(1);

    let parked = std::mem::take(&mut g.parked_streams);
    if let Some(ref libs) = g.libs {
        for h in parked {
            if h != 0 && h != g.current_stream && h != g.preloaded_stream {
                unsafe {
                    (libs.BASS_StreamFree)(h);
                }
            }
        }
    }

    if g.preloaded_stream != 0 {
        g.parked_streams.push(g.preloaded_stream);
        g.preloaded_stream = 0;
        g.preloaded_file_path = None;
        g.preloaded_info = None;
    }

    g.current_start_time = 0.0;
    g.current_end_time = 0.0;
    g.current_track_info = None;

    if let Some(ref libs) = g.libs {
        unsafe {
            if g.active_output_mode == "asio" {
                if let Some(f) = libs.BASS_ASIO_Stop {
                    f();
                }
                if let Some(f) = libs.BASS_ASIO_ChannelReset {
                    f(0, -1, BASS_ASIO_RESET_ENABLE | BASS_ASIO_RESET_JOIN);
                }
            } else if let Some(f) = libs.BASS_WASAPI_Stop {
                f(1);
            }
        }
    }

    if g.current_stream != 0 {
        g.parked_streams.push(g.current_stream);
        g.current_stream = 0;
    }
}

fn release_devices_locked(g: &mut BassInner) {
    g.current_asio_device = -1;
    g.wasapi_device_index = -1;
    if let Some(ref libs) = g.libs {
        unsafe {
            if let Some(f) = libs.BASS_ASIO_Stop {
                f();
            }
            if let Some(f) = libs.BASS_ASIO_ChannelReset {
                f(0, -1, BASS_ASIO_RESET_ENABLE | BASS_ASIO_RESET_JOIN);
            }
            if let Some(f) = libs.BASS_ASIO_Free {
                f();
            }
            if let Some(f) = libs.BASS_WASAPI_Stop {
                f(1);
            }
            if let Some(f) = libs.BASS_WASAPI_Free {
                f();
            }
        }
    }
}

fn apply_volume_locked(g: &BassInner) {
    let vol = g.current_volume.clamp(0.0, 1.0);
    let Some(ref libs) = g.libs else {
        return;
    };
    unsafe {
        if g.current_stream != 0 {
            (libs.BASS_ChannelSetAttribute)(g.current_stream, BASS_ATTRIB_VOL, vol);
            if g.active_output_mode == "wasapi" {
                (libs.BASS_ChannelSetAttribute)(g.current_stream, BASS_ATTRIB_VOLDSP, vol);
            }
        }
        if g.active_output_mode == "asio" {
            if let Some(f) = libs.BASS_ASIO_ChannelSetVolume {
                f(0, -1, vol);
                f(0, 0, vol);
                f(0, 1, vol);
            }
        } else if let Some(f) = libs.BASS_WASAPI_SetVolume {
            f(BASS_WASAPI_CURVE_LINEAR, vol);
        }
    }
}

fn get_raw_position(g: &BassInner) -> f64 {
    let Some(ref libs) = g.libs else {
        return 0.0;
    };
    if g.current_stream == 0 {
        return 0.0;
    }
    unsafe {
        let pos = (libs.BASS_ChannelGetPosition)(g.current_stream, BASS_POS_BYTE);
        (libs.BASS_ChannelBytes2Seconds)(g.current_stream, pos).max(0.0)
    }
}

fn get_raw_duration(g: &BassInner) -> f64 {
    let Some(ref libs) = g.libs else {
        return 0.0;
    };
    if g.current_stream == 0 {
        return 0.0;
    }
    unsafe {
        let len = (libs.BASS_ChannelGetLength)(g.current_stream, BASS_POS_BYTE);
        if len > 0 {
            (libs.BASS_ChannelBytes2Seconds)(g.current_stream, len).max(0.0)
        } else {
            0.0
        }
    }
}

fn get_effective_duration(g: &BassInner) -> f64 {
    if g.current_end_time > 0.0 && g.current_end_time > g.current_start_time {
        return g.current_end_time - g.current_start_time;
    }
    let raw = get_raw_duration(g);
    if g.current_start_time > 0.0 {
        (raw - g.current_start_time).max(0.0)
    } else {
        raw
    }
}

fn format_bass_error_msg(code: i32, mode: &str) -> String {
    match code {
        23 => "Thiết bị âm thanh không hợp lệ hoặc đã bị ngắt kết nối. Vui lòng kiểm tra DAC/Loa/Tai nghe (BASS_ERROR_DEVICE: 23).".into(),
        3 => "Driver âm thanh không khả dụng. Vui lòng kiểm tra cáp cắm hoặc bật nguồn thiết bị DAC (BASS_ERROR_DRIVER: 3).".into(),
        5003 => "Không thể chiếm quyền độc quyền thiết bị âm thanh. Thiết bị đang được ứng dụng khác sử dụng (BASS_ERROR_WASAPI_DENIED: 5003).".into(),
        6 => "Thiết bị không hỗ trợ định dạng/tần số lấy mẫu này (BASS_ERROR_FORMAT: 6).".into(),
        5000 => "WASAPI không khả dụng trên hệ thống (BASS_ERROR_WASAPI: 5000).".into(),
        8 => "Hệ thống âm thanh chưa được khởi tạo (BASS_ERROR_INIT: 8).".into(),
        _ => format!(
            "{} failed (code {code})",
            if mode == "wasapi" {
                "BASS_WASAPI_Init"
            } else {
                "BASS_ASIO_Init"
            }
        ),
    }
}

// ==========================================
// TAURI IPC COMMANDS
// ==========================================

#[tauri::command]
pub async fn bass_play(
    state: tauri::State<'_, Arc<AppState>>,
    url: String,
    device_id_or_crossfade: Option<Value>,
    _exclusive: Option<bool>,
    start_time: Option<f64>,
    end_time: Option<f64>,
) -> Result<bool, String> {
    let dev = match device_id_or_crossfade {
        Some(Value::String(s)) => Some(s),
        _ => None,
    };
    Ok(state
        .bass
        .play_file(&url, dev.as_deref(), start_time, end_time)
        .await)
}

#[tauri::command]
pub fn bass_set_gapless(state: tauri::State<'_, Arc<AppState>>, enabled: bool) {
    state.bass.set_gapless(enabled);
}

#[tauri::command]
pub fn bass_preload_next(
    state: tauri::State<'_, Arc<AppState>>,
    file_path: String,
    start_time: Option<f64>,
    end_time: Option<f64>,
) -> Value {
    state
        .bass
        .preload_next_track(&file_path, start_time, end_time)
}

#[tauri::command]
pub fn bass_resume(state: tauri::State<'_, Arc<AppState>>) {
    state.bass.play();
}

#[tauri::command]
pub fn bass_pause(state: tauri::State<'_, Arc<AppState>>) {
    state.bass.pause();
}

#[tauri::command]
pub fn bass_stop(state: tauri::State<'_, Arc<AppState>>) {
    state.bass.stop();
}

#[tauri::command]
pub fn bass_seek(state: tauri::State<'_, Arc<AppState>>, pos: f64, mode: Option<String>) {
    state
        .bass
        .seek(pos, mode.as_deref().unwrap_or("absolute"));
}

#[tauri::command]
pub fn bass_set_volume(state: tauri::State<'_, Arc<AppState>>, vol: f32) {
    state.bass.set_volume(vol);
}

#[tauri::command]
pub fn bass_set_equalizer(
    _bands: Value,
    _preamp: Option<f32>,
) {
    // Bit-Perfect mode bypasses EQ
}

#[tauri::command]
pub fn bass_set_bit_perfect(
    state: tauri::State<'_, Arc<AppState>>,
    val: bool,
    current_vol: Option<f64>,
    output_type: Option<String>,
) -> Value {
    let mut patch = serde_json::Map::new();
    patch.insert("bitPerfectEnabled".into(), json!(val));
    if let Some(ref ot) = output_type {
        patch.insert("bitPerfectType".into(), json!(ot));
    }
    if let Some(cv) = current_vol {
        patch.insert("volume".into(), json!(cv));
    }
    let cfg = state.config.save_config(&Value::Object(patch));
    let eff_vol = current_vol
        .or_else(|| cfg.get("volume").and_then(|v| v.as_f64()))
        .unwrap_or(1.0)
        .clamp(0.0, 1.0);
    let gain = (eff_vol * eff_vol) as f32;
    let ot = cfg
        .get("bitPerfectType")
        .and_then(|v| v.as_str())
        .unwrap_or("wasapi");
    let dev = cfg.get("audioDevice").and_then(|v| v.as_str());
    state.bass.init(dev, val, Some(gain), Some(ot));
    json!({ "success": true })
}

#[tauri::command]
pub fn bass_set_output_type(state: tauri::State<'_, Arc<AppState>>, output_type: String) -> Value {
    state
        .config
        .save_config(&json!({ "bitPerfectType": output_type }));
    state.bass.set_output_type(&output_type);
    json!({ "success": true })
}

#[tauri::command]
pub fn music_set_audio_device(state: tauri::State<'_, Arc<AppState>>, device_id: String) -> Value {
    state
        .config
        .save_config(&json!({ "audioDevice": device_id }));
    state.bass.set_audio_device(&device_id);
    json!({ "success": true })
}

#[tauri::command]
pub fn music_get_audio_devices(
    state: tauri::State<'_, Arc<AppState>>,
    output_type: Option<String>,
) -> Value {
    let cfg = state.config.get_config();
    let target = output_type
        .as_deref()
        .or_else(|| cfg.get("bitPerfectType").and_then(|v| v.as_str()))
        .unwrap_or("wasapi");
    let raw = state.bass.get_audio_devices(target);
    let devices: Vec<Value> = raw
        .into_iter()
        .map(|d| {
            json!({
                "name": d.id,
                "description": d.description,
                "type": d.dev_type,
            })
        })
        .collect();
    json!({ "success": true, "devices": devices })
}
