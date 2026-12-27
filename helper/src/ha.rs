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

const PLATFORM: &str = "tesla_fleet";
const TELEMETRY_PLATFORM: &str = "tesla_telemetry";
/// Telemetry entities' keys start with it, so they never meet `tesla_fleet`'s.
pub(crate) const TELEMETRY: &str = "telemetry.";

/// How long a service call may take: see `run`.
const COMMAND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);

/// What discovery found for one car: its entities by key, and whether Home
/// Assistant reads temperatures in Celsius (`Remote::HomeAssistant` keeps
/// both in the config).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Entities {
    pub(crate) by_key: BTreeMap<String, String>,
    pub(crate) celsius: bool,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum HaError {
    #[error("{0}")]
    Client(#[from] crate::http::ClientError),
    #[error("Home Assistant cannot be reached: {}", crate::http::cause(.0))]
    Http(#[from] reqwest::Error),
    #[error("Home Assistant cannot be reached: {0}")]
    WebSocket(#[from] reqwest_websocket::Error),
    #[error("Home Assistant refused the access token")]
    Token,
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

/// One service call: the entity's key, its service, and the call's data
/// (besides the entity).
#[derive(Debug, PartialEq)]
pub(crate) struct Call {
    key: &'static str,
    service: &'static str,
    data: Value,
    /// The entity's type, when not the service's own (`homeassistant.*`).
    entity: Option<&'static str>,
}

impl Call {
    fn new(key: &'static str, service: &'static str) -> Self {
        Self {
            key,
            service,
            data: json!({}),
            entity: None,
        }
    }

    /// Has the integration read the car now (its entities all share one
    /// reading, so updating one updates them all).
    fn refresh() -> Self {
        Self {
            entity: Some("lock"),
            ..Self::new("vehicle_state_locked", "homeassistant.update_entity")
        }
    }

    fn with(mut self, data: Value) -> Self {
        self.data = data;
        self
    }
}

fn on_off(value: Option<&String>) -> Result<bool, HaError> {
    match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("on" | "true") => Ok(true),
        Some("off" | "false") => Ok(false),
        _ => Err(HaError::Argument("expected on or off".into())),
    }
}

fn number(value: Option<&String>, suffix: &[char]) -> Result<f64, HaError> {
    value
        .map(|v| v.trim().trim_end_matches(suffix))
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .ok_or_else(|| HaError::Argument("expected a number".into()))
}

/// The service calls one of the app's commands (`CommandCatalog.js` ids and
/// arguments) takes, or `Unsupported` for what Home Assistant cannot do
/// (keys, schedules, state queries, ...). `celsius`: Home Assistant's unit.
#[expect(clippy::too_many_lines, reason = "one arm per command: a table")]
pub(crate) fn plan(command: &str, args: &[String], celsius: bool) -> Result<Vec<Call>, HaError> {
    let arg = |i: usize| args.get(i);
    let one = |call: Call| Ok(vec![call]);
    match command {
        "lock" => one(Call::new("vehicle_state_locked", "lock.lock")),
        "unlock" => one(Call::new("vehicle_state_locked", "lock.unlock")),
        "honk" => one(Call::new("honk", "button.press")),
        "flash-lights" => one(Call::new("flash_lights", "button.press")),
        // Then read it: the integration reads a woken car only at its next
        // poll, up to 10 minutes later, and the dashboard reads its cache.
        "wake" => Ok(vec![Call::new("wake", "button.press"), Call::refresh()]),
        "drive" => one(Call::new("enable_keyless_driving", "button.press")),
        "climate-on" => one(Call::new("driver_temp", "climate.turn_on")),
        "climate-off" => one(Call::new("driver_temp", "climate.turn_off")),
        "climate-set-temp" => {
            // The catalog sends Celsius, "21.5C".
            let c = number(arg(0), &['C', 'c'])?;
            let temperature = if celsius { c } else { c * 9.0 / 5.0 + 32.0 };
            one(Call::new("driver_temp", "climate.set_temperature")
                .with(json!({ "temperature": temperature })))
        }
        "charging-start" => one(Call::new("charge_state_charging_state", "switch.turn_on")),
        "charging-stop" => one(Call::new("charge_state_charging_state", "switch.turn_off")),
        "charge-port-open" => one(Call::new(
            "charge_state_charge_port_door_open",
            "cover.open_cover",
        )),
        "charge-port-close" => one(Call::new(
            "charge_state_charge_port_door_open",
            "cover.close_cover",
        )),
        "charging-set-limit" => one(
            Call::new("charge_state_charge_limit_soc", "number.set_value")
                .with(json!({ "value": number(arg(0), &[])? })),
        ),
        "charging-set-amps" => one(Call::new(
            "charge_state_charge_current_request",
            "number.set_value",
        )
        .with(json!({ "value": number(arg(0), &[])? }))),
        "trunk-open" => one(Call::new("vehicle_state_rt", "cover.open_cover")),
        "trunk-close" => one(Call::new("vehicle_state_rt", "cover.close_cover")),
        "frunk-open" => one(Call::new("vehicle_state_ft", "cover.open_cover")),
        "windows-vent" => one(Call::new("windows", "cover.open_cover")),
        "windows-close" => one(Call::new("windows", "cover.close_cover")),
        "sentry-mode" => one(Call::new(
            "vehicle_state_sentry_mode",
            if on_off(arg(0))? {
                "switch.turn_on"
            } else {
                "switch.turn_off"
            },
        )),
        "steering-wheel-heater" => one(Call::new(
            "climate_state_steering_wheel_heat_level",
            "select.select_option",
        )
        .with(json!({ "option": if on_off(arg(0))? { "high" } else { "off" } }))),
        "seat-heater" => {
            let key = match arg(0).map(|s| s.trim().to_ascii_lowercase()).as_deref() {
                Some("front-left") => "climate_state_seat_heater_left",
                Some("front-right") => "climate_state_seat_heater_right",
                Some("2nd-row-left") => "climate_state_seat_heater_rear_left",
                Some("2nd-row-center") => "climate_state_seat_heater_rear_center",
                Some("2nd-row-right") => "climate_state_seat_heater_rear_right",
                Some("3rd-row-left") => "climate_state_seat_heater_third_row_left",
                Some("3rd-row-right") => "climate_state_seat_heater_third_row_right",
                _ => return Err(HaError::Argument("unknown seat".into())),
            };
            let level = arg(1).map_or_else(String::new, |s| s.trim().to_ascii_lowercase());
            if !["off", "low", "medium", "high"].contains(&level.as_str()) {
                return Err(HaError::Argument("unknown heat level".into()));
            }
            one(Call::new(key, "select.select_option").with(json!({ "option": level })))
        }
        "auto-seat-and-climate" => {
            let positions = arg(0).map_or_else(String::new, |s| s.trim().to_ascii_uppercase());
            // Optional, on by default, as protocol_commands.rs reads it.
            let on = match arg(1).filter(|v| !v.trim().is_empty()) {
                Some(value) => on_off(Some(value))?,
                None => true,
            };
            let service = if on {
                "switch.turn_on"
            } else {
                "switch.turn_off"
            };
            let mut calls = Vec::new();
            if positions.contains('L') {
                calls.push(Call::new("climate_state_auto_seat_climate_left", service));
            }
            if positions.contains('R') {
                calls.push(Call::new("climate_state_auto_seat_climate_right", service));
            }
            if calls.is_empty() {
                return Err(HaError::Argument("expected L, R or LR".into()));
            }
            Ok(calls)
        }
        "media-toggle-playback" => one(Call::new("media", "media_player.media_play_pause")),
        "media-next-track" => one(Call::new("media", "media_player.media_next_track")),
        "media-previous-track" => one(Call::new("media", "media_player.media_previous_track")),
        "media-volume-up" => one(Call::new("media", "media_player.volume_up")),
        "media-volume-down" => one(Call::new("media", "media_player.volume_down")),
        "media-set-volume" => {
            // The integration's level is the volume over the car's maximum,
            // 11 unless the car says otherwise.
            let volume = number(arg(0), &[])?;
            one(Call::new("media", "media_player.volume_set")
                .with(json!({ "volume_level": (volume / 11.0).clamp(0.0, 1.0) })))
        }
        _ => Err(HaError::Unsupported),
    }
}

/// Whether `command` can go through Home Assistant at all: as service
/// calls, or as one of the dashboard's status reads.
pub(crate) fn supports(command: &str, args: &[String]) -> bool {
    !matches!(plan(command, &[], true), Err(HaError::Unsupported))
        || read_plan(command, args).is_some()
}

/// The dashboard's status reads (`VehicleState.js` `STATUS_LEGS`), answered
/// from Home Assistant's entity states in the shape the car's own replies
/// have, so the dashboard reads them the same way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Read {
    /// `body-controller-state`: the lock and the trunks.
    Body,
    /// `state closures`.
    Closures,
    /// `state climate`.
    Climate,
    /// `state charge`.
    Charge,
}

pub(crate) fn read_plan(command: &str, args: &[String]) -> Option<Read> {
    match (
        command,
        args.first()
            .map(|a| a.trim().to_ascii_lowercase())
            .as_deref(),
    ) {
        ("body-controller-state", _) => Some(Read::Body),
        ("state", Some("closures")) => Some(Read::Closures),
        ("state", Some("climate")) => Some(Read::Climate),
        ("state", Some("charge")) => Some(Read::Charge),
        _ => None,
    }
}

/// An entity's state and attributes, or `None` when Home Assistant does not
/// know it now (no such entity, `unavailable`, `unknown`); those are noted
/// in `unknown`, to say why a reply is empty.
async fn state(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    entities: &Entities,
    key: &str,
    unknown: &std::sync::Mutex<Vec<String>>,
) -> Result<Option<Value>, HaError> {
    let Some(entity_id) = entities.by_key.get(key) else {
        return Ok(None);
    };
    let response = client
        .get(endpoint(base, &format!("/api/states/{entity_id}")))
        .bearer_auth(token)
        .send()
        .await?;
    let status = response.status();
    let body = response.text().await?;
    if status == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !status.is_success() {
        return Err(status_error(status, &body));
    }
    let value: Value = serde_json::from_str(&body).map_err(|e| HaError::Protocol(e.to_string()))?;
    Ok(match value["state"].as_str() {
        None | Some("unavailable" | "unknown") => {
            crate::sync::lock(unknown).push(format!(
                "{entity_id} is {}",
                value["state"].as_str().unwrap_or("missing")
            ));
            None
        }
        Some(_) => Some(value),
    })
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

/// Home Assistant's temperature in Celsius, as the car's replies give it.
fn to_celsius(value: f64, celsius: bool) -> f64 {
    if celsius {
        value
    } else {
        (value - 32.0) * 5.0 / 9.0
    }
}

/// Puts `value` in `object` under `name` when it is known: a reading Home
/// Assistant does not have is left out, so the dashboard keeps what it had.
fn put(object: &mut serde_json::Map<String, Value>, name: &str, value: Option<Value>) {
    if let Some(value) = value {
        object.insert(name.into(), value);
    }
}

/// Reads entity states for one status reply.
struct Reader<'a> {
    client: &'a reqwest::Client,
    base: &'a str,
    token: &'a str,
    entities: &'a Entities,
    /// The entities Home Assistant does not know now.
    unknown: std::sync::Mutex<Vec<String>>,
}

impl Reader<'_> {
    async fn get(&self, key: &str) -> Result<Option<Value>, HaError> {
        state(
            self.client,
            self.base,
            self.token,
            self.entities,
            key,
            &self.unknown,
        )
        .await
    }

    /// Why a reply has nothing in it.
    fn no_reading(&self) -> HaError {
        let unknown = crate::sync::lock(&self.unknown);
        HaError::NoReading(if unknown.is_empty() {
            "no entities for it".into()
        } else {
            unknown.join(", ")
        })
    }

    async fn is(&self, key: &str, expected: &str) -> Result<Option<bool>, HaError> {
        Ok(state_is(self.get(key).await?.as_ref(), expected))
    }

    async fn number(&self, key: &str) -> Result<Option<Value>, HaError> {
        Ok(state_number(self.get(key).await?.as_ref()).map(|n| json!(n)))
    }

    /// A telemetry binary sensor: `on` or `off`, else unknown.
    async fn telemetry_on(&self, key: &str) -> Result<Option<bool>, HaError> {
        let value = self.get(&format!("{TELEMETRY}binary_sensor.{key}")).await?;
        Ok(match value.as_ref().and_then(|v| v["state"].as_str()) {
            Some("on") => Some(true),
            Some("off") => Some(false),
            _ => None,
        })
    }

    /// The telemetry sensor `key`, else the Tesla Fleet entity `fleet`.
    async fn number_of(&self, key: &str, fleet: &str) -> Result<Option<f64>, HaError> {
        let telemetry = self.get(&format!("{TELEMETRY}sensor.{key}")).await?;
        if let Some(number) = state_number(telemetry.as_ref()) {
            return Ok(Some(number));
        }
        Ok(state_number(self.get(fleet).await?.as_ref()))
    }

    async fn locked(&self) -> Result<Option<bool>, HaError> {
        // Telemetry's lock is a binary sensor of the lock class: on is
        // unlocked.
        if let Some(unlocked) = self.telemetry_on("lock").await? {
            return Ok(Some(!unlocked));
        }
        self.is("lock.vehicle_state_locked", "locked").await
    }

    /// Whether a closure is open: telemetry's binary sensor `key` (on is
    /// open), else the Tesla Fleet cover `fleet`.
    async fn open(&self, key: &str, fleet: &str) -> Result<Option<bool>, HaError> {
        if let Some(open) = self.telemetry_on(key).await? {
            return Ok(Some(open));
        }
        self.is(fleet, "open").await
    }

    async fn body(&self) -> Result<Value, HaError> {
        let mut object = serde_json::Map::new();
        put(
            &mut object,
            "vehicleLockState",
            self.locked().await?.map(|locked| {
                json!(if locked {
                    "VEHICLELOCKSTATE_LOCKED"
                } else {
                    "VEHICLELOCKSTATE_UNLOCKED"
                })
            }),
        );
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
            let open = self.open(key, fleet).await?;
            put(
                &mut closures,
                name,
                open.map(|open| {
                    json!(if open {
                        "CLOSURESTATE_OPEN"
                    } else {
                        "CLOSURESTATE_CLOSED"
                    })
                }),
            );
        }
        if !closures.is_empty() {
            object.insert("closureStatuses".into(), Value::Object(closures));
        }
        Ok(Value::Object(object))
    }

    async fn closures(&self) -> Result<Value, HaError> {
        // The dashboard reads a missing `locked` as unlocked: without it, no
        // reply.
        let Some(locked) = self.locked().await? else {
            return Err(self.no_reading());
        };
        let mut object = serde_json::Map::new();
        object.insert("locked".into(), json!(locked));
        put(
            &mut object,
            "doorOpenTrunkRear",
            self.open("door_trunk", "cover.vehicle_state_rt")
                .await?
                .map(Value::Bool),
        );
        // Telemetry has each window; Tesla Fleet's windows cover is open
        // when one is, which is what the dashboard needs.
        let mut windows = serde_json::Map::new();
        for (key, name) in [
            ("window_front_driver", "windowOpenDriverFront"),
            ("window_front_passenger", "windowOpenPassengerFront"),
            ("window_rear_driver", "windowOpenDriverRear"),
            ("window_rear_passenger", "windowOpenPassengerRear"),
        ] {
            put(
                &mut windows,
                name,
                self.telemetry_on(key).await?.map(Value::Bool),
            );
        }
        if windows.is_empty() {
            put(
                &mut windows,
                "windowOpenDriverFront",
                self.is("cover.windows", "open").await?.map(Value::Bool),
            );
        }
        object.extend(windows);
        Ok(json!({ "closuresState": object }))
    }

    async fn climate(&self) -> Result<Value, HaError> {
        let celsius = self.entities.celsius;
        let mut object = serde_json::Map::new();
        // Home Assistant gives temperatures in its own unit, whichever
        // integration reads them.
        let inside = self
            .number_of("inside_temperature", "sensor.climate_state_inside_temp")
            .await?;
        put(
            &mut object,
            "insideTempCelsius",
            inside.map(|t| json!(to_celsius(t, celsius))),
        );
        // Telemetry has no climate setting nor its state.
        let climate = self.get("climate.driver_temp").await?;
        let setting = climate
            .as_ref()
            .and_then(|c| c["attributes"]["temperature"].as_f64());
        put(
            &mut object,
            "driverTempSetting",
            setting.map(|t| json!(to_celsius(t, celsius))),
        );
        put(
            &mut object,
            "isClimateOn",
            state_is(climate.as_ref(), "off").map(|off| json!(!off)),
        );
        Ok(json!({ "climateState": object }))
    }

    async fn charge(&self) -> Result<Value, HaError> {
        let mut object = serde_json::Map::new();
        put(
            &mut object,
            "batteryLevel",
            self.number_of("battery_level", "sensor.charge_state_battery_level")
                .await?
                .map(|n| json!(n)),
        );
        // Both integrations name the car's ChargingState variants alike.
        let mut charging = self
            .get(&format!("{TELEMETRY}sensor.charging_state"))
            .await?;
        if charging.is_none() {
            charging = self.get("sensor.charge_state_charging_state").await?;
        }
        let variant = charging
            .as_ref()
            .and_then(|c| c["state"].as_str())
            .and_then(|s| match s {
                "starting" => Some("Starting"),
                "charging" => Some("Charging"),
                "stopped" => Some("Stopped"),
                "complete" => Some("Complete"),
                "disconnected" => Some("Disconnected"),
                "no_power" => Some("NoPower"),
                _ => None,
            });
        put(
            &mut object,
            "chargingState",
            variant.map(|v| json!({ v: {} })),
        );
        put(
            &mut object,
            "chargePortDoorOpen",
            self.open(
                "charge_port_door_open",
                "cover.charge_state_charge_port_door_open",
            )
            .await?
            .map(Value::Bool),
        );
        put(
            &mut object,
            "chargeLimitSoc",
            self.number_of("charge_limit_soc", "number.charge_state_charge_limit_soc")
                .await?
                .map(|n| json!(n)),
        );
        put(
            &mut object,
            "chargeCurrentRequest",
            self.number("number.charge_state_charge_current_request")
                .await?,
        );
        // Telemetry's is the current flowing, which the dashboard shows
        // when there is no setting (off in telemetry's options by default).
        put(
            &mut object,
            "chargingAmps",
            state_number(
                self.get(&format!("{TELEMETRY}sensor.charge_amps"))
                    .await?
                    .as_ref(),
            )
            .map(|n| json!(n)),
        );
        Ok(json!({ "chargeState": object }))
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
    let reader = Reader {
        client,
        base,
        token,
        entities,
        unknown: std::sync::Mutex::new(Vec::new()),
    };
    let reply = match what {
        Read::Body => reader.body().await?,
        Read::Closures => reader.closures().await?,
        Read::Climate => reader.climate().await?,
        Read::Charge => reader.charge().await?,
    };
    // Nothing known: not a reading. The dashboard would show an empty
    // reply as fresh.
    let empty = |v: &Value| v.as_object().is_some_and(serde_json::Map::is_empty);
    let inner = reply
        .as_object()
        .and_then(|o| (o.len() == 1).then(|| o.values().next()).flatten());
    if empty(&reply) || inner.is_some_and(empty) {
        return Err(reader.no_reading());
    }
    Ok(reply.to_string())
}

fn status_error(status: reqwest::StatusCode, body: &str) -> HaError {
    if status == reqwest::StatusCode::UNAUTHORIZED {
        return HaError::Token;
    }
    let message = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("message").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| body.chars().take(200).collect());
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
    command: &str,
    args: &[String],
) -> Result<(), HaError> {
    for call in plan(command, args, entities.celsius)? {
        let (domain, service) = call.service.split_once('.').unwrap_or(("", call.service));
        // The service's domain is its entity's type, but for Home
        // Assistant's own services.
        let entity_id = entities
            .by_key
            .get(&format!("{}.{}", call.entity.unwrap_or(domain), call.key))
            .ok_or_else(|| HaError::Missing(call.key.into()))?;
        let mut data = call.data;
        data["entity_id"] = json!(entity_id);
        let response = client
            .post(endpoint(base, &format!("/api/services/{domain}/{service}")))
            // Home Assistant answers once the service is done, and the
            // integration first wakes a sleeping car (up to 30 s, and its
            // calls to Tesla).
            .timeout(COMMAND_TIMEOUT)
            .bearer_auth(token)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(data.to_string())
            .send()
            .await?;
        let status = response.status();
        if !status.is_success() {
            return Err(status_error(
                status,
                &response.text().await.unwrap_or_default(),
            ));
        }
    }
    Ok(())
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
            // By type and key: a key may be two entities (the charging
            // sensor and the charging switch are both
            // charge_state_charging_state).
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

/// Finds `vin`'s Tesla Fleet entities in Home Assistant at `base`.
pub(crate) async fn discover(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    vin: &str,
) -> Result<Entities, HaError> {
    // The token is checked here first, with a plain answer when it is wrong.
    let response = client
        .get(endpoint(base, "/api/config"))
        .bearer_auth(token)
        .send()
        .await?;
    let status = response.status();
    let body = response.text().await?;
    if !status.is_success() {
        return Err(status_error(status, &body));
    }
    let config: Value =
        serde_json::from_str(&body).map_err(|e| HaError::Protocol(e.to_string()))?;
    let celsius = config["unit_system"]["temperature"].as_str() != Some("°F");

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
        return Err(HaError::Protocol(answer["error"]["message"].to_string()));
    }
    let entries: Vec<RegistryEntry> = serde_json::from_value(answer["result"].clone())
        .map_err(|e| HaError::Protocol(e.to_string()))?;
    let by_key = car_entities(entries, vin);
    if by_key.is_empty() {
        return Err(HaError::NoCar);
    }
    Ok(Entities { by_key, celsius })
}

/// A fake Home Assistant, for these tests and `Core`'s.
#[cfg(test)]
pub(crate) mod testing {
    use futures_util::StreamExt;
    use serde_json::{json, Value};
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    pub(crate) const VIN: &str = "5YJ3E1EA0PF100001";

    /// The entity states the fake Home Assistant serves.
    pub(crate) fn states() -> std::collections::BTreeMap<&'static str, Value> {
        let state = |state: &str| json!({ "state": state, "attributes": {} });
        [
            ("lock.eel_serratura", state("locked")),
            ("cover.eel_bagagliaio", state("open")),
            ("cover.eel_finestrini", state("closed")),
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

    /// A fake Home Assistant on a local port: `/api/config`, service calls
    /// (answered with `service_status`), and the WebSocket registry list.
    pub(crate) async fn fake_home_assistant(
        service_status: &'static str,
    ) -> (String, Arc<Mutex<Vec<Received>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let received = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&received);
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let log = Arc::clone(&log);
                tokio::spawn(async move {
                    let mut peeked = [0; 2048];
                    let n = stream.peek(&mut peeked).await.unwrap();
                    let head = String::from_utf8_lossy(&peeked[..n]).to_ascii_lowercase();
                    if head.contains("upgrade: websocket") {
                        registry(stream).await;
                    } else {
                        rest(stream, service_status, &log).await;
                    }
                });
            }
        });
        (base, received)
    }

    async fn registry(stream: tokio::net::TcpStream) {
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

    async fn rest(
        mut stream: tokio::net::TcpStream,
        service_status: &str,
        log: &Mutex<Vec<Received>>,
    ) {
        let mut request = Vec::new();
        let mut buffer = [0; 4096];
        let (head, body) = loop {
            let n = stream.read(&mut buffer).await.unwrap();
            request.extend_from_slice(&buffer[..n]);
            let text = String::from_utf8_lossy(&request).to_string();
            if let Some((head, body)) = text.split_once("\r\n\r\n") {
                let length = head
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|v| v.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                if body.len() >= length {
                    break (head.to_string(), body.to_string());
                }
            }
        };
        let path = head.split_whitespace().nth(1).unwrap().to_string();
        let authorization = head
            .lines()
            .find_map(|l| {
                l.strip_prefix("authorization: ")
                    .or_else(|| l.strip_prefix("Authorization: "))
            })
            .unwrap_or_default()
            .to_string();
        log.lock().unwrap().push(Received {
            path: path.clone(),
            authorization: authorization.clone(),
            body,
        });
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
        } else if service_status.starts_with("200") {
            ("200 OK", "[]".to_string())
        } else {
            (
                service_status,
                json!({ "message": "Vehicle is offline" }).to_string(),
            )
        };
        let reply = format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}",
            answer.len()
        );
        stream.write_all(reply.as_bytes()).await.unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rt;

    use super::testing::{fake_home_assistant, TOKEN, VIN};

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
        let plan = |cmd: &str, a: &[&str]| shown(&plan(cmd, &args(a), true).unwrap());
        assert_eq!(plan("unlock", &[]), ["vehicle_state_locked lock.unlock {}"]);
        assert_eq!(
            plan("frunk-open", &[]),
            ["vehicle_state_ft cover.open_cover {}"]
        );
        assert_eq!(plan("honk", &[]), ["honk button.press {}"]);
        assert_eq!(
            plan("charging-set-limit", &["80"]),
            [r#"charge_state_charge_limit_soc number.set_value {"value":80.0}"#]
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
            plan("media-set-volume", &["5.5"]),
            [r#"media media_player.volume_set {"volume_level":0.5}"#]
        );
        // Home Assistant in Fahrenheit: the catalog's Celsius converted.
        assert_eq!(
            shown(&super::plan("climate-set-temp", &args(&["20C"]), false).unwrap()),
            [r#"driver_temp climate.set_temperature {"temperature":68.0}"#]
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
        ] {
            assert!(
                matches!(plan(command, &[], true), Err(HaError::Unsupported)),
                "{command}"
            );
            assert!(!supports(command, &[]), "{command}");
        }
        assert!(
            supports("lock", &[])
                && supports("seat-heater", &[])
                && supports("climate-set-temp", &[])
        );
        for (command, a) in [
            ("charging-set-limit", vec!["many"]),
            ("seat-heater", vec!["roof", "low"]),
            ("seat-heater", vec!["front-left", "lukewarm"]),
            ("sentry-mode", vec!["maybe"]),
            ("auto-seat-and-climate", vec!["X"]),
        ] {
            assert!(
                matches!(plan(command, &args(&a), true), Err(HaError::Argument(_))),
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
                &crate::http::client().unwrap(),
                &format!("{base}/"),
                TOKEN,
                VIN,
            )
            .await
        })
        .unwrap();
        assert!(entities.celsius);
        assert_eq!(
            entities.by_key,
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
                &crate::http::client().unwrap(),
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
            discover(&crate::http::client().unwrap(), &base, "wrong", VIN).await
        })
        .unwrap_err();
        assert!(matches!(error, HaError::Token), "{error}");
    }

    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_command_calls_its_service_on_the_cars_entity() {
        let entities = Entities {
            by_key: BTreeMap::from([(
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
                "unlock",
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
                "frunk-open",
                &[],
            )
            .await
            .unwrap_err();
            assert!(
                matches!(error, HaError::Missing(ref key) if key == "vehicle_state_ft"),
                "{error}"
            );
            let log = received.lock().unwrap().clone();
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

    /// Wake then has Home Assistant read the car: it reads a woken car only
    /// at its next poll, up to 10 minutes later.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_wake_also_refreshes_home_assistants_reading() {
        let entities = Entities {
            by_key: [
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
                "wake",
                &[],
            )
            .await
            .unwrap();
            let log = received.lock().unwrap().clone();
            log
        });
        let calls: Vec<(String, Value)> = received
            .iter()
            .map(|r| (r.path.clone(), serde_json::from_str(&r.body).unwrap()))
            .collect();
        assert_eq!(
            calls,
            [
                (
                    "/api/services/button/press".to_string(),
                    json!({ "entity_id": "button.eel_sveglia" })
                ),
                (
                    "/api/services/homeassistant/update_entity".to_string(),
                    json!({ "entity_id": "lock.eel_serratura" })
                ),
            ]
        );
    }

    /// A request that fails says why, not reqwest's "error sending request
    /// for url".
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_failed_connection_says_why() {
        let error = rt::test_block_on(async {
            // A port nothing listens on.
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            drop(listener);
            let entities = Entities {
                by_key: [("button.honk".to_string(), "button.eel_clacson".to_string())].into(),
                celsius: true,
            };
            run(
                &crate::http::client().unwrap(),
                &base,
                TOKEN,
                &entities,
                "honk",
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

    /// A key two entities share (the charging sensor and switch) keeps both.
    #[test]
    fn entities_sharing_a_key_are_both_kept() {
        let entry = |entity_id: &str| RegistryEntry {
            entity_id: entity_id.into(),
            unique_id: Some(format!("{VIN}-charge_state_charging_state")),
            platform: "tesla_fleet".into(),
            disabled_by: None,
        };
        let kept = car_entities(
            vec![entry("sensor.eel_charging"), entry("switch.eel_charge")],
            VIN,
        );
        assert_eq!(
            kept["sensor.charge_state_charging_state"],
            "sensor.eel_charging"
        );
        assert_eq!(
            kept["switch.charge_state_charging_state"],
            "switch.eel_charge"
        );
        // Start Charging calls the switch, not the sensor.
        assert_eq!(
            plan("charging-start", &[], true).unwrap()[0].service,
            "switch.turn_on"
        );
    }

    fn read_entities(celsius: bool) -> Entities {
        Entities {
            by_key: [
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
            json!({ "closuresState": { "locked": true, "doorOpenTrunkRear": true, "windowOpenDriverFront": false } })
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
        assert_eq!(read_plan("state", &["Charge".into()]), Some(Read::Charge));
        assert_eq!(read_plan("state", &["location".into()]), None);
        assert!(supports("body-controller-state", &[]) && !supports("state", &["drive".into()]));
    }

    /// With Tesla Fleet Telemetry's entities, its readings win over Tesla
    /// Fleet's; what it does not know comes from Tesla Fleet.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn telemetry_readings_come_first() {
        let replies = rt::test_block_on(async {
            let (base, _) = fake_home_assistant("200 OK").await;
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
                    .by_key
                    .insert(format!("{TELEMETRY}{key}"), entity.to_string());
            }
            let mut replies = Vec::new();
            for what in [Read::Body, Read::Closures, Read::Climate, Read::Charge] {
                let reply = read(&client, &base, TOKEN, &entities, what).await.unwrap();
                replies.push(serde_json::from_str::<Value>(&reply).unwrap());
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

    /// Without the lock's state there is no closures reply: the dashboard
    /// would read a missing lock as unlocked.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn closures_need_the_lock() {
        let error = rt::test_block_on(async {
            let (base, _) = fake_home_assistant("200 OK").await;
            let mut entities = read_entities(true);
            entities.by_key.remove("lock.vehicle_state_locked");
            read(
                &crate::http::client().unwrap(),
                &base,
                TOKEN,
                &entities,
                Read::Closures,
            )
            .await
        })
        .unwrap_err();
        assert!(matches!(error, HaError::NoReading(_)), "{error}");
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
                by_key: [(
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
                Ok((2, 1))
            );
            // Connecting again keeps the stored token when none is given.
            assert_eq!(
                core.connect_home_assistant(&format!("{base}/"), " ").await,
                Ok((2, 1))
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
            entities,
            celsius,
        }) = core.remote().home_assistant
        else {
            panic!("not set up")
        };
        assert!(!url.ends_with('/') && celsius);
        assert_eq!(entities["lock.vehicle_state_locked"], "lock.eel_serratura");
        // Not through Home Assistant: the key list is Bluetooth only.
        assert!(!core.through_home_assistant("list-keys", &[]));
        // Turned off, nothing goes there, but it is kept for turning it
        // back on without connecting again.
        core.set_remote(crate::config::RemoteMode::Off).unwrap();
        assert!(!core.through_home_assistant("unlock", &[]));
        assert!(core.home_assistant_token().is_ok());
        core.set_remote(crate::config::RemoteMode::HomeAssistant)
            .unwrap();
        assert!(core.through_home_assistant("unlock", &[]));
        // Forgotten: the token is out of the vault, and it can't be turned
        // on until connected again.
        core.forget_home_assistant().unwrap();
        assert!(!core.through_home_assistant("unlock", &[]));
        assert_eq!(core.remote(), crate::config::Remote::default());
        assert!(core.home_assistant_token().is_err());
        assert!(crate::core::Core::new(dir.path(), None)
            .unwrap()
            .home_assistant_token()
            .is_err());
        assert!(core
            .set_remote(crate::config::RemoteMode::HomeAssistant)
            .is_err());
        // Forgetting again is not an error.
        core.forget_home_assistant().unwrap();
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
        assert_eq!(*reopened.home_assistant_token().unwrap(), TOKEN);
        let _ = base;
    }

    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn home_assistants_error_is_passed_on() {
        let entities = Entities {
            by_key: BTreeMap::from([("button.honk".to_string(), "button.eel_clacson".to_string())]),
            celsius: true,
        };
        let error = rt::test_block_on(async {
            let (base, _) = fake_home_assistant("500 Internal Server Error").await;
            run(
                &crate::http::client().unwrap(),
                &base,
                TOKEN,
                &entities,
                "honk",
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
