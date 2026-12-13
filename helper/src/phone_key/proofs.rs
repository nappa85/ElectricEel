//! Kani proofs for the phone-key policy (run with `cargo kani`, see
//! `docs/verification.md`). Each harness drives the real `Proximity` /
//! `AwayDeadline` code through every bounded sequence of calls, with every
//! timing and every argument value, and checks a property after each call.
use super::{inside, AwayDeadline, Moment, PresenceEvent, Proximity, ENTER_RSSI, EXIT_RSSI};
use crate::ids::Vin;
use std::ops::Add;
use std::time::Duration;

/// A symbolic monotonic clock: the offset from an arbitrary epoch. Mirrors
/// `Instant`: adding panics on overflow, `duration_since` saturates at zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Clock(Duration);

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
fn any_duration(max_secs: u64) -> Duration {
    let secs: u64 = kani::any();
    let nanos: u32 = kani::any();
    kani::assume(secs <= max_secs && nanos < 1_000_000_000);
    Duration::new(secs, nanos)
}

/// Any start time within ~35,000 years of the epoch, so no proof depends on
/// the clock overflowing (a real `Instant` never gets near that either).
fn any_clock() -> Clock {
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
    /// Failed connections since the last success or departure, and the time
    /// of the latest.
    failures: u32,
    last_failure: Option<Clock>,
}

const PROXIMITY_STEPS: usize = 6;

/// Over every sequence of `PROXIMITY_STEPS` calls:
/// - a connection is only allowed to the target of the latest advertisement,
///   when that advertisement was not "far" and is at most 4 s old;
/// - retries follow the backoff: 1 s, 2 s, 4 s, ... capped at 60 s;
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
                    history.last_failure = None;
                } else if proximity.near && !connected {
                    let seen = history.last_presence.expect("near without presence");
                    assert!(now.duration_since(seen) <= fifteen, "stayed near too long");
                }
            }
            ProximityCall::Failed => {
                proximity.failed(now);
                history.failures = history.failures.saturating_add(1);
                history.last_failure = Some(now);
            }
            ProximityCall::Connected => {
                proximity.connected();
                history.failures = 0;
                history.last_failure = None;
            }
        }

        assert!(!proximity.near || history.entered, "near without entering");
        assert!(
            proximity.near || (proximity.target == 0 && proximity.target_at.is_none()),
            "a target kept while away"
        );
        assert_eq!(proximity.backoff, backoff_after(history.failures));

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
            if let Some(failed) = history.last_failure {
                assert!(
                    probe >= failed + backoff_after(history.failures),
                    "retry too soon"
                );
                kani::cover!(history.failures >= 2, "a retry after repeated failures");
            }
            kani::cover!(rssi < ENTER_RSSI, "a band sample keeps a target");
        }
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
