use encoding_rs::{SHIFT_JIS, WINDOWS_1252};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

use crate::security::SUPPORTED_AUDIO_EXTS;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CueTrackEntry {
    pub track_number: u32,
    pub title: String,
    pub performer: Option<String>,
    pub composer: Option<String>,
    pub file: String,
    pub resolved_file_path: Option<String>,
    pub file_type: String,
    pub start_time: f64,
    pub end_time: Option<f64>,
    pub duration: Option<f64>,
    pub pregap: Option<f64>,
    pub isrc: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CueSheet {
    pub cue_file_path: String,
    pub album: String,
    pub album_performer: Option<String>,
    pub genre: Option<String>,
    pub date: Option<String>,
    pub comment: Option<String>,
    pub disc_id: Option<String>,
    pub files: Vec<String>,
    pub tracks: Vec<CueTrackEntry>,
}

/// Convert CUE MM:SS:FF timestamp (75 frames/sec) into fractional seconds.
pub fn cue_time_to_seconds(cue_time: &str) -> f64 {
    let parts: Vec<f64> = cue_time
        .trim()
        .split(':')
        .filter_map(|p| p.parse::<f64>().ok())
        .collect();
    if parts.len() != 3 || parts.iter().any(|p| !p.is_finite() || *p < 0.0) {
        return 0.0;
    }
    let minutes = parts[0];
    let seconds = parts[1];
    let frames = parts[2];
    let total = minutes * 60.0 + seconds + frames / 75.0;
    (total * 1000.0).round() / 1000.0
}

/// Decode CUE text supporting UTF-8 BOM, UTF-16 LE/BE, UTF-8, Shift-JIS, and Windows-1252.
pub fn decode_cue_bytes(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(&bytes[3..]).into_owned();
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let u16s: Vec<u16> = bytes[2..]
            .as_chunks::<2>().0.iter()
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&u16s);
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let u16s: Vec<u16> = bytes[2..]
            .as_chunks::<2>().0.iter()
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&u16s);
    }

    if let Ok(utf8) = std::str::from_utf8(bytes) {
        return utf8.to_string();
    }

    // Try Shift-JIS vs Windows-1252 heuristic
    let (sjis_cow, _, sjis_err) = SHIFT_JIS.decode(bytes);
    let sjis_repl = sjis_cow.chars().filter(|&c| c == '\u{FFFD}').count();
    let (w1252_cow, _, _) = WINDOWS_1252.decode(bytes);
    let has_cjk = sjis_cow
        .chars()
        .any(|c| ('\u{3040}'..='\u{30FF}').contains(&c) || ('\u{4E00}'..='\u{9FFF}').contains(&c));

    if !sjis_err && (has_cjk || sjis_repl == 0) {
        return sjis_cow.into_owned();
    }
    w1252_cow.into_owned()
}

pub fn resolve_referenced_audio_path(cue_dir: &Path, cue_file_name: &str) -> Option<String> {
    let direct = cue_dir.join(cue_file_name);
    if direct.exists() && direct.is_file() {
        return Some(direct.to_string_lossy().into_owned());
    }

    let entries = fs::read_dir(cue_dir).ok()?;
    let file_names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();

    let target_lower = cue_file_name.to_lowercase();
    if let Some(exact_ci) = file_names.iter().find(|n| n.to_lowercase() == target_lower) {
        return Some(cue_dir.join(exact_ci).to_string_lossy().into_owned());
    }

    let target_stem = Path::new(cue_file_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(cue_file_name)
        .to_lowercase();

    for name in &file_names {
        let lower = name.to_lowercase();
        let ext = Path::new(&lower)
            .extension()
            .and_then(|s| s.to_str())
            .map(|e| format!(".{e}"))
            .unwrap_or_default();
        if !SUPPORTED_AUDIO_EXTS.contains(&ext.as_str()) {
            continue;
        }
        let stem = Path::new(&lower)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if stem == target_stem {
            return Some(cue_dir.join(name).to_string_lossy().into_owned());
        }
    }

    // Fuzzy single audio fallback if the directory contains exactly one audio file
    let audio_candidates: Vec<&String> = file_names
        .iter()
        .filter(|n| {
            let ext = Path::new(n)
                .extension()
                .and_then(|s| s.to_str())
                .map(|e| format!(".{}", e.to_lowercase()))
                .unwrap_or_default();
            SUPPORTED_AUDIO_EXTS.contains(&ext.as_str())
        })
        .collect();
    if audio_candidates.len() == 1 {
        return Some(cue_dir.join(audio_candidates[0]).to_string_lossy().into_owned());
    }

    None
}

fn unquote(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2 && ((t.starts_with('"') && t.ends_with('"')) || (t.starts_with('\'') && t.ends_with('\''))) {
        t[1..t.len() - 1].trim().to_string()
    } else {
        t.to_string()
    }
}

fn parse_file_command(rest: &str) -> Option<(String, String)> {
    let t = rest.trim();
    if t.is_empty() {
        return None;
    }
    if let Some(stripped) = t.strip_prefix('"') {
        let end_quote = stripped.find('"')?;
        let fname = stripped[..end_quote].to_string();
        let ftype = stripped[end_quote + 1..].trim().to_string();
        return Some((fname, if ftype.is_empty() { "WAVE".into() } else { ftype }));
    }
    let mut parts = t.rsplitn(2, char::is_whitespace);
    let last = parts.next().unwrap_or("WAVE");
    if let Some(head) = parts.next() {
        Some((head.trim().to_string(), last.trim().to_string()))
    } else {
        Some((last.trim().to_string(), "WAVE".into()))
    }
}

pub fn parse_cue_content(content: &str, cue_file_path: &str) -> Option<CueSheet> {
    let cue_path = Path::new(cue_file_path);
    let cue_dir = cue_path.parent().unwrap_or_else(|| Path::new("."));
    let fallback_album = cue_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Unknown Album")
        .to_string();

    let mut sheet = CueSheet {
        cue_file_path: cue_file_path.to_string(),
        album: fallback_album,
        album_performer: None,
        genre: None,
        date: None,
        comment: None,
        disc_id: None,
        files: Vec::new(),
        tracks: Vec::new(),
    };

    let mut current_file: Option<String> = None;
    let mut current_file_type = "WAVE".to_string();
    let mut current_track: Option<CueTrackEntry> = None;
    let mut current_track_index00: Option<f64> = None;

    let finalize_track = |track_opt: &mut Option<CueTrackEntry>,
                          index00: &mut Option<f64>,
                          tracks: &mut Vec<CueTrackEntry>| {
        if let Some(mut tr) = track_opt.take() {
            if let Some(idx00) = index00.take() {
                if tr.start_time > idx00 {
                    tr.pregap = Some(((tr.start_time - idx00) * 1000.0).round() / 1000.0);
                }
            }
            tracks.push(tr);
        } else {
            *index00 = None;
        }
    };

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }

        let upper = line.to_uppercase();
        if upper.starts_with("REM ") {
            let rem_body = line[4..].trim();
            let rem_upper = rem_body.to_uppercase();
            if rem_upper.starts_with("GENRE ") {
                sheet.genre = Some(unquote(&rem_body[6..]));
            } else if rem_upper.starts_with("DATE ") {
                sheet.date = Some(unquote(&rem_body[5..]));
            } else if rem_upper.starts_with("COMMENT ") {
                sheet.comment = Some(unquote(&rem_body[8..]));
            } else if rem_upper.starts_with("DISCID ") {
                sheet.disc_id = Some(unquote(&rem_body[7..]));
            }
            continue;
        }

        if upper.starts_with("TITLE ") {
            let val = unquote(&line[6..]);
            if let Some(tr) = current_track.as_mut() {
                tr.title = val;
            } else if !val.is_empty() {
                sheet.album = val;
            }
            continue;
        }

        if upper.starts_with("PERFORMER ") {
            let val = unquote(&line[10..]);
            if let Some(tr) = current_track.as_mut() {
                tr.performer = Some(val);
            } else {
                sheet.album_performer = Some(val);
            }
            continue;
        }

        if upper.starts_with("SONGWRITER ") {
            let val = unquote(&line[11..]);
            if let Some(tr) = current_track.as_mut() {
                tr.composer = Some(val);
            }
            continue;
        }

        if upper.starts_with("ISRC ") {
            let val = unquote(&line[5..]);
            if let Some(tr) = current_track.as_mut() {
                tr.isrc = Some(val);
            }
            continue;
        }

        if upper.starts_with("FILE ") {
            finalize_track(&mut current_track, &mut current_track_index00, &mut sheet.tracks);
            if let Some((fname, ftype)) = parse_file_command(&line[5..]) {
                current_file = Some(fname.clone());
                current_file_type = ftype;
                if !sheet.files.iter().any(|f| f.eq_ignore_ascii_case(&fname)) {
                    sheet.files.push(fname);
                }
            }
            continue;
        }

        if upper.starts_with("TRACK ") {
            finalize_track(&mut current_track, &mut current_track_index00, &mut sheet.tracks);
            let mut parts = line[6..].split_whitespace();
            if let Some(num_str) = parts.next() {
                let kind = parts.next().unwrap_or("AUDIO").to_uppercase();
                if kind == "AUDIO" {
                    if let Ok(track_num) = num_str.parse::<u32>() {
                        let file_ref = current_file.clone().unwrap_or_default();
                        let resolved = if !file_ref.is_empty() {
                            resolve_referenced_audio_path(cue_dir, &file_ref)
                        } else {
                            None
                        };
                        current_track = Some(CueTrackEntry {
                            track_number: track_num,
                            title: format!("Track {track_num:02}"),
                            performer: None,
                            composer: None,
                            file: file_ref,
                            resolved_file_path: resolved,
                            file_type: current_file_type.clone(),
                            start_time: 0.0,
                            end_time: None,
                            duration: None,
                            pregap: None,
                            isrc: None,
                        });
                    }
                }
            }
            continue;
        }

        if upper.starts_with("INDEX ") {
            if let Some(tr) = current_track.as_mut() {
                let mut parts = line[6..].split_whitespace();
                if let (Some(idx_str), Some(time_str)) = (parts.next(), parts.next()) {
                    let secs = cue_time_to_seconds(time_str);
                    if idx_str == "01" || idx_str == "1" {
                        tr.start_time = secs;
                    } else if idx_str == "00" || idx_str == "0" {
                        current_track_index00 = Some(secs);
                    }
                }
            }
        }
    }

    finalize_track(&mut current_track, &mut current_track_index00, &mut sheet.tracks);

    if sheet.tracks.is_empty() {
        return None;
    }

    // Calculate intra-file track boundaries and durations
    for i in 0..sheet.tracks.len() {
        if i + 1 < sheet.tracks.len() && sheet.tracks[i].file == sheet.tracks[i + 1].file {
            let next_start = sheet.tracks[i + 1].start_time;
            let dur = (next_start - sheet.tracks[i].start_time).max(0.0);
            sheet.tracks[i].end_time = Some(next_start);
            sheet.tracks[i].duration = Some((dur * 1000.0).round() / 1000.0);
        }
    }

    Some(sheet)
}

pub fn parse_cue_file(cue_file_path: &Path) -> Option<CueSheet> {
    let bytes = fs::read(cue_file_path).ok()?;
    let text = decode_cue_bytes(&bytes);
    parse_cue_content(&text, &cue_file_path.to_string_lossy())
}

pub fn resolve_cue_sheet_durations<F>(sheet: &mut CueSheet, mut probe_duration: F)
where
    F: FnMut(&str) -> Option<f64>,
{
    let mut cache: std::collections::HashMap<String, f64> = std::collections::HashMap::new();
    let len = sheet.tracks.len();
    for i in 0..len {
        let is_last_in_file =
            i + 1 >= len || sheet.tracks[i].file != sheet.tracks[i + 1].file;
        if !is_last_in_file && sheet.tracks[i].end_time.is_some() {
            continue;
        }
        let Some(resolved) = sheet.tracks[i].resolved_file_path.clone() else {
            continue;
        };
        let total_dur = if let Some(&cached) = cache.get(&resolved) {
            cached
        } else {
            let probed = if resolved.to_lowercase().ends_with(".bin") {
                fs::metadata(&resolved)
                    .map(|m| m.len() as f64 / 176_400.0)
                    .unwrap_or(0.0)
            } else {
                probe_duration(&resolved).unwrap_or(0.0)
            };
            cache.insert(resolved.clone(), probed);
            probed
        };

        if total_dur > 0.0 && total_dur > sheet.tracks[i].start_time {
            sheet.tracks[i].end_time = Some((total_dur * 1000.0).round() / 1000.0);
            let dur = total_dur - sheet.tracks[i].start_time;
            sheet.tracks[i].duration = Some((dur * 1000.0).round() / 1000.0);
        }
    }
}

pub fn cue_referenced_audio_files(root: &Path) -> (Vec<PathBuf>, HashSet<String>) {
    let mut cue_files = Vec::new();
    let mut referenced_norm: HashSet<String> = HashSet::new();

    for entry in WalkDir::new(root).follow_links(false).into_iter().filter_map(|e| e.ok()) {
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path();
        if path
            .extension()
            .and_then(|s| s.to_str())
            .map(|e| e.eq_ignore_ascii_case("cue"))
            .unwrap_or(false)
        {
            if let Some(sheet) = parse_cue_file(path) {
                for tr in &sheet.tracks {
                    if let Some(ref resolved) = tr.resolved_file_path {
                        referenced_norm.insert(resolved.replace('\\', "/").to_lowercase());
                    }
                }
                cue_files.push(path.to_path_buf());
            }
        }
    }
    (cue_files, referenced_norm)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cue_time_to_seconds() {
        assert!((cue_time_to_seconds("00:00:00") - 0.0).abs() < 1e-6);
        assert!((cue_time_to_seconds("03:45:37") - (225.0 + 37.0 / 75.0)).abs() < 0.002);
        assert!((cue_time_to_seconds("bad") - 0.0).abs() < 1e-6);
    }

    #[test]
    fn test_parse_cue_content_basic() {
        let cue = r#"
REM GENRE "Progressive Rock"
REM DATE 1973
PERFORMER "Pink Floyd"
TITLE "Dark Side"
FILE "Pink Floyd - Dark Side.flac" WAVE
  TRACK 01 AUDIO
    TITLE "Speak to Me"
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    TITLE "Breathe"
    INDEX 00 01:10:00
    INDEX 01 01:12:00
"#;
        let mut sheet = parse_cue_content(cue, "C:\\Music\\Dark Side.cue").expect("parsed cue");
        assert_eq!(sheet.album, "Dark Side");
        assert_eq!(sheet.genre.as_deref(), Some("Progressive Rock"));
        assert_eq!(sheet.date.as_deref(), Some("1973"));
        assert_eq!(sheet.tracks.len(), 2);
        assert_eq!(sheet.tracks[0].title, "Speak to Me");
        assert!((sheet.tracks[0].duration.unwrap() - 72.0).abs() < 0.002);
        assert!((sheet.tracks[1].pregap.unwrap() - 2.0).abs() < 0.002);

        sheet.tracks[1].resolved_file_path = Some("C:\\Music\\Pink Floyd - Dark Side.flac".into());
        resolve_cue_sheet_durations(&mut sheet, |_| Some(200.0));
        assert!((sheet.tracks[1].duration.unwrap() - 128.0).abs() < 0.002);
    }
}
