//! Tesla's Fleet API: commands through Tesla's servers when the car is out
//! of Bluetooth range, for those without Home Assistant.
//!
//! The user's own developer app (developer.tesla.com) logs them in: OAuth's
//! authorization code flow, with PKCE, in a web view inside `ElectricEel` that
//! catches the redirect (`FleetLoginPage.qml`), so nothing need be served at
//! the redirect address. The first exchange needs the app's client secret
//! (Tesla's only client authentication, `client_secret_post`); refreshing
//! needs only the client ID, so the secret is not kept.
//!
//! Refresh tokens are single use: each refresh answers a new one, saved
//! before the access token is used (the previous one stays valid 24 hours,
//! for a refresh whose answer was lost). One unused for 3 months expires:
//! then the user logs in again.
//!
//! Commands are signed with the phone key, as over Bluetooth: Tesla relays
//! a command signed by any key the car knows, not only the app's own.

use std::time::{Duration, Instant};

use serde::Deserialize;
use zeroize::Zeroizing;

use crate::config::Region;

/// Where the user logs in.
pub(crate) const AUTHORIZE_URL: &str = "https://auth.tesla.com/oauth2/v3/authorize";
/// Code exchange and refresh: Tesla asks for this host rather than
/// auth.tesla.com.
pub(crate) const TOKEN_URL: &str = "https://fleet-auth.prd.vn.cloud.tesla.com/oauth2/v3/token";
/// What `ElectricEel` asks for: a refresh token (`offline_access`), the car's
/// data and its commands, charging included.
pub(crate) const SCOPES: &str =
    "openid offline_access vehicle_device_data vehicle_cmds vehicle_charging_cmds";
/// An access token this close to expiring is refreshed first.
const MARGIN: Duration = Duration::from_mins(5);

#[derive(Debug, thiserror::Error)]
pub(crate) enum FleetError {
    #[error("{0}")]
    Client(#[from] crate::http::ClientError),
    #[error("Tesla cannot be reached: {}", crate::http::cause(.0))]
    Http(#[from] reqwest::Error),
    #[error("{0}")]
    Setup(String),
    #[error("the login did not finish: {0}")]
    Login(String),
    /// The refresh token expired (3 months unused), was replaced, or the
    /// password changed.
    #[error("the Tesla login has expired: log in again in Settings")]
    LoginRequired,
    #[error("Tesla answered {status}: {message}")]
    Status { status: u16, message: String },
    #[error("unexpected answer from Tesla: {0}")]
    Protocol(String),
    #[error("this car is not on the Tesla account that logged in")]
    NoCar,
}

impl Region {
    /// The Fleet API's base URL there, which is also the token's audience.
    pub(crate) fn base_url(self) -> &'static str {
        match self {
            Region::NorthAmerica => "https://fleet-api.prd.na.vn.cloud.tesla.com",
            Region::Europe => "https://fleet-api.prd.eu.vn.cloud.tesla.com",
        }
    }
}

/// A login under way: what the redirect must carry back, and what the code
/// exchange needs.
pub(crate) struct Login {
    pub(crate) client_id: String,
    pub(crate) client_secret: Zeroizing<String>,
    pub(crate) redirect_uri: String,
    pub(crate) region: Region,
    state: String,
    verifier: Zeroizing<String>,
}

/// `len` random bytes, as unpadded base64url.
fn random(len: usize) -> Result<String, FleetError> {
    use base64ct::Encoding;
    let mut bytes = Zeroizing::new(vec![0u8; len]);
    getrandom::fill(&mut bytes).map_err(|e| FleetError::Setup(e.to_string()))?;
    Ok(base64ct::Base64UrlUnpadded::encode_string(&bytes))
}

/// The redirect address `ElectricEel` catches: https, a host, no fragment.
fn valid_redirect(redirect_uri: &str) -> Result<(), FleetError> {
    let url = url::Url::parse(redirect_uri)
        .map_err(|_| FleetError::Setup("the redirect address is not an address".into()))?;
    if url.scheme() != "https"
        || url.host_str().is_none_or(str::is_empty)
        || url.fragment().is_some()
    {
        return Err(FleetError::Setup(
            "the redirect address must be an https address, as registered in the developer app"
                .into(),
        ));
    }
    Ok(())
}

impl Login {
    /// A new login and the address of Tesla's login page for it.
    pub(crate) fn start(
        client_id: &str,
        client_secret: &str,
        redirect_uri: &str,
        region: Region,
    ) -> Result<(Self, String), FleetError> {
        use base64ct::Encoding;
        use sha2::Digest;
        let client_id = client_id.trim();
        let client_secret = client_secret.trim();
        if client_id.is_empty() || client_secret.is_empty() {
            return Err(FleetError::Setup(
                "the client ID and secret are both needed".into(),
            ));
        }
        let redirect_uri = redirect_uri.trim();
        valid_redirect(redirect_uri)?;
        let login = Self {
            client_id: client_id.into(),
            client_secret: Zeroizing::new(client_secret.into()),
            // As typed: Tesla matches it against the registered one exactly,
            // and parsing would add a slash to a bare host.
            redirect_uri: redirect_uri.into(),
            region,
            state: random(24)?,
            verifier: Zeroizing::new(random(48)?),
        };
        let challenge = base64ct::Base64UrlUnpadded::encode_string(&sha2::Sha256::digest(
            login.verifier.as_bytes(),
        ));
        let mut url =
            url::Url::parse(AUTHORIZE_URL).map_err(|e| FleetError::Setup(e.to_string()))?;
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &login.client_id)
            .append_pair("redirect_uri", &login.redirect_uri)
            .append_pair("scope", SCOPES)
            .append_pair("state", &login.state)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256")
            // A user who once refused a scope is asked again.
            .append_pair("prompt_missing_scopes", "true");
        Ok((login, url.into()))
    }

    /// Whether the web view is at the redirect address: there it stops, and
    /// `code` reads the result.
    pub(crate) fn is_redirect(&self, url: &str) -> bool {
        let (Ok(at), Ok(redirect)) = (url::Url::parse(url), url::Url::parse(&self.redirect_uri))
        else {
            return false;
        };
        // As FleetLogin.js: a trailing slash or the path's case aside.
        let path = |u: &url::Url| u.path().trim_end_matches('/').to_lowercase();
        at.scheme() == redirect.scheme()
            && at.host_str() == redirect.host_str()
            && at.port_or_known_default() == redirect.port_or_known_default()
            && path(&at) == path(&redirect)
    }

    /// Where the web view stopped, for the log: no query values (the code
    /// is in there), only which of the answer's fields were present.
    pub(crate) fn describe(url: &str) -> String {
        let Ok(at) = url::Url::parse(url) else {
            return "not an address".into();
        };
        let fields: Vec<String> = at.query_pairs().map(|(k, _)| k.into_owned()).collect();
        format!(
            "{}://{}{} with {}",
            at.scheme(),
            at.host_str().unwrap_or_default(),
            at.path(),
            if fields.is_empty() {
                "no query".into()
            } else {
                fields.join(", ")
            }
        )
    }

    /// The authorization code in the redirect `url`, once its state is this
    /// login's (else it is not this login's answer).
    pub(crate) fn code(&self, url: &str) -> Result<Zeroizing<String>, FleetError> {
        if !self.is_redirect(url) {
            crate::keylog::log(
                "core",
                &format!("Tesla login stopped at {}", Self::describe(url)),
            );
            return Err(FleetError::Login(
                "Tesla did not send the login back".into(),
            ));
        }
        let url = url::Url::parse(url).map_err(|e| FleetError::Login(e.to_string()))?;
        let get = |name: &str| {
            url.query_pairs()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.into_owned())
        };
        if get("state").as_deref() != Some(self.state.as_str()) {
            return Err(FleetError::Login("the answer is not this login's".into()));
        }
        if let Some(error) = get("error") {
            let description = get("error_description").unwrap_or_default();
            return Err(FleetError::Login(if description.is_empty() {
                error
            } else {
                format!("{error}: {description}")
            }));
        }
        get("code")
            .filter(|code| !code.is_empty())
            .map(Zeroizing::new)
            .ok_or_else(|| FleetError::Login("Tesla sent no code".into()))
    }
}

/// An access token and when to refresh it.
pub(crate) struct Access {
    pub(crate) token: Zeroizing<String>,
    pub(crate) refresh_at: Instant,
}

impl Access {
    pub(crate) fn fresh(&self) -> bool {
        Instant::now() < self.refresh_at
    }
}

/// What a token request answers.
pub(crate) struct Tokens {
    pub(crate) access: Access,
    pub(crate) refresh: Zeroizing<String>,
}

#[derive(Deserialize)]
struct TokenReply {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
}

#[derive(Deserialize)]
struct ErrorReply {
    error: Option<String>,
    error_description: Option<String>,
}

async fn token_request(
    client: &reqwest::Client,
    token_url: &str,
    form: &[(&str, &str)],
) -> Result<Tokens, FleetError> {
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(form)
        .finish();
    let response = client
        .post(token_url)
        .header(
            reqwest::header::CONTENT_TYPE,
            "application/x-www-form-urlencoded",
        )
        .body(body)
        .send()
        .await?;
    let status = response.status();
    let text = Zeroizing::new(response.text().await?);
    if !status.is_success() {
        let reply: Option<ErrorReply> = serde_json::from_str(&text).ok();
        let error = reply
            .as_ref()
            .and_then(|r| r.error.clone())
            .unwrap_or_default();
        if error == "login_required" || error == "invalid_grant" {
            return Err(FleetError::LoginRequired);
        }
        let description = reply.and_then(|r| r.error_description).unwrap_or_default();
        return Err(FleetError::Status {
            status: status.as_u16(),
            message: [error, description]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(": "),
        });
    }
    let reply: TokenReply =
        serde_json::from_str(&text).map_err(|e| FleetError::Protocol(e.to_string()))?;
    let refresh = reply
        .refresh_token
        .filter(|t| !t.is_empty())
        .ok_or_else(|| {
            FleetError::Protocol("no refresh token: the login needs offline access".into())
        })?;
    // Not documented: 8 hours when absent, as Tesla gives now.
    let lifetime = Duration::from_secs(reply.expires_in.unwrap_or(8 * 3600));
    Ok(Tokens {
        access: Access {
            token: Zeroizing::new(reply.access_token),
            refresh_at: Instant::now() + lifetime.saturating_sub(MARGIN),
        },
        refresh: Zeroizing::new(refresh),
    })
}

/// Exchanges the login's code for the first tokens.
pub(crate) async fn exchange(
    client: &reqwest::Client,
    token_url: &str,
    login: &Login,
    code: &str,
) -> Result<Tokens, FleetError> {
    token_request(
        client,
        token_url,
        &[
            ("grant_type", "authorization_code"),
            ("client_id", &login.client_id),
            ("client_secret", &login.client_secret),
            ("code", code),
            ("code_verifier", &login.verifier),
            ("redirect_uri", &login.redirect_uri),
            ("audience", login.region.base_url()),
        ],
    )
    .await
}

/// New tokens for `refresh_token`, which is then spent.
pub(crate) async fn refresh(
    client: &reqwest::Client,
    token_url: &str,
    client_id: &str,
    refresh_token: &str,
) -> Result<Tokens, FleetError> {
    token_request(
        client,
        token_url,
        &[
            ("grant_type", "refresh_token"),
            ("client_id", client_id),
            ("refresh_token", refresh_token),
        ],
    )
    .await
}

/// Whether the account has the car `vin`: the list of its cars, which
/// reads Tesla's records and never wakes a car.
pub(crate) async fn has_car(
    client: &reqwest::Client,
    base: &str,
    access: &str,
    vin: &str,
) -> Result<(), FleetError> {
    #[derive(Deserialize)]
    struct Vehicle {
        vin: Option<String>,
    }
    #[derive(Deserialize)]
    struct Vehicles {
        response: Vec<Vehicle>,
    }
    let response = client
        .get(format!("{}/api/1/vehicles", base.trim_end_matches('/')))
        .bearer_auth(access)
        .send()
        .await?;
    let status = response.status();
    let text = response.text().await?;
    if !status.is_success() {
        return Err(FleetError::Status {
            status: status.as_u16(),
            message: text.chars().take(300).collect(),
        });
    }
    let list: Vehicles =
        serde_json::from_str(&text).map_err(|e| FleetError::Protocol(e.to_string()))?;
    if list.response.iter().any(|v| v.vin.as_deref() == Some(vin)) {
        Ok(())
    } else {
        Err(FleetError::NoCar)
    }
}

/// Whether `cmd` can go through Tesla's servers as a signed command. Key
/// management needs the car at hand (Bluetooth); the dashboard's status
/// reads come from `vehicle_data` instead (`status`); Wake is the Fleet
/// API's own call.
pub(crate) fn supports(cmd: crate::commands::Command) -> bool {
    use crate::commands::Command;
    !matches!(
        cmd,
        Command::AddKey
            | Command::AddKeyRequest
            | Command::RemoveKey
            | Command::RenameKey
            | Command::ListKeys
            | Command::SessionInfo
            | Command::BodyControllerState
            | Command::State
            | Command::VehicleName
            | Command::ProductInfo
    )
}

/// What a command needs of the car: it answers only when awake, and
/// waking it is the user's choice (it costs the most of Tesla's budget).
pub(crate) const ASLEEP: &str = "The car is asleep: wake it first (Wake Vehicle), then try again";

/// The car's state as Tesla's servers know it (`online`, `asleep`,
/// `offline`), from the car's record: never wakes it.
pub(crate) async fn car_state(
    client: &reqwest::Client,
    base: &str,
    access: &str,
    vin: &str,
) -> Result<String, FleetError> {
    #[derive(Deserialize)]
    struct Vehicle {
        state: Option<String>,
    }
    #[derive(Deserialize)]
    struct Reply {
        response: Vehicle,
    }
    let response = client
        .get(format!(
            "{}/api/1/vehicles/{vin}",
            base.trim_end_matches('/')
        ))
        .bearer_auth(access)
        .send()
        .await?;
    let status = response.status();
    let text = response.text().await?;
    if status == reqwest::StatusCode::NOT_FOUND {
        return Err(FleetError::NoCar);
    }
    if !status.is_success() {
        return Err(FleetError::Status {
            status: status.as_u16(),
            message: text.chars().take(300).collect(),
        });
    }
    let reply: Reply =
        serde_json::from_str(&text).map_err(|e| FleetError::Protocol(e.to_string()))?;
    Ok(reply.response.state.unwrap_or_default())
}

/// What a status read needs of the car: Tesla answers live readings only,
/// from a car that is awake.
pub(crate) const ASLEEP_STATUS: &str = "The car is asleep: Wake Vehicle to read its status";

/// The parts of the car's data the dashboard shows, `;`-separated (as
/// Tesla's documentation and Home Assistant's library send them; escaped
/// here): one billed read answers its four status reads.
const DATA_ENDPOINTS: &str = "charge_state%3Bclimate_state%3Bvehicle_state";

/// The car's live data (`vehicle_data`). Billed, and answered only while
/// the car is online: callers check `car_state` first, as Home Assistant
/// does, since a refused request is billed too.
pub(crate) async fn vehicle_data(
    client: &reqwest::Client,
    base: &str,
    access: &str,
    vin: &str,
) -> Result<serde_json::Value, FleetError> {
    let response = client
        .get(format!(
            "{}/api/1/vehicles/{vin}/vehicle_data?endpoints={DATA_ENDPOINTS}",
            base.trim_end_matches('/')
        ))
        .bearer_auth(access)
        .send()
        .await?;
    let status = response.status();
    let text = response.text().await?;
    if status == reqwest::StatusCode::REQUEST_TIMEOUT {
        // Asleep since `car_state` said online.
        return Err(FleetError::Setup(ASLEEP_STATUS.into()));
    }
    if status == reqwest::StatusCode::NOT_FOUND {
        return Err(FleetError::NoCar);
    }
    if !status.is_success() {
        return Err(FleetError::Status {
            status: status.as_u16(),
            message: text.chars().take(300).collect(),
        });
    }
    let mut reply: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| FleetError::Protocol(e.to_string()))?;
    match reply.get_mut("response").map(serde_json::Value::take) {
        Some(data @ serde_json::Value::Object(_)) => Ok(data),
        _ => Err(FleetError::Protocol("no vehicle data".into())),
    }
}

/// Answers a status read from the car's `vehicle_data`: the JSON the car's
/// own reply over Bluetooth would have, as `ha::read` does, so the
/// dashboard reads both the same way. A field Tesla did not send is left
/// out, so the dashboard keeps what it had.
pub(crate) fn status(
    data: &serde_json::Value,
    what: crate::ha::Read,
) -> Result<String, FleetError> {
    use crate::ha::Read;
    use serde_json::{Map, Value};
    let reply = match what {
        Read::Body => body_reply(&data["vehicle_state"]),
        Read::Closures => closures_reply(&data["vehicle_state"])?,
        Read::Climate => climate_reply(&data["climate_state"]),
        Read::Charge => charge_reply(&data["charge_state"]),
    };
    // Nothing known: not a reading. The dashboard would show an empty
    // reply as fresh.
    let empty = |v: &Value| v.as_object().is_some_and(Map::is_empty);
    let inner = reply
        .as_object()
        .and_then(|o| (o.len() == 1).then(|| o.values().next()).flatten());
    if empty(&reply) || inner.is_some_and(empty) {
        return Err(FleetError::Protocol("Tesla sent no reading for it".into()));
    }
    Ok(reply.to_string())
}

/// Puts `value` in `object` under `name` when Tesla sent it.
fn put(
    object: &mut serde_json::Map<String, serde_json::Value>,
    name: &str,
    value: Option<serde_json::Value>,
) {
    if let Some(value) = value.filter(|v| !v.is_null()) {
        object.insert(name.into(), value);
    }
}

/// Whether a door, trunk or window is open: Tesla sends numbers, 0 closed.
fn open(value: &serde_json::Value) -> Option<bool> {
    value.as_i64().map(|n| n != 0)
}

/// `body-controller-state`: the lock, the doors and the trunks.
fn body_reply(vehicle: &serde_json::Value) -> serde_json::Value {
    use serde_json::{json, Map, Value};
    let mut object = Map::new();
    put(
        &mut object,
        "vehicleLockState",
        vehicle["locked"].as_bool().map(|locked| {
            json!(if locked {
                "VEHICLELOCKSTATE_LOCKED"
            } else {
                "VEHICLELOCKSTATE_UNLOCKED"
            })
        }),
    );
    let mut closures = Map::new();
    for (field, name) in [
        ("df", "frontDriverDoor"),
        ("pf", "frontPassengerDoor"),
        ("dr", "rearDriverDoor"),
        ("pr", "rearPassengerDoor"),
        ("ft", "frontTrunk"),
        ("rt", "rearTrunk"),
    ] {
        put(
            &mut closures,
            name,
            open(&vehicle[field]).map(|open| {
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
    Value::Object(object)
}

/// `state closures`: the lock, the rear trunk and the windows.
fn closures_reply(vehicle: &serde_json::Value) -> Result<serde_json::Value, FleetError> {
    use serde_json::{json, Map, Value};
    // The dashboard reads a missing `locked` as unlocked: without it, no
    // reply.
    let Some(locked) = vehicle["locked"].as_bool() else {
        return Err(FleetError::Protocol("Tesla sent no lock state".into()));
    };
    let mut object = Map::new();
    object.insert("locked".into(), json!(locked));
    for (field, name) in [
        ("rt", "doorOpenTrunkRear"),
        ("fd_window", "windowOpenDriverFront"),
        ("fp_window", "windowOpenPassengerFront"),
        ("rd_window", "windowOpenDriverRear"),
        ("rp_window", "windowOpenPassengerRear"),
    ] {
        put(&mut object, name, open(&vehicle[field]).map(Value::Bool));
    }
    Ok(json!({ "closuresState": object }))
}

/// `state climate`. The Fleet API's temperatures are in Celsius, whatever
/// the car shows.
fn climate_reply(climate: &serde_json::Value) -> serde_json::Value {
    let mut object = serde_json::Map::new();
    for (field, name) in [
        ("inside_temp", "insideTempCelsius"),
        ("driver_temp_setting", "driverTempSetting"),
        ("is_climate_on", "isClimateOn"),
    ] {
        put(&mut object, name, Some(climate[field].clone()));
    }
    serde_json::json!({ "climateState": object })
}

/// `state charge`.
fn charge_reply(charge: &serde_json::Value) -> serde_json::Value {
    use serde_json::json;
    let mut object = serde_json::Map::new();
    put(
        &mut object,
        "batteryLevel",
        Some(charge["battery_level"].clone()),
    );
    // The car's ChargingState variants, by the names Tesla sends.
    let variant = charge["charging_state"].as_str().filter(|s| {
        matches!(
            *s,
            "Starting" | "Charging" | "Stopped" | "Complete" | "Disconnected" | "NoPower"
        )
    });
    put(
        &mut object,
        "chargingState",
        variant.map(|v| json!({ v: {} })),
    );
    for (field, name) in [
        ("charge_port_door_open", "chargePortDoorOpen"),
        ("charge_limit_soc", "chargeLimitSoc"),
        ("charge_current_request", "chargeCurrentRequest"),
    ] {
        put(&mut object, name, Some(charge[field].clone()));
    }
    json!({ "chargeState": object })
}

/// Wakes the car and waits until Tesla's servers see it online: up to
/// `patience`, checking every `every`.
pub(crate) async fn wake(
    client: &reqwest::Client,
    base: &str,
    access: &str,
    vin: &str,
    patience: Duration,
    every: Duration,
) -> Result<(), FleetError> {
    let response = client
        .post(format!(
            "{}/api/1/vehicles/{vin}/wake_up",
            base.trim_end_matches('/')
        ))
        .bearer_auth(access)
        .send()
        .await?;
    let status = response.status();
    if !status.is_success() {
        return Err(FleetError::Status {
            status: status.as_u16(),
            message: response.text().await?.chars().take(300).collect(),
        });
    }
    let deadline = Instant::now() + patience;
    loop {
        if car_state(client, base, access, vin).await? == "online" {
            return Ok(());
        }
        if Instant::now() + every > deadline {
            return Err(FleetError::Protocol(
                "the car did not wake up in time: try again in a minute".into(),
            ));
        }
        tokio::time::sleep(every).await;
    }
}

/// Carries one message to the car through Tesla's servers and returns the
/// car's answer: vehicle-command's internet connector, from Rust.
pub(crate) async fn signed_command(
    client: &reqwest::Client,
    base: &str,
    access: &str,
    vin: &str,
    message: &[u8],
) -> Result<Vec<u8>, crate::tesla_ble::SendResult> {
    use crate::tesla_ble::SendResult;
    use base64ct::Encoding;
    #[derive(Deserialize)]
    struct Reply {
        response: Option<String>,
    }
    let body = serde_json::json!({ "routable_message": base64ct::Base64::encode_string(message) });
    let response = client
        .post(format!(
            "{}/api/1/vehicles/{vin}/signed_command",
            base.trim_end_matches('/')
        ))
        .bearer_auth(access)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body.to_string())
        .send()
        .await
        // Nothing reached Tesla's servers.
        .map_err(|e| {
            SendResult::NotSent(format!(
                "Tesla cannot be reached: {}",
                crate::http::cause(&e)
            ))
        })?;
    let status = response.status();
    let text = response.text().await.map_err(|e| {
        SendResult::Uncertain(format!(
            "Tesla's answer was lost: {}",
            crate::http::cause(&e)
        ))
    })?;
    let asleep = status == reqwest::StatusCode::SERVICE_UNAVAILABLE
        || (status == reqwest::StatusCode::REQUEST_TIMEOUT && text.contains("vehicle is offline"));
    if asleep {
        return Err(SendResult::NotSent(ASLEEP.into()));
    }
    if !status.is_success() {
        let message = format!(
            "Tesla answered {}: {}",
            status.as_u16(),
            text.chars().take(300).collect::<String>()
        );
        // As vehicle-command: a refused request was not carried out; a
        // server error may have been.
        return Err(if status.is_client_error() {
            SendResult::NotSent(message)
        } else {
            SendResult::Uncertain(message)
        });
    }
    serde_json::from_str::<Reply>(&text)
        .ok()
        .and_then(|r| r.response)
        .and_then(|r| base64ct::Base64::decode_vec(&r).ok())
        .ok_or_else(|| SendResult::Uncertain("unexpected answer from Tesla".into()))
}

/// Serves the internet link `link`: each message the library sends goes
/// through Tesla's servers, and the car's answer comes back on the link.
/// Until the library closes the link or the caller drops this.
pub(crate) async fn serve_link(
    session: std::sync::Arc<crate::tesla_ble::Session>,
    link: u64,
    client: reqwest::Client,
    base: String,
    access: Zeroizing<String>,
    vin: String,
) {
    use crate::tesla_ble::{LinkEvent, SendResult};
    let events = session.internet_events();
    let mut events = events.lock().await;
    while let Some(event) = events.recv().await {
        match event {
            LinkEvent::Send {
                link: at,
                send,
                message,
            } if at == link => {
                match signed_command(&client, &base, &access, &vin, &message).await {
                    Ok(reply) => {
                        // The answer first: the send's caller then reads it.
                        session.link_received(link, &reply);
                        session.link_sent(link, send, &SendResult::Sent);
                    }
                    Err(failed) => session.link_sent(link, send, &failed),
                }
            }
            LinkEvent::Close { link: at, .. } if at == link => break,
            // An earlier link's, ended already.
            _ => {}
        }
    }
}

#[cfg(test)]
pub(crate) mod testing {
    //! A fake Tesla: the token endpoint and the list of cars.
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    pub(crate) const ACCESS: &str = "access-1";
    pub(crate) const REFRESH: &str = "refresh-1";

    /// The fake car's `vehicle_data`, as Tesla's servers answer it.
    pub(crate) fn vehicle_data_reply() -> serde_json::Value {
        serde_json::json!({ "response": {
            "vin": "5YJ3E1EA0PF100001",
            "state": "online",
            "vehicle_state": {
                "vehicle_name": "Teresa",
                "locked": true, "df": 0, "pf": 0, "dr": 0, "pr": 0, "ft": 0, "rt": 1,
                "fd_window": 0, "fp_window": 0, "rd_window": 2, "rp_window": 0
            },
            "climate_state": {
                "inside_temp": 21.5, "driver_temp_setting": 20.0, "is_climate_on": false
            },
            "charge_state": {
                "battery_level": 78, "charging_state": "Disconnected",
                "charge_port_door_open": false, "charge_limit_soc": 80,
                "charge_current_request": 16
            }
        }})
    }

    /// A request as the fake received it.
    #[derive(Clone, Debug)]
    pub(crate) struct Received {
        pub(crate) path: String,
        pub(crate) authorization: String,
        pub(crate) form: Vec<(String, String)>,
        pub(crate) body: String,
    }

    /// Serves `/token` and `/api/1/vehicles` (listing `vins`). Each refresh
    /// spends its token and answers the next (`refresh-2`, ...); a spent or
    /// unknown one is `login_required`, as Tesla answers. The car is asleep
    /// until `wake_up`: `vehicle_data` answers 408 till then. `signed_command`
    /// answers bytes that are no message.
    #[expect(clippy::too_many_lines, reason = "one fake server, read top to bottom")]
    pub(crate) async fn fake_tesla(
        vins: &'static [&'static str],
    ) -> (String, Arc<Mutex<Vec<Received>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let received = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&received);
        let next = Arc::new(Mutex::new(1u32));
        let awake = Arc::new(std::sync::atomic::AtomicBool::new(false));
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let log = Arc::clone(&log);
                let next = Arc::clone(&next);
                let awake = Arc::clone(&awake);
                tokio::spawn(async move {
                    let mut data = Vec::new();
                    let mut buf = [0; 4096];
                    // Headers, then the body by its length.
                    let (head, body) = loop {
                        let n = stream.read(&mut buf).await.unwrap();
                        data.extend_from_slice(&buf[..n]);
                        let text = String::from_utf8_lossy(&data).into_owned();
                        if let Some(end) = text.find("\r\n\r\n") {
                            let head = text[..end].to_string();
                            let length = head
                                .lines()
                                .find_map(|l| {
                                    l.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .map(|v| v.trim().parse::<usize>().unwrap())
                                })
                                .unwrap_or(0);
                            if data.len() >= end + 4 + length {
                                break (head, text[end + 4..end + 4 + length].to_string());
                            }
                        }
                        assert!(n > 0, "connection closed mid-request");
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
                    let form: Vec<(String, String)> = url::form_urlencoded::parse(body.as_bytes())
                        .into_owned()
                        .collect();
                    log.lock().unwrap().push(super::testing::Received {
                        path: path.clone(),
                        authorization: authorization.clone(),
                        form: form.clone(),
                        body: body.clone(),
                    });
                    let bearer = authorization.starts_with("Bearer access-");
                    let car = |rest: &str| {
                        vins.iter()
                            .any(|vin| path == format!("/api/1/vehicles/{vin}{rest}"))
                    };
                    let field =
                        |name: &str| form.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());
                    let (status, reply) = if path.ends_with("/token") {
                        let mut next = next.lock().unwrap();
                        let ok = match field("grant_type").as_deref() {
                            Some("authorization_code") => {
                                field("code").as_deref() == Some("the-code")
                            }
                            Some("refresh_token") => {
                                field("refresh_token") == Some(format!("refresh-{next}"))
                            }
                            _ => false,
                        };
                        if ok {
                            if field("grant_type").as_deref() == Some("refresh_token") {
                                *next += 1;
                            }
                            (
                                "200 OK",
                                serde_json::json!({
                                    "access_token": format!("access-{next}"),
                                    "refresh_token": format!("refresh-{next}"),
                                    "expires_in": 28800,
                                    "token_type": "Bearer"
                                }),
                            )
                        } else {
                            (
                                "401 Unauthorized",
                                serde_json::json!({ "error": "login_required" }),
                            )
                        }
                    } else if bearer && car("") {
                        let state = if awake.load(std::sync::atomic::Ordering::SeqCst) {
                            "online"
                        } else {
                            "asleep"
                        };
                        (
                            "200 OK",
                            serde_json::json!({ "response": { "state": state } }),
                        )
                    } else if bearer && car("/wake_up") {
                        awake.store(true, std::sync::atomic::Ordering::SeqCst);
                        (
                            "200 OK",
                            serde_json::json!({ "response": { "state": "asleep" } }),
                        )
                    } else if bearer
                        && vins.iter().any(|vin| {
                            path.starts_with(&format!("/api/1/vehicles/{vin}/vehicle_data?"))
                        })
                    {
                        if awake.load(std::sync::atomic::Ordering::SeqCst) {
                            ("200 OK", vehicle_data_reply())
                        } else {
                            (
                                "408 Request Timeout",
                                serde_json::json!({ "error": "vehicle unavailable: vehicle is offline or asleep" }),
                            )
                        }
                    } else if bearer && car("/signed_command") {
                        ("200 OK", serde_json::json!({ "response": "3q2+7w==" }))
                    } else if path == "/api/1/vehicles" && bearer {
                        let list: Vec<_> = vins
                            .iter()
                            .map(|vin| serde_json::json!({ "vin": vin, "state": "asleep" }))
                            .collect();
                        (
                            "200 OK",
                            serde_json::json!({ "response": list, "count": list.len() }),
                        )
                    } else {
                        (
                            "401 Unauthorized",
                            serde_json::json!({ "error": "invalid bearer token" }),
                        )
                    };
                    let body = reply.to_string();
                    let answer = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    stream.write_all(answer.as_bytes()).await.unwrap();
                });
            }
        });
        (base, received)
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use crate::rt;

    const VIN: &str = "5YJ3E1EA0PF100001";
    const REDIRECT: &str = "https://eel.example.com/electriceel/callback";

    fn new_login() -> (Login, String) {
        Login::start(" client-id ", "secret", REDIRECT, Region::Europe).unwrap()
    }

    /// The login page asks for the app, the scopes and a PKCE challenge of
    /// the verifier, with a state of its own.
    #[test]
    fn the_login_page_asks_for_the_scopes_with_pkce() {
        use base64ct::Encoding;
        use sha2::Digest;
        let (login, url) = new_login();
        let url = url::Url::parse(&url).unwrap();
        assert_eq!(&url[..url::Position::AfterPath], AUTHORIZE_URL);
        let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(query["response_type"], "code");
        assert_eq!(query["client_id"], "client-id");
        assert_eq!(query["redirect_uri"], REDIRECT);
        assert_eq!(query["scope"], SCOPES);
        assert_eq!(query["state"], login.state);
        assert_eq!(query["code_challenge_method"], "S256");
        assert_eq!(
            query["code_challenge"],
            base64ct::Base64UrlUnpadded::encode_string(&sha2::Sha256::digest(
                login.verifier.as_bytes()
            ))
        );
        assert!(
            !url.as_str().contains("secret"),
            "the secret is in the login page's address"
        );
        // Each login its own state and verifier.
        let (other, _) = new_login();
        assert_ne!(other.state, login.state);
        assert_ne!(*other.verifier, *login.verifier);
    }

    /// The redirect goes as typed (Tesla matches it exactly), yet is caught
    /// with or without the slash a browser adds to a bare host.
    #[test]
    fn a_bare_host_redirect_is_sent_as_typed() {
        let (login, url) =
            Login::start("id", "s", "https://eel.example.com", Region::Europe).unwrap();
        let url = url::Url::parse(&url).unwrap();
        let sent = url
            .query_pairs()
            .find(|(k, _)| k == "redirect_uri")
            .unwrap()
            .1
            .into_owned();
        assert_eq!(sent, "https://eel.example.com");
        assert!(login.is_redirect("https://eel.example.com/?code=c"));
        assert!(!login.is_redirect("https://eel.example.com/ElectricEel/?code=c"));
        let (login, _) = Login::start(
            "id",
            "s",
            "https://eel.example.com/electriceel/callback",
            Region::Europe,
        )
        .unwrap();
        // A server that adds a slash or changes case still answers.
        assert!(login.is_redirect("https://eel.example.com/electriceel/callback/?code=c"));
        assert!(login.is_redirect("https://eel.example.com/ElectricEel/Callback?code=c"));
        assert_eq!(
            Login::describe("https://eel.example.com/x?code=SECRET&state=S2"),
            "https://eel.example.com/x with code, state"
        );
    }

    #[test]
    fn a_login_needs_the_app_and_an_https_redirect() {
        for (id, secret, redirect) in [
            ("", "s", REDIRECT),
            ("id", " ", REDIRECT),
            ("id", "s", "http://eel.example.com/callback"),
            ("id", "s", "electriceel://callback"),
            ("id", "s", "not an address"),
        ] {
            assert!(
                Login::start(id, secret, redirect, Region::Europe).is_err(),
                "{id} {secret} {redirect}"
            );
        }
    }

    /// The redirect is caught by its address, whatever its query; only this
    /// login's state is believed.
    #[test]
    fn the_code_is_read_from_this_logins_redirect() {
        let (login, _) = new_login();
        let state = login.state.clone();
        assert!(login.is_redirect(&format!("{REDIRECT}?code=c&state={state}")));
        assert!(!login.is_redirect("https://auth.tesla.com/oauth2/v3/authorize?x=1"));
        assert!(!login.is_redirect("https://eel.example.com/other"));
        assert_eq!(
            *login
                .code(&format!("{REDIRECT}?code=the-code&state={state}&issuer=x"))
                .unwrap(),
            "the-code"
        );
        assert!(matches!(
            login.code(&format!("{REDIRECT}?code=c&state=other")),
            Err(FleetError::Login(_))
        ));
        let refused = login
            .code(&format!(
                "{REDIRECT}?error=access_denied&error_description=User+cancelled&state={state}"
            ))
            .unwrap_err()
            .to_string();
        assert_eq!(
            refused,
            "the login did not finish: access_denied: User cancelled"
        );
    }

    /// The exchange sends the secret and the verifier; a refresh only the
    /// client ID and its token, and spends it.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn the_code_is_exchanged_and_the_tokens_refreshed() {
        let (login, _) = new_login();
        let (received, second, spent) = rt::test_block_on(async {
            let (base, received) = fake_tesla(&[VIN]).await;
            let client = crate::http::client().unwrap();
            let token_url = format!("{base}/token");
            let first = exchange(&client, &token_url, &login, "the-code")
                .await
                .unwrap();
            assert_eq!(*first.access.token, ACCESS);
            assert_eq!(*first.refresh, REFRESH);
            assert!(first.access.fresh());
            has_car(&client, &base, &first.access.token, VIN)
                .await
                .unwrap();
            let second = refresh(&client, &token_url, "client-id", &first.refresh)
                .await
                .unwrap();
            let spent = refresh(&client, &token_url, "client-id", &first.refresh).await;
            let log = received.lock().unwrap().clone();
            (log, second, spent)
        });
        assert_eq!(*second.refresh, "refresh-2");
        assert!(
            matches!(spent, Err(FleetError::LoginRequired)),
            "a spent refresh token worked"
        );
        let form = |i: usize| -> std::collections::HashMap<String, String> {
            received[i].form.iter().cloned().collect()
        };
        let exchange = form(0);
        assert_eq!(exchange["client_secret"], "secret");
        assert_eq!(exchange["code_verifier"], *login.verifier);
        assert_eq!(
            exchange["audience"],
            "https://fleet-api.prd.eu.vn.cloud.tesla.com"
        );
        assert_eq!(exchange["redirect_uri"], REDIRECT);
        assert_eq!(received[1].path, "/api/1/vehicles");
        assert_eq!(received[1].authorization, "Bearer access-1");
        let refreshed = form(2);
        assert_eq!(refreshed.len(), 3, "{refreshed:?}");
        assert_eq!(refreshed["grant_type"], "refresh_token");
        assert_eq!(refreshed["client_id"], "client-id");
        assert!(!refreshed.contains_key("client_secret"));
    }

    /// The whole login through the core: the refresh token goes to the
    /// vault, never the config; a restarted app refreshes with it and saves
    /// the new one; forgetting deletes it.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn the_core_logs_in_refreshes_and_forgets() {
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), VIN, crate::config::VinState::Paired);
        let base = rt::test_block_on(async {
            let (base, _) = fake_tesla(&[VIN]).await;
            *crate::sync::lock(&core.fleet_test_base) = Some(base.clone());
            // A redirect not caught by its address is not an answer.
            let url = core
                .start_fleet_login("client-id", "secret", REDIRECT, Region::Europe)
                .unwrap();
            let state = url::Url::parse(&url)
                .unwrap()
                .query_pairs()
                .find(|(k, _)| k == "state")
                .unwrap()
                .1
                .into_owned();
            core.finish_fleet_login(&format!("{REDIRECT}?code=the-code&state={state}"))
                .await
                .unwrap();
            // Once only: the login under way is spent.
            assert!(core
                .finish_fleet_login(&format!("{REDIRECT}?code=the-code&state={state}"))
                .await
                .is_err());
            base
        });
        let remote = core.remote();
        assert_eq!(remote.mode, crate::config::RemoteMode::FleetApi);
        assert_eq!(
            remote.fleet_api,
            Some(crate::config::FleetApi {
                client_id: "client-id".into(),
                region: Region::Europe
            })
        );
        let config = std::fs::read_to_string(dir.path().join("config.json")).unwrap();
        for secret in ["secret", REFRESH, ACCESS] {
            assert!(!config.contains(secret), "{secret} is in config.json");
        }
        drop(core);
        // Restarted: no access token in memory, so a refresh.
        let core = crate::core::Core::new(dir.path(), None).unwrap();
        *crate::sync::lock(&core.fleet_test_base) = Some(base.clone());
        rt::test_block_on(async {
            core.check_fleet().await.unwrap();
            assert_eq!(
                *core.fleet_access_token().await.unwrap(),
                "access-2",
                "a fresh token was refreshed again"
            );
        });
        drop(core);
        let core = crate::core::Core::new(dir.path(), None).unwrap();
        *crate::sync::lock(&core.fleet_test_base) = Some(base);
        rt::test_block_on(async {
            // The saved token is the new one: the spent one would fail.
            assert_eq!(*core.fleet_access_token().await.unwrap(), "access-3");
            core.forget_fleet().await.unwrap();
            assert!(core.fleet_access_token().await.is_err());
        });
        assert_eq!(core.remote(), crate::config::Remote::default());
    }

    /// A server answering every request with `status` and `body`.
    async fn answering(status: &'static str, body: &'static str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = [0; 4096];
                let _ = stream.read(&mut buf).await;
                let answer = format!(
                    "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(answer.as_bytes()).await;
            }
        });
        base
    }

    /// As vehicle-command's internet connector: a sleeping car is not sent
    /// to; a refused request was not carried out; a server error may have
    /// been; the car's answer comes back decoded.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn signed_commands_fail_as_vehicle_command_says() {
        use crate::tesla_ble::SendResult;
        let send = |status: &'static str, body: &'static str| {
            rt::test_block_on(async {
                let base = answering(status, body).await;
                signed_command(
                    &crate::http::client().unwrap(),
                    &base,
                    ACCESS,
                    VIN,
                    &[1, 2, 3],
                )
                .await
            })
        };
        assert_eq!(
            send("200 OK", r#"{"response":"3q2+7w=="}"#),
            Ok(vec![0xde, 0xad, 0xbe, 0xef])
        );
        assert_eq!(
            send("503 Service Unavailable", ""),
            Err(SendResult::NotSent(ASLEEP.into()))
        );
        assert_eq!(
            send(
                "408 Request Timeout",
                r#"{"error":"vehicle is offline or asleep"}"#
            ),
            Err(SendResult::NotSent(ASLEEP.into()))
        );
        assert!(
            matches!(send("403 Forbidden", "missing scopes"), Err(SendResult::NotSent(m)) if m.contains("403"))
        );
        assert!(matches!(
            send("500 Internal Server Error", ""),
            Err(SendResult::Uncertain(_))
        ));
        assert!(matches!(
            send("200 OK", "{}"),
            Err(SendResult::Uncertain(_))
        ));
        // Nothing listening: nothing sent.
        let refused = rt::test_block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            drop(listener);
            signed_command(&crate::http::client().unwrap(), &base, ACCESS, VIN, &[1]).await
        });
        assert!(
            matches!(refused, Err(SendResult::NotSent(_))),
            "{refused:?}"
        );
    }

    /// Out of range, a command or status read needs the car awake: asleep,
    /// it says so and sends nothing (waking is the user's choice, Wake).
    /// Wake asks Tesla to and waits until the car is online. The
    /// dashboard's four reads share one billed `vehicle_data`.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_sleeping_car_is_woken_only_by_wake() {
        use crate::commands::Command;
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), VIN, crate::config::VinState::Paired);
        let received = rt::test_block_on(async {
            let (base, received) = fake_tesla(&[VIN]).await;
            *crate::sync::lock(&core.fleet_test_base) = Some(base);
            let url = core
                .start_fleet_login("client-id", "secret", REDIRECT, Region::Europe)
                .unwrap();
            let state = url::Url::parse(&url)
                .unwrap()
                .query_pairs()
                .find(|(k, _)| k == "state")
                .unwrap()
                .1
                .into_owned();
            core.finish_fleet_login(&format!("{REDIRECT}?code=the-code&state={state}"))
                .await
                .unwrap();
            assert!(core.through_fleet(Command::FlashLights, "flash-lights", &[]));
            // Key management stays on Bluetooth; of the status reads, the
            // dashboard's.
            assert!(!core.through_fleet(Command::AddKey, "add-key", &[]));
            assert!(core.through_fleet(Command::State, "state", &["charge".into()]));
            assert!(!core.through_fleet(Command::State, "state", &["drive".into()]));
            let asleep = core.run("flash-lights", &[]).await.unwrap();
            assert!(!asleep.ok);
            assert_eq!(asleep.stderr, ASLEEP);
            let unread = core.run("state", &["charge".into()]).await.unwrap();
            assert_eq!(unread.stderr, ASLEEP_STATUS);
            let woken = core.run("wake", &[]).await.unwrap();
            assert!(woken.ok, "{}", woken.stderr);
            // The dashboard's four reads, as it makes them.
            let reads = [
                ("body-controller-state", None),
                ("state", Some("closures")),
                ("state", Some("climate")),
                ("state", Some("charge")),
            ];
            for (command, arg) in reads {
                let args: Vec<String> = arg.into_iter().map(Into::into).collect();
                let read = core.run(command, &args).await.unwrap();
                assert!(read.ok, "{command} {args:?}: {}", read.stderr);
            }
            // A command makes the next reading a new one.
            assert!(core.run("wake", &[]).await.unwrap().ok);
            assert!(core.run("state", &["charge".into()]).await.unwrap().ok);
            assert_eq!(core.vehicle_name(), "Teresa");
            let log = received.lock().unwrap().clone();
            log
        });
        let paths: Vec<&str> = received.iter().map(|r| r.path.as_str()).collect();
        let car = format!("/api/1/vehicles/{VIN}");
        let data_reads = paths
            .iter()
            .filter(|p| p.starts_with(&format!("{car}/vehicle_data?")))
            .count();
        assert_eq!(data_reads, 2, "{paths:?}");
        assert!(
            !paths.iter().any(|p| p.ends_with("/signed_command")),
            "{paths:?}"
        );
        let woke = paths
            .iter()
            .position(|p| *p == format!("{car}/wake_up"))
            .expect("no wake_up");
        assert_eq!(paths[woke + 1], car, "not checked after waking");
    }

    /// The library's messages on an internet link reach Tesla's
    /// `signed_command`, base64 in JSON, with the access token.
    #[test]
    #[ignore = "requires the built Go shared library"]
    fn an_internet_links_messages_go_to_signed_command() {
        use crate::tesla_ble::{Domain, Library, Operation, Session, Status, INTERNET_LINK};
        use base64ct::Encoding;
        let path = std::env::var_os("TESLA_BLE_TEST_LIBRARY").expect("TESLA_BLE_TEST_LIBRARY");
        // SAFETY: test path names the Go library built from this repository.
        let library = unsafe { Library::load(std::path::Path::new(&path)) }.unwrap();
        let mut scalar = [0; 32];
        scalar[31] = 1;
        let session = std::sync::Arc::new(Session::new(library, VIN, &scalar).unwrap());
        let (status, received) = rt::block_on(async {
            let (base, received) = fake_tesla(&[VIN]).await;
            let link = INTERNET_LINK | 1;
            session.link_open(link);
            let server = rt::spawn(serve_link(
                std::sync::Arc::clone(&session),
                link,
                crate::http::client().unwrap(),
                base,
                Zeroizing::new(ACCESS.into()),
                VIN.into(),
            ));
            let result = session
                .execute(Operation::Connect(Domain::Vcsec), Duration::from_secs(3))
                .await
                .unwrap();
            session.link_down(link);
            server.abort();
            let log = received.lock().unwrap().clone();
            (result.status, log)
        });
        // The fake car answers nonsense.
        assert_ne!(status, Status::Ok);
        let sent: Vec<_> = received
            .iter()
            .filter(|r| r.path == format!("/api/1/vehicles/{VIN}/signed_command"))
            .collect();
        assert!(!sent.is_empty(), "nothing reached signed_command");
        assert_eq!(sent[0].authorization, format!("Bearer {ACCESS}"));
        let body: serde_json::Value = serde_json::from_str(&sent[0].body).unwrap();
        let message =
            base64ct::Base64::decode_vec(body["routable_message"].as_str().unwrap()).unwrap();
        assert_ne!(message, Vec::<u8>::new());
    }

    /// Tesla's `vehicle_data` becomes the car's own replies, as the
    /// dashboard reads them over Bluetooth.
    #[test]
    fn vehicle_data_answers_the_dashboards_reads() {
        use crate::ha::Read;
        let data = vehicle_data_reply()["response"].take();
        let read = |what| -> serde_json::Value {
            serde_json::from_str(&status(&data, what).unwrap()).unwrap()
        };
        let body = read(Read::Body);
        assert_eq!(body["vehicleLockState"], "VEHICLELOCKSTATE_LOCKED");
        assert_eq!(body["closureStatuses"]["rearTrunk"], "CLOSURESTATE_OPEN");
        assert_eq!(
            body["closureStatuses"]["frontDriverDoor"],
            "CLOSURESTATE_CLOSED"
        );
        let closures = &read(Read::Closures)["closuresState"];
        assert_eq!(closures["locked"], true);
        assert_eq!(closures["doorOpenTrunkRear"], true);
        assert_eq!(closures["windowOpenDriverRear"], true);
        assert_eq!(closures["windowOpenDriverFront"], false);
        let climate = &read(Read::Climate)["climateState"];
        assert_eq!(climate["insideTempCelsius"], 21.5);
        assert_eq!(climate["driverTempSetting"], 20.0);
        assert_eq!(climate["isClimateOn"], false);
        let charge = &read(Read::Charge)["chargeState"];
        assert_eq!(charge["batteryLevel"], 78);
        assert_eq!(
            charge["chargingState"],
            serde_json::json!({ "Disconnected": {} })
        );
        assert_eq!(charge["chargePortDoorOpen"], false);
        assert_eq!(charge["chargeLimitSoc"], 80);
        assert_eq!(charge["chargeCurrentRequest"], 16);
    }

    /// What Tesla did not send is left out, and a reply with nothing in it
    /// is no reading: the dashboard keeps what it had.
    #[test]
    fn missing_vehicle_data_is_no_reading() {
        use crate::ha::Read;
        let data =
            serde_json::json!({ "climate_state": { "inside_temp": null, "is_climate_on": true } });
        let climate: serde_json::Value =
            serde_json::from_str(&status(&data, Read::Climate).unwrap()).unwrap();
        assert_eq!(
            climate,
            serde_json::json!({ "climateState": { "isClimateOn": true } })
        );
        assert!(status(&data, Read::Charge).is_err());
        assert!(status(&data, Read::Closures).is_err());
        assert!(status(&data, Read::Body).is_err());
    }

    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_car_not_on_the_account_is_said_plainly() {
        let error = rt::test_block_on(async {
            let (base, _) = fake_tesla(&["5YJ3E1EA0PF100002"]).await;
            has_car(&crate::http::client().unwrap(), &base, ACCESS, VIN).await
        })
        .unwrap_err();
        assert!(matches!(error, FleetError::NoCar), "{error}");
    }
}
