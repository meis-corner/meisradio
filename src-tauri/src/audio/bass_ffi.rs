use crate::config::AppPaths;
use libloading::{Library, Symbol};
use std::ffi::{c_char, c_float, c_int, c_void};
use std::path::{Path, PathBuf};

pub const BASS_STREAM_DECODE: u32 = 0x200000;
pub const BASS_SAMPLE_FLOAT: u32 = 0x100;
pub const BASS_POS_BYTE: u32 = 0;
pub const BASS_ATTRIB_FREQ: u32 = 1;
pub const BASS_ATTRIB_VOL: u32 = 2;
pub const BASS_ATTRIB_VOLDSP: u32 = 19;
pub const BASS_ACTIVE_STOPPED: u32 = 0;
pub const BASS_UNICODE: u32 = 0x8000_0000;

pub const BASS_DSD_RAW: u32 = 0x200;
pub const BASS_DSD_DOP: u32 = 0x400;
pub const BASS_ATTRIB_DSD_RATE: u32 = 0x14001;

pub const BASS_ASIO_THREAD: u32 = 1;
pub const BASS_ASIO_RESET_ENABLE: u32 = 1;
pub const BASS_ASIO_RESET_JOIN: u32 = 2;
pub const BASS_ASIO_RESET_PAUSE: u32 = 4;

pub const BASS_WASAPI_EXCLUSIVE: u32 = 1;
pub const BASS_WASAPI_AUTOFORMAT: u32 = 2;
pub const BASS_WASAPI_BUFFER: u32 = 4;
pub const BASS_WASAPI_CURVE_LINEAR: u32 = 0;
pub const WASAPIPROC_BASS: isize = -1;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct BassChannelInfo {
    pub freq: u32,
    pub chans: u32,
    pub flags: u32,
    pub ctype: u32,
    pub origres: u32,
    pub plugin: u32,
    pub sample: u32,
    pub filename: *const c_char,
}

impl Default for BassChannelInfo {
    fn default() -> Self {
        Self {
            freq: 0,
            chans: 0,
            flags: 0,
            ctype: 0,
            origres: 0,
            plugin: 0,
            sample: 0,
            filename: std::ptr::null(),
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct BassFileProcs {
    pub close: unsafe extern "system" fn(user: *mut c_void),
    pub length: unsafe extern "system" fn(user: *mut c_void) -> u64,
    pub read: unsafe extern "system" fn(buffer: *mut c_void, length: u32, user: *mut c_void) -> u32,
    pub seek: unsafe extern "system" fn(offset: u64, user: *mut c_void) -> i32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct BassAsioDeviceInfo {
    pub name: *const c_char,
    pub driver: *const c_char,
}

impl Default for BassAsioDeviceInfo {
    fn default() -> Self {
        Self {
            name: std::ptr::null(),
            driver: std::ptr::null(),
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct BassWasapiDeviceInfo {
    pub name: *const c_char,
    pub id: *const c_char,
    pub dev_type: u32,
    pub flags: u32,
    pub minperiod: f32,
    pub defperiod: f32,
    pub mixfreq: u32,
    pub mixchans: u32,
}

impl Default for BassWasapiDeviceInfo {
    fn default() -> Self {
        Self {
            name: std::ptr::null(),
            id: std::ptr::null(),
            dev_type: 0,
            flags: 0,
            minperiod: 0.0,
            defperiod: 0.0,
            mixfreq: 0,
            mixchans: 0,
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct BassWasapiInfo {
    pub initflags: u32,
    pub freq: u32,
    pub chans: u32,
    pub format: u32,
    pub buflen: u32,
    pub volmax: f32,
    pub volmin: f32,
    pub volstep: f32,
}

pub fn to_wide_null(s: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    Path::new(s)
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// # Safety
/// `ptr` must either be null or point to a valid NUL-terminated C string.
pub unsafe fn cstr_to_string(ptr: *const c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    std::ffi::CStr::from_ptr(ptr).to_string_lossy().into_owned()
}

pub fn get_bass_dll_path(paths: &AppPaths, dll_name: &str) -> PathBuf {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(ref res) = paths.resource_dir {
        candidates.push(res.join("bin").join("bass").join(dll_name));
        candidates.push(res.join("bin").join(dll_name));
        candidates.push(res.join("resources").join("bin").join("bass").join(dll_name));
    }
    candidates.push(paths.bin_dir.join("bass").join(dll_name));
    candidates.push(paths.bin_dir.join(dll_name));
    if let Ok(cwd) = std::env::current_dir() {
        candidates.push(cwd.join("resources").join("bin").join("bass").join(dll_name));
        candidates.push(cwd.join("..").join("resources").join("bin").join("bass").join(dll_name));
    }
    for cand in &candidates {
        if cand.is_file() {
            return cand.clone();
        }
    }
    candidates.into_iter().next().unwrap_or_else(|| PathBuf::from(dll_name))
}

#[allow(non_snake_case)]
pub struct BassLibraries {
    _bass_lib: Library,
    _asio_lib: Option<Library>,
    _wasapi_lib: Option<Library>,
    _dsd_lib: Option<Library>,

    pub BASS_Init: unsafe extern "system" fn(c_int, u32, u32, *mut c_void, *mut c_void) -> i32,
    pub BASS_Free: unsafe extern "system" fn() -> i32,
    pub BASS_PluginLoad: unsafe extern "system" fn(*const u16, u32) -> u32,
    pub BASS_StreamCreateFile: unsafe extern "system" fn(i32, *const u16, u64, u64, u32) -> u32,
    pub BASS_StreamCreateFileUser:
        unsafe extern "system" fn(u32, u32, *const BassFileProcs, *mut c_void) -> u32,
    pub BASS_StreamFree: unsafe extern "system" fn(u32) -> i32,
    pub BASS_ChannelIsActive: unsafe extern "system" fn(u32) -> u32,
    pub BASS_ChannelGetPosition: unsafe extern "system" fn(u32, u32) -> u64,
    pub BASS_ChannelSetPosition: unsafe extern "system" fn(u32, u64, u32) -> i32,
    pub BASS_ChannelGetLength: unsafe extern "system" fn(u32, u32) -> u64,
    pub BASS_ChannelBytes2Seconds: unsafe extern "system" fn(u32, u64) -> f64,
    pub BASS_ChannelSeconds2Bytes: unsafe extern "system" fn(u32, f64) -> u64,
    pub BASS_ChannelGetInfo: unsafe extern "system" fn(u32, *mut BassChannelInfo) -> i32,
    pub BASS_ChannelGetAttribute: unsafe extern "system" fn(u32, u32, *mut c_float) -> i32,
    pub BASS_ChannelSetAttribute: unsafe extern "system" fn(u32, u32, c_float) -> i32,
    pub BASS_ErrorGetCode: unsafe extern "system" fn() -> c_int,

    pub BASS_DSD_StreamCreateFile:
        Option<unsafe extern "system" fn(i32, *const u16, u64, u64, u32, u32) -> u32>,

    pub BASS_ASIO_GetDeviceInfo: Option<unsafe extern "system" fn(u32, *mut BassAsioDeviceInfo) -> i32>,
    pub BASS_ASIO_Init: Option<unsafe extern "system" fn(c_int, u32) -> i32>,
    pub BASS_ASIO_Free: Option<unsafe extern "system" fn() -> i32>,
    pub BASS_ASIO_SetRate: Option<unsafe extern "system" fn(f64) -> i32>,
    pub BASS_ASIO_Start: Option<unsafe extern "system" fn(u32, u32) -> i32>,
    pub BASS_ASIO_Stop: Option<unsafe extern "system" fn() -> i32>,
    pub BASS_ASIO_SetDSD: Option<unsafe extern "system" fn(i32) -> i32>,
    pub BASS_ASIO_ChannelReset: Option<unsafe extern "system" fn(i32, c_int, u32) -> i32>,
    pub BASS_ASIO_ChannelEnableBASS: Option<unsafe extern "system" fn(i32, u32, u32, i32) -> i32>,
    pub BASS_ASIO_ChannelEnableMirror: Option<unsafe extern "system" fn(u32, i32, u32) -> i32>,
    pub BASS_ASIO_ChannelPause: Option<unsafe extern "system" fn(i32, u32) -> i32>,
    pub BASS_ASIO_ChannelSetVolume: Option<unsafe extern "system" fn(i32, c_int, c_float) -> i32>,
    pub BASS_ASIO_ErrorGetCode: Option<unsafe extern "system" fn() -> u32>,

    pub BASS_WASAPI_GetDeviceInfo:
        Option<unsafe extern "system" fn(u32, *mut BassWasapiDeviceInfo) -> i32>,
    pub BASS_WASAPI_GetInfo: Option<unsafe extern "system" fn(*mut BassWasapiInfo) -> i32>,
    pub BASS_WASAPI_Init:
        Option<unsafe extern "system" fn(c_int, u32, u32, u32, c_float, c_float, isize, usize) -> i32>,
    pub BASS_WASAPI_Free: Option<unsafe extern "system" fn() -> i32>,
    pub BASS_WASAPI_Start: Option<unsafe extern "system" fn() -> i32>,
    pub BASS_WASAPI_Stop: Option<unsafe extern "system" fn(i32) -> i32>,
    pub BASS_WASAPI_SetVolume: Option<unsafe extern "system" fn(u32, c_float) -> i32>,
}

unsafe impl Send for BassLibraries {}
unsafe impl Sync for BassLibraries {}

macro_rules! load_sym {
    ($lib:expr, $name:literal, $ty:ty) => {{
        let sym: Symbol<'_, $ty> = $lib
            .get($name)
            .map_err(|e| format!("Missing symbol {}: {e}", String::from_utf8_lossy($name)))?;
        *sym
    }};
}

macro_rules! load_opt {
    ($lib:expr, $name:literal, $ty:ty) => {
        $lib.get::<$ty>($name).ok().map(|s| *s)
    };
}

impl BassLibraries {
    pub fn load(paths: &AppPaths) -> Result<Self, String> {
        let bass_path = get_bass_dll_path(paths, "bass.dll");
        if !bass_path.is_file() {
            return Err(format!("BASS DLL not found at {}", bass_path.display()));
        }

        unsafe {
            let bass_lib = Library::new(&bass_path)
                .map_err(|e| format!("Failed loading bass.dll: {e}"))?;

            let asio_path = get_bass_dll_path(paths, "bassasio.dll");
            let asio_lib = if asio_path.is_file() {
                Library::new(&asio_path).ok()
            } else {
                None
            };

            let wasapi_path = get_bass_dll_path(paths, "basswasapi.dll");
            let wasapi_lib = if wasapi_path.is_file() {
                Library::new(&wasapi_path).ok()
            } else {
                None
            };

            let dsd_path = get_bass_dll_path(paths, "bassdsd.dll");
            let dsd_lib = if dsd_path.is_file() {
                Library::new(&dsd_path).ok()
            } else {
                None
            };

            let bass_init = load_sym!(bass_lib, b"BASS_Init\0", unsafe extern "system" fn(c_int, u32, u32, *mut c_void, *mut c_void) -> i32);
            let bass_free = load_sym!(bass_lib, b"BASS_Free\0", unsafe extern "system" fn() -> i32);
            let bass_plugin_load = load_sym!(bass_lib, b"BASS_PluginLoad\0", unsafe extern "system" fn(*const u16, u32) -> u32);
            let bass_stream_create_file = load_sym!(bass_lib, b"BASS_StreamCreateFile\0", unsafe extern "system" fn(i32, *const u16, u64, u64, u32) -> u32);
            let bass_stream_create_file_user = load_sym!(bass_lib, b"BASS_StreamCreateFileUser\0", unsafe extern "system" fn(u32, u32, *const BassFileProcs, *mut c_void) -> u32);
            let bass_stream_free = load_sym!(bass_lib, b"BASS_StreamFree\0", unsafe extern "system" fn(u32) -> i32);
            let bass_channel_is_active = load_sym!(bass_lib, b"BASS_ChannelIsActive\0", unsafe extern "system" fn(u32) -> u32);
            let bass_channel_get_pos = load_sym!(bass_lib, b"BASS_ChannelGetPosition\0", unsafe extern "system" fn(u32, u32) -> u64);
            let bass_channel_set_pos = load_sym!(bass_lib, b"BASS_ChannelSetPosition\0", unsafe extern "system" fn(u32, u64, u32) -> i32);
            let bass_channel_get_len = load_sym!(bass_lib, b"BASS_ChannelGetLength\0", unsafe extern "system" fn(u32, u32) -> u64);
            let bass_channel_b2s = load_sym!(bass_lib, b"BASS_ChannelBytes2Seconds\0", unsafe extern "system" fn(u32, u64) -> f64);
            let bass_channel_s2b = load_sym!(bass_lib, b"BASS_ChannelSeconds2Bytes\0", unsafe extern "system" fn(u32, f64) -> u64);
            let bass_channel_get_info = load_sym!(bass_lib, b"BASS_ChannelGetInfo\0", unsafe extern "system" fn(u32, *mut BassChannelInfo) -> i32);
            let bass_channel_get_attr = load_sym!(bass_lib, b"BASS_ChannelGetAttribute\0", unsafe extern "system" fn(u32, u32, *mut c_float) -> i32);
            let bass_channel_set_attr = load_sym!(bass_lib, b"BASS_ChannelSetAttribute\0", unsafe extern "system" fn(u32, u32, c_float) -> i32);
            let bass_error_get_code = load_sym!(bass_lib, b"BASS_ErrorGetCode\0", unsafe extern "system" fn() -> c_int);

            // Init BASS No-Sound device 0 for decoding
            bass_init(0, 48000, 0, std::ptr::null_mut(), std::ptr::null_mut());

            for addon in ["bassdsd.dll", "bassflac.dll", "bassopus.dll", "bassalac.dll"] {
                let p = get_bass_dll_path(paths, addon);
                if p.is_file() {
                    let wide = to_wide_null(&p.to_string_lossy());
                    bass_plugin_load(wide.as_ptr(), BASS_UNICODE);
                }
            }

            let bass_dsd_stream_create_file = dsd_lib.as_ref().and_then(|l| {
                load_opt!(l, b"BASS_DSD_StreamCreateFile\0", unsafe extern "system" fn(i32, *const u16, u64, u64, u32, u32) -> u32)
            });

            let libs = Self {
                _bass_lib: bass_lib,
                BASS_Init: bass_init,
                BASS_Free: bass_free,
                BASS_PluginLoad: bass_plugin_load,
                BASS_StreamCreateFile: bass_stream_create_file,
                BASS_StreamCreateFileUser: bass_stream_create_file_user,
                BASS_StreamFree: bass_stream_free,
                BASS_ChannelIsActive: bass_channel_is_active,
                BASS_ChannelGetPosition: bass_channel_get_pos,
                BASS_ChannelSetPosition: bass_channel_set_pos,
                BASS_ChannelGetLength: bass_channel_get_len,
                BASS_ChannelBytes2Seconds: bass_channel_b2s,
                BASS_ChannelSeconds2Bytes: bass_channel_s2b,
                BASS_ChannelGetInfo: bass_channel_get_info,
                BASS_ChannelGetAttribute: bass_channel_get_attr,
                BASS_ChannelSetAttribute: bass_channel_set_attr,
                BASS_ErrorGetCode: bass_error_get_code,
                BASS_DSD_StreamCreateFile: bass_dsd_stream_create_file,

                BASS_ASIO_GetDeviceInfo: asio_lib.as_ref().and_then(|l| load_opt!(l, b"BASS_ASIO_GetDeviceInfo\0", unsafe extern "system" fn(u32, *mut BassAsioDeviceInfo) -> i32)),
                BASS_ASIO_Init: asio_lib.as_ref().and_then(|l| load_opt!(l, b"BASS_ASIO_Init\0", unsafe extern "system" fn(c_int, u32) -> i32)),
                BASS_ASIO_Free: asio_lib.as_ref().and_then(|l| load_opt!(l, b"BASS_ASIO_Free\0", unsafe extern "system" fn() -> i32)),
                BASS_ASIO_SetRate: asio_lib.as_ref().and_then(|l| load_opt!(l, b"BASS_ASIO_SetRate\0", unsafe extern "system" fn(f64) -> i32)),
                BASS_ASIO_Start: asio_lib.as_ref().and_then(|l| load_opt!(l, b"BASS_ASIO_Start\0", unsafe extern "system" fn(u32, u32) -> i32)),
                BASS_ASIO_Stop: asio_lib.as_ref().and_then(|l| load_opt!(l, b"BASS_ASIO_Stop\0", unsafe extern "system" fn() -> i32)),
                BASS_ASIO_SetDSD: asio_lib.as_ref().and_then(|l| load_opt!(l, b"BASS_ASIO_SetDSD\0", unsafe extern "system" fn(i32) -> i32)),
                BASS_ASIO_ChannelReset: asio_lib.as_ref().and_then(|l| load_opt!(l, b"BASS_ASIO_ChannelReset\0", unsafe extern "system" fn(i32, c_int, u32) -> i32)),
                BASS_ASIO_ChannelEnableBASS: asio_lib.as_ref().and_then(|l| load_opt!(l, b"BASS_ASIO_ChannelEnableBASS\0", unsafe extern "system" fn(i32, u32, u32, i32) -> i32)),
                BASS_ASIO_ChannelEnableMirror: asio_lib.as_ref().and_then(|l| load_opt!(l, b"BASS_ASIO_ChannelEnableMirror\0", unsafe extern "system" fn(u32, i32, u32) -> i32)),
                BASS_ASIO_ChannelPause: asio_lib.as_ref().and_then(|l| load_opt!(l, b"BASS_ASIO_ChannelPause\0", unsafe extern "system" fn(i32, u32) -> i32)),
                BASS_ASIO_ChannelSetVolume: asio_lib.as_ref().and_then(|l| load_opt!(l, b"BASS_ASIO_ChannelSetVolume\0", unsafe extern "system" fn(i32, c_int, c_float) -> i32)),
                BASS_ASIO_ErrorGetCode: asio_lib.as_ref().and_then(|l| load_opt!(l, b"BASS_ASIO_ErrorGetCode\0", unsafe extern "system" fn() -> u32)),

                BASS_WASAPI_GetDeviceInfo: wasapi_lib.as_ref().and_then(|l| load_opt!(l, b"BASS_WASAPI_GetDeviceInfo\0", unsafe extern "system" fn(u32, *mut BassWasapiDeviceInfo) -> i32)),
                BASS_WASAPI_GetInfo: wasapi_lib.as_ref().and_then(|l| load_opt!(l, b"BASS_WASAPI_GetInfo\0", unsafe extern "system" fn(*mut BassWasapiInfo) -> i32)),
                BASS_WASAPI_Init: wasapi_lib.as_ref().and_then(|l| load_opt!(l, b"BASS_WASAPI_Init\0", unsafe extern "system" fn(c_int, u32, u32, u32, c_float, c_float, isize, usize) -> i32)),
                BASS_WASAPI_Free: wasapi_lib.as_ref().and_then(|l| load_opt!(l, b"BASS_WASAPI_Free\0", unsafe extern "system" fn() -> i32)),
                BASS_WASAPI_Start: wasapi_lib.as_ref().and_then(|l| load_opt!(l, b"BASS_WASAPI_Start\0", unsafe extern "system" fn() -> i32)),
                BASS_WASAPI_Stop: wasapi_lib.as_ref().and_then(|l| load_opt!(l, b"BASS_WASAPI_Stop\0", unsafe extern "system" fn(i32) -> i32)),
                BASS_WASAPI_SetVolume: wasapi_lib.as_ref().and_then(|l| load_opt!(l, b"BASS_WASAPI_SetVolume\0", unsafe extern "system" fn(u32, c_float) -> i32)),

                _asio_lib: asio_lib,
                _wasapi_lib: wasapi_lib,
                _dsd_lib: dsd_lib,
            };
            Ok(libs)
        }
    }

    pub fn has_asio(&self) -> bool {
        self._asio_lib.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::size_of;

    #[test]
    fn test_bass_ffi_struct_layouts_x64() {
        if cfg!(target_pointer_width = "64") {
            assert_eq!(size_of::<BassChannelInfo>(), 40);
            assert_eq!(size_of::<BassFileProcs>(), 32);
            assert_eq!(size_of::<BassAsioDeviceInfo>(), 16);
            assert_eq!(size_of::<BassWasapiDeviceInfo>(), 40);
            assert_eq!(size_of::<BassWasapiInfo>(), 32);
        }
    }
}
