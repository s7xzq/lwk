//! In-process HTTPS requests using Windows' built-in WinHTTP (winhttp.dll).
//! Replaces spawning curl.exe on every SoundCloud API call and keeps one
//! persistent session handle for automatic TLS/connection pooling.

use core::ffi::c_void;
use std::sync::OnceLock;

const WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY: u32 = 4;
const WINHTTP_FLAG_SECURE: u32 = 0x0080_0000;
const WINHTTP_QUERY_STATUS_CODE: u32 = 19;
const WINHTTP_QUERY_FLAG_NUMBER: u32 = 0x2000_0000;
const WINHTTP_ADDREQ_FLAG_ADD: u32 = 0x2000_0000;
const WINHTTP_ADDREQ_FLAG_REPLACE: u32 = 0x8000_0000;

#[link(name = "winhttp")]
extern "system" {
    fn WinHttpOpen(
        psz_agent_w: *const u16,
        dw_access_type: u32,
        psz_proxy_w: *const u16,
        psz_proxy_bypass_w: *const u16,
        dw_flags: u32,
    ) -> *mut c_void;
    fn WinHttpSetTimeouts(
        h_internet: *mut c_void,
        resolve_timeout: i32,
        connect_timeout: i32,
        send_timeout: i32,
        receive_timeout: i32,
    ) -> i32;
    fn WinHttpConnect(
        h_session: *mut c_void,
        pswz_server_name: *const u16,
        n_server_port: u16,
        dw_reserved: u32,
    ) -> *mut c_void;
    fn WinHttpOpenRequest(
        h_connect: *mut c_void,
        pwsz_verb: *const u16,
        pwsz_object_name: *const u16,
        pwsz_version: *const u16,
        pwsz_referrer: *const u16,
        ppwsz_accept_types: *const *const u16,
        dw_flags: u32,
    ) -> *mut c_void;
    fn WinHttpAddRequestHeaders(
        h_request: *mut c_void,
        lpsz_headers: *const u16,
        dw_headers_length: u32,
        dw_modifiers: u32,
    ) -> i32;
    fn WinHttpSendRequest(
        h_request: *mut c_void,
        lpsz_headers: *const u16,
        dw_headers_length: u32,
        lp_optional: *const c_void,
        dw_optional_length: u32,
        dw_total_length: u32,
        dw_context: usize,
    ) -> i32;
    fn WinHttpReceiveResponse(h_request: *mut c_void, lp_reserved: *mut c_void) -> i32;
    fn WinHttpQueryHeaders(
        h_request: *mut c_void,
        dw_info_level: u32,
        pwsz_name: *const u16,
        lp_buffer: *mut c_void,
        lpdw_buffer_length: *mut u32,
        lpdw_index: *mut u32,
    ) -> i32;
    fn WinHttpReadData(
        h_request: *mut c_void,
        lp_buffer: *mut u8,
        dw_number_of_bytes_to_read: u32,
        lpdw_number_of_bytes_read: *mut u32,
    ) -> i32;
    fn WinHttpCloseHandle(h_internet: *mut c_void) -> i32;
}

struct Handle(*mut c_void);
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                WinHttpCloseHandle(self.0);
            }
        }
    }
}

static SESSION: OnceLock<Option<Handle>> = OnceLock::new();

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn session(ua: &str) -> Option<*mut c_void> {
    SESSION
        .get_or_init(|| unsafe {
            let agent = wide(ua);
            let h = WinHttpOpen(
                agent.as_ptr(),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                std::ptr::null(),
                std::ptr::null(),
                0,
            );
            if h.is_null() {
                None
            } else {
                WinHttpSetTimeouts(h, 10_000, 10_000, 15_000, 20_000);
                Some(Handle(h))
            }
        })
        .as_ref()
        .map(|h| h.0)
}

fn parse_url(url: &str) -> Option<(bool, String, u16, String)> {
    let (https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return None;
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().ok()?),
        None => (authority, if https { 443 } else { 80 }),
    };
    Some((https, host.to_string(), port, path.to_string()))
}

/// Perform an in-process HTTP/HTTPS GET request. Returns `(status_code, body)`.
pub fn get(url: &str, ua: &str, headers: &[&str]) -> Result<(u16, String), String> {
    let (https, host, port, path) = parse_url(url).ok_or_else(|| "invalid URL".to_string())?;
    let sess = session(ua).ok_or_else(|| "couldn't initialize WinHTTP".to_string())?;
    unsafe {
        let host_w = wide(&host);
        let conn = Handle(WinHttpConnect(sess, host_w.as_ptr(), port, 0));
        if conn.0.is_null() {
            return Ok((0, String::new()));
        }
        let verb_w = wide("GET");
        let path_w = wide(&path);
        let flags = if https { WINHTTP_FLAG_SECURE } else { 0 };
        let req = Handle(WinHttpOpenRequest(
            conn.0,
            verb_w.as_ptr(),
            path_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            flags,
        ));
        if req.0.is_null() {
            return Ok((0, String::new()));
        }
        for h in headers {
            let mut line = String::from(*h);
            line.push_str("\r\n");
            let hw = wide(&line);
            WinHttpAddRequestHeaders(
                req.0,
                hw.as_ptr(),
                (hw.len() - 1) as u32,
                WINHTTP_ADDREQ_FLAG_ADD | WINHTTP_ADDREQ_FLAG_REPLACE,
            );
        }
        if WinHttpSendRequest(req.0, std::ptr::null(), 0, std::ptr::null(), 0, 0, 0) == 0 {
            return Ok((0, String::new()));
        }
        if WinHttpReceiveResponse(req.0, std::ptr::null_mut()) == 0 {
            return Ok((0, String::new()));
        }
        let mut status: u32 = 0;
        let mut status_len: u32 = std::mem::size_of::<u32>() as u32;
        WinHttpQueryHeaders(
            req.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            std::ptr::null(),
            &mut status as *mut u32 as *mut c_void,
            &mut status_len,
            std::ptr::null_mut(),
        );
        let mut body = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            let mut got: u32 = 0;
            if WinHttpReadData(req.0, buf.as_mut_ptr(), buf.len() as u32, &mut got) == 0 {
                break;
            }
            if got == 0 {
                break;
            }
            body.extend_from_slice(&buf[..got as usize]);
        }
        Ok((status as u16, String::from_utf8_lossy(&body).into_owned()))
    }
}
