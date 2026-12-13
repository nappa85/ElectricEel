//! Kani proofs for config validation and migration (see
//! `docs/verification.md`). The regex-based checks (VIN, key name) are left
//! to the unit tests: a regex engine is far beyond what a model checker can
//! unroll.
use super::{
    normalize_notification_actions, valid_vehicle_address, ConfigVersion, MAX_NOTIFICATION_ACTIONS,
};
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

/// Longest address string checked: one byte past a valid address.
const MAX_ADDRESS: usize = 18;

/// `valid_vehicle_address` accepts exactly six `:`-separated octets of two
/// uppercase hex digits each (`BlueZ`'s format), for every ASCII string up to
/// `MAX_ADDRESS` bytes. (Non-ASCII bytes fail the same per-byte test as any
/// other non-hex byte; decoding symbolic UTF-8 would only slow the proof.)
#[kani::proof]
#[kani::unwind(19)]
fn vehicle_address_is_six_uppercase_hex_octets() {
    let bytes: [u8; MAX_ADDRESS] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= MAX_ADDRESS && bytes.is_ascii());
    let address = std::str::from_utf8(&bytes[..len]).unwrap();

    // Specification: 3-byte groups "XY:", the last one without the colon.
    let upper_hex = |c: u8| c.is_ascii_digit() || (b'A'..=b'F').contains(&c);
    let mut well_formed = len == 17;
    for octet in 0..6 {
        let at = octet * 3;
        well_formed &= at + 1 < len && upper_hex(bytes[at]) && upper_hex(bytes[at + 1]);
        if octet < 5 {
            well_formed &= at + 2 < len && bytes[at + 2] == b':';
        }
    }
    assert_eq!(valid_vehicle_address(address), well_formed);
    kani::cover!(valid_vehicle_address(address));
}
