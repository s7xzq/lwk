#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Source {
    YouTube,
    SoundCloud,
    Local,
    Web,
}

impl Source {
    pub fn label(self) -> &'static str {
        match self {
            Source::YouTube => "YouTube",
            Source::SoundCloud => "SoundCloud",
            Source::Local => "offline",
            Source::Web => "web",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Track,
    Playlist,
    User,
}

#[derive(Clone, Debug)]
pub struct Track {
    pub title: String,
    /// Web page URL, or a file path for local tracks.
    pub url: String,
    pub id: Option<String>,
    pub uploader: Option<String>,
    /// The uploader's page (used to open a SoundCloud artist's profile).
    pub uploader_url: Option<String>,
    pub duration: Option<f64>,
    pub source: Source,
    pub kind: Kind,
    /// Extra detail for playlists/profiles, e.g. "23 tracks" or "12.3K followers".
    pub extra: Option<String>,
}

impl Track {
    pub fn new(title: impl Into<String>, url: impl Into<String>, source: Source, kind: Kind) -> Track {
        Track {
            title: title.into(),
            url: url.into(),
            id: None,
            uploader: None,
            uploader_url: None,
            duration: None,
            source,
            kind,
            extra: None,
        }
    }
}

/// 1234 -> "1.2K", 2500000 -> "2.5M"
pub fn fmt_count(n: u64) -> String {
    match n {
        0..=999 => n.to_string(),
        1_000..=999_999 => format!("{:.1}K", n as f64 / 1e3).replace(".0K", "K"),
        _ => format!("{:.1}M", n as f64 / 1e6).replace(".0M", "M"),
    }
}

/// Percent-encode a value for a URL query string.
pub fn url_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Path segments of a SoundCloud URL, e.g. ["artist", "sets", "name"].
pub fn sc_segments(url: &str) -> Vec<String> {
    let rest = url.split_once("soundcloud.com/").map(|(_, r)| r).unwrap_or("");
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    rest.split('/').filter(|s| !s.is_empty()).map(String::from).collect()
}

const SC_RESERVED: &[&str] = &["discover", "search", "stream", "you", "charts", "upload", "pages", "jobs", "messages", "notifications", "settings", "terms-of-use", "stations", "mobile", "pro", "imprint"];

pub fn is_sc_url(url: &str) -> bool {
    url.contains("soundcloud.com/") && !url.contains("api.soundcloud.com") && !url.contains("api-v2.soundcloud.com")
}

pub fn is_sc_playlist_url(url: &str) -> bool {
    let seg = sc_segments(url);
    is_sc_url(url) && seg.len() >= 3 && seg[1] == "sets"
}

pub fn is_sc_profile_url(url: &str) -> bool {
    let seg = sc_segments(url);
    is_sc_url(url) && seg.len() == 1 && !SC_RESERVED.contains(&seg[0].as_str())
}

pub fn is_yt_playlist_url(url: &str) -> bool {
    (url.contains("youtube.com/") || url.contains("youtu.be/")) && url.contains("list=") && !url.contains("watch?v=") && !url.contains("youtu.be/")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotkeyAction {
    PlayPause,
    Next,
    Previous,
    VolumeUp,
    VolumeDown,
    Mute,
    Download,
}

pub fn fmt_time(secs: f64) -> String {
    if !secs.is_finite() || secs < 0.0 {
        return "--:--".into();
    }
    let s = secs as u64;
    let (h, m, s) = (s / 3600, (s % 3600) / 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn urls() {
        assert!(is_sc_playlist_url("https://soundcloud.com/artist/sets/chill-mix"));
        assert!(is_sc_profile_url("https://soundcloud.com/artist"));
        assert!(is_sc_profile_url("https://soundcloud.com/artist/"));
        assert!(!is_sc_profile_url("https://soundcloud.com/artist/track-name"));
        assert!(!is_sc_profile_url("https://soundcloud.com/discover"));
        assert!(is_yt_playlist_url("https://www.youtube.com/playlist?list=PL123"));
        assert!(!is_yt_playlist_url("https://www.youtube.com/watch?v=x&list=PL123"));
        assert_eq!(fmt_count(1234), "1.2K");
        assert_eq!(fmt_count(2_000_000), "2M");
        assert_eq!(url_encode("lo fi&x"), "lo%20fi%26x");
    }
}
