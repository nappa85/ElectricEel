//! Kani proofs for the phone-key policy (run with `cargo kani`, see
//! `docs/verification.md`). Each harness drives the real `Proximity` /
//! `AwayDeadline` / `RetryAwake` code through every bounded sequence of
//! calls, with every timing and every argument value, and checks a property
//! after each call.
use super::{
    inside, AwayDeadline, Moment, PresenceEvent, Proximity, RetryAwake, ENTER_RSSI, EXIT_RSSI,
    RETRY_AWAKE_CAP, RETRY_AWAKE_SETTLED,
};
use crate::ids::Vin;
use std::ops::Add;
use std::time::Duration;

/// A symbolic monotonic clock: the offset from an arbitrary epoch. Mirrors
/// `Instant`: adding panics on overflow, `duration_since` saturates at zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Clock(pub(crate) Duration);

impl Add<Duration> for Clock {
    type Output = Self;
    fn add(self, duration: Duration) -> Self {
        Self(
            self.0
                .checked_add(duration)
                .expect("overflow when adding duration to instant"),
        )
    }
}

impl Moment for Clock {
    fn duration_since(&self, earlier: Self) -> Duration {
        self.0.saturating_sub(earlier.0)
    }
}

/// Any duration of at most `max_secs` seconds, at nanosecond resolution.
pub(crate) fn any_duration(max_secs: u64) -> Duration {
    let secs: u64 = kani::any();
    let nanos: u32 = kani::any();
    kani::assume(secs <= max_secs && nanos < 1_000_000_000);
    Duration::new(secs, nanos)
}

/// Any start time within ~35,000 years of the epoch, so no proof depends on
/// the clock overflowing (a real `Instant` never gets near that either).
pub(crate) fn any_clock() -> Clock {
    Clock(any_duration(1 << 40))
}

/// Longest gap between two calls. Every threshold in the policy is at most
/// 60 s, so longer gaps behave like this one.
const MAX_GAP_SECS: u64 = 120;

/// The retry delay after `failures` consecutive failed connections:
/// 1 s, 2 s, 4 s, ... capped at 60 s.
fn backoff_after(failures: u32) -> Duration {
    if failures == 0 {
        Duration::ZERO
    } else {
        Duration::from_secs(1u64 << (failures - 1).min(6)).min(Duration::from_secs(60))
    }
}

#[derive(Clone, Copy, kani::Arbitrary)]
enum ProximityCall {
    Advertisement { target: u64, rssi: i32 },
    Tick { connected: bool },
    Failed,
    LinkDropped,
    Connected,
}

/// Facts about the calls made so far, kept beside the state under test.
#[derive(Default)]
struct History {
    /// The latest advertisement: time, target, RSSI.
    last_advertisement: Option<(Clock, u64, i32)>,
    /// The latest proof that the car is present: an advertisement at or
    /// above `ENTER_RSSI`, one above `EXIT_RSSI` while already near, or a
    /// tick with a live connection.
    last_presence: Option<Clock>,
    /// Whether an advertisement at or above `ENTER_RSSI` or a live
    /// connection happened since the start or the last departure.
    entered: bool,
    /// Failed connections since the last success or departure (dropped links
    /// count as one at most), and when the latest failure or drop allows a
    /// retry.
    failures: u32,
    retry_from: Option<Clock>,
}

const PROXIMITY_STEPS: usize = 6;

/// Over every sequence of `PROXIMITY_STEPS` calls:
/// - a connection is only allowed to the target of the latest advertisement,
///   when that advertisement was not "far" and is at most 4 s old;
/// - retries follow the backoff: 1 s, 2 s, 4 s, ... capped at 60 s; after a
///   dropped link they come 1 s later at the earliest, however many dropped
///   before, and only once the car is heard again;
/// - "near" needs a strong advertisement or a live connection first, and
///   lasts at most 15 s past the latest proof of presence;
/// - departure is reported only for a near car, and never early;
/// - away from the car no target is kept;
/// - nothing panics.
#[kani::proof]
#[kani::unwind(8)]
fn proximity_policy() {
    let mut now = any_clock();
    let mut proximity = Proximity::<Clock>::default();
    let mut history = History::default();
    let fifteen = Duration::from_secs(15);

    for _ in 0..PROXIMITY_STEPS {
        now = now + any_duration(MAX_GAP_SECS);
        let was_near = proximity.near;
        match kani::any() {
            ProximityCall::Advertisement { target, rssi } => {
                proximity.advertisement(now, target, rssi);
                history.last_advertisement = Some((now, target, rssi));
                if rssi >= ENTER_RSSI {
                    history.entered = true;
                }
                if rssi >= ENTER_RSSI || (rssi >= EXIT_RSSI && was_near) {
                    history.last_presence = Some(now);
                }
            }
            ProximityCall::Tick { connected } => {
                let departed = proximity.tick(now, connected);
                if connected {
                    assert!(!departed, "a live connection never departs");
                    history.entered = true;
                    history.last_presence = Some(now);
                }
                if departed {
                    assert!(was_near && !proximity.near, "departure needs a near car");
                    let seen = history.last_presence.expect("near without presence");
                    assert!(now.duration_since(seen) > fifteen, "departed early");
                    kani::cover!(true, "a near car departs");
                    history.entered = false;
                    history.failures = 0;
                    history.retry_from = None;
                } else if proximity.near && !connected {
                    let seen = history.last_presence.expect("near without presence");
                    assert!(now.duration_since(seen) <= fifteen, "stayed near too long");
                }
            }
            ProximityCall::Failed => {
                proximity.failed(now);
                history.failures = history.failures.saturating_add(1);
                history.retry_from = Some(now + backoff_after(history.failures));
            }
            ProximityCall::LinkDropped => {
                proximity.link_dropped(now);
                history.failures = history.failures.max(1);
                // Only a later advertisement may lead to a connection.
                history.last_advertisement = None;
                history.retry_from = Some(now + Duration::from_secs(1));
            }
            ProximityCall::Connected => {
                proximity.connected();
                history.failures = 0;
                history.retry_from = None;
            }
        }

        assert!(!proximity.near || history.entered, "near without entering");
        assert!(
            proximity.near || (proximity.target == 0 && proximity.target_at.is_none()),
            "a target kept while away"
        );
        assert_eq!(proximity.backoff, backoff_after(history.failures));

        assert_eq!(proximity.retry_at, history.retry_from);

        let probe = now + any_duration(MAX_GAP_SECS);
        if proximity.can_connect(probe) {
            let (seen, target, rssi) = history
                .last_advertisement
                .expect("connect without an advertisement");
            assert!(rssi >= EXIT_RSSI, "connect after a far advertisement");
            assert!(
                target != 0 && target == proximity.target,
                "connect to a stale target"
            );
            assert!(probe.duration_since(seen) <= Duration::from_secs(4));
            if let Some(retry_from) = history.retry_from {
                assert!(probe >= retry_from, "retry too soon");
                kani::cover!(history.failures >= 2, "a retry after repeated failures");
            }
            kani::cover!(rssi < ENTER_RSSI, "a band sample keeps a target");
        }
    }
}

/// Every backoff `failed` can produce, and zero.
const BACKOFFS: [u64; 8] = [0, 1, 2, 4, 8, 16, 32, 60];

/// What holds of a `Proximity` at time `now`, after any calls at earlier
/// times: no target while away; a near car has been seen; no time stored
/// is in the future; a retry is pending exactly while there is a backoff,
/// at most one backoff ahead, and the backoff is one `failed` can produce.
fn invariant(proximity: &Proximity<Clock>, now: Clock) -> bool {
    let past = |at: Option<Clock>| at.is_none_or(|at| at <= now);
    (proximity.near || (proximity.target == 0 && proximity.target_at.is_none()))
        && (!proximity.near || proximity.last_seen.is_some())
        && (proximity.target == 0 || proximity.target_at.is_some())
        && past(proximity.last_seen)
        && past(proximity.target_at)
        && BACKOFFS.contains(&proximity.backoff.as_secs())
        && proximity.backoff.subsec_nanos() == 0
        && proximity.retry_at.is_some() == !proximity.backoff.is_zero()
        && proximity
            .retry_at
            .is_none_or(|retry| retry <= now + proximity.backoff)
}

fn any_time(limit: Clock) -> Option<Clock> {
    kani::any::<bool>().then(|| {
        let at = any_clock();
        kani::assume(at <= limit + Duration::from_secs(60));
        at
    })
}

/// Base case: a new `Proximity` satisfies the invariant.
#[kani::proof]
fn proximity_invariant_holds_at_start() {
    assert!(invariant(&Proximity::default(), any_clock()));
}

/// Inductive step: from any state satisfying the invariant, one call of
/// any kind, with any arguments, at any later time, keeps it. With the base
/// case this proves the invariant after any number of calls, unlike
/// `proximity_policy`, which follows sequences of up to six. Each call also
/// keeps its promise:
/// - a tick without a link leaves a near car near only within 15 s of its
///   last sighting, so a car that left always departs;
/// - a departure is only reported for a near car;
/// - after a failure, no connection is allowed for at least 1 s;
/// - after a dropped link the retry is due in exactly 1 s, whatever failed
///   before.
#[kani::proof]
fn proximity_invariant_is_inductive() {
    let before = any_clock();
    let mut proximity = Proximity::<Clock> {
        near: kani::any(),
        last_seen: any_time(before),
        target: kani::any(),
        target_at: any_time(before),
        retry_at: any_time(before),
        backoff: Duration::from_secs(kani::any()),
    };
    kani::assume(invariant(&proximity, before));
    kani::cover!(
        proximity.near && proximity.target != 0 && proximity.backoff.as_secs() == 60,
        "near, with a target, after many failures"
    );
    // Any later time: up to ~34 years after `before`.
    let now = before + any_duration(1 << 30);
    let was_near = proximity.near;
    match kani::any() {
        ProximityCall::Advertisement { target, rssi } => {
            proximity.advertisement(now, target, rssi);
        }
        ProximityCall::Tick { connected } => {
            let departed = proximity.tick(now, connected);
            assert!(!departed || (was_near && !proximity.near));
            kani::cover!(departed, "a near car departs");
            if !connected && proximity.near {
                let seen = proximity.last_seen.unwrap();
                assert!(now.duration_since(seen) <= Duration::from_secs(15));
            }
        }
        ProximityCall::Failed => {
            proximity.failed(now);
            let soon = any_duration(1);
            kani::assume(soon < Duration::from_secs(1));
            assert!(!proximity.can_connect(now + soon));
        }
        ProximityCall::LinkDropped => {
            proximity.link_dropped(now);
            let second = Duration::from_secs(1);
            assert!(proximity.retry_at == Some(now + second), "a drop waits 1 s");
            let soon = any_duration(1);
            kani::assume(soon < second);
            assert!(!proximity.can_connect(now + soon));
        }
        ProximityCall::Connected => proximity.connected(),
    }
    assert!(invariant(&proximity, now));
}

const RETRY_AWAKE_STEPS: usize = 6;

/// Over every sequence of `RETRY_AWAKE_STEPS` calls, with any timing and any
/// inputs, checked against the call history. An approach starts with a call
/// with the car near and the key not connected, and goes on until a call
/// with the car far, or until a run of connected calls has lasted
/// `RETRY_AWAKE_SETTLED`: shorter connections do not end it.
/// - the phone is kept awake only near and not connected, and only within
///   `RETRY_AWAKE_CAP` of the approach's first call;
/// - the first call of every approach keeps it awake;
/// - once released within an approach, it stays released until the approach
///   ends;
/// - nothing panics.
#[kani::proof]
#[kani::unwind(8)]
fn retry_awake_policy() {
    let mut now = any_clock();
    let mut awake = RetryAwake::<Clock>::default();
    // The first call of the current approach, whether the phone was released
    // during it, and the first call of the current run of connected calls.
    let mut approach: Option<Clock> = None;
    let mut released = false;
    let mut connection: Option<Clock> = None;

    for _ in 0..RETRY_AWAKE_STEPS {
        now = now + any_duration(MAX_GAP_SECS);
        let near: bool = kani::any();
        let connected: bool = kani::any();
        let wanted = awake.wanted(now, near, connected);

        if !near {
            assert!(!wanted, "awake while far");
            approach = None;
            released = false;
            connection = None;
        } else if connected {
            assert!(!wanted, "awake while connected");
            let since = *connection.get_or_insert(now);
            if now.duration_since(since) >= RETRY_AWAKE_SETTLED {
                kani::cover!(approach.is_some(), "a lasting connection ends an approach");
                approach = None;
                released = false;
            } else {
                kani::cover!(approach.is_some(), "a short connection within an approach");
            }
        } else {
            connection = None;
            let start = *approach.get_or_insert(now);
            if start == now {
                assert!(wanted, "an approach starts awake");
            }
            if wanted {
                assert!(
                    now.duration_since(start) < RETRY_AWAKE_CAP,
                    "awake past the cap"
                );
                assert!(!released, "awake again within one approach");
                kani::cover!(start != now, "still awake later in an approach");
            } else {
                kani::cover!(true, "released by the cap");
                released = true;
            }
        }
    }
}

/// The same policy without a bound on the number of calls, by induction.
/// Invariant: the stored starts are not in the future. From any state
/// satisfying it, one call with any inputs at any later time keeps it, and:
/// - the phone is kept awake only while near and not connected, within
///   `RETRY_AWAKE_CAP` of the stored start;
/// - a call continuing an approach keeps its start, so the start is always
///   the approach's first call and the cap counts from there; a connected
///   call keeps it too, unless the connection has lasted
///   `RETRY_AWAKE_SETTLED`;
/// - a far call clears both, so the next approach gets a full cap.
#[kani::proof]
fn retry_awake_is_inductive() {
    let before = any_clock();
    let start = any_time(before);
    let connected_start = any_time(before);
    kani::assume(start.is_none_or(|at| at <= before));
    kani::assume(connected_start.is_none_or(|at| at <= before));
    let mut awake = RetryAwake::<Clock> {
        since: start,
        connected_since: connected_start,
    };
    let now = before + any_duration(1 << 30);
    let near: bool = kani::any();
    let connected: bool = kani::any();
    let wanted = awake.wanted(now, near, connected);

    assert!(
        awake.since.is_none_or(|at| at <= now),
        "a start in the future"
    );
    assert!(
        awake.connected_since.is_none_or(|at| at <= now),
        "a connection start in the future"
    );
    if !near {
        assert!(
            !wanted && awake.since.is_none() && awake.connected_since.is_none(),
            "an approach outlived the car"
        );
    } else if connected {
        assert!(!wanted, "awake while connected");
        let since = awake.connected_since.expect("a connection without a start");
        assert!(
            connected_start.is_none_or(|at| at == since),
            "a connection restarted"
        );
        if now.duration_since(since) >= RETRY_AWAKE_SETTLED {
            assert!(
                awake.since.is_none(),
                "a lasting connection kept the approach"
            );
        } else {
            assert!(
                awake.since == start,
                "a short connection ended the approach"
            );
            kani::cover!(start.is_some(), "an approach goes on through a connection");
        }
    } else {
        assert!(
            awake.connected_since.is_none(),
            "a connection outlived its end"
        );
        let since = awake.since.expect("an approach without a start");
        assert!(start.is_none_or(|at| at == since), "an approach restarted");
        assert_eq!(wanted, now.duration_since(since) < RETRY_AWAKE_CAP);
        kani::cover!(start.is_some() && wanted, "awake later in an approach");
        kani::cover!(start.is_some() && !wanted, "released by the cap");
    }
}

/// "Inside" needs a link settled for 45 s and a vehicle report at most 30 s
/// old saying the phone is present; connecting earlier never undoes it.
#[kani::proof]
fn inside_needs_settled_link_and_fresh_report() {
    let connected = any_clock();
    let status_at = any_clock();
    let now = any_clock();
    let present = kani::any();
    if inside(connected, status_at, now, present) {
        assert!(present);
        assert!(now >= connected + Duration::from_secs(45));
        assert!(now.duration_since(status_at) <= Duration::from_secs(30));
        let earlier = any_clock();
        kani::assume(earlier <= connected);
        assert!(inside(earlier, status_at, now, present));
    }
}

/// A session: VIN set or not, and which of two generations.
type Session = (bool, bool);

fn vin(session: Session) -> Option<Vin> {
    session.0.then(|| "5YJ3E1EA0PF000001".parse().unwrap())
}

fn generation(session: Session) -> u64 {
    u64::from(session.1)
}

#[derive(Clone, Copy)]
enum AwayCall {
    Observe(PresenceEvent),
    /// `take_due`, and whether it confirmed the departure.
    Take(bool),
}

#[derive(Clone, Copy)]
struct AwayEntry {
    session: Session,
    call: AwayCall,
    at: Clock,
}

/// The specification of `AwayDeadline`, written over the whole call history
/// instead of a state: a departure is pending when a `Far` was observed and
/// every later call was for the same session, none of them `Inside`,
/// `Stopped`, `Restarted` or a `take_due` that confirmed it. Its
/// deadline is 180 s after the first such `Far`.
fn specified_deadline(history: &[AwayEntry]) -> Option<Clock> {
    let session = history.last()?.session;
    let mut first_far = None;
    for entry in history.iter().rev() {
        if entry.session != session {
            break;
        }
        match entry.call {
            AwayCall::Observe(
                PresenceEvent::Inside | PresenceEvent::Stopped | PresenceEvent::Restarted,
            )
            | AwayCall::Take(true) => break,
            AwayCall::Observe(PresenceEvent::Far) => first_far = Some(entry.at),
            AwayCall::Observe(_) | AwayCall::Take(false) => (),
        }
    }
    first_far.map(|far| far + Duration::from_secs(180))
}

const AWAY_STEPS: usize = 5;

/// Over every sequence of `AWAY_STEPS` calls, with and without a VIN and
/// across two generations, `AwayDeadline` matches `specified_deadline`: its deadline is
/// the specified one after every call, and `take_due` confirms it
/// exactly when the specified deadline has passed. So a departure is never
/// confirmed early, never twice, never for another session, and never after
/// the car was seen inside.
#[kani::proof]
// 18: parsing the test VIN walks its 17 bytes.
#[kani::unwind(18)]
fn away_deadline_matches_specification() {
    let mut now = any_clock();
    let mut away = AwayDeadline::<Clock>::default();
    let mut history: Vec<AwayEntry> = Vec::with_capacity(AWAY_STEPS);

    for _ in 0..AWAY_STEPS {
        now = now + any_duration(2 * 180);
        let session: Session = kani::any();
        let call = if kani::any() {
            let kind: PresenceEvent = kani::any();
            away.observe(kind, vin(session), generation(session), now);
            AwayCall::Observe(kind)
        } else {
            // Before this call is recorded, a pending departure of another
            // session is discarded, exactly as for an unsuccessful take.
            history.push(AwayEntry {
                session,
                call: AwayCall::Take(false),
                at: now,
            });
            let due = specified_deadline(&history).is_some_and(|deadline| now >= deadline);
            history.pop();
            let taken = away.take_due(now, vin(session), generation(session));
            assert_eq!(taken, due);
            kani::cover!(due, "a departure is confirmed");
            AwayCall::Take(due)
        };
        history.push(AwayEntry {
            session,
            call,
            at: now,
        });
        assert_eq!(away.deadline(), specified_deadline(&history));
    }
}
