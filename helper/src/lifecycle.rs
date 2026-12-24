//! Phone-key lifecycle rules as pure decisions. `Core` gathers the facts
//! under its lifecycle gate and carries out what these return; the runtime
//! filters presence events with [`is_current`].
//!
//! The Quint model `model/phone_key_lifecycle.qnt` states the same rules
//! (`startDecision`, `maintainDecision`, `isCurrent`) and checks how the
//! tasks and threads around them interleave. `core/replay_tests.rs` replays the
//! model's traces against `Core`, so the two cannot drift apart unnoticed.

/// What `Core::start_phone_key` does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Start {
    /// Presence already runs: nothing changes.
    Running,
    /// No paired VIN with a key: presence stays off and the CPU lease is not
    /// wanted.
    NotEligible,
    /// Start presence, after retiring the session if presence had been
    /// started but is no longer active (so a new generation runs it).
    Launch { retire_first: bool },
}

/// Every outcome but [`Start::Running`] also clears `phone_key_started`
/// until a start succeeds.
pub(crate) fn start(started: bool, presence_active: bool, eligible: bool) -> Start {
    if started && presence_active {
        Start::Running
    } else if !eligible {
        Start::NotEligible
    } else {
        Start::Launch {
            retire_first: started && !presence_active,
        }
    }
}

/// What `Core::maintain_phone_key` does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Maintenance {
    /// A `Stopped` of the current generation was seen: presence is no
    /// longer started.
    pub stopped: bool,
    /// Retire the session and start presence again.
    pub restart: bool,
}

/// `stopped_generation` is the newest generation whose `Stopped` the
/// runtime recorded since the last maintenance (0: none); `retry_due` is
/// whether a scheduled retry, if any, is due.
pub(crate) fn maintain(
    stopped_generation: u64,
    generation: u64,
    enabled: bool,
    started: bool,
    retry_due: bool,
) -> Maintenance {
    let stopped = stopped_generation != 0 && stopped_generation == generation;
    let started = started && !stopped;
    Maintenance {
        stopped,
        restart: enabled && retry_due && !started,
    }
}

/// Whether an event of `event_generation` still concerns the session of
/// `generation`; older ones are stale and dropped.
pub(crate) fn is_current(event_generation: u64, generation: u64) -> bool {
    event_generation >= generation
}

#[cfg(kani)]
mod proofs {
    use super::{maintain, start, Start};

    /// Presence is left alone only while it really runs, is never started
    /// without eligibility, and is retired first exactly when it was
    /// started but died.
    #[kani::proof]
    fn start_decisions() {
        let (started, active, eligible) = kani::any();
        match start(started, active, eligible) {
            Start::Running => {
                assert!(started && active);
            }
            Start::NotEligible => {
                assert!(!eligible && !(started && active));
            }
            Start::Launch { retire_first } => {
                assert!(eligible && !(started && active));
                assert_eq!(retire_first, started);
            }
        }
    }

    /// Only a `Stopped` of the current generation counts, and a restart
    /// needs the phone key on, a due retry, and presence not running.
    #[kani::proof]
    fn maintenance_decisions() {
        let (stopped_generation, generation): (u64, u64) = kani::any();
        let (enabled, started, due) = kani::any();
        let decision = maintain(stopped_generation, generation, enabled, started, due);
        assert_eq!(
            decision.stopped,
            stopped_generation != 0 && stopped_generation == generation
        );
        assert_eq!(
            decision.restart,
            enabled && due && (!started || decision.stopped)
        );
    }
}
