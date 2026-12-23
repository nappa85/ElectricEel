//! Traces of a run that ends badly. The phone's system journal keeps about
//! 90 s (a noisy kernel), so a crash at night leaves nothing behind: a field
//! log stopped at 05:49 with no line saying why, and the phone key stayed off
//! until the owner found the app dead at 08:00 (0.6.0).
//!
//! - Rust panics go to the daily log, with their thread.
//! - The process's stderr goes to `stderr-YYYY-MM-DD.log`: Go and Qt print
//!   their fatal errors there, which no handler of ours could catch. Written
//!   unredacted, straight to the file: a pipe and a thread would lose what a
//!   dying process wrote last. Crash traces carry addresses in memory, not
//!   the car's.
//! - A marker file says a run is going on. Still there at the next start,
//!   it means the previous run crashed, was killed or hung.
//! - A SIGTERM leaves a line in the stderr file before the process ends.
// Only the app entry calls it, which tests do not build.
#![cfg_attr(any(test, not(feature = "app-entry")), allow(dead_code))]
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::atomic::Ordering;

use crate::keylog;

const MARKER: &str = "running";
/// A file this big is left alone: stderr stays where it was.
const MAX_STDERR_BYTES: u64 = 5 * 1024 * 1024;

/// A run in progress: [`Run::finish`] marks a clean end.
pub(crate) struct Run {
    dir: &'static Path,
}

/// Starts the traces for this run, in the log directory.
pub(crate) fn start() -> Run {
    let dir = keylog::log_dir();
    install_panic_hook();
    if let Some(previous) = previous_run(dir) {
        keylog::log(
            "core",
            &format!(
                "the previous run ({previous}) ended without a clean shutdown: \
                 it crashed, was killed or hung (see stderr-*.log)"
            ),
        );
    }
    mark_running(dir);
    capture_stderr(dir);
    log_sigterm();
    Run { dir }
}

impl Run {
    pub(crate) fn finish(self) {
        let _ = fs::remove_file(self.dir.join(MARKER));
        eprintln!("=== {} clean exit ===", keylog::utc_stamp());
    }
}

/// What the marker of a run that did not finish says, if there is one.
fn previous_run(dir: &Path) -> Option<String> {
    let text = fs::read_to_string(dir.join(MARKER)).ok()?;
    Some(text.trim().to_string())
}

fn mark_running(dir: &Path) {
    let _ = fs::create_dir_all(dir);
    let text = format!(
        "pid {} started {}\n",
        std::process::id(),
        keylog::utc_stamp()
    );
    let _ = fs::write(dir.join(MARKER), text);
}

fn capture_stderr(dir: &Path) {
    let path = dir.join(format!("stderr-{}.log", keylog::day_string()));
    let mut options = OpenOptions::new();
    options.create(true).append(true).mode(0o600);
    let Ok(mut file) = options.open(&path) else {
        return;
    };
    if file
        .metadata()
        .map_or(true, |meta| meta.len() > MAX_STDERR_BYTES)
    {
        return;
    }
    let _ = writeln!(
        file,
        "=== {} run started, pid {} ===",
        keylog::utc_stamp(),
        std::process::id()
    );
    // SAFETY: both descriptors are open; dup2 replaces fd 2 atomically and
    // the file's own descriptor is closed when `file` drops.
    if unsafe { libc::dup2(file.as_raw_fd(), libc::STDERR_FILENO) } >= 0 {
        keylog::STDERR_CAPTURED.store(true, Ordering::SeqCst);
    }
}

fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("unnamed");
        // A panic while the log is being written cannot take its lock again.
        keylog::try_log("core", &format!("panic in thread {name}: {info}"));
        previous(info);
    }));
}

const SIGTERM_NOTE: &[u8] = b"=== SIGTERM: the process was asked to stop ===\n";

extern "C" fn on_sigterm(signal: libc::c_int) {
    // SAFETY: only async-signal-safe calls: write, signal and raise. The
    // default action then ends the process as SIGTERM would have.
    unsafe {
        libc::write(
            libc::STDERR_FILENO,
            SIGTERM_NOTE.as_ptr().cast(),
            SIGTERM_NOTE.len(),
        );
        libc::signal(signal, libc::SIG_DFL);
        libc::raise(signal);
    }
}

fn log_sigterm() {
    // SAFETY: installs a handler that only makes async-signal-safe calls.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = on_sigterm as *const () as libc::sighandler_t;
        libc::sigemptyset(&raw mut action.sa_mask);
        libc::sigaction(libc::SIGTERM, &raw const action, std::ptr::null_mut());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_left_marked_is_reported_once_the_next_starts() {
        let dir = std::env::temp_dir().join(format!("eel-crashlog-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        assert_eq!(previous_run(&dir), None, "first run");
        mark_running(&dir);
        let previous = previous_run(&dir).expect("the marker");
        assert!(previous.starts_with(&format!("pid {}", std::process::id())));
        fs::remove_file(dir.join(MARKER)).unwrap();
        assert_eq!(previous_run(&dir), None, "a clean exit");
        let _ = fs::remove_dir_all(&dir);
    }
}
