use crate::library::fast_parser::{
    fast_extract_cover, parse_fast_audio_metadata, split_artist_names,
};
use crate::library::scanner::{
    build_pre_aggregated_data, normalize_raw_local_path, path_to_file_url,
};
use crate::server::cover_service::resize_image_to_jpeg;
use crate::state::AppState;
use lofty::config::WriteOptions;
use lofty::file::{AudioFile, TaggedFileExt};
use lofty::picture::{MimeType, Picture, PictureType};
use lofty::probe::Probe;
use lofty::tag::{Accessor, ItemKey, Tag, TagType};
use md5::{Digest, Md5};
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tauri::State;

fn hex_md5(input: &str) -> String {
    let mut hasher = Md5::new();
    hasher.update(input.as_bytes());
    format!("{:x}", hasher.finalize())
}

fn system_time_to_ms(t: SystemTime) -> f64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

fn build_id3v23_synchsafe(size: u32) -> [u8; 4] {
    [
        ((size >> 21) & 0x7F) as u8,
        ((size >> 14) & 0x7F) as u8,
        ((size >> 7) & 0x7F) as u8,
        (size & 0x7F) as u8,
    ]
}

fn build_id3_text_frame(id: &[u8; 4], value: &str) -> Vec<u8> {
    let utf8_bytes = value.as_bytes();
    let payload_len = 1 + utf8_bytes.len();
    let mut frame = Vec::with_capacity(10 + payload_len);
    frame.extend_from_slice(id);
    frame.extend_from_slice(&(payload_len as u32).to_be_bytes());
    frame.extend_from_slice(&[0x00, 0x00]); // flags
    frame.push(0x03); // UTF-8 encoding (ID3v2.4 compatible)
    frame.extend_from_slice(utf8_bytes);
    frame
}

fn build_id3_uslt_frame(lyrics: &str) -> Vec<u8> {
    let text_bytes = lyrics.as_bytes();
    let payload_len = 1 + 3 + 1 + text_bytes.len();
    let mut frame = Vec::with_capacity(10 + payload_len);
    frame.extend_from_slice(b"USLT");
    frame.extend_from_slice(&(payload_len as u32).to_be_bytes());
    frame.extend_from_slice(&[0x00, 0x00]);
    frame.push(0x03); // UTF-8
    frame.extend_from_slice(b"eng");
    frame.push(0x00); // empty content descriptor
    frame.extend_from_slice(text_bytes);
    frame
}

fn build_id3_apic_frame(img_bytes: &[u8], mime: &str) -> Vec<u8> {
    let mime_bytes = mime.as_bytes();
    let payload_len = 1 + mime_bytes.len() + 1 + 1 + 1 + img_bytes.len();
    let mut frame = Vec::with_capacity(10 + payload_len);
    frame.extend_from_slice(b"APIC");
    frame.extend_from_slice(&(payload_len as u32).to_be_bytes());
    frame.extend_from_slice(&[0x00, 0x00]);
    frame.push(0x00); // ISO-8859-1 mime
    frame.extend_from_slice(mime_bytes);
    frame.push(0x00); // NUL terminate mime
    frame.push(0x03); // Cover (front)
    frame.push(0x00); // empty description
    frame.extend_from_slice(img_bytes);
    frame
}

fn push_id3_opt_text(body: &mut Vec<u8>, frame_id: &[u8; 4], tags: &Value, key: &str) {
    if let Some(s) = tags.get(key).and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        body.extend_from_slice(&build_id3_text_frame(frame_id, s));
    }
}

fn build_id3v24_tag_bytes(tags: &Value, cover: Option<(&[u8], &str)>) -> Vec<u8> {
    let mut body = Vec::new();
    push_id3_opt_text(&mut body, b"TIT2", tags, "title");
    if let Some(artist) = tags.get("artist").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        body.extend_from_slice(&build_id3_text_frame(b"TPE1", artist));
    }
    push_id3_opt_text(&mut body, b"TALB", tags, "album");
    push_id3_opt_text(&mut body, b"TPE2", tags, "albumArtist");
    push_id3_opt_text(&mut body, b"TCON", tags, "genre");
    if let Some(year) = tags
        .get("year")
        .and_then(|v| v.as_str().map(|s| s.to_string()).or_else(|| v.as_i64().map(|n| n.to_string())))
        .filter(|s| !s.is_empty())
    {
        body.extend_from_slice(&build_id3_text_frame(b"TDRC", &year));
    }
    if let Some(tr) = tags
        .get("trackNumber")
        .and_then(|v| v.as_str().map(|s| s.to_string()).or_else(|| v.as_i64().map(|n| n.to_string())))
        .filter(|s| !s.is_empty())
    {
        body.extend_from_slice(&build_id3_text_frame(b"TRCK", &tr));
    }
    if let Some(disc) = tags
        .get("discNumber")
        .and_then(|v| v.as_str().map(|s| s.to_string()).or_else(|| v.as_i64().map(|n| n.to_string())))
        .filter(|s| !s.is_empty())
    {
        body.extend_from_slice(&build_id3_text_frame(b"TPOS", &disc));
    }
    if let Some(lyrics) = tags.get("lyrics").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        body.extend_from_slice(&build_id3_uslt_frame(lyrics));
    }
    if let Some((img_bytes, mime)) = cover {
        body.extend_from_slice(&build_id3_apic_frame(img_bytes, mime));
    }

    let mut out = Vec::with_capacity(10 + body.len());
    out.extend_from_slice(b"ID3");
    out.extend_from_slice(&[0x04, 0x00, 0x00]); // ID3v2.4.0
    out.extend_from_slice(&build_id3v23_synchsafe(body.len() as u32));
    out.extend_from_slice(&body);
    out
}

fn write_dsf_id3_tag(path: &Path, id3_bytes: &[u8]) -> Result<(), String> {
    let mut f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|e| e.to_string())?;
    let mut hdr = [0u8; 28];
    f.read_exact(&mut hdr).map_err(|e| e.to_string())?;
    if &hdr[0..4] != b"DSD " {
        return Err("File DSF không hợp lệ".into());
    }
    let meta_ptr = u64::from_le_bytes(hdr[20..28].try_into().unwrap());
    let file_len = f.metadata().map_err(|e| e.to_string())?.len();
    let write_offset = if meta_ptr >= 28 && meta_ptr <= file_len {
        meta_ptr
    } else {
        file_len
    };
    f.seek(SeekFrom::Start(write_offset)).map_err(|e| e.to_string())?;
    f.write_all(id3_bytes).map_err(|e| e.to_string())?;
    let new_total_size = write_offset + id3_bytes.len() as u64;
    f.set_len(new_total_size).map_err(|e| e.to_string())?;

    // Patch total file size (offset 12..20) and metadata pointer (offset 20..28)
    f.seek(SeekFrom::Start(12)).map_err(|e| e.to_string())?;
    f.write_all(&new_total_size.to_le_bytes()).map_err(|e| e.to_string())?;
    f.write_all(&write_offset.to_le_bytes()).map_err(|e| e.to_string())?;
    f.flush().map_err(|e| e.to_string())?;
    Ok(())
}

fn write_dff_id3_tag(path: &Path, id3_bytes: &[u8]) -> Result<(), String> {
    let mut data = fs::read(path).map_err(|e| e.to_string())?;
    if data.len() < 16 || &data[0..4] != b"FRM8" || &data[12..16] != b"DSD " {
        return Err("File DFF không hợp lệ".into());
    }
    let total_end = data.len();
    let mut offset = 16usize;
    let mut existing_id3_span: Option<(usize, usize)> = None;
    while offset + 12 <= total_end {
        let cid = &data[offset..offset + 4];
        let csize = u64::from_be_bytes(data[offset + 4..offset + 12].try_into().unwrap()) as usize;
        let padded = if !csize.is_multiple_of(2) { csize + 1 } else { csize };
        if cid == b"ID3 " {
            existing_id3_span = Some((offset, (offset + 12 + padded).min(total_end)));
            break;
        }
        let next = offset.saturating_add(12).saturating_add(padded);
        if next <= offset {
            break;
        }
        offset = next;
    }

    if let Some((start, end)) = existing_id3_span {
        data.drain(start..end);
    }

    let mut chunk = Vec::with_capacity(12 + id3_bytes.len() + 1);
    chunk.extend_from_slice(b"ID3 ");
    chunk.extend_from_slice(&(id3_bytes.len() as u64).to_be_bytes());
    chunk.extend_from_slice(id3_bytes);
    if !id3_bytes.len().is_multiple_of(2) {
        chunk.push(0x00);
    }
    data.extend_from_slice(&chunk);

    let frm8_size = (data.len() - 12) as u64;
    data[4..12].copy_from_slice(&frm8_size.to_be_bytes());

    let tmp_path = path.with_extension("dff.tmp");
    fs::write(&tmp_path, &data).map_err(|e| e.to_string())?;
    fs::rename(&tmp_path, path).map_err(|e| e.to_string())?;
    Ok(())
}

fn mime_from_image_path(p: &Path, bytes: &[u8]) -> (&'static str, MimeType) {
    if bytes.starts_with(&[0x89, 0x50, 0x4E, 0x47]) {
        return ("image/png", MimeType::Png);
    }
    let ext = p
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "png" => ("image/png", MimeType::Png),
        "webp" => ("image/webp", MimeType::Unknown("image/webp".into())),
        "gif" => ("image/gif", MimeType::Gif),
        "bmp" => ("image/bmp", MimeType::Bmp),
        _ => ("image/jpeg", MimeType::Jpeg),
    }
}

#[tauri::command]
pub fn music_update_tags(
    state: State<'_, Arc<AppState>>,
    file_path: String,
    tags: Value,
    image_path: Option<String>,
) -> Value {
    let raw_path = normalize_raw_local_path(&file_path);
    let path = PathBuf::from(&raw_path);
    if !path.exists() {
        return json!({ "success": false, "error": "Tệp không tồn tại trên hệ thống" });
    }

    let pic_bytes: Option<(Vec<u8>, &'static str, MimeType)> = image_path
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .and_then(|ip| {
            let clean_ip = normalize_raw_local_path(ip);
            let bytes = fs::read(&clean_ip).ok()?;
            let (mime_str, mime_enum) = mime_from_image_path(Path::new(&clean_ip), &bytes);
            Some((bytes, mime_str, mime_enum))
        });

    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_lowercase())
        .unwrap_or_default();

    let target_artist = tags
        .get("artists")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(|s| s.trim()))
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(", ")
        })
        .filter(|s| !s.is_empty())
        .or_else(|| {
            tags.get("artist")
                .and_then(|v| v.as_str())
                .map(|s| s.trim().to_string())
        });

    let target_artists: Vec<String> = tags
        .get("artists")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(|s| s.trim().to_string()))
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
        })
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| {
            target_artist
                .as_deref()
                .map(split_artist_names)
                .unwrap_or_default()
        });

    if ext == "dsf" || ext == "dff" || ext == "dsd" {
        let mut merged_tags = tags.clone();
        if let Some(ref art) = target_artist {
            if let Some(obj) = merged_tags.as_object_mut() {
                obj.insert("artist".into(), Value::String(art.clone()));
            }
        }
        let pic_ref = pic_bytes.as_ref().map(|(b, m, _)| (b.as_slice(), *m));
        let existing_cover = if pic_ref.is_none() {
            fast_extract_cover(&path)
        } else {
            None
        };
        let effective_cover = pic_ref.or_else(|| {
            existing_cover
                .as_ref()
                .map(|c| (c.data.as_slice(), c.format.as_str()))
        });
        let id3_bytes = build_id3v24_tag_bytes(&merged_tags, effective_cover);
        let res = if ext == "dsf" {
            write_dsf_id3_tag(&path, &id3_bytes)
        } else {
            write_dff_id3_tag(&path, &id3_bytes)
        };
        if let Err(e) = res {
            return json!({ "success": false, "error": e });
        }
    } else {
        let Ok(probe) = Probe::open(&path) else {
            return json!({ "success": false, "error": "Không thể mở tệp để ghi thẻ" });
        };
        let Ok(mut tagged_file) = probe.read() else {
            return json!({ "success": false, "error": "Không thể đọc cấu trúc thẻ của tệp" });
        };

        let tag_type = tagged_file
            .primary_tag_type();
        if tagged_file.tag(tag_type).is_none() {
            tagged_file.insert_tag(Tag::new(tag_type));
        }

        if let Some(tag) = tagged_file.tag_mut(tag_type) {
            if let Some(t) = tags.get("title").and_then(|v| v.as_str()) {
                tag.set_title(t.to_string());
            }
            if let Some(ref art) = target_artist {
                tag.set_artist(art.clone());
            }
            if let Some(alb) = tags.get("album").and_then(|v| v.as_str()) {
                tag.set_album(alb.to_string());
            }
            if let Some(aa) = tags.get("albumArtist").and_then(|v| v.as_str()) {
                if aa.is_empty() {
                    tag.remove_key(&ItemKey::AlbumArtist);
                } else {
                    tag.insert_text(ItemKey::AlbumArtist, aa.to_string());
                }
            }
            if let Some(g) = tags.get("genre").and_then(|v| v.as_str()) {
                tag.set_genre(g.to_string());
            }
            if let Some(y) = tags
                .get("year")
                .and_then(|v| v.as_u64().map(|n| n as u32).or_else(|| v.as_str()?.trim().parse().ok()))
            {
                tag.set_year(y);
            }
            if let Some(tn) = tags
                .get("trackNumber")
                .and_then(|v| v.as_u64().map(|n| n as u32).or_else(|| v.as_str()?.trim().parse().ok()))
            {
                tag.set_track(tn);
            }
            if let Some(dn) = tags
                .get("discNumber")
                .and_then(|v| v.as_u64().map(|n| n as u32).or_else(|| v.as_str()?.trim().parse().ok()))
            {
                tag.set_disk(dn);
            }
            if let Some(lyrics) = tags.get("lyrics").and_then(|v| v.as_str()) {
                if lyrics.trim().is_empty() {
                    tag.remove_key(&ItemKey::Lyrics);
                } else {
                    tag.insert_text(ItemKey::Lyrics, lyrics.to_string());
                }
            }
            if let Some(comment) = tags.get("comment").and_then(|v| v.as_str()) {
                tag.set_comment(comment.to_string());
            }

            if let Some((ref bytes, _, ref mime)) = pic_bytes {
                let mut reader = std::io::Cursor::new(bytes.as_slice());
                if let Ok(mut pic) = Picture::from_reader(&mut reader) {
                    pic.set_pic_type(PictureType::CoverFront);
                    tag.set_picture(0, pic);
                } else {
                    let pic = Picture::new_unchecked(
                        PictureType::CoverFront,
                        Some(mime.clone()),
                        None,
                        bytes.clone(),
                    );
                    tag.set_picture(0, pic);
                }
            }
            // Write multi-artist Vorbis/FLAC fields if applicable
            if tag_type == TagType::VorbisComments && target_artists.len() > 1 {
                tag.remove_key(&ItemKey::TrackArtist);
                for a in &target_artists {
                    tag.push_unchecked(lofty::tag::TagItem::new(
                        ItemKey::TrackArtist,
                        lofty::tag::ItemValue::Text(a.clone()),
                    ));
                }
            }
        }

        if let Err(e) = tagged_file.save_to_path(&path, WriteOptions::default()) {
            return json!({ "success": false, "error": format!("Không thể ghi thẻ vào tệp: {e}") });
        }
    }

    // Also update sidecar .lrc if lyrics were modified and .lrc already exists
    if let Some(lyrics) = tags.get("lyrics").and_then(|v| v.as_str()) {
        let lrc_path = path.with_extension("lrc");
        if lrc_path.exists() {
            let _ = fs::write(&lrc_path, lyrics);
        }
    }

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let mtime = fs::metadata(&path)
        .and_then(|m| m.modified())
        .map(system_time_to_ms)
        .unwrap_or(0.0);

    let mut cover_url: Option<String> = None;
    let hash = hex_md5(&raw_path);
    let central_thumb = state.paths.image_cache_dir.join(format!("thumb_{hash}.jpg"));

    if let Some((ref bytes, _, _)) = pic_bytes {
        if let Some(jpeg) = resize_image_to_jpeg(bytes, 128, 80) {
            if fs::write(&central_thumb, jpeg).is_ok() {
                cover_url = Some(format!("{}?t={now}", path_to_file_url(&central_thumb)));
            }
        }
    } else if central_thumb.exists() {
        cover_url = Some(format!("{}?t={now}", path_to_file_url(&central_thumb)));
    }

    let existing_meta = state.db.get_metadata(&raw_path).map(|m| m.data).unwrap_or_else(|| json!({}));
    let final_artist = target_artist
        .or_else(|| existing_meta.get("artist").and_then(|v| v.as_str()).map(|s| s.to_string()))
        .unwrap_or_else(|| "Unknown".into());
    let final_artists = if !target_artists.is_empty() {
        target_artists
    } else {
        existing_meta
            .get("artists")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str().map(|s| s.to_string())).collect())
            .unwrap_or_else(|| vec![final_artist.clone()])
    };

    let merge_str = |key: &str| -> Value {
        tags.get(key)
            .cloned()
            .filter(|v| !v.is_null())
            .or_else(|| existing_meta.get(key).cloned())
            .unwrap_or(Value::Null)
    };
    let final_year = tags
        .get("year")
        .and_then(|v| v.as_i64().or_else(|| v.as_str()?.trim().parse().ok()))
        .or_else(|| existing_meta.get("year").and_then(|v| v.as_i64()));
    let final_track_no = tags
        .get("trackNumber")
        .and_then(|v| v.as_u64().or_else(|| v.as_str()?.trim().parse().ok()))
        .or_else(|| existing_meta.get("trackNumber").and_then(|v| v.as_u64()))
        .or_else(|| existing_meta.get("trackNo").and_then(|v| v.as_u64()));
    let final_disc_no = tags
        .get("discNumber")
        .and_then(|v| v.as_u64().or_else(|| v.as_str()?.trim().parse().ok()))
        .or_else(|| existing_meta.get("discNumber").and_then(|v| v.as_u64()))
        .or_else(|| existing_meta.get("discNo").and_then(|v| v.as_u64()));
    let final_cover = cover_url
        .clone()
        .map(Value::String)
        .or_else(|| existing_meta.get("coverArt").cloned())
        .unwrap_or(Value::Null);

    let mut updated_meta = existing_meta.clone();
    if let Some(obj) = updated_meta.as_object_mut() {
        obj.insert("id".into(), Value::String(raw_path.clone()));
        obj.insert("filePath".into(), Value::String(path_to_file_url(&path)));
        obj.insert("title".into(), merge_str("title"));
        obj.insert("artist".into(), Value::String(final_artist.clone()));
        obj.insert("artists".into(), json!(final_artists));
        obj.insert("multiArtistVersion".into(), json!(2));
        obj.insert("album".into(), merge_str("album"));
        obj.insert("albumArtist".into(), merge_str("albumArtist"));
        obj.insert("genre".into(), merge_str("genre"));
        obj.insert("year".into(), json!(final_year));
        obj.insert("trackNo".into(), json!(final_track_no));
        obj.insert("trackNumber".into(), json!(final_track_no));
        obj.insert("discNo".into(), json!(final_disc_no));
        obj.insert("discNumber".into(), json!(final_disc_no));
        obj.insert("lyrics".into(), merge_str("lyrics"));
        obj.insert("coverArt".into(), final_cover.clone());
    }
    state.db.set_metadata(&raw_path, mtime, &updated_meta);

    let updated_snapshot = updated_meta.clone();
    state.db.update_single_track(&raw_path, |old| {
        if let (Some(dst), Some(src)) = (old.as_object_mut(), updated_snapshot.as_object()) {
            for k in [
                "title",
                "artist",
                "artists",
                "multiArtistVersion",
                "album",
                "albumArtist",
                "genre",
                "year",
                "trackNo",
                "trackNumber",
                "discNo",
                "discNumber",
                "lyrics",
                "coverArt",
            ] {
                if let Some(v) = src.get(k) {
                    dst.insert(k.into(), v.clone());
                }
            }
        }
    });

    // Rebuild pre-aggregated data after single-track update
    if let Some(mut cache) = state.db.get_library_cache() {
        cache.pre_aggregated = build_pre_aggregated_data(&cache.tracks);
        state.db.set_library_cache(&cache);
    }

    if pic_bytes.is_some() {
        let url_key = path_to_file_url(&path);
        state.db.delete_theme_color(&raw_path);
        state.db.delete_theme_color(&url_key);
        state.covers.invalidate_path(&raw_path);
    }

    json!({ "success": true, "coverUrl": cover_url })
}

#[tauri::command]
pub fn music_get_track_details(file_path: String) -> Value {
    if file_path.trim().is_empty() {
        return json!({ "success": false, "error": "Đường dẫn rỗng" });
    }
    if (file_path.starts_with("http://") || file_path.starts_with("https://"))
        && !file_path.contains("127.0.0.1") && !file_path.contains("localhost") {
            return json!({ "success": true, "isOnline": true });
        }

    let raw_path = normalize_raw_local_path(&file_path);
    let path = Path::new(&raw_path);
    let Ok(stat) = fs::metadata(path) else {
        return json!({ "success": false, "error": format!("Không tìm thấy tệp: {raw_path}") });
    };

    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| format!(".{}", s.to_lowercase()))
        .unwrap_or_default();
    let is_dsd = matches!(ext.as_str(), ".dsf" | ".dff" | ".dsd");

    let meta = parse_fast_audio_metadata(path, true).unwrap_or_default();
    let lrc_path = path.with_extension("lrc");
    let lrc_content = fs::read_to_string(&lrc_path)
        .ok()
        .or_else(|| meta.lyrics.clone());

    let raw_format = if is_dsd {
        match ext.as_str() {
            ".dsf" => "DSF".to_string(),
            ".dff" => "DFF".to_string(),
            _ => "DSD".to_string(),
        }
    } else {
        meta.format
            .clone()
            .unwrap_or_else(|| ext.trim_start_matches('.').to_uppercase())
    };

    let is_lossless = is_dsd
        || meta.lossless.unwrap_or(false)
        || matches!(ext.as_str(), ".flac" | ".wav" | ".alac" | ".aiff" | ".ape");
    let effective_bit_depth = if is_dsd {
        Some(1)
    } else {
        meta.bits_per_sample
            .map(|b| b as u32)
            .or_else(|| if is_lossless && meta.sample_rate.is_some() { Some(16) } else { None })
    };
    let effective_sample_rate = meta
        .sample_rate
        .or(if is_dsd { Some(2_822_400) } else { None });

    let year_num = meta
        .year
        .as_deref()
        .and_then(|s| s.chars().take(4).collect::<String>().parse::<i64>().ok());
    let track_no = meta
        .track_number
        .as_deref()
        .and_then(|s| s.split('/').next()?.trim().parse::<u32>().ok());
    let track_of = meta
        .total_tracks
        .as_deref()
        .and_then(|s| s.trim().parse::<u32>().ok());
    let disk_no = meta
        .disc_number
        .as_deref()
        .and_then(|s| s.split('/').next()?.trim().parse::<u32>().ok());
    let disk_of = meta
        .total_discs
        .as_deref()
        .and_then(|s| s.trim().parse::<u32>().ok());

    json!({
        "success": true,
        "isOnline": false,
        "rawPath": raw_path,
        "fileName": path.file_name().and_then(|s| s.to_str()).unwrap_or(""),
        "directory": path.parent().and_then(|p| p.to_str()).unwrap_or(""),
        "fileSizeBytes": stat.len(),
        "createdTime": stat.created().map(system_time_to_ms).unwrap_or(0.0),
        "modifiedTime": stat.modified().map(system_time_to_ms).unwrap_or(0.0),
        "format": raw_format,
        "container": meta.format,
        "codec": meta.codec,
        "lossless": is_lossless,
        "sampleRate": effective_sample_rate,
        "bitDepth": effective_bit_depth,
        "bitrate": meta.bitrate,
        "numberOfChannels": meta.number_of_channels,
        "duration": meta.duration,
        "title": meta.title,
        "artist": meta.artist,
        "artists": meta.artists.unwrap_or_else(|| meta.artist.as_deref().map(split_artist_names).unwrap_or_default()),
        "album": meta.album,
        "albumArtist": meta.album_artist,
        "genre": meta.genre,
        "year": year_num,
        "trackNo": track_no,
        "trackOf": track_of,
        "diskNo": disk_no,
        "diskOf": disk_of,
        "composer": meta.composer,
        "comment": meta.comment,
        "lyrics": lrc_content,
        "replayGainTrack": meta.replay_gain_track,
        "replayGainAlbum": meta.replay_gain_album,
        "isDsd": is_dsd,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_id3_frame_builders_roundtrip() {
        let tags = json!({
            "title": "Test DSD",
            "artist": "Sakamoto",
            "album": "1996",
            "year": "1996",
        });
        let raw = build_id3v24_tag_bytes(&tags, Some((b"fakeimg", "image/jpeg")));
        assert_eq!(&raw[0..3], b"ID3");
        assert_eq!(raw[3], 4);
        assert!(raw.windows(4).any(|w| w == b"TIT2"));
        assert!(raw.windows(4).any(|w| w == b"APIC"));
    }
}
