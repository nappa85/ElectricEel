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
//! Each refresh answers a new refresh token, and the code treats the one
//! used as spent: the new one is saved before the access token is used,
//! and a refresh is never cut halfway (`Core::unstoppable`). Tesla keeps
//! the previous one valid for 24 hours, for a refresh whose answer was
//! lost: the code does not count on it, it only softens a lost answer. One
//! unused for 3 months expires: then the user logs in again.
//!
//! Commands are signed with the phone key, as over Bluetooth: Tesla relays
//! a command signed by any key the car knows, not only the app's own.

use std::time::{Duration, Instant};

use serde::Deserialize;
use zeroize::Zeroizing;

use crate::config::Region;
use crate::reply::put;

/// Where the user logs in.
pub(crate) const AUTHORIZE_URL: &str = "https://auth.tesla.com/oauth2/v3/authorize";
/// Code exchange and refresh: Tesla asks for this host rather than
/// auth.tesla.com.
pub(crate) const TOKEN_URL: &str = "https://fleet-auth.prd.vn.cloud.tesla.com/oauth2/v3/token";

/// Where Tesla's servers are, and how long Wake waits for the car: Tesla's
/// own (`default`), or a test's fake (`at`).
#[derive(Clone, Debug)]
pub(crate) struct Endpoints {
    pub(crate) token_url: String,
    /// The API's base; `None`: the region's (`Region::base_url`).
    pub(crate) api_base: Option<String>,
    pub(crate) wake_patience: Duration,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            token_url: TOKEN_URL.to_string(),
            api_base: None,
            wake_patience: Duration::from_mins(1),
        }
    }
}

impl Endpoints {
    /// A fake Tesla at `base`, the token endpoint and the API both; Wake
    /// waits 2 s there.
    #[cfg(test)]
    pub(crate) fn at(base: &str) -> Self {
        Self {
            token_url: format!("{base}/token"),
            api_base: Some(base.to_string()),
            wake_patience: Duration::from_secs(2),
        }
    }
}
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
    /// Tesla refused the login's code (used already, too old, or for
    /// another app).
    #[error("Tesla refused the login: log in again")]
    CodeRefused,
    #[error("Tesla answered {status}: {message}")]
    Status { status: u16, message: String },
    #[error("unexpected answer from Tesla: {0}")]
    Protocol(String),
    #[error("this car is not on the Tesla account that logged in")]
    NoCar,
    /// The access token was refused (revoked, or the login changed): a
    /// new one may work.
    #[error("Tesla refused the access token: log in again in Settings if this repeats")]
    Unauthorized,
    /// A status read found the car asleep: its record says so, or
    /// `vehicle_data` answered 408 (asleep since the record said online).
    #[error("{}", ASLEEP_STATUS)]
    Asleep,
    /// A command found the car asleep (its record): not sent; Wake first.
    #[error("{}", ASLEEP)]
    AsleepForCommand,
    /// Tesla's servers have no connection to the car (no mobile coverage,
    /// its 12 V battery low): waking cannot reach it either.
    #[error("{}", OFFLINE)]
    Offline,
    /// Tesla's 421: the account's data is in the other region. The login's
    /// token is for this one (its audience): the other region needs a new
    /// login.
    #[error(
        "Tesla says this account is in the other region: choose the other region in Settings and log in again"
    )]
    WrongRegion,
    /// Tesla took the wake, but the car was not online in time.
    #[error("the car did not wake up in time: try again in a minute")]
    WakeTimedOut,
    /// Tesla took the wake (the user's: sent even to a car it reports
    /// offline, which may come back), but the car stayed offline.
    #[error("{}", WAKE_OFFLINE)]
    WakeOffline,
}

impl From<crate::http::BodyError> for FleetError {
    fn from(error: crate::http::BodyError) -> Self {
        error.into_error(Self::Protocol)
    }
}

impl FleetError {
    /// Whether it says the login cannot serve this car: the car not on its
    /// account, or the account in the other region. Anything else (the
    /// network, Tesla busy or timing out, an answer not understood) says
    /// nothing of it.
    pub(crate) fn refuses_login(&self) -> bool {
        matches!(self, Self::NoCar | Self::WrongRegion)
    }

    /// Whether it may pass by itself: the network, Tesla timing out (408),
    /// busy (429) or failing (5xx).
    pub(crate) fn transient(&self) -> bool {
        match self {
            Self::Http(_) => true,
            Self::Status { status, .. } => matches!(*status, 408 | 429) || *status >= 500,
            _ => false,
        }
    }
}

/// One car at Tesla, as a request about it needs it: the client, the
/// region's address (`base`), the access token, the VIN.
#[derive(Clone, Copy)]
pub(crate) struct Car<'a> {
    pub(crate) client: &'a reqwest::Client,
    pub(crate) base: &'a str,
    pub(crate) access: &'a str,
    pub(crate) vin: &'a str,
}

/// The address of the account's cars at `base`, then `rest` (`/<VIN>`,
/// `/<VIN>/wake_up`, ...).
fn vehicles(base: &str, rest: &str) -> String {
    format!("{}/api/1/vehicles{rest}", base.trim_end_matches('/'))
}

/// Sends a Fleet API request with the access token: Tesla's answer when it
/// is a success, else the error its status means (a car not on the
/// account, a refused token, or the status and Tesla's message).
async fn send(request: reqwest::RequestBuilder, access: &str) -> Result<String, FleetError> {
    let response = request.bearer_auth(access).send().await?;
    let status = response.status();
    let text = crate::http::text(response).await?;
    match status {
        _ if status.is_success() => Ok(text),
        reqwest::StatusCode::NOT_FOUND => Err(FleetError::NoCar),
        reqwest::StatusCode::UNAUTHORIZED => Err(FleetError::Unauthorized),
        reqwest::StatusCode::MISDIRECTED_REQUEST => Err(FleetError::WrongRegion),
        _ => Err(FleetError::Status {
            status: status.as_u16(),
            message: tesla_says(&text),
        }),
    }
}

/// What Tesla's answer `{"response": …}` holds, read as `T`.
fn response<T: serde::de::DeserializeOwned>(text: &str) -> Result<T, FleetError> {
    #[derive(Deserialize)]
    struct Reply<T> {
        response: T,
    }
    serde_json::from_str::<Reply<T>>(text)
        .map(|reply| reply.response)
        .map_err(|e| FleetError::Protocol(e.to_string()))
}

/// What Tesla's error answer says, in its words: the `error` (and its
/// `error_description`) of its JSON, else the start of the text.
fn tesla_says(text: &str) -> String {
    said_in_words(tesla_error(text), text)
}

/// Tesla's JSON error answer: its `error` and `error_description`.
fn tesla_error(text: &str) -> Option<(String, Option<String>)> {
    let answer = serde_json::from_str::<serde_json::Value>(text).ok()?;
    let error = answer["error"].as_str()?.trim().to_string();
    let detail = answer["error_description"]
        .as_str()
        .map(str::trim)
        .filter(|detail| !detail.is_empty())
        .map(str::to_string);
    Some((error, detail))
}

/// `said` (`tesla_error`) as one line, else the start of `text`.
fn said_in_words(said: Option<(String, Option<String>)>, text: &str) -> String {
    match said {
        Some((error, Some(detail))) if !error.is_empty() => format!("{error} ({detail})"),
        Some((error, None)) if !error.is_empty() => error,
        _ => crate::http::excerpt(text),
    }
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
    /// Wiped when the login is dropped; the token request's form body,
    /// built from it, is a copy reqwest frees without wiping.
    pub(crate) client_secret: Zeroizing<String>,
    pub(crate) redirect_uri: String,
    pub(crate) region: Region,
    state: String,
    verifier: Zeroizing<String>,
}

/// Whether `url` is at the redirect address `redirect_uri`: the same
/// scheme, host, port and path, whatever the query (Tesla's answer); a
/// trailing slash or the path's case aside. Hosts compare as the `url`
/// crate writes them (international names as punycode). The login page
/// asks this too (`ffi::fleet_is_redirect`), so the two never disagree.
pub(crate) fn is_redirect(url: &str, redirect_uri: &str) -> bool {
    let (Ok(at), Ok(redirect)) = (url::Url::parse(url), url::Url::parse(redirect_uri)) else {
        return false;
    };
    let path = |u: &url::Url| u.path().trim_end_matches('/').to_lowercase();
    at.scheme() == redirect.scheme()
        && at.host_str() == redirect.host_str()
        && at.port_or_known_default() == redirect.port_or_known_default()
        && path(&at) == path(&redirect)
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
        is_redirect(url, &self.redirect_uri)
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
    /// Sleep included: after a night asleep it has expired.
    pub(crate) refresh_at: crate::clock::BootInstant,
}

impl Access {
    pub(crate) fn fresh(&self) -> bool {
        self.refresh_at.is_ahead()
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
    /// Seconds; read leniently (`lifetime`): a number written otherwise
    /// must not cost the tokens just issued.
    expires_in: Option<serde_json::Value>,
}

/// How long an access token lasts: `expires_in` in seconds, a whole or
/// fractional number or one in a string, at most 30 days; 8 hours (as
/// Tesla gives now) when absent or unreadable.
fn lifetime(expires_in: Option<&serde_json::Value>) -> Duration {
    use serde_json::Value;
    const USUAL: Duration = Duration::from_hours(8);
    const LONGEST: f64 = 30.0 * 24.0 * 3600.0;
    let seconds = match expires_in {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    seconds
        .filter(|s| s.is_finite() && *s > 0.0)
        .map_or(USUAL, |s| Duration::from_secs_f64(s.min(LONGEST)))
}

/// `spent`: the refresh token a refresh request spends, kept when the
/// answer has no new one (OAuth lets the server keep it valid); a login's
/// code exchange (`None`) needs one.
async fn token_request(
    client: &reqwest::Client,
    token_url: &str,
    form: &[(&str, &str)],
    spent: Option<&str>,
) -> Result<Tokens, FleetError> {
    let response = client.post(token_url).form(form).send().await?;
    let status = response.status();
    let text = Zeroizing::new(crate::http::text(response).await?);
    if !status.is_success() {
        let said = tesla_error(&text);
        let error = said.as_ref().map(|(error, _)| error.as_str());
        if matches!(error, Some("login_required" | "invalid_grant")) {
            return Err(FleetError::LoginRequired);
        }
        // As Tesla says it, or the page a proxy answered with.
        return Err(FleetError::Status {
            status: status.as_u16(),
            message: said_in_words(said, &text),
        });
    }
    let reply: TokenReply =
        serde_json::from_str(&text).map_err(|e| FleetError::Protocol(e.to_string()))?;
    let refresh = reply
        .refresh_token
        .filter(|t| !t.is_empty())
        .or_else(|| spent.map(str::to_owned))
        .ok_or_else(|| {
            FleetError::Protocol("no refresh token: the login needs offline access".into())
        })?;
    let lifetime = lifetime(reply.expires_in.as_ref());
    Ok(Tokens {
        access: Access {
            token: Zeroizing::new(reply.access_token),
            refresh_at: crate::clock::BootInstant::now() + lifetime.saturating_sub(MARGIN),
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
        None,
    )
    .await
    // Not a login that expired: this one never began.
    .map_err(|error| match error {
        FleetError::LoginRequired => FleetError::CodeRefused,
        other => other,
    })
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
        Some(refresh_token),
    )
    .await
}

/// Whether the account has the car `vin`: the list of its cars, which
/// reads Tesla's records and never wakes a car. Not on it, the car's own
/// record says: the list is paged (100 cars a page), and the car may be on
/// another page; not on the account, Tesla answers 404 (`NoCar`).
pub(crate) async fn has_car(car: Car<'_>) -> Result<(), FleetError> {
    #[derive(Deserialize)]
    struct Vehicle {
        vin: Option<String>,
    }
    let Car {
        client,
        base,
        access,
        vin,
    } = car;
    let text = send(client.get(vehicles(base, "")), access).await?;
    let list: Vec<Vehicle> = response(&text)?;
    if list.iter().any(|v| v.vin.as_deref() == Some(vin)) {
        return Ok(());
    }
    car_state(car).await.map(drop)
}

/// Whether `cmd` can go through Tesla's servers as a signed command. Key
/// management needs the car at hand (Bluetooth); the dashboard's status
/// reads come from `vehicle_data` instead (`status`); Wake is the Fleet
/// API's own call.
///
/// Every command is listed, as one or the other: a new one is decided here,
/// not sent to Tesla by default.
pub(crate) fn supports(cmd: crate::commands::Command) -> bool {
    use crate::commands::Command;
    match cmd {
        Command::AddKey
        | Command::AddKeyRequest
        | Command::RemoveKey
        | Command::RenameKey
        | Command::ListKeys
        | Command::SessionInfo
        | Command::BodyControllerState
        | Command::State
        | Command::VehicleName
        | Command::ProductInfo => false,
        Command::ValetModeOn
        | Command::ValetModeOff
        | Command::Unlock
        | Command::Lock
        | Command::Drive
        | Command::ClimateOn
        | Command::ClimateOff
        | Command::ClimateSetTemp
        | Command::Honk
        | Command::Ping
        | Command::FlashLights
        | Command::KeepAccessoryPower
        | Command::LowPowerMode
        | Command::ChargingSetLimit
        | Command::ChargingSetAmps
        | Command::ChargingStart
        | Command::ChargingStop
        | Command::ChargingSchedule
        | Command::ChargingScheduleCancel
        | Command::ChargingScheduleAdd
        | Command::ChargingScheduleRemove
        | Command::MediaSetVolume
        | Command::MediaVolumeUp
        | Command::MediaVolumeDown
        | Command::MediaNextFavorite
        | Command::MediaNextTrack
        | Command::MediaPreviousTrack
        | Command::MediaPreviousFavorite
        | Command::MediaTogglePlayback
        | Command::SoftwareUpdateStart
        | Command::SoftwareUpdateCancel
        | Command::SentryMode
        | Command::Wake
        | Command::TonneauOpen
        | Command::TonneauClose
        | Command::TonneauStop
        | Command::TrunkOpen
        | Command::TrunkMove
        | Command::TrunkClose
        | Command::FrunkOpen
        | Command::ChargePortOpen
        | Command::ChargePortClose
        | Command::AutosecureModelx
        | Command::SeatHeater
        | Command::SteeringWheelHeater
        | Command::AutoSeatAndClimate
        | Command::WindowsVent
        | Command::WindowsClose
        | Command::GuestModeOn
        | Command::GuestModeOff
        | Command::EraseGuestData
        | Command::PreconditionScheduleAdd
        | Command::PreconditionScheduleRemove
        | Command::SetVehicleName => true,
    }
}

/// What a command needs of the car: it answers only when awake, and
/// waking it is the user's choice (it costs the most of Tesla's budget).
pub(crate) const ASLEEP: &str = "The car is asleep: wake it first (Wake Vehicle), then try again";

/// A wake sent, the car still offline: Tesla has no connection to it.
pub(crate) const WAKE_OFFLINE: &str = "The car did not wake up: it is offline, and Tesla's servers cannot reach it (no mobile coverage where it is?). Next to the car, Bluetooth works";

/// What a car Tesla cannot reach needs: not a wake, which goes the same way.
pub(crate) const OFFLINE: &str = "The car is offline: Tesla's servers cannot reach it (no mobile coverage where it is?). Next to the car, Bluetooth works";

/// Why a car not `online` answers nothing: offline, asleep (`asleep`, said
/// as a status read or a command needs), or a state not documented, said
/// as Tesla gave it.
fn not_online(state: &str, asleep: FleetError) -> FleetError {
    match state {
        "offline" => FleetError::Offline,
        "asleep" => asleep,
        // None given, or one Tesla does not document: said as it is, not
        // as asleep (that steers to a billed Wake).
        "" => FleetError::Protocol("Tesla did not say the car's state".into()),
        other => FleetError::Protocol(format!("Tesla says the car is {other:?}, not online")),
    }
}

/// Fails unless Tesla's servers see the car `vin` online (a free check):
/// offline, or `asleep` (said as a status read or a command needs).
pub(crate) async fn online(car: Car<'_>, asleep: FleetError) -> Result<(), FleetError> {
    let state = car_state(car).await?;
    if state == "online" {
        Ok(())
    } else {
        Err(not_online(&state, asleep))
    }
}

/// The car's state as Tesla's servers know it (`online`, `asleep`,
/// `offline`), from the car's record: never wakes it.
pub(crate) async fn car_state(car: Car<'_>) -> Result<String, FleetError> {
    #[derive(Deserialize)]
    struct Vehicle {
        state: Option<String>,
    }
    let Car {
        client,
        base,
        access,
        vin,
    } = car;
    let text = send(client.get(vehicles(base, &format!("/{vin}"))), access).await?;
    let car: Vehicle = response(&text)?;
    Ok(car.state.unwrap_or_default())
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
pub(crate) async fn vehicle_data(car: Car<'_>) -> Result<serde_json::Value, FleetError> {
    let Car {
        client,
        base,
        access,
        vin,
    } = car;
    let text = send(
        client.get(vehicles(
            base,
            &format!("/{vin}/vehicle_data?endpoints={DATA_ENDPOINTS}"),
        )),
        access,
    )
    .await
    .map_err(|error| match error {
        // Asleep since `car_state` said online.
        FleetError::Status { status: 408, .. } => FleetError::Asleep,
        other => other,
    })?;
    match response(&text)? {
        data @ serde_json::Value::Object(_) => Ok(data),
        _ => Err(FleetError::Protocol("no vehicle data".into())),
    }
}

/// Answers a status read from the car's `vehicle_data`: the JSON the car's
/// own reply over Bluetooth would have, as `ha::read` does, so the
/// dashboard reads both the same way. A field Tesla did not send is left
/// out, so the dashboard keeps what it had.
pub(crate) fn status(
    data: &serde_json::Value,
    what: crate::reply::Read,
) -> Result<String, FleetError> {
    use crate::reply::Read;
    let reply = match what {
        Read::Body => body_reply(&data["vehicle_state"]),
        Read::Closures => closures_reply(&data["vehicle_state"]),
        Read::Climate => climate_reply(&data["climate_state"]),
        Read::Charge => charge_reply(&data["charge_state"]),
    };
    crate::reply::reading(&reply)
        .ok_or_else(|| FleetError::Protocol("Tesla sent no reading for it".into()))
}

/// Whether a door, trunk or window is open: Tesla sends numbers, 0 closed.
fn open(value: &serde_json::Value) -> Option<bool> {
    value.as_i64().map(|n| n != 0)
}

/// `body-controller-state`: the lock, the doors and the trunks.
fn body_reply(vehicle: &serde_json::Value) -> serde_json::Value {
    let mut closures = serde_json::Map::new();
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
            open(&vehicle[field]).map(crate::reply::closure_state),
        );
    }
    crate::reply::body(vehicle["locked"].as_bool(), closures)
}

/// `state closures`: the lock, the rear trunk and the windows.
fn closures_reply(vehicle: &serde_json::Value) -> serde_json::Value {
    // A missing lock state is left out: the dashboard keeps the one it had
    // (VehicleState.js), and the windows known still count.
    let mut closures = crate::reply::Closures {
        locked: vehicle["locked"].as_bool(),
        door_open_trunk_rear: open(&vehicle["rt"]),
        ..Default::default()
    };
    for (window, field) in
        closures
            .windows()
            .into_iter()
            .zip(["fd_window", "fp_window", "rd_window", "rp_window"])
    {
        *window = open(&vehicle[field]);
    }
    closures.reply()
}

/// `state climate`. The Fleet API's temperatures are in Celsius, whatever
/// the car shows.
fn climate_reply(climate: &serde_json::Value) -> serde_json::Value {
    crate::reply::Climate {
        inside_temp_celsius: climate["inside_temp"].as_f64(),
        driver_temp_setting: climate["driver_temp_setting"].as_f64(),
        is_climate_on: climate["is_climate_on"].as_bool(),
    }
    .reply()
}

/// `state charge`.
fn charge_reply(charge: &serde_json::Value) -> serde_json::Value {
    crate::reply::Charge {
        battery_level: charge["battery_level"].as_f64(),
        // The car's ChargingState variants, by the names Tesla sends.
        charging_state: charge["charging_state"]
            .as_str()
            .and_then(crate::reply::charging_state),
        charge_port_door_open: charge["charge_port_door_open"].as_bool(),
        charge_limit_soc: charge["charge_limit_soc"].as_f64(),
        charge_current_request: charge["charge_current_request"].as_f64(),
        charging_amps: None,
    }
    .reply()
}

/// Asks Tesla to wake the car (billed: the most of its budget). `wait_online`
/// then waits for it.
pub(crate) async fn wake_up(car: Car<'_>) -> Result<(), FleetError> {
    let Car {
        client,
        base,
        access,
        vin,
    } = car;
    send(
        client.post(vehicles(base, &format!("/{vin}/wake_up"))),
        access,
    )
    .await
    .map(drop)
}

/// Waits until Tesla's servers see the car online, up to `deadline`,
/// checking every `every`. Tesla took the wake: a check lost (the network)
/// or refused for now (408, 429, a server error) is asked again, not the wake's
/// failure. A refused token is the caller's to replace, and to wait again
/// with, without a second `wake_up`. Not online in time, the car last seen
/// offline is said so (`WakeOffline`): no connection, not slow to wake.
pub(crate) async fn wait_online(
    car: Car<'_>,
    deadline: Instant,
    every: Duration,
) -> Result<(), FleetError> {
    let mut offline = false;
    loop {
        match car_state(car).await {
            Ok(state) if state == "online" => return Ok(()),
            Ok(state) => offline = state == "offline",
            Err(error) if error.transient() => {}
            Err(error) => return Err(error),
        }
        if Instant::now() + every > deadline {
            return Err(if offline {
                FleetError::WakeOffline
            } else {
                FleetError::WakeTimedOut
            });
        }
        tokio::time::sleep(every).await;
    }
}

/// Carries one message to the car through Tesla's servers and returns the
/// car's answer: vehicle-command's internet connector, from Rust.
pub(crate) async fn signed_command(
    car: Car<'_>,
    message: &[u8],
) -> Result<Vec<u8>, crate::tesla_ble::SendResult> {
    use crate::tesla_ble::SendResult;
    use base64ct::Encoding;
    #[derive(Deserialize)]
    struct Reply {
        response: Option<String>,
    }
    let Car {
        client,
        base,
        access,
        vin,
    } = car;
    let body = serde_json::json!({ "routable_message": base64ct::Base64::encode_string(message) });
    let response = client
        .post(vehicles(base, &format!("/{vin}/signed_command")))
        .bearer_auth(access)
        .json(&body)
        .send()
        .await
        .map_err(|e| {
            let message = format!("Tesla cannot be reached: {}", crate::http::cause(&e));
            if crate::http::not_sent(&e) {
                SendResult::NotSent(message)
            } else {
                SendResult::Uncertain(message)
            }
        })?;
    let status = response.status();
    let text = crate::http::text(response)
        .await
        .map_err(|e| SendResult::Uncertain(format!("Tesla's answer was lost: {e}")))?;
    let asleep = status == reqwest::StatusCode::SERVICE_UNAVAILABLE
        || (status == reqwest::StatusCode::REQUEST_TIMEOUT && text.contains("vehicle is offline"));
    if asleep {
        return Err(SendResult::NotSent(ASLEEP.into()));
    }
    if !status.is_success() {
        let message = format!("Tesla answered {}: {}", status.as_u16(), tesla_says(&text));
        // As vehicle-command: a refused request was not carried out; a
        // server error may have been.
        return Err(if crate::http::may_have_run(status) {
            SendResult::Uncertain(message)
        } else {
            SendResult::NotSent(message)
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
    access: std::sync::Arc<Zeroizing<String>>,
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
                match signed_command(
                    Car {
                        client: &client,
                        base: &base,
                        access: &access,
                        vin: &vin,
                    },
                    &message,
                )
                .await
                {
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

    /// A car of `fake_tesla`'s whose `vehicle_data` Tesla refuses (429).
    pub(crate) const REFUSED_DATA: &str = "5YJ3E1EA0PF100429";
    /// One that fell asleep though its record says online: `vehicle_data`
    /// answers 408.
    pub(crate) const NAPPING: &str = "5YJ3E1EA0PF100408";
    /// One whose first state check after `wake_up` refuses the access token
    /// (revoked meanwhile).
    pub(crate) const WAKE_REVOKED: &str = "5YJ3E1EA0PF100401";
    /// For `fake_tesla`'s list: the account's cars are not listed (503).
    pub(crate) const LIST_BUSY: &str = "list busy";
    /// For `fake_tesla`'s list: it times out (408).
    pub(crate) const LIST_TIMEOUT: &str = "list timeout";
    /// For `fake_tesla`'s list: its answer cannot be read.
    pub(crate) const LIST_GARBLED: &str = "list garbled";
    /// For `fake_tesla`'s list: the cars are on its next page (more than
    /// its 100), their records still served.
    pub(crate) const LIST_PAGED: &str = "list paged";

    /// Serves `/token` and `/api/1/vehicles` (listing `vins`). Each refresh
    /// spends its token and answers the next (`refresh-2`, ...); a spent or
    /// unknown one is `login_required`, as Tesla answers. The car is asleep
    /// until `wake_up`: `vehicle_data` answers 408 till then. `signed_command`
    /// answers bytes that are no message.
    #[expect(clippy::too_many_lines, reason = "one fake server, read top to bottom")]
    pub(crate) async fn fake_tesla(
        vins: &'static [&'static str],
    ) -> (String, Arc<Mutex<Vec<Received>>>) {
        let received = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&received);
        let next = Mutex::new(1u32);
        let awake = std::sync::atomic::AtomicBool::new(false);
        let revoked = std::sync::atomic::AtomicBool::new(false);
        let base = crate::test_server::serve(move |request| {
            let path = request.path.as_str();
            let authorization = request.authorization();
            let form = request.form();
            log.lock().unwrap().push(super::testing::Received {
                path: path.to_string(),
                authorization: authorization.clone(),
                form: form.clone(),
                body: request.body.clone(),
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
            } else if bearer && car("") && path.contains(WAKE_REVOKED) && revoked.swap(false, std::sync::atomic::Ordering::SeqCst) {
                (
                    "401 Unauthorized",
                    serde_json::json!({ "error": "token revoked" }),
                )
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
                revoked.store(true, std::sync::atomic::Ordering::SeqCst);
                (
                    "200 OK",
                    serde_json::json!({ "response": { "state": "asleep" } }),
                )
            } else if bearer
                && vins.iter().any(|vin| {
                    path.starts_with(&format!("/api/1/vehicles/{vin}/vehicle_data?"))
                })
            {
                if path.contains(REFUSED_DATA) {
                    (
                        "429 Too Many Requests",
                        serde_json::json!({ "error": "rate limited" }),
                    )
                } else if awake.load(std::sync::atomic::Ordering::SeqCst) && !path.contains(NAPPING) {
                    ("200 OK", vehicle_data_reply())
                } else {
                    (
                        "408 Request Timeout",
                        serde_json::json!({ "error": "vehicle unavailable: vehicle is offline or asleep" }),
                    )
                }
            } else if bearer && car("/signed_command") {
                ("200 OK", serde_json::json!({ "response": "3q2+7w==" }))
            } else if path == "/api/1/vehicles" && bearer && vins.contains(&LIST_BUSY) {
                (
                    "503 Service Unavailable",
                    serde_json::json!({ "error": "busy" }),
                )
            } else if path == "/api/1/vehicles" && bearer && vins.contains(&LIST_TIMEOUT) {
                (
                    "408 Request Timeout",
                    serde_json::json!({ "error": "timeout" }),
                )
            } else if path == "/api/1/vehicles" && bearer && vins.contains(&LIST_GARBLED) {
                ("200 OK", serde_json::json!({ "unexpected": true }))
            } else if path == "/api/1/vehicles" && bearer {
                let paged = vins.contains(&LIST_PAGED);
                let list: Vec<_> = vins
                    .iter()
                    .filter(|_| !paged)
                    .map(|vin| serde_json::json!({ "vin": vin, "state": "asleep" }))
                    .collect();
                (
                    "200 OK",
                    serde_json::json!({ "response": list, "count": list.len() }),
                )
            } else if bearer && path.starts_with("/api/1/vehicles/") {
                // A car not on the account.
                (
                    "404 Not Found",
                    serde_json::json!({ "error": "not_found" }),
                )
            } else {
                (
                    "401 Unauthorized",
                    serde_json::json!({ "error": "invalid bearer token" }),
                )
            };
            crate::test_server::Reply::json(status, &reply)
        })
        .await;
        (base, received)
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use crate::rt;
    use crate::runtime::{Ran, Way};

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
            has_car(Car {
                client: &client,
                base: &base,
                access: &first.access.token,
                vin: VIN,
            })
            .await
            .unwrap();
            let second = refresh(&client, &token_url, "client-id", &first.refresh)
                .await
                .unwrap();
            let spent = refresh(&client, &token_url, "client-id", &first.refresh).await;
            // A code refused is not a login that expired.
            let refused = exchange(&client, &token_url, &login, "another-code").await;
            assert!(
                matches!(refused, Err(FleetError::CodeRefused)),
                "{:?}",
                refused.err()
            );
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
            *crate::sync::lock(&core.fleet_endpoints) = Endpoints::at(&base);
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
                region: Region::Europe,
                // Shown again for the next login.
                redirect_uri: REDIRECT.into(),
            })
        );
        let config = std::fs::read_to_string(dir.path().join("config.json")).unwrap();
        for secret in ["secret", REFRESH, ACCESS] {
            assert!(!config.contains(secret), "{secret} is in config.json");
        }
        drop(core);
        // Restarted: no access token in memory, so a refresh.
        let core = crate::core::Core::new(dir.path(), None).unwrap();
        *crate::sync::lock(&core.fleet_endpoints) = Endpoints::at(&base);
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
        *crate::sync::lock(&core.fleet_endpoints) = Endpoints::at(&base);
        rt::test_block_on(async {
            // The saved token is the new one: the spent one would fail.
            assert_eq!(*core.fleet_access_token().await.unwrap(), "access-3");
            core.forget_fleet().await.unwrap();
            assert!(core.fleet_access_token().await.is_err());
        });
        assert_eq!(core.remote(), crate::config::Remote::default());
    }

    /// Logs `core` in to the fake Tesla at `base`: refresh-1 in the vault,
    /// access-1 in memory.
    async fn log_in(core: &crate::core::Core, base: &str) {
        try_log_in(core, base).await.unwrap();
    }

    async fn try_log_in(core: &crate::core::Core, base: &str) -> Result<Option<String>, String> {
        *crate::sync::lock(&core.fleet_endpoints) = Endpoints::at(base);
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
    }

    /// The answer of a login started before (its page left open, then
    /// finished) does not spend the login started since: that one still
    /// finishes.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn an_old_logins_answer_leaves_the_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), VIN, crate::config::VinState::Paired);
        let state = |url: &str| {
            url::Url::parse(url)
                .unwrap()
                .query_pairs()
                .find(|(k, _)| k == "state")
                .unwrap()
                .1
                .into_owned()
        };
        let finished = rt::test_block_on(async {
            let (base, _) = fake_tesla(&[VIN]).await;
            *crate::sync::lock(&core.fleet_endpoints) = Endpoints::at(&base);
            let old = core
                .start_fleet_login("client-id", "secret", REDIRECT, Region::Europe)
                .unwrap();
            let new = core
                .start_fleet_login("client-id", "secret", REDIRECT, Region::Europe)
                .unwrap();
            let refused = core
                .finish_fleet_login(&format!("{REDIRECT}?code=the-code&state={}", state(&old)))
                .await;
            assert!(refused.is_err());
            core.finish_fleet_login(&format!("{REDIRECT}?code=the-code&state={}", state(&new)))
                .await
        });
        assert!(finished.is_ok(), "{finished:?}");
    }

    /// The car check after the code exchange lost to Tesla being busy: the
    /// login is kept (its code is spent). A car not on the account still
    /// refuses it.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_login_whose_car_check_fails_for_now_is_kept() {
        const LISTS: [&[&str]; 3] = [&[LIST_BUSY], &[LIST_TIMEOUT], &[LIST_GARBLED]];
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), VIN, crate::config::VinState::Paired);
        // Tesla busy, the list timed out, its answer unreadable: no answer
        // on the car, the login kept.
        for list in LISTS {
            let dir = tempfile::tempdir().unwrap();
            let core =
                crate::core::testing::fake_core(dir.path(), VIN, crate::config::VinState::Paired);
            let warning = rt::test_block_on(async {
                let (base, _) = fake_tesla(list).await;
                try_log_in(&core, &base).await
            });
            assert!(core.remote().fleet_api.is_some(), "{list:?}: {warning:?}");
            // Not said to be checked: it was not.
            assert!(
                warning
                    .as_ref()
                    .is_ok_and(|w| w.as_deref().is_some_and(|w| w.contains("not checked"))),
                "{list:?}: {warning:?}"
            );
        }
        // The car past the list's first page: on the account all the same.
        let paged = rt::test_block_on(async {
            let (base, _) = fake_tesla(&[VIN, LIST_PAGED]).await;
            try_log_in(&core, &base).await
        });
        assert_eq!(paged, Ok(None));
        assert!(core.remote().fleet_api.is_some());
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), VIN, crate::config::VinState::Paired);
        let refused = rt::test_block_on(async {
            let (base, _) = fake_tesla(&[]).await;
            try_log_in(&core, &base).await
        });
        assert_eq!(refused, Err(FleetError::NoCar.to_string()));
        assert!(core.remote().fleet_api.is_none());
    }

    /// The refresh token stored by the vault, without what it is for.
    fn stored(saved: &std::path::Path) -> String {
        let stored: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(saved).unwrap()).unwrap();
        stored["token"].as_str().unwrap().to_string()
    }

    /// A login whose settings are not saved says so, and its tokens are
    /// never used with the app before: the refresh token is bound to its
    /// app (`core/bound.rs`), so one for another app is refused, Tesla not
    /// asked.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_login_not_saved_is_never_used_with_the_app_before() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.json");
        let core =
            crate::core::testing::fake_core(dir.path(), VIN, crate::config::VinState::Paired);
        let (base, received) = rt::test_block_on(async {
            let (base, received) = fake_tesla(&[VIN]).await;
            log_in(&core, &base).await;
            (base, received)
        });
        drop(core);
        // The settings name another app than the one that logged in (a
        // login whose own were not saved).
        let edited = std::fs::read_to_string(&config)
            .unwrap()
            .replace("\"client-id\"", "\"app-before\"");
        std::fs::write(&config, edited).unwrap();
        let core = crate::core::Core::new(dir.path(), None).unwrap();
        *crate::sync::lock(&core.fleet_endpoints) = Endpoints::at(&base);
        assert_eq!(core.remote().fleet_api.unwrap().client_id, "app-before");
        received.lock().unwrap().clear();
        let refused = rt::test_block_on(core.fleet_access_token());
        assert!(refused.unwrap_err().to_string().contains("another app"));
        assert!(
            received.lock().unwrap().is_empty(),
            "Tesla was asked with another app's token"
        );
        // A login whose settings cannot be saved says so, its access token
        // not kept.
        std::fs::remove_file(&config).unwrap();
        std::fs::create_dir_all(config.join("in-the-way")).unwrap();
        let failed = rt::test_block_on(try_log_in(&core, &base));
        assert!(failed.unwrap_err().contains("log in again"));
        assert!(rt::test_block_on(core.fleet_tokens.lock()).access.is_none());
    }

    /// A login the vault does not take is said: in use, but lost if the
    /// app quits before a later save works.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_login_the_vault_refuses_is_said() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), VIN, crate::config::VinState::Paired);
        let saved = dir.path().join("test-vault-fleet_refresh_token");
        let warning = rt::test_block_on(async {
            let (base, _) = fake_tesla(&[VIN]).await;
            assert_eq!(try_log_in(&core, &base).await, Ok(None));
            std::fs::set_permissions(&saved, std::fs::Permissions::from_mode(0o400)).unwrap();
            core.end_secret_pauses().await;
            try_log_in(&core, &base).await.unwrap()
        });
        assert!(
            warning
                .as_deref()
                .is_some_and(|w| w.contains("not stored yet")),
            "{warning:?}"
        );
    }

    /// A refresh token the vault does not take stays in memory: it is the
    /// login (the saved one is spent), used for the next refresh and saved
    /// once the vault takes it.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_refresh_token_the_vault_refuses_is_kept_until_saved() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), VIN, crate::config::VinState::Paired);
        let saved = dir.path().join("test-vault-fleet_refresh_token");
        let writable = |yes: bool| {
            let mode = if yes { 0o600 } else { 0o400 };
            std::fs::set_permissions(&saved, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        rt::test_block_on(async {
            let (base, _) = fake_tesla(&[VIN]).await;
            log_in(&core, &base).await;
            writable(false);
            core.fleet_tokens.lock().await.access = None;
            assert_eq!(*core.fleet_access_token().await.unwrap(), "access-2");
            assert_eq!(stored(&saved), "refresh-1");
            // The kept token refreshes: the saved one is spent.
            core.fleet_tokens.lock().await.access = None;
            assert_eq!(*core.fleet_access_token().await.unwrap(), "access-3");
            writable(true);
            core.end_secret_pauses().await;
            assert_eq!(*core.fleet_access_token().await.unwrap(), "access-3");
        });
        assert_eq!(stored(&saved), "refresh-3");
    }

    /// The dashboard's status is one command: a refused `vehicle_data`
    /// (billed) is asked for once, not once per part: a 429, or a 408 from
    /// a car asleep though its record said online.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_refused_status_asks_tesla_once() {
        for (vin, said) in [(REFUSED_DATA, "429"), (NAPPING, ASLEEP_STATUS)] {
            let dir = tempfile::tempdir().unwrap();
            let core =
                crate::core::testing::fake_core(dir.path(), vin, crate::config::VinState::Paired);
            let received = rt::test_block_on(async {
                let (base, received) = fake_tesla(&[REFUSED_DATA, NAPPING]).await;
                log_in(&core, &base).await;
                assert!(core.run("wake", &[]).await.unwrap().ok);
                received.lock().unwrap().clear();
                let read = core
                    .read_status(
                        core.vin(),
                        &tokio_util::sync::CancellationToken::default(),
                        None,
                    )
                    .await;
                assert!(!read.ok);
                assert!(read.stderr.contains(said), "{vin}: {}", read.stderr);
                assert_eq!(read.via, "fleet_api");
                let log = received.lock().unwrap().clone();
                log
            });
            let data_reads = received
                .iter()
                .filter(|r| r.path.contains("/vehicle_data?"))
                .count();
            assert_eq!(data_reads, 1, "{vin}");
        }
    }

    /// A car that does not come online in time is said as such, not as
    /// an "unexpected answer from Tesla".
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_car_not_awake_in_time_says_so() {
        use crate::test_server::Reply;
        let waited = rt::test_block_on(async {
            let base = crate::test_server::serve(|_| {
                Reply::json(
                    "200 OK",
                    &serde_json::json!({ "response": { "state": "asleep" } }),
                )
            })
            .await;
            let client = crate::http::client().unwrap();
            wait_online(
                Car {
                    client: &client,
                    base: &base,
                    access: "token",
                    vin: "5YJ3E1EA0PF100003",
                },
                Instant::now(),
                Duration::from_millis(10),
            )
            .await
        });
        let Err(error) = waited else {
            panic!("woke");
        };
        assert!(matches!(error, FleetError::WakeTimedOut));
        assert!(!error.to_string().contains("unexpected"), "{error}");
        // Offline throughout (the wake is the user's, so it was sent): the
        // answer says why waiting longer may not help.
        let waited = rt::test_block_on(async {
            let base = crate::test_server::serve(|_| {
                Reply::json(
                    "200 OK",
                    &serde_json::json!({ "response": { "state": "offline" } }),
                )
            })
            .await;
            let client = crate::http::client().unwrap();
            wait_online(
                Car {
                    client: &client,
                    base: &base,
                    access: "token",
                    vin: "5YJ3E1EA0PF100003",
                },
                Instant::now(),
                Duration::from_millis(10),
            )
            .await
        });
        let Err(error) = waited else {
            panic!("woke");
        };
        assert!(matches!(error, FleetError::WakeOffline), "{error}");
        assert!(error.to_string().contains("offline"), "{error}");
        // One check that times out (408) while waiting: asked again, the
        // wake (billed, sent) not ended by it.
        let waited = rt::test_block_on(async {
            let asked = std::sync::atomic::AtomicUsize::new(0);
            let base = crate::test_server::serve(move |_| {
                if asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                    Reply::json(
                        "408 Request Timeout",
                        &serde_json::json!({ "error": "timeout" }),
                    )
                } else {
                    Reply::json(
                        "200 OK",
                        &serde_json::json!({ "response": { "state": "online" } }),
                    )
                }
            })
            .await;
            let client = crate::http::client().unwrap();
            wait_online(
                Car {
                    client: &client,
                    base: &base,
                    access: "token",
                    vin: "5YJ3E1EA0PF100003",
                },
                Instant::now() + Duration::from_secs(2),
                Duration::from_millis(10),
            )
            .await
        });
        assert!(waited.is_ok(), "{waited:?}");
    }

    /// A token refresh dropped halfway (an action cutting the reading
    /// short, the app quitting) still saves the new refresh token: Tesla
    /// spent the old one as it answered.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_refresh_dropped_halfway_still_saves_the_new_login() {
        use crate::test_server::Reply;
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), VIN, crate::config::VinState::Paired);
        let saved = dir.path().join("test-vault-fleet_refresh_token");
        rt::test_block_on(async {
            let (base, _) = fake_tesla(&[VIN]).await;
            log_in(&core, &base).await;
            core.fleet_tokens.lock().await.access = None;
            // Tesla answers the refresh after the caller has gone.
            let slow = crate::test_server::listen(|mut stream| async move {
                if crate::test_server::read_request(&mut stream)
                    .await
                    .is_some()
                {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    let tokens = serde_json::json!({
                        "access_token": "access-new",
                        "refresh_token": "refresh-new",
                        "expires_in": 28800,
                        "token_type": "Bearer"
                    });
                    crate::test_server::answer(&mut stream, Reply::json("200 OK", &tokens)).await;
                }
            })
            .await;
            crate::sync::lock(&core.fleet_endpoints).token_url = format!("{slow}/token");
            let dropped =
                tokio::time::timeout(Duration::from_millis(100), core.fleet_access_token()).await;
            assert!(dropped.is_err(), "the refresh was not under way");
            // As quitting does.
            core.unstoppable.close();
            core.unstoppable.wait().await;
        });
        assert_eq!(stored(&saved), "refresh-new");
    }

    /// A refresh whose answer has no new refresh token keeps the one it
    /// spent (OAuth lets the server keep it valid), and an `expires_in`
    /// written otherwise than a whole number still gives the tokens: they
    /// were issued, and dropping them would end the login.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn an_unusual_token_answer_keeps_the_tokens() {
        use crate::test_server::Reply;
        let tokens = rt::test_block_on(async {
            let base = crate::test_server::serve(|_| {
                Reply::json(
                    "200 OK",
                    &serde_json::json!({ "access_token": "access-new", "expires_in": "3600" }),
                )
            })
            .await;
            let client = crate::http::client_without_redirects().unwrap();
            refresh(&client, &format!("{base}/token"), "client", "refresh-old").await
        });
        let tokens = tokens.unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(tokens.access.token.as_str(), "access-new");
        assert_eq!(tokens.refresh.as_str(), "refresh-old");
        let json = |text: &str| serde_json::from_str::<serde_json::Value>(text).unwrap();
        assert_eq!(lifetime(Some(&json("3600"))), Duration::from_secs(3600));
        assert_eq!(
            lifetime(Some(&json("3600.5"))),
            Duration::from_secs_f64(3600.5)
        );
        assert_eq!(lifetime(Some(&json(r#""60""#))), Duration::from_secs(60));
        assert_eq!(lifetime(None), Duration::from_hours(8));
        assert_eq!(lifetime(Some(&json("-1"))), Duration::from_hours(8));
        assert_eq!(
            lifetime(Some(&json("1e300"))),
            Duration::from_hours(30 * 24)
        );
    }

    /// An expired login: the dashboard's status asks the token server once,
    /// and says it.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn an_expired_login_asks_the_token_server_once() {
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), VIN, crate::config::VinState::Paired);
        let received = rt::test_block_on(async {
            let (base, received) = fake_tesla(&[VIN]).await;
            log_in(&core, &base).await;
            {
                // The access token spent, the refresh token no longer good.
                let mut held = core.fleet_tokens.lock().await;
                held.access = None;
                let _ = held.refresh.set(Zeroizing::new("revoked".into()));
            }
            received.lock().unwrap().clear();
            let read = core
                .read_status(
                    core.vin(),
                    &tokio_util::sync::CancellationToken::default(),
                    None,
                )
                .await;
            assert_eq!(read.stderr, FleetError::LoginRequired.to_string());
            let log = received.lock().unwrap().clone();
            log
        });
        let token_requests = received
            .iter()
            .filter(|r| r.path.ends_with("/token"))
            .count();
        assert_eq!(token_requests, 1);
    }

    /// Tesla's 421 (the account in the other region) says what to do, not
    /// a bare status.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn an_account_in_the_other_region_is_said() {
        use crate::test_server::Reply;
        let checked = rt::test_block_on(async {
            let base = crate::test_server::serve(|_| {
                Reply::json(
                    "421 Misdirected Request",
                    &serde_json::json!({ "error": "user out of region" }),
                )
            })
            .await;
            has_car(Car {
                client: &crate::http::client().unwrap(),
                base: &base,
                access: "access",
                vin: VIN,
            })
            .await
        });
        assert!(
            matches!(checked, Err(FleetError::WrongRegion)),
            "{checked:?}"
        );
        assert!(checked.unwrap_err().to_string().contains("other region"));
    }

    /// An offline car is not said asleep: Wake Vehicle (billed) cannot
    /// reach it either.
    #[test]
    fn an_offline_car_is_not_said_asleep() {
        let offline = not_online("offline", FleetError::AsleepForCommand);
        assert!(matches!(offline, FleetError::Offline));
        assert!(!offline.to_string().contains("Wake"), "{offline}");
        assert!(matches!(
            not_online("asleep", FleetError::AsleepForCommand),
            FleetError::AsleepForCommand
        ));
        // A state Tesla did not give, or one not documented: not "asleep",
        // which would steer the user to a billed Wake.
        for state in ["", "updating", "driving"] {
            let said = not_online(state, FleetError::AsleepForCommand);
            assert!(matches!(said, FleetError::Protocol(_)), "{state}: {said}");
            assert!(!said.to_string().contains("Wake"), "{said}");
        }
    }

    /// Every charging state the car has goes through, by its name: one
    /// left out would leave the dashboard on the state before (Start
    /// offered while it calibrates).
    #[test]
    fn every_charging_state_is_read() {
        for state in [
            "Unknown",
            "Disconnected",
            "NoPower",
            "Starting",
            "Charging",
            "Complete",
            "Stopped",
            "Calibrating",
        ] {
            let reply = charge_reply(&serde_json::json!({ "charging_state": state }));
            assert_eq!(
                reply["chargeState"]["chargingState"],
                serde_json::json!({ state: {} })
            );
        }
        let reply = charge_reply(&serde_json::json!({ "charging_state": "Warp" }));
        assert!(reply["chargeState"].get("chargingState").is_none());
    }

    /// A token refused while a Wake waits (revoked meanwhile) is replaced
    /// and the wait goes on: `wake_up`, billed, is not sent again.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_token_refused_while_waking_does_not_wake_again() {
        let dir = tempfile::tempdir().unwrap();
        let core = crate::core::testing::fake_core(
            dir.path(),
            WAKE_REVOKED,
            crate::config::VinState::Paired,
        );
        let (woken, received) = rt::test_block_on(async {
            let (base, received) = fake_tesla(&[WAKE_REVOKED]).await;
            log_in(&core, &base).await;
            received.lock().unwrap().clear();
            let woken = core.run("wake", &[]).await.unwrap();
            let log = received.lock().unwrap().clone();
            (woken, log)
        });
        assert!(woken.ok, "{}", woken.stderr);
        let wakes = received
            .iter()
            .filter(|r| r.path.ends_with("/wake_up"))
            .count();
        assert_eq!(wakes, 1);
        assert!(received.iter().any(|r| r.path.ends_with("/token")));
    }

    /// A Wake for a car Tesla already sees online answers at once, from the
    /// free state check: `wake_up`, billed, is sent only to a car asleep.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn waking_a_car_already_online_sends_no_wake_up() {
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), VIN, crate::config::VinState::Paired);
        let received = rt::test_block_on(async {
            let (base, received) = fake_tesla(&[VIN]).await;
            log_in(&core, &base).await;
            received.lock().unwrap().clear();
            assert!(core.run("wake", &[]).await.unwrap().ok);
            let woken = core.run("wake", &[]).await.unwrap();
            assert!(woken.ok, "{}", woken.stderr);
            let log = received.lock().unwrap().clone();
            log
        });
        let wakes = received
            .iter()
            .filter(|r| r.path.ends_with("/wake_up"))
            .count();
        assert_eq!(wakes, 1, "the second Wake woke an online car again");
        assert_eq!(
            received[0].path,
            format!("/api/1/vehicles/{VIN}"),
            "not checked first"
        );
    }

    /// A destination shared away from the car goes through Tesla when
    /// logged in, as commands do: Tesla is asked whether the car is awake.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_destination_goes_through_tesla_away_from_the_car() {
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), VIN, crate::config::VinState::Paired);
        let (sent, received) = rt::test_block_on(async {
            let (base, received) = fake_tesla(&[VIN]).await;
            log_in(&core, &base).await;
            assert!(core.run("wake", &[]).await.unwrap().ok);
            received.lock().unwrap().clear();
            assert!(core.destination_goes_remote());
            let sent = core.share_destination("geo:45.4642,9.19").await.unwrap();
            let log = received.lock().unwrap().clone();
            (sent, log)
        });
        assert!(sent.0, "{}", sent.2);
        assert_eq!(received[0].path, format!("/api/1/vehicles/{VIN}"));
    }

    /// Checking the login with a token Tesla has revoked gets a new one and
    /// passes, as a command does: no new login needed.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn checking_the_login_replaces_a_refused_token() {
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), VIN, crate::config::VinState::Paired);
        let checked = rt::test_block_on(async {
            let (base, _) = fake_tesla(&[VIN]).await;
            log_in(&core, &base).await;
            core.fleet_tokens.lock().await.access = Some(Access {
                token: Zeroizing::new("revoked".into()),
                refresh_at: crate::clock::BootInstant::now() + Duration::from_secs(3600),
            });
            core.check_fleet().await
        });
        assert_eq!(checked, Ok(()));
    }

    /// A phone key that hears the car, its link not up yet (its connect
    /// held, as the phone wakes beside the car).
    fn hearing(core: &crate::core::Core, vin: &str) {
        use crate::tesla_ble::fake;
        fake::script(
            vin,
            fake::Script {
                hold: vec![fake::CONNECT],
                ..fake::Script::default()
            },
        );
        rt::test_block_on(core.start_phone_key()).unwrap();
        fake::observe_target(vin, fake::ObservationKind::Advertisement, 0, 7, 0);
        let deadline = Instant::now() + Duration::from_secs(3);
        while !core.phone_key_reaches_car() {
            assert!(Instant::now() < deadline, "the car was never heard");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!core.phone_key_linked(), "linked: not the case tested");
    }

    /// Next to the car, its link not up yet: a command goes over Bluetooth,
    /// not to Tesla (which would find it asleep, or have no coverage).
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_car_heard_takes_commands_over_bluetooth_before_its_link_is_up() {
        const CAR: &str = "5YJ3E1EA0PF200061";
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), CAR, crate::config::VinState::Paired);
        rt::test_block_on(async {
            let (base, _) = fake_tesla(&[CAR]).await;
            log_in(&core, &base).await;
        });
        let unlock = crate::commands::Command::Unlock;
        assert_eq!(core.route(unlock, &[]), crate::core::Route::Fleet);
        hearing(&core, CAR);
        assert_eq!(core.route(unlock, &[]), crate::core::Route::Bluetooth);
        crate::tesla_ble::fake::release(CAR);
        rt::test_block_on(core.stop_phone_key());
    }

    /// Sent to Tesla, found asleep, and the car heard by then: handed to
    /// Bluetooth, which wakes it for free, rather than "wake it first".
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_command_tesla_finds_asleep_goes_over_bluetooth_if_the_car_is_heard() {
        const CAR: &str = "5YJ3E1EA0PF200062";
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), CAR, crate::config::VinState::Paired);
        rt::test_block_on(async {
            let (base, _) = fake_tesla(&[CAR]).await;
            log_in(&core, &base).await;
        });
        hearing(&core, CAR);
        let unlock = crate::commands::Command::Unlock;
        let operation = crate::protocol_commands::parse(unlock, &[]).unwrap();
        let ran = rt::test_block_on(core.run_through_fleet(
            core.vin(),
            Some(unlock),
            crate::protocol_commands::domain(unlock),
            None,
            operation,
            true,
        ));
        assert!(ran.is_err(), "not handed to Bluetooth: {:?}", ran.ok());
        crate::tesla_ble::fake::release(CAR);
        rt::test_block_on(core.stop_phone_key());
    }

    /// The edge of range: the phone key linked to the car, and its next
    /// operations as `planned` (by operation code) says: the link found
    /// gone, a command left unanswered.
    fn at_the_edge(core: &crate::core::Core, car: &str, planned: &[(u32, u32)]) {
        use crate::tesla_ble::fake;
        fake::script(car, fake::Script::default());
        rt::test_block_on(core.start_phone_key()).unwrap();
        fake::observe_target(car, fake::ObservationKind::Advertisement, 0, 7, 0);
        let deadline = Instant::now() + Duration::from_secs(3);
        while !core.phone_key_linked() {
            assert!(Instant::now() < deadline, "the phone key never linked");
            std::thread::sleep(Duration::from_millis(10));
        }
        let mut by_code: std::collections::HashMap<u32, std::collections::VecDeque<fake::Planned>> =
            std::collections::HashMap::new();
        for &(code, status) in planned {
            by_code.entry(code).or_default().push_back(fake::Planned {
                status,
                error: if status == 0 {
                    String::new()
                } else {
                    "no answer".into()
                },
                close: None,
            });
        }
        fake::script(
            car,
            fake::Script {
                planned: by_code,
                ..fake::Script::default()
            },
        );
    }

    /// At the edge of range a command whose Bluetooth link was gone as it
    /// connected (nothing sent) is said not sent, and goes through Tesla:
    /// it did not run. Not once the app is quitting: it would go out after
    /// the app is gone.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_command_bluetooth_did_not_send_goes_through_tesla() {
        use crate::tesla_ble::fake;
        const CAR: &str = "5YJ3E1EA0PF200063";
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), CAR, crate::config::VinState::Paired);
        let received = rt::test_block_on(async {
            let (base, received) = fake_tesla(&[CAR]).await;
            log_in(&core, &base).await;
            assert!(core.run("wake", &[]).await.unwrap().ok);
            received
        });
        // The link found gone as the command connects: nothing sent.
        at_the_edge(&core, CAR, &[(fake::CONNECT, fake::NOT_CONNECTED)]);
        let unlock = crate::commands::Command::Unlock;
        let over_bluetooth = rt::test_block_on(core.run("unlock", &[])).unwrap();
        assert!(
            !over_bluetooth.ok && over_bluetooth.not_sent,
            "{over_bluetooth:?}"
        );
        received.lock().unwrap().clear();
        let away = rt::test_block_on(core.run_away_for(core.vin(), unlock, &[])).unwrap();
        assert!(away.ok, "{}", away.stderr);
        assert_eq!(away.via, "fleet_api");
        // Through Tesla: the car's state asked first (the fake library
        // carries the signed command itself).
        assert!(received
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.path == format!("/api/1/vehicles/{CAR}")));
        // The runtime sends it there while the app runs, never once it quits.
        let ask_via = |core: &crate::core::Core, way, route| {
            rt::test_block_on(crate::runtime::run_command(
                core,
                "r".into(),
                core.vin(),
                unlock,
                Vec::new(),
                "",
                way,
                route,
            ))
        };
        let ask = |core: &crate::core::Core| ask_via(core, Way::Decide, None);
        at_the_edge(&core, CAR, &[(fake::CONNECT, fake::NOT_CONNECTED)]);
        assert!(
            matches!(ask(&core), Ran::Away(())),
            "not handed to the way out of range"
        );
        // On the internet worker, the way it found is kept: decided again
        // it would be Bluetooth now (the phone key reaches the car), and one
        // not sent there would have nothing left to answer it. Kept, Tesla
        // hands it back for the link that came up, and on the Bluetooth
        // queue its failure is answered, not sent through Tesla again.
        at_the_edge(&core, CAR, &[(fake::CONNECT, fake::NOT_CONNECTED)]);
        let via_tesla = ask_via(&core, Way::Decide, Some(crate::core::Route::Fleet));
        assert!(matches!(via_tesla, Ran::Back(())), "not handed back");
        let Ran::Answered(crate::notification::Notification::CommandFinished { ok, stderr, .. }, _) =
            ask_via(&core, Way::Bluetooth, None)
        else {
            panic!("not answered");
        };
        assert!(!ok && !stderr.is_empty(), "{stderr}");
        at_the_edge(&core, CAR, &[(fake::CONNECT, fake::NOT_CONNECTED)]);
        core.begin_quitting();
        assert!(
            matches!(ask(&core), Ran::Answered(..)),
            "sent another way while quitting"
        );
        rt::test_block_on(core.stop_phone_key());
    }

    /// The car's name, unknown yet, is read with the status over
    /// Bluetooth, after its parts: the dashboard's own command for it held
    /// the one command's place (the quick actions disabled meanwhile), a
    /// status read gives it way. Known, it is not read again.
    #[cfg_attr(miri, ignore = "needs the async runtime")]
    #[test]
    fn the_cars_name_is_read_with_the_status() {
        use crate::tesla_ble::fake;
        const CAR: &str = "5YJ3E1EA0PF200074";
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), CAR, crate::config::VinState::Paired);
        // Every reply an empty object: each part read, the infotainment
        // awake.
        fake::script(
            CAR,
            fake::Script {
                payloads: [
                    (fake::VEHICLE_COMMAND, b"{}".to_vec()),
                    (fake::BODY_CONTROLLER_STATE, b"{}".to_vec()),
                ]
                .into(),
                ..fake::Script::default()
            },
        );
        let commands = || {
            fake::submitted(CAR)
                .iter()
                .filter(|op| **op == fake::VEHICLE_COMMAND)
                .count()
        };
        let cut = tokio_util::sync::CancellationToken::new();
        let read = |core: &crate::core::Core| {
            let before = commands();
            let read = rt::test_block_on(core.read_status(
                core.vin(),
                &cut,
                Some(crate::core::Route::Bluetooth),
            ));
            assert!(read.ok, "{}", read.stderr);
            commands() - before
        };
        let unnamed = read(&core);
        core.remember_vehicle_name(CAR, "Teresa");
        let named = read(&core);
        assert_eq!(unnamed, named + 1, "the name not read with the status");
    }

    /// A command the Bluetooth queue decided goes over Bluetooth runs
    /// there, though the way, asked again, would now be Tesla (the link
    /// gone in between): not on that queue through Tesla, which would hold
    /// it for the network's time.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_command_decided_for_bluetooth_is_not_decided_again() {
        const CAR: &str = "5YJ3E1EA0PF200073";
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), CAR, crate::config::VinState::Paired);
        rt::test_block_on(async {
            let (base, _) = fake_tesla(&[CAR]).await;
            log_in(&core, &base).await;
            assert!(core.run("wake", &[]).await.unwrap().ok);
        });
        assert!(!core.phone_key_reaches_car());
        let ran = rt::test_block_on(crate::runtime::run_command(
            &core,
            "r".into(),
            core.vin(),
            crate::commands::Command::Unlock,
            Vec::new(),
            "",
            Way::Decide,
            Some(crate::core::Route::Bluetooth),
        ));
        let Ran::Answered(crate::notification::Notification::CommandFinished { via, .. }, _) = ran
        else {
            panic!("not answered");
        };
        assert_eq!(via, "", "decided again, run through Tesla");
    }

    /// A command Tesla hands back on the internet worker (the car asleep
    /// there, the phone key linked to it) is not run over Bluetooth on that
    /// worker, outside the Bluetooth queue, where a settings save would cut
    /// it: it goes back to that queue, its place kept.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_command_tesla_hands_back_goes_to_the_bluetooth_queue() {
        use crate::tesla_ble::fake;
        const CAR: &str = "5YJ3E1EA0PF200072";
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), CAR, crate::config::VinState::Paired);
        rt::test_block_on(async {
            let (base, _) = fake_tesla(&[CAR]).await;
            log_in(&core, &base).await;
        });
        at_the_edge(&core, CAR, &[]);
        let sent = || {
            fake::submitted(CAR)
                .iter()
                .filter(|op| [fake::CONNECT, fake::VEHICLE_COMMAND].contains(op))
                .count()
        };
        let before = sent();
        let ran = rt::test_block_on(crate::runtime::run_command(
            &core,
            "r".into(),
            core.vin(),
            crate::commands::Command::ClimateOn,
            Vec::new(),
            "",
            Way::Decide,
            Some(crate::core::Route::Fleet),
        ));
        assert_eq!(sent(), before, "run over Bluetooth on the internet worker");
        assert!(
            matches!(ran, Ran::Back(())),
            "not handed to the Bluetooth queue"
        );
        rt::test_block_on(core.stop_phone_key());
    }

    /// Opening the app after the phone slept keeps a phone-key link that
    /// is up: the link itself can wake the phone (field tests), and a link
    /// lost meanwhile is found by presence's status poll, due by then.
    /// Recycled, a working link dropped at every return to the app.
    #[cfg_attr(miri, ignore = "needs the async runtime")]
    #[test]
    fn a_resume_keeps_a_link_that_is_up() {
        use crate::tesla_ble::fake;
        const CAR: &str = "5YJ3E1EA0PF200075";
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), CAR, crate::config::VinState::Paired);
        at_the_edge(&core, CAR, &[]);
        let generation = core.session_generation();
        rt::test_block_on(core.handle_resume());
        assert!(core.phone_key_linked(), "the link was dropped");
        assert_eq!(
            core.session_generation(),
            generation,
            "the session was recycled"
        );
        assert!(!fake::submitted(CAR).contains(&fake::DISCONNECT));
        rt::test_block_on(core.stop_phone_key());
    }

    /// A command whose handshake the car did not answer, its link still
    /// up, goes through Tesla all the same: Bluetooth failed already, so
    /// the link is no reason to hand it back.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_command_unanswered_over_a_live_link_goes_through_tesla() {
        use crate::tesla_ble::fake;
        const CAR: &str = "5YJ3E1EA0PF200071";
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), CAR, crate::config::VinState::Paired);
        rt::test_block_on(async {
            let (base, _) = fake_tesla(&[CAR]).await;
            log_in(&core, &base).await;
            assert!(core.run("wake", &[]).await.unwrap().ok);
        });
        at_the_edge(&core, CAR, &[(fake::CONNECT, fake::TIMED_OUT)]);
        let climate = crate::commands::Command::ClimateOn;
        let over_bluetooth = rt::test_block_on(core.run("climate-on", &[])).unwrap();
        assert!(
            !over_bluetooth.ok && over_bluetooth.not_sent,
            "{over_bluetooth:?}"
        );
        assert!(core.phone_key_linked(), "the link went down");
        let away = rt::test_block_on(core.run_away_for(core.vin(), climate, &[])).unwrap();
        assert!(away.ok, "{}", away.stderr);
        assert_eq!(away.via, "fleet_api");
        rt::test_block_on(core.stop_phone_key());
    }

    /// At the edge of range a destination Bluetooth did not send goes
    /// through Tesla, as a command does: handed to the internet worker,
    /// which answers it. Not once the app is quitting.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_destination_bluetooth_did_not_send_goes_through_tesla() {
        use crate::runtime::{dispatch_share, Dispatched, ExecutorRequest};
        use crate::tesla_ble::fake;
        const CAR: &str = "5YJ3E1EA0PF200064";
        const PLACE: &str = "geo:45.4642,9.19";
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), CAR, crate::config::VinState::Paired);
        let received = rt::test_block_on(async {
            let (base, received) = fake_tesla(&[CAR]).await;
            log_in(&core, &base).await;
            assert!(core.run("wake", &[]).await.unwrap().ok);
            received
        });
        let share = |core: &crate::core::Core, way| {
            let request = ExecutorRequest::ShareDestination {
                request_id: "s".into(),
                text: PLACE.into(),
                vin: core.vin(),
                slot: None,
                way: Way::Decide,
            };
            rt::test_block_on(dispatch_share(core, request, way))
        };
        at_the_edge(&core, CAR, &[(fake::CONNECT, fake::NOT_CONNECTED)]);
        let Dispatched::Away(away) = share(&core, Some(crate::core::Route::Bluetooth)) else {
            panic!("not handed to the way out of range");
        };
        received.lock().unwrap().clear();
        let Dispatched::Answered(
            crate::notification::Notification::ShareFinished { ok, error, .. },
            _,
        ) = rt::test_block_on(dispatch_share(
            &core,
            *away,
            Some(crate::core::Route::Fleet),
        ))
        else {
            panic!("not a destination's answer");
        };
        assert!(ok, "{error}");
        assert!(received
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.path == format!("/api/1/vehicles/{CAR}")));
        // Found for Tesla on the internet worker, the phone key linked
        // meanwhile: handed back to the Bluetooth queue, not sent there.
        at_the_edge(&core, CAR, &[]);
        let Dispatched::Back(back) = share(&core, Some(crate::core::Route::Fleet)) else {
            panic!("not handed back to the Bluetooth queue");
        };
        assert!(matches!(
            *back,
            ExecutorRequest::ShareDestination {
                way: Way::Bluetooth,
                ..
            }
        ));
        at_the_edge(&core, CAR, &[(fake::CONNECT, fake::NOT_CONNECTED)]);
        core.begin_quitting();
        assert!(
            matches!(
                share(&core, Some(crate::core::Route::Bluetooth)),
                Dispatched::Answered(..)
            ),
            "sent another way while quitting"
        );
        rt::test_block_on(core.stop_phone_key());
    }

    /// A command that may have run (its link up, its answer lost) is never
    /// tried again through Tesla: it is said uncertain, as over Bluetooth.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_command_that_may_have_run_is_not_tried_through_tesla() {
        use crate::tesla_ble::fake;
        const CAR: &str = "5YJ3E1EA0PF200064";
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), CAR, crate::config::VinState::Paired);
        let received = rt::test_block_on(async {
            let (base, received) = fake_tesla(&[CAR]).await;
            log_in(&core, &base).await;
            assert!(core.run("wake", &[]).await.unwrap().ok);
            received
        });
        // Sent, its answer lost: it may have run.
        at_the_edge(&core, CAR, &[(fake::VEHICLE_COMMAND, fake::TIMED_OUT)]);
        received.lock().unwrap().clear();
        let outcome = rt::test_block_on(core.run("unlock", &[])).unwrap();
        assert!(!outcome.ok);
        assert_eq!(outcome.via, "");
        assert!(received.lock().unwrap().is_empty(), "asked Tesla too");
        rt::test_block_on(core.stop_phone_key());
    }

    /// A command through Tesla does not wait for the phone key: starting
    /// it (its gate held, a vault prompt maybe) leaves it alone.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_command_through_tesla_does_not_wait_for_the_phone_key() {
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), VIN, crate::config::VinState::Paired);
        let outcome = rt::test_block_on(async {
            let (base, _) = fake_tesla(&[VIN]).await;
            log_in(&core, &base).await;
            assert!(core.run("wake", &[]).await.unwrap().ok);
            let _starting = core.hold_phone_key_gate().await;
            tokio::time::timeout(Duration::from_secs(5), core.run("unlock", &[])).await
        });
        let outcome = outcome.expect("waited for the phone key").unwrap();
        assert!(outcome.ok, "{}", outcome.stderr);
    }

    /// A command asked for one car that runs after the VIN changed (it
    /// waited in the queue) is refused, not sent to the other car.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_command_for_a_car_no_longer_configured_is_not_sent() {
        const OTHER: &str = "5YJ3E1EA0PF100002";
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), VIN, crate::config::VinState::Paired);
        let (outcome, received) = rt::test_block_on(async {
            let (base, received) = fake_tesla(&[VIN, OTHER]).await;
            log_in(&core, &base).await;
            assert!(core.run("wake", &[]).await.unwrap().ok);
            let asked_for = core.vin();
            core.set_config(OTHER, "", "phone", 20, 5).await.unwrap();
            received.lock().unwrap().clear();
            let outcome = core.run_for(asked_for, "unlock", &[]).await.unwrap();
            // A destination too.
            let shared = core
                .share_destination_for(asked_for, "geo:45.4642,9.19", Way::Away, None)
                .await
                .unwrap()
                .expect("through Tesla: never handed back");
            assert!(
                !shared.ok && shared.stderr.contains("VIN changed"),
                "{}",
                shared.stderr
            );
            let log = received.lock().unwrap().clone();
            (outcome, log)
        });
        assert!(!outcome.ok);
        assert!(outcome.stderr.contains("VIN changed"), "{}", outcome.stderr);
        assert!(
            received.is_empty(),
            "{:?}",
            received.iter().map(|r| &r.path).collect::<Vec<_>>()
        );
    }

    /// Renamed through Tesla, the car shows its new name, as over
    /// Bluetooth.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_car_renamed_through_tesla_shows_its_new_name() {
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), VIN, crate::config::VinState::Paired);
        let renamed = rt::test_block_on(async {
            let (base, _) = fake_tesla(&[VIN]).await;
            log_in(&core, &base).await;
            assert!(core.run("wake", &[]).await.unwrap().ok);
            core.run("set-vehicle-name", &["Nuova".into()])
                .await
                .unwrap()
        });
        assert!(renamed.ok, "{}", renamed.stderr);
        assert_eq!(core.vehicle_name(), "Nuova");
    }

    /// A login whose refresh token the vault refuses still logs in: the
    /// token is kept, used for the next refresh, and saved once it can be.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_login_the_vault_refuses_is_kept_until_saved() {
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), VIN, crate::config::VinState::Paired);
        // A directory where the secret's file goes: every store fails.
        let saved = dir.path().join("test-vault-fleet_refresh_token");
        std::fs::create_dir(&saved).unwrap();
        rt::test_block_on(async {
            let (base, _) = fake_tesla(&[VIN]).await;
            log_in(&core, &base).await;
            assert_eq!(core.remote().mode, crate::config::RemoteMode::FleetApi);
            core.fleet_tokens.lock().await.access = None;
            assert_eq!(*core.fleet_access_token().await.unwrap(), "access-2");
            std::fs::remove_dir(&saved).unwrap();
            core.end_secret_pauses().await;
            assert_eq!(*core.fleet_access_token().await.unwrap(), "access-2");
        });
        assert_eq!(stored(&saved), "refresh-2");
    }

    /// An access token Tesla refuses before it expires is dropped and
    /// replaced, once: the command goes on with the new one.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_refused_access_token_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), VIN, crate::config::VinState::Paired);
        let received = rt::test_block_on(async {
            let (base, received) = fake_tesla(&[VIN]).await;
            log_in(&core, &base).await;
            core.fleet_tokens.lock().await.access = Some(Access {
                token: Zeroizing::new("revoked".into()),
                refresh_at: crate::clock::BootInstant::now() + Duration::from_secs(3600),
            });
            let read = core.run("state", &["charge".into()]).await.unwrap();
            assert_eq!(read.stderr, ASLEEP_STATUS);
            let log = received.lock().unwrap().clone();
            log
        });
        let car = format!("/api/1/vehicles/{VIN}");
        let reads: Vec<&str> = received
            .iter()
            .filter(|r| r.path == car)
            .map(|r| r.authorization.as_str())
            .collect();
        assert_eq!(reads, ["Bearer revoked", "Bearer access-2"]);
    }

    /// Tesla took the wake: a failed state check while waiting is asked
    /// again, not the wake's failure.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_lost_check_does_not_fail_the_wake() {
        use crate::test_server::Reply;
        let woke = rt::test_block_on(async {
            let checks = std::sync::atomic::AtomicUsize::new(0);
            let base = crate::test_server::serve(move |request| {
                if request.path.ends_with("/wake_up") {
                    return Reply::text("200 OK", r#"{"response":{"state":"asleep"}}"#);
                }
                // Refused for now, then lost to Tesla's server.
                match checks.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                    0 => Reply::text("429 Too Many Requests", r#"{"error":"rate limited"}"#),
                    1 => Reply::text("503 Service Unavailable", "upstream error"),
                    _ => Reply::text("200 OK", r#"{"response":{"state":"online"}}"#),
                }
            })
            .await;
            let client = crate::http::client().unwrap();
            wake_up(Car {
                client: &client,
                base: &base,
                access: ACCESS,
                vin: VIN,
            })
            .await
            .unwrap();
            wait_online(
                Car {
                    client: &client,
                    base: &base,
                    access: ACCESS,
                    vin: VIN,
                },
                Instant::now() + Duration::from_secs(2),
                Duration::from_millis(10),
            )
            .await
        });
        assert!(woke.is_ok(), "{woke:?}");
    }

    /// A server answering every request with `status` and `body`.
    async fn answering(status: &'static str, body: &'static str) -> String {
        crate::test_server::serve(move |_| crate::test_server::Reply::text(status, body)).await
    }

    /// A token endpoint answering with something else than JSON (a proxy's
    /// error page) says what it said, not only its status.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_login_error_that_is_no_json_keeps_its_words() {
        let refused = rt::test_block_on(async {
            let base = answering("502 Bad Gateway", "<html>upstream down</html>").await;
            refresh(
                &crate::http::client().unwrap(),
                &format!("{base}/token"),
                "client-id",
                "refresh-1",
            )
            .await
        });
        let Err(FleetError::Status { status, message }) = refused else {
            panic!("{:?}", refused.err())
        };
        assert_eq!(status, 502);
        assert_eq!(message, "<html>upstream down</html>");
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
                    Car {
                        client: &crate::http::client().unwrap(),
                        base: &base,
                        access: ACCESS,
                        vin: VIN,
                    },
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
            let base = crate::test_server::dead_address().await;
            signed_command(
                Car {
                    client: &crate::http::client().unwrap(),
                    base: &base,
                    access: ACCESS,
                    vin: VIN,
                },
                &[1],
            )
            .await
        });
        assert!(
            matches!(refused, Err(SendResult::NotSent(_))),
            "{refused:?}"
        );
    }

    /// Out of range, a command or status read needs the car awake: asleep,
    /// it says so and sends nothing (waking is the user's choice, Wake).
    /// Wake asks Tesla to and waits until the car is online. The
    /// dashboard's status is one billed `vehicle_data`.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_sleeping_car_is_woken_only_by_wake() {
        use crate::commands::Command;
        let dir = tempfile::tempdir().unwrap();
        let core =
            crate::core::testing::fake_core(dir.path(), VIN, crate::config::VinState::Paired);
        let received = rt::test_block_on(async {
            let (base, received) = fake_tesla(&[VIN]).await;
            log_in(&core, &base).await;
            assert!(core.through_fleet(Command::FlashLights, &[]));
            // Key management stays on Bluetooth; of the status reads, the
            // dashboard's.
            assert!(!core.through_fleet(Command::AddKey, &[]));
            assert!(core.through_fleet(Command::State, &["charge".into()]));
            assert!(!core.through_fleet(Command::State, &["drive".into()]));
            let asleep = core.run("flash-lights", &[]).await.unwrap();
            assert!(!asleep.ok);
            assert_eq!(asleep.stderr, ASLEEP);
            received.lock().unwrap().clear();
            // The dashboard's status, the car asleep: one question to Tesla
            // (its record), and no billed read.
            let unread = core
                .read_status(
                    core.vin(),
                    &tokio_util::sync::CancellationToken::default(),
                    None,
                )
                .await;
            assert!(!unread.ok);
            assert_eq!(unread.stderr, ASLEEP_STATUS);
            assert_eq!(received.lock().unwrap().len(), 1);
            let woken = core.run("wake", &[]).await.unwrap();
            assert!(woken.ok, "{}", woken.stderr);
            // Its four parts from one `vehicle_data`.
            let read = core
                .read_status(
                    core.vin(),
                    &tokio_util::sync::CancellationToken::default(),
                    None,
                )
                .await;
            assert!(read.ok, "{}", read.stderr);
            let parts: serde_json::Value = serde_json::from_str(&read.stdout).unwrap();
            for part in ["body", "closures", "climate", "charge"] {
                assert!(parts[part].is_object(), "{part}: {parts}");
            }
            assert!(parts.get("errors").is_none(), "{parts}");
            // A single read of Diagnostics is one of its own.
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
                std::sync::Arc::new(Zeroizing::new(ACCESS.into())),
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
        use crate::reply::Read;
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
        assert_eq!(charge["batteryLevel"], 78.0);
        assert_eq!(
            charge["chargingState"],
            serde_json::json!({ "Disconnected": {} })
        );
        assert_eq!(charge["chargePortDoorOpen"], false);
        assert_eq!(charge["chargeLimitSoc"], 80.0);
        assert_eq!(charge["chargeCurrentRequest"], 16.0);
    }

    /// What Tesla did not send is left out, and a reply with nothing in it
    /// is no reading: the dashboard keeps what it had.
    #[test]
    fn missing_vehicle_data_is_no_reading() {
        use crate::reply::Read;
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

    /// A command Tesla's server read before the connection dropped may have
    /// been carried out: uncertain, not unsent. One that found no server was
    /// not.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_command_lost_after_sending_may_have_run() {
        use crate::tesla_ble::SendResult;
        let (dropped, refused) = rt::test_block_on(async {
            // The whole request read, then no answer; then nothing listens.
            let base = crate::test_server::listen_once(|mut stream| async move {
                assert!(crate::test_server::read_request(&mut stream)
                    .await
                    .is_some());
            })
            .await;
            let client = crate::http::client().unwrap();
            let dropped = signed_command(
                Car {
                    client: &client,
                    base: &base,
                    access: ACCESS,
                    vin: VIN,
                },
                b"unlock",
            )
            .await;
            // Nothing listens there any more.
            let refused = signed_command(
                Car {
                    client: &client,
                    base: &base,
                    access: ACCESS,
                    vin: VIN,
                },
                b"unlock",
            )
            .await;
            (dropped, refused)
        });
        assert!(
            matches!(dropped, Err(SendResult::Uncertain(_))),
            "{dropped:?}"
        );
        assert!(
            matches!(refused, Err(SendResult::NotSent(_))),
            "{refused:?}"
        );
    }

    /// The login page stops at the redirect address, whatever Tesla's
    /// answer, and nowhere else.
    #[test]
    fn the_login_page_stops_at_the_redirect_address() {
        let redirect = "https://eel.example.com/electriceel/callback";
        for url in [
            "https://eel.example.com/electriceel/callback?code=abc&state=xyz",
            "https://eel.example.com/electriceel/callback/?code=abc",
            "https://EEL.example.com:443/electriceel/callback?error=access_denied",
            "https://eel.example.com/electriceel/callback#fragment",
        ] {
            assert!(is_redirect(url, redirect), "{url}");
        }
        for url in [
            "https://auth.tesla.com/oauth2/v3/authorize?redirect_uri=https://eel.example.com/electriceel/callback",
            "https://eel.example.com/electriceel/other",
            "https://eel.example.com:8443/electriceel/callback",
            "http://eel.example.com/electriceel/callback",
            "https://eel.example.com.evil.com/electriceel/callback",
            "about:blank",
            "",
        ] {
            assert!(!is_redirect(url, redirect), "{url}");
        }
        assert!(is_redirect(
            "https://eel.example.com/?code=1",
            "https://eel.example.com"
        ));
        assert!(is_redirect(
            "https://eel.example.com?code=1",
            "https://eel.example.com/"
        ));
        // An international name, as typed and as the browser may show it.
        assert!(is_redirect(
            "https://xn--bcher-kva.example/cb?code=1",
            "https://bücher.example/cb"
        ));
    }

    /// Tesla's errors read as its words, not its JSON.
    #[test]
    fn teslas_errors_are_shown_in_its_words() {
        assert_eq!(
            tesla_says(
                r#"{"response":null,"error":"vehicle unavailable: vehicle is offline or asleep","error_description":""}"#
            ),
            "vehicle unavailable: vehicle is offline or asleep"
        );
        assert_eq!(
            tesla_says(r#"{"error":"invalid_grant","error_description":"refresh token expired"}"#),
            "invalid_grant (refresh token expired)"
        );
        assert_eq!(
            tesla_says("  upstream connect error  "),
            "upstream connect error"
        );
    }

    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_car_not_on_the_account_is_said_plainly() {
        let error = rt::test_block_on(async {
            let (base, _) = fake_tesla(&["5YJ3E1EA0PF100002"]).await;
            has_car(Car {
                client: &crate::http::client().unwrap(),
                base: &base,
                access: ACCESS,
                vin: VIN,
            })
            .await
        })
        .unwrap_err();
        assert!(matches!(error, FleetError::NoCar), "{error}");
    }
}
