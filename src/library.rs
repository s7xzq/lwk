//! Your downloaded music: every audio file in the music folder.

use crate::types::{Kind, Source, Track};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const AUDIO: &[&str] = &["mp3", "m4a", "opus", "ogg", "flac", "wav", "aac", "webm"];

/// "Song Title [dQw4w9WgXcQ]" -> ("Song Title", Some("dQw4w9WgXcQ"))
pub fn split_id(stem: &str) -> (String, Option<String>) {
    if let Some(open) = stem.rfind(" [") {
        if stem.ends_with(']') {
            let id = &stem[open + 2..stem.len() - 1];
            if !id.is_empty() && id.len() <= 64 && !id.contains(' ') {
                return (stem[..open].to_string(), Some(id.to_string()));
            }
        }
    }
    (stem.to_string(), None)
}

fn walk(dir: &Path, depth: u32, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let Ok(ft) = e.file_type() else { continue };
        let p = e.path();
        if ft.is_dir() {
            if depth < 4 {
                walk(&p, depth + 1, out);
            }
        } else if ft.is_file() && p
            .extension()
            .map(|x| AUDIO.iter().any(|a| x.eq_ignore_ascii_case(a)))
            .unwrap_or(false)
        {
            out.push(p);
        }
    }
}

pub fn scan(dir: &Path) -> (Vec<Track>, HashMap<String, PathBuf>) {
    let mut files = Vec::new();
    walk(dir, 0, &mut files);
    let mut ids = HashMap::new();
    let mut tracks: Vec<Track> = files
        .into_iter()
        .map(|p| {
            let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            let (title, id) = split_id(&stem);
            if let Some(id) = &id {
                ids.insert(id.clone(), p.clone());
            }
            let mut t = Track::new(title, p.to_string_lossy(), Source::Local, Kind::Track);
            t.id = id;
            t
        })
        .collect();
    tracks.sort_by_cached_key(|t| t.title.to_lowercase());
    (tracks, ids)
}
