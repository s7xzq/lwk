//! lowkey: thin ephemeral Slint UI client for `lowkeyd.exe`.
//! Launches `lowkeyd.exe` on demand if it isn't running, connects over
//! `\\.\pipe\lowkey-rpc`, and exits completely when the window closes so
//! gaming runs with 0 MB UI memory and 0 UI wakeups.

#![windows_subsystem = "windows"]

#[allow(dead_code)]
mod platform;
#[allow(dead_code)]
mod rpc;
#[allow(dead_code)]
mod types;

slint::include_modules!();

use serde_json::{json, Value};
use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};
use std::cell::RefCell;
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DETACHED_PROCESS: u32 = 0x0000_0008;

struct Clock {
    time_pos: f64,
    time_at: Instant,
    duration: f64,
    ticking: bool,
    scrubbing: bool,
    has_track: bool,
}

impl Clock {
    fn pos(&self) -> f64 {
        let p = if self.ticking {
            self.time_pos + self.time_at.elapsed().as_secs_f64()
        } else {
            self.time_pos
        };
        if self.duration > 0.0 { p.min(self.duration) } else { p }
    }
}

fn spawn_daemon(exe_dir: &Path) -> Result<(), String> {
    let daemon = exe_dir.join("lowkeyd.exe");
    Command::new(&daemon)
        .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Couldn't start lowkeyd.exe ({}): {e}", daemon.display()))
}

fn connect_or_launch(exe_dir: &Path) -> Result<(File, File), String> {
    if let Ok(pair) = rpc::connect_client() {
        return Ok(pair);
    }
    spawn_daemon(exe_dir)?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(40));
        if let Ok(pair) = rpc::connect_client() {
            return Ok(pair);
        }
    }
    Err("lowkeyd.exe started but didn't open its control pipe in time.".into())
}

fn send_cmd(w: &Arc<Mutex<File>>, v: Value) {
    if let Ok(mut f) = w.lock() {
        let mut line = v.to_string();
        line.push('\n');
        let _ = f.write_all(line.as_bytes());
        let _ = f.flush();
    }
}

fn sync_rows(model: &VecModel<TrackRow>, rows: Vec<TrackRow>) {
    if model.row_count() == rows.len() {
        for (i, r) in rows.into_iter().enumerate() {
            if model.row_data(i).as_ref() != Some(&r) {
                model.set_row_data(i, r);
            }
        }
    } else {
        model.set_vec(rows);
    }
}

fn parse_rows(v: &Value, key: &str) -> Vec<TrackRow> {
    v.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|r| TrackRow {
                    title: r.get("title").and_then(Value::as_str).unwrap_or("").into(),
                    artist: r.get("artist").and_then(Value::as_str).unwrap_or("").into(),
                    subtitle: r.get("subtitle").and_then(Value::as_str).unwrap_or("").into(),
                    saved: r.get("saved").and_then(Value::as_bool).unwrap_or(false),
                    dl: r.get("dl").and_then(Value::as_str).unwrap_or("").into(),
                    current: r.get("current").and_then(Value::as_bool).unwrap_or(false),
                    kind: r.get("kind").and_then(Value::as_i64).unwrap_or(0) as i32,
                    artist_link: r.get("artist_link").and_then(Value::as_bool).unwrap_or(false),
                    removable: r.get("removable").and_then(Value::as_bool).unwrap_or(false),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn update_clock_ui(ui: &AppWindow, clk: &Clock) {
    if !clk.has_track {
        ui.set_position(0.0);
        ui.set_time_text("0:00".into());
        ui.set_duration_text("0:00".into());
        return;
    }
    let pos = clk.pos();
    if !clk.scrubbing {
        ui.set_position(if clk.duration > 0.0 { (pos / clk.duration).clamp(0.0, 1.0) as f32 } else { 0.0 });
        ui.set_time_text(types::fmt_time(pos).into());
    }
    ui.set_duration_text(if clk.duration > 0.0 { types::fmt_time(clk.duration) } else { "--:--".into() }.into());
}

struct Models {
    results: Rc<VecModel<TrackRow>>,
    queue: Rc<VecModel<TrackRow>>,
    library: Rc<VecModel<TrackRow>>,
    browse: Rc<VecModel<TrackRow>>,
    browse_tabs: Rc<VecModel<SharedString>>,
    hotkeys: Rc<VecModel<HotkeyRow>>,
}

fn main() {
    if std::env::args().any(|a| a == "--version" || a == "-V") {
        println!("lowkey {}", env!("CARGO_PKG_VERSION"));
        return;
    }

    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("."));

    // `--tray`: start the headless daemon quietly and exit the UI immediately.
    if std::env::args().any(|a| a == "--tray") {
        if rpc::connect_client().is_err() {
            let _ = spawn_daemon(&exe_dir);
        }
        return;
    }

    let (read_pipe, write_pipe) = match connect_or_launch(&exe_dir) {
        Ok(p) => p,
        Err(e) => return platform::error_box(&e),
    };
    let writer = Arc::new(Mutex::new(write_pipe));

    let ui = match AppWindow::new() {
        Ok(ui) => ui,
        Err(e) => return platform::error_box(&format!("Couldn't open the window: {e}")),
    };

    let models = Rc::new(Models {
        results: Rc::new(VecModel::default()),
        queue: Rc::new(VecModel::default()),
        library: Rc::new(VecModel::default()),
        browse: Rc::new(VecModel::default()),
        browse_tabs: Rc::new(VecModel::default()),
        hotkeys: Rc::new(VecModel::default()),
    });
    ui.set_results(ModelRc::from(models.results.clone()));
    ui.set_queue(ModelRc::from(models.queue.clone()));
    ui.set_library(ModelRc::from(models.library.clone()));
    ui.set_browse_rows(ModelRc::from(models.browse.clone()));
    ui.set_browse_tabs(ModelRc::from(models.browse_tabs.clone()));
    ui.set_hotkeys(ModelRc::from(models.hotkeys.clone()));

    let clock = Rc::new(RefCell::new(Clock {
        time_pos: 0.0,
        time_at: Instant::now(),
        duration: 0.0,
        ticking: false,
        scrubbing: false,
        has_track: false,
    }));

    // 1-second visual clock timer (exists ONLY while lowkey.exe window is open)
    let tick_timer = Rc::new(Timer::default());
    let stats_timer = Rc::new(Timer::default());

    macro_rules! bind_simple {
        ($cb:ident, $name:expr) => {{
            let w = writer.clone();
            ui.$cb(move || send_cmd(&w, json!({ "cmd": $name })));
        }};
    }
    macro_rules! bind_idx {
        ($cb:ident, $name:expr) => {{
            let w = writer.clone();
            ui.$cb(move |i| send_cmd(&w, json!({ "cmd": $name, "i": i })));
        }};
    }

    {
        let w = writer.clone();
        ui.on_search(move |q| send_cmd(&w, json!({ "cmd": "search", "q": q.as_str() })));
    }
    {
        let w = writer.clone();
        ui.on_set_source(move |v| send_cmd(&w, json!({ "cmd": "set_source", "v": v })));
    }
    {
        let w = writer.clone();
        ui.on_set_search_kind(move |v| send_cmd(&w, json!({ "cmd": "set_search_kind", "v": v })));
    }
    bind_idx!(on_result_play, "result_play");
    bind_idx!(on_result_queue, "result_queue");
    bind_idx!(on_result_save, "result_save");
    bind_idx!(on_result_open, "result_open");
    bind_idx!(on_result_artist, "result_artist");
    bind_simple!(on_browse_back, "browse_back");
    bind_idx!(on_browse_tab_clicked, "browse_tab_clicked");
    bind_simple!(on_browse_load_more, "browse_load_more");
    bind_idx!(on_browse_row_play, "browse_row_play");
    bind_idx!(on_browse_row_queue, "browse_row_queue");
    bind_idx!(on_browse_row_save, "browse_row_save");
    bind_idx!(on_browse_row_open, "browse_row_open");
    bind_idx!(on_browse_row_artist, "browse_row_artist");
    bind_simple!(on_browse_play_all, "browse_play_all");
    bind_simple!(on_browse_shuffle, "browse_shuffle");
    bind_simple!(on_browse_queue_all, "browse_queue_all");
    bind_simple!(on_browse_download_all, "browse_download_all");
    bind_idx!(on_queue_play, "queue_play");
    bind_idx!(on_queue_save, "queue_save");
    bind_idx!(on_queue_remove, "queue_remove");
    bind_idx!(on_queue_artist, "queue_artist");
    bind_simple!(on_queue_shuffle, "queue_shuffle");
    bind_simple!(on_queue_clear, "queue_clear");
    bind_idx!(on_library_play, "library_play");
    bind_idx!(on_library_queue, "library_queue");
    bind_simple!(on_library_play_all, "library_play_all");
    bind_simple!(on_library_shuffle_all, "library_shuffle_all");
    {
        let w = writer.clone();
        ui.on_library_filter_edited(move |q| send_cmd(&w, json!({ "cmd": "library_filter", "q": q.as_str() })));
    }
    {
        let w = writer.clone();
        let st = stats_timer.clone();
        ui.on_tab_changed(move |t| {
            send_cmd(&w, json!({ "cmd": "tab_changed", "v": t }));
            if t == 3 {
                let w2 = w.clone();
                st.start(TimerMode::Repeated, Duration::from_secs(2), move || {
                    send_cmd(&w2, json!({ "cmd": "sample_stats" }));
                });
            } else {
                st.stop();
            }
        });
    }
    bind_simple!(on_toggle_play, "toggle_play");
    bind_simple!(on_next, "next");
    bind_simple!(on_prev, "prev");
    {
        let ui_w = ui.as_weak();
        let clk = clock.clone();
        ui.on_seek_preview(move |r| {
            let mut c = clk.borrow_mut();
            if !c.has_track || c.duration <= 0.0 {
                return;
            }
            c.scrubbing = true;
            let secs = ((r as f64).clamp(0.0, 1.0) * c.duration).max(0.0);
            if let Some(u) = ui_w.upgrade() {
                u.set_time_text(types::fmt_time(secs).into());
            }
        });
    }
    {
        let w = writer.clone();
        let clk = clock.clone();
        ui.on_seek(move |r| {
            clk.borrow_mut().scrubbing = false;
            send_cmd(&w, json!({ "cmd": "seek", "r": r as f64 }));
        });
    }
    {
        let w = writer.clone();
        ui.on_set_volume(move |v| send_cmd(&w, json!({ "cmd": "set_volume", "r": v as f64 })));
    }
    bind_simple!(on_toggle_mute, "toggle_mute");
    bind_simple!(on_cycle_repeat, "cycle_repeat");
    bind_simple!(on_save_current, "save_current");
    bind_simple!(on_open_folder, "open_folder");
    bind_simple!(on_edit_settings, "edit_settings");
    bind_simple!(on_reload_settings, "reload_settings");
    bind_simple!(on_update_ytdlp, "update_ytdlp");
    bind_simple!(on_dismiss_status, "dismiss_status");
    bind_simple!(on_install_tools, "install_tools");
    bind_simple!(on_skip_setup, "skip_setup");

    // Start the 1 s visual clock timer on UI thread
    {
        let ui_w = ui.as_weak();
        let clk = clock.clone();
        tick_timer.start(TimerMode::Repeated, Duration::from_secs(1), move || {
            let c = clk.borrow();
            if c.ticking {
                if let Some(u) = ui_w.upgrade() {
                    update_clock_ui(&u, &c);
                }
            }
        });
    }

    // Background reader thread receives JSON snapshots from lowkeyd.exe
    let ui_weak = ui.as_weak();
    thread_local! {
        static UI_STATE: RefCell<Option<(Rc<Models>, Rc<RefCell<Clock>>)>> = const { RefCell::new(None) };
    }
    UI_STATE.with(|s| *s.borrow_mut() = Some((models, clock)));

    std::thread::spawn(move || {
        let reader = BufReader::new(read_pipe);
        for line in reader.lines() {
            let Ok(line) = line else { break };
            let Ok(v) = serde_json::from_str::<Value>(line.trim()) else { continue };
            let ui_w = ui_weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                let Some(u) = ui_w.upgrade() else { return };
                match v.get("event").and_then(Value::as_str) {
                    Some("focus") => {
                        u.window().set_minimized(false);
                        let _ = u.show();
                    }
                    Some("state") => {
                        UI_STATE.with(|s| {
                            let borrow = s.borrow();
                            let Some((m, clk)) = borrow.as_ref() else { return };
                            let s_get = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("");
                            let b_get = |k: &str| v.get(k).and_then(Value::as_bool).unwrap_or(false);
                            let i_get = |k: &str| v.get(k).and_then(Value::as_i64).unwrap_or(0) as i32;

                            u.set_page(i_get("page"));
                            u.set_source(i_get("source"));
                            u.set_search_kind(i_get("search_kind"));
                            u.set_searching(b_get("searching"));
                            let ba = b_get("browse_active");
                            if ba && !u.get_browse_active() {
                                u.set_tab(0);
                            }
                            u.set_browse_active(ba);
                            u.set_browse_title(s_get("browse_title").into());
                            u.set_browse_subtitle(s_get("browse_subtitle").into());
                            u.set_browse_tab(i_get("browse_tab"));
                            u.set_browse_loading(b_get("browse_loading"));
                            u.set_browse_has_more(b_get("browse_has_more"));
                            u.set_browse_playable(b_get("browse_playable"));

                            let btabs: Vec<SharedString> = v
                                .get("browse_tabs")
                                .and_then(Value::as_array)
                                .map(|a| a.iter().filter_map(Value::as_str).map(SharedString::from).collect())
                                .unwrap_or_default();
                            if m.browse_tabs.iter().collect::<Vec<_>>() != btabs {
                                m.browse_tabs.set_vec(btabs);
                            }

                            sync_rows(&m.results, parse_rows(&v, "results"));
                            sync_rows(&m.queue, parse_rows(&v, "queue"));
                            sync_rows(&m.library, parse_rows(&v, "library"));
                            sync_rows(&m.browse, parse_rows(&v, "browse_rows"));

                            let hks: Vec<HotkeyRow> = v
                                .get("hotkeys")
                                .and_then(Value::as_array)
                                .map(|a| {
                                    a.iter()
                                        .map(|h| HotkeyRow {
                                            label: h.get("label").and_then(Value::as_str).unwrap_or("").into(),
                                            keys: h.get("keys").and_then(Value::as_str).unwrap_or("").into(),
                                        })
                                        .collect()
                                })
                                .unwrap_or_default();
                            if m.hotkeys.row_count() != hks.len()
                                || (0..hks.len()).any(|i| m.hotkeys.row_data(i).as_ref() != Some(&hks[i]))
                            {
                                m.hotkeys.set_vec(hks);
                            }

                            u.set_queue_count(i_get("queue_count"));
                            u.set_has_next(b_get("has_next"));
                            u.set_can_shuffle(b_get("can_shuffle"));
                            u.set_library_total(i_get("library_total"));
                            let has_track = b_get("has_track");
                            u.set_has_track(has_track);
                            u.set_now_title(s_get("now_title").into());
                            u.set_now_subtitle(s_get("now_subtitle").into());
                            u.set_playing(b_get("playing"));
                            u.set_now_saved(b_get("now_saved"));
                            u.set_now_downloading(b_get("now_downloading"));
                            u.set_volume(v.get("volume").and_then(Value::as_f64).unwrap_or(70.0) as f32);
                            u.set_repeat_mode(i_get("repeat_mode"));
                            u.set_status_text(s_get("status_text").into());
                            u.set_status_error(b_get("status_error"));
                            u.set_dl_text(s_get("dl_text").into());
                            u.set_music_dir(s_get("music_dir").into());
                            u.set_usage_lowkey(s_get("usage_lowkey").into());
                            u.set_usage_player(s_get("usage_player").into());
                            u.set_setup_text(s_get("setup_text").into());
                            u.set_setup_log(s_get("setup_log").into());
                            u.set_setup_busy(b_get("setup_busy"));
                            u.set_setup_can_skip(b_get("setup_can_skip"));

                            let mut c = clk.borrow_mut();
                            c.has_track = has_track;
                            c.time_pos = v.get("time_pos").and_then(Value::as_f64).unwrap_or(0.0);
                            c.time_at = Instant::now();
                            c.duration = v.get("duration").and_then(Value::as_f64).unwrap_or(0.0);
                            c.ticking = b_get("ticking");
                            update_clock_ui(&u, &c);
                        });
                    }
                    _ => {}
                }
            });
        }
        // Daemon exited (e.g. Quit from tray): close the UI window too.
        let _ = slint::quit_event_loop();
    });

    let _ = ui.run();
    // Exiting lowkey.exe releases 100% of UI memory while lowkeyd.exe keeps playing in the tray.
}
