//! Kani proofs for config validation and migration (see
//! `docs/verification.md`). The typed fields (VIN, address, key name) are
//! proved in `ids/proofs.rs`.
use super::{normalize_notification_actions, ConfigVersion, MAX_NOTIFICATION_ACTIONS};
use crate::cover_action::CoverAction;

/// Every stored schema byte survives a load and save unchanged, and only a
/// byte above the current schema reads as newer than this build: a newer
/// config is never treated as one this build may migrate or rewrite.
#[kani::proof]
fn config_version_round_trips_and_orders() {
    let byte: u8 = kani::any();
    let version = ConfigVersion::from(byte);
    assert_eq!(u8::from(version), byte);
    assert_eq!(
        version > ConfigVersion::CURRENT,
        byte > u8::from(ConfigVersion::CURRENT)
    );
    assert_eq!(matches!(version, ConfigVersion::Unknown(_)), byte > 2);
}

/// Longest action list checked: enough to exceed the limit with repeats.
const MAX_INPUT: usize = 5;

/// `normalize_notification_actions` returns the first `MAX_NOTIFICATION_ACTIONS`
/// distinct actions in the order the user chose them, and normalizing twice
/// changes nothing.
#[kani::proof]
#[kani::unwind(6)]
fn notification_actions_keep_first_distinct_choices() {
    let input: [CoverAction; MAX_INPUT] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= MAX_INPUT);
    let input = &input[..len];
    let output = normalize_notification_actions(input);

    // Specification: walk the input, keep each action the first time it
    // appears, stop at the limit.
    let mut seen = [false; 6];
    let mut expected = [None; MAX_NOTIFICATION_ACTIONS];
    let mut count = 0;
    for action in input {
        let first = !seen[*action as usize];
        seen[*action as usize] = true;
        if first && count < MAX_NOTIFICATION_ACTIONS {
            expected[count] = Some(*action);
            count += 1;
        }
    }
    assert_eq!(output.len(), count);
    for (i, action) in output.iter().enumerate() {
        assert_eq!(Some(*action), expected[i]);
    }
    assert_eq!(normalize_notification_actions(&output), output);
    kani::cover!(output.len() == MAX_NOTIFICATION_ACTIONS && len > MAX_NOTIFICATION_ACTIONS);
}
