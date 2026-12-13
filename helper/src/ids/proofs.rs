//! Kani proofs for the vehicle identifiers (see `docs/verification.md`).
//!
//! Texts are symbolic ASCII bytes: a non-ASCII byte fails the same per-byte
//! test as any other excluded byte, and `str::from_utf8` on symbolic bytes
//! is slow for Kani. Lengths other than 17 are proved separately, because
//! both parsers reject them by byte length before reading any byte.
use super::{BtAddress, KeyName, Vin, MAX_KEY_NAME_LEN};

/// `bytes` as text, once they are known to be ASCII. Cheaper for Kani than
/// `str::from_utf8`, which would walk every symbolic byte.
fn ascii(bytes: &[u8]) -> &str {
    kani::assume(bytes.is_ascii());
    // SAFETY: ASCII is valid UTF-8.
    unsafe { std::str::from_utf8_unchecked(bytes) }
}

/// The ISO 3779 alphabet as the regex `Vin` replaced wrote it:
/// `[A-HJ-NPR-Z0-9]`.
fn iso_3779(c: u8) -> bool {
    matches!(c, b'A'..=b'H' | b'J'..=b'N' | b'P' | b'R'..=b'Z' | b'0'..=b'9')
}

/// Longest text the length proof checks.
const MAX_TEXT: usize = 18;

/// Every text that is not 17 bytes long is rejected by both parsers.
#[kani::proof]
#[kani::unwind(19)]
fn other_lengths_are_rejected() {
    let bytes: [u8; MAX_TEXT] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= MAX_TEXT && len != 17);
    let text = ascii(&bytes[..len]);
    assert!(text.parse::<Vin>().is_err());
    assert!(text.parse::<BtAddress>().is_err());
}

/// `Vin` accepts exactly 17 characters of the ISO 3779 alphabet and keeps
/// them as given. They are all ASCII, so `Vin::as_str` never panics.
#[kani::proof]
#[kani::unwind(18)]
fn vin_parses_exactly_iso_3779() {
    let bytes: [u8; 17] = kani::any();
    let text = ascii(&bytes);
    let expected = bytes.iter().all(|&c| iso_3779(c));
    match text.parse::<Vin>() {
        Ok(vin) => {
            assert!(expected);
            assert_eq!(vin.0, bytes);
            assert!(vin.0.is_ascii());
        }
        Err(_) => {
            assert!(!expected);
        }
    }
    kani::cover!(expected);
}

/// Every address prints in `BlueZ`'s form and parses back to itself, so a
/// saved address never changes, and two addresses print alike only if they
/// are the same address.
#[kani::proof]
#[kani::unwind(18)]
fn address_text_round_trips() {
    let address = BtAddress(kani::any());
    let text = address.to_text();
    assert_eq!(ascii(&text).parse::<BtAddress>(), Ok(address));
    let other = BtAddress(kani::any());
    assert_eq!(other.to_text() == text, other == address);
}

/// `BtAddress` accepts exactly six `:`-separated octets of two uppercase hex
/// digits, and prints an accepted address back as its input.
#[kani::proof]
#[kani::unwind(18)]
fn address_parses_exactly_bluez_format() {
    let bytes: [u8; 17] = kani::any();
    let text = ascii(&bytes);
    // Specification: "XY:" five times, then "XY".
    let upper_hex = |c: u8| c.is_ascii_digit() || (b'A'..=b'F').contains(&c);
    let mut expected = true;
    for (i, &c) in bytes.iter().enumerate() {
        expected &= if i % 3 == 2 { c == b':' } else { upper_hex(c) };
    }
    match text.parse::<BtAddress>() {
        Ok(address) => {
            assert!(expected);
            assert_eq!(address.to_text(), bytes);
        }
        Err(_) => {
            assert!(!expected);
        }
    }
    kani::cover!(expected);
}

/// The old key-name rule: the regex `^[A-Za-z0-9 ._-]*$` on trimmed text
/// of at most `MAX_KEY_NAME_LEN` bytes.
fn old_key_name_rule(text: &str) -> bool {
    let allowed = |c: &u8| {
        c.is_ascii_digit()
            || c.is_ascii_lowercase()
            || c.is_ascii_uppercase()
            || b" ._-".contains(c)
    };
    text.len() <= MAX_KEY_NAME_LEN
        && text.as_bytes().iter().all(allowed)
        && !text.starts_with(' ')
        && !text.ends_with(' ')
}

/// `KeyName` accepts `text` exactly when the old rule does, and an accepted
/// name reads back as its input.
fn check_key_name(text: &str) {
    let expected = old_key_name_rule(text);
    match text.parse::<KeyName>() {
        Ok(name) => {
            assert!(expected);
            assert_eq!(name.as_str(), text);
        }
        Err(_) => {
            assert!(!expected);
        }
    }
}

/// At the full length every byte position is checked, both edges included.
#[kani::proof]
#[kani::unwind(66)]
fn key_name_at_full_length() {
    let bytes: [u8; MAX_KEY_NAME_LEN] = kani::any();
    let text = ascii(&bytes);
    check_key_name(text);
    kani::cover!(old_key_name_rule(text));
}

/// Longest short text checked.
const SHORT_KEY_TEXT: usize = 4;

/// Short texts of every length, where the first and last byte are close or
/// the same: empty, one character, two, and so on.
#[kani::proof]
#[kani::unwind(6)]
fn key_name_short_texts() {
    let bytes: [u8; SHORT_KEY_TEXT] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= SHORT_KEY_TEXT);
    check_key_name(ascii(&bytes[..len]));
    kani::cover!(len == 0 && "".parse::<KeyName>().is_ok());
}

/// A text one byte over the limit is rejected, even when every character
/// is allowed.
#[kani::proof]
#[kani::unwind(67)]
fn key_name_over_limit_is_rejected() {
    let bytes: [u8; MAX_KEY_NAME_LEN + 1] = kani::any();
    assert!(ascii(&bytes).parse::<KeyName>().is_err());
}
