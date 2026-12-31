//! Away from the car: Home Assistant (`ha.rs`) and Tesla's Fleet API
//! (`fleet.rs`) from the core's side. Which way a command goes, the tokens
//! and logins, the dashboard's status read through either, and commands
//! signed for Tesla's servers. `docs/architecture.md`, "Away from the car".
use super::{
    lock, Command, Core, Domain, Duration, OperationError, ProtocolClient, Route, RunOutcome, Vin,
    COMMAND_VIN_CHANGED, INTERNET_COMMAND_SECONDS, INTERNET_CONNECT_SECONDS, VIN_CHANGED,
};
use crate::rt;
use std::sync::Arc;

/// Home Assistant connected: how many of the car's controls (Tesla Fleet's
/// entities) and telemetry readings (Tesla Fleet Telemetry's) it has, and
/// what the user must know (the token not stored yet).
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct HomeAssistantConnected {
    pub(crate) controls: usize,
    pub(crate) readings: usize,
    pub(crate) warning: Option<String>,
}

/// Why nothing is asked of a car: no VIN set.
const NO_VIN: &str = "set the car's VIN first";

/// The HTTP client for Home Assistant and Tesla, its redirects answered,
/// not followed; what kept it from being made, as text.
fn web_client() -> Result<reqwest::Client, String> {
    crate::http::client_without_redirects().map_err(|e| e.to_string())
}

/// A Fleet API access token, shared by an attempt and what follows it.
type FleetToken = Arc<zeroize::Zeroizing<String>>;

/// How long a Tesla login may take, from its page to its redirect: then
/// it is wiped, its client secret with it.
const FLEET_LOGIN_EXPIRY: Duration = Duration::from_mins(15);

impl Core {
    /// How commands reach the car out of Bluetooth range.
    pub(crate) fn remote(&self) -> crate::config::Remote {
        lock(&self.cfg).remote.clone()
    }

    /// Chooses how commands reach the car out of Bluetooth range. The
    /// others keep their settings and tokens, so choosing one again needs no
    /// connecting.
    pub(crate) fn set_remote(&self, mode: crate::config::RemoteMode) -> Result<(), String> {
        self.save_config(|cfg| {
            if !cfg.remote.ready(mode) {
                return Err("connect it first".to_string());
            }
            cfg.remote.mode = mode;
            Ok(())
        })
    }

    /// The car's VIN, or why there is none to ask anything of.
    fn configured_vin(&self) -> Result<Vin, String> {
        self.vin().ok_or_else(|| NO_VIN.to_string())
    }

    /// The Tesla login's settings, or that there is none.
    fn fleet_login(&self) -> Result<crate::config::FleetApi, String> {
        self.remote()
            .fleet_api
            .ok_or_else(|| "log in to Tesla in Settings first".to_string())
    }

    /// Deletes Home Assistant's token from the vault and its settings,
    /// after a connection under way.
    pub(crate) async fn forget_home_assistant(&self) -> Result<(), String> {
        let _change = self.home_assistant_change.lock().await;
        self.home_assistant_token.lock().await.forget()?;
        self.save_config(|cfg| {
            cfg.remote.home_assistant = None;
            if cfg.remote.mode == crate::config::RemoteMode::HomeAssistant {
                cfg.remote.mode = crate::config::RemoteMode::Off;
            }
            Ok(())
        })
    }

    pub(super) fn fleet_token_url(&self) -> String {
        lock(&self.fleet_endpoints).token_url.clone()
    }

    pub(super) fn fleet_api_base(&self, region: crate::config::Region) -> String {
        lock(&self.fleet_endpoints)
            .api_base
            .clone()
            .unwrap_or_else(|| region.base_url().to_string())
    }

    /// Drops the login under way, its client secret with it (the login's
    /// copy wiped; copies made on the way, as in the request's JSON, are
    /// only freed): the login page closed without one.
    pub(crate) fn cancel_fleet_login(&self) {
        *lock(&self.fleet_login) = None;
    }

    /// Starts a Fleet API login with the user's developer app: the address
    /// of Tesla's login page, for the web view.
    pub(crate) fn start_fleet_login(
        &self,
        client_id: &str,
        client_secret: &str,
        redirect_uri: &str,
        region: crate::config::Region,
    ) -> Result<String, String> {
        self.configured_vin()?;
        let (login, url) =
            crate::fleet::Login::start(client_id, client_secret, redirect_uri, region)
                .map_err(|e| e.to_string())?;
        let began = crate::clock::BootInstant::now();
        *lock(&self.fleet_login) = Some((began, login));
        // Wiped once expired, though the page never said it closed (its
        // cancel lost to a full queue): the secret is not kept.
        let pending = Arc::clone(&self.fleet_login);
        drop(rt::spawn(async move {
            tokio::time::sleep(FLEET_LOGIN_EXPIRY).await;
            let mut pending = lock(&pending);
            if pending.as_ref().is_some_and(|(at, _)| *at == began) {
                *pending = None;
            }
        }));
        Ok(url)
    }

    /// Finishes the login from the redirect `url` the web view stopped at:
    /// exchanges its code, checks the car is on the account, keeps the
    /// refresh token in the vault and the Fleet API as the way out of
    /// Bluetooth range. Logged in, it may still have something the user
    /// must be told (`Some`): the car was not checked, or the login is not
    /// stored yet.
    pub(crate) async fn finish_fleet_login(&self, url: &str) -> Result<Option<String>, String> {
        // Held throughout: a logout asked for meanwhile comes after it.
        let mut held = self.fleet_tokens.lock().await;
        let vin = self.configured_vin()?;
        // Taken only by its own answer: an older login's (its page left
        // open, then finished) leaves the one started since.
        let (login, code) = {
            let mut pending = lock(&self.fleet_login);
            let (began, login) = pending
                .as_ref()
                .ok_or("no login under way: start it again")?;
            if began.elapsed() >= FLEET_LOGIN_EXPIRY {
                *pending = None;
                return Err("no login under way: start it again".into());
            }
            let code = login.code(url).map_err(|e| e.to_string())?;
            let (_, login) = pending.take().ok_or("no login under way: start it again")?;
            (login, code)
        };
        let client = web_client()?;
        // Quitting drops the exchange and the check: nothing is written
        // before them (the login before stays), and the code is spent.
        let tokens = self
            .until_quit(crate::fleet::exchange(
                &client,
                &self.fleet_token_url(),
                &login,
                &code,
            ))
            .await?
            .map_err(|e| e.to_string())?;
        // Only a definite answer refuses the login (`refuses_login`): the
        // code is spent, and a check lost to the network, Tesla busy or an
        // answer not understood would throw away a good one. Commands say it
        // later if the car is not on the account.
        let mut warnings = Vec::new();
        match self
            .until_quit(crate::fleet::has_car(crate::fleet::Car {
                client: &client,
                base: &self.fleet_api_base(login.region),
                access: &tokens.access.token,
                vin: vin.as_str(),
            }))
            .await?
        {
            Err(error) if !error.refuses_login() => {
                crate::keylog::log(
                    "core",
                    &format!("Tesla login kept, its car not checked: {error}"),
                );
                warnings.push(format!(
                    "the car was not checked ({error}): check the login later"
                ));
            }
            checked => checked.map_err(|e| e.to_string())?,
        }
        // The car checked is this one's.
        if self.vin() != Some(vin) {
            return Err(VIN_CHANGED.into());
        }
        // Bound to its app (`bound.rs`): its settings not saved, it is
        // never used with the client ID before. One the vault refused is
        // kept until saved (`StoredSecret`): it is the login.
        if let Err(error) = held
            .refresh
            .set(super::bound::bind(&login.client_id, &tokens.refresh))
        {
            warnings.push(not_stored("the login", &error));
        }
        held.access = Some(tokens.access);
        let fleet = crate::config::FleetApi {
            client_id: login.client_id.clone(),
            region: login.region,
            redirect_uri: login.redirect_uri.clone(),
        };
        self.save_config(|cfg| {
            if cfg.vin != Some(vin) {
                return Err(VIN_CHANGED.to_string());
            }
            cfg.remote.mode = crate::config::RemoteMode::FleetApi;
            cfg.remote.fleet_api = Some(fleet);
            Ok(())
        })
        .map_err(|error| {
            // Not this login's settings: its access token goes too.
            held.access = None;
            format!("{error}: log in again")
        })?;
        Ok(warning(&warnings))
    }

    /// A current access token: the one in memory, else a refresh with the
    /// token in the vault (a command is the user's: the read may prompt).
    /// The new refresh token is saved before the access token is used; one
    /// the vault did not take is kept and saved again at a later call, once
    /// the pause after a refusal is over (`StoredSecret`).
    pub(crate) async fn fleet_access_token(
        &self,
    ) -> Result<zeroize::Zeroizing<String>, crate::fleet::FleetError> {
        use crate::fleet::FleetError;
        let setup = |message: &str| FleetError::Setup(message.into());
        let mut held = Arc::clone(&self.fleet_tokens).lock_owned().await;
        // Read under the lock: a logout or a new login comes first.
        let fleet = self.fleet_login().map_err(|e| setup(&e))?;
        held.refresh.retry_save();
        if let Some(current) = held.access.as_ref().filter(|a| a.fresh()) {
            return Ok(current.token.clone());
        }
        let refresh_token = super::bound::secret_for(
            &mut held.refresh,
            &fleet.client_id,
            "no Tesla login: log in in Settings",
            "the Tesla login is another app's: log in again in Settings",
        )
        .map_err(FleetError::Setup)?;
        let client = crate::http::client_without_redirects()?;
        let token_url = self.fleet_token_url();
        // A task of its own, holding the lock, run to its end even if this
        // call is dropped (an action cutting a reading short, the app
        // quitting, which waits for it): once Tesla answers, the old
        // refresh token is spent, and only the new one, saved, keeps the
        // login.
        let refreshed = self.unstoppable.spawn(async move {
            let tokens =
                crate::fleet::refresh(&client, &token_url, &fleet.client_id, &refresh_token)
                    .await?;
            // The new one replaces it, for the same app (kept until saved
            // if refused).
            let _ = held
                .refresh
                .set(super::bound::bind(&fleet.client_id, &tokens.refresh));
            let token = tokens.access.token.clone();
            held.access = Some(tokens.access);
            Ok(token)
        });
        refreshed
            .await
            .unwrap_or_else(|_| Err(setup("the Tesla login was not refreshed")))
    }

    /// Ends the secrets' pauses after a refusal (`StoredSecret`), for tests
    /// that try again at once.
    #[cfg(test)]
    pub(crate) async fn end_secret_pauses(&self) {
        self.home_assistant_token.lock().await.end_pause();
        self.fleet_tokens.lock().await.refresh.end_pause();
    }

    /// Drops the access token Tesla refused, unless a newer one replaced
    /// it meanwhile: the next call refreshes.
    pub(super) async fn drop_fleet_access(&self, refused: &str) {
        let mut held = self.fleet_tokens.lock().await;
        if held
            .access
            .as_ref()
            .is_some_and(|access| access.token.as_str() == refused)
        {
            held.access = None;
        }
    }

    /// Checks the Fleet API login works now (a refresh when due, and the
    /// account's list of cars, which never wakes the car).
    pub(crate) async fn check_fleet(&self) -> Result<(), String> {
        let vin = self.configured_vin()?;
        let fleet = self.fleet_login()?;
        let client = web_client()?;
        let base = self.fleet_api_base(fleet.region);
        let (client, base) = (&client, &base);
        // The check is cancelled at quit; a token refresh before it is not
        // (`with_fleet_token`: Tesla spends the old token).
        self.with_fleet_token(|token| async move {
            self.until_quit(crate::fleet::has_car(crate::fleet::Car {
                client,
                base,
                access: &token,
                vin: vin.as_str(),
            }))
            .await
            .unwrap_or_else(|quitting| Err(crate::fleet::FleetError::Setup(quitting)))
        })
        .await
        .map(drop)
        .map_err(|e| e.to_string())
    }

    /// Runs `attempt` with a current access token: its result, and the
    /// token it went with. A token Tesla refuses (revoked before it expired)
    /// is dropped and `attempt` run once more with a new one.
    pub(super) async fn with_fleet_token<T, Attempt, Done>(
        &self,
        mut attempt: Attempt,
    ) -> Result<(T, FleetToken), crate::fleet::FleetError>
    where
        Attempt: FnMut(FleetToken) -> Done,
        Done: std::future::Future<Output = Result<T, crate::fleet::FleetError>>,
    {
        use crate::fleet::FleetError;
        let mut retried = false;
        loop {
            let token = Arc::new(self.fleet_access_token().await?);
            match attempt(Arc::clone(&token)).await {
                Err(FleetError::Unauthorized) if !retried => {
                    retried = true;
                    self.drop_fleet_access(&token).await;
                }
                done => return done.map(|value| (value, token)),
            }
        }
    }

    /// Deletes the Fleet API's refresh token from the vault and its
    /// settings.
    pub(crate) async fn forget_fleet(&self) -> Result<(), String> {
        let mut held = self.fleet_tokens.lock().await;
        held.refresh.forget()?;
        held.access = None;
        *lock(&self.fleet_login) = None;
        self.save_config(|cfg| {
            cfg.remote.fleet_api = None;
            if cfg.remote.mode == crate::config::RemoteMode::FleetApi {
                cfg.remote.mode = crate::config::RemoteMode::Off;
            }
            Ok(())
        })
    }

    /// Finds the car in Home Assistant at `url` and, once found, keeps the
    /// token in the vault and Home Assistant as the way out of Bluetooth
    /// range. How many of the car's controls (Tesla Fleet) and telemetry
    /// readings (Tesla Fleet Telemetry) were found.
    pub(crate) async fn connect_home_assistant(
        &self,
        url: &str,
        token: &str,
    ) -> Result<HomeAssistantConnected, String> {
        let _change = self.home_assistant_change.lock().await;
        let vin = self.configured_vin()?;
        // Its origin only: an address copied from the browser carries the
        // page's path (`/lovelace/0`), and Home Assistant serves its API
        // from its root.
        let origin = crate::ha::origin(url).ok_or(
            "not an address: give it whole, as http://homeassistant.local:8123 or https://…",
        )?;
        let url = origin.clone();
        // Connecting again may keep the stored token, for the same server
        // only: never sent to another host, port or scheme typed meanwhile.
        let stored_token = if token.trim().is_empty() {
            let saved = self
                .remote()
                .home_assistant
                .and_then(|ha| crate::ha::origin(&ha.url));
            if saved.as_deref() != Some(origin.as_str()) {
                return Err("a new address: give its access token too".into());
            }
            Some(self.home_assistant_token_for(&origin).await?)
        } else {
            None
        };
        let token = stored_token.as_deref().map_or(token.trim(), |t| t.as_str());
        // Redirects answered, not followed: the token goes only where typed.
        let client = web_client()?;
        let found = self
            .until_quit(crate::ha::discover(&client, &url, token, vin.as_str()))
            .await?
            .map_err(|e| e.to_string())?;
        // Which telemetry readings there are (keys only, no entity names).
        let telemetry: Vec<&str> = found
            .entities
            .keys()
            .filter_map(|key| key.strip_prefix(crate::ha::TELEMETRY))
            .collect();
        crate::keylog::log(
            "core",
            &format!(
                "Home Assistant telemetry entities: {}",
                if telemetry.is_empty() {
                    "none".to_string()
                } else {
                    telemetry.join(", ")
                }
            ),
        );
        // Another car's entities are not saved, nor the token for them.
        if self.vin() != Some(vin) {
            return Err(VIN_CHANGED.into());
        }
        // The saved token, unchanged, is not written again (a store deletes
        // it first). A new one is bound to this address (`bound.rs`): its
        // settings not saved, it is never sent to the address before. One
        // the vault refused is kept until saved (`StoredSecret`).
        let mut warnings = Vec::new();
        let mut held = self.home_assistant_token.lock().await;
        if stored_token.is_none() {
            if let Err(error) = held.set(super::bound::bind(&origin, token)) {
                warnings.push(not_stored("the token", &error));
            }
        } else if let Some(error) = held.unsaved() {
            // Kept from before, still only in memory (its save tried again
            // as it was read): said again, quitting still loses it.
            warnings.push(not_stored("the token", &error));
        }
        drop(held);
        let (controls, readings) = (
            crate::ha::controls(&found.entities),
            crate::ha::readings(&found.entities),
        );
        let saved = self.update_config(
            |cfg| {
                // The VIN changed while Home Assistant was read: these are
                // another car's entities.
                if cfg.vin != Some(vin) {
                    return Err(VIN_CHANGED.to_string());
                }
                cfg.remote.mode = crate::config::RemoteMode::HomeAssistant;
                cfg.remote.home_assistant = Some(crate::config::HomeAssistant { url, found });
                Ok(())
            },
            |error| OperationError::Persist(error).to_string(),
        );
        saved.map_err(|error| format!("{error}: connect again"))?;
        Ok(HomeAssistantConnected {
            controls,
            readings,
            warning: warning(&warnings),
        })
    }

    /// The status parts `parts` read through Home Assistant at once
    /// (`ha::read_all`): each one's reply or why it is empty; Home
    /// Assistant not answering fails them all.
    pub(super) async fn home_assistant_status(
        &self,
        parts: &[crate::reply::Read],
    ) -> Result<Vec<Result<String, String>>, String> {
        let (crate::config::HomeAssistant { url, found }, token) =
            self.home_assistant_with_token().await?;
        let client = web_client()?;
        crate::ha::read_all(&client, &url, &token, &found, parts)
            .await
            .map(|read| {
                read.into_iter()
                    .map(|part| part.map_err(|e| e.to_string()))
                    .collect()
            })
            .map_err(|e| e.to_string())
    }

    /// The car's `vehicle_data` through Tesla's servers, for the status:
    /// one billed request for all its parts.
    pub(super) async fn fleet_status(
        &self,
        expected: Option<Vin>,
    ) -> Result<serde_json::Value, String> {
        let fleet = self.fleet_login()?;
        let car = expected.ok_or(NO_VIN)?;
        let client = web_client()?;
        let base = self.fleet_api_base(fleet.region);
        let (on, at) = (&client, &base);
        self.with_fleet_token(|token| async move {
            self.fleet_vehicle_data(crate::fleet::Car {
                client: on,
                base: at,
                access: &token,
                vin: car.as_str(),
            })
            .await
        })
        .await
        .map(|(data, _)| data)
        .map_err(|e| e.to_string())
    }

    /// The token for Home Assistant at `origin`, read from the vault the
    /// first time: refused when it was given for another address
    /// (`bound.rs`). A command is the user's: the read may show the unlock
    /// prompt. One the vault lost is saved again first (`StoredSecret`). An
    /// async lock: a second caller waits for the prompt without holding up
    /// a runtime worker.
    async fn home_assistant_token_for(
        &self,
        origin: &str,
    ) -> Result<zeroize::Zeroizing<String>, String> {
        super::bound::secret_for(
            &mut *self.home_assistant_token.lock().await,
            origin,
            "no Home Assistant token: connect it in Settings",
            "Home Assistant's token is for another address: connect again in Settings",
        )
    }

    /// The token held, whatever it is for (tests).
    #[cfg(test)]
    pub(crate) async fn home_assistant_token(&self) -> Result<zeroize::Zeroizing<String>, String> {
        super::bound::secret(&mut *self.home_assistant_token.lock().await)?
            .ok_or_else(|| "no Home Assistant token".into())
    }

    /// Home Assistant's settings and the token for their address: a token
    /// for another (a connect's, its settings not saved, or saved as this
    /// was read) is refused, never sent there.
    async fn home_assistant_with_token(
        &self,
    ) -> Result<(crate::config::HomeAssistant, zeroize::Zeroizing<String>), String> {
        let settings = self
            .remote()
            .home_assistant
            .ok_or("Home Assistant is not set up")?;
        let origin =
            crate::ha::origin(&settings.url).ok_or("Home Assistant's address is not one")?;
        let token = self.home_assistant_token_for(&origin).await?;
        Ok((settings, token))
    }

    /// Whether `cmd` goes through Home Assistant now (`route`).
    #[cfg(test)]
    pub(crate) fn through_home_assistant(&self, cmd: Command, args: &[String]) -> bool {
        self.route(cmd, args) == Route::HomeAssistant
    }

    /// Whether `cmd` goes through Tesla's Fleet API now (`route`).
    #[cfg(test)]
    pub(crate) fn through_fleet(&self, cmd: Command, args: &[String]) -> bool {
        self.route(cmd, args) == Route::Fleet
    }

    /// Whether Home Assistant is the way out of range and can do `cmd`.
    fn home_assistant_can(&self, cmd: Command, args: &[String]) -> bool {
        lock(&self.cfg)
            .remote
            .home_assistant()
            .is_some_and(|ha| crate::ha::supports(&ha.found.entities, ha.found.celsius, cmd, args))
    }

    /// Whether Tesla's Fleet API is the way out of range and can do `cmd`.
    fn fleet_can(&self, cmd: Command, args: &[String]) -> bool {
        lock(&self.cfg).remote.fleet_api().is_some()
            && (crate::fleet::supports(cmd) || crate::reply::read_plan(cmd, args).is_some())
    }

    /// The way out of range that can do `cmd`, the phone key's reach left
    /// aside: for a command Bluetooth did not send (`RunOutcome::not_sent`).
    pub(crate) fn way_away(&self, cmd: Command, args: &[String]) -> Option<Route> {
        if self.home_assistant_can(cmd, args) {
            Some(Route::HomeAssistant)
        } else if self.fleet_can(cmd, args) {
            Some(Route::Fleet)
        } else {
            None
        }
    }

    pub(super) async fn run_through_home_assistant(
        &self,
        cmd: Command,
        args: &[String],
    ) -> RunOutcome {
        // Redirects answered, not followed (`ha::call_service`).
        let ran = match (self.home_assistant_with_token().await, web_client()) {
            (Err(error), _) | (_, Err(error)) => Err(error),
            (
                Ok((
                    crate::config::HomeAssistant {
                        url,
                        found: entities,
                    },
                    token,
                )),
                Ok(client),
            ) => {
                // A status read answers with the car's reply; a command
                // with nothing.
                let done = if let Some(what) = crate::reply::read_plan(cmd, args) {
                    crate::ha::read(&client, &url, &token, &entities, what).await
                } else {
                    crate::ha::run(&client, &url, &token, &entities, cmd, args)
                        .await
                        .map(|()| String::new())
                };
                done.map_err(|e| e.to_string())
            }
        };
        match ran {
            Ok(stdout) => RunOutcome::ok(stdout),
            Err(error) => RunOutcome::failed(error),
        }
    }

    /// Whether the car is within the phone key's reach: linked, or heard
    /// just now (it connects as a command goes). Next to the car, commands
    /// go over Bluetooth, even before its link is up again (the phone just
    /// woke, say): through Tesla they would find the car asleep, or no
    /// coverage at all.
    pub(crate) fn phone_key_reaches_car(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(|session| session.is_connected() || session.hears_car())
    }

    /// Whether the phone key has a link to the car now.
    pub(crate) fn phone_key_linked(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(ProtocolClient::is_connected)
    }

    /// Whether a destination would go through Tesla now: logged in, and the
    /// phone key does not reach the car.
    pub(crate) fn destination_goes_remote(&self) -> bool {
        self.destination_can_go_away() && !self.phone_key_reaches_car()
    }

    /// Whether a destination can go the way out of range (through Tesla:
    /// logged in), the phone key's reach aside: for one Bluetooth did not
    /// send.
    pub(crate) fn destination_can_go_away(&self) -> bool {
        lock(&self.cfg).remote.fleet_api().is_some()
    }

    /// Which way the command `cmd` goes now: the one place it is decided.
    /// The submit, the queues and `run_for` each ask again, as the phone
    /// key's link may have come or gone meanwhile.
    /// Bluetooth when the phone key reaches the car (`phone_key_reaches_car`),
    /// else the way out of range that can do it (`way_away`), if any.
    pub(crate) fn route(&self, cmd: Command, args: &[String]) -> Route {
        if self.phone_key_reaches_car() {
            return Route::Bluetooth;
        }
        self.way_away(cmd, args).unwrap_or(Route::Bluetooth)
    }

    /// The car's `vehicle_data`, read only while Tesla's servers see the
    /// car online (that check is free, a refused read is billed). The car's
    /// name comes with it: no read of its own.
    pub(super) async fn fleet_vehicle_data(
        &self,
        car: crate::fleet::Car<'_>,
    ) -> Result<serde_json::Value, crate::fleet::FleetError> {
        crate::fleet::online(car, crate::fleet::FleetError::Asleep).await?;
        let data = crate::fleet::vehicle_data(car).await?;
        if let Some(name) = data["vehicle_state"]["vehicle_name"]
            .as_str()
            .filter(|name| *name != self.vehicle_name())
        {
            self.remember_vehicle_name(car.vin, name);
        }
        Ok(data)
    }

    /// Wake through Tesla: the car's state first (free), and done if it is
    /// online already; else `wake_up` (billed), then the state until
    /// online. `woken` keeps the deadline once `wake_up` is sent: tried
    /// again with a new token (`with_fleet_token`), the wake only waits
    /// again, not billed twice.
    async fn fleet_wake(
        &self,
        car: crate::fleet::Car<'_>,
        woken: &std::sync::Mutex<Option<std::time::Instant>>,
    ) -> Result<(), crate::fleet::FleetError> {
        let sent = *lock(woken);
        let deadline = if let Some(deadline) = sent {
            deadline
        } else {
            if crate::fleet::car_state(car).await? == "online" {
                return Ok(());
            }
            crate::fleet::wake_up(car).await?;
            let deadline = std::time::Instant::now() + self.fleet_wake_patience();
            *lock(woken) = Some(deadline);
            deadline
        };
        crate::fleet::wait_online(car, deadline, std::time::Duration::from_secs(3)).await
    }

    /// The Fleet API's part of a command: a status read's reply is the
    /// answer; `None` when a signed command may go, the car being awake
    /// (waking it is Wake's, the user's choice: `fleet_wake`).
    pub(super) async fn fleet_ahead_of_command(
        &self,
        car: crate::fleet::Car<'_>,
        read: Option<crate::reply::Read>,
    ) -> Result<Option<String>, crate::fleet::FleetError> {
        if let Some(what) = read {
            let data = self.fleet_vehicle_data(car).await?;
            return crate::fleet::status(&data, what).map(Some);
        }
        crate::fleet::online(car, crate::fleet::FleetError::AsleepForCommand).await?;
        Ok(None)
    }

    /// Runs `cmd` through Tesla's servers, signed with the phone key. An
    /// access token Tesla refuses (revoked before it expired) is dropped,
    /// and the command tried once more with a new one. The operation comes
    /// back for Bluetooth when the phone key connected meanwhile, or, with
    /// `hand_back`, Tesla finds the car asleep or offline and the phone key
    /// hears it.
    pub(crate) async fn run_through_fleet(
        &self,
        expected: Option<Vin>,
        cmd: Option<Command>,
        domain: Domain,
        read: Option<crate::reply::Read>,
        operation: crate::tesla_ble::Operation,
        hand_back: bool,
    ) -> Result<RunOutcome, crate::tesla_ble::Operation> {
        let failed = |error: String| Ok(RunOutcome::failed(error));
        let fleet = match self.fleet_login() {
            Ok(fleet) => fleet,
            Err(error) => return failed(error),
        };
        let client = match web_client() {
            Ok(client) => client,
            Err(error) => return failed(error),
        };
        // Reads and Wake sign nothing: no key needed for them.
        let Some(car) = expected else {
            return failed(NO_VIN.into());
        };
        let base = self.fleet_api_base(fleet.region);
        let (on, at) = (&client, &base);
        // When a Wake sent its `wake_up`: its deadline.
        let woken = std::sync::Mutex::new(None);
        let woken = &woken;
        let (ahead, token) = match self
            .with_fleet_token(|token| async move {
                let car = crate::fleet::Car {
                    client: on,
                    base: at,
                    access: &token,
                    vin: car.as_str(),
                };
                if cmd == Some(Command::Wake) {
                    self.fleet_wake(car, woken)
                        .await
                        .map(|()| Some(String::new()))
                } else {
                    self.fleet_ahead_of_command(car, read).await
                }
            })
            .await
        {
            Ok(done) => done,
            // Tesla finds the car asleep or offline, and the phone key hears
            // it by now (the phone just woke beside it): over Bluetooth,
            // which wakes it, free, and needs no coverage.
            Err(
                crate::fleet::FleetError::Asleep
                | crate::fleet::FleetError::AsleepForCommand
                | crate::fleet::FleetError::Offline,
            ) if hand_back && self.phone_key_reaches_car() => return Err(operation),
            Err(error) => return failed(error.to_string()),
        };
        if let Some(stdout) = ahead {
            return Ok(RunOutcome::ok(stdout));
        }
        // Not under the phone key's gate: a command through Tesla never
        // waits for the phone key to start or stop (its own session).
        let (vin, key, _) = match self.snapshot_ungated(true) {
            Ok(snapshot) => snapshot,
            Err(error) => return failed(error.to_string()),
        };
        // Signed for the car whose state was checked, or not at all.
        if vin != car {
            return failed(COMMAND_VIN_CHANGED.into());
        }
        let Ok(library) = self.library() else {
            return failed("the protocol library is unavailable".into());
        };
        // Two round trips through Tesla's servers to connect, one per
        // command; the car checked awake. Fixed, not Bluetooth's settings:
        // its own session (`run_over_internet`), the radio left to the
        // phone key.
        let timeouts = crate::protocol_client::Timeouts {
            connect: INTERNET_CONNECT_SECONDS,
            command: INTERNET_COMMAND_SECONDS,
        };
        let vin_text = vin.as_str().to_string();
        library
            .run_over_internet(
                domain,
                operation,
                vin,
                &key,
                timeouts,
                hand_back,
                move |protocol, link| {
                    crate::fleet::serve_link(protocol, link, client, base, token, vin_text)
                },
            )
            .await
            .unwrap_or_else(|error| Ok(RunOutcome::failed(error.to_string())))
    }

    pub(super) fn fleet_wake_patience(&self) -> std::time::Duration {
        lock(&self.fleet_endpoints).wake_patience
    }
}

/// A secret the vault did not take (`StoredSecret`): in use, kept in memory
/// and stored again at its next use; quitting before then loses it.
fn not_stored(what: &str, error: &str) -> String {
    format!("{what} is not stored yet ({error}): it is stored again when next used; quitting before then loses it")
}

/// The warnings of a done setting, as one line; none: `None`.
fn warning(warnings: &[String]) -> Option<String> {
    (!warnings.is_empty()).then(|| warnings.join("; "))
}

#[cfg(test)]
mod tests {
    use crate::core::testing::fake_core;

    /// The key and the tokens share one locked collection: a prompt
    /// dismissed for one pauses the others' too, else the dashboard's next
    /// reading brings another prompt up at once.
    #[cfg_attr(miri, ignore = "needs the async runtime")]
    #[test]
    fn a_dismissed_prompt_pauses_every_secret() {
        use std::sync::atomic::Ordering;
        use std::sync::Arc;
        let dir = tempfile::tempdir().unwrap();
        crate::config::Config {
            vin: Some(crate::ids::vin("5YJ3E1EA0PF499973")),
            vin_state: crate::config::VinState::Paired,
            ..crate::config::Config::default()
        }
        .save(&dir.path().join("config.json"))
        .unwrap();
        let vault = Arc::new(crate::vault::TestVault::in_dir(dir.path()));
        let key = crate::keys::PrivateKey::generate();
        crate::vault::KeyVault::store(&*vault, key.to_pem().unwrap().as_bytes()).unwrap();
        vault.locked.store(true, Ordering::SeqCst);
        // Every prompt is dismissed.
        vault.fail_load.store(true, Ordering::SeqCst);
        let core = crate::core::Core::with_vault(dir.path(), None, vault.clone()).unwrap();
        // The key's prompt dismissed: the token's read does not prompt.
        core.forget_key_prompt();
        vault.prompts.store(0, Ordering::SeqCst);
        core.unlock_key();
        assert_eq!(vault.prompts.load(Ordering::SeqCst), 1);
        assert!(crate::rt::test_block_on(core.home_assistant_token()).is_err());
        assert_eq!(
            vault.prompts.load(Ordering::SeqCst),
            1,
            "the token prompted right after the key's was dismissed"
        );
        // The token's dismissed: the key's is not due.
        core.forget_key_prompt();
        crate::rt::test_block_on(async {
            core.home_assistant_token.lock().await.end_pause();
        });
        assert!(crate::rt::test_block_on(core.home_assistant_token()).is_err());
        assert!(
            !core.key_prompt_due(),
            "the key prompts right after the token's was dismissed"
        );
    }

    /// A prompt on screen pauses the others too: dismissed, a token's
    /// prompt brings the app to the front, and the key's must not come up
    /// as it does (its read may not have answered yet).
    #[cfg_attr(miri, ignore = "needs the async runtime")]
    #[test]
    fn a_prompt_on_screen_pauses_the_others() {
        use std::sync::atomic::Ordering;
        use std::sync::Arc;
        let dir = tempfile::tempdir().unwrap();
        crate::config::Config {
            vin: Some(crate::ids::vin("5YJ3E1EA0PF499979")),
            vin_state: crate::config::VinState::Paired,
            ..crate::config::Config::default()
        }
        .save(&dir.path().join("config.json"))
        .unwrap();
        let vault = Arc::new(crate::vault::TestVault::in_dir(dir.path()));
        let key = crate::keys::PrivateKey::generate();
        crate::vault::KeyVault::store(&*vault, key.to_pem().unwrap().as_bytes()).unwrap();
        vault.locked.store(true, Ordering::SeqCst);
        vault.fail_load.store(true, Ordering::SeqCst);
        let core =
            Arc::new(crate::core::Core::with_vault(dir.path(), None, vault.clone()).unwrap());
        core.forget_key_prompt();
        assert!(core.key_prompt_due());
        vault.prompts.store(0, Ordering::SeqCst);
        vault.hold_prompt.store(true, Ordering::SeqCst);
        let reading = {
            let core = Arc::clone(&core);
            std::thread::spawn(move || crate::rt::test_block_on(core.home_assistant_token()))
        };
        crate::core::testing::eventually("the token's prompt", || {
            vault.prompts.load(Ordering::SeqCst) == 1
        });
        assert!(
            !core.key_prompt_due(),
            "the key's prompt due while the token's is shown"
        );
        vault.hold_prompt.store(false, Ordering::SeqCst);
        assert!(reading.join().unwrap().is_err());
        assert!(
            !core.key_prompt_due(),
            "the key's prompt due right after the token's"
        );
    }

    /// A new key the vault refused to store (its prompt dismissed): the
    /// key it may still hold is read back without a second prompt, and
    /// the pause starts, as after a read refused.
    #[cfg_attr(miri, ignore = "needs the async runtime")]
    #[test]
    fn a_refused_key_save_does_not_prompt_again() {
        use std::sync::atomic::Ordering;
        use std::sync::Arc;
        let dir = tempfile::tempdir().unwrap();
        let vault = Arc::new(crate::vault::TestVault::in_dir(dir.path()));
        let core = crate::core::Core::with_vault(dir.path(), None, vault.clone()).unwrap();
        vault.fail_store.store(true, Ordering::SeqCst);
        vault.prompts.store(0, Ordering::SeqCst);
        assert!(crate::rt::test_block_on(core.generate_key(true)).is_err());
        // The store was the prompt (dismissed): no read prompts after it.
        assert_eq!(
            vault.prompts.load(Ordering::SeqCst),
            0,
            "prompted again right after the save was refused"
        );
    }

    /// A key file left half-erased by a migration (the key in the vault
    /// since), read while the vault is locked: the key is waiting in the
    /// vault, not unusable. Said unusable, Pairing offered Replace Key,
    /// which would unpair the phone.
    #[test]
    fn a_half_erased_old_key_file_with_the_vault_locked_waits_for_it() {
        use std::sync::atomic::Ordering;
        use std::sync::Arc;
        let dir = tempfile::tempdir().unwrap();
        let vault = Arc::new(crate::vault::TestVault::in_dir(dir.path()));
        let key = crate::keys::PrivateKey::generate();
        crate::vault::KeyVault::store(&*vault, key.to_pem().unwrap().as_bytes()).unwrap();
        std::fs::write(dir.path().join("private_key.pem"), [0u8; 64]).unwrap();
        vault.locked.store(true, Ordering::SeqCst);
        vault.fail_load.store(true, Ordering::SeqCst);
        let core = crate::core::Core::with_vault(dir.path(), None, vault.clone()).unwrap();
        assert!(core.key_locked(), "the key said unusable, not locked");
    }

    /// A status read the dashboard asks for by itself (opening, a refresh
    /// after a command) does not bring back the unlock prompt just
    /// dismissed; a command, the user's, does.
    #[cfg_attr(miri, ignore = "needs the async runtime")]
    #[test]
    fn a_status_read_does_not_prompt_again_within_the_pause() {
        use std::sync::atomic::Ordering;
        use std::sync::Arc;
        let dir = tempfile::tempdir().unwrap();
        let vin = crate::ids::vin("5YJ3E1EA0PF499976");
        crate::config::Config {
            vin: Some(vin),
            vin_state: crate::config::VinState::Paired,
            ..crate::config::Config::default()
        }
        .save(&dir.path().join("config.json"))
        .unwrap();
        let vault = Arc::new(crate::vault::TestVault::in_dir(dir.path()));
        let key = crate::keys::PrivateKey::generate();
        crate::vault::KeyVault::store(&*vault, key.to_pem().unwrap().as_bytes()).unwrap();
        vault.locked.store(true, Ordering::SeqCst);
        vault.fail_load.store(true, Ordering::SeqCst);
        let core = crate::core::Core::with_vault(dir.path(), None, vault.clone()).unwrap();
        core.forget_key_prompt();
        vault.prompts.store(0, Ordering::SeqCst);
        core.unlock_key();
        assert_eq!(vault.prompts.load(Ordering::SeqCst), 1);
        let cut = tokio_util::sync::CancellationToken::new();
        let read = crate::rt::test_block_on(core.read_status(Some(vin), &cut, None));
        assert!(!read.ok);
        assert_eq!(
            vault.prompts.load(Ordering::SeqCst),
            1,
            "the status read prompted right after the prompt was dismissed"
        );
        let _ = crate::rt::test_block_on(core.run("lock", &[]));
        assert_eq!(
            vault.prompts.load(Ordering::SeqCst),
            2,
            "a command did not prompt"
        );
    }

    /// A token stored for a new address while the config still names the
    /// old one (a connect between its two writes, or one whose config was
    /// not saved): a command refuses it, and sends nothing to the old
    /// address. Its settings saved, it goes to the new one.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_new_token_never_goes_to_the_address_before() {
        use crate::ha::testing::{fake_home_assistant, TOKEN, VIN};
        let dir = tempfile::tempdir().unwrap();
        let core = fake_core(dir.path(), VIN, crate::config::VinState::Paired);
        let (refused, old, new) = crate::rt::test_block_on(async {
            let (old, old_received) = fake_home_assistant("200 OK").await;
            let (new, new_received) = fake_home_assistant("200 OK").await;
            core.connect_home_assistant(&old, TOKEN).await.unwrap();
            old_received.lock().unwrap().clear();
            // The new token stored, the new address not yet.
            core.home_assistant_token
                .lock()
                .await
                .set(super::super::bound::bind(&new, TOKEN))
                .unwrap();
            let refused = core.run("honk", &[]).await.unwrap();
            core.save_config(|cfg| {
                if let Some(ha) = cfg.remote.home_assistant.as_mut() {
                    ha.url.clone_from(&new);
                }
                Ok(())
            })
            .unwrap();
            assert!(core.run("honk", &[]).await.unwrap().ok);
            (refused, old_received, new_received)
        });
        assert!(!refused.ok);
        assert!(
            refused.stderr.contains("another address"),
            "{}",
            refused.stderr
        );
        assert!(
            old.lock().unwrap().is_empty(),
            "the token went to the old address"
        );
        assert!(!new.lock().unwrap().is_empty());
    }

    /// A login left pending past its expiry (its page's cancel lost) is
    /// not finished: it holds the client secret, and is wiped.
    #[cfg_attr(miri, ignore = "reads a kernel clock, outside Miri")]
    #[test]
    fn a_login_left_pending_expires() {
        let dir = tempfile::tempdir().unwrap();
        let core = fake_core(
            dir.path(),
            "5YJ3E1EA0PF200044",
            crate::config::VinState::Paired,
        );
        let redirect = "https://eel.example.com/callback";
        let url = core
            .start_fleet_login(
                "client-id",
                "secret",
                redirect,
                crate::config::Region::Europe,
            )
            .unwrap();
        let state = url::Url::parse(&url)
            .unwrap()
            .query_pairs()
            .find(|(k, _)| k == "state")
            .unwrap()
            .1
            .into_owned();
        // Begun longer ago than it may take.
        if let Some((began, _)) = super::lock(&core.fleet_login).as_mut() {
            *began = crate::clock::BootInstant::ago(super::FLEET_LOGIN_EXPIRY);
        }
        let finished = crate::rt::test_block_on(
            core.finish_fleet_login(&format!("{redirect}?code=the-code&state={state}")),
        );
        assert_eq!(finished.unwrap_err(), "no login under way: start it again");
        assert!(super::lock(&core.fleet_login).is_none());
    }
}
