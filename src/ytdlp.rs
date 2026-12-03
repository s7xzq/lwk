//! Search and MP3 downloads, both done by running yt-dlp. These run on
//! background threads and only while you're actually searching/downloading.

use crate::types::{is_sc_playlist_url, is_sc_profile_url, is_yt_playlist_url, sc_segments, url_encode, Kind, Source, Track};
use serde_json::Value;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub fn is_url(s: &str) -> bool {
    let s = s.trim();
    s.starts_with("http://") || s.starts_with("https://")
}

fn base_cmd(ytdlp: &Path) -> Command {
    let mut cmd = Command::new(ytdlp);
    cmd.env("PYTHONIOENCODING", "utf-8").env("PYTHONUTF8", "1");
    cmd.stdin(Stdio::null());
    crate::platform::hide_window(&mut cmd);
    cmd
}

fn bg_cmd(ytdlp: &Path) -> Command {
    let mut cmd = Command::new(ytdlp);
    cmd.env("PYTHONIOENCODING", "utf-8").env("PYTHONUTF8", "1");
    cmd.stdin(Stdio::null());
    crate::platform::hide_window_idle(&mut cmd);
    cmd
}

fn error_from(stderr: &str) -> String {
    let errs: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("ERROR"))
        .collect();
    let msg = match errs.last() {
        Some(e) => e.to_string(),
        None => stderr.lines().map(str::trim).filter(|l| !l.is_empty()).last().unwrap_or("yt-dlp failed").to_string(),
    };
    let msg = msg.trim_start_matches("ERROR:").trim().to_string();
    let lower = msg.to_lowercase();
    let is_http_err = lower.contains("http error");
    if !is_http_err
        && [
            "getaddrinfo",
            "timed out",
            "connection refused",
            "connection reset",
            "connection aborted",
            "failed to establish a new connection",
            "network is unreachable",
            "name or service",
            "failed to resolve",
        ]
        .iter()
        .any(|k| lower.contains(k))
    {
        return "can't reach the site. Check your internet connection.".into();
    }
    if lower.contains("sign in to confirm") || lower.contains("not a bot") {
        return "YouTube is asking for a sign-in check. Open Settings > Update yt-dlp; if it keeps happening, add --cookies-from-browser firefox (or chrome) to ytdlp_extra_args in lowkey.conf".into();
    }
    msg.chars().take(220).collect()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SearchKind {
    Tracks,
    Playlists,
    People,
}

/// Run yt-dlp in "flat" mode (just the list, no stream lookups) and parse it.
fn flat_list(ytdlp: &Path, target: &str, start: usize, end: usize, extra: &[String]) -> Result<Vec<Track>, String> {
    let out = base_cmd(ytdlp)
        .args(["--ignore-config", "--flat-playlist", "--dump-json", "--no-progress"])
        .args(["--playlist-start", &start.to_string(), "--playlist-end", &end.to_string()])
        .args(extra)
        .arg("--")
        .arg(target)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("couldn't run yt-dlp: {e}"))?;
    let tracks: Vec<Track> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|v| track_from_json(&v))
        .collect();
    if tracks.is_empty() && !out.status.success() {
        return Err(error_from(&String::from_utf8_lossy(&out.stderr)));
    }
    Ok(tracks)
}

/// Search with yt-dlp: YouTube songs/playlists, SoundCloud tracks, or the
/// contents of a pasted link. (SoundCloud playlist/people search is in sc.rs.)
pub fn search(ytdlp: &Path, query: &str, source: Source, kind: SearchKind, n: u32, extra: &[String]) -> Result<Vec<Track>, String> {
    let q = query.trim();
    let n = n as usize;
    if is_url(q) {
        return flat_list(ytdlp, q, 1, 300, extra);
    }
    match (source, kind) {
        (Source::SoundCloud, _) => flat_list(ytdlp, &format!("scsearch{n}:{q}"), 1, n, extra),
        (_, SearchKind::Playlists) => {
            // YouTube's own search page, filtered to playlists.
            let url = format!("https://www.youtube.com/results?search_query={}&sp=EgIQAw%253D%253D", url_encode(q));
            Ok(flat_list(ytdlp, &url, 1, n, extra)?.into_iter().filter(|t| t.kind == Kind::Playlist).collect())
        }
        _ => flat_list(ytdlp, &format!("ytsearch{n}:{q}"), 1, n, extra),
    }
}

/// Items `start..=end` of a playlist or a profile page (e.g. .../likes).
pub fn list(ytdlp: &Path, url: &str, start: usize, end: usize, extra: &[String]) -> Result<Vec<Track>, String> {
    flat_list(ytdlp, url, start, end, extra)
}

fn s(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(Value::as_str).filter(|x| !x.is_empty()).map(String::from)
}

/// "https://soundcloud.com/artist/some-track-name" -> "Some Track Name"
fn title_from_url(url: &str) -> Option<String> {
    let last = sc_segments(url).pop()?;
    if last.chars().all(|c| c.is_ascii_digit()) {
        return Some(format!("SoundCloud track {last}"));
    }
    let words: Vec<String> = last
        .split(['-', '_'])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut c = w.chars();
            c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
        })
        .collect();
    (!words.is_empty()).then(|| words.join(" "))
}

pub fn track_from_json(v: &Value) -> Option<Track> {
    let id = s(v, "id").or_else(|| v.get("id").and_then(Value::as_u64).map(|n| n.to_string()));
    let ie = s(v, "ie_key").or_else(|| s(v, "extractor_key")).unwrap_or_default().to_lowercase();
    let mut url = s(v, "webpage_url").or_else(|| s(v, "url")).unwrap_or_default();
    if !is_url(&url) {
        match (&id, ie.contains("youtube")) {
            (Some(id), true) => url = format!("https://www.youtube.com/watch?v={id}"),
            _ => return None,
        }
    }
    let source = if ie.contains("youtube") || url.contains("youtube.com") || url.contains("youtu.be") {
        Source::YouTube
    } else if ie.contains("soundcloud") || url.contains("soundcloud.com") {
        Source::SoundCloud
    } else {
        Source::Web
    };
    let kind = if is_yt_playlist_url(&url) || ie.contains("youtubetab") && url.contains("list=") {
        Kind::Playlist
    } else if is_sc_playlist_url(&url) {
        Kind::Playlist
    } else if is_sc_profile_url(&url) {
        Kind::User
    } else {
        Kind::Track
    };
    let title = s(v, "title")
        .or_else(|| s(v, "fulltitle"))
        .or_else(|| if source == Source::SoundCloud { title_from_url(&url) } else { None })
        .unwrap_or_else(|| url.clone());
    let count = v.get("playlist_count").and_then(Value::as_u64);
    Some(Track {
        title,
        uploader: s(v, "channel").or_else(|| s(v, "uploader")).or_else(|| s(v, "artist")),
        uploader_url: s(v, "uploader_url").or_else(|| s(v, "channel_url")),
        duration: v.get("duration").and_then(Value::as_f64).filter(|d| *d > 0.0),
        extra: if kind == Kind::Playlist { count.map(|n| format!("{n} songs")) } else { None },
        id,
        url,
        source,
        kind,
    })
}

/// A direct audio-stream link for a page URL, resolved ahead of time so the
/// next song starts instantly instead of waiting for yt-dlp at the switch.
pub struct Resolved {
    pub url: String,
    pub headers: Vec<String>,
    pub at: std::time::Instant,
}

pub fn resolve(ytdlp: &Path, page_url: &str, extra: &[String]) -> Result<Resolved, String> {
    let out = bg_cmd(ytdlp)
        .args(["--ignore-config", "-J", "--no-playlist", "--no-warnings", "-f", "bestaudio/best"])
        .args(extra)
        .arg("--")
        .arg(page_url)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("couldn't run yt-dlp: {e}"))?;
    let v: Value = serde_json::from_slice(&out.stdout).map_err(|_| error_from(&String::from_utf8_lossy(&out.stderr)))?;
    let fmt = if v.get("url").is_some() {
        &v
    } else {
        v.get("requested_formats").and_then(|r| r.get(0)).ok_or("no audio stream")?
    };
    let url = s(fmt, "url").filter(|u| is_url(u)).ok_or("no audio stream")?;
    let headers = fmt
        .get("http_headers")
        .or_else(|| v.get("http_headers"))
        .and_then(Value::as_object)
        .map(|m| m.iter().filter_map(|(k, v)| v.as_str().map(|v| format!("{k}: {v}"))).collect())
        .unwrap_or_default();
    Ok(Resolved { url, headers, at: std::time::Instant::now() })
}

pub struct DownloadOpts {
    pub ytdlp: PathBuf,
    pub ffmpeg: Option<PathBuf>,
    pub out_dir: PathBuf,
    pub quality: String,
    pub rate_limit: String,
    pub extra: Vec<String>,
}

/// Find an already-downloaded file for a track id ("Title [id].mp3").
pub fn find_by_id(dir: &Path, id: &str) -> Option<PathBuf> {
    let tag = format!("[{id}]");
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().map(|e| e.eq_ignore_ascii_case("mp3")).unwrap_or(false))
        .filter(|p| p.file_stem().map(|s| s.to_string_lossy().ends_with(&tag)).unwrap_or(false))
        .max_by_key(|p| p.metadata().and_then(|m| m.modified()).ok())
}

/// Remove leftover thumbnail or partial files for a failed download.
fn cleanup_failed(dir: &Path, id: Option<&str>) {
    let Some(id) = id else { return };
    let tag = format!("[{id}]");
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for p in rd.flatten().map(|e| e.path()) {
        let is_temp = p
            .extension()
            .map(|e| {
                ["jpg", "jpeg", "png", "webp", "part", "ytdl"]
                    .iter()
                    .any(|x| e.eq_ignore_ascii_case(x))
            })
            .unwrap_or(false);
        if is_temp && p.file_stem().map(|s| s.to_string_lossy().contains(&tag)).unwrap_or(false) {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn download_once(
    o: &DownloadOpts,
    t: &Track,
    fmt: &str,
    restrict_names: bool,
    progress: &mut impl FnMut(f32, &'static str),
) -> Result<PathBuf, String> {
    let template = o.out_dir.join(if t.id.is_some() { "%(title).150B [%(id)s].%(ext)s" } else { "%(title).150B.%(ext)s" });
    let mut cmd = bg_cmd(&o.ytdlp);
    cmd.args(["--ignore-config", "--no-playlist", "--newline", "--no-mtime", "--windows-filenames"])
        .args(["--retries", "3", "--fragment-retries", "5", "--extractor-retries", "3"])
        .args(["-f", fmt, "-x", "--audio-format", "mp3", "--audio-quality", &o.quality])
        .args(["--embed-metadata", "--embed-thumbnail"])
        .arg("-o")
        .arg(&template);
    if restrict_names {
        cmd.arg("--restrict-filenames");
    }
    if let Some(dir) = o.ffmpeg.as_ref().and_then(|f| f.parent()) {
        // The folder, so yt-dlp also finds ffprobe next to ffmpeg.
        cmd.arg("--ffmpeg-location").arg(dir);
    }
    if !o.rate_limit.trim().is_empty() {
        cmd.args(["-r", o.rate_limit.trim()]);
    }
    cmd.args(&o.extra).arg("--").arg(&t.url);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| format!("couldn't run yt-dlp: {e}"))?;
    let stderr = child.stderr.take();
    let err_thread = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(e) = stderr {
            for line in BufReader::new(e).lines().map_while(Result::ok) {
                s.push_str(&line);
                s.push('\n');
            }
        }
        s
    });

    let mut dest: Option<PathBuf> = None;
    if let Some(out) = child.stdout.take() {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            let line = line.trim();
            if line.starts_with("[download]") {
                if let Some(tok) = line.split_whitespace().find(|w| w.ends_with('%')) {
                    if let Ok(p) = tok.trim_end_matches('%').parse::<f32>() {
                        progress(p, "downloading");
                    }
                }
            } else if let Some(rest) = line.strip_prefix("[ExtractAudio] Destination:") {
                dest = Some(PathBuf::from(rest.trim()));
                progress(100.0, "converting");
            } else if line.starts_with("[EmbedThumbnail]") || line.starts_with("[Metadata]") {
                progress(100.0, "tagging");
            }
        }
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    let stderr = err_thread.join().unwrap_or_default();

    // The [id] in the filename makes the result easy to find, even if a
    // non-essential step (like embedding cover art) reported an error.
    if let Some(id) = &t.id {
        if let Some(p) = find_by_id(&o.out_dir, id) {
            return Ok(p);
        }
    }
    if let Some(p) = dest.filter(|p| p.exists()) {
        return Ok(p);
    }
    if status.success() {
        Err("finished, but couldn't find the MP3".into())
    } else {
        Err(error_from(&stderr))
    }
}

pub fn download(o: &DownloadOpts, t: &Track, mut progress: impl FnMut(f32, &'static str)) -> Result<PathBuf, String> {
    std::fs::create_dir_all(&o.out_dir).map_err(|e| format!("can't create {}: {e}", o.out_dir.display()))?;
    match download_once(o, t, "bestaudio/best", false, &mut progress) {
        Ok(p) => Ok(p),
        Err(first_err) => {
            // Retry with ASCII-safe filenames if Windows rejected special characters (Errno 22).
            if first_err.to_lowercase().contains("invalid argument") || first_err.contains("Errno 22") {
                if let Ok(p) = download_once(o, t, "bestaudio/best", true, &mut progress) {
                    return Ok(p);
                }
            }
            // Some SoundCloud tracks fail on HLS fragments in yt-dlp even though
            // they play fine in mpv. Retry once preferring a direct HTTP stream.
            if t.source == Source::SoundCloud {
                if let Ok(p) = download_once(o, t, "bestaudio[protocol!=m3u8_native]/bestaudio/best", true, &mut progress) {
                    return Ok(p);
                }
            }
            cleanup_failed(&o.out_dir, t.id.as_deref());
            Err(first_err)
        }
    }
}

pub fn update(ytdlp: &Path) -> String {
    match base_cmd(ytdlp).arg("-U").stdout(Stdio::piped()).stderr(Stdio::piped()).output() {
        Ok(o) => {
            let all = format!("{}\n{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr));
            let last = all.lines().map(str::trim).filter(|l| !l.is_empty()).last().unwrap_or("done").to_string();
            format!("yt-dlp: {}", last.trim_start_matches("ERROR:").trim())
        }
        Err(e) => format!("couldn't run yt-dlp: {e}"),
    }
}
