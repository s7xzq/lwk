use crate::types::{HotkeyAction, Source};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

pub const DEFAULT_CONFIG: &str = r#"# lowkey settings. Edit, save, then restart lowkey.
# Lines starting with # are ignored.

# Where downloaded MP3s go. Leave blank for your Music\lowkey folder.
music_dir =

# Search: how many results to show, and the default site (youtube or soundcloud).
search_results = 20
default_source = youtube

# CPU priority for lowkey and its player: idle, below_normal, normal, above_normal.
# below_normal keeps it out of your game's way. If audio ever crackles during a
# very CPU-heavy game, change this to normal.
priority = below_normal

# Windows Efficiency Mode (EcoQoS): steers lowkey onto efficiency cores, avoids
# raising the system timer tick rate, and lowers memory priority while gaming.
efficiency_mode = on

# Hide the window to the Windows system tray when minimized (zero taskbar/DWM
# overhead while gaming). Left-click the tray icon to show or hide.
minimize_to_tray = on

# Seconds of a stream to buffer ahead. Most songs fit fully in 300, so each song
# downloads in one quick burst and then the network stays quiet while it plays.
# If you ever notice a ping spike right as a new song starts, lower this to 30.
buffer_secs = 300

# MP3 quality for downloads: 0 = best VBR (~245 kbps) ... 9 = smallest, or e.g. 320K.
mp3_quality = 0

# Cap download speed so downloads never hog your connection, e.g. 2M or 500K.
# Blank = no cap.
download_speed_limit =

# Global hotkeys (they work while you're in a game). Set any of them to none to
# turn it off. Examples: ctrl+alt+p, ctrl+shift+f9, alt+=, ctrl+alt+pageup
media_keys = on
hotkey_play_pause = ctrl+alt+p
hotkey_next = ctrl+alt+n
hotkey_previous = ctrl+alt+b
hotkey_volume_up = ctrl+alt+=
hotkey_volume_down = ctrl+alt+-
hotkey_mute = none
hotkey_download = ctrl+alt+d

# Advanced: extra arguments passed to yt-dlp (e.g. --cookies-from-browser firefox)
# and to mpv (e.g. --audio-device=wasapi/{device-id}).
ytdlp_extra_args =
mpv_extra_args =
"#;

pub struct Config {
    pub music_dir: PathBuf,
    pub search_results: u32,
    pub default_source: Source,
    pub priority: String,
    pub efficiency_mode: bool,
    pub minimize_to_tray: bool,
    pub buffer_secs: u32,
    pub mp3_quality: String,
    pub download_speed_limit: String,
    pub media_keys: bool,
    pub hotkeys: Vec<(HotkeyAction, String)>,
    pub ytdlp_extra_args: Vec<String>,
    pub mpv_extra_args: Vec<String>,
    pub path: PathBuf,
}

pub fn home_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn parse_kv(text: &str) -> HashMap<String, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut map = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            map.insert(k.trim().to_lowercase(), v.trim().to_string());
        }
    }
    map
}

/// Split a string into arguments, honouring "double quotes".
pub fn split_args(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_q = false;
    let mut has = false;
    for ch in s.chars() {
        match ch {
            '"' => {
                in_q = !in_q;
                has = true;
            }
            c if c.is_whitespace() && !in_q => {
                if has {
                    out.push(std::mem::take(&mut cur));
                    has = false;
                }
            }
            c => {
                cur.push(c);
                has = true;
            }
        }
    }
    if has {
        out.push(cur);
    }
    out
}

pub fn load(dir: &Path) -> Config {
    let path = dir.join("lowkey.conf");
    let text = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(_) => {
            let _ = fs::write(&path, DEFAULT_CONFIG.replace('\n', "\r\n"));
            DEFAULT_CONFIG.to_string()
        }
    };
    // Defaults first, then the user's file on top (so new keys get defaults).
    let mut m = parse_kv(DEFAULT_CONFIG);
    m.extend(parse_kv(&text));
    let get = |k: &str| m.get(k).cloned().unwrap_or_default();

    let music_dir = match get("music_dir") {
        s if s.is_empty() => home_dir().join("Music").join("lowkey"),
        s => PathBuf::from(s.trim_matches('"')),
    };
    let hotkeys = [
        (HotkeyAction::PlayPause, "hotkey_play_pause"),
        (HotkeyAction::Next, "hotkey_next"),
        (HotkeyAction::Previous, "hotkey_previous"),
        (HotkeyAction::VolumeUp, "hotkey_volume_up"),
        (HotkeyAction::VolumeDown, "hotkey_volume_down"),
        (HotkeyAction::Mute, "hotkey_mute"),
        (HotkeyAction::Download, "hotkey_download"),
    ]
    .into_iter()
    .map(|(a, k)| (a, get(k)))
    .collect();

    Config {
        music_dir,
        search_results: get("search_results").parse().unwrap_or(20).clamp(1, 100),
        default_source: if get("default_source").to_lowercase().starts_with("sound") {
            Source::SoundCloud
        } else {
            Source::YouTube
        },
        priority: get("priority").to_lowercase(),
        efficiency_mode: !matches!(get("efficiency_mode").to_lowercase().as_str(), "off" | "no" | "false" | "0" | "none"),
        minimize_to_tray: !matches!(get("minimize_to_tray").to_lowercase().as_str(), "off" | "no" | "false" | "0" | "none"),
        buffer_secs: get("buffer_secs").parse().unwrap_or(300).clamp(5, 3600),
        mp3_quality: match get("mp3_quality") {
            s if s.is_empty() => "0".into(),
            s => s,
        },
        download_speed_limit: get("download_speed_limit"),
        media_keys: !matches!(get("media_keys").to_lowercase().as_str(), "off" | "no" | "false" | "0" | "none"),
        hotkeys,
        ytdlp_extra_args: split_args(&get("ytdlp_extra_args")),
        mpv_extra_args: split_args(&get("mpv_extra_args")),
        path,
    }
}

/// Small bits of state remembered between runs.
pub struct State {
    pub volume: f64,
    pub repeat: u8, // 0 = off, 1 = all, 2 = one
    pub setup_prompted: bool,
    pub mpv_path: Option<PathBuf>,
    path: PathBuf,
}

impl State {
    pub fn load(dir: &Path) -> State {
        let path = dir.join("lowkey.state");
        let m = parse_kv(&fs::read_to_string(&path).unwrap_or_default());
        let repeat = match m.get("repeat").map(String::as_str) {
            Some("all") | Some("1") => 1,
            Some("one") | Some("2") => 2,
            _ => 0,
        };
        State {
            volume: m.get("volume").and_then(|v| v.parse().ok()).unwrap_or(70.0f64).clamp(0.0, 100.0),
            repeat,
            setup_prompted: m.get("setup_prompted").map(|v| v == "1").unwrap_or(false),
            mpv_path: m.get("mpv_path").filter(|v| !v.is_empty()).map(PathBuf::from),
            path,
        }
    }

    pub fn save(&self) {
        let rep = match self.repeat {
            1 => "all",
            2 => "one",
            _ => "off",
        };
        let _ = fs::write(
            &self.path,
            format!(
                "volume = {}\nrepeat = {}\nsetup_prompted = {}\nmpv_path = {}\n",
                self.volume.round() as u32,
                rep,
                self.setup_prompted as u8,
                self.mpv_path.as_ref().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()
            ),
        );
    }
}
