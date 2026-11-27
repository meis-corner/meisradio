use crate::library::fast_parser::{fast_extract_cover, find_folder_cover_image};
use crate::online::soundcloud::resolve_sc_stream_url;
use crate::security::{is_blocked_ssrf_host, normalize_local_path, SUPPORTED_AUDIO_EXTS};
use crate::server::cover_service::{resize_image_to_jpeg, FolderCoverEntry};
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use md5::{Digest, Md5};
use serde::Deserialize;
use serde_json::{json, Value};
use std::io::SeekFrom;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::fs::{self, File};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::process::Command;
use tokio_util::io::ReaderStream;
use url::Url;

const PREFERRED_PORT: u16 = 49876;

pub async fn start_stream_server(state: Arc<AppState>) -> u16 {
    let app = Router::new()
        .route("/local-audio", get(handle_local_audio))
        .route("/local-file", get(handle_local_file))
        .route("/cover", get(handle_cover))
        .route("/image", get(handle_image_proxy))
        .route("/play", get(handle_play_stream))
        .layer(axum::middleware::from_fn(cors_middleware))
        .with_state(state.clone());

    let listener = match tokio::net::TcpListener::bind(("127.0.0.1", PREFERRED_PORT)).await {
        Ok(l) => l,
        Err(_) => tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .expect("Failed to bind local stream server"),
    };

    let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
    state.stream_port.store(port, Ordering::SeqCst);
    println!("[StreamServer] Listening on http://127.0.0.1:{port}");

    tauri::async_runtime::spawn(async move {
        if let Err(err) = axum::serve(listener, app).await {
            eprintln!("[StreamServer] Server stopped: {err}");
        }
    });

    port
}

async fn cors_middleware(
    req: axum::http::Request<Body>,
    next: axum::middleware::Next,
) -> Response {
    let origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string());

    let is_options = req.method() == Method::OPTIONS;
    let mut res = if is_options {
        Response::builder()
            .status(StatusCode::NO_CONTENT)
            .body(Body::empty())
            .unwrap()
    } else {
        next.run(req).await
    };

    let hdrs = res.headers_mut();
    hdrs.insert(header::VARY, HeaderValue::from_static("Origin"));
    if let Some(orig) = origin {
        let low = orig.to_lowercase();
        let trusted = low.starts_with("http://localhost")
            || low.starts_with("http://127.0.0.1")
            || low.starts_with("http://tauri.localhost")
            || low.starts_with("https://tauri.localhost");
        if trusted {
            if let Ok(val) = HeaderValue::from_str(&orig) {
                hdrs.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, val);
                hdrs.insert(
                    header::ACCESS_CONTROL_ALLOW_METHODS,
                    HeaderValue::from_static("GET, HEAD, OPTIONS"),
                );
                hdrs.insert(
                    header::ACCESS_CONTROL_ALLOW_HEADERS,
                    HeaderValue::from_static("Range, Content-Type, Accept, Origin"),
                );
                hdrs.insert(
                    header::ACCESS_CONTROL_EXPOSE_HEADERS,
                    HeaderValue::from_static(
                        "Content-Range, Accept-Ranges, Content-Length, Content-Type",
                    ),
                );
            }
        }
    }
    res
}

fn md5_hex(s: &str) -> String {
    let mut hasher = Md5::new();
    hasher.update(s.as_bytes());
    format!("{:x}", hasher.finalize())
}

fn mime_for_image_ext(ext: &str) -> &'static str {
    match ext {
        ".jpg" | ".jpeg" | ".jfif" => "image/jpeg",
        ".png" => "image/png",
        ".webp" => "image/webp",
        ".gif" => "image/gif",
        ".bmp" => "image/bmp",
        ".svg" => "image/svg+xml",
        ".avif" => "image/avif",
        _ => "application/octet-stream",
    }
}

fn mime_for_audio_ext(ext: &str) -> &'static str {
    match ext {
        ".mp3" => "audio/mpeg",
        ".flac" => "audio/flac",
        ".wav" | ".bin" => "audio/wav",
        ".ape" => "audio/ape",
        ".m4a" => "audio/mp4",
        ".aac" => "audio/aac",
        ".ogg" => "audio/ogg",
        ".opus" => "audio/opus",
        ".alac" => "audio/alac",
        ".aiff" => "audio/aiff",
        ".wma" => "audio/x-ms-wma",
        ".dsf" => "audio/dsf",
        ".dff" => "audio/x-dff",
        ".dsd" => "audio/dsd",
        _ => "application/octet-stream",
    }
}

fn build_wav_header_44(pcm_bytes: u64) -> [u8; 44] {
    let clamped_data = pcm_bytes.min(u32::MAX as u64) as u32;
    let clamped_riff = pcm_bytes.saturating_add(36).min(u32::MAX as u64) as u32;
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

#[derive(Deserialize)]
struct PathQuery {
    path: Option<String>,
}

// ==========================================
// ROUTE 1: /local-audio
// ==========================================
async fn handle_local_audio(
    State(state): State<Arc<AppState>>,
    Query(q): Query<PathQuery>,
    headers: HeaderMap,
    method: Method,
) -> Response {
    let Some(raw) = q.path.filter(|s| !s.is_empty()) else {
        return (StatusCode::BAD_REQUEST, "Missing path").into_response();
    };
    let target = normalize_local_path(&raw);
    let cfg = state.config.get_config();
    if !state.security.is_allowed_local_path(&target, false, &cfg) {
        eprintln!("[StreamServer] /local-audio 403 denied: {target}");
        return (StatusCode::FORBIDDEN, "Access Denied").into_response();
    }

    let Ok(meta) = fs::metadata(&target).await else {
        eprintln!("[StreamServer] /local-audio 404 missing: {target}");
        return (StatusCode::NOT_FOUND, "File not found").into_response();
    };

    let file_size = meta.len();
    let ext = Path::new(&target)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{}", s.to_lowercase()))
        .unwrap_or_default();
    let is_bin = ext == ".bin";
    let effective_size = if is_bin { file_size + 44 } else { file_size };
    let content_type = mime_for_audio_ext(&ext);

    if method == Method::HEAD {
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_LENGTH, effective_size)
            .header(header::CONTENT_TYPE, content_type)
            .header(header::ACCEPT_RANGES, "bytes")
            .body(Body::empty())
            .unwrap();
    }

    let range_hdr = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    if let Some(range_str) = range_hdr {
        let stripped = range_str.trim_start_matches("bytes=");
        let mut parts = stripped.splitn(2, '-');
        let start = parts.next().and_then(|s| s.parse::<u64>().ok());
        let end_opt = parts
            .next()
            .and_then(|s| if s.is_empty() { None } else { s.parse::<u64>().ok() });

        let Some(start) = start else {
            return Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{effective_size}"))
                .body(Body::empty())
                .unwrap();
        };
        let end = end_opt.unwrap_or(effective_size.saturating_sub(1));
        if start >= effective_size || end >= effective_size || start > end {
            return Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{effective_size}"))
                .body(Body::empty())
                .unwrap();
        }

        let chunk_len = end - start + 1;
        let Ok(mut file) = File::open(&target).await else {
            return (StatusCode::INTERNAL_SERVER_ERROR, "Read error").into_response();
        };

        if is_bin {
            let wav_hdr = build_wav_header_44(file_size);
            if start < 44 {
                let hdr_end = (end + 1).min(44) as usize;
                let hdr_slice = wav_hdr[start as usize..hdr_end].to_vec();
                if end < 44 {
                    return Response::builder()
                        .status(StatusCode::PARTIAL_CONTENT)
                        .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{effective_size}"))
                        .header(header::ACCEPT_RANGES, "bytes")
                        .header(header::CONTENT_LENGTH, chunk_len)
                        .header(header::CONTENT_TYPE, content_type)
                        .header(header::CACHE_CONTROL, "no-cache")
                        .body(Body::from(hdr_slice))
                        .unwrap();
                }
                let data_take = end - 44 + 1;
                let reader = AsyncReadExt::chain(std::io::Cursor::new(hdr_slice), file.take(data_take));
                return Response::builder()
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{effective_size}"))
                    .header(header::ACCEPT_RANGES, "bytes")
                    .header(header::CONTENT_LENGTH, chunk_len)
                    .header(header::CONTENT_TYPE, content_type)
                    .header(header::CACHE_CONTROL, "no-cache")
                    .body(Body::from_stream(ReaderStream::new(reader)))
                    .unwrap();
            } else {
                let _ = file.seek(SeekFrom::Start(start - 44)).await;
                return Response::builder()
                    .status(StatusCode::PARTIAL_CONTENT)
                    .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{effective_size}"))
                    .header(header::ACCEPT_RANGES, "bytes")
                    .header(header::CONTENT_LENGTH, chunk_len)
                    .header(header::CONTENT_TYPE, content_type)
                    .header(header::CACHE_CONTROL, "no-cache")
                    .body(Body::from_stream(ReaderStream::new(file.take(chunk_len))))
                    .unwrap();
            }
        }

        let _ = file.seek(SeekFrom::Start(start)).await;
        return Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{effective_size}"))
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::CONTENT_LENGTH, chunk_len)
            .header(header::CONTENT_TYPE, content_type)
            .header(header::CACHE_CONTROL, "no-cache")
            .body(Body::from_stream(ReaderStream::new(file.take(chunk_len))))
            .unwrap();
    }

    let Ok(file) = File::open(&target).await else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "Read error").into_response();
    };
    let body = if is_bin {
        let wav_hdr = build_wav_header_44(file_size).to_vec();
        Body::from_stream(ReaderStream::new(AsyncReadExt::chain(
            std::io::Cursor::new(wav_hdr),
            file,
        )))
    } else {
        Body::from_stream(ReaderStream::new(file))
    };

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_LENGTH, effective_size)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(body)
        .unwrap()
}

// ==========================================
// ROUTE 2: /local-file
// ==========================================
async fn handle_local_file(
    State(state): State<Arc<AppState>>,
    Query(q): Query<PathQuery>,
) -> Response {
    let Some(raw) = q.path.filter(|s| !s.is_empty()) else {
        return (StatusCode::BAD_REQUEST, "Missing path").into_response();
    };
    let target = normalize_local_path(&raw);
    let cfg = state.config.get_config();
    if !state.security.is_allowed_local_path(&target, true, &cfg) {
        return (StatusCode::FORBIDDEN, "Access Denied").into_response();
    }
    let Ok(meta) = fs::metadata(&target).await else {
        return (StatusCode::NOT_FOUND, "File not found").into_response();
    };
    let Ok(file) = File::open(&target).await else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "Read error").into_response();
    };
    let ext = Path::new(&target)
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{}", s.to_lowercase()))
        .unwrap_or_default();
    let content_type = mime_for_image_ext(&ext);

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_LENGTH, meta.len())
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "public, max-age=86400")
        .body(Body::from_stream(ReaderStream::new(file)))
        .unwrap()
}

// ==========================================
// ROUTE 3: /cover
// ==========================================
#[derive(Deserialize)]
struct CoverQuery {
    path: Option<String>,
    size: Option<u32>,
    t: Option<String>,
}

async fn handle_cover(
    State(state): State<Arc<AppState>>,
    Query(q): Query<CoverQuery>,
) -> Response {
    let Some(raw) = q.path.filter(|s| !s.is_empty()) else {
        return (StatusCode::BAD_REQUEST, "Missing path").into_response();
    };
    let target = normalize_local_path(&raw);
    let target_size = q.size.unwrap_or(0);
    let t_param = q.t.unwrap_or_default();
    let cfg = state.config.get_config();

    if !state.security.is_allowed_local_path(&target, true, &cfg) {
        return (StatusCode::FORBIDDEN, "Access Denied").into_response();
    }

    let fast_key = format!("{target}_size_{target_size}_{t_param}");
    if target_size > 0 {
        if let Some(cached) = state.covers.get_fast_cover(&fast_key) {
            return Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "image/jpeg")
                .header(
                    header::CACHE_CONTROL,
                    if t_param.is_empty() {
                        "public, max-age=604800, immutable"
                    } else {
                        "no-cache"
                    },
                )
                .header(header::CONTENT_LENGTH, cached.len())
                .body(Body::from(cached))
                .unwrap();
        }
    }

    let Ok(meta) = fs::metadata(&target).await else {
        return (StatusCode::NOT_FOUND, "File not found").into_response();
    };
    let is_dir = meta.is_dir();
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);

    let cache_key = format!("{target}_size_{target_size}_{mtime_ms}_{t_param}");
    if target_size > 0 {
        if let Some(cached) = state.covers.get_cover(&cache_key) {
            state
                .covers
                .put_cover(cache_key, cached.clone(), target_size, Some(fast_key));
            return Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "image/jpeg")
                .header(
                    header::CACHE_CONTROL,
                    if t_param.is_empty() { "public, max-age=604800" } else { "no-cache" },
                )
                .header(header::CONTENT_LENGTH, cached.len())
                .body(Body::from(cached))
                .unwrap();
        }
    }

    let mut raw_buf: Option<Vec<u8>> = None;
    let mut mime = "image/jpeg".to_string();

    if is_dir {
        let cached_dir = state.covers.folder_cache.lock().get(&target).cloned();
        if let Some(cached_dir) = cached_dir {
            raw_buf = Some(cached_dir.buffer);
            mime = cached_dir.mime;
        } else {
            let p = Path::new(&target);
            let pl_hash = md5_hex(&format!("playlist_{target}"));
            let upl_hash = md5_hex(&format!("user_pl_{target}"));
            let mut candidates = vec![
                p.join(".thumbnails").join(format!("pl_{pl_hash}.jpg")),
                state.paths.image_cache_dir.join(format!("pl_{pl_hash}.jpg")),
                state.paths.image_cache_dir.join(format!("upl_{upl_hash}.jpg")),
            ];
            if let Some(parent) = p.parent() {
                candidates.insert(1, parent.join(".thumbnails").join(format!("pl_{pl_hash}.jpg")));
            }
            for cand in candidates {
                if let Ok(bytes) = fs::read(&cand).await {
                    raw_buf = Some(bytes);
                    mime = "image/jpeg".into();
                    break;
                }
            }

            if raw_buf.is_none() {
                if let Some(folder_img) = find_folder_cover_image(p) {
                    if let Ok(bytes) = fs::read(&folder_img).await {
                        let ext = folder_img
                            .extension()
                            .and_then(|s| s.to_str())
                            .map(|s| format!(".{}", s.to_lowercase()))
                            .unwrap_or_default();
                        mime = mime_for_image_ext(&ext).into();
                        raw_buf = Some(bytes);
                    }
                }
            }

            if raw_buf.is_none() {
                if let Ok(mut rd) = fs::read_dir(p).await {
                    while let Ok(Some(entry)) = rd.next_entry().await {
                        let ap = entry.path();
                        let ext = ap
                            .extension()
                            .and_then(|s| s.to_str())
                            .map(|s| format!(".{}", s.to_lowercase()))
                            .unwrap_or_default();
                        if SUPPORTED_AUDIO_EXTS.contains(&ext.as_str()) {
                            let _permit = state.covers.extraction_sem.acquire().await.ok();
                            let ap_clone = ap.clone();
                            if let Ok(Some(pic)) =
                                tokio::task::spawn_blocking(move || fast_extract_cover(&ap_clone))
                                    .await
                            {
                                mime = pic.format;
                                raw_buf = Some(pic.data);
                                break;
                            }
                        }
                    }
                }
            }

            if let Some(ref b) = raw_buf {
                let (cached_buf, cached_mime) = match resize_image_to_jpeg(b, 512, 85) {
                    Some(resized) => (resized, "image/jpeg".to_string()),
                    None => (b.clone(), mime.clone()),
                };
                state.covers.folder_cache.lock().put(
                    target.clone(),
                    FolderCoverEntry {
                        buffer: cached_buf,
                        mime: cached_mime,
                    },
                );
            }
        }
    } else {
        let p = Path::new(&target);
        let ext = p
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| format!(".{}", s.to_lowercase()))
            .unwrap_or_default();

        if matches!(
            ext.as_str(),
            ".jpg" | ".jpeg" | ".png" | ".webp" | ".gif" | ".bmp" | ".svg" | ".jfif" | ".avif"
        ) {
            if let Ok(bytes) = fs::read(p).await {
                mime = mime_for_image_ext(&ext).into();
                raw_buf = Some(bytes);
            }
        }

        let track_hash = md5_hex(&target);
        let central_thumb = state.paths.image_cache_dir.join(format!("{track_hash}.jpg"));
        let mut found_thumb: Option<std::path::PathBuf> = None;

        if raw_buf.is_none() {
            if central_thumb.is_file() {
                found_thumb = Some(central_thumb.clone());
            } else if let Some(parent) = p.parent() {
                let local_thumb = parent.join(".thumbnails").join(format!("{track_hash}.jpg"));
                if local_thumb.is_file() {
                    found_thumb = Some(local_thumb);
                }
            }
            if found_thumb.is_none() {
                if let Some(arr) = cfg.get("libraryPaths").and_then(|v| v.as_array()) {
                    for root in arr.iter().filter_map(|v| v.as_str()) {
                        let cand = Path::new(root)
                            .join(".thumbnails")
                            .join(format!("{track_hash}.jpg"));
                        if cand.is_file() {
                            found_thumb = Some(cand);
                            break;
                        }
                    }
                }
            }

            if target_size > 0 && target_size <= 256 {
                if let Some(ref tp) = found_thumb {
                    if let Ok(bytes) = fs::read(tp).await {
                        state.covers.put_cover(
                            cache_key,
                            bytes.clone(),
                            target_size,
                            Some(fast_key),
                        );
                        return Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "image/jpeg")
                            .header(header::CACHE_CONTROL, "public, max-age=604800, immutable")
                            .header(header::CONTENT_LENGTH, bytes.len())
                            .body(Body::from(bytes))
                            .unwrap();
                    }
                }
            }
        }

        if raw_buf.is_none() {
            let p_clone = p.to_path_buf();
            let extracted = {
                let _permit = state.covers.extraction_sem.acquire().await.ok();
                tokio::task::spawn_blocking(move || fast_extract_cover(&p_clone))
                    .await
                    .ok()
                    .flatten()
            };

            if let Some(pic) = extracted {
                mime = pic.format;
                raw_buf = Some(pic.data.clone());
                if !central_thumb.exists() {
                    let ct = central_thumb.clone();
                    let data_clone = pic.data;
                    tokio::task::spawn_blocking(move || {
                        if let Some(thumb_jpg) = resize_image_to_jpeg(&data_clone, 128, 80) {
                            let _ = std::fs::write(ct, thumb_jpg);
                        }
                    });
                }
            }

            if raw_buf.is_none() {
                if let Some(parent) = p.parent() {
                    if let Some(folder_img) = find_folder_cover_image(parent) {
                        if let Ok(bytes) = fs::read(&folder_img).await {
                            let fext = folder_img
                                .extension()
                                .and_then(|s| s.to_str())
                                .map(|s| format!(".{}", s.to_lowercase()))
                                .unwrap_or_default();
                            mime = mime_for_image_ext(&fext).into();
                            raw_buf = Some(bytes);
                        }
                    }
                }
            }

            if raw_buf.is_none() {
                if let Some(tp) = found_thumb {
                    if let Ok(bytes) = fs::read(tp).await {
                        mime = "image/jpeg".into();
                        raw_buf = Some(bytes);
                    }
                }
            }
        }
    }

    let Some(buf) = raw_buf else {
        return (StatusCode::NOT_FOUND, "Cover not found").into_response();
    };

    if target_size > 0 && mime != "image/svg+xml" {
        let buf_for_resize = buf.clone();
        if let Ok(Some(jpeg)) = tokio::task::spawn_blocking(move || {
            resize_image_to_jpeg(&buf_for_resize, target_size, 85)
        })
        .await
        {
            state
                .covers
                .put_cover(cache_key, jpeg.clone(), target_size, Some(fast_key));
            return Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, "image/jpeg")
                .header(header::CACHE_CONTROL, "public, max-age=604800, immutable")
                .header(header::CONTENT_LENGTH, jpeg.len())
                .body(Body::from(jpeg))
                .unwrap();
        }
        if (mime == "image/jpeg" || mime == "image/jpg") && buf.len() <= 2 * 1024 * 1024 {
            state
                .covers
                .put_cover(cache_key, buf.clone(), target_size, Some(fast_key));
        }
    }

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .header(header::CACHE_CONTROL, "public, max-age=86400")
        .header(header::CONTENT_LENGTH, buf.len())
        .body(Body::from(buf))
        .unwrap()
}

// ==========================================
// ROUTE 4: /image (SSRF-guarded remote proxy)
// ==========================================
#[derive(Deserialize)]
struct ImageProxyQuery {
    url: Option<String>,
    id: Option<String>,
}

async fn handle_image_proxy(
    State(state): State<Arc<AppState>>,
    Query(q): Query<ImageProxyQuery>,
) -> Response {
    let Some(target_url) = q.url.filter(|s| !s.is_empty()) else {
        return (StatusCode::BAD_REQUEST, "Missing URL").into_response();
    };
    let Ok(parsed) = Url::parse(&target_url) else {
        return (StatusCode::BAD_REQUEST, "Invalid URL").into_response();
    };
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return (StatusCode::BAD_REQUEST, "Invalid protocol").into_response();
    }
    if is_blocked_ssrf_host(parsed.host_str().unwrap_or("")) {
        return (StatusCode::FORBIDDEN, "Access denied").into_response();
    }

    let safe_id: String = q
        .id
        .map(|id| {
            id.chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .collect()
        })
        .filter(|s: &String| !s.is_empty())
        .unwrap_or_else(|| md5_hex(&target_url));

    let cached_path = state.paths.image_cache_dir.join(format!("{safe_id}.jpg"));
    if let Ok(meta) = fs::metadata(&cached_path).await {
        if meta.len() > 0 {
            if let Ok(file) = File::open(&cached_path).await {
                return Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "image/jpeg")
                    .header(header::CACHE_CONTROL, "public, max-age=31536000")
                    .body(Body::from_stream(ReaderStream::new(file)))
                    .unwrap();
            }
        }
    }

    let Ok(resp) = state.ssrf_safe_client.get(&target_url).send().await else {
        return (StatusCode::INTERNAL_SERVER_ERROR, "Fetch error").into_response();
    };
    if !resp.status().is_success() {
        return (StatusCode::BAD_GATEWAY, "Upstream error").into_response();
    }
    let content_type = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("image/jpeg")
        .to_string();

    let Ok(bytes) = resp.bytes().await else {
        return (StatusCode::BAD_GATEWAY, "Read error").into_response();
    };
    if !bytes.is_empty() {
        let tmp_path = state
            .paths
            .image_cache_dir
            .join(format!("{safe_id}.jpg.tmp.{}", crate::db::sqlite_storage::now_ms()));
        if fs::write(&tmp_path, &bytes).await.is_ok() {
            let _ = fs::rename(&tmp_path, &cached_path).await;
        }
    }

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "public, max-age=31536000")
        .body(Body::from(bytes))
        .unwrap()
}

// ==========================================
// ROUTE 5: /play (YTM / SoundCloud / Drive)
// ==========================================
#[derive(Deserialize)]
struct PlayQuery {
    id: Option<String>,
    platform: Option<String>,
    url: Option<String>,
    seek: Option<f64>,
}

async fn resolve_play_url(
    state: &AppState,
    target_id: &str,
    platform: &str,
    param_url: Option<&str>,
) -> Result<String, String> {
    let cfg = state.config.get_config();
    match platform {
        "drive" => {
            if let Some(u) = param_url.filter(|s| !s.is_empty()) {
                return Ok(u.to_string());
            }
            let file_id = target_id.trim_start_matches("gd-");
            let key = cfg
                .get("googleDriveApiKey")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            Ok(format!(
                "https://www.googleapis.com/drive/v3/files/{file_id}?alt=media&key={key}&acknowledgeAbuse=true"
            ))
        }
        "soundcloud" => {
            let raw_id = target_id.trim_start_matches("sc-");
            let tok = cfg.get("scOAuthToken").and_then(|v| v.as_str());
            let direct = resolve_sc_stream_url(&state.http_client, raw_id, param_url, tok).await?;
            state.covers.set_stream_url(target_id.into(), direct.clone(), 3600);
            Ok(direct)
        }
        _ => {
            let ytdlp_exe = state.paths.ytdlp_path();
            let mut cmd = Command::new(&ytdlp_exe);
            cmd.args([
                "--dump-single-json",
                "-f",
                "bestaudio/best",
                "--no-warnings",
                "--extractor-args",
                "youtube:player-client=android",
            ]);
            if let Some(cookie) = cfg.get("ytCookie").and_then(|v| v.as_str()) {
                if !cookie.is_empty() {
                    cmd.args(["--add-header", &format!("Cookie: {cookie}")]);
                }
            }
            cmd.arg(target_id);
            #[cfg(windows)]
            cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
            let out = cmd.output().await.map_err(|e| e.to_string())?;
            if !out.status.success() {
                return Err(String::from_utf8_lossy(&out.stderr).into_owned());
            }
            let parsed: Value = serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())?;
            let direct = parsed
                .get("url")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "Missing url from yt-dlp".to_string())?
                .to_string();
            state.covers.set_stream_url(target_id.into(), direct.clone(), 3600);
            Ok(direct)
        }
    }
}

async fn handle_play_stream(
    State(state): State<Arc<AppState>>,
    Query(q): Query<PlayQuery>,
    headers: HeaderMap,
) -> Response {
    let Some(target_id) = q.id.filter(|s| !s.is_empty()) else {
        return (StatusCode::BAD_REQUEST, "Missing track id").into_response();
    };
    let platform = q.platform.unwrap_or_else(|| {
        if target_id.starts_with("sc-") {
            "soundcloud".into()
        } else {
            "youtube".into()
        }
    });

    let mut direct_url = if let Some(u) = state.covers.get_stream_url(&target_id) {
        u
    } else {
        match resolve_play_url(&state, &target_id, &platform, q.url.as_deref()).await {
            Ok(u) => u,
            Err(e) => {
                eprintln!("[StreamServer] /play resolve failed: {e}");
                return (StatusCode::INTERNAL_SERVER_ERROR, "Resolve error").into_response();
            }
        }
    };

    if direct_url.contains(".m3u8") || direct_url.contains("/hls/") {
        let ffmpeg_exe = state.paths.ffmpeg_path();
        let mut cmd = Command::new(&ffmpeg_exe);
        cmd.args(["-reconnect", "1", "-reconnect_streamed", "1", "-reconnect_delay_max", "5"]);
        if let Some(seek) = q.seek.filter(|s| s.is_finite() && *s > 0.0) {
            cmd.args(["-ss", &seek.to_string()]);
        }
        cmd.args([
            "-i",
            &direct_url,
            "-f",
            "mp3",
            "-acodec",
            "libmp3lame",
            "-b:a",
            "192k",
            "-vn",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
        #[cfg(windows)]
        cmd.creation_flags(0x08000000);

        let Ok(mut child) = cmd.spawn() else {
            return (StatusCode::INTERNAL_SERVER_ERROR, "ffmpeg spawn error").into_response();
        };
        if let Some(ref job) = state.child_job {
            job.assign_tokio_child(&child);
        }
        let Some(stdout) = child.stdout.take() else {
            return (StatusCode::INTERNAL_SERVER_ERROR, "ffmpeg stdout error").into_response();
        };

        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "audio/mpeg")
            .header(header::ACCEPT_RANGES, "none")
            .header(header::CACHE_CONTROL, "no-cache")
            .body(Body::from_stream(ReaderStream::new(stdout)))
            .unwrap();
    }

    let range_val = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    let send_req = |u: &str| {
        let mut rb = state.http_client.get(u).header("User-Agent", "Mozilla/5.0");
        if let Some(r) = range_val {
            rb = rb.header(header::RANGE, r);
        }
        rb.send()
    };

    let mut upstream = match send_req(&direct_url).await {
        Ok(r) if r.status() == StatusCode::FORBIDDEN => {
            state.covers.stream_url_cache.lock().pop(&target_id);
            if let Ok(fresh) = resolve_play_url(&state, &target_id, &platform, q.url.as_deref()).await
            {
                direct_url = fresh;
                match send_req(&direct_url).await {
                    Ok(r2) => r2,
                    Err(_) => return (StatusCode::BAD_GATEWAY, "Proxy error").into_response(),
                }
            } else {
                return (StatusCode::FORBIDDEN, "Forbidden").into_response();
            }
        }
        Ok(r) => r,
        Err(_) => return (StatusCode::BAD_GATEWAY, "Proxy error").into_response(),
    };

    let status = upstream.status();
    let mut builder = Response::builder().status(status).header(header::CACHE_CONTROL, "no-cache");
    let ct = upstream
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("audio/mpeg");
    builder = builder.header(header::CONTENT_TYPE, ct);
    let ar = upstream
        .headers()
        .get(header::ACCEPT_RANGES)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("bytes");
    builder = builder.header(header::ACCEPT_RANGES, ar);
    if let Some(cl) = upstream.headers().get(header::CONTENT_LENGTH) {
        builder = builder.header(header::CONTENT_LENGTH, cl);
    }
    if let Some(cr) = upstream.headers().get(header::CONTENT_RANGE) {
        builder = builder.header(header::CONTENT_RANGE, cr);
    }

    let _ = &mut upstream;
    builder
        .body(Body::from_stream(upstream.bytes_stream()))
        .unwrap()
}

// ==========================================
// STREAM SERVER TAURI COMMANDS
// ==========================================
#[tauri::command]
pub fn music_get_stream_port(state: tauri::State<'_, Arc<AppState>>) -> u16 {
    state.stream_port.load(Ordering::SeqCst)
}

#[tauri::command]
pub fn music_check_local_audio_file(
    state: tauri::State<'_, Arc<AppState>>,
    file_path: String,
) -> Value {
    let norm = normalize_local_path(&file_path);
    if norm.is_empty() {
        return json!({ "exists": false, "serving": false, "size": 0, "path": norm });
    }
    let p = Path::new(&norm);
    match std::fs::metadata(p) {
        Ok(meta) if meta.is_file() => {
            let cfg = state.config.get_config();
            let serving = state.security.is_allowed_local_path(&norm, false, &cfg);
            json!({ "exists": true, "serving": serving, "size": meta.len(), "path": norm })
        }
        _ => json!({ "exists": false, "serving": false, "size": 0, "path": norm }),
    }
}

#[tauri::command]
pub fn music_get_track_cover(
    state: tauri::State<'_, Arc<AppState>>,
    file_path: String,
) -> Option<String> {
    if file_path.is_empty() || file_path.starts_with("http") {
        return None;
    }
    let norm = normalize_local_path(&file_path);
    let port = state.stream_port.load(Ordering::SeqCst);
    if port > 0 {
        return Some(format!(
            "http://127.0.0.1:{port}/cover?path={}&size=128",
            urlencoding_encode(&norm)
        ));
    }
    None
}

#[tauri::command]
pub fn music_get_original_track_cover(
    state: tauri::State<'_, Arc<AppState>>,
    file_path: String,
    size: Option<u32>,
) -> Option<String> {
    if file_path.is_empty() || file_path.starts_with("http") {
        return None;
    }
    let port = state.stream_port.load(Ordering::SeqCst);
    if port == 0 {
        return None;
    }
    let norm = normalize_local_path(&file_path);
    if !Path::new(&norm).exists() {
        return None;
    }
    let size_q = size
        .filter(|&s| s > 0)
        .map(|s| format!("&size={s}"))
        .unwrap_or_default();
    Some(format!(
        "http://127.0.0.1:{port}/cover?path={}{size_q}",
        urlencoding_encode(&norm)
    ))
}

fn urlencoding_encode(s: &str) -> String {
    percent_encoding::utf8_percent_encode(s, percent_encoding::NON_ALPHANUMERIC).to_string()
}
