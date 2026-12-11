//! One recording at a time on macOS/Linux: a pid file, and SIGUSR1 asks the running copy to stop.
//! Ctrl+C / SIGTERM also stop cleanly so the mp4 gets finished.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

fn pid_path() -> PathBuf {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .or_else(|| std::env::var_os("TMPDIR"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    let user = unsafe { libc::getuid() };
    dir.join(format!("screenrec-{user}.pid"))
}

fn is_screenrec(pid: libc::pid_t) -> bool {
    if unsafe { libc::kill(pid, 0) } != 0 {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        std::fs::read_link(format!("/proc/{pid}/exe"))
            .map(|p| p.to_string_lossy().to_lowercase().contains("screenrec"))
            .unwrap_or(false)
    }
    #[cfg(target_os = "macos")]
    {
        let mut buf = vec![0u8; 4096];
        let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr() as *mut _, buf.len() as u32) };
        n > 0 && String::from_utf8_lossy(&buf[..n as usize]).to_lowercase().contains("screenrec")
    }
}

/// If another copy is recording, ask it to stop. Returns true if one was found.
pub fn signal_running() -> bool {
    let Ok(s) = std::fs::read_to_string(pid_path()) else { return false };
    let Ok(pid) = s.trim().parse::<libc::pid_t>() else { return false };
    if pid == unsafe { libc::getpid() } || !is_screenrec(pid) {
        return false;
    }
    unsafe { libc::kill(pid, libc::SIGUSR1) == 0 }
}

/// Marks this process as the one recording and starts listening for stop requests.
pub fn claim() {
    let _ = std::fs::write(pid_path(), unsafe { libc::getpid() }.to_string());
    unsafe {
        let h = on_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
        libc::signal(libc::SIGUSR1, h);
        libc::signal(libc::SIGINT, h);
        libc::signal(libc::SIGTERM, h);
    }
}

pub fn release() {
    let p = pid_path();
    if let Ok(s) = std::fs::read_to_string(&p) {
        if s.trim() == unsafe { libc::getpid() }.to_string() {
            let _ = std::fs::remove_file(p);
        }
    }
}

pub fn requested() -> bool {
    STOP.load(Ordering::SeqCst)
}

#[allow(dead_code)]
pub fn request() {
    STOP.store(true, Ordering::SeqCst);
}
