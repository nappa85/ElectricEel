//! The time the phone-key policy runs on: when the car was last heard, when
//! to retry, how long the phone was kept awake. Timeouts of single calls keep
//! using real time.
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
    pub(crate) fn timer(self, duration: Duration) -> async_io::Timer {
        match self {
            Self::Real => async_io::Timer::after(duration),
            #[cfg(test)]
            Self::Frozen(_) => async_io::Timer::never(),
        }
    }
}
