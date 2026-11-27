use crate::audio::bass_ffi::{BassFileProcs, BassLibraries};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::ffi::c_void;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

struct BinStreamContext {
    file: File,
    cur_pos: u64,
    header: [u8; 44],
    total_len: u64,
}

static NEXT_BIN_ID: AtomicUsize = AtomicUsize::new(1);
static BIN_CONTEXTS: Mutex<Option<HashMap<usize, Box<BinStreamContext>>>> = Mutex::new(None);

fn with_contexts<R>(f: impl FnOnce(&mut HashMap<usize, Box<BinStreamContext>>) -> R) -> R {
    let mut guard = BIN_CONTEXTS.lock();
    let map = guard.get_or_insert_with(HashMap::new);
    f(map)
}

pub static BIN_FILE_PROCS: BassFileProcs = BassFileProcs {
    close: bin_close,
    length: bin_len,
    read: bin_read,
    seek: bin_seek,
};

unsafe extern "system" fn bin_close(user: *mut c_void) {
    let id = user as usize;
    with_contexts(|m| {
        m.remove(&id);
    });
}

unsafe extern "system" fn bin_len(user: *mut c_void) -> u64 {
    let id = user as usize;
    with_contexts(|m| m.get(&id).map(|c| c.total_len).unwrap_or(0))
}

unsafe extern "system" fn bin_read(buffer: *mut c_void, length: u32, user: *mut c_void) -> u32 {
    if buffer.is_null() || length == 0 {
        return 0;
    }
    let id = user as usize;
    with_contexts(|m| {
        let Some(ctx) = m.get_mut(&id) else {
            return 0;
        };
        if ctx.cur_pos >= ctx.total_len {
            return 0;
        }
        let to_read = (length as u64).min(ctx.total_len - ctx.cur_pos) as usize;
        if to_read == 0 {
            return 0;
        }
        let out = std::slice::from_raw_parts_mut(buffer as *mut u8, to_read);
        let mut written = 0usize;
        if ctx.cur_pos < 44 {
            let avail = (44 - ctx.cur_pos) as usize;
            let hdr_copy = to_read.min(avail);
            let h_start = ctx.cur_pos as usize;
            out[..hdr_copy].copy_from_slice(&ctx.header[h_start..h_start + hdr_copy]);
            written += hdr_copy;
            ctx.cur_pos += hdr_copy as u64;
        }
        if written < to_read {
            let file_off = ctx.cur_pos - 44;
            if ctx.file.seek(SeekFrom::Start(file_off)).is_ok() {
                if let Ok(n) = ctx.file.read(&mut out[written..]) {
                    written += n;
                    ctx.cur_pos += n as u64;
                }
            }
        }
        written as u32
    })
}

unsafe extern "system" fn bin_seek(offset: u64, user: *mut c_void) -> i32 {
    let id = user as usize;
    with_contexts(|m| {
        let Some(ctx) = m.get_mut(&id) else {
            return 0;
        };
        if offset > ctx.total_len {
            return 0;
        }
        ctx.cur_pos = offset;
        1
    })
}

fn create_wav_header_44(data_size: u64) -> [u8; 44] {
    let clamped_data = data_size.min(u32::MAX as u64) as u32;
    let clamped_riff = data_size.saturating_add(36).min(u32::MAX as u64) as u32;
    let mut h = [0u8; 44];
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&clamped_riff.to_le_bytes());
    h[8..12].copy_from_slice(b"WAVE");
    h[12..16].copy_from_slice(b"fmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&1u16.to_le_bytes());
    h[22..24].copy_from_slice(&2u16.to_le_bytes());
    h[24..28].copy_from_slice(&44100u32.to_le_bytes());
    h[28..32].copy_from_slice(&176400u32.to_le_bytes());
    h[32..34].copy_from_slice(&4u16.to_le_bytes());
    h[34..36].copy_from_slice(&16u16.to_le_bytes());
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&clamped_data.to_le_bytes());
    h
}

pub fn create_bin_stream(libs: &BassLibraries, file_path: &Path, flags: u32) -> u32 {
    let Ok(file) = File::open(file_path) else {
        return 0;
    };
    let Ok(meta) = file.metadata() else {
        return 0;
    };
    let file_size = meta.len();
    let header = create_wav_header_44(file_size);
    let id = NEXT_BIN_ID.fetch_add(1, Ordering::SeqCst);
    let ctx = Box::new(BinStreamContext {
        file,
        cur_pos: 0,
        header,
        total_len: file_size.saturating_add(44),
    });
    with_contexts(|m| {
        m.insert(id, ctx);
    });
    let chan = unsafe { (libs.BASS_StreamCreateFileUser)(0, flags, &BIN_FILE_PROCS, id as *mut c_void) };
    if chan == 0 {
        with_contexts(|m| {
            m.remove(&id);
        });
    }
    chan
}
