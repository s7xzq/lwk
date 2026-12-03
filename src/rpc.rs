//! Local Windows Named Pipe JSON-lines RPC between the resident headless daemon
//! (`lowkeyd.exe`) and the ephemeral UI (`lowkey.exe`).
//!
//! Uses TWO separate one-way named pipes (`lowkey-rpc-ev` for daemon -> UI
//! snapshots and `lowkey-rpc-cmd` for UI -> daemon commands) so reads and
//! writes never share a synchronous Windows pipe handle and can never deadlock.

use core::ffi::c_void;
use serde_json::Value;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::windows::io::FromRawHandle;
use std::sync::{Arc, Mutex};

const PIPE_EV: &str = r"\\.\pipe\lowkey-rpc-ev";
const PIPE_CMD: &str = r"\\.\pipe\lowkey-rpc-cmd";

const PIPE_ACCESS_INBOUND: u32 = 0x0000_0001;
const PIPE_ACCESS_OUTBOUND: u32 = 0x0000_0002;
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

/// Thread-safe handle to write JSON-line snapshots to the currently connected UI.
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

/// Spawn the daemon's two-pipe accept loop. Sleeps on `ConnectNamedPipe` with
/// 0 wakeups/sec when no UI is open.
pub fn start_server(
    writer: UiWriter,
    on_connect: impl Fn() + Send + 'static,
    on_cmd: impl Fn(Value) + Send + 'static,
) {
    std::thread::spawn(move || {
        let ev_name = wide(PIPE_EV);
        let cmd_name = wide(PIPE_CMD);
        let invalid = -1isize as *mut c_void;
        loop {
            let h_ev = unsafe {
                CreateNamedPipeW(
                    ev_name.as_ptr(),
                    PIPE_ACCESS_OUTBOUND,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                    PIPE_UNLIMITED_INSTANCES,
                    65536,
                    0,
                    0,
                    std::ptr::null(),
                )
            };
            if h_ev.is_null() || h_ev == invalid {
                std::thread::sleep(std::time::Duration::from_millis(500));
                continue;
            }
            let h_cmd = unsafe {
                CreateNamedPipeW(
                    cmd_name.as_ptr(),
                    PIPE_ACCESS_INBOUND,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                    PIPE_UNLIMITED_INSTANCES,
                    0,
                    65536,
                    0,
                    std::ptr::null(),
                )
            };
            if h_cmd.is_null() || h_cmd == invalid {
                unsafe { CloseHandle(h_ev); }
                std::thread::sleep(std::time::Duration::from_millis(500));
                continue;
            }

            // Wait for UI to open the event pipe, then the command pipe.
            let ok_ev = unsafe { ConnectNamedPipe(h_ev, std::ptr::null_mut()) };
            if ok_ev == 0 && unsafe { GetLastError() } != ERROR_PIPE_CONNECTED {
                unsafe {
                    CloseHandle(h_ev);
                    CloseHandle(h_cmd);
                }
                continue;
            }
            let ok_cmd = unsafe { ConnectNamedPipe(h_cmd, std::ptr::null_mut()) };
            if ok_cmd == 0 && unsafe { GetLastError() } != ERROR_PIPE_CONNECTED {
                unsafe {
                    CloseHandle(h_ev);
                    CloseHandle(h_cmd);
                }
                continue;
            }

            let ev_file = unsafe { File::from_raw_handle(h_ev) };
            let cmd_file = unsafe { File::from_raw_handle(h_cmd) };
            writer.set(Some(ev_file));
            on_connect();

            // Read JSON-line commands from the connected UI until it closes.
            let reader = BufReader::new(cmd_file);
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
/// Returns `(read_events_pipe, write_commands_pipe)`.
#[allow(dead_code)]
pub fn connect_client() -> std::io::Result<(File, File)> {
    let read_pipe = OpenOptions::new().read(true).open(PIPE_EV)?;
    let write_pipe = OpenOptions::new().write(true).open(PIPE_CMD)?;
    Ok((read_pipe, write_pipe))
}
