//! Runs mpv as a hidden, audio-only background process on Windows and talks to
//! it over its JSON IPC named pipe using overlapped I/O.
//!
//! The mpv IPC thread sleeps on `WaitForMultipleObjects(wake_event, read_event)`
//! with literally 0 wakeups/sec while music plays, waking instantly (0 ms) when
//! a command/hotkey is sent or when mpv emits an event (like end-of-file).

use core::ffi::c_void;
use serde_json::{json, Value};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const REQ_TIME: u64 = 1;

pub enum MpvEvent {
    Prop(String, Value),
    StartFile,
    FileLoaded,
    PlaybackRestart,
    EndFile { reason: String, error: Option<String> },
    Reply { id: u64, ok: bool, data: Value },
}

#[derive(Clone)]
pub struct MpvOptions {
    pub mpv: PathBuf,
    pub ytdlp: Option<PathBuf>,
    pub volume: f64,
    pub buffer_secs: u32,
    pub extra: Vec<String>,
}

pub enum Cmd {
    Send(Value),
    SendId(Value, u64),
    Quit,
}

pub enum Out {
    Events(Vec<MpvEvent>),
    Restarted,
    Failed(String),
}

pub struct PlayerTx {
    tx: Sender<Cmd>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl PlayerTx {
    pub fn new(tx: Sender<Cmd>, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        Self { tx, wake }
    }

    pub fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
        (self.wake)();
    }
}

struct Mpv {
    log: Option<std::fs::File>,
    child: Child,
    conn: Conn,
    buf: Vec<u8>,
    next_id: u64,
    dead: bool,
}

fn ipc_path() -> String {
    format!(r"\\.\pipe\lowkey-{}", std::process::id())
}

impl Mpv {
    fn start(o: &MpvOptions) -> Result<Mpv, String> {
        const LADDER: &[&[&str]] = &[
            // mpv 0.40+
            &["--load-console=no", "--load-commands=no", "--load-select=no", "--load-positioning=no", "--load-context-menu=no"],
            &["--load-console=no", "--load-select=no"],
            // mpv 0.33 - 0.39
            &["--load-osd-console=no"],
            &[],
        ];
        let mut last = String::new();
        for (i, extra) in LADDER.iter().enumerate() {
            match Self::start_with(o, true, extra) {
                Ok(m) => return Ok(m),
                Err((retry, e)) => {
                    last = e;
                    if !retry || i == LADDER.len() - 1 {
                        break;
                    }
                }
            }
        }
        Self::start_with(o, false, &[]).map_err(|(_, e)| if last.is_empty() { e } else { last })
    }

    fn start_with(o: &MpvOptions, optional: bool, extra_opts: &[&str]) -> Result<Mpv, (bool, String)> {
        let ipc = ipc_path();
        let mut cmd = Command::new(&o.mpv);
        cmd.arg("--no-config")
            .arg("--idle=yes")
            .arg("--no-video")
            .arg("--force-window=no")
            .arg("--no-terminal")
            .arg(format!("--input-ipc-server={ipc}"))
            .arg("--ytdl-format=bestaudio/best")
            .arg(format!("--volume={}", o.volume.round()))
            .arg("--cache=yes")
            .arg(format!("--cache-secs={}", o.buffer_secs))
            .arg("--demuxer-max-bytes=12MiB")
            .arg("--demuxer-max-back-bytes=1MiB");
        let mut script_opts =
            String::from("ytdl_hook-exclude=googlevideo%.com|sndcdn%.com|soundcloud%.cloud|127%.0%.0%.1|localhost");
        if let Some(y) = &o.ytdlp {
            let s = y.to_string_lossy();
            if !s.contains(',') {
                script_opts.push_str(&format!(",ytdl_hook-ytdl_path={s}"));
            }
        }
        cmd.arg(format!("--script-opts={script_opts}"));
        if optional {
            cmd.args([
                "--osc=no",
                "--sub=no",
                "--audio-display=no",
                "--ad-lavc-threads=1",
                "--audio-buffer=0.25",
                "--hr-seek=no",
                "--msg-level=all=no",
                "--load-stats-overlay=no",
                "--load-auto-profiles=no",
                "--input-default-bindings=no",
                "--audio-client-name=lowkey",
            ]);
            cmd.args(extra_opts);
        }
        cmd.args(&o.extra);
        cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        crate::platform::hide_window(&mut cmd);

        let mut child = cmd
            .spawn()
            .map_err(|e| (false, format!("couldn't start mpv ({}): {e}", o.mpv.display())))?;
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            if let Ok(Some(st)) = child.try_wait() {
                return Err((true, format!("mpv exited right away ({st})")));
            }
            if let Some(conn) = Conn::connect(&ipc) {
                let mut log = std::env::var_os("LOWKEY_DEBUG_LOG")
                    .and_then(|p| std::fs::OpenOptions::new().create(true).append(true).open(p).ok());
                if let Some(f) = &mut log {
                    let _ = writeln!(f, "## mpv started with extra options: {extra_opts:?} (optional={optional})");
                }
                let mut m = Mpv { log, child, conn, buf: Vec::new(), next_id: 100, dead: false };
                for (i, p) in ["pause", "volume", "duration", "media-title", "idle-active", "paused-for-cache"]
                    .iter()
                    .enumerate()
                {
                    m.send(json!(["observe_property", i + 1, p]));
                }
                return Ok(m);
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                return Err((false, "mpv started but never opened its control pipe".into()));
            }
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn send(&mut self, cmd: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.send_id(cmd, id);
        id
    }

    fn send_id(&mut self, cmd: Value, id: u64) {
        if self.dead {
            return;
        }
        let mut line = json!({ "command": cmd, "request_id": id }).to_string();
        line.push('\n');
        if let Some(f) = &mut self.log {
            let _ = write!(f, ">> {line}");
        }
        if !self.conn.write_all(line.as_bytes()) {
            self.dead = true;
        }
    }

    fn pump_events(&mut self) -> Vec<MpvEvent> {
        let mut out = Vec::new();
        if self.dead {
            return out;
        }
        if !self.conn.pump_reads(&mut self.buf) {
            self.dead = true;
        }
        while let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=pos).collect();
            let text = String::from_utf8_lossy(&line);
            if let Some(f) = &mut self.log {
                let _ = write!(f, "<< {text}");
            }
            if let Ok(v) = serde_json::from_str::<Value>(text.trim()) {
                if let Some(e) = parse_event(&v) {
                    out.push(e);
                }
            }
        }
        out
    }

    fn read_event(&self) -> *mut c_void {
        self.conn.read_ev
    }
}

pub fn spawn(
    mut opts: MpvOptions,
    pid: Arc<AtomicU32>,
    on_out: impl Fn(Out) + Send + 'static,
) -> (PlayerTx, std::thread::JoinHandle<()>) {
    let (tx, rx) = channel::<Cmd>();
    let wake = Arc::new(WakeEvent::new());
    let wake_bg = wake.clone();
    let join = std::thread::spawn(move || {
        let mut mpv = match Mpv::start(&opts) {
            Ok(m) => {
                pid.store(m.pid(), Ordering::Relaxed);
                Some(m)
            }
            Err(e) => {
                on_out(Out::Failed(e));
                None
            }
        };
        let mut last_try = Instant::now();
        'outer: loop {
            // 1. Drain any queued commands from the UI / hotkey / tray threads.
            wake_bg.reset();
            loop {
                match rx.try_recv() {
                    Ok(Cmd::Quit) => break 'outer,
                    Ok(Cmd::Send(v)) => {
                        if let Some(m) = mpv.as_mut() {
                            m.send(v);
                        }
                    }
                    Ok(Cmd::SendId(v, id)) => {
                        if let Some(m) = mpv.as_mut() {
                            m.send_id(v, id);
                        }
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => break 'outer,
                }
            }

            // 2. Drain any completed pipe reads and arm the next overlapped read.
            if let Some(m) = mpv.as_mut() {
                let evs = m.pump_events();
                for e in &evs {
                    if let MpvEvent::Prop(name, v) = e {
                        if name == "volume" {
                            if let Some(x) = v.as_f64() {
                                opts.volume = x;
                            }
                        }
                    }
                }
                if !evs.is_empty() {
                    on_out(Out::Events(evs));
                }
                if m.dead {
                    mpv = None;
                    pid.store(0, Ordering::Relaxed);
                }
            }

            // 3. Sleep with 0 wakeups/sec until either a command or pipe event arrives.
            if let Some(m) = mpv.as_ref() {
                let handles = [wake_bg.0, m.read_event()];
                unsafe {
                    WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE);
                }
            } else {
                let elapsed = last_try.elapsed();
                if elapsed >= Duration::from_secs(5) {
                    last_try = Instant::now();
                    match Mpv::start(&opts) {
                        Ok(m) => {
                            pid.store(m.pid(), Ordering::Relaxed);
                            mpv = Some(m);
                            on_out(Out::Restarted);
                        }
                        Err(e) => on_out(Out::Failed(e)),
                    }
                } else {
                    let wait_ms = (Duration::from_secs(5) - elapsed).as_millis().min(5000) as u32;
                    unsafe {
                        WaitForSingleObject(wake_bg.0, wait_ms.max(1));
                    }
                }
            }
        }
        drop(mpv);
    });
    (PlayerTx::new(tx, Arc::new(move || wake.signal())), join)
}

fn parse_event(v: &Value) -> Option<MpvEvent> {
    if let Some(ev) = v.get("event").and_then(Value::as_str) {
        return match ev {
            "property-change" => Some(MpvEvent::Prop(
                v.get("name")?.as_str()?.to_string(),
                v.get("data").cloned().unwrap_or(Value::Null),
            )),
            "start-file" => Some(MpvEvent::StartFile),
            "file-loaded" => Some(MpvEvent::FileLoaded),
            "playback-restart" => Some(MpvEvent::PlaybackRestart),
            "end-file" => Some(MpvEvent::EndFile {
                reason: v.get("reason").and_then(Value::as_str).unwrap_or("").to_string(),
                error: v.get("file_error").and_then(Value::as_str).map(String::from),
            }),
            _ => None,
        };
    }
    let id = v.get("request_id")?.as_u64()?;
    Some(MpvEvent::Reply {
        id,
        ok: v.get("error").and_then(Value::as_str) == Some("success"),
        data: v.get("data").cloned().unwrap_or(Value::Null),
    })
}

impl Drop for Mpv {
    fn drop(&mut self) {
        self.send(json!(["quit"]));
        let until = Instant::now() + Duration::from_millis(600);
        while Instant::now() < until {
            if let Ok(Some(_)) = self.child.try_wait() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ------------------------------------------------ Windows Overlapped Pipe I/O

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;
const OPEN_EXISTING: u32 = 3;
const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
const ERROR_IO_PENDING: u32 = 997;
const WAIT_OBJECT_0: u32 = 0;
const INFINITE: u32 = 0xFFFF_FFFF;

#[repr(C)]
struct Overlapped {
    internal: usize,
    internal_high: usize,
    offset: u32,
    offset_high: u32,
    h_event: *mut c_void,
}

#[link(name = "kernel32")]
extern "system" {
    fn CreateFileW(
        lp_file_name: *const u16,
        dw_desired_access: u32,
        dw_share_mode: u32,
        lp_security_attributes: *const c_void,
        dw_creation_disposition: u32,
        dw_flags_and_attributes: u32,
        h_template_file: *mut c_void,
    ) -> *mut c_void;
    fn CreateEventW(
        lp_event_attributes: *const c_void,
        b_manual_reset: i32,
        b_initial_state: i32,
        lp_name: *const u16,
    ) -> *mut c_void;
    fn SetEvent(h_event: *mut c_void) -> i32;
    fn ResetEvent(h_event: *mut c_void) -> i32;
    fn ReadFile(
        h_file: *mut c_void,
        lp_buffer: *mut u8,
        n_number_of_bytes_to_read: u32,
        lp_number_of_bytes_read: *mut u32,
        lp_overlapped: *mut Overlapped,
    ) -> i32;
    fn WriteFile(
        h_file: *mut c_void,
        lp_buffer: *const u8,
        n_number_of_bytes_to_write: u32,
        lp_number_of_bytes_written: *mut u32,
        lp_overlapped: *mut Overlapped,
    ) -> i32;
    fn GetOverlappedResult(
        h_file: *mut c_void,
        lp_overlapped: *const Overlapped,
        lp_number_of_bytes_transferred: *mut u32,
        b_wait: i32,
    ) -> i32;
    fn WaitForMultipleObjects(
        n_count: u32,
        lp_handles: *const *mut c_void,
        b_wait_all: i32,
        dw_milliseconds: u32,
    ) -> u32;
    fn WaitForSingleObject(h_handle: *mut c_void, dw_milliseconds: u32) -> u32;
    fn CancelIoEx(h_file: *mut c_void, lp_overlapped: *const Overlapped) -> i32;
    fn CloseHandle(h_object: *mut c_void) -> i32;
    fn GetLastError() -> u32;
}

struct WakeEvent(*mut c_void);
unsafe impl Send for WakeEvent {}
unsafe impl Sync for WakeEvent {}

impl WakeEvent {
    fn new() -> Self {
        Self(unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) })
    }
    fn signal(&self) {
        if !self.0.is_null() {
            unsafe {
                SetEvent(self.0);
            }
        }
    }
    fn reset(&self) {
        if !self.0.is_null() {
            unsafe {
                ResetEvent(self.0);
            }
        }
    }
}

impl Drop for WakeEvent {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

struct Conn {
    pipe: *mut c_void,
    read_ev: *mut c_void,
    write_ev: *mut c_void,
    read_ov: Box<Overlapped>,
    read_buf: Box<[u8; 8192]>,
    read_pending: bool,
}

impl Conn {
    fn connect(path: &str) -> Option<Conn> {
        let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        let invalid = -1isize as *mut c_void;
        unsafe {
            let pipe = CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                std::ptr::null_mut(),
            );
            if pipe.is_null() || pipe == invalid {
                return None;
            }
            let read_ev = CreateEventW(std::ptr::null(), 1, 0, std::ptr::null());
            let write_ev = CreateEventW(std::ptr::null(), 1, 0, std::ptr::null());
            if read_ev.is_null() || write_ev.is_null() {
                if !read_ev.is_null() {
                    CloseHandle(read_ev);
                }
                if !write_ev.is_null() {
                    CloseHandle(write_ev);
                }
                CloseHandle(pipe);
                return None;
            }
            Some(Conn {
                pipe,
                read_ev,
                write_ev,
                read_ov: Box::new(Overlapped {
                    internal: 0,
                    internal_high: 0,
                    offset: 0,
                    offset_high: 0,
                    h_event: read_ev,
                }),
                read_buf: Box::new([0u8; 8192]),
                read_pending: false,
            })
        }
    }

    fn pump_reads(&mut self, out: &mut Vec<u8>) -> bool {
        unsafe {
            loop {
                if self.read_pending {
                    if WaitForSingleObject(self.read_ev, 0) != WAIT_OBJECT_0 {
                        return true;
                    }
                    let mut got: u32 = 0;
                    let ok = GetOverlappedResult(self.pipe, &*self.read_ov, &mut got, 0);
                    self.read_pending = false;
                    if ok == 0 || got == 0 {
                        return false;
                    }
                    out.extend_from_slice(&self.read_buf[..got as usize]);
                }
                ResetEvent(self.read_ev);
                *self.read_ov = Overlapped {
                    internal: 0,
                    internal_high: 0,
                    offset: 0,
                    offset_high: 0,
                    h_event: self.read_ev,
                };
                let mut got: u32 = 0;
                let ok = ReadFile(
                    self.pipe,
                    self.read_buf.as_mut_ptr(),
                    self.read_buf.len() as u32,
                    &mut got,
                    &mut *self.read_ov,
                );
                if ok != 0 {
                    if got == 0 {
                        return false;
                    }
                    out.extend_from_slice(&self.read_buf[..got as usize]);
                } else {
                    if GetLastError() == ERROR_IO_PENDING {
                        self.read_pending = true;
                        return true;
                    }
                    return false;
                }
            }
        }
    }

    fn write_all(&mut self, mut data: &[u8]) -> bool {
        unsafe {
            while !data.is_empty() {
                ResetEvent(self.write_ev);
                let mut ov = Overlapped {
                    internal: 0,
                    internal_high: 0,
                    offset: 0,
                    offset_high: 0,
                    h_event: self.write_ev,
                };
                let mut written: u32 = 0;
                let chunk = data.len().min(65536) as u32;
                let ok = WriteFile(self.pipe, data.as_ptr(), chunk, &mut written, &mut ov);
                if ok == 0 {
                    if GetLastError() != ERROR_IO_PENDING {
                        return false;
                    }
                    if GetOverlappedResult(self.pipe, &ov, &mut written, 1) == 0 {
                        return false;
                    }
                }
                if written == 0 {
                    return false;
                }
                data = &data[written as usize..];
            }
            true
        }
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        unsafe {
            if self.read_pending {
                CancelIoEx(self.pipe, &*self.read_ov);
                let mut got: u32 = 0;
                GetOverlappedResult(self.pipe, &*self.read_ov, &mut got, 1);
                self.read_pending = false;
            }
            CloseHandle(self.pipe);
            CloseHandle(self.read_ev);
            CloseHandle(self.write_ev);
        }
    }
}
