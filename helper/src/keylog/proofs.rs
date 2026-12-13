//! Kani proofs for the log-retention date arithmetic (see
//! `docs/verification.md`). That every accepted date maps to its exact day
//! count is checked exhaustively by a unit test instead
//! (`days_from_civil_counts_every_calendar_day`).
use super::days_from_civil;

/// No input panics or overflows, whatever year, month and day a log file
/// name holds; every accepted date lies within the representable range.
#[kani::proof]
fn days_from_civil_never_panics() {
    if let Ok(day) = days_from_civil(kani::any(), kani::any(), kani::any()) {
        // prune_old_logs subtracts two of these: it cannot overflow either.
        assert!((-800_000..=3_000_000).contains(&day));
    }
    kani::cover!(days_from_civil(kani::any(), kani::any(), kani::any()).is_ok());
}
