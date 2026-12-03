//! Global hotkeys (Windows): work even while a game has focus.
//! Uses RegisterHotKey on one sleeping thread, so it costs nothing until pressed.

use crate::types::HotkeyAction;

pub struct Binding {
    pub action: HotkeyAction,
    pub mods: u32,
    pub vk: u32,
    pub name: String,
}

const MOD_ALT: u32 = 0x1;
const MOD_CONTROL: u32 = 0x2;
const MOD_SHIFT: u32 = 0x4;
const MOD_WIN: u32 = 0x8;

fn split_plus(s: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut cur = String::new();
    for ch in s.chars() {
        if ch == '+' && !cur.is_empty() {
            parts.push(std::mem::take(&mut cur));
        } else {
            cur.push(ch);
        }
    }
    if !cur.is_empty() {
        parts.push(cur);
    }
    parts
}

fn vk_from_name(k: &str) -> Option<u32> {
    let b = k.as_bytes();
    if b.len() == 1 {
        let c = b[0];
        return match c {
            b'a'..=b'z' => Some(0x41 + (c - b'a') as u32),
            b'0'..=b'9' => Some(0x30 + (c - b'0') as u32),
            b'=' | b'+' => Some(0xBB),
            b'-' => Some(0xBD),
            b',' => Some(0xBC),
            b'.' => Some(0xBE),
            b'/' => Some(0xBF),
            b';' => Some(0xBA),
            b'`' => Some(0xC0),
            b'[' => Some(0xDB),
            b'\\' => Some(0xDC),
            b']' => Some(0xDD),
            b'\'' => Some(0xDE),
            _ => None,
        };
    }
    if let Some(n) = k.strip_prefix('f').and_then(|n| n.parse::<u32>().ok()) {
        if (1..=24).contains(&n) {
            return Some(0x70 + n - 1);
        }
    }
    if let Some(n) = k.strip_prefix("num").and_then(|n| n.parse::<u32>().ok()) {
        if n <= 9 {
            return Some(0x60 + n);
        }
    }
    Some(match k {
        "space" => 0x20,
        "tab" => 0x09,
        "pageup" | "pgup" => 0x21,
        "pagedown" | "pgdn" => 0x22,
        "end" => 0x23,
        "home" => 0x24,
        "left" => 0x25,
        "up" => 0x26,
        "right" => 0x27,
        "down" => 0x28,
        "insert" | "ins" => 0x2D,
        "delete" | "del" => 0x2E,
        "pause" => 0x13,
        "scrolllock" => 0x91,
        "plus" | "equals" => 0xBB,
        "minus" => 0xBD,
        "num+" | "numplus" | "add" => 0x6B,
        "num-" | "numminus" | "subtract" => 0x6D,
        "num*" | "multiply" => 0x6A,
        "num/" | "divide" => 0x6F,
        "media_play_pause" | "mediaplay" => 0xB3,
        "media_next" | "medianext" => 0xB0,
        "media_previous" | "media_prev" | "mediaprev" => 0xB1,
        "media_stop" | "mediastop" => 0xB2,
        "media_mute" | "mediamute" | "volume_mute" => 0xAD,
        _ => return None,
    })
}

/// Parse "ctrl+alt+p". Ok(None) means the hotkey is turned off.
pub fn parse(spec: &str) -> Result<Option<(u32, u32)>, String> {
    let s = spec.trim().to_lowercase();
    if s.is_empty() || matches!(s.as_str(), "none" | "off" | "disabled") {
        return Ok(None);
    }
    let mut mods = 0;
    let mut key = None;
    for p in split_plus(&s) {
        match p.trim() {
            "ctrl" | "control" => mods |= MOD_CONTROL,
            "alt" => mods |= MOD_ALT,
            "shift" => mods |= MOD_SHIFT,
            "win" | "super" | "meta" => mods |= MOD_WIN,
            k => {
                if key.is_some() {
                    return Err(format!("hotkey '{spec}' has more than one key"));
                }
                key = Some(vk_from_name(k).ok_or_else(|| format!("unknown key '{k}' in hotkey '{spec}'"))?);
            }
        }
    }
    key.map(|k| Some((mods, k))).ok_or_else(|| format!("hotkey '{spec}' has no key"))
}

/// "ctrl+alt+p" -> "Ctrl+Alt+P"
pub fn pretty(spec: &str) -> String {
    split_plus(&spec.trim().to_lowercase())
        .iter()
        .map(|p| match p.as_str() {
            "ctrl" | "control" => "Ctrl".to_string(),
            "alt" => "Alt".to_string(),
            "shift" => "Shift".to_string(),
            "win" | "super" | "meta" => "Win".to_string(),
            "pageup" | "pgup" => "PgUp".to_string(),
            "pagedown" | "pgdn" => "PgDn".to_string(),
            k if k.len() == 1 => k.to_uppercase(),
            k => {
                let mut c = k.chars();
                c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
            }
        })
        .collect::<Vec<_>>()
        .join("+")
}

pub fn bindings(cfg: &crate::config::Config) -> (Vec<Binding>, Vec<String>) {
    let mut out = Vec::new();
    let mut errors = Vec::new();
    for (action, spec) in &cfg.hotkeys {
        match parse(spec) {
            Ok(Some((mods, vk))) => out.push(Binding { action: *action, mods, vk, name: spec.clone() }),
            Ok(None) => {}
            Err(e) => errors.push(e),
        }
    }
    if cfg.media_keys {
        for (action, vk, name) in [
            (HotkeyAction::PlayPause, 0xB3, "media play/pause"),
            (HotkeyAction::Next, 0xB0, "media next"),
            (HotkeyAction::Previous, 0xB1, "media previous"),
        ] {
            out.push(Binding { action, mods: 0, vk, name: name.into() });
        }
    }
    (out, errors)
}

/// Registers the hotkeys and returns the names of any that another app already owns.
pub fn start(binds: Vec<Binding>, on_key: impl Fn(HotkeyAction) + Send + 'static) -> Vec<String> {
    let (rtx, rrx) = std::sync::mpsc::channel();
    std::thread::spawn(move || unsafe {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, MOD_NOREPEAT};
        use windows_sys::Win32::UI::WindowsAndMessaging::{GetMessageW, MSG, WM_HOTKEY};
        let mut failed = Vec::new();
        for (i, b) in binds.iter().enumerate() {
            let repeat_ok = matches!(b.action, HotkeyAction::VolumeUp | HotkeyAction::VolumeDown);
            let mods = b.mods | if repeat_ok { 0 } else { MOD_NOREPEAT };
            if RegisterHotKey(std::ptr::null_mut(), (i + 1) as i32, mods, b.vk) == 0 {
                failed.push(b.name.clone());
            }
        }
        let _ = rtx.send(failed);
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            if msg.message == WM_HOTKEY {
                let id = msg.wParam;
                if id >= 1 && id <= binds.len() {
                    on_key(binds[id - 1].action);
                }
            }
        }
    });
    rrx.recv_timeout(std::time::Duration::from_secs(2)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::parse;
    #[test]
    fn parses() {
        assert_eq!(parse("ctrl+alt+p").unwrap(), Some((0x3, 0x50)));
        assert_eq!(parse("Ctrl+Alt+=").unwrap(), Some((0x3, 0xBB)));
        assert_eq!(parse("ctrl+alt+-").unwrap(), Some((0x3, 0xBD)));
        assert_eq!(parse("ctrl+alt++").unwrap(), Some((0x3, 0xBB)));
        assert_eq!(parse("shift+f9").unwrap(), Some((0x4, 0x78)));
        assert_eq!(parse("none").unwrap(), None);
        assert!(parse("ctrl+banana").is_err());
        assert_eq!(super::pretty("ctrl+alt+p"), "Ctrl+Alt+P");
        assert_eq!(super::pretty("ctrl+alt+="), "Ctrl+Alt+=");
    }
}
