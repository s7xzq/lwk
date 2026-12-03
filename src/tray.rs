//! Windows system tray icon for `lowkeyd.exe` on its own sleeping message-loop
//! thread (0 wakeups until clicked). Left-click opens the ephemeral UI;
//! right-click offers playback controls and Quit.

use core::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug)]
pub enum TrayAction {
    OpenUi,
    PlayPause,
    Next,
    Previous,
    Mute,
    Quit,
}

static TRAY_HWND: AtomicUsize = AtomicUsize::new(0);
static TASKBAR_MSG: AtomicUsize = AtomicUsize::new(0);
static CALLBACK: OnceLock<Box<dyn Fn(TrayAction) + Send + Sync>> = OnceLock::new();

const WM_DESTROY: u32 = 0x0002;
const WM_CLOSE: u32 = 0x0010;
const WM_COMMAND: u32 = 0x0111;
const WM_LBUTTONUP: u32 = 0x0202;
const WM_LBUTTONDBLCLK: u32 = 0x0203;
const WM_RBUTTONUP: u32 = 0x0205;
const WM_TRAY: u32 = 0x8000 + 1;

const NIM_ADD: u32 = 0x0000_0000;
const NIM_MODIFY: u32 = 0x0000_0001;
const NIM_DELETE: u32 = 0x0000_0002;
const NIF_MESSAGE: u32 = 0x0000_0001;
const NIF_ICON: u32 = 0x0000_0002;
const NIF_TIP: u32 = 0x0000_0004;

const MF_STRING: u32 = 0x0000_0000;
const MF_SEPARATOR: u32 = 0x0000_0800;
const TPM_BOTTOMALIGN: u32 = 0x0020;
const TPM_LEFTALIGN: u32 = 0x0000;

const ID_OPEN: usize = 1001;
const ID_PLAY_PAUSE: usize = 1002;
const ID_NEXT: usize = 1003;
const ID_PREV: usize = 1004;
const ID_MUTE: usize = 1005;
const ID_QUIT: usize = 1006;

#[repr(C)]
struct Point {
    x: i32,
    y: i32,
}

#[repr(C)]
struct Msg {
    hwnd: *mut c_void,
    message: u32,
    w_param: usize,
    l_param: isize,
    time: u32,
    pt: Point,
}

#[repr(C)]
struct WndClassW {
    style: u32,
    lpfn_wnd_proc: unsafe extern "system" fn(*mut c_void, u32, usize, isize) -> isize,
    cb_cls_extra: i32,
    cb_wnd_extra: i32,
    h_instance: *mut c_void,
    h_icon: *mut c_void,
    h_cursor: *mut c_void,
    h_br_background: *mut c_void,
    lpsz_menu_name: *const u16,
    lpsz_class_name: *const u16,
}

#[repr(C)]
struct NotifyIconDataW {
    cb_size: u32,
    hwnd: *mut c_void,
    u_id: u32,
    u_flags: u32,
    u_callback_message: u32,
    h_icon: *mut c_void,
    sz_tip: [u16; 128],
    dw_state: u32,
    dw_state_mask: u32,
    sz_info: [u16; 256],
    u_version: u32,
    sz_info_title: [u16; 64],
    dw_info_flags: u32,
    guid_item: [u8; 16],
    h_balloon_icon: *mut c_void,
}

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(lp_module_name: *const u16) -> *mut c_void;
}

#[link(name = "user32")]
extern "system" {
    fn RegisterClassW(lp_wnd_class: *const WndClassW) -> u16;
    fn CreateWindowExW(
        dw_ex_style: u32,
        lp_class_name: *const u16,
        lp_window_name: *const u16,
        dw_style: u32,
        x: i32,
        y: i32,
        n_width: i32,
        n_height: i32,
        h_wnd_parent: *mut c_void,
        h_menu: *mut c_void,
        h_instance: *mut c_void,
        lp_param: *mut c_void,
    ) -> *mut c_void;
    fn DefWindowProcW(hwnd: *mut c_void, msg: u32, w_param: usize, l_param: isize) -> isize;
    fn GetMessageW(lp_msg: *mut Msg, hwnd: *mut c_void, min: u32, max: u32) -> i32;
    fn TranslateMessage(lp_msg: *const Msg) -> i32;
    fn DispatchMessageW(lp_msg: *const Msg) -> isize;
    fn PostMessageW(hwnd: *mut c_void, msg: u32, w_param: usize, l_param: isize) -> i32;
    fn PostQuitMessage(exit_code: i32);
    fn DestroyWindow(hwnd: *mut c_void) -> i32;
    fn LoadIconW(h_instance: *mut c_void, lp_icon_name: *const u16) -> *mut c_void;
    fn RegisterWindowMessageW(lp_string: *const u16) -> u32;
    fn CreatePopupMenu() -> *mut c_void;
    fn AppendMenuW(h_menu: *mut c_void, u_flags: u32, u_id: usize, lp_new_item: *const u16) -> i32;
    fn TrackPopupMenu(
        h_menu: *mut c_void,
        u_flags: u32,
        x: i32,
        y: i32,
        n_reserved: i32,
        hwnd: *mut c_void,
        prc_rect: *const c_void,
    ) -> i32;
    fn DestroyMenu(h_menu: *mut c_void) -> i32;
    fn GetCursorPos(lp_point: *mut Point) -> i32;
    fn SetForegroundWindow(hwnd: *mut c_void) -> i32;
}

#[link(name = "shell32")]
extern "system" {
    fn Shell_NotifyIconW(dw_message: u32, lp_data: *const NotifyIconDataW) -> i32;
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn fill_tip(buf: &mut [u16; 128], text: &str) {
    *buf = [0u16; 128];
    for (dst, ch) in buf.iter_mut().take(127).zip(text.encode_utf16()) {
        *dst = ch;
    }
}

unsafe fn add_icon(hwnd: *mut c_void, tip: &str) {
    let hinst = GetModuleHandleW(std::ptr::null());
    let icon = LoadIconW(hinst, 1 as *const u16);
    let mut nid: NotifyIconDataW = std::mem::zeroed();
    nid.cb_size = std::mem::size_of::<NotifyIconDataW>() as u32;
    nid.hwnd = hwnd;
    nid.u_id = 1;
    nid.u_flags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.u_callback_message = WM_TRAY;
    nid.h_icon = icon;
    fill_tip(&mut nid.sz_tip, tip);
    Shell_NotifyIconW(NIM_ADD, &nid);
}

unsafe fn remove_icon(hwnd: *mut c_void) {
    let mut nid: NotifyIconDataW = std::mem::zeroed();
    nid.cb_size = std::mem::size_of::<NotifyIconDataW>() as u32;
    nid.hwnd = hwnd;
    nid.u_id = 1;
    Shell_NotifyIconW(NIM_DELETE, &nid);
}

pub fn set_tooltip(text: &str) {
    let hwnd = TRAY_HWND.load(Ordering::Relaxed) as *mut c_void;
    if hwnd.is_null() {
        return;
    }
    unsafe {
        let mut nid: NotifyIconDataW = std::mem::zeroed();
        nid.cb_size = std::mem::size_of::<NotifyIconDataW>() as u32;
        nid.hwnd = hwnd;
        nid.u_id = 1;
        nid.u_flags = NIF_TIP;
        fill_tip(&mut nid.sz_tip, text);
        Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

unsafe fn show_menu(hwnd: *mut c_void) {
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return;
    }
    let add = |id: usize, label: &str| {
        let w = wide(label);
        AppendMenuW(menu, MF_STRING, id, w.as_ptr());
    };
    add(ID_OPEN, "Open lowkey");
    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    add(ID_PLAY_PAUSE, "Play / Pause");
    add(ID_NEXT, "Next song");
    add(ID_PREV, "Previous song");
    add(ID_MUTE, "Mute / Unmute");
    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    add(ID_QUIT, "Quit");

    let mut pt = Point { x: 0, y: 0 };
    GetCursorPos(&mut pt);
    SetForegroundWindow(hwnd);
    TrackPopupMenu(menu, TPM_LEFTALIGN | TPM_BOTTOMALIGN, pt.x, pt.y, 0, hwnd, std::ptr::null());
    DestroyMenu(menu);
}

fn emit(a: TrayAction) {
    if let Some(cb) = CALLBACK.get() {
        cb(a);
    }
}

unsafe extern "system" fn wnd_proc(hwnd: *mut c_void, msg: u32, w_param: usize, l_param: isize) -> isize {
    let tb = TASKBAR_MSG.load(Ordering::Relaxed) as u32;
    if tb != 0 && msg == tb {
        add_icon(hwnd, "lowkey");
        return 0;
    }
    match msg {
        WM_TRAY => {
            let ev = (l_param as u32) & 0xFFFF;
            match ev {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => emit(TrayAction::OpenUi),
                WM_RBUTTONUP => show_menu(hwnd),
                _ => {}
            }
            0
        }
        WM_COMMAND => {
            match w_param & 0xFFFF {
                ID_OPEN => emit(TrayAction::OpenUi),
                ID_PLAY_PAUSE => emit(TrayAction::PlayPause),
                ID_NEXT => emit(TrayAction::Next),
                ID_PREV => emit(TrayAction::Previous),
                ID_MUTE => emit(TrayAction::Mute),
                ID_QUIT => emit(TrayAction::Quit),
                _ => {}
            }
            0
        }
        WM_CLOSE => {
            remove_icon(hwnd);
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            TRAY_HWND.store(0, Ordering::Relaxed);
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, w_param, l_param),
    }
}

pub fn start(on_action: impl Fn(TrayAction) + Send + Sync + 'static) {
    let _ = CALLBACK.set(Box::new(on_action));
    std::thread::spawn(|| unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let cls = wide("lowkey_tray_wnd");
        let wc = WndClassW {
            style: 0,
            lpfn_wnd_proc: wnd_proc,
            cb_cls_extra: 0,
            cb_wnd_extra: 0,
            h_instance: hinst,
            h_icon: std::ptr::null_mut(),
            h_cursor: std::ptr::null_mut(),
            h_br_background: std::ptr::null_mut(),
            lpsz_menu_name: std::ptr::null(),
            lpsz_class_name: cls.as_ptr(),
        };
        RegisterClassW(&wc);
        let tb_name = wide("TaskbarCreated");
        TASKBAR_MSG.store(RegisterWindowMessageW(tb_name.as_ptr()) as usize, Ordering::Relaxed);
        let hwnd = CreateWindowExW(
            0,
            cls.as_ptr(),
            cls.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null_mut(),
        );
        if hwnd.is_null() {
            return;
        }
        TRAY_HWND.store(hwnd as usize, Ordering::Relaxed);
        add_icon(hwnd, "lowkey");
        let mut msg: Msg = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    });
}

pub fn stop() {
    let hwnd = TRAY_HWND.load(Ordering::Relaxed) as *mut c_void;
    if !hwnd.is_null() {
        unsafe {
            PostMessageW(hwnd, WM_CLOSE, 0, 0);
        }
    }
}
