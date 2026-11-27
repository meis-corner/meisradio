use lofty::config::ParseOptions;
use lofty::file::{AudioFile, TaggedFileExt};
use lofty::probe::Probe;
use lofty::tag::{Accessor, ItemKey, Tag};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

#[derive(Clone, Debug)]
pub struct ExtractedCover {
    pub data: Vec<u8>,
    pub format: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FastAudioMetadata {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub artists: Option<Vec<String>>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub genre: Option<String>,
    pub year: Option<String>,
    pub track_number: Option<String>,
    pub total_tracks: Option<String>,
    pub disc_number: Option<String>,
    pub total_discs: Option<String>,
    pub comment: Option<String>,
    pub composer: Option<String>,
    pub lyrics: Option<String>,
    pub duration: Option<f64>,
    pub sample_rate: Option<u32>,
    pub bits_per_sample: Option<u8>,
    pub bitrate: Option<u32>,
    pub number_of_channels: Option<u8>,
    pub lossless: Option<bool>,
    pub format: Option<String>,
    pub codec: Option<String>,
    #[serde(skip)]
    pub cover: Option<ExtractedCover>,
    pub replay_gain_track: Option<f64>,
    pub replay_gain_album: Option<f64>,
}

pub const PRESERVED_ARTIST_NAMES: &[&str] = &[
    "AC/DC",
    "Tyler, The Creator",
    "Earth, Wind & Fire",
    "Earth Wind & Fire",
    "Simon & Garfunkel",
    "Hall & Oates",
    "Daryl Hall & John Oates",
    "Crosby, Stills, Nash & Young",
    "Crosby, Stills & Nash",
    "Emerson, Lake & Palmer",
    "Blood, Sweat & Tears",
    "Brooks & Dunn",
    "Bell, Book & Candle",
    "K/DA",
    "Panic! At The Disco",
    "Florence + The Machine",
    "Florence and the Machine",
    "Tom Petty and the Heartbreakers",
    "KC & The Sunshine Band",
    "K-Ci & JoJo",
    "Meg & Dia",
    "Katrina and the Waves",
    "Huey Lewis & The News",
    "Joan Jett & the Blackhearts",
    "Bob Marley & The Wailers",
    "Marina & The Diamonds",
    "Of Monsters and Men",
    "Above & Beyond",
    "Arms and Sleepers",
    "Me & My",
    "Jack & Jack",
    "Dan + Shay",
    "King & Prince",
    "Sunstroke Project & Olia Tira",
];

pub const ID3V1_GENRES: &[&str] = &[
    "Blues", "Classic Rock", "Country", "Dance", "Disco", "Funk", "Grunge", "Hip-Hop", "Jazz",
    "Metal", "New Age", "Oldies", "Other", "Pop", "R&B", "Rap", "Reggae", "Rock", "Techno",
    "Industrial", "Alternative", "Ska", "Death Metal", "Pranks", "Soundtrack", "Euro-Techno",
    "Ambient", "Trip-Hop", "Vocal", "Jazz+Funk", "Fusion", "Trance", "Classical", "Instrumental",
    "Acid", "House", "Game", "Sound Clip", "Gospel", "Noise", "AlternRock", "Bass", "Soul",
    "Punk", "Space", "Meditative", "Instrumental Pop", "Instrumental Rock", "Ethnic", "Gothic",
    "Darkwave", "Techno-Industrial", "Electronic", "Pop-Folk", "Eurodance", "Dream",
    "Southern Rock", "Comedy", "Cult", "Gangsta", "Top 40", "Christian Rap", "Pop/Funk",
    "Jungle", "Native American", "Cabaret", "New Wave", "Psychadelic", "Rave", "Showtunes",
    "Trailer", "Lo-Fi", "Tribal", "Acid Punk", "Acid Jazz", "Polka", "Retro", "Musical",
    "Rock & Roll", "Hard Rock", "Folk", "Folk-Rock", "National Folk", "Swing", "Fast Fusion",
    "Bebob", "Latin", "Revival", "Celtic", "Bluegrass", "Avantgarde", "Gothic Rock",
    "Progressive Rock", "Psychedelic Rock", "Symphonic Rock", "Slow Rock", "Big Band", "Chorus",
    "Easy Listening", "Acoustic", "Humour", "Speech", "Chanson", "Opera", "Chamber Music",
    "Sonata", "Symphony", "Booty Bass", "Primus", "Porn Groove", "Satire", "Slow Jam", "Club",
    "Tango", "Samba", "Folklore", "Ballad", "Power Ballad", "Rhythmic Soul", "Freestyle", "Duet",
    "Punk Rock", "Drum Solo", "A capella", "Euro-House", "Dance Hall", "Goa", "Drum & Bass",
    "Club-House", "Hardcore", "Terror", "Indie", "BritPop", "Afro-Punk", "Polsk Punk", "Beat",
    "Christian Gangsta Rap", "Heavy Metal", "Black Metal", "Crossover", "Contemporary Christian",
    "Christian Rock", "Merengue", "Salsa", "Thrash Metal", "Anime", "JPop", "Synthpop",
];

pub fn resolve_genre_string(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let inner = trimmed.trim_start_matches('(').trim_end_matches(')');
    if !inner.is_empty() && inner.chars().all(|c| c.is_ascii_digit()) {
        if let Ok(idx) = inner.parse::<usize>() {
            if let Some(name) = ID3V1_GENRES.get(idx) {
                return Some((*name).to_string());
            }
        }
    }
    Some(trimmed.to_string())
}

pub fn split_artist_names(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("unknown")
        || trimmed.eq_ignore_ascii_case("unknown artist")
    {
        return vec![];
    }

    for &preserved in PRESERVED_ARTIST_NAMES {
        if trimmed.eq_ignore_ascii_case(preserved) {
            return vec![preserved.to_string()];
        }
    }

    static JRSR_RE: OnceLock<Regex> = OnceLock::new();
    static FEAT_PAREN_RE: OnceLock<Regex> = OnceLock::new();
    static SPLIT_RE: OnceLock<Regex> = OnceLock::new();

    let jrsr_re = JRSR_RE.get_or_init(|| {
        Regex::new(r"(?i),\s*(Jr\.?|Sr\.?|III|II|IV)(?:$|[\s,;/|)\]])").unwrap()
    });
    let feat_paren_re = FEAT_PAREN_RE.get_or_init(|| {
        Regex::new(r"(?i)[(\[{]\s*(?:feat\.?|ft\.?|featuring)\s+([^()\]}]+)[)\]}]").unwrap()
    });
    let split_re = SPLIT_RE.get_or_init(|| {
        Regex::new(r"(?i)(?:\s*;\s*|\x00+|\s*[/\\]+\s*|\s*\|\s*|\s+(?:feat\.?|ft\.?|featuring|with|vs\.?)\s+|\s+[&x+]\s+|[，、；]|\s*,\s*)").unwrap()
    });

    let mut working = trimmed.to_string();
    let mut sorted_preserved: Vec<&str> = PRESERVED_ARTIST_NAMES.to_vec();
    sorted_preserved.sort_by_key(|b| std::cmp::Reverse(b.len()));

    let mut placeholders: Vec<(String, &str)> = Vec::new();
    for (idx, preserved) in sorted_preserved.into_iter().enumerate() {
        let pat = format!("(?i){}", regex::escape(preserved));
        if let Ok(re) = Regex::new(&pat) {
            if re.is_match(&working) {
                let token = format!("__PRESERVED_ARTIST_{idx}__");
                working = re.replace_all(&working, token.as_str()).into_owned();
                placeholders.push((token, preserved));
            }
        }
    }

    working = jrsr_re
        .replace_all(&working, |caps: &regex::Captures<'_>| {
            let full = caps.get(0).map(|m| m.as_str()).unwrap_or("");
            let suffix = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let tail = full.chars().last().filter(|c| matches!(c, ' ' | ',' | ';' | '/' | '|' | ')' | ']'));
            match tail {
                Some(t) => format!("___JRSR___{suffix}{t}"),
                None => format!("___JRSR___{suffix}"),
            }
        })
        .into_owned();

    working = feat_paren_re.replace_all(&working, " feat. $1").into_owned();

    let mut result: Vec<String> = Vec::new();
    for part in split_re.split(&working) {
        let mut p = part.to_string();
        for (token, orig) in &placeholders {
            p = p.replace(token, orig);
        }
        p = p.replace("___JRSR___", ", ");
        let clean = p
            .trim()
            .trim_start_matches(['(', '[', '{'])
            .trim_end_matches([')', ']', '}'])
            .trim();
        if clean.is_empty()
            || clean.eq_ignore_ascii_case("unknown")
            || clean.eq_ignore_ascii_case("unknown artist")
        {
            continue;
        }
        let lc = clean.to_lowercase();
        if matches!(lc.as_str(), "jr" | "jr." | "sr" | "sr." | "iii" | "ii" | "iv") {
            continue;
        }
        if !result.iter().any(|e| e.eq_ignore_ascii_case(clean)) {
            result.push(clean.to_string());
        }
    }

    if result.is_empty() {
        vec![trimmed.to_string()]
    } else {
        result
    }
}

pub fn find_folder_cover_image(dir_path: &Path) -> Option<PathBuf> {
    let base_name = dir_path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let common_names = [
        "cover", "folder", "front", "artwork", base_name, "thumb", "thumbnail", "album",
    ];
    let exts = [".jpg", ".jpeg", ".png", ".webp"];
    for name in common_names {
        if name.is_empty() {
            continue;
        }
        for ext in exts {
            let cand = dir_path.join(format!("{name}{ext}"));
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    if let Ok(entries) = fs::read_dir(dir_path) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file() {
                if let Some(ext) = p.extension().and_then(|s| s.to_str()) {
                    let dot_ext = format!(".{}", ext.to_lowercase());
                    if exts.contains(&dot_ext.as_str()) {
                        return Some(p);
                    }
                }
            }
        }
    }
    None
}

pub fn fast_extract_cover(file_path: &Path) -> Option<ExtractedCover> {
    let ext = file_path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_lowercase())
        .unwrap_or_default();

    if ext == "dsf" {
        return read_dsf_id3_buffer(file_path).and_then(|buf| extract_cover_from_id3(&buf));
    }
    if ext == "dff" {
        return read_dff_id3_buffer(file_path).and_then(|buf| extract_cover_from_id3(&buf));
    }

    let tagged = Probe::open(file_path)
        .ok()?
        .options(
            ParseOptions::new()
                .read_properties(false)
                .read_cover_art(true)
                .parsing_mode(lofty::config::ParsingMode::Relaxed),
        )
        .read()
        .ok()?;
    let tag = tagged.primary_tag().or_else(|| tagged.first_tag())?;
    let pic = tag.pictures().first()?;
    let mime = pic
        .mime_type()
        .map(|m| m.as_str().to_string())
        .unwrap_or_else(|| "image/jpeg".to_string());
    Some(ExtractedCover {
        data: pic.data().to_vec(),
        format: mime,
    })
}

pub fn parse_fast_audio_metadata(file_path: &Path, skip_covers: bool) -> Option<FastAudioMetadata> {
    let ext = file_path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_lowercase())
        .unwrap_or_default();

    if ext == "dsf" {
        return Some(parse_dsf_metadata(file_path, skip_covers));
    }
    if ext == "dff" {
        return Some(parse_dff_metadata(file_path, skip_covers));
    }
    if ext == "bin" {
        let len = fs::metadata(file_path).ok()?.len();
        let dur = len as f64 / 176_400.0;
        return Some(FastAudioMetadata {
            title: file_path.file_stem().and_then(|s| s.to_str()).map(|s| s.to_string()),
            duration: Some(dur),
            sample_rate: Some(44_100),
            bits_per_sample: Some(16),
            bitrate: Some(1_411_200),
            number_of_channels: Some(2),
            lossless: Some(true),
            format: Some("BIN".into()),
            codec: Some("PCM".into()),
            ..Default::default()
        });
    }

    let opts = ParseOptions::new()
        .read_properties(true)
        .read_cover_art(!skip_covers)
        .parsing_mode(lofty::config::ParsingMode::Relaxed);
    let tagged = Probe::open(file_path).ok()?.options(opts).read().ok()?;
    let props = tagged.properties();
    let tag = tagged.primary_tag().or_else(|| tagged.first_tag());

    let mut meta = FastAudioMetadata::default();
    if let Some(t) = tag {
        populate_from_lofty_tag(t, &mut meta, skip_covers);
    }
    if meta.title.is_none() {
        meta.title = file_path
            .file_stem()
            .and_then(|s| s.to_str())
            .map(|s| s.to_string());
    }
    let dur = props.duration().as_secs_f64();
    if dur > 0.0 {
        meta.duration = Some(dur);
    }
    meta.sample_rate = props.sample_rate();
    meta.bits_per_sample = props.bit_depth();
    meta.bitrate = props.audio_bitrate().map(|b| b * 1000);
    meta.number_of_channels = props.channels();
    let ftype = format!("{:?}", tagged.file_type()).to_uppercase();
    let ext_upper = ext.to_uppercase();
    meta.lossless = Some(matches!(
        ext_upper.as_str(),
        "FLAC" | "WAV" | "AIFF" | "AIF" | "ALAC" | "APE" | "WV"
    ));
    meta.format = Some(if ext_upper.is_empty() { ftype } else { ext_upper });
    meta.codec = meta.format.clone();
    Some(meta)
}

fn populate_from_lofty_tag(tag: &Tag, out: &mut FastAudioMetadata, skip_covers: bool) {
    out.title = tag.title().map(|s| s.to_string());
    out.artist = tag.artist().map(|s| s.to_string());
    out.artists = out.artist.as_deref().map(split_artist_names);
    out.album = tag.album().map(|s| s.to_string());
    out.album_artist = tag
        .get_string(&ItemKey::AlbumArtist)
        .map(|s| s.to_string());
    out.genre = resolve_genre_string(tag.genre().as_deref());
    out.year = tag.year().map(|y| y.to_string()).or_else(|| {
        tag.get_string(&ItemKey::RecordingDate)
            .map(|s| s.chars().take(4).collect())
    });
    out.track_number = tag.track().map(|n| n.to_string());
    out.total_tracks = tag.track_total().map(|n| n.to_string());
    out.disc_number = tag.disk().map(|n| n.to_string());
    out.total_discs = tag.disk_total().map(|n| n.to_string());
    out.comment = tag.comment().map(|s| s.to_string());
    out.composer = tag.get_string(&ItemKey::Composer).map(|s| s.to_string());
    out.lyrics = tag.get_string(&ItemKey::Lyrics).map(|s| s.to_string());
    out.replay_gain_track = tag
        .get_string(&ItemKey::ReplayGainTrackGain)
        .and_then(parse_replay_gain);
    out.replay_gain_album = tag
        .get_string(&ItemKey::ReplayGainAlbumGain)
        .and_then(parse_replay_gain);

    if !skip_covers {
        if let Some(pic) = tag.pictures().first() {
            let mime = pic
                .mime_type()
                .map(|m| m.as_str().to_string())
                .unwrap_or_else(|| "image/jpeg".to_string());
            out.cover = Some(ExtractedCover {
                data: pic.data().to_vec(),
                format: mime,
            });
        }
    }
}

pub fn parse_replay_gain(raw: &str) -> Option<f64> {
    let s = raw.trim().replace(',', ".");
    let mut end = 0;
    for (idx, ch) in s.char_indices() {
        if (idx == 0 && (ch == '+' || ch == '-')) || ch.is_ascii_digit() || ch == '.' {
            end = idx + ch.len_utf8();
        } else {
            break;
        }
    }
    if end == 0 {
        None
    } else {
        s[..end].parse::<f64>().ok().filter(|v| v.is_finite())
    }
}

// ==========================================
// DSF / DFF + ID3v2 DIRECT READER
// ==========================================

fn read_dsf_id3_buffer(path: &Path) -> Option<Vec<u8>> {
    let mut f = File::open(path).ok()?;
    let file_len = f.metadata().ok()?.len();
    let mut hdr = [0u8; 28];
    f.read_exact(&mut hdr).ok()?;
    if &hdr[0..4] != b"DSD " {
        return None;
    }
    let meta_ptr = u64::from_le_bytes(hdr[20..28].try_into().ok()?);
    if meta_ptr == 0 || meta_ptr >= file_len {
        return None;
    }
    f.seek(SeekFrom::Start(meta_ptr)).ok()?;
    let rem = (file_len - meta_ptr).min(32 * 1024 * 1024) as usize;
    let mut buf = vec![0u8; rem];
    f.read_exact(&mut buf).ok()?;
    if buf.len() >= 10 && &buf[0..3] == b"ID3" {
        Some(buf)
    } else {
        None
    }
}

fn read_dff_id3_buffer(path: &Path) -> Option<Vec<u8>> {
    let mut f = File::open(path).ok()?;
    let file_len = f.metadata().ok()?.len();
    if file_len < 16 {
        return None;
    }
    let mut hdr = [0u8; 16];
    f.read_exact(&mut hdr).ok()?;
    if &hdr[0..4] != b"FRM8" || &hdr[12..16] != b"DSD " {
        return None;
    }

    let mut offset = 16u64;
    let mut prop_span: Option<(u64, u64)> = None;
    let mut chunk_hdr = [0u8; 12];
    while offset + 12 <= file_len {
        f.seek(SeekFrom::Start(offset)).ok()?;
        if f.read_exact(&mut chunk_hdr).is_err() {
            break;
        }
        let cid = &chunk_hdr[0..4];
        let csize = u64::from_be_bytes(chunk_hdr[4..12].try_into().ok()?);
        let padded = if csize % 2 != 0 { csize + 1 } else { csize };

        if cid == b"ID3 " && (10..=32 * 1024 * 1024).contains(&csize) {
            let mut buf = vec![0u8; csize as usize];
            f.read_exact(&mut buf).ok()?;
            if &buf[0..3] == b"ID3" {
                return Some(buf);
            }
        } else if cid == b"PROP" {
            prop_span = Some((offset, csize));
        }
        offset = offset.saturating_add(12).saturating_add(padded);
    }

    if let Some((prop_off, prop_size)) = prop_span {
        let mut sub_off = prop_off + 16;
        let prop_end = prop_off + 12 + prop_size;
        while sub_off + 12 <= prop_end {
            f.seek(SeekFrom::Start(sub_off)).ok()?;
            if f.read_exact(&mut chunk_hdr).is_err() {
                break;
            }
            let cid = &chunk_hdr[0..4];
            let csize = u64::from_be_bytes(chunk_hdr[4..12].try_into().ok()?);
            let padded = if csize % 2 != 0 { csize + 1 } else { csize };
            if cid == b"ID3 " && (10..=32 * 1024 * 1024).contains(&csize) {
                let mut buf = vec![0u8; csize as usize];
                f.read_exact(&mut buf).ok()?;
                if &buf[0..3] == b"ID3" {
                    return Some(buf);
                }
            }
            sub_off = sub_off.saturating_add(12).saturating_add(padded);
        }
    }
    None
}

fn parse_dsf_metadata(path: &Path, skip_covers: bool) -> FastAudioMetadata {
    let mut meta = FastAudioMetadata {
        format: Some("DSF".into()),
        codec: Some("DSD".into()),
        lossless: Some(true),
        bits_per_sample: Some(1),
        sample_rate: Some(2_822_400),
        title: path.file_stem().and_then(|s| s.to_str()).map(|s| s.to_string()),
        ..Default::default()
    };
    if let Ok(mut f) = File::open(path) {
        let mut hdr = [0u8; 80];
        if f.read_exact(&mut hdr).is_ok() && &hdr[0..4] == b"DSD " {
            let channels = u32::from_le_bytes(hdr[52..56].try_into().unwrap_or([2, 0, 0, 0]));
            let sr = u32::from_le_bytes(hdr[56..60].try_into().unwrap_or([0; 4]));
            let bps = u32::from_le_bytes(hdr[60..64].try_into().unwrap_or([1, 0, 0, 0])).max(1);
            let samples = u64::from_le_bytes(hdr[64..72].try_into().unwrap_or([0; 8]));
            if sr > 0 {
                meta.sample_rate = Some(sr);
                meta.duration = Some(samples as f64 / sr as f64);
                meta.bitrate = Some(bps * sr * channels);
            }
            meta.number_of_channels = Some(channels as u8);
            meta.bits_per_sample = Some(bps as u8);
        }
    }
    if let Some(id3_buf) = read_dsf_id3_buffer(path) {
        merge_id3v2_into_meta(&id3_buf, &mut meta, skip_covers);
    }
    meta
}

fn parse_dff_metadata(path: &Path, skip_covers: bool) -> FastAudioMetadata {
    let mut meta = FastAudioMetadata {
        format: Some("DSDIFF".into()),
        codec: Some("DSD".into()),
        lossless: Some(true),
        bits_per_sample: Some(1),
        sample_rate: Some(2_822_400),
        number_of_channels: Some(2),
        title: path.file_stem().and_then(|s| s.to_str()).map(|s| s.to_string()),
        ..Default::default()
    };
    if let Some(id3_buf) = read_dff_id3_buffer(path) {
        merge_id3v2_into_meta(&id3_buf, &mut meta, skip_covers);
    }
    meta
}

fn read_syncsafe(b: &[u8]) -> usize {
    (((b[0] & 0x7f) as usize) << 21)
        | (((b[1] & 0x7f) as usize) << 14)
        | (((b[2] & 0x7f) as usize) << 7)
        | ((b[3] & 0x7f) as usize)
}

fn decode_id3_text(payload: &[u8]) -> String {
    if payload.is_empty() {
        return String::new();
    }
    let enc = payload[0];
    let body = &payload[1..];
    let raw = match enc {
        1 | 2 => {
            let mut slice = body;
            let mut be = enc == 2;
            if enc == 1 && slice.len() >= 2 {
                if slice[0] == 0xff && slice[1] == 0xfe {
                    be = false;
                    slice = &slice[2..];
                } else if slice[0] == 0xfe && slice[1] == 0xff {
                    be = true;
                    slice = &slice[2..];
                }
            }
            let u16s: Vec<u16> = slice
                .as_chunks::<2>().0.iter()
                .map(|c| if be { u16::from_be_bytes([c[0], c[1]]) } else { u16::from_le_bytes([c[0], c[1]]) })
                .take_while(|&w| w != 0)
                .collect();
            String::from_utf16_lossy(&u16s)
        }
        3 => {
            let end = body.iter().position(|&b| b == 0).unwrap_or(body.len());
            String::from_utf8_lossy(&body[..end]).into_owned()
        }
        _ => {
            let end = body.iter().position(|&b| b == 0).unwrap_or(body.len());
            body[..end].iter().map(|&b| b as char).collect()
        }
    };
    raw.trim().to_string()
}

pub fn extract_cover_from_id3(buf: &[u8]) -> Option<ExtractedCover> {
    let frames = parse_id3v2_frames(buf);
    for (id, payload) in frames {
        if id == "APIC" && payload.len() > 4 {
            let _enc = payload[0];
            let mut idx = 1;
            let mime_end = payload[idx..].iter().position(|&b| b == 0)?;
            let mime = String::from_utf8_lossy(&payload[idx..idx + mime_end]).into_owned();
            idx += mime_end + 1;
            if idx >= payload.len() {
                continue;
            }
            idx += 1; // picture type
            // skip description (1 or 2-byte null terminated)
            if _enc == 1 || _enc == 2 {
                while idx + 1 < payload.len() {
                    if payload[idx] == 0 && payload[idx + 1] == 0 {
                        idx += 2;
                        break;
                    }
                    idx += 2;
                }
            } else {
                while idx < payload.len() && payload[idx] != 0 {
                    idx += 1;
                }
                idx += 1;
            }
            if idx < payload.len() {
                return Some(ExtractedCover {
                    data: payload[idx..].to_vec(),
                    format: if mime.contains('/') { mime } else { format!("image/{mime}") },
                });
            }
        }
    }
    None
}

fn parse_id3v2_frames(buf: &[u8]) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    if buf.len() < 10 || &buf[0..3] != b"ID3" {
        return out;
    }
    let version = buf[3];
    let flags = buf[5];
    let tag_size = read_syncsafe(&buf[6..10]);
    let max_off = (10 + tag_size).min(buf.len());
    let mut off = 10usize;
    if (flags & 0x40) != 0 && off + 4 <= max_off {
        let ext = if version == 4 {
            read_syncsafe(&buf[off..off + 4])
        } else {
            u32::from_be_bytes(buf[off..off + 4].try_into().unwrap_or([0; 4])) as usize + 4
        };
        off = off.saturating_add(ext);
    }

    while off + 10 <= max_off {
        if buf[off] == 0 {
            break;
        }
        let id = String::from_utf8_lossy(&buf[off..off + 4]).into_owned();
        let size = if version == 4 {
            read_syncsafe(&buf[off + 4..off + 8])
        } else {
            u32::from_be_bytes(buf[off + 4..off + 8].try_into().unwrap_or([0; 4])) as usize
        };
        off += 10;
        if size == 0 || off + size > max_off {
            break;
        }
        out.push((id, buf[off..off + size].to_vec()));
        off += size;
    }
    out
}

fn merge_id3v2_into_meta(buf: &[u8], meta: &mut FastAudioMetadata, skip_covers: bool) {
    let frames = parse_id3v2_frames(buf);
    let mut map: HashMap<String, String> = HashMap::new();
    for (id, payload) in &frames {
        if id.starts_with('T') && id != "TXXX" {
            let txt = decode_id3_text(payload);
            if !txt.is_empty() {
                map.entry(id.clone()).or_insert(txt);
            }
        } else if id == "USLT" && payload.len() > 4 {
            let txt = decode_id3_text(&[&[payload[0]], &payload[4..]].concat());
            if !txt.is_empty() && meta.lyrics.is_none() {
                meta.lyrics = Some(txt);
            }
        }
    }
    if let Some(v) = map.get("TIT2") {
        meta.title = Some(v.clone());
    }
    if let Some(v) = map.get("TPE1") {
        meta.artist = Some(v.clone());
        meta.artists = Some(split_artist_names(v));
    }
    if let Some(v) = map.get("TALB") {
        meta.album = Some(v.clone());
    }
    if let Some(v) = map.get("TPE2") {
        meta.album_artist = Some(v.clone());
    }
    if let Some(v) = map.get("TCON") {
        meta.genre = resolve_genre_string(Some(v));
    }
    if let Some(v) = map.get("TYER").or_else(|| map.get("TDRC")) {
        meta.year = Some(v.chars().take(4).collect());
    }
    if let Some(v) = map.get("TRCK") {
        let mut sp = v.split('/');
        meta.track_number = sp.next().map(|s| s.trim().to_string());
        meta.total_tracks = sp.next().map(|s| s.trim().to_string());
    }
    if let Some(v) = map.get("TPOS") {
        let mut sp = v.split('/');
        meta.disc_number = sp.next().map(|s| s.trim().to_string());
        meta.total_discs = sp.next().map(|s| s.trim().to_string());
    }
    if !skip_covers {
        meta.cover = extract_cover_from_id3(buf);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_split_artist_names_preserved_and_feat() {
        assert_eq!(split_artist_names("AC/DC"), vec!["AC/DC"]);
        assert_eq!(
            split_artist_names("Tyler, The Creator feat. Frank Ocean"),
            vec!["Tyler, The Creator", "Frank Ocean"]
        );
        assert_eq!(
            split_artist_names("Grover Washington, Jr. & Bill Withers"),
            vec!["Grover Washington, Jr.", "Bill Withers"]
        );
    }

    #[test]
    fn test_resolve_genre() {
        assert_eq!(resolve_genre_string(Some("(17)")), Some("Rock".into()));
        assert_eq!(resolve_genre_string(Some("131")), Some("Indie".into()));
        assert_eq!(resolve_genre_string(Some("City Pop")), Some("City Pop".into()));
    }
}
