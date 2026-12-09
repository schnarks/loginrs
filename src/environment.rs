use std::ffi::CStr;
use std::mem::zeroed;
use std::os::unix::fs::chown;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use libc::{
    c_char, c_short, endutxent, getutxline, gettimeofday, pututxline, setutxent, sleep, timeval,
    utmpx,
};
use pam_sys::raw::pam_getenvlist;

use regex::Regex;

use crate::auth_user::PamSession;
use crate::session::{Session, SessionType};
use crate::user::User;

const USER_PROCESS: c_short = 7;
const DEAD_PROCESS: c_short = 8;

// ---------------------------------------------------------------------------
// TTY helpers
// ---------------------------------------------------------------------------

/// The full path of the controlling tty (e.g. `/dev/tty1`).
pub fn get_tty_path() -> String {
    fs_read_link_tty()
}

fn fs_read_link_tty() -> String {
    std::fs::read_link("/proc/self/fd/0")
        .unwrap_or_else(|_| PathBuf::from("/dev/tty"))
        .to_string_lossy()
        .to_string()
}

/// The tty name without the `/dev/` prefix (e.g. `tty1`).
pub fn get_tty_name() -> String {
    get_tty_path().trim_start_matches("/dev/").to_string()
}

/// The numeric part of the tty (e.g. `1` for `tty1`).
pub fn get_tty_nr() -> Option<i32> {
    let re = Regex::new(r"(\d+)$").ok()?;
    re.captures(&get_tty_path())?
        .get(1)?
        .as_str()
        .parse()
        .ok()
}

// ---------------------------------------------------------------------------
// Environment building
// ---------------------------------------------------------------------------

/// Insert or overwrite a key in an environment list.
fn set_env(envs: &mut Vec<(String, String)>, key: &str, value: String) {
    if let Some(existing) = envs.iter_mut().find(|(k, _)| k == key) {
        existing.1 = value;
    } else {
        envs.push((key.to_string(), value));
    }
}

/// Read the PAM session's environment (set by modules such as `pam_systemd`
/// and `pam_env`) as a list of (name, value) pairs.
///
/// On systemd this is where `XDG_SESSION_ID`, `XDG_VTNR`, `XDG_SEAT` and
/// `XDG_SESSION_CLASS` come from. On OpenRC/runit the PAM session modules are
/// typically no-ops, so this returns an empty list and the defaults below are
/// used instead.
fn pam_env(pam_session: &PamSession) -> Vec<(String, String)> {
    let mut result = Vec::new();
    unsafe {
        let list = pam_getenvlist(pam_session.as_raw());
        if list.is_null() {
            return result;
        }
        let mut i = 0;
        while !(*list.add(i)).is_null() {
            let entry = CStr::from_ptr(*list.add(i));
            if let Ok(s) = entry.to_str() {
                if let Some((name, value)) = s.split_once('=') {
                    result.push((name.to_string(), value.to_string()));
                }
            }
            i += 1;
        }
    }
    result
}

/// Build the environment for the user's session.
///
/// It starts from the current (getty/login) environment so that `PATH`,
/// `TERM` and friends are preserved, then layers on the user-specific and
/// session-specific variables, the PAM-provided variables (authoritative on
/// systemd), and finally sane defaults for anything still missing.
fn build_environment(user: &User, session: &Session, pam_session: &PamSession) -> Vec<(String, String)> {
    let mut envs: Vec<(String, String)> = std::env::vars().collect();

    // User-specific.
    set_env(&mut envs, "SHELL", user.shell.clone());
    set_env(&mut envs, "LOGNAME", user.name.clone());
    set_env(&mut envs, "USER", user.name.clone());
    set_env(&mut envs, "HOME", user.homedir.clone());
    set_env(&mut envs, "PWD", user.homedir.clone());

    // Session-specific.
    set_env(&mut envs, "XDG_SESSION_TYPE", session.session_type.to_string());

    // PAM-provided environment (pam_systemd, pam_env, ...).
    for (k, v) in pam_env(pam_session) {
        set_env(&mut envs, &k, v);
    }

    // Defaults for anything still missing.
    let defaults: Vec<(&str, String)> = vec![
        ("XDG_SESSION_CLASS", "user".to_string()),
        ("XDG_RUNTIME_DIR", format!("/run/user/{}", user.uid)),
        ("XDG_DATA_HOME", format!("{}/.local/share", user.homedir)),
        ("XDG_CONFIG_HOME", format!("{}/.config", user.homedir)),
        ("XDG_CACHE_HOME", format!("{}/.cache", user.homedir)),
        ("DBUS_SESSION_BUS_ADDRESS", format!("unix:path=/run/user/{}/bus", user.uid)),
        ("XDG_VTNR", get_tty_nr().unwrap_or(0).to_string()),
        ("XDG_SEAT", "seat0".to_string()),
        ("XDG_SESSION_ID", "1".to_string()),
    ];
    for (k, v) in defaults {
        if !envs.iter().any(|(ek, _)| ek == k) {
            envs.push((k.to_string(), v));
        }
    }

    envs
}

// ---------------------------------------------------------------------------
// utmpx bookkeeping (bounds-safe)
// ---------------------------------------------------------------------------

/// Copy a string into a fixed-size C field without overflowing it.
///
/// At most `field.len()` bytes are written. If the value is shorter than the
/// field it is NUL-terminated; if it is exactly as long (e.g. `tty1` in the
/// 4-byte `ut_id`) the field is filled without a terminator, matching the
/// behaviour of the C `login` program.
fn copy_into_field(value: &str, field: &mut [c_char]) {
    let bytes = value.as_bytes();
    let n = std::cmp::min(bytes.len(), field.len());
    for (i, &b) in bytes.iter().take(n).enumerate() {
        field[i] = b as c_char;
    }
    if n < field.len() {
        field[n] = 0;
    }
}

fn add_utmpx_entry(username: &str, tty: &str, pid: i32) {
    unsafe {
        setutxent();

        let mut entry: utmpx = zeroed();
        entry.ut_type = USER_PROCESS;
        entry.ut_pid = pid;

        let ttyname = tty.trim_start_matches("/dev/");
        copy_into_field(ttyname, &mut entry.ut_line);
        copy_into_field(ttyname, &mut entry.ut_id);
        copy_into_field(username, &mut entry.ut_user);

        let mut tv: timeval = zeroed();
        gettimeofday(&mut tv, std::ptr::null_mut());
        entry.ut_tv.tv_sec = tv.tv_sec as i32;
        entry.ut_tv.tv_usec = tv.tv_usec as i32;

        if pututxline(&entry).is_null() {
            eprintln!("Failed to write to utmpx.");
        }
        endutxent();
    }
}

fn remove_utmpx_entry() {
    unsafe {
        setutxent();

        let tty_name = get_tty_name();
        let mut entry: utmpx = zeroed();
        copy_into_field(&tty_name, &mut entry.ut_line);

        while let Some(current) = getutxline(&entry).as_mut() {
            if current.ut_line == entry.ut_line {
                current.ut_type = DEAD_PROCESS;
                for b in current.ut_user.iter_mut() {
                    *b = 0;
                }
                pututxline(current);
                break;
            }
        }

        endutxent();
    }
}

// ---------------------------------------------------------------------------
// Session execution
// ---------------------------------------------------------------------------

/// Give the forked child its own session with the login tty as controlling
/// terminal.
///
/// loginrs is normally started by systemd (via the getty@ drop-in), which
/// hands it the tty file descriptors but no controlling terminal. A child
/// that merely inherits those descriptors can do I/O but has no terminal
/// session: job control (Ctrl+Z, `fg`/`bg`) and terminal-generated signals
/// (Ctrl+C, Ctrl+\) never reach it, and `/dev/tty` cannot be opened.
///
/// This mirrors what agetty/login do before exec'ing a session: `setsid()`
/// puts the child in a new session and process group, then `TIOCSCTTY` makes
/// the tty (fd 0, inherited from loginrs) its controlling terminal. The tty's
/// foreground process group then becomes the child's, so Ctrl+C and friends
/// reach the session.
///
/// Runs in the forked child between fork and exec, so only async-signal-safe
/// libc calls are used and nothing is allocated. Every failure path is
/// non-fatal: the child keeps the inherited descriptors and runs exactly as
/// before.
fn setup_controlling_tty() -> std::io::Result<()> {
    unsafe {
        // Nothing to claim if fd 0 is not a tty.
        if libc::isatty(0) != 1 {
            return Ok(());
        }
        // If the tty is already this session's controlling terminal (loginrs
        // itself started by agetty/login, or run from a shell for testing),
        // the child inherits it. Detaching would only lose it: TIOCSCTTY
        // cannot take a tty away from the session that already owns it.
        if libc::tcgetsid(0) == libc::getsid(0) {
            return Ok(());
        }

        // New session and process group for the child.
        if libc::setsid() == -1 {
            return Ok(());
        }

        // Claim fd 0's tty as the controlling terminal. Ignored on failure
        // (ENOTTY: not a tty after all; EPERM: another session owns it) —
        // there is nothing better to fall back to.
        libc::ioctl(0, libc::TIOCSCTTY, 0);

        Ok(())
    }
}

/// Spawn the selected session as the selected user, wait for it to exit, and
/// then tear the session down (PAM session, utmp entry, tty ownership).
///
/// `pam_session` is consumed and guaranteed to be closed and released when
/// this function returns, on every code path.
pub fn exec_session_as_user(user: &User, session: &Session, pam_session: PamSession) {
    let tty_path = get_tty_path();
    let tty_name = get_tty_name();

    // Give the user ownership of the tty so the session can use it.
    if let Err(e) = chown(Path::new(&tty_path), Some(user.uid as u32), None) {
        eprintln!("Couldn't change tty ownership: {}", e);
    }

    // Build the child's environment.
    let envs = build_environment(user, session, &pam_session);

    // Split the session command line into argv.
    let argv: Vec<String> = session.cmd.split_whitespace().map(|s| s.to_string()).collect();
    if argv.is_empty() {
        eprintln!("Session command is empty: {}", session.cmd);
        // The PAM session is released when `pam_session` drops on return.
        reset_tty_ownership(&tty_path);
        return;
    }

    // kmscon runs GUI sessions through its launcher.
    let is_gui = matches!(session.session_type, SessionType::Wayland | SessionType::X11);
    let term = std::env::var("COLORTERM").unwrap_or_default();

    let mut cmd = if is_gui && term == "kmscon" {
        let mut c = Command::new("kmscon-launch-gui");
        c.arg(&session.cmd);
        c
    } else {
        let mut c = Command::new(&argv[0]);
        c.args(&argv[1..]);
        c
    };

    cmd.uid(user.uid as u32)
        .gid(user.gid as u32)
        // Start the session in the user's home directory (child only).
        .current_dir(&user.homedir)
        .envs(envs.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());

    // Give the child its own session and make the tty its controlling
    // terminal, so job control and terminal signals work inside the session.
    unsafe {
        cmd.pre_exec(setup_controlling_tty);
    }

    match cmd.spawn() {
        Ok(mut child) => {
            let child_pid = child.id();
            add_utmpx_entry(&user.name, &tty_name, child_pid as i32);
            let _ = child.wait();
        }
        Err(e) => {
            eprintln!("Failed to execute command: {}", e);
            // Give the message a moment to be read before returning to the
            // login screen.
            unsafe {
                sleep(1);
            }
        }
    }

    // Tear the session down. The PAM session is released when `pam_session`
    // drops at the end of this function.
    reset_tty_ownership(&tty_path);
    remove_utmpx_entry();
}

fn reset_tty_ownership(tty_path: &str) {
    if let Err(e) = chown(Path::new(tty_path), Some(0), None) {
        eprintln!("Couldn't reset tty ownership: {}", e);
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    use super::setup_controlling_tty;

    /// The pre_exec hook used by the test: run the real setup, then report a
    /// single byte to `report` — b'1' if the tty became this session's
    /// controlling terminal, b'0' otherwise.
    ///
    /// Like the real hook this must stay allocation-free (it runs in the
    /// forked child), so no `format!` here.
    fn ct_test_hook(report: &CString) -> std::io::Result<()> {
        let r = setup_controlling_tty();
        let claimed = unsafe { libc::tcgetsid(0) != -1 && libc::tcgetsid(0) == libc::getsid(0) };
        unsafe {
            let fd = libc::open(
                report.as_ptr() as *const _,
                libc::O_WRONLY | libc::O_CREAT | libc::O_APPEND,
                0o644,
            );
            if fd != -1 {
                let byte = if claimed && r.is_ok() { b"1" } else { b"0" };
                libc::write(fd, byte.as_ptr() as *const _, 1);
                libc::close(fd);
            }
        }
        r
    }

    /// A session child spawned on an unclaimed tty must end up with that tty
    /// as its controlling terminal (the systemd getty@ drop-in case). Without
    /// it, job control (Ctrl+Z, `fg`) and terminal signals (Ctrl+C) are dead.
    #[test]
    fn child_gets_controlling_terminal() {
        // Create a pty pair; the child receives the slave as fd 0/1/2, just
        // like a session child inherits the tty from loginrs.
        let master = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
        assert!(master != -1, "posix_openpt failed");
        let master = unsafe { OwnedFd::from_raw_fd(master) };
        assert_eq!(unsafe { libc::grantpt(master.as_raw_fd()) }, 0);
        assert_eq!(unsafe { libc::unlockpt(master.as_raw_fd()) }, 0);
        let name = unsafe { libc::ptsname(master.as_raw_fd()) };
        assert!(!name.is_null(), "ptsname failed");
        let slave_path = unsafe { std::ffi::CStr::from_ptr(name) }
            .to_str()
            .unwrap()
            .to_string();

        let report_path = std::env::temp_dir().join("loginrs_ct_test_report");
        let _ = std::fs::remove_file(&report_path);
        let report = CString::new(report_path.to_str().unwrap()).unwrap();

        let mut cmd = Command::new("/bin/true");
        unsafe {
            cmd.pre_exec(move || ct_test_hook(&report));
        }
        let slave = std::fs::File::open(&slave_path).unwrap();
        cmd.stdin(Stdio::from(slave.try_clone().unwrap()))
            .stdout(Stdio::from(slave.try_clone().unwrap()))
            .stderr(Stdio::from(slave.try_clone().unwrap()));

        let status = cmd.status().unwrap();
        assert!(status.success(), "child failed: {status}");

        let out = std::fs::read(&report_path).unwrap_or_default();
        let _ = std::fs::remove_file(&report_path);
        assert_eq!(
            out,
            b"1",
            "child did not get a controlling terminal (report: {out:?})"
        );
    }
}
