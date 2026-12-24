//! A retry wait that doubles after each failure, up to a cap.

use std::time::Duration;

/// Not `Clone`: a copy would grow apart from the one in use, unnoticed.
#[derive(Debug)]
pub(crate) struct Backoff {
    first: Duration,
    max: Duration,
    next: Duration,
}

impl Backoff {
    pub(crate) const fn new(first: Duration, max: Duration) -> Self {
        Self {
            first,
            max,
            next: first,
        }
    }

    /// The wait after this failure. The wait after the next one doubles, up
    /// to the cap.
    pub(crate) fn next_delay(&mut self) -> Duration {
        let wait = self.next;
        self.next = (self.next * 2).min(self.max);
        wait
    }

    /// The next failure waits the first delay again.
    pub(crate) fn reset(&mut self) {
        self.next = self.first;
    }
}

#[cfg(test)]
mod tests {
    use super::Backoff;
    use std::time::Duration;

    #[test]
    fn the_wait_doubles_up_to_the_cap_and_resets() {
        let secs = Duration::from_secs;
        let mut backoff = Backoff::new(secs(2), secs(5));
        assert_eq!(backoff.next_delay(), secs(2));
        assert_eq!(backoff.next_delay(), secs(4));
        assert_eq!(backoff.next_delay(), secs(5));
        assert_eq!(backoff.next_delay(), secs(5));
        backoff.reset();
        assert_eq!(backoff.next_delay(), secs(2));
    }
}
