//! Vehicle identifiers. Each type can only be made by parsing, so holding
//! one means it is valid: nothing past the parser checks it again.
use std::fmt;
use std::str::FromStr;

/// A vehicle identification number: 17 characters from `0-9` and `A-Z`
/// without `I`, `O` and `Q` (ISO 3779).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Vin([u8; 17]);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid VIN (17 characters A-Z or 0-9, no I, O or Q)")]
pub(crate) struct InvalidVin;

impl Vin {
    pub(crate) fn as_str(&self) -> &str {
        std::str::from_utf8(&self.0).expect("a VIN is ASCII")
    }
}

fn vin_char(c: u8) -> bool {
    c.is_ascii_digit() || (c.is_ascii_uppercase() && !matches!(c, b'I' | b'O' | b'Q'))
}

impl FromStr for Vin {
    type Err = InvalidVin;
    /// Exactly a VIN: no surrounding whitespace, no lowercase.
    fn from_str(text: &str) -> Result<Self, InvalidVin> {
        let bytes: [u8; 17] = text.as_bytes().try_into().map_err(|_| InvalidVin)?;
        if bytes.iter().all(|&c| vin_char(c)) {
            Ok(Self(bytes))
        } else {
            Err(InvalidVin)
        }
    }
}

impl fmt::Display for Vin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for Vin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl serde::Serialize for Vin {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// A Bluetooth device address, written as `BlueZ` does: `AA:BB:CC:DD:EE:FF`,
/// uppercase.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct BtAddress([u8; 6]);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid Bluetooth address (AA:BB:CC:DD:EE:FF, uppercase)")]
pub(crate) struct InvalidBtAddress;

const HEX: &[u8; 16] = b"0123456789ABCDEF";

fn hex_digit(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

impl BtAddress {
    /// The address as `BlueZ` writes it.
    pub(crate) fn to_text(self) -> [u8; 17] {
        let mut text = [b':'; 17];
        for (i, octet) in self.0.iter().enumerate() {
            text[3 * i] = HEX[usize::from(octet >> 4)];
            text[3 * i + 1] = HEX[usize::from(octet & 0xF)];
        }
        text
    }
}

impl FromStr for BtAddress {
    type Err = InvalidBtAddress;
    /// Exactly `BlueZ`'s format: lowercase or other separators are refused,
    /// so the saved text never changes form.
    fn from_str(text: &str) -> Result<Self, InvalidBtAddress> {
        let text: &[u8; 17] = text.as_bytes().try_into().map_err(|_| InvalidBtAddress)?;
        let mut octets = [0; 6];
        for (i, octet) in octets.iter_mut().enumerate() {
            let high = hex_digit(text[3 * i]).ok_or(InvalidBtAddress)?;
            let low = hex_digit(text[3 * i + 1]).ok_or(InvalidBtAddress)?;
            if i < 5 && text[3 * i + 2] != b':' {
                return Err(InvalidBtAddress);
            }
            *octet = high << 4 | low;
        }
        Ok(Self(octets))
    }
}

impl fmt::Display for BtAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = self.to_text();
        f.write_str(std::str::from_utf8(&text).expect("an address is ASCII"))
    }
}

impl fmt::Debug for BtAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "\"{self}\"")
    }
}

/// Longest key name, in bytes (every allowed character is one byte).
pub(crate) const MAX_KEY_NAME_LEN: usize = 64;

/// The phone key's display label (the protocol library never uses it): up
/// to `MAX_KEY_NAME_LEN` characters of `A-Z a-z 0-9`, space, `.`, `_` and
/// `-`, without surrounding spaces. It keeps control characters and
/// unbounded text out of config.json and the logs.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct KeyName(heapless::String<MAX_KEY_NAME_LEN>);

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("invalid key name")]
pub(crate) struct InvalidKeyName;

fn key_name_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b' ' | b'.' | b'_' | b'-')
}

impl KeyName {
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for KeyName {
    fn default() -> Self {
        "harbour-electric-eel".parse().expect("a valid default")
    }
}

impl FromStr for KeyName {
    type Err = InvalidKeyName;
    /// Exactly a key name: surrounding spaces are refused, not trimmed.
    fn from_str(text: &str) -> Result<Self, InvalidKeyName> {
        let bytes = text.as_bytes();
        if !bytes.iter().all(|&c| key_name_char(c))
            || bytes.first() == Some(&b' ')
            || bytes.last() == Some(&b' ')
        {
            return Err(InvalidKeyName);
        }
        heapless::String::try_from(text)
            .map(Self)
            .map_err(|_| InvalidKeyName)
    }
}

impl fmt::Display for KeyName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for KeyName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl serde::Serialize for KeyName {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// Serializes an optional identifier as its text, or `""` when absent: the
/// form config.json and the UI have always used.
#[expect(clippy::ref_option)] // serde's `serialize_with` passes `&Option<T>`.
pub(crate) fn or_empty<T: fmt::Display, S: serde::Serializer>(
    value: &Option<T>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match value {
        Some(value) => serializer.collect_str(value),
        None => serializer.serialize_str(""),
    }
}

/// Parses an optional identifier from config.json text: empty is absent,
/// and so is anything invalid (logged), so one bad field never costs the
/// rest of the config.
pub(crate) fn lenient<T: FromStr>(text: &str, field: &str) -> Option<T> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let parsed = text.parse().ok();
    if parsed.is_none() {
        eprintln!("electric-eel: config.json {field} fails validation, clearing");
    }
    parsed
}

/// Test fixture: a VIN from text known to be valid.
#[cfg(test)]
pub(crate) fn vin(text: &str) -> Vin {
    text.parse().expect("a valid test VIN")
}

/// Test fixture: an address from text known to be valid.
#[cfg(test)]
pub(crate) fn address(text: &str) -> BtAddress {
    text.parse().expect("a valid test address")
}

#[cfg(kani)]
mod proofs;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vins_parse_exactly() {
        let vin: Vin = "5YJ3E1EA0PF000000".parse().unwrap();
        assert_eq!(vin.as_str(), "5YJ3E1EA0PF000000");
        assert_eq!(vin.to_string(), "5YJ3E1EA0PF000000");
        for bad in [
            "",
            "5YJ3E1EA0PF00000",
            "5YJ3E1EA0PF0000000",
            "5yj3e1ea0pf000000",
            "5YJ3E1EA0PF00000I",
            "5YJ3E1EA0PF00000O",
            "5YJ3E1EA0PF00000Q",
            " 5YJ3E1EA0PF000000",
            "5YJ3E1EA0PF00000é",
        ] {
            assert_eq!(bad.parse::<Vin>(), Err(InvalidVin), "{bad:?}");
        }
    }

    #[test]
    fn addresses_parse_exactly_and_print_back() {
        let address: BtAddress = "C0:FF:EE:12:34:56".parse().unwrap();
        assert_eq!(address.to_string(), "C0:FF:EE:12:34:56");
        for bad in [
            "",
            "c0:ff:ee:12:34:56",
            "C0-FF-EE-12-34-56",
            "C0:FF:EE:12:34:5",
            "C0:FF:EE:12:34:567",
            "G0:FF:EE:12:34:56",
        ] {
            assert_eq!(bad.parse::<BtAddress>(), Err(InvalidBtAddress), "{bad:?}");
        }
    }

    #[test]
    fn key_names_parse_exactly() {
        for good in ["", "phone", "Pixel 7", "my phone_2.0-b", &"x".repeat(64)] {
            assert_eq!(good.parse::<KeyName>().unwrap().as_str(), good, "{good:?}");
        }
        assert_eq!(KeyName::default().as_str(), "harbour-electric-eel");
        for bad in [
            " phone",
            "phone ",
            "pho\tne",
            "phone\n",
            "phoné",
            "phone's",
            &"x".repeat(65),
        ] {
            assert_eq!(bad.parse::<KeyName>(), Err(InvalidKeyName), "{bad:?}");
        }
    }

    #[test]
    fn absent_identifiers_serialize_as_empty_text() {
        #[derive(serde::Serialize)]
        struct Fields {
            #[serde(serialize_with = "or_empty")]
            vin: Option<Vin>,
            #[serde(serialize_with = "or_empty")]
            address: Option<BtAddress>,
        }
        let fields = Fields {
            vin: None,
            address: "C0:FF:EE:12:34:56".parse().ok(),
        };
        assert_eq!(
            serde_json::to_string(&fields).unwrap(),
            r#"{"vin":"","address":"C0:FF:EE:12:34:56"}"#
        );
    }

    #[test]
    fn lenient_parsing_trims_and_drops_invalid_values() {
        assert_eq!(
            lenient::<Vin>(" 5YJ3E1EA0PF000000\n", "vin"),
            "5YJ3E1EA0PF000000".parse().ok()
        );
        assert_eq!(lenient::<Vin>("", "vin"), None);
        assert_eq!(lenient::<Vin>("not a vin", "vin"), None);
    }
}
