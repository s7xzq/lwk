//! In-process libmpv C FFI backend loaded dynamically via LoadLibraryW.
//! When `libmpv-2.dll` (or `mpv-2.dll`) is placed next to `lowkey.exe`, in
//! `bin/`, or alongside `mpv.exe`, lowkey runs mpv inside its own process:
//! zero external mpv.exe process, zero named-pipe IPC, and 0 wakeups/sec via
//! `mpv_wait_event(-1.0)`.

use crate::mpv::{Cmd, MpvEvent, MpvOptions, Out, PlayerTx};
use core::ffi::{c_char, c_void};
use serde_json::Value;
use std::ffi::{CStr, CString};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, TryRecvError};
use std::sync::{Arc, Mutex};

const MPV_EVENT_NONE: i32 = 0;
const MPV_EVENT_SHUTDOWN: i32 = 1;
const MPV_EVENT_START_FILE: i32 = 6;
const MPV_EVENT_END_FILE: i32 = 7;
const MPV_EVENT_FILE_LOADED: i32 = 8;
const MPV_EVENT_PLAYBACK_RESTART: i32 = 21;
const MPV_EVENT_PROPERTY_CHANGE: i32 = 22;

const MPV_FORMAT_STRING: i32 = 1;
const MPV_FORMAT_FLAG: i32 = 3;
const MPV_FORMAT_INT64: i32 = 4;
const MPV_FORMAT_DOUBLE: i32 = 5;

const MPV_END_FILE_REASON_EOF: i32 = 0;
const MPV_END_FILE_REASON_STOP: i32 = 2;
const MPV_END_FILE_REASON_QUIT: i32 = 3;
const MPV_END_FILE_REASON_ERROR: i32 = 4;
const MPV_END_FILE_REASON_REDIRECT: i32 = 5;

#[repr(C)]
struct MpvEventRaw {
    event_id: i32,
    error: i32,
    reply_userdata: u64,
    data: *mut c_void,
}

#[repr(C)]
struct MpvEventProperty {
    name: *const c_char,
    format: i32,
    data: *mut c_void,
}

#[repr(C)]
struct MpvEventEndFile {
    reason: i32,
    error: i32,
    playlist_entry_id: i64,
    playlist_insert_id: i64,
    playlist_insert_num_entries: i32,
}

#[link(name = "kernel32")]
extern "system" {
    fn LoadLibraryW(lp_lib_file_name: *const u16) -> *mut c_void;
    fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const u8) -> *const c_void;
    fn FreeLibrary(h_lib_module: *mut c_void) -> i32;
}

struct Api {
    module: *mut c_void,
    create: unsafe extern "C" fn() -> *mut c_void,
    initialize: unsafe extern "C" fn(*mut c_void) -> i32,
    terminate_destroy: unsafe extern "C" fn(*mut c_void),
    set_option_string: unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> i32,
    command: unsafe extern "C" fn(*mut c_void, *const *const c_char) -> i32,
    set_property_string: unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> i32,
    get_property: unsafe extern "C" fn(*mut c_void, *const c_char, i32, *mut c_void) -> i32,
    observe_property: unsafe extern "C" fn(*mut c_void, u64, *const c_char, i32) -> i32,
    wait_event: unsafe extern "C" fn(*mut c_void, f64) -> *const MpvEventRaw,
    wakeup: unsafe extern "C" fn(*mut c_void),
    error_string: unsafe extern "C" fn(i32) -> *const c_char,
}

unsafe impl Send for Api {}
unsafe impl Sync for Api {}

impl Drop for Api {
    fn drop(&mut self) {
        if !self.module.is_null() {
            unsafe {
                FreeLibrary(self.module);
            }
        }
    }
}

unsafe fn sym<T: Copy>(m: *mut c_void, name: &[u8]) -> Option<T> {
    let p = GetProcAddress(m, name.as_ptr());
    if p.is_null() {
        None
    } else {
        Some(std::mem::transmute_copy(&p))
    }
}

impl Api {
    fn load(dll: &Path) -> Option<Self> {
        let wide: Vec<u16> = dll
            .as_os_str()
            .to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            let module = LoadLibraryW(wide.as_ptr());
            if module.is_null() {
                return None;
            }
            let loaded = (|| {
                Some(Api {
                    module,
                    create: sym(module, b"mpv_create\0")?,
                    initialize: sym(module, b"mpv_initialize\0")?,
                    terminate_destroy: sym(module, b"mpv_terminate_destroy\0")?,
                    set_option_string: sym(module, b"mpv_set_option_string\0")?,
                    command: sym(module, b"mpv_command\0")?,
                    set_property_string: sym(module, b"mpv_set_property_string\0")?,
                    get_property: sym(module, b"mpv_get_property\0")?,
                    observe_property: sym(module, b"mpv_observe_property\0")?,
                    wait_event: sym(module, b"mpv_wait_event\0")?,
                    wakeup: sym(module, b"mpv_wakeup\0")?,
                    error_string: sym(module, b"mpv_error_string\0")?,
                })
            })();
            if loaded.is_none() {
                FreeLibrary(module);
            }
            loaded
        }
    }

    fn set_opt(&self, ctx: *mut c_void, k: &str, v: &str) {
        if let (Ok(ck), Ok(cv)) = (CString::new(k), CString::new(v)) {
            unsafe {
                (self.set_option_string)(ctx, ck.as_ptr(), cv.as_ptr());
            }
        }
    }

    fn set_prop(&self, ctx: *mut c_void, k: &str, v: &str) {
        if let (Ok(ck), Ok(cv)) = (CString::new(k), CString::new(v)) {
            unsafe {
                (self.set_property_string)(ctx, ck.as_ptr(), cv.as_ptr());
            }
        }
    }

    fn cmd(&self, ctx: *mut c_void, args: &[String]) {
        let cargs: Vec<CString> = match args.iter().map(|a| CString::new(a.as_str())).collect() {
            Ok(v) => v,
            Err(_) => return,
        };
        let mut ptrs: Vec<*const c_char> = cargs.iter().map(|s| s.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        unsafe {
            (self.command)(ctx, ptrs.as_ptr());
        }
    }

    fn get_f64(&self, ctx: *mut c_void, k: &str) -> Option<f64> {
        let ck = CString::new(k).ok()?;
        let mut val: f64 = 0.0;
        let rc = unsafe {
            (self.get_property)(ctx, ck.as_ptr(), MPV_FORMAT_DOUBLE, &mut val as *mut f64 as *mut c_void)
        };
        (rc >= 0).then_some(val)
    }
}

/// Look for `libmpv-2.dll` or `mpv-2.dll` next to lowkey, in `bin/`, or next to `mpv.exe`.
pub fn find_dll(exe_dir: &Path, mpv_exe: Option<&Path>) -> Option<PathBuf> {
    let mut dirs = vec![exe_dir.to_path_buf(), exe_dir.join("bin")];
    if let Some(p) = mpv_exe.and_then(Path::parent) {
        dirs.push(p.to_path_buf());
    }
    for d in dirs {
        for name in ["libmpv-2.dll", "mpv-2.dll"] {
            let p = d.join(name);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

fn value_to_opt(v: &Value) -> String {
    match v {
        Value::Bool(b) => if *b { "yes".into() } else { "no".into() },
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        Value::Array(arr) => arr
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join(","),
        _ => String::new(),
    }
}

fn apply_extra(api: &Api, ctx: *mut c_void, extra: &[String]) {
    for arg in extra {
        if let Some(rest) = arg.strip_prefix("--") {
            if let Some((k, v)) = rest.split_once('=') {
                api.set_opt(ctx, k, v);
            } else {
                api.set_opt(ctx, rest, "yes");
            }
        }
    }
}

fn run_cmd(api: &Api, ctx: *mut c_void, v: Value, req_id: Option<u64>, replies: &mut Vec<MpvEvent>) {
    let Some(arr) = v.as_array() else { return };
    let Some(op) = arr.first().and_then(Value::as_str) else { return };
    match op {
        "set_property" if arr.len() >= 3 => {
            if let Some(name) = arr[1].as_str() {
                api.set_prop(ctx, name, &value_to_opt(&arr[2]));
            }
        }
        "get_property" if arr.len() >= 2 => {
            if let (Some(name), Some(id)) = (arr[1].as_str(), req_id) {
                match api.get_f64(ctx, name) {
                    Some(x) => replies.push(MpvEvent::Reply { id, ok: true, data: Value::from(x) }),
                    None => replies.push(MpvEvent::Reply { id, ok: false, data: Value::Null }),
                }
            }
        }
        _ => {
            let args: Vec<String> = arr.iter().map(value_to_opt).collect();
            api.cmd(ctx, &args);
        }
    }
}

struct WakeCtx {
    ptr: Mutex<usize>,
    wakeup: unsafe extern "C" fn(*mut c_void),
}
unsafe impl Send for WakeCtx {}
unsafe impl Sync for WakeCtx {}

impl WakeCtx {
    fn wake(&self) {
        if let Ok(g) = self.ptr.lock() {
            if *g != 0 {
                unsafe {
                    (self.wakeup)(*g as *mut c_void);
                }
            }
        }
    }
}

/// Try to start an in-process libmpv instance from `dll`. Returns `None` if
/// the DLL cannot be loaded or initialized (caller falls back to `mpv.exe`).
pub fn try_spawn(
    dll: PathBuf,
    opts: MpvOptions,
    on_out: impl Fn(Out) + Send + 'static,
) -> Option<(PlayerTx, std::thread::JoinHandle<()>)> {
    let api = Arc::new(Api::load(&dll)?);
    let ctx_ptr = unsafe { (api.create)() };
    if ctx_ptr.is_null() {
        return None;
    }

    // Configure audio-only, ultra-lean options before mpv_initialize.
    api.set_opt(ctx_ptr, "config", "no");
    api.set_opt(ctx_ptr, "idle", "yes");
    api.set_opt(ctx_ptr, "vid", "no");
    api.set_opt(ctx_ptr, "sub", "no");
    api.set_opt(ctx_ptr, "audio-display", "no");
    api.set_opt(ctx_ptr, "force-window", "no");
    api.set_opt(ctx_ptr, "terminal", "no");
    api.set_opt(ctx_ptr, "osc", "no");
    api.set_opt(ctx_ptr, "load-stats-overlay", "no");
    api.set_opt(ctx_ptr, "load-auto-profiles", "no");
    api.set_opt(ctx_ptr, "input-default-bindings", "no");
    api.set_opt(ctx_ptr, "audio-client-name", "lowkey");
    api.set_opt(ctx_ptr, "ad-lavc-threads", "1");
    api.set_opt(ctx_ptr, "audio-buffer", "0.25");
    api.set_opt(ctx_ptr, "hr-seek", "no");
    api.set_opt(ctx_ptr, "ytdl", "yes");
    api.set_opt(ctx_ptr, "ytdl-format", "bestaudio/best");
    api.set_opt(ctx_ptr, "volume", &opts.volume.round().to_string());
    api.set_opt(ctx_ptr, "cache", "yes");
    api.set_opt(ctx_ptr, "cache-secs", &opts.buffer_secs.to_string());
    api.set_opt(ctx_ptr, "demuxer-max-bytes", "12MiB");
    api.set_opt(ctx_ptr, "demuxer-max-back-bytes", "1MiB");

    let mut script_opts =
        String::from("ytdl_hook-exclude=googlevideo%.com|sndcdn%.com|soundcloud%.cloud|127%.0%.0%.1|localhost");
    if let Some(y) = &opts.ytdlp {
        let s = y.to_string_lossy();
        if !s.contains(',') {
            script_opts.push_str(&format!(",ytdl_hook-ytdl_path={s}"));
        }
    }
    api.set_opt(ctx_ptr, "script-opts", &script_opts);
    apply_extra(&api, ctx_ptr, &opts.extra);

    if unsafe { (api.initialize)(ctx_ptr) } < 0 {
        unsafe {
            (api.terminate_destroy)(ctx_ptr);
        }
        return None;
    }

    for (i, (name, fmt)) in [
        ("pause", MPV_FORMAT_FLAG),
        ("volume", MPV_FORMAT_DOUBLE),
        ("duration", MPV_FORMAT_DOUBLE),
        ("media-title", MPV_FORMAT_STRING),
        ("idle-active", MPV_FORMAT_FLAG),
        ("paused-for-cache", MPV_FORMAT_FLAG),
    ]
    .iter()
    .enumerate()
    {
        if let Ok(cname) = CString::new(*name) {
            unsafe {
                (api.observe_property)(ctx_ptr, (i + 1) as u64, cname.as_ptr(), *fmt);
            }
        }
    }

    let wake_ctx = Arc::new(WakeCtx {
        ptr: Mutex::new(ctx_ptr as usize),
        wakeup: api.wakeup,
    });
    let wake_for_tx = wake_ctx.clone();
    let (tx, rx) = channel::<Cmd>();
    let ctx_addr = ctx_ptr as usize;

    let join = std::thread::spawn(move || {
        let ctx = ctx_addr as *mut c_void;
        'outer: loop {
            let mut batch = Vec::new();
            loop {
                match rx.try_recv() {
                    Ok(Cmd::Quit) => break 'outer,
                    Ok(Cmd::Send(v)) => run_cmd(&api, ctx, v, None, &mut batch),
                    Ok(Cmd::SendId(v, id)) => run_cmd(&api, ctx, v, Some(id), &mut batch),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => break 'outer,
                }
            }
            if !batch.is_empty() {
                on_out(Out::Events(batch));
            }
            // Blocks with 0 wakeups/sec until an mpv event or mpv_wakeup() fires.
            let ev_ptr = unsafe { (api.wait_event)(ctx, -1.0) };
            if ev_ptr.is_null() {
                continue;
            }
            let mut evs = Vec::new();
            let mut first = Some(ev_ptr);
            while let Some(p) = first.take().or_else(|| {
                let next = unsafe { (api.wait_event)(ctx, 0.0) };
                (!next.is_null() && unsafe { (*next).event_id != MPV_EVENT_NONE }).then_some(next)
            }) {
                let ev = unsafe { &*p };
                match ev.event_id {
                    MPV_EVENT_NONE => break,
                    MPV_EVENT_SHUTDOWN => break 'outer,
                    MPV_EVENT_START_FILE => evs.push(MpvEvent::StartFile),
                    MPV_EVENT_FILE_LOADED => evs.push(MpvEvent::FileLoaded),
                    MPV_EVENT_PLAYBACK_RESTART => evs.push(MpvEvent::PlaybackRestart),
                    MPV_EVENT_END_FILE => {
                        if !ev.data.is_null() {
                            let ef = unsafe { &*(ev.data as *const MpvEventEndFile) };
                            let reason = match ef.reason {
                                MPV_END_FILE_REASON_EOF => "eof",
                                MPV_END_FILE_REASON_STOP => "stop",
                                MPV_END_FILE_REASON_QUIT => "quit",
                                MPV_END_FILE_REASON_ERROR => "error",
                                MPV_END_FILE_REASON_REDIRECT => "redirect",
                                _ => "",
                            };
                            let error = if ef.error < 0 {
                                let s = unsafe { (api.error_string)(ef.error) };
                                (!s.is_null()).then(|| unsafe { CStr::from_ptr(s) }.to_string_lossy().into_owned())
                            } else {
                                None
                            };
                            evs.push(MpvEvent::EndFile { reason: reason.into(), error });
                        }
                    }
                    MPV_EVENT_PROPERTY_CHANGE => {
                        if !ev.data.is_null() {
                            let prop = unsafe { &*(ev.data as *const MpvEventProperty) };
                            if !prop.name.is_null() {
                                let name = unsafe { CStr::from_ptr(prop.name) }.to_string_lossy().into_owned();
                                let val = if prop.data.is_null() {
                                    Value::Null
                                } else {
                                    match prop.format {
                                        MPV_FORMAT_FLAG => Value::Bool(unsafe { *(prop.data as *const i32) != 0 }),
                                        MPV_FORMAT_INT64 => Value::from(unsafe { *(prop.data as *const i64) }),
                                        MPV_FORMAT_DOUBLE => Value::from(unsafe { *(prop.data as *const f64) }),
                                        MPV_FORMAT_STRING => {
                                            let sp = unsafe { *(prop.data as *const *const c_char) };
                                            if sp.is_null() {
                                                Value::Null
                                            } else {
                                                Value::String(unsafe { CStr::from_ptr(sp) }.to_string_lossy().into_owned())
                                            }
                                        }
                                        _ => Value::Null,
                                    }
                                };
                                evs.push(MpvEvent::Prop(name, val));
                            }
                        }
                    }
                    _ => {}
                }
            }
            if !evs.is_empty() {
                on_out(Out::Events(evs));
            }
        }
        // Clear pointer under lock before destroying mpv so PlayerTx can never use-after-free.
        if let Ok(mut g) = wake_ctx.ptr.lock() {
            *g = 0;
        }
        unsafe {
            (api.terminate_destroy)(ctx);
        }
    });

    Some((PlayerTx::new(tx, Arc::new(move || wake_for_tx.wake())), join))
}
