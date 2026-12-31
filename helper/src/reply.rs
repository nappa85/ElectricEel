//! The dashboard's status reads answered away from the car, through Home
//! Assistant (`ha.rs`) or Tesla's Fleet API (`fleet.rs`): replies in the
//! shape the car's own have over Bluetooth, so the dashboard reads them the
//! same way. What is not known is left out, so the dashboard keeps what it
//! had.
use serde_json::{json, Map, Value};

/// The dashboard's status parts (`VehicleState.js` `STATUS_PARTS`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Read {
    /// `body-controller-state`: the lock, the doors and the trunks.
    Body,
    /// `state closures`.
    Closures,
    /// `state climate`.
    Climate,
    /// `state charge`.
    Charge,
}

/// Which status read the command `command` with `args` is, if any.
pub(crate) fn read_plan(command: crate::commands::Command, args: &[String]) -> Option<Read> {
    use crate::commands::Command;
    match (
        command,
        args.first()
            .map(|a| a.trim().to_ascii_lowercase())
            .as_deref(),
    ) {
        (Command::BodyControllerState, _) => Some(Read::Body),
        (Command::State, Some("closures")) => Some(Read::Closures),
        (Command::State, Some("climate")) => Some(Read::Climate),
        (Command::State, Some("charge")) => Some(Read::Charge),
        _ => None,
    }
}

/// Puts `value` in `object` under `name` when it is known (not `None`, not
/// null).
pub(crate) fn put(object: &mut Map<String, Value>, name: &str, value: Option<Value>) {
    if let Some(value) = value.filter(|v| !v.is_null()) {
        object.insert(name.into(), value);
    }
}

/// The body controller's lock state, as the car names it.
pub(crate) fn lock_state(locked: bool) -> Value {
    json!(if locked {
        "VEHICLELOCKSTATE_LOCKED"
    } else {
        "VEHICLELOCKSTATE_UNLOCKED"
    })
}

/// A door's or trunk's state, as the body controller names it.
pub(crate) fn closure_state(open: bool) -> Value {
    json!(if open {
        "CLOSURESTATE_OPEN"
    } else {
        "CLOSURESTATE_CLOSED"
    })
}

/// `body-controller-state`'s reply: the lock, and the closures known.
pub(crate) fn body(locked: Option<bool>, closures: Map<String, Value>) -> Value {
    let mut object = Map::new();
    put(&mut object, "vehicleLockState", locked.map(lock_state));
    if !closures.is_empty() {
        object.insert("closureStatuses".into(), Value::Object(closures));
    }
    Value::Object(object)
}

/// `state closures`' fields the dashboard reads (`VehicleState.js`
/// `mergeClosuresState`), in the car's protojson names: one struct for
/// Home Assistant's and Tesla's replies, so a name is never misspelled in
/// one. `None` is left out: not known.
#[derive(Debug, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Closures {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locked: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub door_open_trunk_rear: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_open_driver_front: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_open_passenger_front: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_open_driver_rear: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_open_passenger_rear: Option<bool>,
}

impl Closures {
    /// The four windows, in the car's order (driver front, passenger front,
    /// driver rear, passenger rear).
    pub(crate) fn windows(&mut self) -> [&mut Option<bool>; 4] {
        [
            &mut self.window_open_driver_front,
            &mut self.window_open_passenger_front,
            &mut self.window_open_driver_rear,
            &mut self.window_open_passenger_rear,
        ]
    }

    pub(crate) fn reply(&self) -> Value {
        json!({ "closuresState": self })
    }
}

/// `state climate`'s fields the dashboard reads (`mergeClimateState`).
#[derive(Debug, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Climate {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inside_temp_celsius: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub driver_temp_setting: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_climate_on: Option<bool>,
}

impl Climate {
    pub(crate) fn reply(&self) -> Value {
        json!({ "climateState": self })
    }
}

/// `state charge`'s fields the dashboard reads (`mergeChargeState`).
/// `charging_state`: the car's `ChargingState` variant (`Charging`, ...),
/// sent as protojson writes a oneof of empty messages.
#[derive(Debug, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
#[expect(
    clippy::struct_field_names,
    reason = "the car's own names (`chargeLimitSoc`)"
)]
pub(crate) struct Charge {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub battery_level: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub charging_state: Option<ChargingState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub charge_port_door_open: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub charge_limit_soc: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub charge_current_request: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub charging_amps: Option<f64>,
}

/// A `ChargingState` variant (`charging_state`), written as protojson writes
/// a oneof of empty messages (`{"Charging": {}}`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ChargingState(pub &'static str);

impl serde::Serialize for ChargingState {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(1))?;
        map.serialize_entry(self.0, &serde_json::Map::new())?;
        map.end()
    }
}

impl Charge {
    pub(crate) fn reply(&self) -> Value {
        json!({ "chargeState": self })
    }
}

/// The car's `ChargingState` variant named `name`, as Tesla's Fleet API and
/// both Home Assistant integrations write it (in any case, `no_power` too).
pub(crate) fn charging_state(name: &str) -> Option<ChargingState> {
    const VARIANTS: [&str; 8] = [
        "Unknown",
        "Disconnected",
        "NoPower",
        "Starting",
        "Charging",
        "Complete",
        "Stopped",
        "Calibrating",
    ];
    let plain: String = name.chars().filter(|c| *c != '_').collect();
    VARIANTS
        .into_iter()
        .find(|variant| variant.eq_ignore_ascii_case(&plain))
        .map(ChargingState)
}

/// The reply as text, or `None` when nothing in it is known: not a
/// reading, which the dashboard would show as fresh.
pub(crate) fn reading(reply: &Value) -> Option<String> {
    let empty = |v: &Value| v.as_object().is_some_and(Map::is_empty);
    let inner = reply
        .as_object()
        .and_then(|o| (o.len() == 1).then(|| o.values().next()).flatten());
    (!empty(reply) && !inner.is_some_and(empty)).then(|| reply.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reply_with_nothing_known_is_no_reading() {
        assert_eq!(reading(&json!({})), None);
        assert_eq!(reading(&json!({ "climateState": {} })), None);
        assert_eq!(
            reading(&json!({ "climateState": { "isClimateOn": true } })).as_deref(),
            Some(r#"{"climateState":{"isClimateOn":true}}"#)
        );
        assert_eq!(body(None, Map::new()), json!({}));
        let mut object = Map::new();
        put(&mut object, "a", Some(Value::Null));
        put(&mut object, "b", None);
        assert!(object.is_empty());
    }

    /// Tesla's names and both Home Assistant integrations' (lower case,
    /// `no_power`) give the same variant; others none.
    #[test]
    fn charging_states_are_named_as_the_car_names_them() {
        assert_eq!(charging_state("NoPower"), Some(ChargingState("NoPower")));
        assert_eq!(charging_state("no_power"), Some(ChargingState("NoPower")));
        assert_eq!(charging_state("charging"), Some(ChargingState("Charging")));
        assert_eq!(
            charging_state("Calibrating"),
            Some(ChargingState("Calibrating"))
        );
        assert_eq!(charging_state("warp"), None);
        assert_eq!(
            Charge {
                charging_state: Some(ChargingState("Charging")),
                battery_level: Some(64.5),
                ..Charge::default()
            }
            .reply(),
            json!({ "chargeState": { "batteryLevel": 64.5, "chargingState": { "Charging": {} } } })
        );
    }
}
