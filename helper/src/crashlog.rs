//! Traces of a run that ends badly. The phone's system journal keeps about
//! 90 s (a noisy kernel), so a crash at night leaves nothing behind: a field
//! log stopped at 05:49 with no line saying why, and the phone key stayed off
//! until the owner found the app dead at 08:00 (0.6.0).
//!
//! - Rust panics go to the daily log, with their thread and, on the async
//!   runtime, their task ID.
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
/// Written by a panic, read at the next start: unlike the marker, which a
/// reboot leaves too, it means the app itself failed.
const CRASHED: &str = "crashed";
/// A file this big is left alone: stderr stays where it was.
const MAX_STDERR_BYTES: u64 = 5 * 1024 * 1024;

/// A run in progress: [`Run::finish`] marks a clean end.
pub(crate) struct Run {
    dir: &'static Path,
}

/// Starts the traces for this run, in the log directory.
pub(crate) fn start() -> Run {
    let dir = keylog::log_dir();
    install_panic_hook(dir);
    if let Ok(crash) = fs::read_to_string(dir.join(CRASHED)) {
        let _ = fs::remove_file(dir.join(CRASHED));
        keylog::log(
            "core",
            &format!("the previous run stopped on a panic: {}", crash.trim()),
        );
        notify(
            "The phone key was off",
            "ElectricEel had stopped after an internal error. It is running again.",
        );
    }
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

/// What a panic asks of the app (`on_panic`): to stop.
type Stopper = Box<dyn Fn(&str) + Send + Sync>;
static ON_PANIC: std::sync::OnceLock<Stopper> = std::sync::OnceLock::new();

/// Has every panic call `stop`, with what panicked: the app then stops
/// cleanly (`runtime.rs` `Stop`), rather than carry on from the state the
/// panic left behind, whichever task or thread it was on.
pub(crate) fn on_panic(stop: impl Fn(&str) + Send + Sync + 'static) {
    let _ = ON_PANIC.set(Box::new(stop));
}

/// A panic is a bug: the app then stops (`on_panic`), rather than carry on
/// from a state it left behind. Before that, it is recorded and the user is
/// told the phone key is off: nothing restarts the app.
fn install_panic_hook(dir: &'static Path) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("unnamed");
        // A panic while the log is being written cannot take its lock again.
        // Tasks share the runtime's threads: their id tells them apart.
        let task = tokio::task::try_id().map_or_else(String::new, |id| format!(", task {id}"));
        let what = format!("panic in thread {name}{task}: {info}");
        keylog::try_log("core", &what);
        let _ = fs::write(
            dir.join(CRASHED),
            format!("{} {what}\n", keylog::utc_stamp()),
        );
        notify(
            "The phone key stopped",
            "ElectricEel stopped after an internal error. Open it to start the phone key again.",
        );
        if let Some(stop) = ON_PANIC.get() {
            stop(&what);
        }
        previous(info);
    }));
}

/// Posts a system notification, as the app's own do (`StatusNotification.qml`),
/// but urgent, with a preview. Best effort, and at most 2 s: it is also
/// called by a dying process, from a thread of its own with its own runtime.
fn notify(summary: &str, body: &str) {
    let (summary, body) = (summary.to_owned(), body.to_owned());
    let (done, finished) = std::sync::mpsc::channel();
    // Not `thread::spawn`, which panics when it fails: this runs in a panic hook.
    let spawned = std::thread::Builder::new().spawn(move || {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        let sent = runtime.block_on(async {
            let connection = zbus::Connection::session().await?;
            let hints: std::collections::HashMap<&str, zbus::Variant<'_>> = [
                ("x-nemo-preview-summary", summary.as_str().into()),
                ("x-nemo-preview-body", body.as_str().into()),
                // Critical.
                ("urgency", zbus::Variant::U8(2)),
            ]
            .into();
            connection
                .call_method(
                    Some("org.freedesktop.Notifications"),
                    "/org/freedesktop/Notifications",
                    Some("org.freedesktop.Notifications"),
                    "Notify",
                    &(
                        "ElectricEel",
                        0_u32,
                        "harbour-electric-eel",
                        summary.as_str(),
                        body.as_str(),
                        Vec::<&str>::new(),
                        hints,
                        -1_i32,
                    ),
                )
                .await
                .map(drop)
        });
        let _ = done.send(sent);
    });
    if spawned.is_ok() {
        let _ = finished.recv_timeout(std::time::Duration::from_secs(2));
    }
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
