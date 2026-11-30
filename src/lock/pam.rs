//! Asynchronous Linux PAM authentication worker (plus safe preview-mode verifier).
//!
//! Uses dynamic runtime loading (`dlopen("libpam.so.0")`) via `libc` so `barcrab-lock`
//! builds cleanly without requiring `libpam0g-dev` headers and works natively across Arch,
//! CachyOS, Fedora, Debian, Ubuntu, NixOS, and openSUSE.
//!
//! Security guarantees:
//! - Authentication runs strictly on a dedicated background thread (never blocks UI/Wayland).
//! - Password bytes are zeroized with volatile writes immediately after verification.
//! - Passwords are NEVER written to stdout, stderr, or tracing logs.

use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::Path;
use std::sync::atomic::{compiler_fence, Ordering};
use std::thread;
use std::time::Duration;

use calloop::channel::{self, Channel, Sender};
use tracing::{debug, warn};

/// Result sent back from the async auth worker to the Wayland UI event loop.
#[derive(Debug, Clone, Copy)]
pub struct AuthOutcome {
    pub success: bool,
}

/// Request sent from the UI thread to the auth worker.
struct AuthRequest {
    password: Vec<u8>,
}

/// Handle for submitting password verification requests without blocking UI rendering.
pub struct AuthWorker {
    req_tx: std::sync::mpsc::Sender<AuthRequest>,
}

impl AuthWorker {
    /// Spawn the background PAM (or preview) authentication worker and return its calloop result channel.
    pub fn spawn(
        pam_service: String,
        preview_password: Option<String>,
    ) -> (Self, Channel<AuthOutcome>) {
        let (req_tx, req_rx) = std::sync::mpsc::channel::<AuthRequest>();
        let (res_tx, res_ch) = channel::channel::<AuthOutcome>();

        let _ = thread::Builder::new()
            .name("barcrab-auth".into())
            .spawn(move || auth_worker_loop(req_rx, res_tx, pam_service, preview_password));

        (Self { req_tx }, res_ch)
    }

    /// Submit a password buffer for asynchronous verification (ownership moves so worker wipes it).
    pub fn verify(&self, password: Vec<u8>) {
        let _ = self.req_tx.send(AuthRequest { password });
    }
}

fn wipe_bytes(bytes: &mut [u8]) {
    for b in bytes.iter_mut() {
        // SAFETY: `b` is a valid mutable reference to an initialized byte inside `bytes`.
        unsafe {
            std::ptr::write_volatile(b as *mut u8, 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
}

fn auth_worker_loop(
    req_rx: std::sync::mpsc::Receiver<AuthRequest>,
    res_tx: Sender<AuthOutcome>,
    pam_service: String,
    preview_password: Option<String>,
) {
    let username = current_username();
    let effective_service = resolve_pam_service(&pam_service);

    while let Ok(mut req) = req_rx.recv() {
        let success = if let Some(ref expected) = preview_password {
            // Brief realistic delay so the `Authenticating` eye focus pulse is visible in preview mode
            thread::sleep(Duration::from_millis(280));
            constant_time_eq(&req.password, expected.as_bytes())
        } else {
            authenticate_pam(&effective_service, &username, &req.password)
        };

        wipe_bytes(&mut req.password);
        req.password.clear();

        if res_tx.send(AuthOutcome { success }).is_err() {
            break;
        }
    }
}

/// Constant-time byte slice equality check for preview mode.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    let len = a.len().min(b.len());
    for i in 0..len {
        diff |= usize::from(a[i] ^ b[i]);
    }
    diff == 0
}

/// Resolve the PAM service file to use: prefers configured `pam_service` if `/etc/pam.d/<service>`
/// exists, otherwise cleanly falls back to `"login"` (avoiding double-auth attempts).
pub fn resolve_pam_service(configured: &str) -> String {
    let trimmed = configured.trim();
    if trimmed.is_empty() {
        return "login".into();
    }
    if Path::new("/etc/pam.d").join(trimmed).exists() {
        trimmed.to_string()
    } else if trimmed != "login" && Path::new("/etc/pam.d/login").exists() {
        debug!("PAM service `/etc/pam.d/{trimmed}` not found; falling back to `login`");
        "login".into()
    } else {
        trimmed.to_string()
    }
}

/// Resolve the current effective POSIX login username via `getpwuid(geteuid())`, falling back to `$USER`.
fn current_username() -> String {
    // SAFETY: `geteuid` and `getpwuid` are standard POSIX libc calls; we copy the C string
    // immediately before leaving this function.
    unsafe {
        let uid = libc::geteuid();
        let pw = libc::getpwuid(uid);
        if !pw.is_null() && !(*pw).pw_name.is_null() {
            if let Ok(name) = CStr::from_ptr((*pw).pw_name).to_str() {
                if !name.is_empty() {
                    return name.to_string();
                }
            }
        }
    }
    std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_else(|_| "root".into())
}

// ---------------------------------------------------------------------------
// Minimal POSIX PAM FFI loaded dynamically from `libpam.so.0`
// ---------------------------------------------------------------------------

const PAM_SUCCESS: c_int = 0;
const PAM_CONV_ERR: c_int = 19;
const PAM_PROMPT_ECHO_OFF: c_int = 1;
const PAM_PROMPT_ECHO_ON: c_int = 2;
const PAM_ERROR_MSG: c_int = 3;
const PAM_TEXT_INFO: c_int = 4;

#[repr(C)]
struct PamHandle {
    _opaque: [u8; 0],
}

#[repr(C)]
struct PamMessage {
    msg_style: c_int,
    msg: *const c_char,
}

#[repr(C)]
struct PamResponse {
    resp: *mut c_char,
    resp_retcode: c_int,
}

type PamConvFn = unsafe extern "C" fn(
    num_msg: c_int,
    msg: *mut *const PamMessage,
    resp: *mut *mut PamResponse,
    appdata_ptr: *mut c_void,
) -> c_int;

#[repr(C)]
struct PamConv {
    conv: PamConvFn,
    appdata_ptr: *mut c_void,
}

type PamStartFn = unsafe extern "C" fn(
    service_name: *const c_char,
    user: *const c_char,
    pam_conversation: *const PamConv,
    pamh: *mut *mut PamHandle,
) -> c_int;

type PamAuthFn = unsafe extern "C" fn(pamh: *mut PamHandle, flags: c_int) -> c_int;
type PamEndFn = unsafe extern "C" fn(pamh: *mut PamHandle, pam_status: c_int) -> c_int;

struct ConvPayload {
    /// NUL-terminated password bytes (zeroized right after `pam_end`).
    password_nul: Vec<u8>,
}

unsafe extern "C" fn pam_conversation(
    num_msg: c_int,
    msg: *mut *const PamMessage,
    resp: *mut *mut PamResponse,
    appdata_ptr: *mut c_void,
) -> c_int {
    if num_msg <= 0 || num_msg > 64 || msg.is_null() || resp.is_null() || appdata_ptr.is_null() {
        return PAM_CONV_ERR;
    }

    let payload = unsafe { &*(appdata_ptr as *const ConvPayload) };
    let count = num_msg as usize;
    let replies =
        unsafe { libc::calloc(count, std::mem::size_of::<PamResponse>()) } as *mut PamResponse;
    if replies.is_null() {
        return PAM_CONV_ERR;
    }

    for i in 0..count {
        let m_ptr = unsafe { *msg.add(i) };
        if m_ptr.is_null() {
            unsafe { libc::free(replies as *mut c_void) };
            return PAM_CONV_ERR;
        }
        let style = unsafe { (*m_ptr).msg_style };
        let reply = unsafe { &mut *replies.add(i) };
        reply.resp_retcode = 0;

        match style {
            PAM_PROMPT_ECHO_OFF | PAM_PROMPT_ECHO_ON => {
                // PAM takes ownership of `resp` and calls `free()` on it after reading.
                let len = payload.password_nul.len();
                let buf = unsafe { libc::malloc(len) } as *mut u8;
                if buf.is_null() {
                    for j in 0..i {
                        let prev = unsafe { (*replies.add(j)).resp };
                        if !prev.is_null() {
                            unsafe { libc::free(prev as *mut c_void) };
                        }
                    }
                    unsafe { libc::free(replies as *mut c_void) };
                    return PAM_CONV_ERR;
                }
                unsafe {
                    std::ptr::copy_nonoverlapping(payload.password_nul.as_ptr(), buf, len);
                }
                reply.resp = buf as *mut c_char;
            }
            PAM_ERROR_MSG | PAM_TEXT_INFO => {
                reply.resp = std::ptr::null_mut();
            }
            _ => {
                reply.resp = std::ptr::null_mut();
            }
        }
    }

    unsafe {
        *resp = replies;
    }
    PAM_SUCCESS
}

struct PamLib {
    handle: *mut c_void,
    pam_start: PamStartFn,
    pam_authenticate: PamAuthFn,
    pam_end: PamEndFn,
}

impl PamLib {
    fn load() -> Option<Self> {
        let candidates = [c"libpam.so.0", c"libpam.so"];
        let mut handle = std::ptr::null_mut();
        for name in candidates {
            // SAFETY: Static C string passed to POSIX `dlopen`.
            handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
            if !handle.is_null() {
                break;
            }
        }
        if handle.is_null() {
            warn!("Failed to load libpam.so.0 for PAM authentication");
            return None;
        }

        // SAFETY: Resolving standard libpam symbols from the opened shared library handle.
        unsafe {
            let start_sym = libc::dlsym(handle, c"pam_start".as_ptr());
            let auth_sym = libc::dlsym(handle, c"pam_authenticate".as_ptr());
            let end_sym = libc::dlsym(handle, c"pam_end".as_ptr());
            if start_sym.is_null() || auth_sym.is_null() || end_sym.is_null() {
                libc::dlclose(handle);
                warn!("libpam.so.0 is missing required PAM symbols");
                return None;
            }
            Some(Self {
                handle,
                pam_start: std::mem::transmute::<*mut c_void, PamStartFn>(start_sym),
                pam_authenticate: std::mem::transmute::<*mut c_void, PamAuthFn>(auth_sym),
                pam_end: std::mem::transmute::<*mut c_void, PamEndFn>(end_sym),
            })
        }
    }
}

impl Drop for PamLib {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            // SAFETY: Handle came from `dlopen` above and is closed once on drop.
            unsafe {
                libc::dlclose(self.handle);
            }
        }
    }
}

/// Authenticate `username` with `password` against Linux PAM service `service`.
fn authenticate_pam(service: &str, username: &str, password: &[u8]) -> bool {
    let Some(lib) = PamLib::load() else {
        return false;
    };

    let Ok(c_service) = CString::new(service) else {
        return false;
    };
    let Ok(c_user) = CString::new(username) else {
        return false;
    };

    // Strip any embedded NUL bytes and append terminating NUL for C PAM conversation
    let mut password_nul = Vec::with_capacity(password.len() + 1);
    for &b in password {
        if b != 0 {
            password_nul.push(b);
        }
    }
    password_nul.push(0);

    let mut payload = ConvPayload { password_nul };
    let conv = PamConv {
        conv: pam_conversation,
        appdata_ptr: (&mut payload as *mut ConvPayload) as *mut c_void,
    };

    let mut pamh: *mut PamHandle = std::ptr::null_mut();
    // SAFETY: All pointers remain valid across `pam_start` -> `pam_authenticate` -> `pam_end`.
    let ok = unsafe {
        let mut rc = (lib.pam_start)(c_service.as_ptr(), c_user.as_ptr(), &conv, &mut pamh);
        if rc == PAM_SUCCESS && !pamh.is_null() {
            rc = (lib.pam_authenticate)(pamh, 0);
            let _ = (lib.pam_end)(pamh, rc);
            rc == PAM_SUCCESS
        } else {
            if !pamh.is_null() {
                let _ = (lib.pam_end)(pamh, rc);
            }
            false
        }
    };

    wipe_bytes(&mut payload.password_nul);
    payload.password_nul.clear();
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pam_service_falls_back_to_login_when_custom_missing() {
        let resolved = resolve_pam_service("barcrab-nonexistent-service-xyz");
        if Path::new("/etc/pam.d/login").exists() {
            assert_eq!(resolved, "login");
        } else {
            assert_eq!(resolved, "barcrab-nonexistent-service-xyz");
        }
    }

    #[test]
    fn constant_time_eq_works() {
        assert!(constant_time_eq(b"1234", b"1234"));
        assert!(!constant_time_eq(b"1234", b"1235"));
        assert!(!constant_time_eq(b"1234", b"123"));
    }
}
