//! Kani proofs for argument units and ranges (see `docs/verification.md`).
//! Number parsing itself (`str::parse::<f64>`) is left to the unit tests:
//! these proofs start from every `f64` it could return.
use super::{celsius, delay_nanos, unit};
use crate::tesla_ble::Value;

/// Every temperature that is accepted, in Celsius or Fahrenheit, is a finite
/// value within the car's 15-28 °C range.
#[kani::proof]
fn accepted_temperatures_are_within_car_range() {
    let value: f64 = kani::any();
    let unit: Option<char> = kani::any();
    kani::assume(value.is_finite());
    if let Ok(celsius) = celsius(value, unit) {
        assert!((15.0..=28.0).contains(&celsius));
    }
    kani::cover!(celsius(value, Some('f')).is_ok());
}

/// No `f64` makes the delay conversion panic (NaN, infinities, negative
/// zero, subnormals included), and an accepted delay is at most one hour.
#[kani::proof]
fn delay_never_panics_and_is_at_most_an_hour() {
    let seconds: f64 = kani::any();
    if let Ok(value) = delay_nanos(seconds) {
        let Value::Integer(nanos) = value else {
            panic!("delay is not an integer");
        };
        assert!(nanos <= 3_600_000_000_000);
    }
}

/// Longest argument checked.
const MAX_TEXT: usize = 5;

/// Splitting a unit suffix never panics on any UTF-8 text, keeps the number
/// part as a prefix of the trimmed text, and reports the unit in lowercase.
#[kani::proof]
#[kani::unwind(6)]
fn unit_split_never_panics() {
    let bytes: [u8; MAX_TEXT] = kani::any();
    let len: usize = kani::any();
    kani::assume(len <= MAX_TEXT);
    let Ok(text) = std::str::from_utf8(&bytes[..len]) else {
        return;
    };
    let (number, unit) = unit(text);
    assert!(text.trim().starts_with(number));
    if let Some(unit) = unit {
        assert!(unit.is_ascii_lowercase());
        assert_eq!(number.len() + 1, text.trim().len());
    } else {
        assert_eq!(number, text.trim());
    }
}
