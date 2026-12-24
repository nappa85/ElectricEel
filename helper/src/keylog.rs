//! Daily phone-key log files under Documents/ElectricEel (or
//! `$ELECTRIC_EEL_LOG_DIR`). Rust is the application's sole file writer;
//! Go/BlueZ diagnostics arrive through queued callbacks and share this trail.
//! Appends hold an advisory `flock`, so concurrent instances cannot exceed
//! the daily cap.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use crate::sync::lock;

const ENV_DIR: &str = "ELECTRIC_EEL_LOG_DIR";
const KEEP_DAYS: i64 = 7;
// Daily file cap. Appends lock the file around the size check.
const MAX_LOG_BYTES: u64 = 10 * 1024 * 1024;

static DAILY_LOG: Mutex<DailyLog> = Mutex::new(DailyLog {
    path: None,
    file: None,
});

struct DailyLog {
    path: Option<PathBuf>,
    file: Option<File>,
}

impl DailyLog {
    fn append(&mut self, dir: &Path, day: &str, line: &[u8]) -> io::Result<()> {
        let path = dir.join(format!("phone-key-{day}.log"));
        if self.path.as_ref() != Some(&path) || self.file.is_none() {
            self.file = None;
            fs::create_dir_all(dir)?;
            prune_old_logs(dir, day);
            let mut options = OpenOptions::new();
            options.create(true).append(true);
            options.mode(0o600);
            let mut file = options.open(&path)?;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
            if file.metadata()?.len() == 0 {
                write_capped(&mut file, format!("# ElectricEel phone-key log {day}\n# tags: core ble go presence keepalive runtime ui\n").as_bytes())?;
            }
            self.path = Some(path);
            self.file = Some(file);
        }
        let result = write_capped(self.file.as_mut().unwrap(), line);
        if result.is_err() {
            self.file = None; // Retry opening on the next entry after an I/O failure.
        }
        result
    }
}

struct FileLock(i32);

impl Drop for FileLock {
    fn drop(&mut self) {
        // SAFETY: the file remains open for the entire lock scope.
        unsafe { libc::flock(self.0, libc::LOCK_UN) };
    }
}

fn write_capped(file: &mut File, bytes: &[u8]) -> io::Result<()> {
    let fd = file.as_raw_fd();
    // SAFETY: fd belongs to the open file. Every writer uses flock on this inode,
    // making the size check + append atomic between writers.
    if unsafe { libc::flock(fd, libc::LOCK_EX) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let _lock = FileLock(fd);
    if file.metadata()?.len().saturating_add(bytes.len() as u64) <= MAX_LOG_BYTES {
        file.write_all(bytes)?;
    }
    Ok(())
}

/// Directory for phone-key logs: env override, else `$HOME/Documents/ElectricEel`.
/// Resolved once: Qt sets the override before any Rust thread starts.
#[must_use]
pub(crate) fn log_dir() -> &'static Path {
    static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    DIR.get_or_init(resolve_log_dir)
}

fn resolve_log_dir() -> PathBuf {
    if let Ok(dir) = std::env::var(ENV_DIR) {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join("Documents").join("ElectricEel")
}

/// Bluetooth addresses, bare (`C0:FF:EE:12:34:56`) or in `BlueZ` object paths
/// (`dev_C0_FF_EE_12_34_56`), and VINs (17 characters, no I, O or Q, with
/// both letters and digits, so long numbers and words are kept). Logs
/// get shared for diagnosis, and either value lets a reader recognise the
/// car (its Bluetooth name derives from the VIN), so neither reaches a log
/// whole: addresses are hidden, VINs keep their last 4 characters.
static IDENTIFIERS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(
        r"(?i)\b(?:[0-9a-f]{2}:){5}[0-9a-f]{2}\b|dev(?:_[0-9a-f]{2}){6}\b|\b[A-HJ-NPR-Z0-9]{17}\b",
    )
    .expect("valid identifier pattern")
});

/// `message` with every Bluetooth address hidden and every VIN shortened.
pub(crate) fn redact(message: &str) -> std::borrow::Cow<'_, str> {
    IDENTIFIERS.replace_all(message, |found: &regex::Captures<'_>| {
        let found = &found[0];
        if found.starts_with("dev") && found.contains('_') {
            "dev_[address]".to_string()
        } else if found.contains(':') {
            "[address]".to_string()
        } else if found.bytes().any(|c| c.is_ascii_digit())
            && found.bytes().any(|c| c.is_ascii_alphabetic())
        {
            format!("…{}", &found[found.len() - 4..])
        } else {
            found.to_string()
        }
    })
}

/// Append one line to today's `phone-key-YYYY-MM-DD.log`, redacted (see
/// [`redact`]). Never panics. Written before it returns, so the lines before
/// a crash, a kill or a Go fatal error are in the file: a short append, at a
/// low rate, also from the runtime's tasks.
pub(crate) fn log(tag: &str, message: &str) {
    let message = redact(message);
    let dir = log_dir();
    let mut log = lock(&DAILY_LOG);
    let day = local_day_string();
    let line = format!("{}  {tag:<10}  {message}\n", local_stamp());
    let _ = log.append(dir, &day, line.as_bytes());
    drop(log);
    if !STDERR_CAPTURED.load(Ordering::Relaxed) {
        eprintln!("phone-key: {tag}  {message}");
    }
}

#[cfg_attr(any(test, not(feature = "app-entry")), allow(dead_code))]
/// [`log`], unless the log is being written right now: for a panic hook,
/// which may run on a thread that holds the log's lock.
pub(crate) fn try_log(tag: &str, message: &str) {
    let message = redact(message);
    let Ok(mut log) = DAILY_LOG.try_lock() else {
        return;
    };
    let day = local_day_string();
    let line = format!("{}  {tag:<10}  {message}\n", local_stamp());
    let _ = log.append(log_dir(), &day, line.as_bytes());
}

/// Whether stderr goes to a file in the log directory (`crashlog`): then the
/// daily log stops copying its lines there.
pub(crate) static STDERR_CAPTURED: AtomicBool = AtomicBool::new(false);

/// Today's date as the log file names spell it.
#[cfg_attr(any(test, not(feature = "app-entry")), allow(dead_code))]
pub(crate) fn day_string() -> String {
    local_day_string()
}

pub(crate) fn utc_stamp() -> String {
    let since_epoch = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = since_epoch.as_secs();
    let (y, m, d) = civil_from_days(i64::try_from(seconds / 86_400).unwrap_or(0));
    let time = seconds % 86_400;
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{:03}Z",
        time / 3600,
        time / 60 % 60,
        time % 60,
        since_epoch.subsec_millis()
    )
}

fn local_stamp() -> String {
    // SAFETY: libc writes only into these stack-owned time structures. One
    // gettimeofday supplies both the seconds and the milliseconds, so a stamp
    // can never combine one second with the next second's milliseconds.
    unsafe {
        let mut tv = libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        };
        libc::gettimeofday(&raw mut tv, std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&raw const tv.tv_sec, &raw mut tm);
        let ms = u32::try_from(tv.tv_usec / 1000).unwrap_or(0);
        format!(
            "{:02}:{:02}:{:02}.{:03}",
            tm.tm_hour, tm.tm_min, tm.tm_sec, ms
        )
    }
}

fn local_day_string() -> String {
    // SAFETY: see local_stamp.
    unsafe {
        let mut tv = libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        };
        libc::gettimeofday(&raw mut tv, std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&raw const tv.tv_sec, &raw mut tm);
        format!(
            "{:04}-{:02}-{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday
        )
    }
}

fn prune_old_logs(dir: &Path, today: &str) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let Ok(today_ord) = civil_ord(today) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let Some(day) = name
            .strip_prefix("phone-key-")
            .or_else(|| name.strip_prefix("stderr-"))
            .and_then(|s| s.strip_suffix(".log"))
        else {
            continue;
        };
        let Ok(ord) = civil_ord(day) else {
            continue;
        };
        if today_ord - ord > KEEP_DAYS {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn civil_ord(day: &str) -> Result<i64, ()> {
    let parts: Vec<_> = day.split('-').collect();
    if parts.len() != 3 {
        return Err(());
    }
    let y: i64 = parts[0].parse().map_err(|_| ())?;
    let m: i64 = parts[1].parse().map_err(|_| ())?;
    let d: i64 = parts[2].parse().map_err(|_| ())?;
    days_from_civil(y, m, d)
}

/// Days from 1970-01-01 to year `y`, month `m`, day `d`. Day 29-31 of a
/// shorter month counts on into the next one. Years are the four digits of a
/// log file name: a larger one would overflow the arithmetic below.
fn days_from_civil(y: i64, m: i64, d: i64) -> Result<i64, ()> {
    if !(0..=9999).contains(&y) || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return Err(());
    }
    // Days since civil 1970-01-01 (Howard Hinnant's days_from_civil):
    // correct across month lengths and leap years, unlike y*372+m*31+d.
    let y_adj = if m <= 2 { y - 1 } else { y };
    let era = y_adj.div_euclid(400);
    let yoe = y_adj.rem_euclid(400);
    let mp = (m + 9).rem_euclid(12);
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Ok(era * 146_097 + doe - 719_468)
}

/// The civil date (year, month, day) of a day count from 1970-01-01: the
/// inverse of [`days_from_civil`] (Howard Hinnant's `civil_from_days`).
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

#[cfg(kani)]
mod proofs;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_hidden_and_vins_shortened() {
        assert_eq!(
            redact(r#"watcher subscribed device="/org/bluez/hci1/dev_C0_FF_EE_12_34_56""#),
            r#"watcher subscribed device="/org/bluez/hci1/dev_[address]""#
        );
        assert_eq!(
            redact("connect failed for c0:ff:ee:12:34:56: Input/output error"),
            "connect failed for [address]: Input/output error"
        );
        assert_eq!(
            redact("phone-key start vin=5YJ3E1EA7KF000001 connect=20s"),
            "phone-key start vin=…0001 connect=20s"
        );
        // Clock times, the adapter path and other values stay.
        for kept in [
            "08:11:07.858 resumed",
            "adapter=/org/bluez/hci1",
            "ATT error: 0x0e",
            "elapsed=2.351s polls=17",
            "ts=17654321098765432 done",
            "ABCDEFGHJKLMNPRST",
        ] {
            assert_eq!(redact(kept), kept);
        }
    }

    #[test]
    fn daily_log_rollover_prunes_and_switches_files() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("phone-key-2026-01-01.log");
        fs::write(&old, "old").unwrap();
        let mut log = DailyLog {
            path: None,
            file: None,
        };
        log.append(dir.path(), "2026-01-10", b"first\n").unwrap();
        assert!(!old.exists());
        fs::write(&old, "old").unwrap();
        log.append(dir.path(), "2026-01-10", b"second\n").unwrap();
        assert!(
            old.exists(),
            "steady-state appends should not enumerate/prune the directory"
        );
        log.append(dir.path(), "2026-01-11", b"third\n").unwrap();
        assert!(!old.exists());
        let first = fs::read_to_string(dir.path().join("phone-key-2026-01-10.log")).unwrap();
        assert!(first.ends_with("first\nsecond\n"));
        assert!(!first.contains("third"));
        assert!(
            fs::read_to_string(dir.path().join("phone-key-2026-01-11.log"))
                .unwrap()
                .ends_with("third\n")
        );
    }

    #[test]
    fn daily_log_caps_appends_without_truncating_existing_entries() {
        let dir = tempfile::tempdir().unwrap();
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.path().join("log"))
            .unwrap();
        file.set_len(MAX_LOG_BYTES - 2).unwrap();
        write_capped(&mut file, b"too long").unwrap();
        assert_eq!(file.metadata().unwrap().len(), MAX_LOG_BYTES - 2);
        write_capped(&mut file, b"ok").unwrap();
        write_capped(&mut file, b"x").unwrap();
        assert_eq!(file.metadata().unwrap().len(), MAX_LOG_BYTES);
    }

    #[test]
    fn test_civil_ord_orders_dates() {
        let a = civil_ord("2026-08-16").unwrap();
        let b = civil_ord("2026-08-24").unwrap();
        assert!(b - a > KEEP_DAYS);
        assert!(b > a);
    }

    #[test]
    fn test_local_day_string_looks_like_iso_date() {
        let day = local_day_string();
        assert_eq!(day.len(), 10);
        assert_eq!(&day[4..5], "-");
        assert_eq!(&day[7..8], "-");
    }

    #[test]
    fn test_civil_ord_counts_calendar_days() {
        // y*372+m*31+d assumes every month has 31 days, so Feb 22 -> Mar 1
        // 2026 (7 real calendar days) computes as 10. prune_old_logs deletes
        // >KEEP_DAYS, so a 7-day-old log is dropped early. Use real calendar
        // distance instead of a month*31 approximation.
        let feb22 = civil_ord("2026-02-22").unwrap();
        let mar01 = civil_ord("2026-03-01").unwrap();
        assert_eq!(
            mar01 - feb22,
            7,
            "Feb 22 -> Mar 1 2026 is 7 calendar days, not 10"
        );
    }

    /// Exhaustive over every accepted year, so a proof rather than a sample:
    /// 1970-01-01 is day 0 and each real date is one day after the previous
    /// one. (Too much 64-bit division for Kani to do symbolically.)
    #[cfg_attr(miri, ignore = "too slow under Miri")]
    #[test]
    fn days_from_civil_counts_every_calendar_day() {
        let leap = |y: i64| (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
        assert_eq!(days_from_civil(1970, 1, 1), Ok(0));
        let mut expected = days_from_civil(0, 1, 1).unwrap();
        for y in 0..=9999 {
            for m in 1..=12 {
                let days = match m {
                    2 if leap(y) => 29,
                    2 => 28,
                    4 | 6 | 9 | 11 => 30,
                    _ => 31,
                };
                for d in 1..=days {
                    assert_eq!(days_from_civil(y, m, d), Ok(expected), "{y}-{m}-{d}");
                    assert_eq!(civil_from_days(expected), (y, m, d));
                    expected += 1;
                }
            }
        }
    }

    #[test]
    fn years_beyond_log_names_are_rejected() {
        assert_eq!(civil_ord("9999-12-31").map(|_| ()), Ok(()));
        assert!(civil_ord("10000-01-01").is_err());
        assert!(civil_ord("9223372036854775807-03-01").is_err());
    }
}
