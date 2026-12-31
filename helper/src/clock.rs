//! The time the phone-key policy runs on: when the car was last heard, when
//! to retry, how long the phone was kept awake. Timeouts of single calls keep
//! using real time.
use crate::rt;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Default)]
pub(crate) enum Clock {
    #[default]
    Real,
    /// Time stands still: no deadline passes by itself. The model replay
    /// (`bluez/replay_tests.rs`) makes each one pass when the model does.
    #[cfg(test)]
    Frozen(Instant),
}

impl Clock {
    /// A frozen clock, far enough from boot that deadlines can be moved a day
    /// into its past.
    #[cfg(test)]
    pub(crate) fn frozen() -> Self {
        Self::Frozen(Instant::now() + Duration::from_hours(24))
    }

    pub(crate) fn now(self) -> Instant {
        match self {
            Self::Real => Instant::now(),
            #[cfg(test)]
            Self::Frozen(now) => now,
        }
    }

    /// Fires after `duration`; never, while the clock is frozen.
    pub(crate) fn timer(self, duration: Duration) -> rt::Timer {
        match self {
            Self::Real => rt::Timer::after(duration),
            #[cfg(test)]
            Self::Frozen(_) => rt::Timer::never(),
        }
    }
}

/// A kernel clock's reading (`clock_gettime`), or `None` when it cannot be
/// read: the one reader of them (`suspendlog.rs` too).
pub(crate) fn read(id: libc::clockid_t) -> Option<Duration> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `time` is a valid, writable timespec for the call's duration.
    if unsafe { libc::clock_gettime(id, &raw mut time) } != 0 {
        return None;
    }
    Some(Duration::new(
        u64::try_from(time.tv_sec).ok()?,
        u32::try_from(time.tv_nsec).ok()?,
    ))
}

/// A point in time that counts the time the phone slept (`CLOCK_BOOTTIME`).
/// `Instant` does not (`CLOCK_MONOTONIC`): a reading cached for 30 s, or a
/// token that expires in hours, would still look fresh after a night asleep.
/// For ages and expiries of things outside the phone; timeouts of calls keep
/// `Instant`. A clock that cannot be read makes every age endless and every
/// deadline passed: nothing cached looks fresh.
///
/// Nanoseconds since boot, signed: an instant before the boot (`ago`, a
/// test's) is one too. Saturated at the boot, a test's "15 minutes ago" on a
/// machine booted 5 minutes before was 5 minutes ago, and not aged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BootInstant(Option<i128>);

/// `duration` in nanoseconds, signed.
fn nanos(duration: Duration) -> i128 {
    i128::try_from(duration.as_nanos()).unwrap_or(i128::MAX)
}

impl BootInstant {
    pub(crate) fn now() -> Self {
        Self(read(libc::CLOCK_BOOTTIME).map(nanos))
    }

    /// `duration` before now, for tests of what has aged: before the boot
    /// too.
    #[cfg(test)]
    pub(crate) fn ago(duration: Duration) -> Self {
        Self(Self::now().0.map(|now| now.saturating_sub(nanos(duration))))
    }

    /// How long since `self`, sleep included.
    pub(crate) fn elapsed(self) -> Duration {
        match (self.0, Self::now().0) {
            (Some(then), Some(now)) => {
                let since = now.saturating_sub(then).max(0);
                Duration::from_nanos(u64::try_from(since).unwrap_or(u64::MAX))
            }
            _ => Duration::MAX,
        }
    }

    /// How long the machine has run (slept included), for tests.
    #[cfg(test)]
    pub(crate) fn elapsed_since_boot(self) -> Duration {
        Duration::from_nanos(u64::try_from(self.0.unwrap_or(0).max(0)).unwrap_or(u64::MAX))
    }

    /// Whether this deadline is still ahead (unreadable: it is not).
    pub(crate) fn is_ahead(self) -> bool {
        match (Self::now().0, self.0) {
            (Some(now), Some(deadline)) => now < deadline,
            _ => false,
        }
    }
}

impl std::ops::Add<Duration> for BootInstant {
    type Output = Self;

    fn add(self, duration: Duration) -> Self {
        Self(self.0.map(|at| at.saturating_add(nanos(duration))))
    }
}

#[cfg(test)]
mod boot_tests {
    use super::BootInstant;
    use std::time::Duration;

    #[cfg_attr(miri, ignore = "reads a kernel clock, outside Miri")]
    #[test]
    fn boot_time_moves_forward_and_adds() {
        let start = BootInstant::now();
        std::thread::sleep(Duration::from_millis(20));
        assert!(start.elapsed() >= Duration::from_millis(20));
        assert!((start + Duration::from_secs(60)).is_ahead());
        assert!(!start.is_ahead());
        // Unreadable: nothing is fresh.
        let unread = BootInstant(None);
        assert_eq!(unread.elapsed(), Duration::MAX);
        assert!(!(unread + Duration::from_secs(60)).is_ahead());
    }

    /// Further back than the boot, an instant is still that far back: a
    /// test's 15-minute-old login, on a CI machine booted 5 minutes before,
    /// was 5 minutes old (and sent to Tesla's real servers).
    #[cfg_attr(miri, ignore = "reads a kernel clock, outside Miri")]
    #[test]
    fn an_instant_before_the_boot_has_its_age() {
        let uptime = BootInstant::now().elapsed_since_boot();
        let long_ago = uptime + Duration::from_secs(3600);
        assert!(BootInstant::ago(long_ago).elapsed() >= long_ago);
    }
}
