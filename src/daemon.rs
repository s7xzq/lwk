//! Headless daemon engine for `lowkeyd.exe`.
//! Runs on a single sleeping `mpsc::Receiver` loop (0 wakeups/sec while idle
//! or playing). Pushes JSON state snapshots to `lowkey.exe` only while a UI
//! client is connected.

use crate::config::{Config, State};
use crate::mpv::{self, MpvEvent, MpvOptions, REQ_TIME};
use crate::rpc::UiWriter;
use crate::tools::{self, Tools};
use crate::types::*;
use crate::ytdlp::{self, DownloadOpts, Resolved, SearchKind};
use crate::{hotkeys, libmpv, library, platform, rpc, sc, stats, tray};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

type Task = Box<dyn FnOnce(&mut Daemon) + Send>;

fn post(tx: &Sender<Task>, f: impl FnOnce(&mut Daemon) + Send + 'static) {
    let _ = tx.send(Box::new(f));
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Repeat {
    Off,
    All,
    One,
}

struct Player {
    paused: bool,
    volume: f64,
    time_pos: f64,
    time_at: Instant,
    duration: f64,
    loading: bool,
    buffering: bool,
    idle: bool,
    media_title: Option<String>,
}

impl Player {
    fn ticking(&self) -> bool {
        !self.paused && !self.idle && !self.loading && !self.buffering
    }

    fn pos(&self) -> f64 {
        let p = if self.ticking() { self.time_pos + self.time_at.elapsed().as_secs_f64() } else { self.time_pos };
        if self.duration > 0.0 { p.min(self.duration) } else { p }
    }

    fn set_pos(&mut self, p: f64) {
        self.time_pos = p;
        self.time_at = Instant::now();
    }

    fn fold(&mut self) {
        let p = self.pos();
        self.set_pos(p);
    }
}

const PAGE: usize = 100;

struct BrowseTab {
    label: &'static str,
    url: String,
    items: Vec<Track>,
    loaded: bool,
    loading: bool,
    has_more: bool,
    gen: u64,
}

impl BrowseTab {
    fn new(label: &'static str, url: String) -> BrowseTab {
        BrowseTab { label, url, items: Vec::new(), loaded: false, loading: false, has_more: false, gen: 0 }
    }
}

struct Browse {
    item: Track,
    subtitle: String,
    tabs: Vec<BrowseTab>,
    tab: usize,
}

struct PlayContext {
    label: String,
    items: Vec<Track>,
    pos: usize,
    more: Option<More>,
}

struct More {
    url: String,
    next_start: usize,
    has_more: bool,
    loading: bool,
}

#[derive(Clone, Copy)]
enum QueueRow {
    Header,
    Now,
    Queue(usize),
    Context(usize),
}

#[derive(Clone, Copy)]
enum ListMode {
    Replace,
    Shuffle,
    Append,
}

fn load_playlist(item: &Track, ytdlp: &Path, extra: &[String], sc: Option<&sc::Sc>) -> Result<Vec<Track>, String> {
    let mut api_err = None;
    if item.source == Source::SoundCloud {
        if let Some(sc) = sc {
            match sc.playlist(item.id.as_deref(), &item.url) {
                Ok(v) if !v.is_empty() => return Ok(v),
                Ok(_) => {}
                Err(e) => api_err = Some(e),
            }
        }
    }
    match ytdlp::list(ytdlp, &item.url, 1, 500, extra) {
        Ok(mut v) => {
            v.retain(|t| t.kind == Kind::Track);
            if let (Some(sc), Source::SoundCloud) = (sc, item.source) {
                sc.enrich(&mut v);
            }
            Ok(v)
        }
        Err(e) => Err(api_err.unwrap_or(e)),
    }
}

pub struct Daemon {
    tx: Sender<Task>,
    ui: UiWriter,
    quit: bool,

    cfg: Config,
    state: State,
    tools: Tools,
    exe_dir: PathBuf,
    player_tx: Option<mpv::PlayerTx>,
    player_join: Option<std::thread::JoinHandle<()>>,
    player_pid: Arc<AtomicU32>,
    in_process_mpv: bool,
    dl_tx: Option<Sender<(DownloadOpts, Track)>>,
    hotkeys_started: bool,

    page: i32,
    setup_text: String,
    setup_log: String,
    setup_busy: bool,
    setup_can_skip: bool,
    status_text: String,
    status_error: bool,
    status_gen: u64,
    usage_lowkey: String,
    usage_player: String,

    query: String,
    results: Vec<Track>,
    queue: Vec<Track>,
    now: Option<Track>,
    now_ctx: bool,
    context: Option<PlayContext>,
    resume_after_more: bool,
    queue_rows: Vec<QueueRow>,
    library: Vec<Track>,
    lib_view: Vec<usize>,
    lib_ids: HashMap<String, PathBuf>,
    lib_filter: String,
    source: Source,
    search_kind: SearchKind,
    sc: Option<sc::Sc>,
    browse: Vec<Browse>,
    browse_gen: u64,
    p: Player,
    pre_mute_volume: f64,
    repeat: Repeat,
    search_gen: u64,
    searching: bool,
    prefetch_gen: u64,
    dl_active: Option<(String, String, f32, &'static str)>,
    dl_waiting: Vec<String>,
    resolved: HashMap<String, Resolved>,
    resolving: HashSet<String>,
    now_direct: Option<String>,
    err_streak: u32,
    sampler: stats::Sampler,
}

pub fn run(cfg: Config, state: State, tools: Tools, exe_dir: PathBuf) {
    let (tx, rx) = channel::<Task>();
    let ui = UiWriter::default();

    let volume = state.volume;
    let repeat = match state.repeat {
        1 => Repeat::All,
        2 => Repeat::One,
        _ => Repeat::Off,
    };
    let source = cfg.default_source;

    let mut d = Daemon {
        tx: tx.clone(),
        ui: ui.clone(),
        quit: false,
        cfg,
        state,
        tools,
        exe_dir,
        player_tx: None,
        player_join: None,
        player_pid: Arc::new(AtomicU32::new(0)),
        in_process_mpv: false,
        dl_tx: None,
        hotkeys_started: false,
        page: 0,
        setup_text: String::new(),
        setup_log: String::new(),
        setup_busy: false,
        setup_can_skip: false,
        status_text: String::new(),
        status_error: false,
        status_gen: 0,
        usage_lowkey: "measuring...".into(),
        usage_player: "measuring...".into(),
        query: String::new(),
        results: Vec::new(),
        queue: Vec::new(),
        now: None,
        now_ctx: false,
        context: None,
        resume_after_more: false,
        queue_rows: Vec::new(),
        library: Vec::new(),
        lib_view: Vec::new(),
        lib_ids: HashMap::new(),
        lib_filter: String::new(),
        source,
        search_kind: SearchKind::Tracks,
        sc: None,
        browse: Vec::new(),
        browse_gen: 0,
        p: Player {
            paused: false,
            volume,
            time_pos: 0.0,
            time_at: Instant::now(),
            duration: 0.0,
            loading: false,
            buffering: false,
            idle: true,
            media_title: None,
        },
        pre_mute_volume: if volume > 0.0 { volume } else { 70.0 },
        repeat,
        search_gen: 0,
        searching: false,
        prefetch_gen: 0,
        dl_active: None,
        dl_waiting: Vec::new(),
        resolved: HashMap::new(),
        resolving: HashSet::new(),
        now_direct: None,
        err_streak: 0,
        sampler: stats::Sampler::default(),
    };

    let tx_conn = tx.clone();
    let tx_cmd = tx.clone();
    rpc::start_server(
        ui,
        move || post(&tx_conn, |d| d.push_snapshot()),
        move |val| post(&tx_cmd, move |d| d.handle_ui_cmd(val)),
    );

    let tx_tray = tx.clone();
    tray::start(move |a| post(&tx_tray, move |d| d.on_tray(a)));

    d.startup();

    // Sleeps at 0 wakeups/sec until an event, hotkey, tray click, or UI command arrives.
    while !d.quit {
        match rx.recv() {
            Ok(task) => task(&mut d),
            Err(_) => break,
        }
    }

    // Clean shutdown
    tray::stop();
    d.state.volume = d.p.volume;
    d.state.repeat = match d.repeat {
        Repeat::Off => 0,
        Repeat::All => 1,
        Repeat::One => 2,
    };
    d.state.save();
    if let Some(ptx) = d.player_tx.take() {
        ptx.send(mpv::Cmd::Quit);
    }
    if let Some(j) = d.player_join.take() {
        let _ = j.join();
    }
}

impl Daemon {
    fn startup(&mut self) {
        self.rescan_library();
        let need = tools::missing(&self.tools);
        if need.iter().any(|n| n.required) || (!need.is_empty() && !self.state.setup_prompted) {
            self.show_setup();
        } else {
            self.start_player();
        }
        self.rebuild_queue_rows();
        self.push_snapshot();
    }

    fn show_setup(&mut self) {
        let need = tools::missing(&self.tools);
        let mut text = String::from("lowkey plays music with a few free, open-source tools that aren't on this PC yet:\n\n");
        for n in &need {
            text.push_str(&format!("{}  -  {}{}\n", n.name, n.why, if n.required { "" } else { " (optional)" }));
        }
        text.push_str("\nlowkey can install them with winget, which comes with Windows. Windows may ask for permission once.");
        self.setup_text = text;
        self.setup_can_skip = !need.iter().any(|n| n.required);
        self.page = 1;
        self.push_snapshot();
    }

    fn install_tools(&mut self) {
        let need: Vec<(&'static str, &'static str)> =
            tools::missing(&self.tools).iter().map(|n| (n.name, n.winget)).collect();
        if need.is_empty() {
            self.finish_setup();
            return;
        }
        self.setup_busy = true;
        self.setup_log = "Starting...".into();
        self.push_snapshot();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let mut errors = Vec::new();
            for (name, id) in need {
                post(&tx, move |d| {
                    d.setup_log = format!("Installing {name}... (if Windows asks for permission, click Yes)");
                    d.push_snapshot();
                });
                if let Err(e) = tools::winget_install(id) {
                    errors.push(format!("{name}: {e}"));
                }
            }
            post(&tx, move |d| d.setup_done(errors));
        });
    }

    fn setup_done(&mut self, errors: Vec<String>) {
        self.tools = tools::refresh(&self.exe_dir);
        self.setup_busy = false;
        let need = tools::missing(&self.tools);
        if need.iter().any(|n| n.required) {
            let names: Vec<&str> = need.iter().filter(|n| n.required).map(|n| n.name).collect();
            let mut log = format!("Still missing: {}.", names.join(" and "));
            let reasons: Vec<&str> = errors.iter().filter_map(|e| e.split_once(": ").map(|(_, r)| r)).collect();
            if !reasons.is_empty() && reasons.iter().all(|r| *r == reasons[0]) {
                let mut ch = reasons[0].chars();
                if let Some(first) = ch.next() {
                    log.push_str(&format!(" {}{}.", first.to_uppercase(), ch.as_str()));
                }
            } else if !errors.is_empty() {
                log.push_str(&format!(" ({})", errors.join("; ")));
            }
            log.push_str(" You can also put mpv.exe (or libmpv-2.dll) and yt-dlp.exe in a folder called \"bin\" next to lowkeyd.exe.");
            self.setup_log = log;
            self.show_setup();
        } else {
            self.finish_setup();
            if !need.is_empty() {
                let names: Vec<&str> = need.iter().map(|n| n.name).collect();
                self.set_status(format!("Couldn't install {} (optional). You can retry later.", names.join(", ")), true);
            }
        }
    }

    fn finish_setup(&mut self) {
        self.state.setup_prompted = true;
        self.state.save();
        self.start_player();
    }

    fn remember_mpv(&mut self) {
        if self.tools.mpv.is_some() && self.state.mpv_path != self.tools.mpv {
            self.state.mpv_path = self.tools.mpv.clone();
            self.state.save();
        }
    }

    fn start_player(&mut self) {
        if self.player_tx.is_some() {
            self.page = 0;
            self.push_snapshot();
            return;
        }
        let Some(ytdlp_path) = self.tools.ytdlp.clone() else {
            self.show_setup();
            return;
        };
        if self.tools.libmpv.is_none() && self.tools.mpv.is_none() {
            self.show_setup();
            return;
        }
        self.remember_mpv();
        self.sc = Some(sc::Sc { ytdlp: ytdlp_path.clone(), extra: self.cfg.ytdlp_extra_args.clone() });
        let opts = MpvOptions {
            mpv: self.tools.mpv.clone().unwrap_or_default(),
            ytdlp: Some(ytdlp_path),
            volume: self.p.volume,
            buffer_secs: self.cfg.buffer_secs,
            extra: self.cfg.mpv_extra_args.clone(),
        };

        let tx_mpv = self.tx.clone();
        let started_in_proc = self.tools.libmpv.clone().and_then(|dll| {
            let t = tx_mpv.clone();
            libmpv::try_spawn(dll, opts.clone(), move |out| post(&t, move |d| d.on_player(out)))
        });
        let (ptx, join) = match started_in_proc {
            Some(pair) => {
                self.in_process_mpv = true;
                pair
            }
            None => {
                self.in_process_mpv = false;
                if self.tools.mpv.is_none() {
                    self.show_setup();
                    return;
                }
                mpv::spawn(opts, self.player_pid.clone(), move |out| post(&tx_mpv, move |d| d.on_player(out)))
            }
        };
        self.player_tx = Some(ptx);
        self.player_join = Some(join);

        let (dl_tx, dl_rx) = channel::<(DownloadOpts, Track)>();
        let tx_dl = self.tx.clone();
        std::thread::spawn(move || {
            for (dopts, t) in dl_rx {
                let (url, title) = (t.url.clone(), t.title.clone());
                let mut last = Instant::now() - Duration::from_secs(1);
                let result = ytdlp::download(&dopts, &t, |pct, stage| {
                    if last.elapsed() >= Duration::from_millis(300) || stage != "downloading" {
                        last = Instant::now();
                        let (u, ti) = (url.clone(), title.clone());
                        post(&tx_dl, move |d| d.on_dl_progress(u, ti, pct, stage));
                    }
                });
                post(&tx_dl, move |d| d.on_dl_done(url, title, result));
            }
        });
        self.dl_tx = Some(dl_tx);

        if !self.hotkeys_started {
            self.hotkeys_started = true;
            let (binds, errors) = hotkeys::bindings(&self.cfg);
            let tx_hk = self.tx.clone();
            let taken = hotkeys::start(binds, move |a| post(&tx_hk, move |d| d.on_hotkey(a)));
            if let Some(e) = errors.first() {
                self.set_status(format!("Settings file: {e}"), true);
            } else if !taken.is_empty() {
                self.set_status(format!("Hotkey already used by another app: {}", taken.join(", ")), true);
            }
        }
        if self.tools.deno.is_none() {
            self.set_status("Tip: install Deno (winget install DenoLand.Deno) or some YouTube songs may not play", true);
        } else if self.tools.ffmpeg.is_none() {
            self.set_status("Tip: install ffmpeg (winget install Gyan.FFmpeg) to download MP3s", true);
        }
        self.page = 0;
        self.push_snapshot();
    }

    // ================================================================ RPC dispatch

    fn handle_ui_cmd(&mut self, v: Value) {
        let Some(cmd) = v.get("cmd").and_then(Value::as_str) else { return };
        let idx = || v.get("i").and_then(Value::as_u64).unwrap_or(0) as usize;
        let num = || v.get("v").and_then(Value::as_i64).unwrap_or(0) as i32;
        let text = || v.get("q").and_then(Value::as_str).unwrap_or("").to_string();
        let flt = || v.get("r").and_then(Value::as_f64).unwrap_or(0.0);

        match cmd {
            "search" => {
                self.query = text();
                self.search(self.query.clone());
            }
            "set_source" => self.set_source(num()),
            "set_search_kind" => self.set_search_kind(num()),
            "result_play" => if let Some(t) = self.results.get(idx()).cloned() { self.play_item(t); },
            "result_queue" => if let Some(t) = self.results.get(idx()).cloned() { self.queue_item(t); },
            "result_save" => if let Some(t) = self.results.get(idx()).cloned() { self.queue_download(t); },
            "result_open" => if let Some(t) = self.results.get(idx()).cloned() { self.open_item(t); },
            "result_artist" => if let Some(t) = self.results.get(idx()).cloned() { self.open_artist(&t); },
            "browse_back" => self.browse_back(),
            "browse_tab_clicked" => self.browse_tab_clicked(idx()),
            "browse_load_more" => self.load_tab(true),
            "browse_row_play" => self.play_from_browse(idx()),
            "browse_row_queue" => if let Some(t) = self.browse_item(idx()) { self.queue_item(t); },
            "browse_row_save" => if let Some(t) = self.browse_item(idx()) { self.queue_download(t); },
            "browse_row_open" => if let Some(t) = self.browse_item(idx()) { self.open_item(t); },
            "browse_row_artist" => if let Some(t) = self.browse_item(idx()) { self.open_artist(&t); },
            "browse_play_all" => self.browse_play(ListMode::Replace),
            "browse_shuffle" => self.browse_play(ListMode::Shuffle),
            "browse_queue_all" => self.browse_play(ListMode::Append),
            "browse_download_all" => self.browse_download_all(),
            "queue_play" => self.queue_row_play(idx()),
            "queue_save" => if let Some(t) = self.queue_row_track(idx()) { self.queue_download(t); },
            "queue_remove" => self.queue_row_remove(idx()),
            "queue_artist" => if let Some(t) = self.queue_row_track(idx()) { self.open_artist(&t); },
            "queue_shuffle" => self.shuffle_upcoming(),
            "queue_clear" => self.clear_queue(),
            "library_play" => self.library_play(idx()),
            "library_queue" => if let Some(t) = self.lib_track(idx()) { self.add_to_queue(t); },
            "library_play_all" => self.library_play_all(false),
            "library_shuffle_all" => self.library_play_all(true),
            "library_filter" => {
                self.lib_filter = text();
                self.rebuild_lib_view();
                self.push_snapshot();
            }
            "tab_changed" => {
                if num() == 2 {
                    self.rescan_library();
                } else if num() == 3 {
                    self.sample_stats();
                }
            }
            "sample_stats" => self.sample_stats(),
            "toggle_play" => self.toggle_pause(),
            "next" => self.next(),
            "prev" => self.prev(),
            "seek" => self.seek_ratio(flt()),
            "set_volume" => self.set_volume(flt()),
            "toggle_mute" => self.toggle_mute(),
            "cycle_repeat" => self.cycle_repeat(),
            "save_current" => self.download_current(),
            "open_folder" => platform::open_folder(&self.cfg.music_dir),
            "edit_settings" => platform::open_file(&self.cfg.path),
            "reload_settings" => self.reload_settings(),
            "update_ytdlp" => self.update_ytdlp(),
            "dismiss_status" => {
                self.status_text.clear();
                self.push_snapshot();
            }
            "install_tools" => self.install_tools(),
            "skip_setup" => self.finish_setup(),
            _ => {}
        }
    }

    fn open_ui(&self) {
        if self.ui.is_connected() {
            self.ui.send(&json!({ "event": "focus" }));
            return;
        }
        let ui_exe = self.exe_dir.join("lowkey.exe");
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        let _ = Command::new(ui_exe).creation_flags(CREATE_BREAKAWAY_FROM_JOB).spawn();
    }

    fn on_tray(&mut self, a: tray::TrayAction) {
        match a {
            tray::TrayAction::OpenUi => self.open_ui(),
            tray::TrayAction::PlayPause => self.toggle_pause(),
            tray::TrayAction::Next => self.next(),
            tray::TrayAction::Previous => self.prev(),
            tray::TrayAction::Mute => self.toggle_mute(),
            tray::TrayAction::Quit => self.quit = true,
        }
    }

    // ================================================================ helpers

    fn cmd(&self, v: Value) {
        if let Some(tx) = &self.player_tx {
            tx.send(mpv::Cmd::Send(v));
        }
    }

    fn query_time(&self) {
        if let Some(tx) = &self.player_tx {
            tx.send(mpv::Cmd::SendId(json!(["get_property", "time-pos"]), REQ_TIME));
        }
    }

    fn set_status(&mut self, text: impl Into<String>, error: bool) {
        self.status_text = text.into();
        self.status_error = error;
        self.status_gen += 1;
        let gen = self.status_gen;
        let tx = self.tx.clone();
        let secs = if error { 9 } else { 4 };
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(secs));
            post(&tx, move |d| {
                if d.status_gen == gen && !d.status_text.is_empty() {
                    d.status_text.clear();
                    d.push_snapshot();
                }
            });
        });
        self.push_snapshot();
    }

    fn reload_settings(&mut self) {
        let dir = self.cfg.path.parent().unwrap_or(&self.exe_dir).to_path_buf();
        let new_cfg = crate::config::load(&dir);
        let music_changed = new_cfg.music_dir != self.cfg.music_dir;
        platform::set_priority(&new_cfg.priority, new_cfg.efficiency_mode);
        let _ = std::fs::create_dir_all(&new_cfg.music_dir);
        if let Some(ytdlp) = self.tools.ytdlp.clone() {
            self.sc = Some(sc::Sc { ytdlp, extra: new_cfg.ytdlp_extra_args.clone() });
        }
        self.cfg = new_cfg;
        if music_changed {
            self.rescan_library();
        }
        self.set_status("Settings reloaded (restart daemon for hotkey or buffer changes)", false);
    }

    fn sample_stats(&mut self) {
        let (own, player) = self.sampler.sample(self.player_pid.load(Ordering::Relaxed));
        self.usage_lowkey = stats::fmt(&own);
        self.usage_player = if self.in_process_mpv {
            "in-process (libmpv)".into()
        } else {
            stats::fmt(&player)
        };
        self.push_snapshot();
    }

    fn current_track(&self) -> Option<&Track> {
        self.now.as_ref()
    }

    fn now_track(&self) -> Option<&Track> {
        self.current_track().filter(|_| !self.p.idle || self.p.loading)
    }

    fn is_now(&self, t: &Track) -> bool {
        match self.now_track() {
            Some(n) => n.url == t.url || (n.id.is_some() && n.id == t.id),
            None => false,
        }
    }

    fn is_saved(&self, t: &Track) -> bool {
        t.source == Source::Local || t.id.as_ref().map(|id| self.lib_ids.contains_key(id)).unwrap_or(false)
    }

    fn dl_label(&self, t: &Track) -> String {
        if let Some((url, _, pct, stage)) = &self.dl_active {
            if *url == t.url {
                return match *stage {
                    "downloading" => format!("{pct:.0}%"),
                    "starting" => "Starting".into(),
                    _ => "Converting".into(),
                };
            }
        }
        if self.dl_waiting.contains(&t.url) {
            return "Waiting".into();
        }
        String::new()
    }

    fn row_json(&self, t: &Track, current: bool, removable: bool) -> Value {
        let mut sub: Vec<String> = Vec::new();
        match t.kind {
            Kind::Track => {
                if let Some(d) = t.duration {
                    sub.push(fmt_time(d));
                }
                match t.source {
                    Source::SoundCloud => sub.push("SoundCloud".into()),
                    Source::Local => sub.push("Saved, plays offline".into()),
                    _ => {}
                }
            }
            Kind::Playlist => {
                sub.push(if t.source == Source::YouTube { "YouTube playlist".into() } else { "Playlist".into() });
                sub.extend(t.extra.clone());
            }
            Kind::User => {
                sub.push("Profile".into());
                sub.extend(t.extra.clone());
            }
        }
        let is_track = t.kind == Kind::Track;
        json!({
            "title": t.title,
            "artist": if t.kind == Kind::User { "" } else { t.uploader.as_deref().unwrap_or("") },
            "subtitle": sub.join("  ·  "),
            "saved": is_track && self.is_saved(t),
            "dl": if is_track { self.dl_label(t) } else { String::new() },
            "current": is_track && current,
            "kind": match t.kind { Kind::Track => 0, Kind::Playlist => 1, Kind::User => 2 },
            "artist_link": t.source == Source::SoundCloud
                && t.kind != Kind::User
                && t.uploader_url.as_deref().map(is_sc_profile_url).unwrap_or(false),
            "removable": removable,
        })
    }

    fn rebuild_queue_rows(&mut self) {
        let mut refs = Vec::new();
        if self.now_track().is_some() {
            refs.push(QueueRow::Header);
            refs.push(QueueRow::Now);
        }
        if !self.queue.is_empty() {
            refs.push(QueueRow::Header);
            for i in 0..self.queue.len() {
                refs.push(QueueRow::Queue(i));
            }
        }
        if let Some(ctx) = &self.context {
            let start = ctx.pos + 1;
            if start < ctx.items.len() {
                refs.push(QueueRow::Header);
                for j in start..ctx.items.len().min(start + 150) {
                    refs.push(QueueRow::Context(j));
                }
            }
        }
        self.queue_rows = refs;
    }

    fn rebuild_lib_view(&mut self) {
        let f = self.lib_filter.trim().to_lowercase();
        self.lib_view = (0..self.library.len())
            .filter(|&i| f.is_empty() || self.library[i].title.to_lowercase().contains(&f))
            .collect();
    }

    fn update_tooltip(&self) {
        match self.now_track() {
            Some(t) => {
                let title = match (&self.p.media_title, t.title.starts_with("http")) {
                    (Some(m), true) => m.as_str(),
                    _ => t.title.as_str(),
                };
                tray::set_tooltip(&format!("lowkey  ·  {title}"));
            }
            None => tray::set_tooltip("lowkey"),
        }
    }

    /// Push a full UI snapshot ONLY when `lowkey.exe` is connected.
    /// Zero work and zero allocations while gaming with the UI closed.
    fn push_snapshot(&mut self) {
        self.rebuild_queue_rows();
        self.update_tooltip();
        if !self.ui.is_connected() {
            return;
        }
        let header = |text: String| json!({
            "title": text, "artist": "", "subtitle": "", "saved": false, "dl": "",
            "current": false, "kind": 3, "artist_link": false, "removable": false,
        });

        let results: Vec<Value> = self.results.iter().map(|t| self.row_json(t, self.is_now(t), false)).collect();
        let mut queue_json = Vec::new();
        if let Some(t) = self.now_track() {
            queue_json.push(header("Now playing".into()));
            queue_json.push(self.row_json(t, true, false));
        }
        if !self.queue.is_empty() {
            queue_json.push(header("Next in your queue".into()));
            for t in &self.queue {
                queue_json.push(self.row_json(t, false, true));
            }
        }
        if let Some(ctx) = &self.context {
            let start = ctx.pos + 1;
            if start < ctx.items.len() {
                queue_json.push(header(format!("Then from {}", ctx.label)));
                for j in start..ctx.items.len().min(start + 150) {
                    queue_json.push(self.row_json(&ctx.items[j], false, true));
                }
            }
        }
        let library_json: Vec<Value> = self
            .lib_view
            .iter()
            .map(|&i| self.row_json(&self.library[i], self.is_now(&self.library[i]), false))
            .collect();

        let (browse_active, browse_title, browse_subtitle, browse_tabs, browse_tab, browse_loading, browse_has_more, browse_playable, browse_rows) =
            match self.browse.last() {
                Some(b) => {
                    let tab = &b.tabs[b.tab];
                    let labels: Vec<&str> = if b.tabs.len() > 1 { b.tabs.iter().map(|t| t.label).collect() } else { Vec::new() };
                    let rows: Vec<Value> = tab.items.iter().map(|t| self.row_json(t, self.is_now(t), false)).collect();
                    (
                        true,
                        b.item.title.clone(),
                        b.subtitle.clone(),
                        labels,
                        b.tab as i32,
                        tab.loading,
                        tab.has_more,
                        tab.items.iter().any(|t| t.kind == Kind::Track),
                        rows,
                    )
                }
                None => (false, String::new(), String::new(), Vec::new(), 0, false, false, false, Vec::new()),
            };

        let shown = self.now_track().cloned();
        let (has_track, now_title, now_subtitle, now_saved, now_downloading) = match &shown {
            Some(t) => {
                let title = match (&self.p.media_title, t.title.starts_with("http")) {
                    (Some(m), true) => m.clone(),
                    _ => t.title.clone(),
                };
                let mut parts: Vec<String> = Vec::new();
                if let Some(u) = &t.uploader {
                    parts.push(u.clone());
                }
                parts.push(if self.is_saved(t) { "Offline".into() } else { t.source.label().into() });
                if self.p.loading {
                    parts.push("Loading...".into());
                } else if self.p.buffering {
                    parts.push("Buffering...".into());
                }
                (true, title, parts.join("  ·  "), self.is_saved(t), !self.dl_label(t).is_empty())
            }
            None => (false, String::new(), String::new(), false, false),
        };

        let waiting = self.dl_waiting.len();
        let dl_text = match &self.dl_active {
            Some((_, title, pct, stage)) => {
                let what = match *stage {
                    "downloading" => format!("{pct:.0}%"),
                    "starting" => "Starting".into(),
                    _ => "Converting".into(),
                };
                let more = if waiting > 0 { format!("  (+{waiting})") } else { String::new() };
                format!("{what}  {title}{more}")
            }
            None if waiting > 0 => format!("Starting download ({waiting} waiting)"),
            None => String::new(),
        };

        let ctx_left = self.context.as_ref().map(|c| c.items.len().saturating_sub(c.pos + 1)).unwrap_or(0);
        let more = self.context.as_ref().and_then(|c| c.more.as_ref()).map(|m| m.has_more).unwrap_or(false);

        let hk_label = |a: HotkeyAction| match a {
            HotkeyAction::PlayPause => "Play / pause",
            HotkeyAction::Next => "Next song",
            HotkeyAction::Previous => "Previous song",
            HotkeyAction::VolumeUp => "Volume up",
            HotkeyAction::VolumeDown => "Volume down",
            HotkeyAction::Mute => "Mute / unmute",
            HotkeyAction::Download => "Save current song",
        };
        let mut hotkeys: Vec<Value> = self
            .cfg
            .hotkeys
            .iter()
            .map(|(a, spec)| {
                let keys = match hotkeys::parse(spec) {
                    Ok(Some(_)) => hotkeys::pretty(spec),
                    _ => "off".into(),
                };
                json!({ "label": hk_label(*a), "keys": keys })
            })
            .collect();
        hotkeys.push(json!({
            "label": "Keyboard media keys",
            "keys": if self.cfg.media_keys { "on" } else { "off" },
        }));

        let snap = json!({
            "event": "state",
            "page": self.page,
            "source": if self.source == Source::SoundCloud { 1 } else { 0 },
            "search_kind": match self.search_kind { SearchKind::Tracks => 0, SearchKind::Playlists => 1, SearchKind::People => 2 },
            "searching": self.searching,
            "browse_active": browse_active,
            "browse_title": browse_title,
            "browse_subtitle": browse_subtitle,
            "browse_tabs": browse_tabs,
            "browse_tab": browse_tab,
            "browse_loading": browse_loading,
            "browse_has_more": browse_has_more,
            "browse_playable": browse_playable,
            "browse_rows": browse_rows,
            "results": results,
            "queue": queue_json,
            "queue_count": self.queue.len() as i32,
            "has_next": self.next_up().is_some() || more,
            "can_shuffle": ctx_left > 1 || self.queue.len() > 1,
            "library": library_json,
            "library_total": self.library.len() as i32,
            "has_track": has_track,
            "now_title": now_title,
            "now_subtitle": now_subtitle,
            "playing": shown.is_some() && !self.p.paused,
            "now_saved": now_saved,
            "now_downloading": now_downloading,
            "time_pos": self.p.pos(),
            "duration": self.p.duration,
            "ticking": self.p.ticking(),
            "volume": self.p.volume,
            "repeat_mode": match self.repeat { Repeat::Off => 0, Repeat::All => 1, Repeat::One => 2 },
            "status_text": self.status_text,
            "status_error": self.status_error,
            "dl_text": dl_text,
            "music_dir": self.cfg.music_dir.to_string_lossy(),
            "hotkeys": hotkeys,
            "usage_lowkey": self.usage_lowkey,
            "usage_player": self.usage_player,
            "setup_text": self.setup_text,
            "setup_log": self.setup_log,
            "setup_busy": self.setup_busy,
            "setup_can_skip": self.setup_can_skip,
        });
        self.ui.send(&snap);
    }

    // ================================================================ mpv events

    fn on_player(&mut self, out: mpv::Out) {
        match out {
            mpv::Out::Events(evs) => {
                for e in evs {
                    self.on_mpv(e);
                }
            }
            mpv::Out::Restarted => {
                self.p.idle = true;
                self.p.loading = false;
                self.set_status("The audio player stopped unexpectedly and was restarted", true);
            }
            mpv::Out::Failed(e) => self.set_status(format!("Couldn't start the audio player: {e}"), true),
        }
        self.push_snapshot();
    }

    fn on_mpv(&mut self, e: MpvEvent) {
        match e {
            MpvEvent::Prop(name, data) => match name.as_str() {
                "pause" => {
                    self.p.fold();
                    self.p.paused = data.as_bool().unwrap_or(false);
                    self.query_time();
                }
                "volume" => if let Some(v) = data.as_f64() { self.p.volume = v; },
                "duration" => if let Some(d) = data.as_f64() { self.p.duration = d; },
                "media-title" => self.p.media_title = data.as_str().map(String::from),
                "idle-active" => {
                    self.p.fold();
                    self.p.idle = data.as_bool().unwrap_or(false);
                    if self.p.idle {
                        self.p.loading = false;
                        self.p.buffering = false;
                    }
                }
                "paused-for-cache" => {
                    self.p.fold();
                    self.p.buffering = data.as_bool().unwrap_or(false);
                    self.query_time();
                }
                _ => {}
            },
            MpvEvent::StartFile => {
                self.p.loading = true;
                self.p.set_pos(0.0);
            }
            MpvEvent::FileLoaded => {
                self.p.loading = false;
                self.p.set_pos(0.0);
                self.err_streak = 0;
                self.schedule_prefetch();
            }
            MpvEvent::PlaybackRestart => self.query_time(),
            MpvEvent::EndFile { reason, error } => match reason.as_str() {
                "eof" => self.advance(true),
                "error" => {
                    if let Some(page) = self.now_direct.take() {
                        self.resolved.remove(&page);
                        if let Some(t) = self.now.clone() {
                            self.play_track(t, self.now_ctx);
                            return;
                        }
                    }
                    self.err_streak += 1;
                    let title = self.current_track().map(|t| t.title.clone()).unwrap_or_default();
                    let why = error.unwrap_or_else(|| "unknown error".into());
                    if self.err_streak >= 3 {
                        self.set_status(
                            format!("Stopped: 3 songs in a row failed ({why}). Try Settings > Update yt-dlp."),
                            true,
                        );
                    } else {
                        self.set_status(format!("Couldn't play \"{title}\" ({why}), skipping"), true);
                        self.advance(true);
                    }
                }
                _ => {}
            },
            MpvEvent::Reply { id, ok, data } => {
                if id == REQ_TIME && ok {
                    if let Some(t) = data.as_f64() {
                        self.p.set_pos(t);
                    }
                }
            }
        }
    }

    fn on_hotkey(&mut self, a: HotkeyAction) {
        match a {
            HotkeyAction::PlayPause => self.toggle_pause(),
            HotkeyAction::Next => self.next(),
            HotkeyAction::Previous => self.prev(),
            HotkeyAction::VolumeUp => self.set_volume(self.p.volume + 5.0),
            HotkeyAction::VolumeDown => self.set_volume(self.p.volume - 5.0),
            HotkeyAction::Mute => self.toggle_mute(),
            HotkeyAction::Download => self.download_current(),
        }
    }

    // ================================================================ playback

    fn play_track(&mut self, t: Track, from_ctx: bool) {
        let local = if t.source == Source::Local {
            Some(t.url.clone())
        } else {
            t.id
                .as_ref()
                .and_then(|id| self.lib_ids.get(id))
                .filter(|p| p.exists())
                .map(|p| p.to_string_lossy().into_owned())
        };
        let direct = match local {
            Some(_) => None,
            None => self.resolved.get(&t.url).filter(|r| r.at.elapsed() < Duration::from_secs(2 * 3600)),
        };
        let (target, headers) = match (&local, direct) {
            (Some(p), _) => (p.clone(), Vec::new()),
            (None, Some(r)) => (r.url.clone(), r.headers.clone()),
            (None, None) => (t.url.clone(), Vec::new()),
        };
        self.now_direct = direct.map(|_| t.url.clone());
        self.p.duration = t.duration.unwrap_or(0.0);
        self.now = Some(t);
        self.now_ctx = from_ctx;
        self.prefetch_gen += 1;
        self.cmd(json!(["set_property", "http-header-fields", headers]));
        self.cmd(json!(["loadfile", target, "replace"]));
        self.cmd(json!(["set_property", "pause", false]));
        self.p.loading = true;
        self.p.idle = false;
        self.p.paused = false;
        self.p.set_pos(0.0);
        self.p.media_title = None;
        self.push_snapshot();
    }

    fn play_context(&mut self, label: String, items: Vec<Track>, pos: usize, more: Option<More>) {
        let Some(t) = items.get(pos).cloned() else { return };
        self.err_streak = 0;
        self.context = Some(PlayContext { label, items, pos, more });
        self.resume_after_more = false;
        self.play_track(t, true);
    }

    fn next_up(&self) -> Option<&Track> {
        if self.repeat == Repeat::One {
            return self.now.as_ref();
        }
        if let Some(t) = self.queue.first() {
            return Some(t);
        }
        let ctx = self.context.as_ref()?;
        ctx.items.get(ctx.pos + 1).or_else(|| {
            let more = ctx.more.as_ref().map(|m| m.has_more).unwrap_or(false);
            if self.repeat == Repeat::All && !more { ctx.items.first() } else { None }
        })
    }

    fn schedule_prefetch(&mut self) {
        self.prefetch_gen += 1;
        let gen = self.prefetch_gen;
        let delay = if self.p.duration > 0.0 && self.p.duration < 25.0 { 3 } else { 15 };
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(delay));
            post(&tx, move |d| {
                if d.prefetch_gen == gen {
                    d.maybe_prefetch();
                }
            });
        });
    }

    fn maybe_prefetch(&mut self) {
        let near_end = self.context.as_ref().map(|c| c.pos + 3 >= c.items.len()).unwrap_or(false);
        if near_end {
            self.extend_context();
        }
        let Some(t) = self.next_up().cloned() else { return };
        let t = &t;
        if t.source == Source::Local || self.is_saved(t) || !ytdlp::is_url(&t.url) || self.resolving.contains(&t.url) {
            return;
        }
        if self.resolved.get(&t.url).map(|r| r.at.elapsed() < Duration::from_secs(3600)).unwrap_or(false) {
            return;
        }
        let Some(ytdlp_path) = self.tools.ytdlp.clone() else { return };
        let page_url = t.url.clone();
        self.resolving.insert(page_url.clone());
        let extra = self.cfg.ytdlp_extra_args.clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = ytdlp::resolve(&ytdlp_path, &page_url, &extra);
            post(&tx, move |d| {
                d.resolving.remove(&page_url);
                if let Ok(r) = result {
                    if d.resolved.len() >= 64 {
                        d.resolved.retain(|_, v| v.at.elapsed() < Duration::from_secs(2 * 3600));
                        if d.resolved.len() >= 64 {
                            if let Some(oldest) = d.resolved.iter().min_by_key(|(_, v)| v.at).map(|(k, _)| k.clone()) {
                                d.resolved.remove(&oldest);
                            }
                        }
                    }
                    d.resolved.insert(page_url, r);
                }
            });
        });
    }

    fn advance(&mut self, auto: bool) {
        if auto && self.repeat == Repeat::One {
            if let Some(t) = self.now.clone() {
                self.play_track(t, self.now_ctx);
                return;
            }
        }
        if !self.queue.is_empty() {
            let t = self.queue.remove(0);
            self.play_track(t, false);
            return;
        }
        enum Step { Play(usize), WaitForMore, End }
        let step = match &self.context {
            None => Step::End,
            Some(ctx) if ctx.pos + 1 < ctx.items.len() => Step::Play(ctx.pos + 1),
            Some(ctx) if ctx.more.as_ref().map(|m| m.has_more).unwrap_or(false) => Step::WaitForMore,
            Some(ctx) if self.repeat == Repeat::All && !ctx.items.is_empty() => Step::Play(0),
            Some(_) => Step::End,
        };
        match step {
            Step::Play(i) => {
                if let Some(ctx) = self.context.as_mut() {
                    ctx.pos = i;
                    let t = ctx.items[i].clone();
                    self.play_track(t, true);
                }
            }
            Step::WaitForMore => {
                self.resume_after_more = true;
                self.extend_context();
            }
            Step::End => if !auto { self.set_status("That was the last song", false); },
        }
    }

    fn extend_context(&mut self) {
        let Some(ytdlp_path) = self.tools.ytdlp.clone() else { return };
        let (extra, sc) = (self.cfg.ytdlp_extra_args.clone(), self.sc.clone());
        let Some(more) = self.context.as_mut().and_then(|c| c.more.as_mut()) else { return };
        if !more.has_more || more.loading {
            return;
        }
        more.loading = true;
        let (url, start) = (more.url.clone(), more.next_start);
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = ytdlp::list(&ytdlp_path, &url, start, start + PAGE - 1, &extra).map(|mut v| {
                if let Some(sc) = &sc {
                    sc.enrich(&mut v);
                }
                v
            });
            post(&tx, move |d| d.on_context_more(url, result));
        });
    }

    fn on_context_more(&mut self, url: String, result: Result<Vec<Track>, String>) {
        let Some(ctx) = self.context.as_mut() else { return };
        let Some(more) = ctx.more.as_mut().filter(|m| m.url == url) else { return };
        more.loading = false;
        match result {
            Ok(items) => {
                more.next_start += items.len();
                more.has_more = items.len() >= PAGE;
                ctx.items.extend(items.into_iter().filter(|t| t.kind == Kind::Track));
            }
            Err(_) => more.has_more = false,
        }
        if self.resume_after_more {
            self.resume_after_more = false;
            if self.p.idle && !self.p.loading {
                self.advance(true);
                return;
            }
        }
        self.push_snapshot();
        self.maybe_prefetch();
    }

    fn next(&mut self) {
        self.err_streak = 0;
        self.advance(false);
    }

    fn prev(&mut self) {
        if self.now.is_none() {
            return;
        }
        self.err_streak = 0;
        let can_step = self.now_ctx && self.p.pos() <= 5.0;
        let target_idx = if can_step {
            self.context.as_ref().and_then(|c| {
                if c.pos > 0 {
                    Some(c.pos - 1)
                } else if self.repeat == Repeat::All && c.items.len() > 1 {
                    Some(c.items.len() - 1)
                } else {
                    None
                }
            })
        } else {
            None
        };
        if let Some(idx) = target_idx {
            if let Some(ctx) = self.context.as_mut() {
                ctx.pos = idx;
                let t = ctx.items[idx].clone();
                self.play_track(t, true);
            }
        } else {
            self.cmd(json!(["seek", 0, "absolute"]));
            self.p.set_pos(0.0);
            self.push_snapshot();
        }
    }

    fn toggle_pause(&mut self) {
        if self.p.idle && !self.p.loading {
            match self.now.clone() {
                Some(t) => self.play_track(t, self.now_ctx),
                None => self.advance(false),
            }
            return;
        }
        self.p.fold();
        self.p.paused = !self.p.paused;
        self.cmd(json!(["set_property", "pause", self.p.paused]));
        self.push_snapshot();
    }

    fn set_volume(&mut self, v: f64) {
        let v = v.clamp(0.0, 100.0).round();
        if v > 0.0 {
            self.pre_mute_volume = v;
        }
        if v == self.p.volume {
            return;
        }
        self.p.volume = v;
        self.cmd(json!(["set_property", "volume", v]));
        self.push_snapshot();
    }

    fn toggle_mute(&mut self) {
        if self.p.volume > 0.0 {
            self.pre_mute_volume = self.p.volume;
            self.set_volume(0.0);
        } else {
            let restore = if self.pre_mute_volume > 0.0 { self.pre_mute_volume } else { 70.0 };
            self.set_volume(restore);
        }
    }

    fn seek_ratio(&mut self, r: f64) {
        if self.now_track().is_none() || self.p.duration <= 0.0 {
            return;
        }
        let secs = (r.clamp(0.0, 1.0) * self.p.duration).max(0.0);
        self.cmd(json!(["seek", secs, "absolute"]));
        self.p.set_pos(secs);
        self.push_snapshot();
    }

    fn cycle_repeat(&mut self) {
        self.repeat = match self.repeat {
            Repeat::Off => Repeat::All,
            Repeat::All => Repeat::One,
            Repeat::One => Repeat::Off,
        };
        self.set_status(
            match self.repeat {
                Repeat::Off => "Repeat off",
                Repeat::All => "Repeating the whole queue",
                Repeat::One => "Repeating this song",
            },
            false,
        );
        self.maybe_prefetch();
    }

    fn play_single(&mut self, t: Track) {
        self.play_context("Search".into(), vec![t], 0, None);
    }

    fn add_to_queue(&mut self, t: Track) {
        let title = t.title.clone();
        self.queue.push(t);
        if self.p.idle && !self.p.loading {
            self.advance(false);
        } else {
            self.set_status(format!("Added \"{title}\" to your queue"), false);
            self.maybe_prefetch();
        }
    }

    fn seed() -> u64 {
        static COUNTER: AtomicU64 = AtomicU64::new(1);
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9);
        let c = COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut z = t.wrapping_add(c.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn shuffle(v: &mut [Track]) {
        let mut x = Self::seed() | 1;
        for i in (1..v.len()).rev() {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            v.swap(i, (x % (i as u64 + 1)) as usize);
        }
    }

    fn shuffle_upcoming(&mut self) {
        let ctx_left = self.context.as_ref().map(|c| c.items.len().saturating_sub(c.pos + 1)).unwrap_or(0);
        if ctx_left > 1 {
            if let Some(ctx) = self.context.as_mut() {
                let start = ctx.pos + 1;
                Self::shuffle(&mut ctx.items[start..]);
            }
        } else {
            Self::shuffle(&mut self.queue);
        }
        self.set_status("Shuffled what's up next", false);
        self.maybe_prefetch();
    }

    fn clear_queue(&mut self) {
        self.queue.clear();
        self.set_status("Your queue is cleared", false);
        self.maybe_prefetch();
    }

    fn queue_row_track(&self, i: usize) -> Option<Track> {
        match self.queue_rows.get(i)? {
            QueueRow::Header => None,
            QueueRow::Now => self.now.clone(),
            QueueRow::Queue(k) => self.queue.get(*k).cloned(),
            QueueRow::Context(j) => self.context.as_ref()?.items.get(*j).cloned(),
        }
    }

    fn queue_row_play(&mut self, i: usize) {
        match self.queue_rows.get(i).copied() {
            Some(QueueRow::Now) => self.toggle_pause(),
            Some(QueueRow::Queue(k)) if k < self.queue.len() => {
                self.err_streak = 0;
                let t = self.queue.remove(k);
                self.play_track(t, false);
            }
            Some(QueueRow::Context(j)) => {
                if let Some(ctx) = self.context.as_mut().filter(|c| j < c.items.len()) {
                    self.err_streak = 0;
                    ctx.pos = j;
                    let t = ctx.items[j].clone();
                    self.play_track(t, true);
                }
            }
            _ => {}
        }
    }

    fn queue_row_remove(&mut self, i: usize) {
        match self.queue_rows.get(i).copied() {
            Some(QueueRow::Queue(k)) if k < self.queue.len() => { self.queue.remove(k); }
            Some(QueueRow::Context(j)) => {
                if let Some(ctx) = self.context.as_mut().filter(|c| j < c.items.len() && j > c.pos) {
                    ctx.items.remove(j);
                }
            }
            _ => return,
        }
        self.push_snapshot();
        self.maybe_prefetch();
    }

    fn lib_track(&self, i: usize) -> Option<Track> {
        self.lib_view.get(i).and_then(|&j| self.library.get(j)).cloned()
    }

    fn library_play(&mut self, i: usize) {
        if i >= self.lib_view.len() {
            return;
        }
        let items = self.lib_view.iter().map(|&j| self.library[j].clone()).collect();
        self.play_context("your saved songs".into(), items, i, None);
    }

    fn library_play_all(&mut self, shuffle: bool) {
        let mut q: Vec<Track> = self.lib_view.iter().map(|&j| self.library[j].clone()).collect();
        if q.is_empty() {
            return;
        }
        if shuffle {
            Self::shuffle(&mut q);
        }
        self.play_context("your saved songs".into(), q, 0, None);
        self.set_status(if shuffle { "Shuffling your saved songs" } else { "Playing your saved songs" }, false);
    }

    fn rescan_library(&mut self) {
        let (lib, ids) = library::scan(&self.cfg.music_dir);
        self.library = lib;
        self.lib_ids = ids;
        self.rebuild_lib_view();
        self.push_snapshot();
    }

    // ================================================================ search & browse

    fn set_source(&mut self, s: i32) {
        self.source = if s == 1 { Source::SoundCloud } else { Source::YouTube };
        if self.source == Source::YouTube && self.search_kind == SearchKind::People {
            self.search_kind = SearchKind::Tracks;
        }
        self.research();
        self.push_snapshot();
    }

    fn set_search_kind(&mut self, k: i32) {
        self.search_kind = match k {
            1 => SearchKind::Playlists,
            2 => SearchKind::People,
            _ => SearchKind::Tracks,
        };
        self.research();
        self.push_snapshot();
    }

    fn research(&mut self) {
        if !self.query.trim().is_empty() && !ytdlp::is_url(&self.query) {
            self.search(self.query.clone());
        }
    }

    fn search(&mut self, q: String) {
        let q = q.trim().to_string();
        if q.is_empty() {
            return;
        }
        let Some(ytdlp_path) = self.tools.ytdlp.clone() else { return };
        self.browse.clear();

        if is_sc_playlist_url(&q) || is_yt_playlist_url(&q) {
            let source = if is_sc_url(&q) { Source::SoundCloud } else { Source::YouTube };
            let title = if source == Source::SoundCloud {
                sc_segments(&q).last().map(|s| s.replace('-', " ")).unwrap_or_else(|| "Playlist".into())
            } else {
                "YouTube playlist".into()
            };
            self.open_item(Track::new(title, q, source, Kind::Playlist));
            return;
        }
        if is_sc_profile_url(&q) {
            let name = sc_segments(&q).first().cloned().unwrap_or_default();
            self.open_item(Track::new(name, q, Source::SoundCloud, Kind::User));
            return;
        }

        let (src, kind) = (self.source, self.search_kind);
        let needs_api = src == Source::SoundCloud && kind != SearchKind::Tracks && !ytdlp::is_url(&q);
        if needs_api && self.sc.is_none() {
            self.set_status("SoundCloud search isn't ready yet", true);
            return;
        }
        self.searching = true;
        self.search_gen += 1;
        self.push_snapshot();
        let (gen, extra, n, sc) = (self.search_gen, self.cfg.ytdlp_extra_args.clone(), self.cfg.search_results, self.sc.clone());
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = match (needs_api, kind, sc) {
                (true, SearchKind::Playlists, Some(sc)) => sc.search_playlists(&q, n),
                (true, SearchKind::People, Some(sc)) => sc.search_people(&q, n),
                _ => ytdlp::search(&ytdlp_path, &q, src, kind, n, &extra),
            };
            post(&tx, move |d| d.on_search_done(gen, q, result));
        });
    }

    fn on_search_done(&mut self, gen: u64, q: String, result: Result<Vec<Track>, String>) {
        if gen != self.search_gen {
            return;
        }
        self.searching = false;
        match result {
            Ok(v) => {
                if v.is_empty() {
                    self.set_status(format!("No results for \"{q}\""), false);
                }
                self.results = v;
                self.push_snapshot();
            }
            Err(e) => self.set_status(format!("Search failed: {e}"), true),
        }
    }

    fn open_item(&mut self, t: Track) {
        let (subtitle, tabs) = match t.kind {
            Kind::Playlist => {
                let mut bits = vec![if t.source == Source::YouTube { "YouTube playlist".to_string() } else { "Playlist".to_string() }];
                if let Some(u) = &t.uploader {
                    bits.push(format!("by {u}"));
                }
                bits.extend(t.extra.clone());
                (bits.join("  ·  "), vec![BrowseTab::new("Songs", t.url.clone())])
            }
            Kind::User => {
                let base = t.url.trim_end_matches('/').to_string();
                let mut bits = vec!["SoundCloud profile".to_string()];
                bits.extend(t.extra.clone());
                (
                    bits.join("  ·  "),
                    vec![
                        BrowseTab::new("Tracks", format!("{base}/tracks")),
                        BrowseTab::new("Playlists", format!("{base}/sets")),
                        BrowseTab::new("Reposts", format!("{base}/reposts")),
                        BrowseTab::new("Likes", format!("{base}/likes")),
                    ],
                )
            }
            Kind::Track => return,
        };
        self.browse.push(Browse { item: t, subtitle, tabs, tab: 0 });
        self.load_tab(false);
        self.push_snapshot();
    }

    fn open_artist(&mut self, t: &Track) {
        if let Some(url) = t.uploader_url.clone().filter(|u| is_sc_profile_url(u)) {
            let name = t.uploader.clone().unwrap_or_else(|| sc_segments(&url).first().cloned().unwrap_or_default());
            self.open_item(Track::new(name, url, Source::SoundCloud, Kind::User));
        }
    }

    fn browse_back(&mut self) {
        self.browse.pop();
        self.push_snapshot();
    }

    fn browse_tab_clicked(&mut self, i: usize) {
        if let Some(b) = self.browse.last_mut() {
            if i < b.tabs.len() {
                b.tab = i;
            }
        }
        self.load_tab(false);
        self.push_snapshot();
    }

    fn browse_item(&self, i: usize) -> Option<Track> {
        let b = self.browse.last()?;
        b.tabs[b.tab].items.get(i).cloned()
    }

    fn load_tab(&mut self, more: bool) {
        let Some(ytdlp_path) = self.tools.ytdlp.clone() else { return };
        let (extra, sc) = (self.cfg.ytdlp_extra_args.clone(), self.sc.clone());
        let Some(b) = self.browse.last_mut() else { return };
        let item = b.item.clone();
        let tab = &mut b.tabs[b.tab];
        if tab.loading || (tab.loaded && !more) || (more && !tab.has_more) {
            return;
        }
        self.browse_gen += 1;
        let gen = self.browse_gen;
        tab.loading = true;
        tab.gen = gen;
        let start = if more { tab.items.len() + 1 } else { 1 };
        let url = tab.url.clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = if item.kind == Kind::Playlist {
                load_playlist(&item, &ytdlp_path, &extra, sc.as_ref()).map(|v| (v, false))
            } else {
                ytdlp::list(&ytdlp_path, &url, start, start + PAGE - 1, &extra).map(|mut v| {
                    let has_more = v.len() >= PAGE;
                    if let Some(sc) = &sc {
                        sc.enrich(&mut v);
                    }
                    (v, has_more)
                })
            };
            post(&tx, move |d| d.on_tab_loaded(gen, more, result));
        });
        self.push_snapshot();
    }

    fn on_tab_loaded(&mut self, gen: u64, more: bool, result: Result<(Vec<Track>, bool), String>) {
        let mut result = Some(result);
        let mut err = None;
        for b in self.browse.iter_mut() {
            for tab in b.tabs.iter_mut().filter(|t| t.gen == gen && t.loading) {
                tab.loading = false;
                match result.take() {
                    Some(Ok((items, has_more))) => {
                        if more {
                            tab.items.extend(items);
                        } else {
                            tab.items = items;
                        }
                        tab.loaded = true;
                        tab.has_more = has_more;
                    }
                    Some(Err(e)) => err = Some(e),
                    None => {}
                }
            }
        }
        if let Some(e) = err {
            self.set_status(format!("Couldn't load that: {e}"), true);
        } else {
            self.push_snapshot();
        }
    }

    fn play_list(&mut self, label: String, items: Vec<Track>, mode: ListMode, more: Option<More>) {
        let mut tracks: Vec<Track> = items.into_iter().filter(|t| t.kind == Kind::Track).collect();
        if tracks.is_empty() {
            self.set_status("No songs to play here", false);
            return;
        }
        let n = tracks.len();
        match mode {
            ListMode::Replace => self.play_context(label, tracks, 0, more),
            ListMode::Shuffle => {
                Self::shuffle(&mut tracks);
                self.play_context(label, tracks, 0, None);
            }
            ListMode::Append => {
                self.queue.extend(tracks);
                if self.p.idle && !self.p.loading {
                    self.advance(false);
                } else {
                    self.maybe_prefetch();
                }
                self.set_status(format!("Added {n} songs to your queue"), false);
            }
        }
    }

    fn browse_context(&self) -> Option<(String, Vec<Track>, Option<More>)> {
        let b = self.browse.last()?;
        let tab = &b.tabs[b.tab];
        let label = if b.item.kind == Kind::User { format!("{} · {}", b.item.title, tab.label) } else { b.item.title.clone() };
        let more = (b.item.kind == Kind::User && tab.has_more).then(|| More {
            url: tab.url.clone(),
            next_start: tab.items.len() + 1,
            has_more: true,
            loading: false,
        });
        Some((label, tab.items.clone(), more))
    }

    fn browse_play(&mut self, mode: ListMode) {
        if let Some((label, items, more)) = self.browse_context() {
            self.play_list(label, items, mode, more);
        }
    }

    fn play_from_browse(&mut self, i: usize) {
        let Some((label, items, more)) = self.browse_context() else { return };
        let Some(t) = items.get(i).cloned() else { return };
        if t.kind != Kind::Track {
            self.play_item(t);
            return;
        }
        let pos = items[..i].iter().filter(|x| x.kind == Kind::Track).count();
        let songs: Vec<Track> = items.into_iter().filter(|x| x.kind == Kind::Track).collect();
        self.play_context(label, songs, pos, more);
    }

    fn browse_download_all(&mut self) {
        let items = self.browse.last().map(|b| b.tabs[b.tab].items.clone()).unwrap_or_default();
        let todo: Vec<Track> = items.into_iter().filter(|t| t.kind == Kind::Track && !self.is_saved(t)).collect();
        if todo.is_empty() {
            self.set_status("Everything here is already saved", false);
            return;
        }
        let n = todo.len();
        for t in todo {
            self.queue_download(t);
        }
        self.set_status(format!("Saving {n} songs in the background, one at a time"), false);
    }

    fn play_item(&mut self, t: Track) {
        match t.kind {
            Kind::Track => self.play_single(t),
            Kind::Playlist => self.fetch_playlist_then(t, ListMode::Replace),
            Kind::User => self.open_item(t),
        }
    }

    fn queue_item(&mut self, t: Track) {
        match t.kind {
            Kind::Track => self.add_to_queue(t),
            Kind::Playlist => self.fetch_playlist_then(t, ListMode::Append),
            Kind::User => self.open_item(t),
        }
    }

    fn fetch_playlist_then(&mut self, t: Track, mode: ListMode) {
        let Some(ytdlp_path) = self.tools.ytdlp.clone() else { return };
        let (extra, sc) = (self.cfg.ytdlp_extra_args.clone(), self.sc.clone());
        self.set_status(format!("Loading \"{}\"...", t.title), false);
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = load_playlist(&t, &ytdlp_path, &extra, sc.as_ref());
            post(&tx, move |d| match result {
                Ok(items) => d.play_list(t.title.clone(), items, mode, None),
                Err(e) => d.set_status(format!("Couldn't load that playlist: {e}"), true),
            });
        });
    }

    // ================================================================ downloads

    fn queue_download(&mut self, t: Track) {
        if t.source == Source::Local || self.is_saved(&t) {
            self.set_status(format!("\"{}\" is already saved", t.title), false);
            return;
        }
        if self.dl_active.as_ref().map(|d| d.0 == t.url).unwrap_or(false) || self.dl_waiting.contains(&t.url) {
            return;
        }
        if self.tools.ffmpeg.is_none() {
            self.set_status("MP3 downloads need ffmpeg: winget install Gyan.FFmpeg", true);
            return;
        }
        let (Some(tx), Some(ytdlp)) = (&self.dl_tx, self.tools.ytdlp.clone()) else { return };
        let dopts = DownloadOpts {
            ytdlp,
            ffmpeg: self.tools.ffmpeg.clone(),
            out_dir: self.cfg.music_dir.clone(),
            quality: self.cfg.mp3_quality.clone(),
            rate_limit: self.cfg.download_speed_limit.clone(),
            extra: self.cfg.ytdlp_extra_args.clone(),
        };
        let (url, title) = (t.url.clone(), t.title.clone());
        if tx.send((dopts, t)).is_ok() {
            if self.dl_active.is_none() && self.dl_waiting.is_empty() {
                self.dl_active = Some((url, title, 0.0, "starting"));
            } else {
                self.dl_waiting.push(url);
            }
            self.push_snapshot();
        }
    }

    fn download_current(&mut self) {
        match self.current_track().cloned() {
            Some(t) => self.queue_download(t),
            None => self.set_status("Nothing is playing", false),
        }
    }

    fn on_dl_progress(&mut self, url: String, title: String, pct: f32, stage: &'static str) {
        self.dl_waiting.retain(|u| *u != url);
        self.dl_active = Some((url, title, pct, stage));
        self.push_snapshot();
    }

    fn on_dl_done(&mut self, url: String, title: String, result: Result<PathBuf, String>) {
        self.dl_waiting.retain(|u| *u != url);
        if self.dl_active.as_ref().map(|d| d.0 == url).unwrap_or(false) {
            self.dl_active = None;
        }
        match result {
            Ok(_) => {
                self.rescan_library();
                self.set_status(format!("Saved \"{title}\". It'll play offline from now on."), false);
            }
            Err(e) => self.set_status(format!("Download failed: {e}"), true),
        }
    }

    fn update_ytdlp(&mut self) {
        let Some(ytdlp_path) = self.tools.ytdlp.clone() else { return };
        self.set_status("Updating yt-dlp...", false);
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let msg = ytdlp::update(&ytdlp_path);
            post(&tx, move |d| d.set_status(msg, false));
        });
    }
}
