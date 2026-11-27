use crate::security::normalize_local_path;
use fast_image_resize as fr;
use image::codecs::jpeg::JpegEncoder;
use image::{GenericImageView, ImageEncoder};
use lru::LruCache;
use parking_lot::Mutex;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

#[derive(Clone)]
pub struct FolderCoverEntry {
    pub buffer: Vec<u8>,
    pub mime: String,
}

#[derive(Clone)]
pub struct StreamUrlEntry {
    pub url: String,
    pub expires_at: Instant,
}

pub struct CoverCacheState {
    pub small_cache: Mutex<LruCache<String, Vec<u8>>>,
    pub large_cache: Mutex<LruCache<String, Vec<u8>>>,
    pub folder_cache: Mutex<LruCache<String, FolderCoverEntry>>,
    pub fast_key_map: Mutex<LruCache<String, String>>,
    pub stream_url_cache: Mutex<LruCache<String, StreamUrlEntry>>,
    pub extraction_sem: Arc<Semaphore>,
}

impl Default for CoverCacheState {
    fn default() -> Self {
        Self::new()
    }
}

impl CoverCacheState {
    pub fn new() -> Self {
        Self {
            small_cache: Mutex::new(LruCache::new(NonZeroUsize::new(150).unwrap())),
            large_cache: Mutex::new(LruCache::new(NonZeroUsize::new(40).unwrap())),
            folder_cache: Mutex::new(LruCache::new(NonZeroUsize::new(40).unwrap())),
            fast_key_map: Mutex::new(LruCache::new(NonZeroUsize::new(200).unwrap())),
            stream_url_cache: Mutex::new(LruCache::new(NonZeroUsize::new(200).unwrap())),
            extraction_sem: Arc::new(Semaphore::new(3)),
        }
    }

    pub fn clear_covers(&self) {
        self.small_cache.lock().clear();
        self.large_cache.lock().clear();
        self.folder_cache.lock().clear();
        self.fast_key_map.lock().clear();
    }

    pub fn clear_stream_urls(&self) {
        self.stream_url_cache.lock().clear();
    }

    pub fn get_cover(&self, key: &str) -> Option<Vec<u8>> {
        if let Some(v) = self.small_cache.lock().get(key).cloned() {
            return Some(v);
        }
        self.large_cache.lock().get(key).cloned()
    }

    pub fn get_fast_cover(&self, fast_key: &str) -> Option<Vec<u8>> {
        let mapped = self.fast_key_map.lock().get(fast_key).cloned()?;
        self.get_cover(&mapped)
    }

    pub fn put_cover(&self, key: String, buf: Vec<u8>, target_size: u32, fast_key: Option<String>) {
        if let Some(fk) = fast_key {
            self.fast_key_map.lock().put(fk, key.clone());
        }
        if target_size > 0 && target_size <= 128 {
            self.small_cache.lock().put(key, buf);
        } else {
            self.large_cache.lock().put(key, buf);
        }
    }

    pub fn invalidate_path(&self, file_path: &str) {
        let norm = normalize_local_path(file_path);
        if norm.is_empty() {
            return;
        }
        let prefix = format!("{norm}_size_");
        {
            let mut fk = self.fast_key_map.lock();
            let keys: Vec<String> = fk
                .iter()
                .filter(|(k, _)| k.starts_with(&prefix) || *k == &norm)
                .map(|(k, _)| k.clone())
                .collect();
            for k in keys {
                fk.pop(&k);
            }
        }
        for cache in [&self.small_cache, &self.large_cache] {
            let mut guard = cache.lock();
            let keys: Vec<String> = guard
                .iter()
                .filter(|(k, _)| k.contains(&norm))
                .map(|(k, _)| k.clone())
                .collect();
            for k in keys {
                guard.pop(&k);
            }
        }
    }

    pub fn set_stream_url(&self, id: String, url: String, ttl_secs: u64) {
        let now = Instant::now();
        let mut cache = self.stream_url_cache.lock();
        let expired: Vec<String> = cache
            .iter()
            .filter(|(_, v)| v.expires_at <= now)
            .map(|(k, _)| k.clone())
            .collect();
        for k in expired {
            cache.pop(&k);
        }
        cache.put(
            id,
            StreamUrlEntry {
                url,
                expires_at: now + Duration::from_secs(ttl_secs),
            },
        );
    }

    pub fn get_stream_url(&self, id: &str) -> Option<String> {
        let mut cache = self.stream_url_cache.lock();
        if let Some(entry) = cache.get(id) {
            if entry.expires_at > Instant::now() {
                return Some(entry.url.clone());
            }
            cache.pop(id);
        }
        None
    }

    pub fn counts(&self) -> (usize, usize, usize, usize) {
        (
            self.small_cache.lock().len(),
            self.large_cache.lock().len(),
            self.folder_cache.lock().len(),
            self.stream_url_cache.lock().len(),
        )
    }
}

/// Resize an already-decoded `DynamicImage` to max dimension `target_size` using SIMD (`fast_image_resize`),
/// encoding output as JPEG (`quality` 1..=100). Returns `None` if image doesn't need resize or fails.
pub fn resize_dynamic_image_to_jpeg(
    img: &image::DynamicImage,
    target_size: u32,
    quality: u8,
) -> Option<Vec<u8>> {
    if target_size == 0 {
        return None;
    }
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return None;
    }
    if w <= target_size && h <= target_size {
        return None;
    }

    let (new_w, new_h) = if w >= h {
        (target_size, ((h as f64 / w as f64) * target_size as f64).round().max(1.0) as u32)
    } else {
        (((w as f64 / h as f64) * target_size as f64).round().max(1.0) as u32, target_size)
    };

    let rgba = img.to_rgba8();
    let src_image = fr::images::Image::from_vec_u8(w, h, rgba.into_raw(), fr::PixelType::U8x4).ok()?;
    let mut dst_image = fr::images::Image::new(new_w, new_h, fr::PixelType::U8x4);
    let mut resizer = fr::Resizer::new();
    let opts = fr::ResizeOptions::new()
        .resize_alg(fr::ResizeAlg::Convolution(fr::FilterType::Lanczos3));
    resizer.resize(&src_image, &mut dst_image, &opts).ok()?;

    // Flatten alpha onto black background before JPEG encoding
    let rgba_buf = dst_image.into_vec();
    let mut rgb_buf = Vec::with_capacity((new_w * new_h * 3) as usize);
    for px in rgba_buf.as_chunks::<4>().0 {
        rgb_buf.push(px[0]);
        rgb_buf.push(px[1]);
        rgb_buf.push(px[2]);
    }

    let mut out = Vec::new();
    let encoder = JpegEncoder::new_with_quality(&mut out, quality);
    encoder
        .write_image(&rgb_buf, new_w, new_h, image::ExtendedColorType::Rgb8)
        .ok()?;
    Some(out)
}

/// Resize image bytes in RAM to max dimension `target_size` using SIMD (`fast_image_resize`),
/// encoding output as JPEG (`quality` 1..=100). Returns `None` if image doesn't need resize or decode fails.
pub fn resize_image_to_jpeg(raw_bytes: &[u8], target_size: u32, quality: u8) -> Option<Vec<u8>> {
    if target_size == 0 {
        return None;
    }
    let img = image::load_from_memory(raw_bytes).ok()?;
    resize_dynamic_image_to_jpeg(&img, target_size, quality)
}
