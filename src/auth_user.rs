use pam_sys::raw::{
    pam_acct_mgmt, pam_authenticate, pam_close_session, pam_end, pam_open_session, pam_set_item,
    pam_start, pam_strerror,
};
use pam_sys::types::{PamConversation, PamHandle, PamMessage, PamResponse};
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::ptr;

// PAM return codes (see security/_pam_types.h)
const PAM_SUCCESS: c_int = 0;
const PAM_BUF_ERR: c_int = 5;
const PAM_CONV_ERR: c_int = 19;

// PAM message styles (see security/_pam_types.h)
const PAM_PROMPT_ECHO_OFF: c_int = 1;
const PAM_PROMPT_ECHO_ON: c_int = 2;
const PAM_ERROR_MSG: c_int = 3;
const PAM_TEXT_INFO: c_int = 4;

// PAM item type for the terminal (see security/_pam_types.h)
const PAM_TTY: c_int = 3;

/// PAM conversation function.
///
/// Per the `pam_conv(3)` specification, on success this function must
/// allocate a **contiguous array of `struct pam_response`** (one per message)
/// with memory that is legal to release via `free(3)`, store it in `*resp`,
/// and return `PAM_SUCCESS`. The PAM library frees both the array and the
/// individual response strings. On failure it must free anything it
/// allocated, set `*resp` to NULL and return a proper PAM error code.
///
/// Passwords are supplied from `appdata_ptr` (a NUL-terminated C string) for
/// `PAM_PROMPT_ECHO_OFF` / `PAM_PROMPT_ECHO_ON` prompts. Informational and
/// error messages are printed to stderr and answered with a NULL response.
extern "C" fn conversation(
    num_msg: c_int,
    msg: *mut *mut PamMessage,
    resp: *mut *mut PamResponse,
    appdata_ptr: *mut c_void,
) -> c_int {
    // Clear the out-param on every failure path.
    macro_rules! fail {
        ($code:expr) => {{
            if !resp.is_null() {
                *resp = ptr::null_mut();
            }
            return $code;
        }};
    }

    unsafe {
        if num_msg <= 0 || msg.is_null() || resp.is_null() {
            fail!(PAM_CONV_ERR);
        }

        let count = num_msg as usize;

        // Allocate one contiguous array of PamResponse structs.
        let resp_array = libc::malloc(count * std::mem::size_of::<PamResponse>()) as *mut PamResponse;
        if resp_array.is_null() {
            fail!(PAM_BUF_ERR);
        }

        // Zero-initialise: every response starts as NULL.
        for i in 0..count {
            (*resp_array.add(i)).resp = ptr::null_mut();
            (*resp_array.add(i)).resp_retcode = 0;
        }

        for i in 0..count {
            let msg_ptr = *msg.add(i);
            if msg_ptr.is_null() {
                free_conversation(resp_array, count);
                fail!(PAM_CONV_ERR);
            }
            let pam_message = &*msg_ptr;

            match pam_message.msg_style {
                PAM_PROMPT_ECHO_OFF | PAM_PROMPT_ECHO_ON => {
                    // Password prompt: answer with the password from appdata_ptr.
                    if appdata_ptr.is_null() {
                        free_conversation(resp_array, count);
                        fail!(PAM_CONV_ERR);
                    }
                    let password = CStr::from_ptr(appdata_ptr as *const c_char);
                    let pw_bytes = password.to_bytes();
                    let pw = libc::malloc(pw_bytes.len() + 1) as *mut c_char;
                    if pw.is_null() {
                        free_conversation(resp_array, count);
                        fail!(PAM_BUF_ERR);
                    }
                    ptr::copy_nonoverlapping(pw_bytes.as_ptr(), pw as *mut u8, pw_bytes.len());
                    *pw.add(pw_bytes.len()) = 0;
                    (*resp_array.add(i)).resp = pw;
                }
                PAM_TEXT_INFO | PAM_ERROR_MSG => {
                    // Informational / error message: show it, no response needed.
                    if !pam_message.msg.is_null() {
                        let text = CStr::from_ptr(pam_message.msg);
                        eprintln!("{}", text.to_string_lossy());
                    }
                }
                _ => {
                    // Unknown message style: leave the response NULL.
                }
            }
        }

        *resp = resp_array;
    }

    PAM_SUCCESS
}

/// Free a conversation response array and every non-NULL response string it
/// contains, zeroing the strings first (they may hold passwords).
unsafe fn free_conversation(resp_array: *mut PamResponse, count: usize) {
    if resp_array.is_null() {
        return;
    }
    for i in 0..count {
        let r = (*resp_array.add(i)).resp;
        if !r.is_null() {
            let len = CStr::from_ptr(r).to_bytes().len();
            libc::memset(r as *mut c_void, 0, len);
            libc::free(r as *mut c_void);
        }
    }
    libc::free(resp_array as *mut c_void);
}

/// Human-readable PAM error message for a return code.
fn pam_error(pam_handle: *mut PamHandle, code: c_int) -> String {
    unsafe {
        if !pam_handle.is_null() {
            let ptr = pam_strerror(pam_handle, code);
            if !ptr.is_null() {
                if let Ok(s) = CStr::from_ptr(ptr).to_str() {
                    return s.to_string();
                }
            }
        }
    }
    format!("PAM error code {}", code)
}

/// A live PAM session obtained from a successful [`auth_user`] call.
///
/// The wrapper owns the raw PAM handle and guarantees it is closed and
/// released **exactly once** — either by an explicit [`PamSession::close`] or
/// automatically when the value is dropped. This removes the previous
/// use-after-free where the handle was released by `pam_end` and then passed
/// to `pam_close_session`.
pub struct PamSession {
    handle: *mut PamHandle,
}

impl PamSession {
    /// Wrap a valid raw PAM handle.
    ///
    /// # Safety
    ///
    /// `handle` must be a valid handle produced by a successful
    /// `pam_start` + `pam_authenticate` + `pam_open_session` sequence that has
    /// not been ended with `pam_end`.
    pub unsafe fn from_handle(handle: *mut PamHandle) -> Self {
        Self { handle }
    }

    /// The raw handle, for FFI calls that need it (e.g. reading the PAM env).
    pub fn as_raw(&self) -> *mut PamHandle {
        self.handle
    }

    /// Close the PAM session and release the handle.
    ///
    /// Idempotent: calling it more than once (or letting the value drop after
    /// an explicit close) is safe.
    pub fn close(&mut self) {
        if self.handle.is_null() {
            return;
        }
        unsafe {
            let close_rc = pam_close_session(self.handle, 0);
            if close_rc != PAM_SUCCESS {
                eprintln!("pam_close_session failed: {}", pam_error(self.handle, close_rc));
            }
            pam_end(self.handle, PAM_SUCCESS);
        }
        self.handle = ptr::null_mut();
    }
}

impl Drop for PamSession {
    fn drop(&mut self) {
        self.close();
    }
}

/// Authenticate a user and open a PAM session.
///
/// Performs the full login PAM sequence:
/// `pam_start` → `pam_set_item(PAM_TTY)` → `pam_authenticate` →
/// `pam_acct_mgmt` → `pam_open_session`.
///
/// Returns `Some(session)` on success, or `None` on failure (in which case
/// all PAM resources have already been cleaned up).
pub fn auth_user(username: &str, password: &str, tty_path: &str) -> Option<PamSession> {
    let service_name = match CString::new("login") {
        Ok(s) => s,
        Err(_) => return None,
    };
    let c_username = match CString::new(username) {
        Ok(s) => s,
        Err(_) => return None,
    };
    let c_password = match CString::new(password) {
        Ok(s) => s,
        Err(_) => return None,
    };
    let c_tty = match CString::new(tty_path) {
        Ok(s) => s,
        Err(_) => return None,
    };

    let mut pam_handle: *mut PamHandle = ptr::null_mut();
    let pam_conv = PamConversation {
        conv: Some(conversation),
        data_ptr: c_password.as_ptr() as *mut c_void,
    };

    let start_rc = unsafe {
        pam_start(
            service_name.as_ptr(),
            c_username.as_ptr(),
            &pam_conv,
            &mut pam_handle as *mut *mut PamHandle as *mut *const PamHandle,
        )
    };
    if start_rc != PAM_SUCCESS {
        eprintln!("pam_start failed: {}", pam_error(pam_handle, start_rc));
        return None;
    }

    // Tell PAM which terminal this session belongs to (needed by
    // pam_systemd and friends). Must happen before the session is opened.
    let tty_rc = unsafe { pam_set_item(pam_handle, PAM_TTY, c_tty.as_ptr() as *const c_void) };
    if tty_rc != PAM_SUCCESS {
        eprintln!("pam_set_item(PAM_TTY) failed: {}", pam_error(pam_handle, tty_rc));
        unsafe { pam_end(pam_handle, tty_rc) };
        return None;
    }

    // Authenticate.
    let auth_rc = unsafe { pam_authenticate(pam_handle, 0) };
    if auth_rc != PAM_SUCCESS {
        eprintln!("pam_authenticate failed: {}", pam_error(pam_handle, auth_rc));
        unsafe { pam_end(pam_handle, auth_rc) };
        return None;
    }

    // Account management (expiry, lock, ...).
    let acct_rc = unsafe { pam_acct_mgmt(pam_handle, 0) };
    if acct_rc != PAM_SUCCESS {
        eprintln!("pam_acct_mgmt failed: {}", pam_error(pam_handle, acct_rc));
        unsafe { pam_end(pam_handle, acct_rc) };
        return None;
    }

    // Open the session. With pam_systemd this registers the session with
    // systemd-logind; on OpenRC/runit the session modules are typically a
    // no-op and the utmp entry (written by loginrs) is what matters.
    let session_rc = unsafe { pam_open_session(pam_handle, 0) };
    if session_rc != PAM_SUCCESS {
        eprintln!("pam_open_session failed: {}", pam_error(pam_handle, session_rc));
        unsafe { pam_end(pam_handle, session_rc) };
        return None;
    }

    Some(unsafe { PamSession::from_handle(pam_handle) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversation_returns_password_for_echo_off() {
        let prompt = CString::new("Password: ").unwrap();
        let mut messages = [PamMessage {
            msg_style: PAM_PROMPT_ECHO_OFF,
            msg: prompt.as_ptr(),
        }];
        // Keep the pointer array alive for the duration of the call.
        let mut msg_ptrs: [*mut PamMessage; 1] = [&mut messages[0] as *mut PamMessage];
        let msg = &mut msg_ptrs as *mut *mut PamMessage;

        let password = CString::new("s3cret").unwrap();
        let mut resp: *mut PamResponse = ptr::null_mut();

        let rc = conversation(1, msg, &mut resp, password.as_ptr() as *mut c_void);

        assert_eq!(rc, PAM_SUCCESS);
        assert!(!resp.is_null());

        let response_resp = unsafe { (*resp).resp };
        assert!(!response_resp.is_null());
        let returned = unsafe { CStr::from_ptr(response_resp) };
        assert_eq!(returned.to_str().unwrap(), "s3cret");

        unsafe { free_conversation(resp, 1) };
    }

    #[test]
    fn conversation_handles_multiple_messages() {
        let info = CString::new("Hello there").unwrap();
        let prompt = CString::new("Password: ").unwrap();
        let mut messages = [
            PamMessage { msg_style: PAM_TEXT_INFO, msg: info.as_ptr() },
            PamMessage { msg_style: PAM_PROMPT_ECHO_OFF, msg: prompt.as_ptr() },
        ];
        let mut msg_ptrs: [*mut PamMessage; 2] = [
            &mut messages[0] as *mut PamMessage,
            &mut messages[1] as *mut PamMessage,
        ];
        let msg = &mut msg_ptrs as *mut *mut PamMessage;

        let password = CString::new("pw").unwrap();
        let mut resp: *mut PamResponse = ptr::null_mut();

        let rc = conversation(2, msg, &mut resp, password.as_ptr() as *mut c_void);

        assert_eq!(rc, PAM_SUCCESS);
        assert!(!resp.is_null());

        // First response (TEXT_INFO) must be NULL.
        let first = unsafe { (*resp.add(0)).resp };
        assert!(first.is_null());

        // Second response (PROMPT_ECHO_OFF) must be the password.
        let second = unsafe { (*resp.add(1)).resp };
        assert!(!second.is_null());
        let returned = unsafe { CStr::from_ptr(second) };
        assert_eq!(returned.to_str().unwrap(), "pw");

        unsafe { free_conversation(resp, 2) };
    }

    #[test]
    fn conversation_rejects_bad_arguments() {
        let mut resp: *mut PamResponse = ptr::null_mut();
        // num_msg <= 0 must fail with PAM_CONV_ERR and leave *resp NULL.
        let rc = conversation(0, ptr::null_mut(), &mut resp, ptr::null_mut());
        assert_eq!(rc, PAM_CONV_ERR);
        assert!(resp.is_null());
    }

    #[test]
    fn conversation_rejects_null_appdata_for_prompt() {
        let prompt = CString::new("Password: ").unwrap();
        let mut messages = [PamMessage {
            msg_style: PAM_PROMPT_ECHO_OFF,
            msg: prompt.as_ptr(),
        }];
        let mut msg_ptrs: [*mut PamMessage; 1] = [&mut messages[0] as *mut PamMessage];
        let msg = &mut msg_ptrs as *mut *mut PamMessage;

        let mut resp: *mut PamResponse = ptr::null_mut();
        // A prompt with no password available must fail with PAM_CONV_ERR.
        let rc = conversation(1, msg, &mut resp, ptr::null_mut());
        assert_eq!(rc, PAM_CONV_ERR);
        assert!(resp.is_null());
    }
}
