//! Finding (and on Windows, offering to install) the free tools lowkey drives:
//! mpv (playback), yt-dlp (YouTube/SoundCloud), ffmpeg (MP3 conversion) and
//! Deno (yt-dlp needs it to solve YouTube's JavaScript challenges).

use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

#[derive(Default)]
pub struct Tools {
    pub mpv: Option<PathBuf>,
    pub libmpv: Option<PathBuf>,
    pub ytdlp: Option<PathBuf>,
    pub ffmpeg: Option<PathBuf>,
    pub deno: Option<PathBuf>,
}

static ORIGINAL_PATH: OnceLock<OsString> = OnceLock::new();

const EXE: &str = ".exe";

fn candidate_dirs(exe_dir: &Path) -> Vec<PathBuf> {
    let mut v = vec![exe_dir.to_path_buf(), exe_dir.join("bin")];
    let var = |k: &str| env::var_os(k).map(PathBuf::from);
    if let Some(la) = var("LOCALAPPDATA") {
        v.push(la.join(r"Microsoft\WinGet\Links"));
        v.push(la.join(r"Programs\mpv"));
    }
    for k in ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"] {
        if let Some(p) = var(k) {
            v.push(p.join("mpv"));
        }
    }
    if let Some(up) = var("USERPROFILE") {
        v.push(up.join(r"scoop\shims"));
        v.push(up.join(r".deno\bin"));
    }
    if let Some(pd) = var("ProgramData") {
        v.push(pd.join(r"chocolatey\bin"));
    }
    v
}

/// Windows only: PATH as stored in the registry right now, which includes
/// anything an installer added after lowkey started.
fn registry_path() -> Vec<PathBuf> {
    match powershell("[Environment]::GetEnvironmentVariable('Path','Machine') + ';' + [Environment]::GetEnvironmentVariable('Path','User')") {
        Some(out) => env::split_paths(&OsString::from(out.trim().to_string())).collect(),
        None => Vec::new(),
    }
}

/// Windows only: folders of installed programs whose name contains `name`,
/// read from the registry (Add/Remove Programs and App Paths). Catches
/// installers that put a tool in their own folder without touching PATH.
fn installed_dirs(name: &str) -> Vec<PathBuf> {
    let script = format!(
        r#"$k = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*','HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*','HKCU:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*'
Get-ItemProperty $k -ErrorAction SilentlyContinue | Where-Object {{ $_.DisplayName -like '*{name}*' }} | ForEach-Object {{ $_.InstallLocation; if ($_.DisplayIcon) {{ Split-Path ($_.DisplayIcon -replace '"','' -replace ',\d+$','') }} }}
foreach ($a in 'HKLM:','HKCU:') {{ $p = (Get-ItemProperty "$a\SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\{name}.exe" -ErrorAction SilentlyContinue).'(default)'; if ($p) {{ Split-Path ($p -replace '"','') }} }}"#
    );
    match powershell(&script) {
        Some(out) => out
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(PathBuf::from)
            .collect(),
        None => Vec::new(),
    }
}

/// Run a PowerShell script passed base64-encoded (-EncodedCommand), so quotes
/// in it survive Windows command-line parsing intact.
fn powershell(script: &str) -> Option<String> {
    const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes: Vec<u8> = script.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    let mut enc = String::new();
    for c in bytes.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                enc.push(B64[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                enc.push('=');
            }
        }
    }
    let mut cmd = std::process::Command::new("powershell");
    cmd.args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &enc]);
    crate::platform::hide_window(&mut cmd);
    cmd.output().ok().map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
}

/// Rebuild PATH as: lowkey's folder + common install folders + extras + original PATH.
/// Children (mpv, yt-dlp) inherit it, so yt-dlp can find Deno and ffmpeg too.
pub fn set_path(exe_dir: &Path, extra: &[PathBuf]) {
    let orig = ORIGINAL_PATH.get_or_init(|| env::var_os("PATH").unwrap_or_default());
    let mut dirs: Vec<PathBuf> = Vec::new();
    for d in candidate_dirs(exe_dir).into_iter().chain(extra.iter().cloned()).chain(env::split_paths(orig)) {
        if d.as_os_str().is_empty() || dirs.contains(&d) {
            continue;
        }
        if d.is_dir() {
            dirs.push(d);
        }
    }
    if let Ok(joined) = env::join_paths(dirs) {
        env::set_var("PATH", joined);
    }
}

fn find(name: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    env::split_paths(&path).map(|d| d.join(format!("{name}{EXE}"))).find(|p| p.is_file())
}

/// `cached_mpv`: where mpv was found last time (its installer doesn't use PATH).
pub fn find_all(exe_dir: &Path, cached_mpv: Option<&Path>) -> Tools {
    let mut t = Tools {
        mpv: find("mpv").or_else(|| cached_mpv.filter(|p| p.is_file()).map(Path::to_path_buf)),
        libmpv: None,
        ytdlp: find("yt-dlp"),
        ffmpeg: find("ffmpeg"),
        deno: find("deno"),
    };
    if t.mpv.is_none() {
        // mpv's installer uses its own folder; ask Windows where it went.
        t.mpv = installed_dirs("mpv").into_iter().map(|d| d.join("mpv.exe")).find(|p| p.is_file());
    }
    t.libmpv = crate::libmpv::find_dll(exe_dir, t.mpv.as_deref());
    // Make sure each tool's own folder is on PATH for the others.
    let dirs: Vec<PathBuf> = [&t.mpv, &t.ytdlp, &t.ffmpeg, &t.deno]
        .iter()
        .filter_map(|p| p.as_ref().and_then(|p| p.parent().map(Path::to_path_buf)))
        .collect();
    set_path(exe_dir, &dirs);
    t
}

pub struct Need {
    pub name: &'static str,
    pub why: &'static str,
    pub winget: &'static str,
    pub required: bool,
}

pub fn missing(t: &Tools) -> Vec<Need> {
    let mut v = Vec::new();
    if t.mpv.is_none() && t.libmpv.is_none() {
        v.push(Need { name: "mpv", why: "plays the audio", winget: "shinchiro.mpv", required: true });
    }
    if t.ytdlp.is_none() {
        v.push(Need { name: "yt-dlp", why: "searches and streams YouTube and SoundCloud", winget: "yt-dlp.yt-dlp", required: true });
    }
    if t.deno.is_none() {
        v.push(Need { name: "Deno", why: "yt-dlp needs it to unlock YouTube streams", winget: "DenoLand.Deno", required: false });
    }
    if t.ffmpeg.is_none() {
        v.push(Need { name: "ffmpeg", why: "turns downloads into MP3s", winget: "Gyan.FFmpeg", required: false });
    }
    v
}

/// Install one package with winget, hidden. Ok(()) also covers "already installed".
pub fn winget_install(id: &str) -> Result<(), String> {
    let mut cmd = std::process::Command::new("winget");
    cmd.args(["install", "--id", id, "-e", "--accept-source-agreements", "--accept-package-agreements"])
        .stdin(std::process::Stdio::null());
    crate::platform::hide_window(&mut cmd);
    let out = cmd.output().map_err(|_| "winget isn't available on this PC".to_string())?;
    // 0x8A15002B: already installed, nothing to upgrade.
    if out.status.success() || out.status.code() == Some(0x8A15002Bu32 as i32) {
        return Ok(());
    }
    let combined = format!("{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let last = combined
        .lines()
        .map(|l| l.trim().trim_matches(|c: char| !c.is_ascii_graphic() && c != ' '))
        .filter(|l| l.len() > 3)
        .last()
        .unwrap_or("install failed")
        .to_string();
    Err(last)
}

/// Re-detect everything after an install (installers may have changed PATH).
pub fn refresh(exe_dir: &Path) -> Tools {
    let reg = registry_path();
    set_path(exe_dir, &reg);
    find_all(exe_dir, None)
}
