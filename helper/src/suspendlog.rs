//! Records phone suspends in the phone-key log, so a field test can tell how
//! the phone key behaves when MCE lets the phone sleep: how long each sleep
//! lasted, what woke the phone, whether the Bluetooth chip did, and the
//! battery at each wake-up.
//!
//! `CLOCK_BOOTTIME` counts suspended time and `CLOCK_MONOTONIC` does not, so
//! their difference grows by exactly the time spent asleep. Ordinary timers
//! do not wake a suspended phone, so checking costs nothing while asleep.
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The kernel's battery, as Linux names it.
const BATTERY: &str = "/sys/class/power_supply/battery";

/// Wakeup sources of the `MediaTek` Bluetooth driver worth reporting.
const BT_SOURCES: [&str; 3] = ["btevent_eint", "bt_drv_io", "bt_psm"];

pub(crate) struct SuspendLog {
    asleep: Option<Duration>,
    sources: Vec<(String, PathBuf, u64)>,
}

impl SuspendLog {
    pub(crate) fn new() -> Self {
        let mut sources = Vec::new();
        if let Ok(entries) = fs::read_dir("/sys/class/wakeup") {
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(name) = fs::read_to_string(path.join("name")) else {
                    continue;
                };
                let name = name.trim().to_string();
                if BT_SOURCES.contains(&name.as_str()) {
                    let count = read_u64(&path.join("event_count")).unwrap_or(0);
                    sources.push((name, path, count));
                }
            }
        }
        sources.sort();
        Self {
            asleep: asleep(),
            sources,
        }
    }

    /// Logs the sleeps since the last call, if any.
    pub(crate) fn check(&mut self) {
        let now = asleep();
        let slept = asleep_between(self.asleep, now).unwrap_or_default();
        self.asleep = now;
        if slept < Duration::from_millis(500) {
            return;
        }
        let suspends = read_u64(Path::new("/sys/power/suspend_stats/success"))
            .map_or_else(|| "?".to_string(), |n| n.to_string());
        let irq = fs::read_to_string("/sys/power/pm_wakeup_irq")
            .map_or_else(|_| "?".to_string(), |irq| irq.trim().to_string());
        let mut bluetooth = Vec::new();
        for (name, path, count) in &mut self.sources {
            if let Some(now) = read_u64(&path.join("event_count")) {
                bluetooth.push(format!("{name}+{}", now.saturating_sub(*count)));
                *count = now;
            }
        }
        crate::keylog::log(
            "suspend",
            &format!(
                "asleep {:.1}s suspends={suspends} wake_irq={irq} bt_events={} {}",
                slept.as_secs_f64(),
                bluetooth.join(","),
                battery(Path::new(BATTERY))
            ),
        );
    }
}

/// The battery in `dir`: percentage, remaining charge and whether it is
/// charging. `?` for what cannot be read. The charge is not always finer
/// than the percentage: on the test phone (`MediaTek`) it moves in steps of 1%
/// (37.6 mAh), so drain shows over hours, not over one sleep.
fn battery(dir: &Path) -> String {
    let capacity = read_u64(&dir.join("capacity")).map_or_else(|| "?".into(), |p| format!("{p}%"));
    // µAh.
    let charge = read_u64(&dir.join("charge_counter"))
        .map_or_else(|| "?".into(), |uah| format!("{}mAh", uah / 1000));
    let status = fs::read_to_string(dir.join("status")).map_or_else(
        |_| "?".into(),
        |status| status.trim().to_lowercase().replace(' ', "-"),
    );
    format!("battery={capacity} charge={charge} {status}")
}

fn read_u64(path: &Path) -> Option<u64> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Total time spent suspended since boot.
pub(crate) fn asleep() -> Option<Duration> {
    let boot = crate::clock::read(libc::CLOCK_BOOTTIME)?;
    let monotonic = crate::clock::read(libc::CLOCK_MONOTONIC)?;
    Some(boot.saturating_sub(monotonic))
}

/// How long the phone slept between two readings of [`asleep`]: only a
/// suspend moves it, not a clock set forward. `None`: a clock was
/// unreadable. Two readings differ by a few microseconds without any sleep
/// (each is two clock calls): callers count a sleep from a threshold.
pub(crate) fn asleep_between(before: Option<Duration>, now: Option<Duration>) -> Option<Duration> {
    Some(now?.saturating_sub(before?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_time_asleep_between_readings_is_their_difference() {
        let at = |ms: u64| Some(Duration::from_millis(ms));
        assert_eq!(asleep_between(at(100), at(1_100)), at(1_000));
        assert_eq!(asleep_between(at(100), at(100)), at(0));
        assert_eq!(asleep_between(None, at(5)), None);
        assert_eq!(asleep_between(at(5), None), None);
    }

    #[cfg_attr(miri, ignore = "reads kernel clocks and /sys, outside Miri")]
    #[test]
    fn suspended_time_is_readable_and_never_shrinks() {
        let first = asleep().expect("clocks readable");
        let second = asleep().expect("clocks readable");
        assert!(second + Duration::from_millis(5) >= first);
    }

    #[cfg_attr(miri, ignore = "reads files, outside Miri")]
    #[test]
    fn the_battery_reads_as_the_kernel_reports_it() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(battery(dir.path()), "battery=? charge=? ?");
        fs::write(dir.path().join("capacity"), "27\n").unwrap();
        fs::write(dir.path().join("charge_counter"), "1015200\n").unwrap();
        fs::write(dir.path().join("status"), "Not charging\n").unwrap();
        assert_eq!(
            battery(dir.path()),
            "battery=27% charge=1015mAh not-charging"
        );
        fs::write(dir.path().join("status"), "Discharging\n").unwrap();
        assert_eq!(
            battery(dir.path()),
            "battery=27% charge=1015mAh discharging"
        );
    }

    #[cfg_attr(miri, ignore = "reads kernel clocks and /sys, outside Miri")]
    #[test]
    fn a_check_without_sleep_logs_nothing_and_keeps_counting() {
        let mut log = SuspendLog::new();
        log.check();
        assert!(log.asleep.is_some());
    }
}
