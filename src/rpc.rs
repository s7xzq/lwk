//! Local Windows Named Pipe JSON-lines RPC (`\\.\pipe\lowkey-rpc`) between
//! the resident headless daemon (`lowkeyd.exe`) and the ephemeral UI (`lowkey.exe`).

use core::ffi::c_void;
use serde_json::Value;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::windows::io::FromRawHandle;
use std::sync::{Arc, Mutex};

pub const PIPE_NAME: &str = r"\\.\pipe\lowkey-rpc";

const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;
const PIPE_TYPE_BYTE: u32 = 0x0000_0000;
const PIPE_READMODE_BYTE: u32 = 0x0000_0000;
const PIPE_WAIT: u32 = 0x0000_0000;
const PIPE_UNLIMITED_INSTANCES: u32 = 255;
const ERROR_PIPE_CONNECTED: u32 = 535;
const ERROR_ALREADY_EXISTS: u32 = 183;

#[link(name = "kernel32")]
extern "system" {
    fn CreateNamedPipeW(
        lp_name: *const u16,
        dw_open_mode: u32,
        dw_pipe_mode: u32,
        n_max_instances: u32,
        n_out_buffer_size: u32,
        n_in_buffer_size: u32,
        n_default_time_out: u32,
        lp_security_attributes: *const c_void,
    ) -> *mut c_void;
    fn ConnectNamedPipe(h_named_pipe: *mut c_void, lp_overlapped: *mut c_void) -> i32;
    fn CloseHandle(h_object: *mut c_void) -> i32;
    fn GetLastError() -> u32;
    fn CreateMutexW(lp_mutex_attributes: *const c_void, b_initial_owner: i32, lp_name: *const u16) -> *mut c_void;
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Acquire a per-user named mutex so only one `lowkeyd.exe` runs at a time.
/// Returns `None` if another instance already owns it.
pub fn acquire_daemon_lock() -> Option<usize> {
    let name = wide(r"Local\lowkeyd_single_instance");
    unsafe {
        let h = CreateMutexW(std::ptr::null(), 1, name.as_ptr());
        if h.is_null() {
            return None;
        }
        if GetLastError() == ERROR_ALREADY_EXISTS {
            CloseHandle(h);
            return None;
        }
        Some(h as usize)
    }
}

/// Thread-safe handle to write JSON-line messages to the currently connected UI.
#[derive(Clone, Default)]
pub struct UiWriter {
    inner: Arc<Mutex<Option<File>>>,
}

impl UiWriter {
    pub fn set(&self, f: Option<File>) {
        if let Ok(mut g) = self.inner.lock() {
            *g = f;
        }
    }

    pub fn is_connected(&self) -> bool {
        self.inner.lock().map(|g| g.is_some()).unwrap_or(false)
    }

    pub fn send(&self, v: &Value) {
        let Ok(mut g) = self.inner.lock() else { return };
        let Some(f) = g.as_mut() else { return };
        let mut line = v.to_string();
        line.push('\n');
        if f.write_all(line.as_bytes()).is_err() || f.flush().is_err() {
            *g = None;
        }
    }
}

/// Spawn the daemon's named-pipe accept loop. Sleeps on `ConnectNamedPipe` with
/// 0 wakeups/sec when no UI is open.
pub fn start_server(
    writer: UiWriter,
    on_connect: impl Fn() + Send + 'static,
    on_cmd: impl Fn(Value) + Send + 'static,
) {
    std::thread::spawn(move || {
        let name = wide(PIPE_NAME);
        let invalid = -1isize as *mut c_void;
        loop {
            let h = unsafe {
                CreateNamedPipeW(
                    name.as_ptr(),
                    PIPE_ACCESS_DUPLEX,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                    PIPE_UNLIMITED_INSTANCES,
                    65536,
                    65536,
                    0,
                    std::ptr::null(),
                )
            };
            if h.is_null() || h == invalid {
                std::thread::sleep(std::time::Duration::from_millis(500));
                continue;
            }
            let ok = unsafe { ConnectNamedPipe(h, std::ptr::null_mut()) };
            if ok == 0 && unsafe { GetLastError() } != ERROR_PIPE_CONNECTED {
                unsafe {
                    CloseHandle(h);
                }
                continue;
            }
            let file = unsafe { File::from_raw_handle(h) };
            let Ok(write_clone) = file.try_clone() else {
                continue;
            };
            writer.set(Some(write_clone));
            on_connect();

            // Read JSON-line commands from the connected UI until it closes.
            let reader = BufReader::new(file);
            for line in reader.lines() {
                let Ok(line) = line else { break };
                if let Ok(v) = serde_json::from_str::<Value>(line.trim()) {
                    on_cmd(v);
                }
            }
            writer.set(None);
        }
    });
}

/// Connect to a running `lowkeyd.exe` from the ephemeral UI (`lowkey.exe`).
#[allow(dead_code)]
pub fn connect_client() -> std::io::Result<(File, File)> {
    let f = OpenOptions::new().read(true).write(true).open(PIPE_NAME)?;
    let w = f.try_clone()?;
    Ok((f, w))
}
