//! Windows-specific glue: hidden child windows, CPU priority, Efficiency Mode
//! (EcoQoS), timer-resolution throttling, memory priority, working-set trim,
//! job objects, and opening Explorer/Notepad.

use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
const IDLE_PRIORITY_FLAG: u32 = 0x0000_0040;

#[link(name = "kernel32")]
extern "system" {
    fn SetProcessWorkingSetSize(
        h_process: *mut core::ffi::c_void,
        min_size: usize,
        max_size: usize,
    ) -> i32;
    fn SetProcessInformation(
        h_process: *mut core::ffi::c_void,
        info_class: u32,
        info: *const core::ffi::c_void,
        info_size: u32,
    ) -> i32;
}

/// Stop console tools (yt-dlp, ffmpeg) from flashing a window or touching our console.
pub fn hide_window(cmd: &mut Command) {
    cmd.creation_flags(CREATE_NO_WINDOW);
}

/// Hide window AND launch at IDLE priority so background work (prefetch, MP3
/// downloads) only uses spare CPU cycles and never competes with your game.
pub fn hide_window_idle(cmd: &mut Command) {
    cmd.creation_flags(CREATE_NO_WINDOW | IDLE_PRIORITY_FLAG);
}

/// Set lowkey's CPU priority, Windows Efficiency Mode (EcoQoS / E-core steering),
/// timer-resolution throttling, and low memory priority. Child processes inherit
/// priority and throttling automatically on Windows.
pub fn set_priority(name: &str, efficiency_mode: bool) {
    unsafe {
        use windows_sys::Win32::System::Threading::{
            GetCurrentProcess, SetPriorityClass, ABOVE_NORMAL_PRIORITY_CLASS,
            BELOW_NORMAL_PRIORITY_CLASS, IDLE_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS,
        };
        let proc = GetCurrentProcess();
        let class = match name {
            "idle" | "low" => IDLE_PRIORITY_CLASS,
            "normal" => NORMAL_PRIORITY_CLASS,
            "above_normal" | "abovenormal" => ABOVE_NORMAL_PRIORITY_CLASS,
            _ => BELOW_NORMAL_PRIORITY_CLASS,
        };
        SetPriorityClass(proc, class);

        let low_bg = efficiency_mode && !matches!(name, "normal" | "above_normal" | "abovenormal");

        #[repr(C)]
        struct PowerThrottlingState {
            version: u32,
            control_mask: u32,
            state_mask: u32,
        }
        const PROCESS_POWER_THROTTLING: u32 = 4;
        const EXEC_SPEED: u32 = 0x1;
        const IGNORE_TIMER_RES: u32 = 0x4;

        // 1) EcoQoS: steer background work onto E-cores and avoid CPU boosts.
        let eco = PowerThrottlingState {
            version: 1,
            control_mask: EXEC_SPEED,
            state_mask: if low_bg { EXEC_SPEED } else { 0 },
        };
        SetProcessInformation(
            proc as *mut core::ffi::c_void,
            PROCESS_POWER_THROTTLING,
            &eco as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<PowerThrottlingState>() as u32,
        );

        // 2) IgnoreTimerResolution (Windows 11): prevent raising system timer tick rate.
        let timer = PowerThrottlingState {
            version: 1,
            control_mask: IGNORE_TIMER_RES,
            state_mask: if low_bg { IGNORE_TIMER_RES } else { 0 },
        };
        SetProcessInformation(
            proc as *mut core::ffi::c_void,
            PROCESS_POWER_THROTTLING,
            &timer as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<PowerThrottlingState>() as u32,
        );

        // 3) Lower page-cache / working-set priority so game memory always wins.
        #[repr(C)]
        struct MemoryPriorityInfo {
            memory_priority: u32,
        }
        const PROCESS_MEMORY_PRIORITY: u32 = 0;
        let mem = MemoryPriorityInfo { memory_priority: if low_bg { 2 } else { 5 } };
        SetProcessInformation(
            proc as *mut core::ffi::c_void,
            PROCESS_MEMORY_PRIORITY,
            &mem as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<MemoryPriorityInfo>() as u32,
        );
    }
}

/// Ask Windows to trim unused pages from lowkey's working set (called when minimized/hidden).
pub fn trim_memory() {
    unsafe {
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        SetProcessWorkingSetSize(GetCurrentProcess() as *mut core::ffi::c_void, usize::MAX, usize::MAX);
    }
}

/// Put lowkey in a Windows job object so that mpv/yt-dlp are killed if lowkey
/// exits for any reason (window closed, crash, Task Manager). No orphaned music.
pub fn kill_children_on_exit() {
    unsafe {
        use windows_sys::Win32::System::JobObjects::*;
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return;
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags =
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const core::ffi::c_void,
            std::mem::size_of_val(&info) as u32,
        );
        AssignProcessToJobObject(job, GetCurrentProcess());
    }
}

pub fn open_folder(path: &Path) {
    let _ = std::fs::create_dir_all(path);
    let _ = Command::new("explorer")
        .arg(path)
        .creation_flags(CREATE_BREAKAWAY_FROM_JOB)
        .spawn();
}

/// Open a text file (the settings file) in Notepad.
pub fn open_file(path: &Path) {
    let _ = Command::new("notepad.exe")
        .arg(path)
        .creation_flags(CREATE_BREAKAWAY_FROM_JOB)
        .spawn();
}

/// A plain error dialog, for problems before the window exists.
pub fn error_box(text: &str) {
    unsafe {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
        let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
        let (t, c) = (wide(text), wide("lowkey"));
        MessageBoxW(std::ptr::null_mut(), t.as_ptr(), c.as_ptr(), MB_OK | MB_ICONERROR);
    }
}
