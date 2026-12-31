//! Commands through Home Assistant, when the car is out of Bluetooth range:
//! the app calls the services of Home Assistant's Tesla Fleet
//! integration (`tesla_fleet`), which sends them to the car through Tesla's
//! servers.
//!
//! Which entity is which is read once, from Home Assistant's entity
//! registry: its entity IDs come from names in Home Assistant's language,
//! while the registry's unique IDs are `<VIN>-<key>` with fixed keys
//! (`vehicle_state_locked`, `charge_state_charge_limit_soc`, ...). Only the
//! WebSocket API serves the registry; services are called over REST.
//!
//! Status reads prefer the Tesla Fleet Telemetry integration's entities
//! (`tesla_telemetry`, unique IDs `<VIN>_<key>_telemetry`) when Home
//! Assistant has them: the car pushes those as they change, and they keep
//! their last value through a Home Assistant restart, where `tesla_fleet`
//! polls every 10 minutes and knows nothing until the car next wakes. They
//! are read-only: commands stay with `tesla_fleet`.
use futures_util::{SinkExt, StreamExt};
use reqwest_websocket::{Message, Upgrade};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;

use crate::reply::{put, read_plan, Read};

const PLATFORM: &str = "tesla_fleet";
const TELEMETRY_PLATFORM: &str = "tesla_telemetry";
/// Telemetry entities' keys start with it, so they never meet `tesla_fleet`'s.
pub(crate) const TELEMETRY: &str = "telemetry.";

/// How long a service call may take: see `run`.
const COMMAND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);
/// A best-effort call's (the readings around a Wake, before a trunk toggle):
/// the command goes on (or is refused) without it,
/// and the queue behind it must not wait on it.
const BEST_EFFORT_TIMEOUT: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_millis(300)
} else {
    std::time::Duration::from_secs(10)
};

/// Home Assistant refreshes the car at most once in this long (its
/// coordinator's debouncer, `REQUEST_REFRESH_DEFAULT_COOLDOWN`): a refresh
/// asked for within it is queued, run when it ends, and answered at once.
const REFRESH_COOLDOWN: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_millis(200)
} else {
    std::time::Duration::from_secs(10)
};

/// How long a refresh of the car may take once Home Assistant runs it (a
/// read of Tesla's servers).
const REFRESH_TIME: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_millis(200)
} else {
    std::time::Duration::from_secs(10)
};

/// When the app last asked Home Assistant to refresh the car
/// (`update_entity`): one asked within `REFRESH_COOLDOWN` after it is
/// queued (`read_now`).
/// On the clock that counts the phone's sleep: one before a sleep is not
/// recent after it.
static LAST_REFRESH: std::sync::Mutex<Option<crate::clock::BootInstant>> =
    std::sync::Mutex::new(None);

/// What discovery found for one car: its entities by key, and whether Home
/// Assistant reads temperatures in Celsius, as the config keeps it.
pub(crate) use crate::config::HomeAssistantCar as Entities;

#[derive(Debug, thiserror::Error)]
pub(crate) enum HaError {
    #[error("{0}")]
    Client(#[from] crate::http::ClientError),
    #[error("Home Assistant cannot be reached: {}", crate::http::cause(.0))]
    Http(#[from] reqwest::Error),
    #[error("Home Assistant cannot be reached: {}", websocket_cause(.0))]
    WebSocket(#[from] reqwest_websocket::Error),
    /// A service call sent, whose answer never came: Home Assistant may
    /// have carried it out.
    #[error("Home Assistant did not say how it went ({0}): check the car before trying again")]
    Uncertain(String),
    /// An entity the integration has but cannot reach now (it lost Tesla):
    /// Home Assistant would skip the call and still answer it done.
    #[error(
        "Home Assistant has {0} unavailable now (its integration may have lost Tesla): not sent"
    )]
    Unavailable(String),
    /// A call the integration skips, answering it done: it reads the
    /// entity in the state the call would set (the rear trunk open), maybe
    /// from a reading before.
    #[error("Home Assistant reads {entity} as {state} already, so it sends nothing")]
    Skipped { entity: String, state: String },
    /// A toggle (the rear trunk) asked for while the integration has no
    /// reading of the car now (it sleeps, or Home Assistant restarted
    /// while it slept, or the entities that would say are gone): from a
    /// position it does not know, close could open.
    #[error(
        "Home Assistant has no reading of the car now, so {0} would move it blindly: not sent. Wake the car, then try again"
    )]
    Unread(String),
    /// A toggle (the rear trunk) asked for while Tesla Fleet's reading and
    /// telemetry's differ: close could open.
    #[error(
        "Home Assistant's readings of {entity} differ (Tesla Fleet: {fleet}, telemetry: {telemetry}), so it would move it blindly: not sent"
    )]
    Disagree {
        entity: String,
        fleet: String,
        telemetry: String,
    },
    /// An entity gone since the car was found (renamed, removed).
    #[error("Home Assistant no longer has {0}: find the car again in Settings")]
    Gone(String),
    /// Something else answered for Home Assistant (a captive portal, a
    /// login proxy): never followed, a command would pass for done.
    #[error(
        "the address sent the request elsewhere ({0}): check Home Assistant's address in Settings"
    )]
    Redirected(String),
    /// A call failed after others of the same command were done (the
    /// left seat changed, the right not): said, so it is not taken for
    /// nothing done.
    #[error("{error} (done before it: {done})")]
    PartlyDone { done: String, error: Box<HaError> },
    #[error("Home Assistant refused the access token")]
    Token,
    #[error("Home Assistant stopped answering")]
    Stalled,
    #[error("Home Assistant moved this address to https: connect with {0} instead")]
    UseHttps(String),
    #[error("Home Assistant answered {status}: {message}")]
    Status { status: u16, message: String },
    #[error("unexpected answer from Home Assistant: {0}")]
    Protocol(String),
    #[error("Home Assistant has no Tesla Fleet or Tesla Fleet Telemetry entities for this car")]
    NoCar,
    #[error("Home Assistant has no reading of the car now ({0}): it reads the car when the car is awake")]
    NoReading(String),
    #[error("not available through Home Assistant")]
    Unsupported,
    #[error("Home Assistant has no entity for this ({0}): find the car again in Settings")]
    Missing(String),
    #[error("invalid argument: {0}")]
    Argument(String),
}

/// What went wrong with the WebSocket, in words: its own message ("websocket
/// upgrade failed") names no cause, which is in its sources (often a
/// reverse proxy's answer); a request's, as `http::cause` says it.
fn websocket_cause(error: &reqwest_websocket::Error) -> String {
    let mut cause: &dyn std::error::Error = error;
    let mut said = error.to_string();
    while let Some(source) = cause.source() {
        cause = source;
        if let Some(request) = cause.downcast_ref::<reqwest::Error>() {
            return format!("{said}: {}", crate::http::cause(request));
        }
        said = format!("{said}: {cause}");
    }
    said
}

impl From<crate::http::BodyError> for HaError {
    fn from(error: crate::http::BodyError) -> Self {
        error.into_error(Self::Protocol)
    }
}

/// One service call: the entity's key, its service, and the call's data
/// (besides the entity).
#[derive(Debug, PartialEq)]
pub(crate) struct Call {
    key: &'static str,
    service: &'static str,
    data: Value,
    /// The entity's type, when not the service's own (`homeassistant.*`).
    entity: Option<&'static str>,
    /// Done, or not: the command's own calls have succeeded already.
    best_effort: bool,
    /// The entity's state in which the integration skips the call and
    /// still answers it done: the rear trunk's open when it reads open,
    /// its close when closed (its command is a toggle).
    skipped_in: Option<&'static str>,
    /// Refused unless the integration reads the car now (`read_now`): the
    /// rear trunk's calls, toggles from a position it would not know.
    needs_read: bool,
}

impl Call {
    fn new(key: &'static str, service: &'static str) -> Self {
        Self {
            key,
            service,
            data: json!({}),
            entity: None,
            best_effort: false,
            skipped_in: None,
            needs_read: false,
        }
    }

    /// Has the integration read the car now (its entities all share one
    /// reading, so updating one updates them all).
    fn refresh() -> Self {
        Self {
            entity: Some("lock"),
            best_effort: true,
            ..Self::new("vehicle_state_locked", "homeassistant.update_entity")
        }
    }

    /// Skipped by the integration in `state` (`skipped_in`).
    fn skipped_in(mut self, state: &'static str) -> Self {
        self.skipped_in = Some(state);
        self
    }

    /// Refused unless the integration reads the car now (`read_now`).
    fn needs_read(mut self) -> Self {
        self.needs_read = true;
        self
    }

    fn with(mut self, data: Value) -> Self {
        self.data = data;
        self
    }

    /// The service's domain, and its entity's key in `Entities::entities`:
    /// the domain is the entity's type, but for Home Assistant's own
    /// services.
    fn entity_key(&self) -> String {
        let (domain, _) = self.service.split_once('.').unwrap_or(("", self.service));
        format!("{}.{}", self.entity.unwrap_or(domain), self.key)
    }
}

/// The service calls one of the app's commands (`CommandCatalog.js` ids and
/// arguments) takes, or `Unsupported` for what Home Assistant cannot do
/// (keys, schedules, state queries, ...). `celsius`: Home Assistant's unit.
#[expect(clippy::too_many_lines, reason = "one arm per command: a table")]
pub(crate) fn plan(
    cmd: crate::commands::Command,
    args: &[String],
    celsius: bool,
) -> Result<Vec<Call>, HaError> {
    use crate::commands::Command;
    use crate::tesla_ble::{Operation, Value as Arg};
    let one = |call: Call| Ok(vec![call]);
    // The arguments as the Bluetooth path reads them (one parser: a
    // temperature in °F, "true" for on, ... mean the same either way).
    let values = || -> Result<Vec<Arg>, HaError> {
        match crate::protocol_commands::parse(cmd, args).map_err(HaError::Argument)? {
            Operation::Command { values, .. } => Ok(values),
            _ => Err(HaError::Unsupported),
        }
    };
    let integer = |values: &[Arg], i: usize| match values.get(i) {
        Some(Arg::Integer(n)) => Ok(*n),
        _ => Err(HaError::Argument("expected a number".into())),
    };
    let number = |values: &[Arg], i: usize| match values.get(i) {
        Some(Arg::Number(n)) => Ok(*n),
        _ => Err(HaError::Argument("expected a number".into())),
    };
    let switch = |on: bool| {
        if on {
            "switch.turn_on"
        } else {
            "switch.turn_off"
        }
    };
    match cmd {
        Command::Lock => one(Call::new("vehicle_state_locked", "lock.lock")),
        Command::Unlock => one(Call::new("vehicle_state_locked", "lock.unlock")),
        Command::Honk => one(Call::new("honk", "button.press")),
        Command::FlashLights => one(Call::new("flash_lights", "button.press")),
        // Read it first: the integration skips the wake when its reading,
        // maybe minutes old, says online, and answers it done. Then read it
        // again: it reads a woken car only at its next poll, up to 10
        // minutes later, and the dashboard reads its cache.
        Command::Wake => Ok(vec![
            Call::refresh(),
            Call::new("wake", "button.press"),
            Call::refresh(),
        ]),
        Command::Drive => one(Call::new("enable_keyless_driving", "button.press")),
        Command::ClimateOn => one(Call::new("driver_temp", "climate.turn_on")),
        Command::ClimateOff => one(Call::new("driver_temp", "climate.turn_off")),
        Command::ClimateSetTemp => {
            let c = number(&values()?, 0)?;
            let temperature = if celsius { c } else { c * 9.0 / 5.0 + 32.0 };
            one(Call::new("driver_temp", "climate.set_temperature")
                .with(json!({ "temperature": temperature })))
        }
        // The switch's unique ID is not its key (`charge_state_charging_state`,
        // the sensor's): tesla_fleet's switch.py gives it its own.
        Command::ChargingStart => one(Call::new(
            "charge_state_user_charge_enable_request",
            "switch.turn_on",
        )),
        Command::ChargingStop => one(Call::new(
            "charge_state_user_charge_enable_request",
            "switch.turn_off",
        )),
        Command::ChargePortOpen => one(Call::new(
            "charge_state_charge_port_door_open",
            "cover.open_cover",
        )),
        Command::ChargePortClose => one(Call::new(
            "charge_state_charge_port_door_open",
            "cover.close_cover",
        )),
        Command::ChargingSetLimit => one(Call::new(
            "charge_state_charge_limit_soc",
            "number.set_value",
        )
        .with(json!({ "value": integer(&values()?, 0)? }))),
        Command::ChargingSetAmps => one(Call::new(
            "charge_state_charge_current_request",
            "number.set_value",
        )
        .with(json!({ "value": integer(&values()?, 0)? }))),
        Command::TrunkOpen => one(Call::new("vehicle_state_rt", "cover.open_cover")
            .skipped_in("open")
            .needs_read()),
        Command::TrunkClose => one(Call::new("vehicle_state_rt", "cover.close_cover")
            .skipped_in("closed")
            .needs_read()),
        Command::FrunkOpen => one(Call::new("vehicle_state_ft", "cover.open_cover")),
        Command::WindowsVent => one(Call::new("windows", "cover.open_cover")),
        Command::WindowsClose => one(Call::new("windows", "cover.close_cover")),
        Command::SentryMode => one(Call::new(
            "vehicle_state_sentry_mode",
            switch(integer(&values()?, 0)? != 0),
        )),
        Command::SteeringWheelHeater => {
            let on = integer(&values()?, 0)? != 0;
            one(Call::new(
                "climate_state_steering_wheel_heat_level",
                "select.select_option",
            )
            .with(json!({ "option": if on { "high" } else { "off" } })))
        }
        Command::SeatHeater => {
            let values = values()?;
            // protocol_commands.rs Seat and HeaterLevel.
            let key = match integer(&values, 0)? {
                1 => "climate_state_seat_heater_left",
                2 => "climate_state_seat_heater_right",
                3 => "climate_state_seat_heater_rear_left",
                5 => "climate_state_seat_heater_rear_center",
                6 => "climate_state_seat_heater_rear_right",
                8 => "climate_state_seat_heater_third_row_left",
                9 => "climate_state_seat_heater_third_row_right",
                _ => return Err(HaError::Argument("unknown seat".into())),
            };
            let level = ["off", "low", "medium", "high"]
                .get(usize::try_from(integer(&values, 1)?).unwrap_or(usize::MAX))
                .ok_or_else(|| HaError::Argument("unknown heat level".into()))?;
            one(Call::new(key, "select.select_option").with(json!({ "option": level })))
        }
        Command::AutoSeatAndClimate => {
            // protocol_commands.rs FrontSeats: 1 left, 2 right.
            let values = values()?;
            let (seats, service) = (integer(&values, 0)?, switch(integer(&values, 1)? != 0));
            let mut calls = Vec::new();
            if seats & 1 != 0 {
                calls.push(Call::new("climate_state_auto_seat_climate_left", service));
            }
            if seats & 2 != 0 {
                calls.push(Call::new("climate_state_auto_seat_climate_right", service));
            }
            Ok(calls)
        }
        Command::MediaTogglePlayback => one(Call::new("media", "media_player.media_play_pause")),
        Command::MediaNextTrack => one(Call::new("media", "media_player.media_next_track")),
        Command::MediaPreviousTrack => one(Call::new("media", "media_player.media_previous_track")),
        // Volume Up and Down are not sent: Home Assistant steps the volume
        // from the level it read last, never read again for it (unknown or
        // at the end, it does nothing and answers done; stale, it sets
        // another volume). Set Volume sets one.
        Command::MediaSetVolume => {
            let volume = number(&values()?, 0)?;
            one(Call::new("media", "media_player.volume_set")
                .with(json!({ "volume_level": volume_level(volume) })))
        }
        _ => Err(HaError::Unsupported),
    }
}

/// The level for the car's volume `volume` (0 to 10). `tesla_fleet` sends
/// `level × max`, the car's maximum (10.333 as cars say it): truncated
/// with `int()` up to 2026.12, as a float in the rc branch after it. Just
/// over `volume / max` lands on the volume both ways (`volume / 11` would
/// make 1 mute and 5 four); 0 is exactly 0, so it mutes.
fn volume_level(volume: f64) -> f64 {
    const SAID: f64 = 10.333_333;
    let volume = volume.round().clamp(0.0, 10.0);
    if volume == 0.0 {
        0.0
    } else {
        (volume + 0.001) / SAID
    }
}

/// Whether `command` can go through this car's entities: each of its
/// service calls has its entity (a bad argument is the command's error to
/// tell), or it is one of the dashboard's status reads and some entity can
/// answer it. Else it goes another way: Bluetooth, or Tesla's servers.
pub(crate) fn supports(
    by_key: &BTreeMap<String, String>,
    celsius: bool,
    command: crate::commands::Command,
    args: &[String],
) -> bool {
    if read_plan(command, args).is_some() {
        return !by_key.is_empty();
    }
    match plan(command, args, celsius) {
        Ok(calls) => calls
            .iter()
            .filter(|call| !call.best_effort)
            .all(|call| by_key.contains_key(&call.entity_key())),
        Err(HaError::Unsupported) => false,
        Err(_) => controls(by_key) > 0,
    }
}

/// Why the entities a reply would use had no reading: those Home Assistant
/// knows but not now (`unavailable`, `unknown`), and those it no longer has
/// (renamed, removed: not a sleeping car's).
#[derive(Default)]
struct Missing {
    /// By key: what Home Assistant says of the entity.
    unknown: Vec<(String, String)>,
    /// By key: the entity it no longer has.
    gone: Vec<(String, String)>,
}

impl Missing {
    /// Why a reply that used the entities `keys` came out empty.
    fn error(&self, keys: &[String]) -> HaError {
        let of = |found: &[(String, String)]| -> Vec<String> {
            found
                .iter()
                .filter(|(key, _)| keys.contains(key))
                .map(|(_, text)| text.clone())
                .collect()
        };
        // Renamed or removed: finding the car again mends it, waking does
        // not.
        let gone = of(&self.gone);
        if !gone.is_empty() {
            return HaError::Gone(gone.join(", "));
        }
        let unknown = of(&self.unknown);
        HaError::NoReading(if unknown.is_empty() {
            "no entities for it".into()
        } else {
            unknown.join(", ")
        })
    }
}

/// An entity's state and attributes, or `None` when Home Assistant does not
/// know it now (no such entity, `unavailable`, `unknown`); those are noted
/// in `missing`, to say why a reply is empty.
async fn state(
    at: &Server<'_>,
    entities: &Entities,
    key: &str,
    missing: &std::sync::Mutex<Missing>,
) -> Result<Option<Value>, HaError> {
    let Some(entity_id) = entities.entities.get(key) else {
        return Ok(None);
    };
    let Some(value) = get_state(at, entity_id).await? else {
        crate::sync::lock(missing)
            .gone
            .push((key.to_string(), entity_id.clone()));
        return Ok(None);
    };
    Ok(match value["state"].as_str() {
        None | Some("unavailable" | "unknown") => {
            crate::sync::lock(missing).unknown.push((
                key.to_string(),
                format!(
                    "{entity_id} is {}",
                    value["state"].as_str().unwrap_or("missing")
                ),
            ));
            None
        }
        Some(_) => Some(value),
    })
}

/// Whether a lock entity is locked: in between (`locking`, `unlocking`) or
/// `jammed`, unknown, not the opposite.
fn lock_locked(value: Option<&Value>) -> Option<bool> {
    match value.and_then(|v| v["state"].as_str())? {
        "locked" => Some(true),
        "unlocked" | "open" | "opening" => Some(false),
        _ => None,
    }
}

/// Tesla Fleet's lock entity: `unknown` while the integration has no data
/// of the car (`Readings::fleet_unread`).
const FLEET_LOCK: &str = "lock.vehicle_state_locked";

/// Tesla Fleet's binary sensor of the car's state: `on` when the car was
/// online at the integration's last reading; asleep, the integration keeps
/// its readings from before. Not proof of a fresh reading: rate-limited
/// (429), it keeps its last data, state included.
const FLEET_ONLINE: &str = "binary_sensor.state";
/// Telemetry's rear trunk (on is open), when it has one.
const TELEMETRY_TRUNK: &str = "telemetry.binary_sensor.door_trunk";

/// Whether the lock entity's state says the integration has not read the
/// car: `unknown` (no data) or `unavailable`.
fn lock_unread(value: Option<&Value>) -> bool {
    matches!(
        value.and_then(|v| v["state"].as_str()),
        Some("unknown" | "unavailable")
    )
}

/// Whether a cover is open, as the car's own closure states read
/// (VehicleState.js `closureIsOpen`): opening is open, closing is closed.
fn cover_open(value: Option<&Value>) -> Option<bool> {
    cover_state_open(value.and_then(|v| v["state"].as_str())?)
}

/// A cover's state (`open`, `closing`, ...) as open or closed, else
/// unknown.
fn cover_state_open(state: &str) -> Option<bool> {
    match state {
        "open" | "opening" => Some(true),
        "closed" | "closing" => Some(false),
        _ => None,
    }
}

/// A binary sensor's `on` or `off`, else unknown.
fn binary_on(value: Option<&Value>) -> Option<bool> {
    match value.and_then(|v| v["state"].as_str())? {
        "on" => Some(true),
        "off" => Some(false),
        _ => None,
    }
}

/// A reading from telemetry's entity, read with `read_telemetry`, else
/// from Tesla Fleet's, read with `read_fleet`. Telemetry is set up to have
/// the car push its changes instead of Tesla Fleet's polling (often turned
/// off with it): where it knows a value, it is the one. Its entities are
/// only those enabled when the car was found (`car_entities`); one
/// disabled since has no state, unknown here, and Tesla Fleet's is read.
fn telemetry_first<T>(
    telemetry: Option<&Value>,
    read_telemetry: impl Fn(Option<&Value>) -> Option<T>,
    fleet: Option<&Value>,
    read_fleet: impl Fn(Option<&Value>) -> Option<T>,
) -> Option<T> {
    read_telemetry(telemetry).or_else(|| read_fleet(fleet))
}

fn state_is(value: Option<&Value>, expected: &str) -> Option<bool> {
    value
        .and_then(|v| v["state"].as_str())
        .map(|s| s == expected)
}

fn state_number(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(|v| v["state"].as_str())
        .and_then(|s| s.parse().ok())
        .filter(|n: &f64| n.is_finite())
}

/// A temperature sensor's reading in Celsius: in its own unit
/// (`unit_of_measurement`, which the user may set per sensor), else Home
/// Assistant's (`celsius`).
fn sensor_celsius(value: f64, sensor: Option<&Value>, celsius: bool) -> f64 {
    match sensor.and_then(|s| s["attributes"]["unit_of_measurement"].as_str()) {
        Some("°F") => to_celsius(value, false),
        Some("°C") => value,
        // Home Assistant's third temperature unit.
        Some("K") => value - 273.15,
        _ => to_celsius(value, celsius),
    }
}

/// Home Assistant's temperature in Celsius, as the car's replies give it.
fn to_celsius(value: f64, celsius: bool) -> f64 {
    if celsius {
        value
    } else {
        (value - 32.0) * 5.0 / 9.0
    }
}

/// Builds one status reply from entity states read ahead (`read`): no
/// request of its own.
struct Reader<'a> {
    entities: &'a Entities,
    /// The states read, by key: `None` when Home Assistant does not know
    /// one now.
    states: BTreeMap<String, Option<Value>>,
    /// A dry run: every state unknown, and the keys asked for noted.
    /// Unknown, a reader asks for its fallbacks too: what it notes is every
    /// entity it could use, read ahead at once.
    asked: Option<std::cell::RefCell<Vec<String>>>,
}

impl Reader<'_> {
    fn get(&self, key: &str) -> Option<Value> {
        if let Some(asked) = &self.asked {
            asked.borrow_mut().push(key.to_string());
            return None;
        }
        // The dry run notes every entity a reply may use.
        debug_assert!(
            !self.entities.entities.contains_key(key) || self.states.contains_key(key),
            "{key} was not read ahead"
        );
        self.states.get(key).cloned().flatten()
    }

    /// A telemetry binary sensor: `on` or `off`, else unknown.
    fn telemetry_on(&self, key: &str) -> Option<bool> {
        binary_on(
            self.get(&format!("{TELEMETRY}binary_sensor.{key}"))
                .as_ref(),
        )
    }

    /// Telemetry's entity `telemetry` (its key after `TELEMETRY`), else
    /// the Tesla Fleet entity `fleet` (`telemetry_first`), each read its
    /// own way.
    fn reading<T>(
        &self,
        telemetry: &str,
        read_telemetry: impl Fn(Option<&Value>) -> Option<T>,
        fleet: &str,
        read_fleet: impl Fn(Option<&Value>) -> Option<T>,
    ) -> Option<T> {
        telemetry_first(
            self.get(&format!("{TELEMETRY}{telemetry}")).as_ref(),
            read_telemetry,
            self.get(fleet).as_ref(),
            read_fleet,
        )
    }

    /// The telemetry sensor `key`, else the Tesla Fleet entity `fleet`.
    fn number_of(&self, key: &str, fleet: &str) -> Option<f64> {
        self.reading(&format!("sensor.{key}"), state_number, fleet, state_number)
    }

    fn locked(&self) -> Option<bool> {
        // Telemetry's lock is a binary sensor of the lock class: on is
        // unlocked.
        self.reading(
            "binary_sensor.lock",
            |value| binary_on(value).map(|unlocked| !unlocked),
            FLEET_LOCK,
            lock_locked,
        )
    }

    /// Whether a closure is open: telemetry's binary sensor `key` (on is
    /// open), else the Tesla Fleet cover `fleet`.
    fn open(&self, key: &str, fleet: &str) -> Option<bool> {
        self.reading(&format!("binary_sensor.{key}"), binary_on, fleet, |value| {
            self.fleet_cover(value)
        })
    }

    /// A Tesla Fleet cover's reading, if the integration has read the car:
    /// a cover without data reads open (`tesla_fleet` 2026.12.4 computes
    /// `is_closed` as the value being closed, and no value is not), so a
    /// shut trunk would show open, and its Close, a toggle, open it.
    fn fleet_cover(&self, value: Option<&Value>) -> Option<bool> {
        if self.fleet_unread() {
            return None;
        }
        cover_open(value)
    }

    /// Whether the integration has no data of the car (after Home Assistant
    /// restarted while it slept): its lock, from the same reading, is
    /// `unknown` then (read as no reading, `state`). No lock entity:
    /// nothing to tell by.
    fn fleet_unread(&self) -> bool {
        let reading = self.get(FLEET_LOCK);
        self.entities.entities.contains_key(FLEET_LOCK) && reading.is_none()
    }

    fn body(&self) -> Value {
        let mut closures = serde_json::Map::new();
        // The doors only telemetry has: no Tesla Fleet entity ("").
        for (key, fleet, name) in [
            ("door_trunk", "cover.vehicle_state_rt", "rearTrunk"),
            ("door_frunk", "cover.vehicle_state_ft", "frontTrunk"),
            ("door_front_driver", "", "frontDriverDoor"),
            ("door_front_passenger", "", "frontPassengerDoor"),
            ("door_rear_driver", "", "rearDriverDoor"),
            ("door_rear_passenger", "", "rearPassengerDoor"),
        ] {
            let open = self.open(key, fleet);
            put(&mut closures, name, open.map(crate::reply::closure_state));
        }
        crate::reply::body(self.locked(), closures)
    }

    fn reply(&self, what: Read) -> Value {
        match what {
            Read::Body => self.body(),
            Read::Closures => self.closures(),
            Read::Climate => self.climate(),
            Read::Charge => self.charge(),
        }
    }

    fn closures(&self) -> Value {
        // A missing lock reading is left out: the dashboard keeps the one
        // it had (VehicleState.js), and the windows known still count. A
        // reply with nothing at all is no reading (`reply::reading`).
        let mut closures = crate::reply::Closures {
            locked: self.locked(),
            door_open_trunk_rear: self.open("door_trunk", "cover.vehicle_state_rt"),
            ..Default::default()
        };
        // Telemetry has each window; Tesla Fleet's windows cover is open
        // when one is. The cover fills in what telemetry does not know,
        // unless a window is known open already: closed, every window is;
        // open, one telemetry does not know is (the dashboard needs only
        // whether one is).
        let cover = self.fleet_cover(self.get("cover.windows").as_ref());
        let mut windows = closures.windows();
        for (window, key) in windows.iter_mut().zip([
            "window_front_driver",
            "window_front_passenger",
            "window_rear_driver",
            "window_rear_passenger",
        ]) {
            **window = self.telemetry_on(key);
        }
        let one_open = windows.iter().any(|open| **open == Some(true));
        if let (Some(open), false) = (cover, one_open) {
            let mut unknown = windows.iter_mut().filter(|window| window.is_none());
            if open {
                if let Some(first) = unknown.next() {
                    **first = Some(true);
                }
            } else {
                for window in unknown {
                    **window = Some(false);
                }
            }
        }
        closures.reply()
    }

    fn climate(&self) -> Value {
        let celsius = self.entities.celsius;
        // A sensor in its own unit (one the user chose for it), else Home
        // Assistant's.
        let in_celsius =
            |value: Option<&Value>| state_number(value).map(|t| sensor_celsius(t, value, celsius));
        // Telemetry has no climate setting nor its state.
        let climate = self.get("climate.driver_temp");
        crate::reply::Climate {
            inside_temp_celsius: telemetry_first(
                self.get(&format!("{TELEMETRY}sensor.inside_temperature"))
                    .as_ref(),
                in_celsius,
                self.get("sensor.climate_state_inside_temp").as_ref(),
                in_celsius,
            ),
            driver_temp_setting: climate
                .as_ref()
                .and_then(|c| c["attributes"]["temperature"].as_f64())
                .map(|t| to_celsius(t, celsius)),
            is_climate_on: state_is(climate.as_ref(), "off").map(|off| !off),
        }
        .reply()
    }

    fn charge(&self) -> Value {
        // Both integrations name the car's ChargingState variants alike;
        // telemetry's first (`telemetry_first`), as the other readings.
        let variant = |value: Option<&Value>| {
            value
                .and_then(|c| c["state"].as_str())
                .and_then(crate::reply::charging_state)
        };
        crate::reply::Charge {
            battery_level: self.number_of("battery_level", "sensor.charge_state_battery_level"),
            charging_state: telemetry_first(
                self.get(&format!("{TELEMETRY}sensor.charging_state"))
                    .as_ref(),
                variant,
                self.get("sensor.charge_state_charging_state").as_ref(),
                variant,
            ),
            charge_port_door_open: self.open(
                "charge_port_door_open",
                "cover.charge_state_charge_port_door_open",
            ),
            charge_limit_soc: self
                .number_of("charge_limit_soc", "number.charge_state_charge_limit_soc"),
            charge_current_request: state_number(
                self.get("number.charge_state_charge_current_request")
                    .as_ref(),
            ),
            // Telemetry's is the current flowing, which the dashboard shows
            // when there is no setting (off in telemetry's options by
            // default).
            charging_amps: state_number(
                self.get(&format!("{TELEMETRY}sensor.charge_amps")).as_ref(),
            ),
        }
        .reply()
    }
}

/// Answers a status read from Home Assistant: the JSON the car's own reply
/// would have.
pub(crate) async fn read(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    entities: &Entities,
    what: Read,
) -> Result<String, HaError> {
    read_all(client, base, token, entities, &[what])
        .await?
        .remove(0)
}

/// Answers the status reads `parts` from Home Assistant, the entities of
/// all of them read at once: each one's reply, or why it is empty. Home
/// Assistant not answering fails them all.
pub(crate) async fn read_all(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    entities: &Entities,
    parts: &[Read],
) -> Result<Vec<Result<String, HaError>>, HaError> {
    // Which entities each reply may use: a dry run notes them, and they are
    // read at once, not one request after another.
    let keys: Vec<Vec<String>> = parts
        .iter()
        .map(|&what| {
            let probe = Reader {
                entities,
                states: BTreeMap::new(),
                asked: Some(std::cell::RefCell::new(Vec::new())),
            };
            let _ = probe.reply(what);
            probe
                .asked
                .map_or_else(Vec::new, std::cell::RefCell::into_inner)
        })
        .collect();
    let mut all: Vec<String> = keys.iter().flatten().cloned().collect();
    all.sort();
    all.dedup();
    let missing = std::sync::Mutex::new(Missing::default());
    let at = Server {
        client,
        base,
        token,
    };
    let states = read_ahead(&at, entities, &all, &missing).await?;
    let missing = missing
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let reader = Reader {
        entities,
        states,
        asked: None,
    };
    Ok(parts
        .iter()
        .zip(&keys)
        .map(|(&what, keys)| {
            crate::reply::reading(&reader.reply(what)).ok_or_else(|| missing.error(keys))
        })
        .collect())
}

/// The states of `keys` (those the car has), read at once rather than one
/// request after another: a reply takes up to ten.
async fn read_ahead(
    at: &Server<'_>,
    entities: &Entities,
    keys: &[String],
    missing: &std::sync::Mutex<Missing>,
) -> Result<BTreeMap<String, Option<Value>>, HaError> {
    use futures_util::{StreamExt, TryStreamExt};
    // A few at a time, the first alone: a token Home Assistant refuses
    // (revoked) fails once, not once per entity, which its IP ban (if on)
    // would count as as many failed logins.
    const AT_ONCE: usize = 6;
    let keys: Vec<&String> = keys
        .iter()
        .filter(|key| entities.entities.contains_key(*key))
        .collect();
    let Some((first, rest)) = keys.split_first() else {
        return Ok(BTreeMap::new());
    };
    let first_state = state(at, entities, first, missing).await?;
    let reads: Vec<_> = rest
        .iter()
        .map(|&key| async move {
            let read = state(at, entities, key, missing).await;
            read.map(|value| (key.clone(), value))
        })
        .collect();
    // The first failure, whichever read it is, ends the reading: the reads
    // still under way are dropped, not waited for (each may wait on a
    // stalled Home Assistant).
    let mut states: BTreeMap<String, Option<Value>> = futures_util::stream::iter(reads)
        .buffer_unordered(AT_ONCE)
        .try_collect()
        .await?;
    states.insert((*first).clone(), first_state);
    Ok(states)
}

/// The Home Assistant a request goes to: its client, its address
/// (`endpoint`), its access token.
struct Server<'a> {
    client: &'a reqwest::Client,
    base: &'a str,
    token: &'a str,
}

fn status_error(status: reqwest::StatusCode, body: &str) -> HaError {
    if status == reqwest::StatusCode::UNAUTHORIZED {
        return HaError::Token;
    }
    let message = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("message").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| crate::http::excerpt(body));
    HaError::Status {
        status: status.as_u16(),
        message,
    }
}

/// `base`: Home Assistant's address (`https://ha.example.com:8123`).
fn endpoint(base: &str, path: &str) -> String {
    format!("{}{path}", base.trim().trim_end_matches('/'))
}

/// Runs `command` through Home Assistant: each of its service calls, in
/// order, stopping at the first that fails.
pub(crate) async fn run(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    entities: &Entities,
    command: crate::commands::Command,
    args: &[String],
) -> Result<(), HaError> {
    let at = Server {
        client,
        base,
        token,
    };
    let mut done = Vec::new();
    for call in plan(command, args, entities.celsius)? {
        let best_effort = call.best_effort;
        let entity = entities.entities.get(&call.entity_key()).cloned();
        match call_service(&at, entities, call).await {
            // A reading (a Wake's refresh) changes nothing in the car: not
            // said done before a failure.
            Ok(()) if best_effort => {}
            Ok(()) => done.extend(entity),
            Err(error) if best_effort => {
                crate::keylog::log("ha", &format!("{command}: the car not read: {error}"));
            }
            Err(error) if done.is_empty() => return Err(error),
            Err(error) => {
                return Err(HaError::PartlyDone {
                    done: done.join(", "),
                    error: Box::new(error),
                })
            }
        }
    }
    Ok(())
}

/// One service call, answered once Home Assistant is done with it. Its
/// entity is checked first (unless a best-effort call): Home Assistant
/// skips an entity gone or unavailable and still answers 200. The answer
/// must be the list of states changed (empty is fine: a button's, an
/// unchanged state's); anything else did not come from Home Assistant.
async fn call_service(at: &Server<'_>, entities: &Entities, call: Call) -> Result<(), HaError> {
    let (domain, service) = call.service.split_once('.').unwrap_or(("", call.service));
    let entity_id = entities
        .entities
        .get(&call.entity_key())
        .ok_or_else(|| HaError::Missing(call.key.into()))?;
    if call.needs_read {
        read_now(at, entities, entity_id).await?;
    }
    if !call.best_effort {
        let state = reachable(at, entity_id).await?;
        if call.needs_read {
            // A toggle from a position not known (`unknown`): Close could
            // open.
            if cover_state_open(&state).is_none() {
                return Err(HaError::Unread(entity_id.clone()));
            }
            agrees_with_telemetry(at, entities, entity_id, &state).await?;
        }
        if call.skipped_in == Some(state.as_str()) {
            return Err(HaError::Skipped {
                entity: entity_id.clone(),
                state,
            });
        }
    }
    let mut data = call.data;
    data["entity_id"] = json!(entity_id);
    // Home Assistant answers once the service is done, and the integration
    // first wakes a sleeping car (up to 30 s, and its calls to Tesla).
    let timeout = if call.best_effort {
        BEST_EFFORT_TIMEOUT
    } else {
        COMMAND_TIMEOUT
    };
    post_service(at, domain, service, &data, timeout).await
}

/// Before a toggle on `entity_id` (the rear trunk): has the integration
/// read the car again, and fails unless it read it online (so its
/// readings are the car's now, not from before it slept) with the lock
/// known. The integration skips the toggle by the position it reads:
/// one from before, and close would open a closed trunk.
async fn read_now(at: &Server<'_>, entities: &Entities, entity_id: &str) -> Result<(), HaError> {
    let unread = || HaError::Unread(entity_id.to_string());
    // Without the entities that say, nothing is sent either; finding the
    // car again says so, waking it would not help.
    let lock = entities
        .entities
        .get(FLEET_LOCK)
        .ok_or_else(|| HaError::Missing(FLEET_LOCK.into()))?;
    let online = entities
        .entities
        .get(FLEET_ONLINE)
        .ok_or_else(|| HaError::Missing(FLEET_ONLINE.into()))?;
    // A refresh asked for just before (a Wake's): this one is queued by
    // Home Assistant, run when its cooldown ends, and answered at once.
    let queued =
        crate::sync::lock(&LAST_REFRESH).is_some_and(|last| last.elapsed() < REFRESH_COOLDOWN);
    // Updating one entity updates them all: they share one reading.
    post_service(
        at,
        "homeassistant",
        "update_entity",
        &json!({ "entity_id": lock }),
        BEST_EFFORT_TIMEOUT,
    )
    .await
    .map_err(|error| {
        crate::keylog::log("ha", &format!("the car not read: {error}"));
        match error {
            // Home Assistant answered, but could not read the car (its
            // own failure, or no answer in time): not read.
            HaError::Status { .. } | HaError::Uncertain(_) => unread(),
            // Home Assistant itself refusing or out of reach (a token,
            // the network, a redirect): said as it is; waking the car
            // would not help.
            other => other,
        }
    })?;
    // Queued, the reading is waited for, up to when it runs and reads the
    // car; else what was read stands.
    let deadline = std::time::Instant::now() + REFRESH_COOLDOWN + REFRESH_TIME;
    loop {
        if read_online(at, lock, online).await? {
            return Ok(());
        }
        if !queued || std::time::Instant::now() >= deadline {
            return Err(unread());
        }
        tokio::time::sleep(REFRESH_COOLDOWN / 10).await;
    }
}

/// Whether Home Assistant read the car online, its lock known. Gone (404:
/// renamed, disabled) is an error: Home Assistant answers 200 to an update
/// of an entity it no longer has.
async fn read_online(at: &Server<'_>, lock: &str, online: &str) -> Result<bool, HaError> {
    let lock_state = get_state(at, lock)
        .await?
        .ok_or_else(|| HaError::Gone(lock.to_string()))?;
    if lock_unread(Some(&lock_state)) {
        return Ok(false);
    }
    let state = get_state(at, online)
        .await?
        .ok_or_else(|| HaError::Gone(online.to_string()))?;
    Ok(state["state"].as_str() == Some("on"))
}

/// Fails if telemetry reads the rear trunk otherwise than Tesla Fleet's
/// `entity_id` (`fleet_state`); telemetry not read, or not set up, is no
/// disagreement.
async fn agrees_with_telemetry(
    at: &Server<'_>,
    entities: &Entities,
    entity_id: &str,
    fleet_state: &str,
) -> Result<(), HaError> {
    let Some(telemetry) = entities.entities.get(TELEMETRY_TRUNK) else {
        return Ok(());
    };
    let reading = get_state(at, telemetry).await?;
    let (Some(open), Some(fleet_open)) =
        (binary_on(reading.as_ref()), cover_state_open(fleet_state))
    else {
        return Ok(());
    };
    if open == fleet_open {
        return Ok(());
    }
    Err(HaError::Disagree {
        entity: entity_id.to_string(),
        fleet: fleet_state.to_string(),
        telemetry: if open { "open" } else { "closed" }.to_string(),
    })
}

/// Calls `domain.service` with `data`, answered once Home Assistant is
/// done with it (within `timeout`). Its answer must be the list of states
/// changed (empty is fine: a button's, an unchanged state's); anything else
/// did not come from Home Assistant.
async fn post_service(
    at: &Server<'_>,
    domain: &str,
    service: &str,
    data: &Value,
    timeout: std::time::Duration,
) -> Result<(), HaError> {
    let request = at
        .client
        .post(endpoint(
            at.base,
            &format!("/api/services/{domain}/{service}"),
        ))
        .timeout(timeout)
        .json(data);
    if (domain, service) == ("homeassistant", "update_entity") {
        *crate::sync::lock(&LAST_REFRESH) = Some(crate::clock::BootInstant::now());
    }
    let (status, body) = exchange(request, at.base, at.token, Sent::MayHaveRun).await?;
    if !status.is_success() {
        // A proxy in front (its own timeout, often 60 s, under this
        // call's) stopped waiting: Home Assistant may still be running it.
        if crate::http::proxy_gave_up(status) {
            return Err(HaError::Uncertain(format!("its proxy answered {status}")));
        }
        return Err(status_error(status, &body));
    }
    match serde_json::from_str::<Value>(&body) {
        Ok(Value::Array(_)) => Ok(()),
        _ => Err(HaError::Uncertain(
            "its answer was not Home Assistant's".into(),
        )),
    }
}

/// Fails unless Home Assistant has `entity_id` and can reach it: gone
/// (404) or `unavailable`, a call would be skipped and answered done.
/// `unknown` is fine: a button's state, or a sleeping car's. Its state.
async fn reachable(at: &Server<'_>, entity_id: &str) -> Result<String, HaError> {
    let value = get_state(at, entity_id)
        .await?
        .ok_or_else(|| HaError::Gone(entity_id.into()))?;
    match value["state"].as_str() {
        Some("unavailable") => Err(HaError::Unavailable(entity_id.into())),
        Some(state) => Ok(state.to_string()),
        None => Err(HaError::Protocol(format!("{entity_id} has no state"))),
    }
}

/// `entity_id`'s state object, `None` if Home Assistant has no such entity
/// (404).
async fn get_state(at: &Server<'_>, entity_id: &str) -> Result<Option<Value>, HaError> {
    let request = at
        .client
        .get(endpoint(at.base, &format!("/api/states/{entity_id}")));
    let (status, body) = exchange(request, at.base, at.token, Sent::Read).await?;
    if status == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !status.is_success() {
        return Err(status_error(status, &body));
    }
    serde_json::from_str(&body)
        .map(Some)
        .map_err(|e| HaError::Protocol(e.to_string()))
}

/// What a request lost on its way means (`exchange`).
#[derive(Clone, Copy)]
enum Sent {
    /// A reading: lost, it is a failure to reach Home Assistant.
    Read,
    /// A service call: lost once sent, it may have been carried out.
    MayHaveRun,
}

/// One request to Home Assistant (`base`) with the token: its status and
/// answer. The one place every request is sent and read; each caller
/// checks the status and answer its way. A redirect is an error (the
/// client given follows none, so the token goes only to the address
/// typed): an http address moved to https on the same host is said as
/// such (connect with that one), any other with where it pointed.
async fn exchange(
    request: reqwest::RequestBuilder,
    base: &str,
    token: &str,
    sent: Sent,
) -> Result<(reqwest::StatusCode, String), HaError> {
    let may_have_run = matches!(sent, Sent::MayHaveRun);
    let response = request.bearer_auth(token).send().await.map_err(|e| {
        if may_have_run && !crate::http::not_sent(&e) {
            HaError::Uncertain(crate::http::cause(&e))
        } else {
            HaError::Http(e)
        }
    })?;
    let status = response.status();
    if status.is_redirection() {
        return Err(redirect_error(base, &response));
    }
    let body = crate::http::text(response).await.map_err(|e| {
        if may_have_run {
            HaError::Uncertain(e.to_string())
        } else {
            e.into()
        }
    })?;
    Ok((status, body))
}

/// The error for a redirect `response` to a request to `base`.
fn redirect_error(base: &str, response: &reqwest::Response) -> HaError {
    let typed = url::Url::parse(base.trim()).ok();
    let answered = response
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|l| l.to_str().ok())
        .and_then(|l| typed.as_ref()?.join(l).ok());
    let Some(answered) = answered else {
        return HaError::Redirected("no address".into());
    };
    let to_https = typed.as_ref().is_some_and(|typed| {
        typed.scheme() == "http"
            && answered.scheme() == "https"
            && typed.host_str() == answered.host_str()
    });
    if to_https {
        HaError::UseHttps(answered.origin().ascii_serialization())
    } else {
        HaError::Redirected(answered.to_string())
    }
}

#[derive(Deserialize)]
struct RegistryEntry {
    entity_id: String,
    #[serde(default)]
    unique_id: Option<String>,
    #[serde(default)]
    platform: String,
    #[serde(default)]
    disabled_by: Option<String>,
}

/// The registry's entries, each read alone: one another integration wrote
/// oddly (a numeric `unique_id`) is skipped, not the whole list.
fn registry_entries(result: &Value) -> Result<Vec<RegistryEntry>, HaError> {
    let list = result
        .as_array()
        .ok_or_else(|| HaError::Protocol("the entity registry is not a list".into()))?;
    Ok(list
        .iter()
        .filter_map(|entry| RegistryEntry::deserialize(entry).ok())
        .collect())
}

/// How many of the car's controls (Tesla Fleet's entities) `by_key` has:
/// telemetry's only read.
pub(crate) fn controls(by_key: &BTreeMap<String, String>) -> usize {
    by_key.len() - readings(by_key)
}

/// How many Tesla Fleet Telemetry readings `by_key` has.
pub(crate) fn readings(by_key: &BTreeMap<String, String>) -> usize {
    by_key
        .keys()
        .filter(|key| key.starts_with(TELEMETRY))
        .count()
}

/// The car's entities, by key, from the registry entries Home Assistant
/// lists: the Tesla Fleet and Tesla Fleet Telemetry ones of `vin`, not
/// disabled. Telemetry keys start with `TELEMETRY`.
fn car_entities(entries: Vec<RegistryEntry>, vin: &str) -> BTreeMap<String, String> {
    let fleet = format!("{vin}-");
    let telemetry = format!("{vin}_");
    entries
        .into_iter()
        .filter(|e| e.disabled_by.is_none())
        .filter_map(|e| {
            let unique_id = e.unique_id?;
            let (key, prefix) = match e.platform.as_str() {
                PLATFORM => (unique_id.strip_prefix(&fleet)?, ""),
                TELEMETRY_PLATFORM => (
                    unique_id
                        .strip_prefix(&telemetry)?
                        .strip_suffix("_telemetry")?,
                    TELEMETRY,
                ),
                _ => return None,
            };
            // By type and key, as a service names its entity's type: the
            // same key in two types stays two entities.
            let (domain, _) = e.entity_id.split_once('.')?;
            Some((format!("{prefix}{domain}.{key}"), e.entity_id))
        })
        .collect()
}

/// The next JSON message on Home Assistant's WebSocket.
async fn receive(socket: &mut reqwest_websocket::WebSocket) -> Result<Value, HaError> {
    while let Some(message) = socket.next().await {
        if let Message::Text(text) = message? {
            return serde_json::from_str(&text).map_err(|e| HaError::Protocol(e.to_string()));
        }
    }
    Err(HaError::Protocol("the connection closed".into()))
}

/// An address's scheme, host and port (`http://ha.local:8123`), when it is
/// one Home Assistant can have: http or https, with a host.
pub(crate) fn origin(address: &str) -> Option<String> {
    let url = url::Url::parse(address.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none_or(str::is_empty) {
        return None;
    }
    Some(url.origin().ascii_serialization())
}

/// How long finding the car's entities may take, all told: a request's
/// own time limit ends at the WebSocket's upgrade, and a server that then
/// stalls would keep Settings waiting forever.
const DISCOVERY_TIMEOUT: std::time::Duration = if cfg!(test) {
    std::time::Duration::from_secs(1)
} else {
    std::time::Duration::from_secs(60)
};

/// Finds `vin`'s Tesla Fleet entities in Home Assistant at `base`.
/// `client` must answer redirects, not follow them
/// (`http::client_without_redirects`): the token goes to `base` alone.
pub(crate) async fn discover(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    vin: &str,
) -> Result<Entities, HaError> {
    tokio::time::timeout(DISCOVERY_TIMEOUT, discover_now(client, base, token, vin))
        .await
        .unwrap_or(Err(HaError::Stalled))
}

async fn discover_now(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    vin: &str,
) -> Result<Entities, HaError> {
    // The token is checked here first, with a plain answer when it is
    // wrong; sent elsewhere, it goes no further (the WebSocket below would
    // send it in a message).
    let request = client.get(endpoint(base, "/api/config"));
    let (status, body) = exchange(request, base, token, Sent::Read).await?;
    if !status.is_success() {
        return Err(status_error(status, &body));
    }
    let config: Value =
        serde_json::from_str(&body).map_err(|e| HaError::Protocol(e.to_string()))?;
    let celsius = config["unit_system"]["temperature"].as_str() != Some("°F");

    // Not followed (the client given follows none): the token goes in a
    // message, to whoever answers.
    let mut socket = client
        .get(endpoint(base, "/api/websocket"))
        .upgrade()
        .send()
        .await?
        .into_websocket()
        .await?;
    if receive(&mut socket).await?["type"] != "auth_required" {
        return Err(HaError::Protocol("no authentication request".into()));
    }
    socket
        .send(Message::Text(
            json!({ "type": "auth", "access_token": token }).to_string(),
        ))
        .await?;
    match receive(&mut socket).await?["type"].as_str() {
        Some("auth_ok") => {}
        Some("auth_invalid") => return Err(HaError::Token),
        other => {
            return Err(HaError::Protocol(format!(
                "authentication answered {other:?}"
            )))
        }
    }
    socket
        .send(Message::Text(
            json!({ "id": 1, "type": "config/entity_registry/list" }).to_string(),
        ))
        .await?;
    let answer = loop {
        let value = receive(&mut socket).await?;
        if value["id"] == 1 {
            break value;
        }
    };
    let _ = socket
        .close(reqwest_websocket::CloseCode::Normal, None)
        .await;
    if answer["success"] != true {
        // Its words, not their JSON ("…" quoted).
        let message = &answer["error"]["message"];
        return Err(HaError::Protocol(
            message
                .as_str()
                .map_or_else(|| message.to_string(), str::to_owned),
        ));
    }
    let by_key = car_entities(registry_entries(&answer["result"])?, vin);
    if by_key.is_empty() {
        return Err(HaError::NoCar);
    }
    Ok(Entities {
        entities: by_key,
        celsius,
    })
}

/// A fake Home Assistant, for these tests and `Core`'s.
#[cfg(test)]
pub(crate) mod testing {
    use futures_util::StreamExt;
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};

    pub(crate) const VIN: &str = "5YJ3E1EA0PF100001";

    /// The entity states the fake Home Assistant serves.
    pub(crate) fn states() -> std::collections::BTreeMap<&'static str, Value> {
        let state = |state: &str| json!({ "state": state, "attributes": {} });
        [
            ("lock.eel_serratura", state("locked")),
            // A button's state: never pressed, or when it last was.
            ("button.eel_clacson", state("unknown")),
            ("button.eel_sveglia", state("2026-12-29T08:00:00+00:00")),
            ("cover.eel_bagagliaio", state("open")),
            ("cover.eel_finestrini", state("closed")),
            ("cover.eel_finestrini_aperti", state("open")),
            ("sensor.eel_batteria", state("78")),
            ("sensor.eel_ricarica", state("charging")),
            ("cover.eel_sportello", state("open")),
            ("number.eel_limite", state("80")),
            ("number.eel_corrente", state("unavailable")),
            ("lock.eel_sconosciuta", state("unknown")),
            // Tesla Fleet Telemetry's, which differ from Tesla Fleet's.
            ("binary_sensor.tel_lock", state("on")),
            ("binary_sensor.tel_trunk", state("off")),
            ("binary_sensor.tel_door_fd", state("off")),
            ("binary_sensor.tel_window_rd", state("on")),
            ("binary_sensor.tel_window_fd", state("off")),
            ("sensor.tel_inside", state("unknown")),
            ("sensor.tel_battery", state("64")),
            ("sensor.tel_charging", state("complete")),
            ("binary_sensor.tel_port", state("off")),
            ("sensor.tel_limit", state("90")),
            ("sensor.tel_amps", state("16")),
            ("sensor.eel_interno", state("71.6")),
            (
                "climate.eel_clima",
                json!({ "state": "heat_cool", "attributes": { "temperature": 69.8 } }),
            ),
        ]
        .into_iter()
        .collect()
    }
    pub(crate) const TOKEN: &str = "good-token";

    /// What the fake Home Assistant received over REST.
    #[derive(Clone, Debug)]
    pub(crate) struct Received {
        pub(crate) path: String,
        pub(crate) authorization: String,
        pub(crate) body: String,
    }

    /// For `fake_home_assistant`: services succeed, but reading the car
    /// again (`homeassistant.update_entity`).
    pub(crate) const REFRESH_FAILS: &str = "refresh fails";
    /// For `fake_home_assistant`: the WebSocket opens, then nothing comes.
    pub(crate) const REGISTRY_STALLS: &str = "registry stalls";
    /// For `fake_home_assistant`: the registry's list is refused.
    pub(crate) const REGISTRY_REFUSED: &str = "registry refused";
    /// For `fake_home_assistant`: reading an entity's state never gets an
    /// answer.
    pub(crate) const STATES_STALL: &str = "states stall";
    /// For `fake_home_assistant`: service calls never get an answer.
    pub(crate) const SERVICES_STALL: &str = "services stall";
    /// For `fake_home_assistant`: service calls are read, then the
    /// connection drops without an answer.
    pub(crate) const SERVICES_DROP: &str = "services drop";
    /// For `fake_home_assistant`: services succeed, but reading the car
    /// again never gets an answer.
    pub(crate) const REFRESH_STALLS: &str = "refresh stalls";

    /// A fake Home Assistant on a local port: `/api/config`, service calls
    /// (answered with `service_status`), and the WebSocket registry list.
    pub(crate) async fn fake_home_assistant(
        service_status: &'static str,
    ) -> (String, Arc<Mutex<Vec<Received>>>) {
        let received = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&received);
        let base = crate::test_server::listen(move |mut stream| {
            let log = Arc::clone(&log);
            async move {
                let mut peeked = [0; 2048];
                let n = stream.peek(&mut peeked).await.unwrap();
                let head = String::from_utf8_lossy(&peeked[..n]).to_ascii_lowercase();
                if head.contains("upgrade: websocket") && service_status == REGISTRY_STALLS {
                    let _socket = async_tungstenite::tokio::accept_async(stream).await;
                    std::future::pending::<()>().await;
                } else if head.contains("upgrade: websocket") {
                    registry(stream, service_status == REGISTRY_REFUSED).await;
                } else if let Some(request) = crate::test_server::read_request(&mut stream).await {
                    let reply = rest(&request, service_status, &log);
                    crate::test_server::answer(&mut stream, reply).await;
                }
            }
        })
        .await;
        (base, received)
    }

    async fn registry(stream: tokio::net::TcpStream, refused: bool) {
        let mut socket = async_tungstenite::tokio::accept_async(stream)
            .await
            .unwrap();
        let text = |v: Value| async_tungstenite::tungstenite::Message::Text(v.to_string().into());
        socket
            .send(text(json!({ "type": "auth_required" })))
            .await
            .unwrap();
        let auth: Value =
            serde_json::from_str(socket.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
        if auth["access_token"] != TOKEN {
            socket
                .send(text(json!({ "type": "auth_invalid" })))
                .await
                .unwrap();
            return;
        }
        socket
            .send(text(json!({ "type": "auth_ok" })))
            .await
            .unwrap();
        let request: Value =
            serde_json::from_str(socket.next().await.unwrap().unwrap().to_text().unwrap()).unwrap();
        assert_eq!(request["type"], "config/entity_registry/list");
        // An unrelated event first: the answer is matched by its id.
        socket
            .send(text(json!({ "id": 99, "type": "event" })))
            .await
            .unwrap();
        if refused {
            socket
                .send(text(json!({
                    "id": request["id"], "type": "result", "success": false,
                    "error": { "code": "unauthorized", "message": "Unauthorized" }
                })))
                .await
                .unwrap();
            return;
        }
        socket
            .send(text(json!({
                "id": request["id"], "type": "result", "success": true,
                "result": [
                    { "entity_id": "lock.eel_serratura", "unique_id": format!("{VIN}-vehicle_state_locked"), "platform": "tesla_fleet", "disabled_by": null },
                    { "entity_id": "button.eel_clacson", "unique_id": format!("{VIN}-honk"), "platform": "tesla_fleet", "disabled_by": null },
                    { "entity_id": "binary_sensor.eel_lock", "unique_id": format!("{VIN}_lock_telemetry"), "platform": "tesla_telemetry", "disabled_by": null },
                    { "entity_id": "light.kitchen", "unique_id": "abc", "platform": "hue", "disabled_by": null },
                ]
            })))
            .await
            .unwrap();
    }

    /// The REST API's answer to `request`.
    fn rest(
        request: &crate::test_server::Request,
        service_status: &'static str,
        log: &Mutex<Vec<Received>>,
    ) -> crate::test_server::Reply {
        use crate::test_server::Reply;
        let path = request.path.as_str();
        let authorization = request.authorization();
        log.lock().unwrap().push(Received {
            path: path.to_string(),
            authorization: authorization.clone(),
            body: request.body.clone(),
        });
        if service_status == SERVICES_STALL && path.starts_with("/api/services/")
            || service_status == REFRESH_STALLS && path.ends_with("/update_entity")
            || service_status == STATES_STALL && path.starts_with("/api/states/")
        {
            return Reply::Hang;
        }
        if service_status == SERVICES_DROP && path.starts_with("/api/services/") {
            return Reply::Drop;
        }
        let (status, answer) = if authorization != format!("Bearer {TOKEN}") {
            ("401 Unauthorized", "401: Unauthorized".to_string())
        } else if let Some(entity) = path.strip_prefix("/api/states/") {
            match states().get(entity) {
                Some(state) => ("200 OK", state.to_string()),
                None => (
                    "404 Not Found",
                    json!({ "message": "Entity not found." }).to_string(),
                ),
            }
        } else if path == "/api/config" {
            (
                "200 OK",
                json!({ "unit_system": { "temperature": "°C" } }).to_string(),
            )
        } else if service_status.starts_with("200")
            || (service_status == REFRESH_FAILS && !path.ends_with("/update_entity"))
            || service_status == REFRESH_STALLS
        {
            ("200 OK", "[]".to_string())
        } else if service_status == REFRESH_FAILS {
            (
                "500 Internal Server Error",
                json!({ "message": "Vehicle is offline" }).to_string(),
            )
        } else {
            (
                service_status,
                json!({ "message": "Vehicle is offline" }).to_string(),
            )
        };
        Reply::text(status, answer).with("content-type", "application/json")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rt;

    use super::testing::{
        fake_home_assistant, Received, REFRESH_FAILS, REFRESH_STALLS, REGISTRY_REFUSED,
        REGISTRY_STALLS, TOKEN, VIN,
    };

    /// The command named `name`.
    fn cmd(name: &str) -> crate::commands::Command {
        name.parse().unwrap()
    }

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|v| (*v).to_string()).collect()
    }

    fn shown(calls: &[Call]) -> Vec<String> {
        calls
            .iter()
            .map(|c| format!("{} {} {}", c.key, c.service, c.data))
            .collect()
    }

    #[test]
    fn commands_become_the_integrations_service_calls() {
        let plan = |name: &str, a: &[&str]| shown(&plan(cmd(name), &args(a), true).unwrap());
        assert_eq!(plan("unlock", &[]), ["vehicle_state_locked lock.unlock {}"]);
        assert_eq!(
            plan("frunk-open", &[]),
            ["vehicle_state_ft cover.open_cover {}"]
        );
        assert_eq!(plan("honk", &[]), ["honk button.press {}"]);
        assert_eq!(
            plan("charging-set-limit", &["80"]),
            [r#"charge_state_charge_limit_soc number.set_value {"value":80}"#]
        );
        assert_eq!(
            plan("climate-set-temp", &["21.5C"]),
            [r#"driver_temp climate.set_temperature {"temperature":21.5}"#]
        );
        assert_eq!(
            plan("sentry-mode", &["off"]),
            ["vehicle_state_sentry_mode switch.turn_off {}"]
        );
        assert_eq!(
            plan("seat-heater", &["2nd-row-center", "medium"]),
            [r#"climate_state_seat_heater_rear_center select.select_option {"option":"medium"}"#]
        );
        assert_eq!(
            plan("steering-wheel-heater", &["on"]),
            [r#"climate_state_steering_wheel_heat_level select.select_option {"option":"high"}"#]
        );
        assert_eq!(
            plan("auto-seat-and-climate", &["LR"]),
            [
                "climate_state_auto_seat_climate_left switch.turn_on {}",
                "climate_state_auto_seat_climate_right switch.turn_on {}"
            ]
        );
        assert_eq!(
            plan("media-set-volume", &["5"]),
            [format!(
                r#"media media_player.volume_set {{"volume_level":{}}}"#,
                json!(volume_level(5.0))
            )]
        );
        // Home Assistant in Fahrenheit: the catalog's Celsius converted.
        assert_eq!(
            shown(&super::plan(cmd("climate-set-temp"), &args(&["20C"]), false).unwrap()),
            [r#"driver_temp climate.set_temperature {"temperature":68.0}"#]
        );
        // Read as the Bluetooth path reads them: °F, "true" for on.
        let fahrenheit = super::plan(cmd("climate-set-temp"), &args(&["68F"]), true).unwrap();
        assert_eq!(fahrenheit.len(), 1);
        assert!((fahrenheit[0].data["temperature"].as_f64().unwrap() - 20.0).abs() < 1e-9);
        assert_eq!(
            plan("sentry-mode", &["true"]),
            ["vehicle_state_sentry_mode switch.turn_on {}"]
        );
    }

    #[test]
    fn what_home_assistant_cannot_do_says_so() {
        for command in [
            "add-key",
            "list-keys",
            "state",
            "charging-schedule-add",
            "valet-mode-on",
            "ping",
            // Home Assistant steps the volume from the level it read last
            // (no fresh read): unknown or at the end, it does nothing and
            // answers done; stale, it sets another volume.
            "media-volume-up",
            "media-volume-down",
        ] {
            assert!(
                matches!(plan(cmd(command), &[], true), Err(HaError::Unsupported)),
                "{command}"
            );
            assert!(
                !supports(&read_entities(true).entities, true, cmd(command), &[]),
                "{command}"
            );
        }
        let entities = read_entities(true);
        assert!(
            supports(&entities.entities, entities.celsius, cmd("lock"), &[])
                && supports(
                    &entities.entities,
                    entities.celsius,
                    cmd("seat-heater"),
                    &[]
                )
                && supports(
                    &entities.entities,
                    entities.celsius,
                    cmd("climate-set-temp"),
                    &[]
                )
        );
        for (command, a) in [
            ("charging-set-limit", vec!["many"]),
            ("seat-heater", vec!["roof", "low"]),
            ("seat-heater", vec!["front-left", "lukewarm"]),
            ("sentry-mode", vec!["maybe"]),
            ("auto-seat-and-climate", vec!["X"]),
        ] {
            assert!(
                matches!(
                    plan(cmd(command), &args(&a), true),
                    Err(HaError::Argument(_))
                ),
                "{command} {a:?}"
            );
        }
    }

    #[test]
    fn only_this_cars_enabled_entities_are_kept() {
        let entry =
            |entity_id: &str, unique_id: &str, platform: &str, disabled: bool| RegistryEntry {
                entity_id: entity_id.into(),
                unique_id: Some(unique_id.into()),
                platform: platform.into(),
                disabled_by: disabled.then(|| "user".into()),
            };
        let kept = car_entities(
            vec![
                entry(
                    "lock.eel_lock",
                    &format!("{VIN}-vehicle_state_locked"),
                    "tesla_fleet",
                    false,
                ),
                entry(
                    "lock.other_car",
                    "5YJ3E1EA0PF999999-vehicle_state_locked",
                    "tesla_fleet",
                    false,
                ),
                entry(
                    "lock.tessie",
                    &format!("{VIN}-vehicle_state_locked"),
                    "tessie",
                    false,
                ),
                entry(
                    "button.eel_honk",
                    &format!("{VIN}-honk"),
                    "tesla_fleet",
                    true,
                ),
                entry(
                    "cover.eel_frunk",
                    &format!("{VIN}-vehicle_state_ft"),
                    "tesla_fleet",
                    false,
                ),
                entry(
                    "binary_sensor.eel_window",
                    &format!("{VIN}_window_front_driver_telemetry"),
                    "tesla_telemetry",
                    false,
                ),
                entry(
                    "binary_sensor.other_lock",
                    "5YJ3E1EA0PF999999_lock_telemetry",
                    "tesla_telemetry",
                    false,
                ),
                entry(
                    "sensor.eel_speed",
                    &format!("{VIN}_vehicle_speed_telemetry"),
                    "tesla_telemetry",
                    true,
                ),
            ],
            VIN,
        );
        assert_eq!(
            kept,
            BTreeMap::from([
                (
                    "lock.vehicle_state_locked".to_string(),
                    "lock.eel_lock".to_string()
                ),
                (
                    "cover.vehicle_state_ft".to_string(),
                    "cover.eel_frunk".to_string()
                ),
                (
                    "telemetry.binary_sensor.window_front_driver".to_string(),
                    "binary_sensor.eel_window".to_string()
                ),
            ])
        );
    }

    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn discovery_reads_the_cars_entities_from_the_registry() {
        let entities = rt::test_block_on(async {
            let (base, _) = fake_home_assistant("200 OK").await;
            discover(
                &crate::http::client_without_redirects().unwrap(),
                &format!("{base}/"),
                TOKEN,
                VIN,
            )
            .await
        })
        .unwrap();
        assert!(entities.celsius);
        assert_eq!(
            entities.entities,
            BTreeMap::from([
                (
                    "lock.vehicle_state_locked".to_string(),
                    "lock.eel_serratura".to_string()
                ),
                ("button.honk".to_string(), "button.eel_clacson".to_string()),
                (
                    "telemetry.binary_sensor.lock".to_string(),
                    "binary_sensor.eel_lock".to_string()
                ),
            ])
        );
        // A car Home Assistant does not have.
        let error = rt::test_block_on(async {
            let (base, _) = fake_home_assistant("200 OK").await;
            discover(
                &crate::http::client_without_redirects().unwrap(),
                &base,
                TOKEN,
                "5YJ3E1EA0PF999999",
            )
            .await
        })
        .unwrap_err();
        assert!(matches!(error, HaError::NoCar), "{error}");
    }

    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_wrong_token_is_said_plainly() {
        let error = rt::test_block_on(async {
            let (base, _) = fake_home_assistant("200 OK").await;
            discover(
                &crate::http::client_without_redirects().unwrap(),
                &base,
                "wrong",
                VIN,
            )
            .await
        })
        .unwrap_err();
        assert!(matches!(error, HaError::Token), "{error}");
    }

    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_command_calls_its_service_on_the_cars_entity() {
        let entities = Entities {
            entities: BTreeMap::from([(
                "lock.vehicle_state_locked".to_string(),
                "lock.eel_serratura".to_string(),
            )]),
            celsius: true,
        };
        let received = rt::test_block_on(async {
            let (base, received) = fake_home_assistant("200 OK").await;
            run(
                &crate::http::client().unwrap(),
                &base,
                TOKEN,
                &entities,
                cmd("unlock"),
                &[],
            )
            .await
            .unwrap();
            // Discovery found no frunk: said so, nothing sent.
            let error = run(
                &crate::http::client().unwrap(),
                &base,
                TOKEN,
                &entities,
                cmd("frunk-open"),
                &[],
            )
            .await
            .unwrap_err();
            assert!(
                matches!(error, HaError::Missing(ref key) if key == "vehicle_state_ft"),
                "{error}"
            );
            // The service calls (each entity's state is read before its call).
            let log: Vec<Received> = received
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r.path.starts_with("/api/services/"))
                .cloned()
                .collect();
            log
        });
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].path, "/api/services/lock/unlock");
        assert_eq!(received[0].authorization, format!("Bearer {TOKEN}"));
        assert_eq!(
            serde_json::from_str::<Value>(&received[0].body).unwrap(),
            json!({ "entity_id": "lock.eel_serratura" })
        );
    }

    /// Wake has Home Assistant read the car before (it skips the wake when
    /// its reading, maybe minutes old, says online) and after (it reads a
    /// woken car only at its next poll, up to 10 minutes later).
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_wake_also_refreshes_home_assistants_reading() {
        let entities = Entities {
            entities: [
                ("button.wake".to_string(), "button.eel_sveglia".to_string()),
                (
                    "lock.vehicle_state_locked".to_string(),
                    "lock.eel_serratura".to_string(),
                ),
            ]
            .into(),
            celsius: true,
        };
        let received = rt::test_block_on(async {
            let (base, received) = fake_home_assistant("200 OK").await;
            run(
                &crate::http::client().unwrap(),
                &base,
                TOKEN,
                &entities,
                cmd("wake"),
                &[],
            )
            .await
            .unwrap();
            let log = received.lock().unwrap().clone();
            log
        });
        let calls: Vec<(String, Value)> = received
            .iter()
            .filter(|r| r.path.starts_with("/api/services/"))
            .map(|r| (r.path.clone(), serde_json::from_str(&r.body).unwrap()))
            .collect();
        let read = (
            "/api/services/homeassistant/update_entity".to_string(),
            json!({ "entity_id": "lock.eel_serratura" }),
        );
        assert_eq!(
            calls,
            [
                // Read first: a stale "online" would have the wake skipped.
                read.clone(),
                (
                    "/api/services/button/press".to_string(),
                    json!({ "entity_id": "button.eel_sveglia" })
                ),
                read,
            ]
        );
    }

    /// Windows telemetry does not know come from Tesla Fleet's windows
    /// cover: open, one of them is; closed, all are. None reads as closed
    /// unknown.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn unknown_windows_come_from_tesla_fleets_cover() {
        let windows = |cover: &'static str| {
            let entities = Entities {
                entities: [
                    ("lock.vehicle_state_locked", "lock.eel_serratura"),
                    ("cover.windows", cover),
                    (
                        "telemetry.binary_sensor.window_front_driver",
                        "binary_sensor.tel_window_fd",
                    ),
                ]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
                celsius: true,
            };
            let reply = rt::test_block_on(async {
                let (base, _) = fake_home_assistant("200 OK").await;
                let client = crate::http::client().unwrap();
                read(&client, &base, TOKEN, &entities, Read::Closures).await
            })
            .unwrap();
            let mut reply: Value = serde_json::from_str(&reply).unwrap();
            let state = reply["closuresState"].as_object_mut().unwrap();
            state.retain(|name, _| name.starts_with("window"));
            Value::Object(state.clone())
        };
        assert_eq!(
            windows("cover.eel_finestrini_aperti"),
            json!({ "windowOpenDriverFront": false, "windowOpenPassengerFront": true })
        );
        assert_eq!(
            windows("cover.eel_finestrini"),
            json!({ "windowOpenDriverFront": false, "windowOpenPassengerFront": false,
                    "windowOpenDriverRear": false, "windowOpenPassengerRear": false })
        );
    }

    /// Home Assistant's refusal reads as its words, not as JSON.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_refused_registry_says_why_in_words() {
        let error = rt::test_block_on(async {
            let (base, _) = fake_home_assistant(REGISTRY_REFUSED).await;
            discover(
                &crate::http::client_without_redirects().unwrap(),
                &base,
                TOKEN,
                VIN,
            )
            .await
        })
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "unexpected answer from Home Assistant: Unauthorized"
        );
    }

    /// A Home Assistant that stops answering once its WebSocket is open
    /// ends the search for the car with an error, not a wait forever.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_stalled_registry_ends_in_time() {
        let error = rt::test_block_on(async {
            let (base, _) = fake_home_assistant(REGISTRY_STALLS).await;
            discover(
                &crate::http::client_without_redirects().unwrap(),
                &base,
                TOKEN,
                VIN,
            )
            .await
        })
        .unwrap_err();
        assert!(matches!(error, HaError::Stalled), "{error}");
    }

    /// A lock or cover between two states reads as the car's own replies
    /// do: opening is open, closing closed; a lock locking or unlocking is
    /// unknown, not the state it leaves.
    #[test]
    fn states_in_between_read_as_the_car_reads_them() {
        let state = |s: &str| json!({ "state": s });
        assert_eq!(lock_locked(Some(&state("locked"))), Some(true));
        assert_eq!(lock_locked(Some(&state("unlocked"))), Some(false));
        assert_eq!(lock_locked(Some(&state("open"))), Some(false));
        for between in ["locking", "unlocking", "jammed"] {
            assert_eq!(lock_locked(Some(&state(between))), None, "{between}");
        }
        assert_eq!(cover_open(Some(&state("opening"))), Some(true));
        assert_eq!(cover_open(Some(&state("closing"))), Some(false));
        assert_eq!(cover_open(Some(&state("open"))), Some(true));
        assert_eq!(cover_open(Some(&state("closed"))), Some(false));
        assert_eq!(cover_open(None), None);
    }

    /// Where telemetry knows a value, it is the one, whatever Tesla Fleet's
    /// polling says (a sleeping car's polls rewrite its last reading);
    /// unknown in telemetry (no entity, disabled since, `unknown`), Tesla
    /// Fleet's.
    #[test]
    fn telemetry_is_read_first() {
        let locked = |telemetry: Option<Value>, fleet: Option<Value>| {
            telemetry_first(
                telemetry.as_ref(),
                |value| binary_on(value).map(|unlocked| !unlocked),
                fleet.as_ref(),
                lock_locked,
            )
        };
        // Locked with the card after Tesla Fleet's last poll, then asleep.
        assert_eq!(
            locked(
                Some(json!({ "state": "off" })),
                Some(json!({ "state": "unlocked" }))
            ),
            Some(true)
        );
        assert_eq!(
            locked(None, Some(json!({ "state": "unlocked" }))),
            Some(false)
        );
        assert_eq!(
            locked(
                Some(json!({ "state": "unknown" })),
                Some(json!({ "state": "locked" }))
            ),
            Some(true)
        );
        let number = |telemetry: Value, fleet: Value| {
            telemetry_first(Some(&telemetry), state_number, Some(&fleet), state_number)
        };
        assert_eq!(
            number(json!({ "state": "80" }), json!({ "state": "64" })),
            Some(80.0)
        );
    }

    /// A fake Home Assistant for the rear trunk: each entity's state by
    /// its entity ID (404 when missing), `update_entity` answered with
    /// `refresh`; counts the trunk's service calls.
    struct Trunk {
        entities: Entities,
        states: Vec<(&'static str, &'static str)>,
        refresh: &'static str,
    }

    impl Trunk {
        /// Read now: online, locked, the trunk `trunk`.
        fn read(trunk: &'static str) -> Self {
            Self {
                entities: Entities {
                    entities: [
                        ("cover.vehicle_state_rt", "cover.eel_trunk"),
                        ("lock.vehicle_state_locked", "lock.eel_lock"),
                        ("binary_sensor.state", "binary_sensor.eel_online"),
                    ]
                    .map(|(key, id)| (key.to_string(), id.to_string()))
                    .into(),
                    celsius: true,
                },
                states: vec![
                    ("cover.eel_trunk", trunk),
                    ("lock.eel_lock", "locked"),
                    ("binary_sensor.eel_online", "on"),
                ],
                refresh: "200 OK",
            }
        }

        fn state(mut self, entity_id: &'static str, state: &'static str) -> Self {
            self.states.retain(|(id, _)| *id != entity_id);
            self.states.push((entity_id, state));
            self
        }

        fn without(mut self, key: &str) -> Self {
            self.entities.entities.remove(key);
            self
        }

        /// Runs `command`: its outcome, and how many trunk calls were sent.
        fn run(self, command: &str) -> (Result<(), HaError>, usize) {
            use crate::test_server::Reply;
            let calls = std::sync::Arc::new(std::sync::Mutex::new(0));
            let counted = std::sync::Arc::clone(&calls);
            let Self {
                entities,
                states,
                refresh,
            } = self;
            let done = rt::test_block_on(async move {
                let base = crate::test_server::serve(move |request| {
                    if let Some(id) = request.path.strip_prefix("/api/states/") {
                        return states.iter().find(|(entity, _)| *entity == id).map_or_else(
                            || {
                                Reply::json(
                                    "404 Not Found",
                                    &json!({ "message": "Entity not found." }),
                                )
                            },
                            |(_, state)| Reply::json("200 OK", &json!({ "state": state })),
                        );
                    }
                    if request.path.ends_with("/update_entity") {
                        return Reply::json(refresh, &json!([]));
                    }
                    *counted.lock().unwrap() += 1;
                    Reply::json("200 OK", &json!([]))
                })
                .await;
                let client = crate::http::client_without_redirects().unwrap();
                run(&client, &base, TOKEN, &entities, cmd(command), &[]).await
            });
            let calls = *calls.lock().unwrap();
            (done, calls)
        }
    }

    /// The integration skips a rear-trunk open when it reads the trunk
    /// open (its command a toggle) and answers `[]`: not taken for done.
    /// Read closed, the open is sent.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_trunk_call_the_integration_would_skip_is_not_done() {
        for (state, command, sent) in [
            ("open", "trunk-open", false),
            ("closed", "trunk-close", false),
            ("closed", "trunk-open", true),
        ] {
            let (done, calls) = Trunk::read(state).run(command);
            assert_eq!(calls, usize::from(sent), "{state} {command}");
            if sent {
                assert!(done.is_ok(), "{done:?}");
            } else {
                assert!(matches!(done, Err(HaError::Skipped { .. })), "{done:?}");
            }
        }
    }

    /// A trunk command right after a Wake: Home Assistant refreshes the car
    /// at most once per 10 s (its coordinator's debouncer), and a request
    /// within that is queued, run when the 10 s end, its call answered at
    /// once. The trunk's refresh is then the queued one: it is waited for,
    /// not taken for the car not read.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_trunk_command_after_a_wake_waits_for_the_queued_refresh() {
        use crate::test_server::Reply;
        use std::sync::{Arc, Mutex};
        let entities = Trunk::read("closed").entities;
        let mut entities = entities;
        entities
            .entities
            .insert("button.wake".into(), "button.eel_wake".into());
        // When the car was read last; it is online from the wake on.
        let read_at: Arc<Mutex<Option<std::time::Instant>>> = Arc::default();
        let woke_at: Arc<Mutex<Option<std::time::Instant>>> = Arc::default();
        let refreshes: Arc<Mutex<Vec<std::time::Instant>>> = Arc::default();
        let calls = Arc::new(Mutex::new(0));
        let (read, woke, asked, counted) = (
            Arc::clone(&read_at),
            Arc::clone(&woke_at),
            Arc::clone(&refreshes),
            Arc::clone(&calls),
        );
        let done = rt::test_block_on(async move {
            let base = crate::test_server::serve(move |request| {
                let now = std::time::Instant::now();
                if request.path.ends_with("/update_entity") {
                    let mut asked = asked.lock().unwrap();
                    // Within the cooldown: queued, run when it ends.
                    let at = match asked.last() {
                        Some(last) if now.duration_since(*last) < REFRESH_COOLDOWN => {
                            *last + REFRESH_COOLDOWN
                        }
                        _ => now,
                    };
                    asked.push(at);
                    *read.lock().unwrap() = Some(at);
                    return Reply::json("200 OK", &json!([]));
                }
                if request.path.ends_with("/button/press") {
                    // Online a moment after the press.
                    *woke.lock().unwrap() = Some(now + std::time::Duration::from_millis(5));
                    return Reply::json("200 OK", &json!([]));
                }
                if let Some(id) = request.path.strip_prefix("/api/states/") {
                    // A reading is the car's as of its refresh, once run.
                    let read = read.lock().unwrap().filter(|at| *at <= now);
                    let online = matches!(
                        (read, *woke.lock().unwrap()),
                        (Some(read), Some(woke)) if read >= woke
                    );
                    let state = match id {
                        "binary_sensor.eel_online" if online => "on",
                        "binary_sensor.eel_online" => "off",
                        "lock.eel_lock" => "locked",
                        "cover.eel_trunk" => "closed",
                        _ => "unknown",
                    };
                    return Reply::json("200 OK", &json!({ "state": state }));
                }
                *counted.lock().unwrap() += 1;
                Reply::json("200 OK", &json!([]))
            })
            .await;
            let client = crate::http::client_without_redirects().unwrap();
            run(&client, &base, TOKEN, &entities, cmd("wake"), &[])
                .await
                .unwrap();
            run(&client, &base, TOKEN, &entities, cmd("trunk-open"), &[]).await
        });
        assert!(done.is_ok(), "{done:?}");
        assert_eq!(*calls.lock().unwrap(), 1, "the trunk was not opened");
    }

    /// The rear trunk's open and close are one toggle, skipped by the
    /// position the integration reads: one from before the car slept (or
    /// none, after Home Assistant restarted meanwhile) and Close opens a
    /// shut trunk. So the car is read again first, and nothing is sent
    /// unless it was read online with its lock known, and telemetry (if
    /// any) reads the trunk the same.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_trunk_toggle_needs_the_car_read_now() {
        let unread = |(done, calls): (Result<(), HaError>, usize), why: &str| {
            assert!(matches!(done, Err(HaError::Unread(_))), "{why}: {done:?}");
            assert_eq!(calls, 0, "{why}: the toggle was sent");
        };
        let (done, calls) = Trunk::read("open").run("trunk-close");
        assert!(done.is_ok(), "{done:?}");
        assert_eq!(calls, 1);
        unread(
            Trunk::read("open")
                .state("binary_sensor.eel_online", "off")
                .run("trunk-close"),
            "asleep: the reading is from before",
        );
        unread(
            Trunk::read("open")
                .state("lock.eel_lock", "unknown")
                .run("trunk-close"),
            "Home Assistant restarted while the car slept",
        );
        // Its entities gone: not sent either, and finding the car again
        // says it, not waking it, which would not help.
        let lost = |(done, calls): (Result<(), HaError>, usize), why: &str| {
            assert!(
                matches!(done, Err(HaError::Missing(_) | HaError::Gone(_))),
                "{why}: {done:?}"
            );
            assert!(
                done.unwrap_err().to_string().contains("find the car again"),
                "{why}"
            );
            assert_eq!(calls, 0, "{why}: the toggle was sent");
        };
        lost(
            Trunk::read("open")
                .without("lock.vehicle_state_locked")
                .run("trunk-close"),
            "no lock entity",
        );
        let mut gone = Trunk::read("open");
        gone.states.retain(|(id, _)| *id != "lock.eel_lock");
        lost(
            gone.run("trunk-close"),
            "the lock entity gone from Home Assistant (404)",
        );
        lost(
            Trunk::read("open")
                .without("binary_sensor.state")
                .run("trunk-close"),
            "no state entity",
        );
        // The trunk's position not known: Close could open it.
        for state in ["unknown", "stuck"] {
            unread(
                Trunk::read(state).run("trunk-close"),
                "the trunk's position not known",
            );
        }
        let mut failing = Trunk::read("open");
        failing.refresh = "500 Internal Server Error";
        unread(failing.run("trunk-close"), "the car not read again");
        // Home Assistant itself refusing is said as such, not as an unread
        // car (waking it would not help).
        let mut refused = Trunk::read("open");
        refused.refresh = "401 Unauthorized";
        let (done, calls) = refused.run("trunk-close");
        assert!(matches!(done, Err(HaError::Token)), "{done:?}");
        assert_eq!(calls, 0);
        // Telemetry reads it closed: which is right is not known.
        let mut telemetry = Trunk::read("open").state("binary_sensor.tel_trunk", "off");
        telemetry.entities.entities.insert(
            TELEMETRY_TRUNK.to_string(),
            "binary_sensor.tel_trunk".to_string(),
        );
        let (done, calls) = telemetry.run("trunk-close");
        assert!(matches!(done, Err(HaError::Disagree { .. })), "{done:?}");
        assert_eq!(calls, 0);
        let mut agreeing = Trunk::read("open").state("binary_sensor.tel_trunk", "on");
        agreeing.entities.entities.insert(
            TELEMETRY_TRUNK.to_string(),
            "binary_sensor.tel_trunk".to_string(),
        );
        let (done, calls) = agreeing.run("trunk-close");
        assert!(done.is_ok(), "{done:?}");
        assert_eq!(calls, 1);
    }

    /// After Home Assistant restarted while the car slept, `tesla_fleet` has
    /// no data: its lock reads `unknown`, its covers `open`. The trunk is
    /// not shown open then.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn an_unread_car_shows_no_trunk() {
        use crate::test_server::Reply;
        let entities = Trunk::read("open").entities;
        for lock in ["unknown", "locked"] {
            let entities = &entities;
            let body = rt::test_block_on(async move {
                let base = crate::test_server::serve(move |request| {
                    if request.path == "/api/states/lock.eel_lock" {
                        Reply::json("200 OK", &json!({ "state": lock }))
                    } else {
                        Reply::json("200 OK", &json!({ "state": "open" }))
                    }
                })
                .await;
                let client = crate::http::client_without_redirects().unwrap();
                read(&client, &base, TOKEN, entities, Read::Body).await
            });
            // Nothing read of the car is no reading at all.
            let body: Value = body.map_or(Value::Null, |text| serde_json::from_str(&text).unwrap());
            let trunk = &body["closureStatuses"]["rearTrunk"];
            if lock == "unknown" {
                assert!(trunk.is_null(), "an unread trunk shown: {body}");
            } else {
                assert!(!trunk.is_null(), "{body}");
            }
        }
    }

    /// A token Home Assistant refuses fails the reading at its first
    /// request: not one refused login per entity, which its IP ban (if on)
    /// would count.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_refused_token_is_tried_once_per_reading() {
        let entities = read_entities(true);
        let (read, received) = rt::test_block_on(async {
            let (base, received) = fake_home_assistant("200 OK").await;
            let client = crate::http::client_without_redirects().unwrap();
            let parts = [Read::Body, Read::Closures, Read::Climate, Read::Charge];
            let read = read_all(&client, &base, "revoked", &entities, &parts).await;
            let log = received.lock().unwrap().clone();
            (read, log)
        });
        assert!(read.is_err(), "{read:?}");
        assert!(entities.entities.len() > 1);
        let asked = received
            .iter()
            .filter(|r| r.path.starts_with("/api/states/"))
            .count();
        assert_eq!(asked, 1, "asked with a refused token {asked} times");
    }

    /// A read that fails ends the reading at once, whichever it is: the
    /// others, stalled, are not waited for.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_failed_read_does_not_wait_for_stalled_ones() {
        use crate::test_server::Reply;
        let entities = read_entities(true);
        let read = rt::test_block_on(async {
            let answered = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let base = crate::test_server::serve(move |request| {
                if !request.path.starts_with("/api/states/") {
                    return Reply::json("404 Not Found", &json!({}));
                }
                match answered.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                    0 => Reply::json("200 OK", &json!({ "state": "locked" })),
                    1 => Reply::json("500 Internal Server Error", &json!({ "message": "no" })),
                    _ => Reply::Hang,
                }
            })
            .await;
            let client = crate::http::client_without_redirects().unwrap();
            tokio::time::timeout(
                std::time::Duration::from_secs(3),
                read_all(
                    &client,
                    &base,
                    TOKEN,
                    &entities,
                    &[Read::Body, Read::Closures],
                ),
            )
            .await
        });
        let read = read.expect("the reading waited on the stalled reads");
        assert!(read.is_err(), "{read:?}");
    }

    /// The volume asked is the one `tesla_fleet` sets, whatever maximum the
    /// car says (it truncates `level × max`).
    #[test]
    fn the_volume_asked_is_the_volume_set() {
        for volume in 0..=10 {
            let level = volume_level(f64::from(volume));
            for max in [10.333_333, 11.0] {
                // Up to 2026.12: truncated.
                #[allow(clippy::cast_possible_truncation)]
                let set = (level * max) as i32;
                assert_eq!(set, volume, "{volume} with a maximum of {max}");
            }
            // After it: sent as it is, with the maximum cars say.
            let sent = level * 10.333_333;
            assert!((sent - f64::from(volume)).abs() < 0.01, "{volume}: {sent}");
        }
        assert!(volume_level(0.0) == 0.0, "0 must mute");
    }

    /// Another integration's entry with a numeric `unique_id` (or other
    /// oddity) is skipped: the car's entities are still found.
    #[test]
    fn an_odd_registry_entry_is_skipped() {
        let result = json!([
            { "entity_id": "light.kitchen", "unique_id": 12345, "platform": "zwave" },
            "not an entry",
            { "entity_id": "lock.eel", "unique_id": format!("{VIN}-vehicle_state_locked"), "platform": "tesla_fleet" },
        ]);
        let entries = registry_entries(&result).unwrap();
        assert_eq!(entries.len(), 1);
        let by_key = car_entities(entries, VIN);
        assert_eq!(
            by_key.get("lock.vehicle_state_locked").map(String::as_str),
            Some("lock.eel")
        );
        assert!(registry_entries(&json!({})).is_err());
    }

    /// Both seats, the right one failing after the left was done: the
    /// error says the left changed.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_command_half_done_says_what_was_done() {
        use crate::test_server::Reply;
        let entities = Entities {
            entities: [
                (
                    "switch.climate_state_auto_seat_climate_left".to_string(),
                    "switch.eel_left".to_string(),
                ),
                (
                    "switch.climate_state_auto_seat_climate_right".to_string(),
                    "switch.eel_right".to_string(),
                ),
            ]
            .into(),
            celsius: true,
        };
        let done = rt::test_block_on(async {
            let base = crate::test_server::serve(|request| {
                if request.path.starts_with("/api/states/") {
                    Reply::json("200 OK", &json!({ "state": "off" }))
                } else if request.body.contains("eel_right") {
                    Reply::json("500 Internal Server Error", &json!({ "message": "broke" }))
                } else {
                    Reply::json("200 OK", &json!([]))
                }
            })
            .await;
            let client = crate::http::client_without_redirects().unwrap();
            run(
                &client,
                &base,
                TOKEN,
                &entities,
                cmd("auto-seat-and-climate"),
                &args(&["LR", "on"]),
            )
            .await
        });
        let Err(HaError::PartlyDone { done, error }) = done else {
            panic!("{done:?}");
        };
        assert_eq!(done, "switch.eel_left");
        assert!(matches!(*error, HaError::Status { status: 500, .. }));
    }

    /// The car woke: a failed reading after it does not make the wake a
    /// failure, nor does one that stalls hold the queue behind it.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_wake_is_done_though_the_reading_after_it_fails() {
        let entities = Entities {
            entities: [
                ("button.wake".to_string(), "button.eel_sveglia".to_string()),
                (
                    "lock.vehicle_state_locked".to_string(),
                    "lock.eel_serratura".to_string(),
                ),
            ]
            .into(),
            celsius: true,
        };
        for how in [REFRESH_FAILS, REFRESH_STALLS] {
            let (woke, received) = rt::test_block_on(async {
                let (base, received) = fake_home_assistant(how).await;
                let client = crate::http::client().unwrap();
                let woke = tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    run(&client, &base, TOKEN, &entities, cmd("wake"), &[]),
                )
                .await
                .expect("the wake waited on its reading");
                let log = received.lock().unwrap().clone();
                (woke, log)
            });
            assert!(woke.is_ok(), "{how}: {woke:?}");
            assert!(received
                .last()
                .is_some_and(|r| r.path.ends_with("/update_entity")));
        }
    }

    /// A Wake whose press fails says so alone: the reading before it
    /// changed nothing in the car, so it is not said done before it.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_failed_wake_is_not_said_partly_done() {
        use crate::test_server::Reply;
        let entities = Entities {
            entities: [
                ("button.wake", "button.eel_wake"),
                ("lock.vehicle_state_locked", "lock.eel_lock"),
            ]
            .map(|(key, id)| (key.to_string(), id.to_string()))
            .into(),
            celsius: true,
        };
        let woke = rt::test_block_on(async {
            let base = crate::test_server::serve(|request| {
                if request.path.starts_with("/api/states/") {
                    Reply::json("200 OK", &json!({ "state": "unknown" }))
                } else if request.path.ends_with("/update_entity") {
                    Reply::json("200 OK", &json!([]))
                } else {
                    Reply::json("500 Internal Server Error", &json!({ "message": "no" }))
                }
            })
            .await;
            let client = crate::http::client_without_redirects().unwrap();
            run(&client, &base, TOKEN, &entities, cmd("wake"), &[]).await
        });
        assert!(matches!(woke, Err(HaError::Status { .. })), "{woke:?}");
    }

    /// An address that sends the request to another (whose answer is Home
    /// Assistant's) never gets the token there: the car is not looked for.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_redirect_elsewhere_never_takes_the_token() {
        use crate::test_server::Reply;
        let (found, received) = rt::test_block_on(async {
            let (elsewhere, received) = fake_home_assistant("200 OK").await;
            let address = crate::test_server::serve(move |request| {
                Reply::text("307 Temporary Redirect", "")
                    .with("location", format!("{elsewhere}{}", request.path))
            })
            .await;
            let found = discover(
                &crate::http::client_without_redirects().unwrap(),
                &address,
                TOKEN,
                VIN,
            )
            .await;
            let log = received.lock().unwrap().clone();
            (found, log)
        });
        assert!(matches!(found, Err(HaError::Redirected(_))), "{found:?}");
        assert!(received
            .iter()
            .all(|r| r.path == "/api/config" && !r.authorization.contains(TOKEN)));
    }

    /// An http address moved to https on its host is said as such, the
    /// token not sent: connect with that one.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn an_address_moved_to_https_is_said() {
        use crate::test_server::Reply;
        let found = rt::test_block_on(async {
            let address = crate::test_server::serve(|request| {
                Reply::text("301 Moved Permanently", "").with(
                    "location",
                    format!("https://127.0.0.1:8443{}", request.path),
                )
            })
            .await;
            discover(
                &crate::http::client_without_redirects().unwrap(),
                &address,
                TOKEN,
                VIN,
            )
            .await
        });
        assert!(
            matches!(&found, Err(HaError::UseHttps(at)) if at == "https://127.0.0.1:8443"),
            "{found:?}"
        );
    }

    /// A request that fails says why, not reqwest's "error sending request
    /// for url".
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_failed_connection_says_why() {
        let error = rt::test_block_on(async {
            // A port nothing listens on.
            let base = crate::test_server::dead_address().await;
            let entities = Entities {
                entities: [("button.honk".to_string(), "button.eel_clacson".to_string())].into(),
                celsius: true,
            };
            run(
                &crate::http::client().unwrap(),
                &base,
                TOKEN,
                &entities,
                cmd("honk"),
                &[],
            )
            .await
        })
        .unwrap_err()
        .to_string();
        assert!(
            error.starts_with("Home Assistant cannot be reached: "),
            "{error}"
        );
        assert!(!error.contains("error sending request"), "{error}");
        assert!(error.to_lowercase().contains("refused"), "{error}");
    }

    /// The charging switch is found by its own unique ID, as `tesla_fleet`'s
    /// switch.py gives it (`<VIN>-charge_state_user_charge_enable_request`,
    /// 2025.1 to 2026.12), not by the sensor's key it describes.
    #[test]
    fn the_charging_switch_is_found_by_its_unique_id() {
        let entry = |entity_id: &str, key: &str| RegistryEntry {
            entity_id: entity_id.into(),
            unique_id: Some(format!("{VIN}-{key}")),
            platform: "tesla_fleet".into(),
            disabled_by: None,
        };
        let kept = car_entities(
            vec![
                entry("sensor.eel_charging", "charge_state_charging_state"),
                entry(
                    "switch.eel_charge",
                    "charge_state_user_charge_enable_request",
                ),
            ],
            VIN,
        );
        assert_eq!(
            kept["sensor.charge_state_charging_state"],
            "sensor.eel_charging"
        );
        assert_eq!(
            kept["switch.charge_state_user_charge_enable_request"],
            "switch.eel_charge"
        );
        // Start and Stop Charging call that switch, and so can go there.
        for command in ["charging-start", "charging-stop"] {
            let call = &plan(cmd(command), &[], true).unwrap()[0];
            assert!(call.service.starts_with("switch."), "{call:?}");
            assert!(supports(&kept, true, cmd(command), &[]), "{command}");
        }
    }

    /// Only what the car's entities can do goes through Home Assistant:
    /// with telemetry alone, its readings do, but a command goes another
    /// way; with no entities (another car's were cleared), nothing does.
    #[test]
    fn only_what_the_entities_can_do_goes_there() {
        let telemetry = Entities {
            entities: [("telemetry.binary_sensor.lock", "binary_sensor.eel_lock")]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            celsius: true,
        };
        assert!(supports(
            &telemetry.entities,
            telemetry.celsius,
            cmd("body-controller-state"),
            &[]
        ));
        assert!(!supports(
            &telemetry.entities,
            telemetry.celsius,
            cmd("unlock"),
            &[]
        ));
        assert!(!supports(
            &telemetry.entities,
            telemetry.celsius,
            cmd("seat-heater"),
            &[]
        ));
        let fleet = read_entities(true);
        assert!(supports(&fleet.entities, fleet.celsius, cmd("unlock"), &[]));
        // No horn entity.
        assert!(!supports(&fleet.entities, fleet.celsius, cmd("honk"), &[]));
        let none = Entities::default();
        assert!(!supports(&none.entities, none.celsius, cmd("unlock"), &[]));
        assert!(!supports(
            &none.entities,
            none.celsius,
            cmd("state"),
            &["charge".into()]
        ));
    }

    fn read_entities(celsius: bool) -> Entities {
        Entities {
            entities: [
                ("lock.vehicle_state_locked", "lock.eel_serratura"),
                ("cover.vehicle_state_rt", "cover.eel_bagagliaio"),
                ("cover.windows", "cover.eel_finestrini"),
                ("sensor.charge_state_battery_level", "sensor.eel_batteria"),
                ("sensor.charge_state_charging_state", "sensor.eel_ricarica"),
                (
                    "cover.charge_state_charge_port_door_open",
                    "cover.eel_sportello",
                ),
                ("number.charge_state_charge_limit_soc", "number.eel_limite"),
                (
                    "number.charge_state_charge_current_request",
                    "number.eel_corrente",
                ),
                ("sensor.climate_state_inside_temp", "sensor.eel_interno"),
                ("climate.driver_temp", "climate.eel_clima"),
            ]
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
            celsius,
        }
    }

    /// The dashboard's reads, answered from Home Assistant's states in the
    /// shape of the car's replies (the same strings are parsed by
    /// `VehicleState.js` in `app/tests/homeassistant_status_test.cjs`). What
    /// Home Assistant does not know now is left out.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn status_reads_come_from_home_assistants_states() {
        let replies = rt::test_block_on(async {
            let (base, _) = fake_home_assistant("200 OK").await;
            let client = crate::http::client().unwrap();
            let entities = read_entities(false);
            let mut replies = Vec::new();
            for what in [Read::Body, Read::Closures, Read::Climate, Read::Charge] {
                replies.push(read(&client, &base, TOKEN, &entities, what).await.unwrap());
            }
            replies
        });
        let parsed: Vec<Value> = replies
            .iter()
            .map(|r| serde_json::from_str(r).unwrap())
            .collect();
        assert_eq!(
            parsed[0],
            json!({ "vehicleLockState": "VEHICLELOCKSTATE_LOCKED", "closureStatuses": { "rearTrunk": "CLOSURESTATE_OPEN" } })
        );
        assert_eq!(
            parsed[1],
            json!({ "closuresState": { "locked": true, "doorOpenTrunkRear": true,
                "windowOpenDriverFront": false, "windowOpenPassengerFront": false,
                "windowOpenDriverRear": false, "windowOpenPassengerRear": false } })
        );
        // Home Assistant in Fahrenheit: 71.6 °F inside, set to 69.8 °F.
        let climate = &parsed[2]["climateState"];
        assert!((climate["insideTempCelsius"].as_f64().unwrap() - 22.0).abs() < 1e-9);
        assert!((climate["driverTempSetting"].as_f64().unwrap() - 21.0).abs() < 1e-9);
        assert_eq!(climate["isClimateOn"], true);
        // The current is unavailable: left out.
        assert_eq!(
            parsed[3],
            json!({ "chargeState": { "batteryLevel": 78.0, "chargingState": { "Charging": {} },
                    "chargePortDoorOpen": true, "chargeLimitSoc": 80.0 } })
        );
        assert_eq!(
            read_plan(cmd("state"), &["Charge".into()]),
            Some(Read::Charge)
        );
        assert_eq!(read_plan(cmd("state"), &["location".into()]), None);
        let entities = read_entities(true);
        assert!(
            supports(
                &entities.entities,
                entities.celsius,
                cmd("body-controller-state"),
                &[]
            ) && !supports(
                &entities.entities,
                entities.celsius,
                cmd("state"),
                &["drive".into()]
            )
        );
    }

    /// With Tesla Fleet Telemetry's entities, its readings win over Tesla
    /// Fleet's; what it does not know comes from Tesla Fleet.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn telemetry_readings_come_first() {
        let replies = rt::test_block_on(async {
            let (base, received) = fake_home_assistant("200 OK").await;
            let client = crate::http::client().unwrap();
            let mut entities = read_entities(false);
            for (key, entity) in [
                ("binary_sensor.lock", "binary_sensor.tel_lock"),
                ("binary_sensor.door_trunk", "binary_sensor.tel_trunk"),
                (
                    "binary_sensor.door_front_driver",
                    "binary_sensor.tel_door_fd",
                ),
                (
                    "binary_sensor.window_rear_driver",
                    "binary_sensor.tel_window_rd",
                ),
                (
                    "binary_sensor.window_front_driver",
                    "binary_sensor.tel_window_fd",
                ),
                ("sensor.inside_temperature", "sensor.tel_inside"),
                ("sensor.battery_level", "sensor.tel_battery"),
                ("sensor.charging_state", "sensor.tel_charging"),
                (
                    "binary_sensor.charge_port_door_open",
                    "binary_sensor.tel_port",
                ),
                ("sensor.charge_limit_soc", "sensor.tel_limit"),
                ("sensor.charge_amps", "sensor.tel_amps"),
            ] {
                entities
                    .entities
                    .insert(format!("{TELEMETRY}{key}"), entity.to_string());
            }
            let mut replies = Vec::new();
            for what in [Read::Body, Read::Closures, Read::Climate, Read::Charge] {
                received.lock().unwrap().clear();
                let reply = read(&client, &base, TOKEN, &entities, what).await.unwrap();
                replies.push(serde_json::from_str::<Value>(&reply).unwrap());
                // Each entity read once, ahead (`Reader::get` asserts none
                // is asked for after).
                let paths: Vec<String> = received
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|r| r.path.clone())
                    .collect();
                let mut once = paths.clone();
                once.sort();
                once.dedup();
                assert_eq!(once.len(), paths.len(), "{what:?}: {paths:?}");
            }
            replies
        });
        // Telemetry's lock sensor is on: unlocked.
        assert_eq!(
            replies[0],
            json!({ "vehicleLockState": "VEHICLELOCKSTATE_UNLOCKED", "closureStatuses": {
                "rearTrunk": "CLOSURESTATE_CLOSED", "frontDriverDoor": "CLOSURESTATE_CLOSED" } })
        );
        assert_eq!(
            replies[1],
            json!({ "closuresState": { "locked": false, "doorOpenTrunkRear": false,
                "windowOpenDriverFront": false, "windowOpenDriverRear": true } })
        );
        // Telemetry does not know the inside temperature now: Tesla Fleet's.
        let climate = &replies[2]["climateState"];
        assert!((climate["insideTempCelsius"].as_f64().unwrap() - 22.0).abs() < 1e-9);
        assert_eq!(climate["isClimateOn"], true);
        assert_eq!(
            replies[3],
            json!({ "chargeState": { "batteryLevel": 64.0, "chargingState": { "Complete": {} },
                    "chargePortDoorOpen": false, "chargeLimitSoc": 90.0, "chargingAmps": 16.0 } })
        );
    }

    /// Without the lock's state the closures reply leaves it out and keeps
    /// what is known: the dashboard keeps the lock reading it had.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn closures_without_the_lock_keep_the_windows() {
        let reply = rt::test_block_on(async {
            let (base, _) = fake_home_assistant("200 OK").await;
            let mut entities = read_entities(true);
            entities.entities.remove("lock.vehicle_state_locked");
            read(
                &crate::http::client().unwrap(),
                &base,
                TOKEN,
                &entities,
                Read::Closures,
            )
            .await
        })
        .unwrap();
        let reply: Value = serde_json::from_str(&reply).unwrap();
        assert!(reply["closuresState"].get("locked").is_none(), "{reply}");
        assert_eq!(reply["closuresState"]["windowOpenDriverFront"], false);
    }

    /// Home Assistant knows none of a reply's values (it has not read the
    /// car since it started): an error naming them, not an empty reply the
    /// dashboard would show as fresh.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn an_empty_reading_says_what_home_assistant_does_not_know() {
        let error = rt::test_block_on(async {
            let (base, _) = fake_home_assistant("200 OK").await;
            let entities = Entities {
                entities: [(
                    "lock.vehicle_state_locked".to_string(),
                    "lock.eel_sconosciuta".to_string(),
                )]
                .into(),
                celsius: true,
            };
            read(
                &crate::http::client().unwrap(),
                &base,
                TOKEN,
                &entities,
                Read::Body,
            )
            .await
        })
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Home Assistant has no reading of the car now (lock.eel_sconosciuta is unknown): it reads the car when the car is awake"
        );
    }

    /// The charging state, as the other readings: telemetry's first; a
    /// telemetry value no variant names, or its entity gone (disabled
    /// since the car was found), does not hide Tesla Fleet's.
    #[test]
    fn the_charging_state_is_telemetrys_first() {
        let telemetry = format!("{TELEMETRY}sensor.charging_state");
        let fleet = "sensor.charge_state_charging_state".to_string();
        let entities = Entities {
            entities: [
                (telemetry.clone(), "sensor.tel_charging".to_string()),
                (fleet.clone(), "sensor.eel_charging".to_string()),
            ]
            .into(),
            celsius: true,
        };
        let charging = |telemetry_state: Option<Value>, fleet_state: Value| {
            let reader = Reader {
                entities: &entities,
                states: [
                    (telemetry.clone(), telemetry_state),
                    (fleet.clone(), Some(fleet_state)),
                ]
                .into(),
                asked: None,
            };
            reader.charge()["chargeState"]["chargingState"].clone()
        };
        assert_eq!(
            charging(
                Some(json!({ "state": "charging" })),
                json!({ "state": "stopped" })
            ),
            json!({ "Charging": {} })
        );
        assert_eq!(
            charging(
                Some(json!({ "state": "warp_drive" })),
                json!({ "state": "complete" })
            ),
            json!({ "Complete": {} })
        );
        // No state: disabled since (Home Assistant answers 404).
        assert_eq!(
            charging(None, json!({ "state": "complete" })),
            json!({ "Complete": {} })
        );
    }

    /// A temperature sensor set to its own unit is read in it, not in
    /// Home Assistant's.
    #[test]
    fn a_sensor_in_its_own_unit_is_read_in_it() {
        let sensor =
            |unit: &str| json!({ "state": "68", "attributes": { "unit_of_measurement": unit } });
        assert!((sensor_celsius(68.0, Some(&sensor("°F")), true) - 20.0).abs() < 1e-9);
        assert!((sensor_celsius(20.0, Some(&sensor("°C")), false) - 20.0).abs() < 1e-9);
        assert!((sensor_celsius(68.0, Some(&json!({ "state": "68" })), false) - 20.0).abs() < 1e-9);
        assert!((sensor_celsius(20.0, None, true) - 20.0).abs() < 1e-9);
        // Home Assistant's third temperature unit.
        assert!((sensor_celsius(293.15, Some(&sensor("K")), true) - 20.0).abs() < 1e-9);
    }

    /// An entity Home Assistant no longer has (renamed since the car was
    /// found) is said as such, not blamed on a sleeping car.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_renamed_entity_is_not_blamed_on_a_sleeping_car() {
        let error = rt::test_block_on(async {
            let (base, _) = fake_home_assistant("200 OK").await;
            let entities = Entities {
                entities: [(
                    "lock.vehicle_state_locked".to_string(),
                    "lock.eel_renamed_since".to_string(),
                )]
                .into(),
                celsius: true,
            };
            read(
                &crate::http::client().unwrap(),
                &base,
                TOKEN,
                &entities,
                Read::Body,
            )
            .await
        })
        .unwrap_err();
        assert!(
            matches!(error, HaError::Gone(ref gone) if gone == "lock.eel_renamed_since"),
            "{error}"
        );
    }

    /// Out of Bluetooth range (no link), a command Home Assistant can do
    /// goes there, with the token connecting stored; one it cannot do still
    /// takes the Bluetooth path.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn core_sends_commands_through_home_assistant_out_of_range() {
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), VIN, crate::config::VinState::Paired);
        let received = rt::test_block_on(async {
            let (base, received) = fake_home_assistant("200 OK").await;
            assert_eq!(
                core.connect_home_assistant(&format!("{base}/"), TOKEN)
                    .await,
                Ok(crate::core::HomeAssistantConnected {
                    controls: 2,
                    readings: 1,
                    warning: None
                })
            );
            // Connecting again keeps the stored token when none is given.
            assert_eq!(
                core.connect_home_assistant(&format!("{base}/"), " ").await,
                Ok(crate::core::HomeAssistantConnected {
                    controls: 2,
                    readings: 1,
                    warning: None
                })
            );
            let outcome = core.run("unlock", &[]).await.unwrap();
            assert!(outcome.ok, "{}", outcome.stderr);
            let log = received.lock().unwrap().clone();
            log
        });
        let call = received.last().unwrap();
        assert_eq!(call.path, "/api/services/lock/unlock");
        assert_eq!(call.authorization, format!("Bearer {TOKEN}"));
        // Kept: the address without its trailing slash, the car's entities.
        let Some(crate::config::HomeAssistant {
            url,
            found: Entities { entities, celsius },
        }) = core.remote().home_assistant
        else {
            panic!("not set up")
        };
        assert!(!url.ends_with('/') && celsius);
        assert_eq!(entities["lock.vehicle_state_locked"], "lock.eel_serratura");
        // Not through Home Assistant: the key list is Bluetooth only.
        assert!(!core.through_home_assistant(cmd("list-keys"), &[]));
        // Turned off, nothing goes there, but it is kept for turning it
        // back on without connecting again.
        core.set_remote(crate::config::RemoteMode::Off).unwrap();
        assert!(!core.through_home_assistant(cmd("unlock"), &[]));
        assert!(rt::test_block_on(core.home_assistant_token()).is_ok());
        core.set_remote(crate::config::RemoteMode::HomeAssistant)
            .unwrap();
        assert!(core.through_home_assistant(cmd("unlock"), &[]));
        // Forgotten: the token is out of the vault, and it can't be turned
        // on until connected again.
        rt::test_block_on(core.forget_home_assistant()).unwrap();
        assert!(!core.through_home_assistant(cmd("unlock"), &[]));
        assert_eq!(core.remote(), crate::config::Remote::default());
        assert!(rt::test_block_on(core.home_assistant_token()).is_err());
        let reopened = crate::core::Core::new(dir.path(), None).unwrap();
        assert!(rt::test_block_on(reopened.home_assistant_token()).is_err());
        assert!(core
            .set_remote(crate::config::RemoteMode::HomeAssistant)
            .is_err());
        // Forgetting again is not an error.
        rt::test_block_on(core.forget_home_assistant()).unwrap();
    }

    /// A service call Home Assistant read but never answered may have been
    /// carried out: said so, rather than "cannot be reached", and Home
    /// Assistant is not taken as down (the status read after it goes on).
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_command_whose_answer_was_lost_is_uncertain() {
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), VIN, crate::config::VinState::Paired);
        rt::test_block_on(async {
            let (base, received) = fake_home_assistant(super::testing::SERVICES_DROP).await;
            core.connect_home_assistant(&base, TOKEN).await.unwrap();
            let outcome = core.run("unlock", &[]).await.unwrap();
            assert!(!outcome.ok);
            assert!(
                outcome
                    .stderr
                    .starts_with("Home Assistant did not say how it went"),
                "{}",
                outcome.stderr
            );
            assert!(received
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.path == "/api/services/lock/unlock"));
            let read = core.run("body-controller-state", &[]).await.unwrap();
            assert!(read.ok, "{}", read.stderr);
        });
    }

    /// Locks through a server answering the lock's state with `state` (or
    /// 404 when `None`) and the service call with `answer`: what `run`
    /// says, and whether the call was sent.
    fn lock_through(
        state: Option<&'static str>,
        answer: fn() -> crate::test_server::Reply,
    ) -> (Result<(), HaError>, bool) {
        use crate::test_server::Reply;
        let entities = Entities {
            entities: BTreeMap::from([(
                "lock.vehicle_state_locked".to_string(),
                "lock.eel_serratura".to_string(),
            )]),
            celsius: true,
        };
        let called = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = std::sync::Arc::clone(&called);
        let done = rt::test_block_on(async move {
            let base = crate::test_server::serve(move |request| {
                if request.path.starts_with("/api/states/") {
                    return match state {
                        Some(state) => Reply::json("200 OK", &json!({ "state": state })),
                        None => {
                            Reply::json("404 Not Found", &json!({ "message": "Entity not found." }))
                        }
                    };
                }
                if request.path.starts_with("/api/services/") {
                    seen.store(true, std::sync::atomic::Ordering::SeqCst);
                    return answer();
                }
                // Where a redirect points: a login page.
                Reply::text("200 OK", "<html>log in</html>")
            })
            .await;
            run(
                &crate::http::client_without_redirects().unwrap(),
                &base,
                TOKEN,
                &entities,
                cmd("lock"),
                &[],
            )
            .await
        });
        (done, called.load(std::sync::atomic::Ordering::SeqCst))
    }

    /// Home Assistant skips an entity it does not have or cannot reach,
    /// and still answers 200: neither is taken as done, nor sent. Unknown
    /// is fine (a button's state, a sleeping car's).
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_command_on_an_entity_gone_or_unavailable_is_not_done() {
        use crate::test_server::Reply;
        let empty = || Reply::json("200 OK", &json!([]));
        let (done, called) = lock_through(Some("unavailable"), empty);
        assert!(matches!(done, Err(HaError::Unavailable(_))), "{done:?}");
        assert!(!called);
        let (done, called) = lock_through(None, empty);
        assert!(matches!(done, Err(HaError::Gone(_))), "{done:?}");
        assert!(!called);
        let (done, called) = lock_through(Some("unknown"), empty);
        assert!(done.is_ok() && called, "{done:?}");
    }

    /// Something else answering for Home Assistant is no success: a
    /// redirect (a captive portal, a login proxy) is not followed, and an
    /// answer that is not the list of states changed is not taken as done.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_command_answered_by_something_else_is_not_done() {
        use crate::test_server::Reply;
        let (done, _) = lock_through(Some("locked"), || {
            Reply::text("302 Found", "").with("location", "/login")
        });
        assert!(
            // Where it pointed, resolved against the address typed.
            matches!(done, Err(HaError::Redirected(ref to)) if to.ends_with("/login") && to.starts_with("http://127.0.0.1:")),
            "{done:?}"
        );
        // Moved to https on the same host: said so, as connecting says it.
        let (done, _) = lock_through(Some("locked"), || {
            Reply::text("301 Moved Permanently", "").with("location", "https://127.0.0.1/")
        });
        assert!(matches!(done, Err(HaError::UseHttps(_))), "{done:?}");
        let (done, _) = lock_through(Some("locked"), || {
            Reply::text("200 OK", "<html>log in</html>")
        });
        assert!(matches!(done, Err(HaError::Uncertain(_))), "{done:?}");
        // A proxy that stopped waiting: Home Assistant may still run it.
        let (done, _) = lock_through(Some("locked"), || Reply::text("502 Bad Gateway", ""));
        assert!(matches!(done, Err(HaError::Uncertain(_))), "{done:?}");
        let (done, _) = lock_through(Some("locked"), || Reply::text("504 Gateway Timeout", ""));
        assert!(matches!(done, Err(HaError::Uncertain(_))), "{done:?}");
        // Home Assistant's own failure stays one.
        let (done, _) = lock_through(Some("locked"), || {
            Reply::json("500 Internal Server Error", &json!({"message": "broke"}))
        });
        assert!(
            matches!(done, Err(HaError::Status { status: 500, .. })),
            "{done:?}"
        );
    }

    /// Another car's entities never take this one's commands: a new VIN
    /// clears them, and commands go another way until Home Assistant is
    /// connected again.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_new_vin_drops_the_old_cars_entities() {
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), VIN, crate::config::VinState::Paired);
        rt::test_block_on(async {
            let (base, _) = fake_home_assistant("200 OK").await;
            core.connect_home_assistant(&base, TOKEN).await.unwrap();
            assert!(core.through_home_assistant(cmd("unlock"), &[]));
            core.set_config("5YJ3E1EA0PF100010", "", "phone", 20, 5)
                .await
                .unwrap();
        });
        assert!(!core.through_home_assistant(cmd("unlock"), &[]));
        assert!(!core.through_home_assistant(cmd("body-controller-state"), &[]));
        let ha = core.remote().home_assistant.unwrap();
        assert!(ha.found.entities.is_empty(), "{:?}", ha.found.entities);
    }

    /// An address is given whole; the saved token goes only to the server
    /// it was saved for, never to another host, port or scheme typed in.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn the_saved_token_goes_to_its_own_server_only() {
        assert_eq!(
            origin("http://192.168.1.5:8123/").as_deref(),
            Some("http://192.168.1.5:8123")
        );
        assert_eq!(
            origin("https://ha.example.com").as_deref(),
            Some("https://ha.example.com")
        );
        for bad in [
            "192.168.1.5:8123",
            "homeassistant.local:8123",
            "ftp://ha.local",
            "",
        ] {
            assert_eq!(origin(bad), None, "{bad}");
        }
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), VIN, crate::config::VinState::Paired);
        let (other_port, plain, no_scheme) = rt::test_block_on(async {
            let (base, _) = fake_home_assistant("200 OK").await;
            core.connect_home_assistant(&base, TOKEN).await.unwrap();
            let other_port = core.connect_home_assistant("http://127.0.0.1:1", " ").await;
            let plain = core
                .connect_home_assistant(&base.replace("http://", "https://"), "")
                .await;
            let no_scheme = core
                .connect_home_assistant(base.trim_start_matches("http://"), TOKEN)
                .await;
            (other_port, plain, no_scheme)
        });
        for refused in [other_port, plain] {
            assert!(
                refused.as_ref().unwrap_err().contains("new address"),
                "{refused:?}"
            );
        }
        assert!(no_scheme.unwrap_err().contains("not an address"));
    }

    /// Connecting again with the saved token leaves it alone: a store
    /// deletes the secret before writing it.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn connecting_again_keeps_the_saved_token_untouched() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), VIN, crate::config::VinState::Paired);
        let saved = dir.path().join("test-vault-home_assistant_token");
        let before = rt::test_block_on(async {
            let (base, _) = fake_home_assistant("200 OK").await;
            core.connect_home_assistant(&base, TOKEN).await.unwrap();
            let before = std::fs::read_to_string(&saved).unwrap();
            // Written again, it would fail now.
            std::fs::set_permissions(&saved, std::fs::Permissions::from_mode(0o400)).unwrap();
            core.connect_home_assistant(&base, " ").await.unwrap();
            before
        });
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), before);
    }

    /// A connection to a new address whose settings are not saved: its
    /// token, stored, is for the new address (`bound.rs`), and a command to
    /// the address before refuses it, sending nothing there.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_connection_not_saved_never_sends_its_token_to_the_address_before() {
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), VIN, crate::config::VinState::Paired);
        let config = dir.path().join("config.json");
        let (failed, honk, old) = rt::test_block_on(async {
            let (old, old_received) = fake_home_assistant("200 OK").await;
            let (new, _) = fake_home_assistant("200 OK").await;
            core.connect_home_assistant(&old, TOKEN).await.unwrap();
            // The configuration can no longer be written.
            std::fs::remove_file(&config).unwrap();
            std::fs::create_dir_all(config.join("in-the-way")).unwrap();
            let failed = core.connect_home_assistant(&new, TOKEN).await;
            old_received.lock().unwrap().clear();
            let honk = core.run("honk", &[]).await.unwrap();
            (failed, honk, old_received)
        });
        assert!(failed.unwrap_err().contains("connect again"));
        assert!(!honk.ok);
        assert!(honk.stderr.contains("another address"), "{}", honk.stderr);
        assert!(old.lock().unwrap().is_empty(), "sent to the address before");
    }

    /// A new token the vault refuses is used from memory and saved at its
    /// next use: the connection is not lost to it.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_token_the_vault_refuses_is_kept_until_saved() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), VIN, crate::config::VinState::Paired);
        let saved = dir.path().join("test-vault-home_assistant_token");
        std::fs::write(&saved, "old-token").unwrap();
        std::fs::set_permissions(&saved, std::fs::Permissions::from_mode(0o400)).unwrap();
        rt::test_block_on(async {
            let (base, _) = fake_home_assistant("200 OK").await;
            core.connect_home_assistant(&base, TOKEN).await.unwrap();
            assert!(core.run("honk", &[]).await.unwrap().ok);
            std::fs::set_permissions(&saved, std::fs::Permissions::from_mode(0o600)).unwrap();
            core.end_secret_pauses().await;
            assert!(core.run("honk", &[]).await.unwrap().ok);
        });
        assert!(std::fs::read_to_string(&saved).unwrap().contains(TOKEN));
    }

    /// A token an earlier version saved, bare: taken as the saved address's
    /// (its rollback kept them together), and stored bound to it.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_token_saved_before_is_kept_and_bound() {
        let dir = tempfile::tempdir().unwrap();
        let saved = dir.path().join("test-vault-home_assistant_token");
        let core =
            crate::core::testing::fake_core(dir.path(), VIN, crate::config::VinState::Paired);
        let base = rt::test_block_on(async {
            let (base, _) = fake_home_assistant("200 OK").await;
            core.connect_home_assistant(&base, TOKEN).await.unwrap();
            base
        });
        drop(core);
        std::fs::write(&saved, TOKEN).unwrap();
        let reopened = crate::core::Core::new(dir.path(), None).unwrap();
        let honk = rt::test_block_on(reopened.run("honk", &[])).unwrap();
        assert!(honk.ok, "{}", honk.stderr);
        let stored = std::fs::read_to_string(&saved).unwrap();
        assert!(stored.contains(&base) && stored.contains(TOKEN), "{stored}");
    }

    /// A status read found to go through Home Assistant goes there, even
    /// if the phone key connected since: on the internet worker, a
    /// Bluetooth read cut short would drop the link.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_status_read_goes_the_way_found_for_it() {
        use crate::tesla_ble::fake;
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), VIN, crate::config::VinState::Paired);
        let (via_found, via_now) = rt::test_block_on(async {
            let (base, _) = fake_home_assistant("200 OK").await;
            core.connect_home_assistant(&base, TOKEN).await.unwrap();
            core.start_phone_key().await.unwrap();
            fake::observe_target(VIN, fake::ObservationKind::Advertisement, 0, 7, 0);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while !core.phone_key_linked() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the phone key never linked"
                );
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            let cut = tokio_util::sync::CancellationToken::new();
            let found = core
                .read_status(core.vin(), &cut, Some(crate::core::Route::HomeAssistant))
                .await;
            let now = core.read_status(core.vin(), &cut, None).await;
            core.stop_phone_key().await;
            (found.via, now.via)
        });
        assert_eq!(via_found, "home_assistant");
        // Decided now, it would have been Bluetooth.
        assert_eq!(via_now, "");
    }

    /// A token the vault does not take is said: in use, but lost if the
    /// app quits before a later save works.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_token_the_vault_refuses_is_said() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), VIN, crate::config::VinState::Paired);
        let saved = dir.path().join("test-vault-home_assistant_token");
        let (first, second, third) = rt::test_block_on(async {
            let (base, _) = fake_home_assistant("200 OK").await;
            let first = core.connect_home_assistant(&base, TOKEN).await.unwrap();
            std::fs::set_permissions(&saved, std::fs::Permissions::from_mode(0o400)).unwrap();
            core.end_secret_pauses().await;
            // The token typed again: stored again.
            let second = core.connect_home_assistant(&base, TOKEN).await.unwrap();
            // Connected again with the token kept (none typed): still not
            // stored, still said.
            core.end_secret_pauses().await;
            let third = core.connect_home_assistant(&base, "").await.unwrap();
            (first, second, third)
        });
        assert!(
            third
                .warning
                .as_deref()
                .is_some_and(|w| w.contains("not stored yet")),
            "{third:?}"
        );
        assert_eq!(first.warning, None);
        assert!(
            second
                .warning
                .as_deref()
                .is_some_and(|w| w.contains("not stored yet")),
            "{second:?}"
        );
    }

    /// Quitting while Home Assistant is being searched for the car ends the
    /// connect at once, before it wrote anything: no token stored, no
    /// settings changed.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn quitting_cancels_a_connect_before_it_writes() {
        let dir = tempfile::tempdir().unwrap();
        let core = std::sync::Arc::new(crate::core::testing::fake_core(
            dir.path(),
            VIN,
            crate::config::VinState::Paired,
        ));
        let saved = dir.path().join("test-vault-home_assistant_token");
        let (connected, took) = rt::test_block_on(async {
            let (base, _) = fake_home_assistant(REGISTRY_STALLS).await;
            let quitting = {
                let core = std::sync::Arc::clone(&core);
                async move {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    core.cancel_session();
                }
            };
            let started = std::time::Instant::now();
            let (connected, ()) = tokio::join!(core.connect_home_assistant(&base, TOKEN), quitting);
            (connected, started.elapsed())
        });
        assert!(connected.unwrap_err().contains("quitting"));
        assert!(took < std::time::Duration::from_millis(900), "{took:?}");
        assert!(!saved.exists(), "a token was stored");
        assert!(core.remote().home_assistant.is_none());
    }

    /// An address copied from the browser, with the page's path: Home
    /// Assistant's origin is what is found and saved.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn an_address_with_a_path_is_saved_as_its_origin() {
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), VIN, crate::config::VinState::Paired);
        let base = rt::test_block_on(async {
            let (base, _) = fake_home_assistant("200 OK").await;
            core.connect_home_assistant(&format!("{base}/lovelace/0?edit=1"), TOKEN)
                .await
                .unwrap();
            base
        });
        assert_eq!(core.remote().home_assistant.unwrap().url, base);
    }

    /// The token is in the vault, not the config: a reopened core reads it
    /// from there.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn the_token_is_kept_in_the_vault() {
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), VIN, crate::config::VinState::Paired);
        let base = rt::test_block_on(async {
            let (base, _) = fake_home_assistant("200 OK").await;
            core.connect_home_assistant(&base, TOKEN).await.unwrap();
            base
        });
        let config = std::fs::read_to_string(dir.path().join("config.json")).unwrap();
        assert!(!config.contains(TOKEN), "the token is in config.json");
        drop(core);
        let reopened = crate::core::Core::new(dir.path(), None).unwrap();
        assert_eq!(
            *rt::test_block_on(reopened.home_assistant_token()).unwrap(),
            TOKEN
        );
        let _ = base;
    }

    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn home_assistants_error_is_passed_on() {
        let entities = Entities {
            entities: BTreeMap::from([(
                "button.honk".to_string(),
                "button.eel_clacson".to_string(),
            )]),
            celsius: true,
        };
        let error = rt::test_block_on(async {
            let (base, _) = fake_home_assistant("500 Internal Server Error").await;
            run(
                &crate::http::client().unwrap(),
                &base,
                TOKEN,
                &entities,
                cmd("honk"),
                &[],
            )
            .await
        })
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Home Assistant answered 500: Vehicle is offline"
        );
    }
}
