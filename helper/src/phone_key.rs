//! Pure application policy; no Go state machine or wall-clock comparisons.
use crate::ids::Vin;
use std::ops::Add;
use std::time::{Duration, Instant};

#[cfg(kani)]
pub(crate) mod proofs;

/// A point in monotonic time: `Instant` in the app. The policy is generic so
/// the Kani proofs (`phone_key/proofs.rs`) can run it on a symbolic clock,
/// since an `Instant` cannot be made up from arbitrary values.
pub(crate) trait Moment: Copy + Ord + Add<Duration, Output = Self> {
    /// Time elapsed since `earlier`, or zero if `earlier` is later.
    fn duration_since(&self, earlier: Self) -> Duration;
}

impl Moment for Instant {
    fn duration_since(&self, earlier: Self) -> Duration {
        Instant::duration_since(self, earlier)
    }
}

/// A phone-key lifecycle/state event. The wire name is the snake-cased
/// variant with a `presence_` prefix (`AuthOk` -> `"presence_auth_ok"`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, strum::IntoStaticStr, strum::Display)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
#[strum(serialize_all = "snake_case", prefix = "presence_")]
pub(crate) enum PresenceEvent {
    Near,
    Far,
    Inside,
    AuthOk,
    AuthFailed,
    Disconnected,
    Error,
    Stopped,
    Restarted,
    AwayConfirmed,
}

impl serde::Serialize for PresenceEvent {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.into())
    }
}

/// RSSI at or above which a single advertisement enters "near". Field logs
/// show an approaching car mostly between -91 and -85 dBm. `BlueZ` discovery
/// reports the car about once per scan session (~10 s of awake time):
/// requiring two samples cost 20-30 s of handle pulling in field tests
/// (0.4.0-2), more than an occasional connection attempt on a reflection
/// spike costs.
pub(crate) const ENTER_RSSI: i32 = -90;
/// RSSI below which an advertisement is "far": it never refreshes presence.
/// Between the two thresholds a sample only keeps an already-near vehicle
/// near (hysteresis), so a beacon hovering around one threshold cannot flap.
pub(crate) const EXIT_RSSI: i32 = -95;

/// Delay before connecting again after the link dropped.
const LINK_DROP_RETRY: Duration = Duration::from_secs(1);

pub(crate) struct Proximity<T = Instant> {
    pub near: bool,
    last_seen: Option<T>,
    pub target: u64,
    pub target_at: Option<T>,
    pub retry_at: Option<T>,
    backoff: Duration,
}

impl<T> Default for Proximity<T> {
    fn default() -> Self {
        Self {
            near: false,
            last_seen: None,
            target: 0,
            target_at: None,
            retry_at: None,
            backoff: Duration::ZERO,
        }
    }
}

impl<T: Moment> Proximity<T> {
    pub fn advertisement(&mut self, now: T, target: u64, rssi: i32) {
        if rssi >= ENTER_RSSI {
            self.near = true;
        } else if rssi < EXIT_RSSI {
            self.target = 0;
            self.target_at = None;
            return;
        } else if !self.near {
            // Hysteresis band: does not enter "near".
            return;
        }
        if self.near {
            self.last_seen = Some(now);
            self.target = target;
            self.target_at = Some(now);
        }
    }
    pub fn tick(&mut self, now: T, connected: bool) -> bool {
        if connected {
            self.near = true;
            self.last_seen = Some(now);
            return false;
        }
        if self.near
            && self
                .last_seen
                .is_some_and(|seen| now.duration_since(seen) > Duration::from_secs(15))
        {
            self.near = false;
            self.target = 0;
            self.target_at = None;
            self.retry_at = None;
            self.backoff = Duration::ZERO;
            return true;
        }
        false
    }
    pub fn can_connect(&self, now: T) -> bool {
        self.near && self.fresh_target(now) && self.retry_due(now)
    }
    /// The car was heard lately enough to connect to what was heard.
    pub fn fresh_target(&self, now: T) -> bool {
        self.target != 0
            && self
                .target_at
                .is_some_and(|seen| now.duration_since(seen) <= Duration::from_secs(4))
    }
    pub fn retry_due(&self, now: T) -> bool {
        self.retry_at.is_none_or(|deadline| now >= deadline)
    }
    /// For the model replay, which moves deadlines.
    #[cfg(test)]
    pub(crate) fn set_last_seen(&mut self, at: T) {
        if self.last_seen.is_some() {
            self.last_seen = Some(at);
        }
    }
    /// A connection lost because the link dropped: retry on the next target,
    /// [`LINK_DROP_RETRY`] from now at the earliest, without growing the backoff. At the edge of range
    /// links come up and drop many times in a row, and that says nothing
    /// about the next one: counting them had the retry 60 s away when the
    /// driver reached the car (field test, 0.5.4).
    pub fn link_dropped(&mut self, now: T) {
        // The target was that link: wait for the next one. Retrying on it
        // cannot succeed and cancels the pending connection each time.
        self.target = 0;
        self.target_at = None;
        self.backoff = self.backoff.max(LINK_DROP_RETRY);
        self.retry_at = Some(now + LINK_DROP_RETRY);
    }
    /// The link the key was connected over is gone: what was heard before it
    /// is of no use for the next one, which the watcher reports. Retrying on
    /// it would pause the watcher just as it asks for the next link.
    pub fn link_lost(&mut self) {
        self.target = 0;
        self.target_at = None;
    }
    /// A connection that failed for any other reason (e.g. the car refused
    /// the key): retries back off.
    pub fn failed(&mut self, now: T) {
        self.backoff = (self.backoff * 2)
            .max(Duration::from_secs(1))
            .min(Duration::from_secs(60));
        self.retry_at = Some(now + self.backoff);
    }
    pub fn connected(&mut self) {
        self.backoff = Duration::ZERO;
        self.retry_at = None;
    }
}

/// Longest the phone is kept awake per approach while the car is near but the
/// phone key is not connected (see [`RetryAwake`]).
pub(crate) const RETRY_AWAKE_CAP: Duration = Duration::from_secs(60);

/// How long a connection must last to end an approach (see [`RetryAwake`]).
pub(crate) const RETRY_AWAKE_SETTLED: Duration = Duration::from_secs(30);

/// Whether the phone must stay awake so a deferred connection retry runs.
///
/// While the phone may sleep, only the pending connection completing wakes
/// it. Once the car's link is up there is nothing left to complete, and the
/// retry backoff is a timer, which does not run while the phone is suspended:
/// a field test (0.5.2) had the car linked, the retry due 4 s later and the
/// phone asleep until it was taken out of the pocket 40 s later. An episode
/// starts when the car is near and the key not connected, and ends when the
/// car is far or a connection has lasted [`RETRY_AWAKE_SETTLED`]. The lease
/// is wanted for at most [`RETRY_AWAKE_CAP`] of each episode, so a car
/// hovering at the edge of range cannot keep the phone awake indefinitely.
/// A shorter connection does not end the episode: at the edge of range the
/// key connected and dropped about 3 s later over a thousand times a night,
/// each drop a new episode, and the phone was held awake 39 minutes an hour
/// (a user's logs, 0.6.0).
pub(crate) struct RetryAwake<T = Instant> {
    since: Option<T>,
    /// The first call that saw the current connection.
    connected_since: Option<T>,
}

impl<T> Default for RetryAwake<T> {
    fn default() -> Self {
        Self {
            since: None,
            connected_since: None,
        }
    }
}

impl<T: Moment> RetryAwake<T> {
    pub fn wanted(&mut self, now: T, near: bool, connected: bool) -> bool {
        if !near {
            *self = Self::default();
            return false;
        }
        if connected {
            let connected_since = *self.connected_since.get_or_insert(now);
            if now.duration_since(connected_since) >= RETRY_AWAKE_SETTLED {
                self.since = None;
            }
            return false;
        }
        self.connected_since = None;
        let since = *self.since.get_or_insert(now);
        now.duration_since(since) < RETRY_AWAKE_CAP
    }

    /// As the model names it: "off" (no episode), "on" or "spent".
    #[cfg(test)]
    pub(crate) fn episode(&self, now: T) -> &'static str {
        let settled = self
            .connected_since
            .is_some_and(|at| now.duration_since(at) >= RETRY_AWAKE_SETTLED);
        match self.since {
            None => "off",
            Some(_) if settled => "off",
            Some(since) if now.duration_since(since) < RETRY_AWAKE_CAP => "on",
            Some(_) => "spent",
        }
    }

    /// Moves the start of the episode, if one runs.
    #[cfg(test)]
    pub(crate) fn set_since(&mut self, at: T) {
        if self.since.is_some() {
            self.since = Some(at);
        }
    }

    /// Moves the start of the connection, if one was seen.
    #[cfg(test)]
    pub(crate) fn set_connected_since(&mut self, at: T) {
        if self.connected_since.is_some() {
            self.connected_since = Some(at);
        }
    }
}

pub(crate) fn inside<T: Moment>(connected: T, status_at: T, now: T, present: bool) -> bool {
    present
        && now.duration_since(connected) >= Duration::from_secs(45)
        && now.duration_since(status_at) <= Duration::from_secs(30)
}

/// A single runtime-owned deadline, independent of Automagic flow concurrency.
/// Raw `presence_far` remains immediate. Only `presence_inside` cancels a departure
/// within a session; stopped/restarted sessions and VIN changes discard it.
pub(crate) struct AwayDeadline<T = Instant> {
    pending: Option<PendingAway<T>>,
}

// Not derived: the derive would require `T: Default`, which `Instant` is not.
impl<T> Default for AwayDeadline<T> {
    fn default() -> Self {
        Self { pending: None }
    }
}

struct PendingAway<T> {
    deadline: T,
    /// The session: VIN (`None`: unset) and generation.
    vin: Option<Vin>,
    generation: u64,
}

impl<T: Moment> AwayDeadline<T> {
    pub(crate) fn observe(
        &mut self,
        kind: PresenceEvent,
        vin: Option<Vin>,
        generation: u64,
        now: T,
    ) {
        self.discard_other_session(vin, generation);
        match kind {
            PresenceEvent::Far if self.pending.is_none() => {
                self.pending = Some(PendingAway {
                    deadline: now + Duration::from_secs(180),
                    vin,
                    generation,
                });
            }
            PresenceEvent::Inside | PresenceEvent::Stopped | PresenceEvent::Restarted => {
                self.pending = None;
            }
            _ => (),
        }
    }

    pub(crate) fn deadline(&self) -> Option<T> {
        self.pending.as_ref().map(|away| away.deadline)
    }

    /// Whether this session's departure is due; it is confirmed only once.
    pub(crate) fn take_due(&mut self, now: T, vin: Option<Vin>, generation: u64) -> bool {
        self.discard_other_session(vin, generation);
        if self.deadline().is_some_and(|deadline| now >= deadline) {
            self.pending = None;
            return true;
        }
        false
    }

    fn discard_other_session(&mut self, vin: Option<Vin>, generation: u64) {
        if self
            .pending
            .as_ref()
            .is_some_and(|away| away.vin != vin || away.generation != generation)
        {
            self.pending = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropped_links_do_not_grow_the_backoff() {
        let start = Instant::now();
        let at = |millis| start + Duration::from_millis(millis);
        let mut state = Proximity::default();
        for drop in 0..20 {
            state.advertisement(at(drop * 2000), 7, 0);
            assert!(state.can_connect(at(drop * 2000)));
            state.link_dropped(at(drop * 2000));
            // Nothing to connect to until the car is heard again.
            assert!(!state.can_connect(at(drop * 2000 + 1500)));
        }
        // The driver arrives: the link is up right after the last drop.
        state.advertisement(at(38_500), 7, 0);
        assert!(!state.can_connect(at(38_999)));
        assert!(state.can_connect(at(39_000)));
        // Other failures still back off.
        state.failed(at(39_000));
        assert_eq!(state.backoff, Duration::from_secs(2));
        state.failed(at(41_000));
        assert_eq!(state.backoff, Duration::from_secs(4));
    }

    #[test]
    fn retry_awake_is_capped_per_approach() {
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let mut awake = RetryAwake::default();
        assert!(!awake.wanted(at(0), false, false), "car away");
        assert!(
            awake.wanted(at(1), true, false),
            "car near, key not connected"
        );
        assert!(awake.wanted(at(60), true, false));
        assert!(!awake.wanted(at(61), true, false), "capped after 60 s");
        assert!(
            !awake.wanted(at(200), true, false),
            "still the same approach"
        );
        assert!(!awake.wanted(at(201), false, false), "car far ends it");
        assert!(awake.wanted(at(202), true, false), "a new approach");
    }

    #[test]
    fn retry_awake_ends_once_a_connection_lasts() {
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let mut awake = RetryAwake::default();
        assert!(awake.wanted(at(0), true, false));
        assert!(
            !awake.wanted(at(5), true, true),
            "connected: the phone may sleep"
        );
        assert!(!awake.wanted(at(35), true, true), "lasted 30 s");
        assert!(!awake.wanted(at(3600), true, true));
        // The link drops while the car is still near: retries need the CPU.
        assert!(awake.wanted(at(3601), true, false));
        assert!(!awake.wanted(at(3662), true, false));
    }

    /// At the edge of range: each short connection used to start a new
    /// episode with a full cap.
    #[test]
    fn retry_awake_short_connections_share_the_cap() {
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let mut awake = RetryAwake::default();
        let mut secs = 0;
        while secs < 600 {
            let wanted = awake.wanted(at(secs), true, false);
            assert_eq!(wanted, secs < 60, "at {secs} s");
            assert!(!awake.wanted(at(secs + 1), true, true));
            assert!(!awake.wanted(at(secs + 4), true, true));
            secs += 5;
        }
        assert!(!awake.wanted(at(secs), false, false), "car far ends it");
        assert!(awake.wanted(at(secs + 1), true, false), "a new approach");
    }

    fn car() -> Vin {
        "5YJ3E1EA0PF000001".parse().unwrap()
    }

    fn other_car() -> Vin {
        "5YJ3E1EA0PF000002".parse().unwrap()
    }
    #[test]
    fn connected_link_survives_missing_advertisements_and_stale_target_cannot_reconnect() {
        let now = Instant::now();
        let mut state = Proximity::default();
        state.advertisement(now, 1, -80);
        state.advertisement(now, 1, -80);
        assert!(state.can_connect(now));
        assert!(!state.tick(now + Duration::from_secs(60), true));
        assert!(state.near);
        assert!(!state.can_connect(now + Duration::from_secs(60)));
        assert!(state.tick(now + Duration::from_secs(76), false));
        assert!(!state.near);
    }
    #[test]
    fn weak_samples_and_failures_do_not_spin_reconnects() {
        let now = Instant::now();
        let mut state = Proximity::default();
        state.advertisement(now, 1, -100);
        assert!(!state.can_connect(now));
        state.advertisement(now, 2, -80);
        state.advertisement(now, 2, -80);
        state.failed(now);
        assert!(!state.can_connect(now));
        assert!(state.can_connect(now + Duration::from_secs(1)));
        state.advertisement(now + Duration::from_secs(2), 3, -100);
        assert!(!state.can_connect(now + Duration::from_secs(2)));
    }

    #[test]
    fn one_strong_sample_enters_near_but_band_and_far_samples_do_not() {
        let now = Instant::now();
        // Samples in the hysteresis band or below never enter "near".
        let mut state = Proximity::default();
        state.advertisement(now, 1, EXIT_RSSI);
        state.advertisement(now, 1, ENTER_RSSI - 1);
        state.advertisement(now, 1, EXIT_RSSI - 1);
        assert!(!state.near);
        // A single sample at the entry threshold does.
        state.advertisement(now, 1, ENTER_RSSI);
        assert!(state.near);
        assert!(state.can_connect(now));
    }

    #[test]
    fn field_advertising_cadence_enters_near() {
        // Recorded arrivals (0.4.0-2): -98 then -87 dBm 8 s later, then
        // nothing for 20 s. The -87 sample alone must start the connection.
        let now = Instant::now();
        let mut state = Proximity::default();
        state.advertisement(now, 1, -98);
        assert!(!state.near);
        state.advertisement(now + Duration::from_secs(8), 1, -87);
        assert!(state.near);
        let mut state = Proximity::default();
        state.advertisement(now, 1, -53);
        assert!(state.near);
        assert!(state.can_connect(now));
    }

    #[test]
    fn hysteresis_band_keeps_a_near_vehicle_near_until_samples_turn_far() {
        let now = Instant::now();
        let mut state = Proximity::default();
        state.advertisement(now, 1, -60);
        state.advertisement(now, 1, -60);
        assert!(state.near);
        // Fading into the band keeps presence and the target fresh.
        let mut at = now;
        for _ in 0..10 {
            at += Duration::from_secs(5);
            state.advertisement(at, 2, i32::midpoint(ENTER_RSSI, EXIT_RSSI));
            assert!(!state.tick(at, false), "band samples must not depart");
        }
        assert!(state.can_connect(at));
        assert_eq!(state.target, 2);
        // Far samples do not refresh presence: departure follows the timeout.
        for _ in 0..4 {
            at += Duration::from_secs(5);
            state.advertisement(at, 3, EXIT_RSSI - 1);
        }
        assert!(!state.can_connect(at));
        assert!(state.tick(at, false));
        assert!(!state.near);
        // Re-entering needs a strong sample again, not a band one.
        state.advertisement(at, 4, ENTER_RSSI - 1);
        assert!(!state.near);
        state.advertisement(at, 4, ENTER_RSSI);
        assert!(state.near);
    }

    #[test]
    fn inside_requires_settled_connection_and_fresh_positive_vehicle_report() {
        let connected = Instant::now();
        let now = connected + Duration::from_secs(46);
        assert!(inside(connected, now, now, true));
        assert!(!inside(connected, now, now, false));
        assert!(!inside(now, now, now, true));
        assert!(!inside(connected, connected, now, true));
    }

    #[test]
    fn repeated_departures_keep_first_deadline_and_expire_only_once() {
        let now = Instant::now();
        let mut away = AwayDeadline::default();
        away.observe(PresenceEvent::Far, Some(car()), 1, now);
        away.observe(
            PresenceEvent::Far,
            Some(car()),
            1,
            now + Duration::from_secs(120),
        );
        assert!(!away.take_due(now + Duration::from_secs(179), Some(car()), 1));
        assert!(away.take_due(now + Duration::from_secs(180), Some(car()), 1));
        assert!(!away.take_due(now + Duration::from_secs(300), Some(car()), 1));
    }

    #[test]
    fn inside_at_deadline_cancels_and_next_departure_gets_a_fresh_timer() {
        let now = Instant::now();
        let mut away = AwayDeadline::default();
        away.observe(PresenceEvent::Far, Some(car()), 1, now);
        let later = now + Duration::from_secs(180);
        away.observe(PresenceEvent::Inside, Some(car()), 1, later);
        assert!(!away.take_due(later, Some(car()), 1));
        away.observe(PresenceEvent::Far, Some(car()), 1, later);
        assert!(!away.take_due(later + Duration::from_secs(179), Some(car()), 1));
        assert!(away.take_due(later + Duration::from_secs(180), Some(car()), 1));
    }

    #[test]
    fn only_inside_cancels_within_session_but_stops_and_identity_changes_discard_timer() {
        let now = Instant::now();
        let later = now + Duration::from_secs(180);
        for kind in [
            PresenceEvent::Near,
            PresenceEvent::AuthOk,
            PresenceEvent::Disconnected,
            PresenceEvent::Error,
        ] {
            let mut away = AwayDeadline::default();
            away.observe(PresenceEvent::Far, Some(car()), 1, now);
            away.observe(kind, Some(car()), 1, now);
            assert!(away.take_due(later, Some(car()), 1));
        }
        for kind in [PresenceEvent::Stopped, PresenceEvent::Restarted] {
            let mut away = AwayDeadline::default();
            away.observe(PresenceEvent::Far, Some(car()), 1, now);
            away.observe(kind, Some(car()), 1, now);
            assert!(!away.take_due(later, Some(car()), 1));
        }
        for (vin, generation) in [(Some(other_car()), 1), (Some(car()), 2)] {
            let mut away = AwayDeadline::default();
            away.observe(PresenceEvent::Far, Some(car()), 1, now);
            assert!(!away.take_due(later, vin, generation));
            assert!(!away.take_due(later, Some(car()), 1));
        }
    }
}
