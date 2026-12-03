//! SoundCloud lookups that yt-dlp doesn't offer: searching playlists and
//! people, and fetching playlist song details in bulk.
//!
//! Each lookup is a single small HTTPS request made with curl (built into
//! Windows 10/11): a few milliseconds of CPU, instead of starting yt-dlp.
//! The API key is the one yt-dlp already keeps in its cache. If SoundCloud
//! rejects it, yt-dlp is run once to fetch a fresh one.
//!
//! Profile pages (tracks/reposts/likes/playlists) are listed by yt-dlp
//! instead, because SoundCloud's bot protection guards those and yt-dlp knows
//! how to get past it.

use crate::types::{fmt_count, url_encode, Kind, Source, Track};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Mutex;

static CLIENT_ID: Mutex<Option<String>> = Mutex::new(None);

const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

#[derive(Clone)]
pub struct Sc {
    pub ytdlp: PathBuf,
    pub extra: Vec<String>,
}

fn api_base() -> String {
    std::env::var("LOWKEY_SC_API").unwrap_or_else(|_| "https://api-v2.soundcloud.com/".into())
}

/// Where yt-dlp caches SoundCloud's API key (same rule yt-dlp uses).
fn cache_file() -> PathBuf {
    let root = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::config::home_dir().join(".cache"));
    root.join("yt-dlp").join("soundcloud").join("client_id.json")
}

fn read_cached_id() -> Option<String> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(cache_file()).ok()?).ok()?;
    let id = v.get("data").and_then(Value::as_str).or_else(|| v.as_str())?;
    (id.len() >= 20 && id.chars().all(|c| c.is_ascii_alphanumeric())).then(|| id.to_string())
}

fn s(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(Value::as_str).filter(|x| !x.is_empty()).map(String::from)
}

fn id_of(v: &Value) -> Option<String> {
    let i = v.get("id")?;
    i.as_u64().map(|n| n.to_string()).or_else(|| i.as_str().map(String::from))
}

fn user_name(v: &Value) -> Option<String> {
    v.get("user").and_then(|u| s(u, "username"))
}

fn user_url(v: &Value) -> Option<String> {
    v.get("user").and_then(|u| s(u, "permalink_url"))
}

fn ms(v: &Value) -> Option<f64> {
    v.get("duration").and_then(Value::as_f64).filter(|d| *d > 0.0).map(|d| d / 1000.0)
}

pub fn track_from(v: &Value) -> Option<Track> {
    let id = id_of(v)?;
    let url = s(v, "permalink_url").unwrap_or_else(|| format!("https://api.soundcloud.com/tracks/{id}"));
    let mut t = Track::new(s(v, "title")?, url, Source::SoundCloud, Kind::Track);
    t.id = Some(id);
    t.uploader = user_name(v);
    t.uploader_url = user_url(v);
    t.duration = ms(v);
    Some(t)
}

fn playlist_from(v: &Value) -> Option<Track> {
    let mut t = Track::new(s(v, "title")?, s(v, "permalink_url")?, Source::SoundCloud, Kind::Playlist);
    t.id = id_of(v);
    t.uploader = user_name(v);
    t.uploader_url = user_url(v);
    t.duration = ms(v);
    let album = v.get("is_album").and_then(Value::as_bool).unwrap_or(false)
        || s(v, "set_type").map(|x| x == "album").unwrap_or(false);
    let count = v.get("track_count").and_then(Value::as_u64);
    t.extra = match (count, album) {
        (Some(n), true) => Some(format!("Album  ·  {n} songs")),
        (Some(n), false) => Some(format!("{n} songs")),
        (None, true) => Some("Album".into()),
        (None, false) => None,
    };
    Some(t)
}

fn user_from(v: &Value) -> Option<Track> {
    let mut t = Track::new(s(v, "username")?, s(v, "permalink_url")?, Source::SoundCloud, Kind::User);
    t.id = id_of(v);
    let mut bits = Vec::new();
    if let Some(n) = v.get("followers_count").and_then(Value::as_u64) {
        bits.push(format!("{} followers", fmt_count(n)));
    }
    if let Some(n) = v.get("track_count").and_then(Value::as_u64) {
        bits.push(format!("{} tracks", fmt_count(n)));
    }
    if let Some(city) = s(v, "city") {
        bits.push(city);
    }
    t.extra = (!bits.is_empty()).then(|| bits.join("  ·  "));
    Some(t)
}

fn collection(v: &Value) -> Vec<Value> {
    v.get("collection").and_then(Value::as_array).cloned().or_else(|| v.as_array().cloned()).unwrap_or_default()
}

impl Sc {
    fn http_get(&self, url: &str) -> Result<(u16, String), String> {
        crate::winhttp::get(
            url,
            UA,
            &[
                "Accept: application/json",
                "Origin: https://soundcloud.com",
                "Referer: https://soundcloud.com/",
            ],
        )
    }

    /// Get yt-dlp to (re)fetch SoundCloud's API key into its cache.
    fn refresh_key(&self) {
        let mut cmd = Command::new(&self.ytdlp);
        cmd.args(["--ignore-config", "--flat-playlist", "--dump-json", "--no-warnings"])
            .args(&self.extra)
            .args(["--", "scsearch1:music"])
            .env("PYTHONIOENCODING", "utf-8")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        crate::platform::hide_window(&mut cmd);
        let _ = cmd.status();
    }

    fn key(&self, refresh: bool) -> Option<String> {
        let mut cached = CLIENT_ID.lock().unwrap_or_else(|e| e.into_inner());
        if !refresh {
            if let Some(k) = cached.clone() {
                return Some(k);
            }
            if let Some(k) = read_cached_id() {
                *cached = Some(k.clone());
                return Some(k);
            }
        }
        self.refresh_key();
        *cached = read_cached_id();
        cached.clone()
    }

    fn get(&self, path: &str, query: &[(&str, String)]) -> Result<Value, String> {
        for attempt in 0..2 {
            let key = self
                .key(attempt == 1)
                .ok_or("couldn't get access to SoundCloud. Try Settings > Update yt-dlp, then search again.")?;
            let mut url = format!("{}{}?", api_base(), path);
            for (k, v) in query {
                url.push_str(&format!("{k}={}&", url_encode(v)));
            }
            url.push_str(&format!("client_id={key}"));
            let (status, body) = self.http_get(&url)?;
            match status {
                200 => return serde_json::from_str(&body).map_err(|_| "SoundCloud sent back something unexpected".to_string()),
                401 | 403 if attempt == 0 => continue, // stale key: refresh and retry once
                401 | 403 => return Err("SoundCloud refused the request. Try Settings > Update yt-dlp.".into()),
                404 => return Err("not found on SoundCloud (it may be private or deleted)".into()),
                429 => return Err("SoundCloud is limiting requests right now. Wait a minute and try again.".into()),
                0 => return Err("can't reach SoundCloud. Check your internet connection.".into()),
                other => return Err(format!("SoundCloud had a problem (error {other})")),
            }
        }
        Err("SoundCloud refused the request".into())
    }

    pub fn search_playlists(&self, q: &str, n: u32) -> Result<Vec<Track>, String> {
        let v = self.get("search/playlists", &[("q", q.into()), ("limit", n.to_string())])?;
        Ok(collection(&v).iter().filter_map(playlist_from).collect())
    }

    pub fn search_people(&self, q: &str, n: u32) -> Result<Vec<Track>, String> {
        let v = self.get("search/users", &[("q", q.into()), ("limit", n.to_string())])?;
        Ok(collection(&v).iter().filter_map(user_from).collect())
    }

    /// Full details for up to 50 tracks per request, keyed by id.
    pub fn tracks_by_ids(&self, ids: &[String]) -> HashMap<String, Track> {
        let mut out = HashMap::new();
        for chunk in ids.chunks(50) {
            if let Ok(v) = self.get("tracks", &[("ids", chunk.join(","))]) {
                for t in collection(&v).iter().filter_map(track_from) {
                    if let Some(id) = t.id.clone() {
                        out.insert(id, t);
                    }
                }
            }
        }
        out
    }

    /// The songs in a playlist, from its id or its page URL.
    pub fn playlist(&self, id: Option<&str>, url: &str) -> Result<Vec<Track>, String> {
        let v = match id {
            Some(id) => match self.get(&format!("playlists/{id}"), &[("representation", "full".into())]) {
                Ok(v) => v,
                Err(_) if !url.is_empty() => self.get("resolve", &[("url", url.into())])?,
                Err(e) => return Err(e),
            },
            None => self.get("resolve", &[("url", url.into())])?,
        };
        let raw = v.get("tracks").and_then(Value::as_array).cloned().unwrap_or_default();
        // SoundCloud only sends full details for the first few songs; fetch the rest in bulk.
        let missing: Vec<String> = raw.iter().filter(|t| s(t, "title").is_none()).filter_map(id_of).collect();
        let mut filled = if missing.is_empty() { HashMap::new() } else { self.tracks_by_ids(&missing) };
        Ok(raw
            .iter()
            .filter_map(|t| {
                if s(t, "title").is_some() {
                    return track_from(t);
                }
                let id = id_of(t)?;
                filled.remove(&id).or_else(|| {
                    let mut p = Track::new(
                        format!("SoundCloud track {id}"),
                        format!("https://api.soundcloud.com/tracks/{id}"),
                        Source::SoundCloud,
                        Kind::Track,
                    );
                    p.id = Some(id);
                    Some(p)
                })
            })
            .collect())
    }

    /// Fill in artist and length for songs that a profile page listed by title only.
    pub fn enrich(&self, items: &mut [Track]) {
        let ids: Vec<String> = items
            .iter()
            .filter(|t| t.kind == Kind::Track && t.source == Source::SoundCloud && t.uploader.is_none())
            .filter_map(|t| t.id.clone())
            .collect();
        if ids.is_empty() {
            return;
        }
        let details = self.tracks_by_ids(&ids);
        for t in items.iter_mut() {
            if let Some(d) = t.id.as_ref().and_then(|id| details.get(id)) {
                if t.uploader.is_none() {
                    t.uploader = d.uploader.clone();
                    t.uploader_url = d.uploader_url.clone();
                }
                if t.duration.is_none() {
                    t.duration = d.duration;
                }
            }
        }
    }
}
