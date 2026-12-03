//! lowkeyd: tiny headless Windows background music daemon (zero UI crates).
//! Owns audio playback (in-process libmpv FFI or overlapped mpv.exe), global
//! hotkeys, Windows system tray, queue, downloads, and local named-pipe RPC
//! for the ephemeral `lowkey.exe` UI.

#![windows_subsystem = "windows"]
#![recursion_limit = "256"]

mod config;
mod daemon;
mod hotkeys;
mod libmpv;
mod library;
mod mpv;
mod platform;
mod rpc;
mod sc;
mod stats;
mod tools;
mod tray;
mod types;
mod winhttp;
mod ytdlp;

use std::path::PathBuf;

fn main() {
    if std::env::args().any(|a| a == "--version" || a == "-V") {
        println!("lowkeyd {}", env!("CARGO_PKG_VERSION"));
        return;
    }

    // Single-instance guard: if lowkeyd is already running, exit quietly.
    let Some(_lock) = rpc::acquire_daemon_lock() else {
        return;
    };

    platform::kill_children_on_exit();

    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."));
    let home = std::env::var_os("LOWKEY_HOME").map(PathBuf::from).unwrap_or_else(|| exe_dir.clone());

    let crash_log = home.join("lowkeyd-crash.txt");
    std::panic::set_hook(Box::new(move |info| {
        let msg = format!("lowkeyd crashed: {info}");
        let _ = std::fs::write(&crash_log, &msg);
        platform::error_box(&format!("{msg}\n\nSaved to lowkeyd-crash.txt."));
    }));

    let cfg = config::load(&home);
    platform::set_priority(&cfg.priority, cfg.efficiency_mode);
    let state = config::State::load(&home);
    tools::set_path(&exe_dir, &[]);
    let found = tools::find_all(&exe_dir, state.mpv_path.as_deref());
    let _ = std::fs::create_dir_all(&cfg.music_dir);

    daemon::run(cfg, state, found, exe_dir);
}
