//! In-process control core for harbour-electric-eel (see `docs/architecture.md`).
//! The runtime drives it from its serial BLE executor; config, key files and
//! the in-process protocol library (`protocol_client.rs`) are owned by Rust.
//! The private key is read from the vault once, at startup, and kept in memory.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::commands::Command;
use crate::config::{Config, ConfigVersion, Model, VinState};
use crate::cover_action::CoverAction;
use crate::error::{HelperError, OperationError};
use crate::ids::{KeyName, Vin};
use crate::keys::PrivateKey;
use crate::lifecycle::Start;
use crate::protocol_client::{
    ProtocolClient, RunOutcome, SessionError, SessionEvent, Timeouts, VehicleAddress,
};
use crate::rt;
use crate::share::{parse_shared_text, Destination, DestinationKind};
use crate::sync::lock;
use crate::tesla_ble::{Domain, Operation};
use crate::vault::KeyVault;
use tokio::sync::Notify;

/// `get_config`'s payload: (vin, model, `key_name`, `connect_timeout_sec`,
/// `command_timeout_sec`, `has_key`, `public_key_pem`).
pub(crate) type GetConfigReply = (Option<Vin>, Model, KeyName, i32, i32, bool, String);

/// A pairing between its preparation and its enrollment.
struct Pairing {
    vin: Vin,
    key: PrivateKey,
    timeouts: Timeouts,
    public_key_path: PathBuf,
    /// The public key being enrolled, to check it is still the one on file.
    public_key: Vec<u8>,
}

/// Delay before retrying a failed presence start.
const PHONE_KEY_RETRY: Duration = Duration::from_secs(5);

/// The private key as loaded from the vault.
#[derive(Clone, Debug)]
enum KeyState {
    /// Nothing stored: generate a key.
    Missing,
    Ready(PrivateKey),
    /// Something is stored but can't be used; only replacing it helps.
    Invalid(String),
    /// The vault could not be read; the stored key, if any, is unknown.
    Unavailable(String),
}

pub struct Core {
    cfg: Mutex<Config>,
    vault: Arc<dyn KeyVault>,
    /// Home Assistant's access token, once read from the vault (`ha.rs`).
    home_assistant_token: Mutex<Option<zeroize::Zeroizing<String>>>,
    /// The Fleet API login under way, between its page and its redirect.
    #[cfg(feature = "runtime")]
    fleet_login: Mutex<Option<crate::fleet::Login>>,
    /// The Fleet API's access token. Held through a refresh: refresh tokens
    /// are single use, so two refreshing at once would lose the login.
    #[cfg(feature = "runtime")]
    fleet_access: tokio::sync::Mutex<Option<crate::fleet::Access>>,
    /// The car's last `vehicle_data` and when it came: the dashboard's
    /// four status reads share one billed read. Any command through Tesla
    /// drops it, so the reading after it is fresh.
    #[cfg(feature = "runtime")]
    fleet_data: tokio::sync::Mutex<Option<(Instant, serde_json::Value)>>,
    /// A fake Tesla's address, for the token endpoint and the API.
    #[cfg(all(test, feature = "runtime"))]
    pub(crate) fleet_test_base: Mutex<Option<String>>,
    key: Mutex<KeyState>,
    state_dir: PathBuf,
    /// The protocol library client; `None` only when BLE is unavailable.
    session: Option<ProtocolClient>,
    /// Serializes lifecycle and key changes, and the config changes that
    /// affect them (VIN, pairing state, timeouts). Held through radio work
    /// and key storage prompts. Always acquired before `cfg_write`.
    phone_key_gate: tokio::sync::Mutex<()>,
    /// Serializes config writers ([`Self::update_config`]): each holds it
    /// only while it clones `cfg`, saves the copy and swaps it in, so `cfg`
    /// itself is only locked briefly and never across I/O. A writer of a
    /// setting nothing else depends on (a switch, the car's name or address)
    /// takes only this, never waiting for radio work or a prompt. Always
    /// acquired before `cfg`.
    cfg_write: Mutex<()>,
    /// The last save failed: the file may hold another configuration than
    /// `cfg` (a rename done, its directory sync failed), so the next change
    /// is written even if `cfg` would not change.
    cfg_unsaved: AtomicBool,
    /// Whether the `BlueZ` proximity/authentication service is currently started.
    phone_key_started: AtomicBool,
    phone_key_enabled: AtomicBool,
    /// Notified whenever the CPU lease may have to change; the lease task
    /// waits for it (`cpukeepalive`). `Notify` stores one wake-up, so a change
    /// between the task's check and its wait is never lost.
    pub(crate) keepalive_wakeup: Notify,
    phone_key_retry_at: Mutex<Option<Instant>>,
    /// When to try again to save a reported vehicle address whose save
    /// failed; `None` while none waits.
    vehicle_address_retry_at: Mutex<Option<Instant>>,
    /// The phone key should run, but the key storage was locked.
    phone_key_awaits_key: AtomicBool,
    /// When a read that may prompt last failed.
    key_prompted_at: Mutex<Option<Instant>>,
}

/// Dismissing the unlock prompt brings the app back to the front, which must
/// not bring the prompt back too.
const KEY_PROMPT_PAUSE: Duration = Duration::from_secs(10);

/// Retry delay for a vehicle address whose save failed.
const VEHICLE_ADDRESS_SAVE_RETRY: Duration = Duration::from_secs(30);

impl Core {
    /// A core whose vault is a file in `state_dir` (tests only).
    #[cfg(test)]
    pub(crate) fn new(
        state_dir: impl Into<PathBuf>,
        session: Option<ProtocolClient>,
    ) -> Result<Core, HelperError> {
        let state_dir = state_dir.into();
        let vault = Arc::new(crate::vault::TestVault::in_dir(&state_dir));
        Self::with_vault(state_dir, session, vault)
    }

    /// Builds the control core from on-disk state and the key in `vault`,
    /// moving a private key file of an older version into the vault.
    ///
    /// # Errors
    ///
    /// Returns [`HelperError::SessionUnavailable`] when `config.json` can't be
    /// read from `state_dir`.
    pub(crate) fn with_vault(
        state_dir: impl Into<PathBuf>,
        session: Option<ProtocolClient>,
        vault: Arc<dyn KeyVault>,
    ) -> Result<Core, HelperError> {
        let state_dir = state_dir.into();
        let config_path = state_dir.join("config.json");
        let mut cfg = Config::load(&config_path).map_err(|e| {
            HelperError::SessionUnavailable(format!(
                "cannot read config {}: {e}",
                config_path.display()
            ))
        })?;
        let key = Self::open_key(vault.as_ref(), &state_dir.join("private_key.pem"));
        // Only V0 lacked explicit enrollment state. Never override an explicit
        // unpaired state or rewrite a schema from a newer build.
        let mut dirty = false;
        if cfg.version == ConfigVersion::V0
            && cfg.vin_state == VinState::Unpaired
            && cfg.vin.is_some()
            && Self::key_pair_in(&state_dir, &key)
        {
            cfg.vin_state = VinState::Paired;
            dirty = true;
            crate::keylog::log("core", "migrated pre-phone-key enrollment state");
        }
        if cfg.version < ConfigVersion::CURRENT {
            cfg.version = ConfigVersion::CURRENT;
            dirty = true;
        }
        // A migration whose save failed: the next change is written even if
        // it changes nothing (see `cfg_unsaved`).
        let mut unsaved = false;
        if dirty {
            if let Err(e) = cfg.save(&config_path) {
                eprintln!("Core: could not persist config migration: {e}");
                unsaved = true;
            }
        }
        if let Some(session) = &session {
            session.set_vehicle_address(cfg.vin, cfg.vehicle_address);
        }
        let prompted = matches!(key, KeyState::Unavailable(_)).then(Instant::now);
        Ok(Core {
            cfg: Mutex::new(cfg),
            vault,
            home_assistant_token: Mutex::new(None),
            #[cfg(feature = "runtime")]
            fleet_login: Mutex::new(None),
            #[cfg(feature = "runtime")]
            fleet_access: tokio::sync::Mutex::new(None),
            #[cfg(feature = "runtime")]
            fleet_data: tokio::sync::Mutex::new(None),
            #[cfg(all(test, feature = "runtime"))]
            fleet_test_base: Mutex::new(None),
            key: Mutex::new(key),
            state_dir,
            session,
            phone_key_gate: tokio::sync::Mutex::new(()),
            cfg_write: Mutex::new(()),
            cfg_unsaved: AtomicBool::new(unsaved),
            phone_key_started: AtomicBool::new(false),
            phone_key_enabled: AtomicBool::new(false),
            keepalive_wakeup: Notify::new(),
            phone_key_retry_at: Mutex::new(None),
            vehicle_address_retry_at: Mutex::new(None),
            phone_key_awaits_key: AtomicBool::new(false),
            key_prompted_at: Mutex::new(prompted),
        })
    }

    fn config_path(&self) -> PathBuf {
        self.state_dir.join("config.json")
    }

    /// Where older versions kept the private key in clear.
    pub(crate) fn private_key_path(&self) -> PathBuf {
        self.state_dir.join("private_key.pem")
    }

    pub(crate) fn public_key_path(&self) -> PathBuf {
        self.state_dir.join("public_key.pem")
    }

    fn key_pair_in(state_dir: &Path, key: &KeyState) -> bool {
        !matches!(key, KeyState::Missing) && state_dir.join("public_key.pem").is_file()
    }

    /// Reads the key from the vault. A key file left by an older version is
    /// moved into the vault, and used as is when the vault can't take it.
    /// Runs while the user is in the app (startup, key generation), so the
    /// read may show the system unlock prompt (once per boot).
    fn open_key(vault: &dyn KeyVault, legacy: &Path) -> KeyState {
        let stored = vault.load(true);
        if !legacy.exists() {
            return Self::key_state(stored);
        }
        match stored {
            Ok(Some(pem)) => {
                // An earlier migration stored the key but did not get to
                // delete the file.
                let state = Self::key_state(Ok(Some(pem)));
                match (&state, crate::keys::load_file(legacy)) {
                    (KeyState::Ready(key), Ok(old)) if *key == old => Self::scrub_legacy(legacy),
                    _ => crate::keylog::log(
                        "core",
                        "legacy key file differs from the stored key; kept untouched",
                    ),
                }
                state
            }
            Ok(None) => match crate::keys::load_file(legacy) {
                Ok(key) => {
                    Self::migrate_legacy(vault, legacy, &key);
                    KeyState::Ready(key)
                }
                Err(error) => KeyState::Invalid(error),
            },
            Err(error) => {
                crate::keylog::log(
                    "core",
                    &format!("key storage unavailable ({error}); using the legacy key file"),
                );
                crate::keys::load_file(legacy).map_or_else(KeyState::Invalid, KeyState::Ready)
            }
        }
    }

    fn key_state(stored: Result<Option<zeroize::Zeroizing<Vec<u8>>>, String>) -> KeyState {
        match stored {
            Ok(Some(pem)) => {
                PrivateKey::from_pem(&pem).map_or_else(KeyState::Invalid, KeyState::Ready)
            }
            Ok(None) => KeyState::Missing,
            Err(error) => KeyState::Unavailable(error),
        }
    }

    /// Stores a legacy key in the vault and deletes the file once the vault
    /// gives the same key back.
    fn migrate_legacy(vault: &dyn KeyVault, legacy: &Path, key: &PrivateKey) {
        let stored = key.to_pem().and_then(|pem| vault.store(pem.as_bytes()));
        let verified = stored.and_then(|()| match Self::key_state(vault.load(true)) {
            KeyState::Ready(back) if back == *key => Ok(()),
            _ => Err("stored key does not read back".to_string()),
        });
        match verified {
            Ok(()) => {
                crate::keylog::log("core", "moved the private key into secure storage");
                Self::scrub_legacy(legacy);
            }
            Err(error) => crate::keylog::log(
                "core",
                &format!("could not move the private key into secure storage: {error}"),
            ),
        }
    }

    fn scrub_legacy(legacy: &Path) {
        if let Err(error) = crate::keys::scrub_file(legacy) {
            crate::keylog::log(
                "core",
                &format!("could not delete legacy key file: {error}"),
            );
        }
    }

    /// Whether a key is stored, usable or not.
    fn key_stored(&self) -> bool {
        !matches!(*lock(&self.key), KeyState::Missing)
    }

    /// The key state. An unreadable vault is read again, so a dismissed
    /// unlock prompt at startup does not need a restart. Only `interactive`
    /// callers, acting for the user, may prompt; background work never does.
    fn refreshed_key(&self, interactive: bool) -> KeyState {
        let current = lock(&self.key).clone();
        if !matches!(current, KeyState::Unavailable(_)) {
            return current;
        }
        // The read may wait on the prompt: keep the lock free meanwhile.
        let loaded = Self::key_state(rt::blocking(|| self.vault.load(interactive)));
        if interactive && matches!(loaded, KeyState::Unavailable(_)) {
            *lock(&self.key_prompted_at) = Some(Instant::now());
        }
        let mut state = lock(&self.key);
        // A key generated meanwhile wins over what was read.
        if matches!(*state, KeyState::Unavailable(_)) {
            *state = loaded;
        }
        state.clone()
    }

    /// Whether the key storage could not be read yet.
    pub(crate) fn key_locked(&self) -> bool {
        matches!(*lock(&self.key), KeyState::Unavailable(_))
    }

    /// Whether to ask for key storage access now that the user is in the app.
    pub(crate) fn key_prompt_due(&self) -> bool {
        self.key_locked()
            && lock(&self.key_prompted_at).is_none_or(|at| at.elapsed() >= KEY_PROMPT_PAUSE)
    }

    /// Reads a locked key storage again, with the system prompt.
    pub(crate) fn unlock_key(&self) {
        if let KeyState::Unavailable(error) = self.refreshed_key(true) {
            crate::keylog::log("core", &format!("key storage still locked: {error}"));
        }
    }

    /// Whether the phone key was held back by a locked key storage that has
    /// been opened since (by [`Self::unlock_key`] or a command).
    pub(crate) fn phone_key_can_start_now(&self) -> bool {
        self.phone_key_awaits_key.load(Ordering::SeqCst) && !self.key_locked()
    }

    #[cfg(test)]
    pub(crate) fn forget_key_prompt(&self) {
        *lock(&self.key_prompted_at) = None;
    }

    /// The private key in memory, or why there is none.
    fn private_key(&self, interactive: bool) -> Result<PrivateKey, HelperError> {
        match self.refreshed_key(interactive) {
            KeyState::Ready(key) => Ok(key),
            KeyState::Missing => Err(HelperError::NoKey(
                "no private key; call GenerateKey first".to_string(),
            )),
            KeyState::Invalid(error) => Err(HelperError::NoKey(format!(
                "stored private key is unusable ({error}); replace the key"
            ))),
            KeyState::Unavailable(error) => Err(HelperError::NoKey(format!(
                "secure key storage is locked ({error}); retry and confirm the unlock prompt"
            ))),
        }
    }

    /// A command needs a configured VIN and a private key. Called without the
    /// cfg lock: reading the vault again is D-Bus I/O. Commands come from the
    /// user, so the read may prompt.
    fn ensure_ready(&self, vin: Option<Vin>) -> Result<(Vin, PrivateKey), HelperError> {
        let vin = vin.ok_or_else(|| {
            HelperError::NotConfigured("VIN is not set; call SetConfig first".to_string())
        })?;
        Ok((vin, self.private_key(true)?))
    }

    /// VIN, key and timeouts for one operation (snapshot isolation: a
    /// concurrent config change applies to the next operation).
    async fn snapshot(&self) -> Result<(Vin, PrivateKey, Timeouts), HelperError> {
        let _gate = self.phone_key_gate.lock().await;
        self.snapshot_locked()
    }

    /// [`Self::snapshot`] for a caller holding the phone-key gate.
    fn snapshot_locked(&self) -> Result<(Vin, PrivateKey, Timeouts), HelperError> {
        let (vin, connect, command) = {
            let cfg = lock(&self.cfg);
            (cfg.vin, cfg.connect_timeout_sec, cfg.command_timeout_sec)
        };
        let (vin, key) = self.ensure_ready(vin)?;
        Ok((vin, key, Timeouts { connect, command }))
    }

    fn library(&self) -> Result<&ProtocolClient, HelperError> {
        self.session.as_ref().ok_or_else(|| {
            HelperError::SessionUnavailable("protocol library unavailable".to_string())
        })
    }

    /// The one way to change the configuration: `change` edits a copy, which
    /// is saved and then replaces it, all under `cfg_write`, so no writer
    /// loses another's change. A copy equal to the configuration is not
    /// written. `change` may refuse with an error; `failed` turns a failed
    /// save into the caller's error. Returns whether it saved.
    fn update_config<E>(
        &self,
        change: impl FnOnce(&mut Config) -> Result<(), E>,
        failed: impl FnOnce(std::io::Error) -> E,
    ) -> Result<bool, E> {
        // All of it blocks: the save, and the wait for another writer's.
        rt::blocking(|| {
            let _write = lock(&self.cfg_write);
            let mut candidate = lock(&self.cfg).clone();
            change(&mut candidate)?;
            if candidate == *lock(&self.cfg) && !self.cfg_unsaved.load(Ordering::SeqCst) {
                return Ok(false);
            }
            if let Err(error) = candidate.save(&self.config_path()) {
                self.cfg_unsaved.store(true, Ordering::SeqCst);
                return Err(failed(error));
            }
            self.cfg_unsaved.store(false, Ordering::SeqCst);
            *lock(&self.cfg) = candidate;
            Ok(true)
        })
    }

    /// How commands reach the car out of Bluetooth range.
    pub(crate) fn remote(&self) -> crate::config::Remote {
        lock(&self.cfg).remote.clone()
    }

    /// Chooses how commands reach the car out of Bluetooth range. The
    /// others keep their settings and tokens, so choosing one again needs no
    /// connecting.
    pub(crate) fn set_remote(&self, mode: crate::config::RemoteMode) -> Result<(), String> {
        self.update_config(
            |cfg| {
                if !cfg.remote.ready(mode) {
                    return Err("connect it first".to_string());
                }
                cfg.remote.mode = mode;
                Ok(())
            },
            |error| error.to_string(),
        )
        .map(drop)
    }

    /// Deletes Home Assistant's token from the vault and its settings.
    pub(crate) fn forget_home_assistant(&self) -> Result<(), String> {
        let vault = self.vault.secret(crate::vault::HOME_ASSISTANT_TOKEN);
        rt::blocking(|| vault.delete())?;
        *lock(&self.home_assistant_token) = None;
        self.update_config(
            |cfg| {
                cfg.remote.home_assistant = None;
                if cfg.remote.mode == crate::config::RemoteMode::HomeAssistant {
                    cfg.remote.mode = crate::config::RemoteMode::Off;
                }
                Ok(())
            },
            |error| error.to_string(),
        )
        .map(drop)
    }

    #[cfg(feature = "runtime")]
    // Self only for the tests' fake Tesla.
    #[cfg_attr(not(test), expect(clippy::unused_self))]
    fn fleet_token_url(&self) -> String {
        #[cfg(test)]
        if let Some(base) = lock(&self.fleet_test_base).as_ref() {
            return format!("{base}/token");
        }
        crate::fleet::TOKEN_URL.to_string()
    }

    #[cfg(feature = "runtime")]
    // Self only for the tests' fake Tesla.
    #[cfg_attr(not(test), expect(clippy::unused_self))]
    fn fleet_api_base(&self, region: crate::config::Region) -> String {
        #[cfg(test)]
        if let Some(base) = lock(&self.fleet_test_base).as_ref() {
            return base.clone();
        }
        region.base_url().to_string()
    }

    /// Starts a Fleet API login with the user's developer app: the address
    /// of Tesla's login page, for the web view.
    #[cfg(feature = "runtime")]
    pub(crate) fn start_fleet_login(
        &self,
        client_id: &str,
        client_secret: &str,
        redirect_uri: &str,
        region: crate::config::Region,
    ) -> Result<String, String> {
        self.vin().ok_or("set the car's VIN first")?;
        let (login, url) =
            crate::fleet::Login::start(client_id, client_secret, redirect_uri, region)
                .map_err(|e| e.to_string())?;
        *lock(&self.fleet_login) = Some(login);
        Ok(url)
    }

    /// Finishes the login from the redirect `url` the web view stopped at:
    /// exchanges its code, checks the car is on the account, keeps the
    /// refresh token in the vault and the Fleet API as the way out of
    /// Bluetooth range.
    #[cfg(feature = "runtime")]
    pub(crate) async fn finish_fleet_login(&self, url: &str) -> Result<(), String> {
        let vin = self.vin().ok_or("set the car's VIN first")?;
        let login = lock(&self.fleet_login)
            .take()
            .ok_or("no login under way: start it again")?;
        let code = login.code(url).map_err(|e| e.to_string())?;
        let client = crate::http::client().map_err(|e| e.to_string())?;
        let tokens = crate::fleet::exchange(&client, &self.fleet_token_url(), &login, &code)
            .await
            .map_err(|e| e.to_string())?;
        crate::fleet::has_car(
            &client,
            &self.fleet_api_base(login.region),
            &tokens.access.token,
            vin.as_str(),
        )
        .await
        .map_err(|e| e.to_string())?;
        let vault = self.vault.secret(crate::vault::FLEET_REFRESH_TOKEN);
        rt::blocking(|| vault.store(tokens.refresh.as_bytes()))?;
        *self.fleet_access.lock().await = Some(tokens.access);
        let fleet = crate::config::FleetApi {
            client_id: login.client_id.clone(),
            region: login.region,
        };
        self.update_config(
            |cfg| {
                cfg.remote.mode = crate::config::RemoteMode::FleetApi;
                cfg.remote.fleet_api = Some(fleet);
                Ok(())
            },
            |error| error.to_string(),
        )
        .map(drop)
    }

    /// A current access token: the one in memory, else a refresh with the
    /// token in the vault (a command is the user's: the read may prompt).
    /// The new refresh token is saved before the access token is used.
    #[cfg(feature = "runtime")]
    pub(crate) async fn fleet_access_token(&self) -> Result<zeroize::Zeroizing<String>, String> {
        let fleet = self
            .remote()
            .fleet_api
            .ok_or("log in to Tesla in Settings first")?;
        let mut access = self.fleet_access.lock().await;
        if let Some(current) = access.as_ref().filter(|a| a.fresh()) {
            return Ok(current.token.clone());
        }
        let vault = self.vault.secret(crate::vault::FLEET_REFRESH_TOKEN);
        let stored =
            rt::blocking(|| vault.load(true))?.ok_or("no Tesla login: log in in Settings")?;
        let refresh_token = zeroize::Zeroizing::new(String::from_utf8_lossy(&stored).into_owned());
        let client = crate::http::client().map_err(|e| e.to_string())?;
        let tokens = crate::fleet::refresh(
            &client,
            &self.fleet_token_url(),
            &fleet.client_id,
            &refresh_token,
        )
        .await
        .map_err(|e| e.to_string())?;
        if let Err(error) = rt::blocking(|| vault.store(tokens.refresh.as_bytes())) {
            // The spent token stays valid 24 hours: the next refresh may
            // still work. Not this access token's problem.
            crate::keylog::log("core", &format!("Tesla login not saved: {error}"));
        }
        let token = tokens.access.token.clone();
        *access = Some(tokens.access);
        Ok(token)
    }

    /// Checks the Fleet API login works now (a refresh when due, and the
    /// account's list of cars, which never wakes the car).
    #[cfg(feature = "runtime")]
    pub(crate) async fn check_fleet(&self) -> Result<(), String> {
        let vin = self.vin().ok_or("set the car's VIN first")?;
        let fleet = self
            .remote()
            .fleet_api
            .ok_or("log in to Tesla in Settings first")?;
        let token = self.fleet_access_token().await?;
        let client = crate::http::client().map_err(|e| e.to_string())?;
        crate::fleet::has_car(
            &client,
            &self.fleet_api_base(fleet.region),
            &token,
            vin.as_str(),
        )
        .await
        .map_err(|e| e.to_string())
    }

    /// Deletes the Fleet API's refresh token from the vault and its
    /// settings.
    #[cfg(feature = "runtime")]
    pub(crate) async fn forget_fleet(&self) -> Result<(), String> {
        let vault = self.vault.secret(crate::vault::FLEET_REFRESH_TOKEN);
        rt::blocking(|| vault.delete())?;
        *self.fleet_access.lock().await = None;
        *lock(&self.fleet_login) = None;
        self.update_config(
            |cfg| {
                cfg.remote.fleet_api = None;
                if cfg.remote.mode == crate::config::RemoteMode::FleetApi {
                    cfg.remote.mode = crate::config::RemoteMode::Off;
                }
                Ok(())
            },
            |error| error.to_string(),
        )
        .map(drop)
    }

    /// Finds the car in Home Assistant at `url` and, once found, keeps the
    /// token in the vault and Home Assistant as the way out of Bluetooth
    /// range. How many of the car's controls (Tesla Fleet) and telemetry
    /// readings (Tesla Fleet Telemetry) were found.
    #[cfg(feature = "runtime")]
    pub(crate) async fn connect_home_assistant(
        &self,
        url: &str,
        token: &str,
    ) -> Result<(usize, usize), String> {
        let vin = self.vin().ok_or("set the car's VIN first")?;
        let url = url.trim().trim_end_matches('/').to_string();
        // Connecting again may keep the stored token.
        let stored_token = if token.trim().is_empty() {
            Some(self.home_assistant_token()?)
        } else {
            None
        };
        let token = stored_token.as_deref().map_or(token.trim(), |t| t.as_str());
        let client = crate::http::client().map_err(|e| e.to_string())?;
        let found = crate::ha::discover(&client, &url, token, vin.as_str())
            .await
            .map_err(|e| e.to_string())?;
        // Which telemetry readings there are (keys only, no entity names).
        let telemetry: Vec<&str> = found
            .by_key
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
        let vault = self.vault.secret(crate::vault::HOME_ASSISTANT_TOKEN);
        let stored = token.to_string();
        rt::blocking(|| vault.store(stored.as_bytes()))?;
        *lock(&self.home_assistant_token) = Some(zeroize::Zeroizing::new(token.to_string()));
        let count = (
            crate::ha::controls(&found.by_key),
            crate::ha::readings(&found.by_key),
        );
        self.update_config(
            |cfg| {
                cfg.remote.mode = crate::config::RemoteMode::HomeAssistant;
                cfg.remote.home_assistant = Some(crate::config::HomeAssistant {
                    url,
                    entities: found.by_key,
                    celsius: found.celsius,
                });
                Ok(())
            },
            OperationError::Persist,
        )
        .map_err(|e| e.to_string())?;
        Ok(count)
    }

    /// The token, read from the vault the first time. A command is the
    /// user's: the read may show the unlock prompt.
    #[cfg(feature = "runtime")]
    pub(crate) fn home_assistant_token(&self) -> Result<zeroize::Zeroizing<String>, String> {
        if let Some(token) = lock(&self.home_assistant_token).as_ref() {
            return Ok(token.clone());
        }
        let vault = self.vault.secret(crate::vault::HOME_ASSISTANT_TOKEN);
        let secret = rt::blocking(|| vault.load(true))?
            .ok_or("no Home Assistant token: connect it in Settings")?;
        let token = zeroize::Zeroizing::new(String::from_utf8_lossy(&secret).into_owned());
        *lock(&self.home_assistant_token) = Some(token.clone());
        Ok(token)
    }

    /// Whether `cmd` goes through Home Assistant: it is set up, the phone key
    /// has no link to the car now, and Home Assistant can do it.
    #[cfg(feature = "runtime")]
    pub(crate) fn through_home_assistant(&self, cmd: &str, args: &[String]) -> bool {
        self.remote().home_assistant().is_some()
            && !self
                .session
                .as_ref()
                .is_some_and(ProtocolClient::is_connected)
            && crate::ha::supports(cmd, args)
    }

    #[cfg(feature = "runtime")]
    async fn run_through_home_assistant(&self, cmd: &str, args: &[String]) -> RunOutcome {
        let Some(crate::config::HomeAssistant {
            url,
            entities,
            celsius,
        }) = self.remote().home_assistant
        else {
            return RunOutcome {
                ok: false,
                stdout: String::new(),
                stderr: "Home Assistant is not set up".into(),
                exit_code: 1,
            };
        };
        let ran = match (self.home_assistant_token(), crate::http::client()) {
            (Err(error), _) => Err(error),
            (_, Err(error)) => Err(error.to_string()),
            (Ok(token), Ok(client)) => {
                let entities = crate::ha::Entities {
                    by_key: entities,
                    celsius,
                };
                // A status read answers with the car's reply; a command
                // with nothing.
                if let Some(what) = crate::ha::read_plan(cmd, args) {
                    crate::ha::read(&client, &url, &token, &entities, what).await
                } else {
                    crate::ha::run(&client, &url, &token, &entities, cmd, args)
                        .await
                        .map(|()| String::new())
                }
                .map_err(|e| e.to_string())
            }
        };
        match ran {
            Ok(stdout) => RunOutcome {
                ok: true,
                stdout,
                stderr: String::new(),
                exit_code: 0,
            },
            Err(error) => RunOutcome {
                ok: false,
                stdout: String::new(),
                stderr: error,
                exit_code: 1,
            },
        }
    }

    /// Whether `cmd` goes through Tesla's Fleet API: it is logged in, the
    /// phone key has no link to the car now, and the Fleet API can do it:
    /// a signed command, or one of the dashboard's status reads.
    #[cfg(feature = "runtime")]
    pub(crate) fn through_fleet(&self, cmd: Command, id: &str, args: &[String]) -> bool {
        self.remote().fleet_api().is_some()
            && !self
                .session
                .as_ref()
                .is_some_and(ProtocolClient::is_connected)
            && (crate::fleet::supports(cmd) || crate::ha::read_plan(id, args).is_some())
    }

    /// The car's `vehicle_data`, shared by the status reads within
    /// `FLEET_DATA_FRESH`; read only while Tesla's servers see the car
    /// online (that check is free, a refused read is billed).
    #[cfg(feature = "runtime")]
    async fn fleet_vehicle_data(
        &self,
        client: &reqwest::Client,
        base: &str,
        token: &str,
        vin: &str,
    ) -> Result<serde_json::Value, String> {
        const FLEET_DATA_FRESH: Duration = Duration::from_secs(30);
        let mut cached = self.fleet_data.lock().await;
        if let Some((_, data)) = cached
            .as_ref()
            .filter(|(at, _)| at.elapsed() < FLEET_DATA_FRESH)
        {
            return Ok(data.clone());
        }
        match crate::fleet::car_state(client, base, token, vin).await {
            Ok(state) if state == "online" => {}
            Ok(_) => return Err(crate::fleet::ASLEEP_STATUS.into()),
            Err(error) => return Err(error.to_string()),
        }
        let data = crate::fleet::vehicle_data(client, base, token, vin)
            .await
            .map_err(|e| e.to_string())?;
        // The car's name comes with it: no read of its own.
        if let Some(name) = data["vehicle_state"]["vehicle_name"]
            .as_str()
            .filter(|name| *name != self.vehicle_name())
        {
            self.remember_vehicle_name(name);
        }
        *cached = Some((Instant::now(), data.clone()));
        Ok(data)
    }

    /// Runs `cmd` through Tesla's servers, signed with the phone key: only
    /// with the car awake (waking it is Wake's, the user's choice).
    #[cfg(feature = "runtime")]
    async fn run_through_fleet(
        &self,
        cmd: Command,
        read: Option<crate::ha::Read>,
        operation: crate::tesla_ble::Operation,
    ) -> RunOutcome {
        let failed = |stderr: String| RunOutcome {
            ok: false,
            stdout: String::new(),
            stderr,
            exit_code: 1,
        };
        let Some(fleet) = self.remote().fleet_api else {
            return failed("log in to Tesla in Settings first".into());
        };
        let token = match self.fleet_access_token().await {
            Ok(token) => token,
            Err(error) => return failed(error),
        };
        let client = match crate::http::client() {
            Ok(client) => client,
            Err(error) => return failed(error.to_string()),
        };
        let (vin, key, timeouts) = match self.snapshot().await {
            Ok(snapshot) => snapshot,
            Err(error) => return failed(error.to_string()),
        };
        let base = self.fleet_api_base(fleet.region);
        if let Some(what) = read {
            return match self
                .fleet_vehicle_data(&client, &base, &token, vin.as_str())
                .await
                .and_then(|data| crate::fleet::status(&data, what).map_err(|e| e.to_string()))
            {
                Ok(stdout) => RunOutcome {
                    ok: true,
                    stdout,
                    stderr: String::new(),
                    exit_code: 0,
                },
                Err(error) => failed(error),
            };
        }
        // What the car reads after a command is not what it read before.
        *self.fleet_data.lock().await = None;
        if cmd == Command::Wake {
            return match crate::fleet::wake(
                &client,
                &base,
                &token,
                vin.as_str(),
                self.fleet_wake_patience(),
                std::time::Duration::from_secs(3),
            )
            .await
            {
                Ok(()) => RunOutcome {
                    ok: true,
                    stdout: String::new(),
                    stderr: String::new(),
                    exit_code: 0,
                },
                Err(error) => failed(error.to_string()),
            };
        }
        match crate::fleet::car_state(&client, &base, &token, vin.as_str()).await {
            Ok(state) if state == "online" => {}
            Ok(_) => return failed(crate::fleet::ASLEEP.into()),
            Err(error) => return failed(error.to_string()),
        }
        let Ok(library) = self.library() else {
            return failed("the protocol library is unavailable".into());
        };
        // Two round trips through Tesla's servers to connect, one per
        // command: more than Bluetooth's defaults.
        let timeouts = crate::protocol_client::Timeouts {
            connect: timeouts.connect.max(30),
            command: timeouts.command.max(30),
        };
        let vin_text = vin.as_str().to_string();
        library
            .run_over_internet(
                cmd,
                operation,
                vin,
                &key,
                timeouts,
                move |protocol, link| {
                    crate::fleet::serve_link(protocol, link, client, base, token, vin_text)
                },
            )
            .await
            .unwrap_or_else(|error| failed(error.to_string()))
    }

    #[cfg(feature = "runtime")]
    // Self only for the tests' fake Tesla.
    #[cfg_attr(not(test), expect(clippy::unused_self))]
    fn fleet_wake_patience(&self) -> std::time::Duration {
        #[cfg(test)]
        if lock(&self.fleet_test_base).is_some() {
            return std::time::Duration::from_secs(2);
        }
        std::time::Duration::from_secs(60)
    }

    /// Executes a known command: through the protocol library, over
    /// Bluetooth, or through Home Assistant or Tesla's Fleet API when the
    /// car is out of range and one is set up.
    pub(crate) async fn run(&self, cmd: &str, args: &[String]) -> Result<RunOutcome, HelperError> {
        let id = cmd;
        let cmd: Command = cmd
            .parse()
            .map_err(|_| HelperError::UnknownCommand(cmd.to_string()))?;
        // The single argument parser validates ranges/arity/units and builds
        // the typed operation; a rejection is the caller's argument error.
        // Key commands read a key file.
        let operation = rt::blocking(|| crate::protocol_commands::parse(cmd, args))
            .map_err(|e| HelperError::InvalidArgument(format!("{cmd}: {e}")))?;
        #[cfg(feature = "runtime")]
        if self.through_home_assistant(id, args) {
            let outcome = self.run_through_home_assistant(id, args).await;
            if outcome.ok {
                crate::keylog::log("core", &format!("command {cmd} ok through Home Assistant"));
            } else {
                crate::keylog::log(
                    "core",
                    &format!(
                        "command {cmd} failed through Home Assistant: {}",
                        outcome.stderr
                    ),
                );
            }
            return Ok(outcome);
        }
        #[cfg(feature = "runtime")]
        if self.through_fleet(cmd, id, args) {
            let read = crate::ha::read_plan(id, args);
            let outcome = self.run_through_fleet(cmd, read, operation).await;
            if outcome.ok {
                crate::keylog::log("core", &format!("command {cmd} ok through Tesla's servers"));
            } else {
                crate::keylog::log(
                    "core",
                    &format!(
                        "command {cmd} failed through Tesla's servers: {}",
                        outcome.stderr
                    ),
                );
            }
            return Ok(outcome);
        }
        #[cfg(not(feature = "runtime"))]
        let _ = id;
        let (vin, key, timeouts) = self.snapshot().await?;
        // PINs are always redacted; schedule coordinates are location data
        // and get the same treatment (arg count only, never values).
        if cmd.has_pin() || cmd.has_location() {
            eprintln!("Core: run({cmd}, [{} redacted args])", args.len());
        } else {
            eprintln!("Core: run({cmd}, {args:?})");
        }
        let result = self
            .library()?
            .run(cmd, operation, vin, &key, timeouts)
            .await
            .map_err(|e| HelperError::SessionUnavailable(format!("{cmd}: {e}")));
        if let Ok(outcome) = &result {
            if outcome.ok {
                match cmd {
                    Command::VehicleName => self.remember_vehicle_name(&outcome.stdout),
                    Command::SetVehicleName => self.remember_vehicle_name(&args[0]),
                    // Its name has nothing left to name.
                    Command::RemoveKey => {
                        if let Err(error) = self.set_key_name(&args[0], "") {
                            crate::keylog::log("core", &format!("key name not forgotten: {error}"));
                        }
                    }
                    _ => (),
                }
            }
        }
        // Outcomes reach the UI only as transient text; keep them in the
        // phone-key log too. Never log arguments (PINs, coordinates, keys).
        match &result {
            Ok(outcome) if outcome.ok => crate::keylog::log("core", &format!("command {cmd} ok")),
            Ok(outcome) => crate::keylog::log(
                "core",
                &format!(
                    "command {cmd} failed exit={}: {}",
                    outcome.exit_code,
                    outcome.stderr.trim()
                ),
            ),
            Err(error) => crate::keylog::log("core", &format!("command failed: {error}")),
        }
        result
    }

    /// Creates (or, without `force`, reuses) the private key and returns its
    /// PEM public key. A new key is stored in the vault before it is used.
    pub(crate) async fn generate_key(&self, force: bool) -> Result<String, OperationError> {
        let _gate = self.phone_key_gate.lock().await;
        lock(&self.cfg)
            .ensure_writable()
            .map_err(OperationError::Persist)?;
        let state = self.refreshed_key(true);
        match (&state, force) {
            (KeyState::Ready(key), false) => {
                eprintln!("Core: generate_key(force=false) reusing the stored key");
                return rt::blocking(|| crate::keys::write_public(key, &self.public_key_path()))
                    .map_err(OperationError::KeygenFailed);
            }
            (KeyState::Invalid(error), false) => {
                return Err(OperationError::KeygenFailed(error.clone()));
            }
            // Replacing a key that can't be read could unpair the phone for
            // nothing: the vault would most likely refuse the write too.
            (KeyState::Unavailable(error), _) => {
                return Err(OperationError::KeygenFailed(format!(
                    "secure key storage is locked ({error}); retry and confirm the unlock prompt"
                )));
            }
            _ => (),
        }
        // Persist the enrollment reset before a potentially destructive key
        // write. A failure must never leave a new key marked paired. Copied
        // only now: a switch may have changed during the prompt above.
        self.update_config(
            |cfg| {
                cfg.vin_state = VinState::Unpaired;
                Ok(())
            },
            OperationError::Persist,
        )?;
        self.stop_phone_key_locked().await;
        // A live session holds the old private key: retire it before the key
        // changes so nothing signs with a stale key.
        if let Some(session) = &self.session {
            session.invalidate().await;
        }
        eprintln!("Core: generate_key(force={force})");
        let key = PrivateKey::generate();
        rt::blocking(|| self.store_key(&key))
    }

    /// [`Self::generate_key`]'s vault and file work.
    fn store_key(&self, key: &PrivateKey) -> Result<String, OperationError> {
        let stored = key
            .to_pem()
            .and_then(|pem| self.vault.store(pem.as_bytes()));
        if let Err(error) = stored {
            // The vault may have dropped the old key before failing.
            *lock(&self.key) = Self::open_key(self.vault.as_ref(), &self.private_key_path());
            crate::keylog::log("core", &format!("key not stored: {error}"));
            return Err(OperationError::KeygenFailed(format!(
                "could not store the key in secure storage: {error}"
            )));
        }
        *lock(&self.key) = KeyState::Ready(key.clone());
        if self.private_key_path().exists() {
            Self::scrub_legacy(&self.private_key_path());
        }
        crate::keys::write_public(key, &self.public_key_path())
            .map_err(OperationError::KeygenFailed)
    }

    /// Enrolls the current public key with the vehicle via BLE, requiring
    /// physical NFC-card approval at the center console.
    pub(crate) async fn pair(&self) -> Result<(bool, String, String), HelperError> {
        let pairing = match self.prepare_pairing().await? {
            Ok(pairing) => pairing,
            Err(refusal) => return Ok((false, String::new(), refusal)),
        };
        let outcome = self.enroll(&pairing).await?;
        if !outcome.ok {
            return Ok((false, outcome.stdout, outcome.stderr.trim().to_string()));
        }
        self.finish_pairing(&pairing).await?;
        if let Err(start_error) = self.start_phone_key().await {
            return Ok((
                false,
                outcome.stdout,
                format!("paired, but automatic phone key could not start: {start_error}"),
            ));
        }
        Ok((true, outcome.stdout, String::new()))
    }

    /// Pairing's first part, under the gate: stop presence and take what
    /// enrollment needs. `Ok(Err(_))` is a refusal to show the user.
    async fn prepare_pairing(&self) -> Result<Result<Pairing, String>, HelperError> {
        let _gate = self.phone_key_gate.lock().await;
        let session = self.session.as_ref().ok_or_else(|| {
            HelperError::SessionUnavailable(
                "pairing requires a persistent session to confirm NFC enrollment".to_string(),
            )
        })?;
        lock(&self.cfg)
            .ensure_writable()
            .map_err(|e| HelperError::SessionUnavailable(e.to_string()))?;
        self.stop_phone_key_locked().await;
        // Start presence after pairing in a new generation: a `Stopped` from
        // the presence stopped here may still be queued, and must not match
        // (and retire) the restarted one (see model/phone_key_lifecycle.qnt).
        session.invalidate().await;
        let (vin, key, timeouts) = self.snapshot_locked()?;
        let public_key_path = self.public_key_path();
        let data = match rt::blocking(|| std::fs::read(&public_key_path)) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Err(
                    "no public key on file; call GenerateKey first".to_string()
                ));
            }
            read => read.map_err(|error| HelperError::SessionUnavailable(error.to_string()))?,
        };
        let public_key =
            crate::keys::parse_public(&data).map_err(HelperError::SessionUnavailable)?;
        Ok(Ok(Pairing {
            vin,
            key,
            timeouts,
            public_key_path,
            public_key,
        }))
    }

    /// Pairing's second part, without the gate: configuration changes and
    /// presence stop must not wait for NFC approval. Only the protocol
    /// library confirms vehicle enrollment.
    async fn enroll(&self, pairing: &Pairing) -> Result<RunOutcome, HelperError> {
        eprintln!("Core: pair()");
        self.library()?
            .pair(
                &pairing.public_key_path,
                pairing.vin,
                &pairing.key,
                pairing.timeouts,
            )
            .await
            .map_err(|e| {
                HelperError::SessionUnavailable(format!(
                    "persistent session failed during pairing: {e}"
                ))
            })
    }

    /// Pairing's last part, under the gate again: mark the VIN paired if
    /// neither it nor the key changed meanwhile. The caller then starts
    /// presence.
    async fn finish_pairing(&self, pairing: &Pairing) -> Result<(), HelperError> {
        let _gate = self.phone_key_gate.lock().await;
        self.update_config(
            // `save` refuses a configuration this version cannot write.
            |cfg| {
                if cfg.vin != Some(pairing.vin) {
                    return Err(HelperError::SessionUnavailable(
                        "configuration changed during pairing; refusing to mark another VIN paired"
                            .into(),
                    ));
                }
                if crate::keys::public_bytes(&pairing.public_key_path)
                    .map_err(HelperError::SessionUnavailable)?
                    != pairing.public_key
                {
                    return Err(HelperError::SessionUnavailable(
                        "key changed during pairing; refusing to mark an unenrolled key paired"
                            .into(),
                    ));
                }
                cfg.vin_state = VinState::Paired;
                Ok(())
            },
            |e| {
                HelperError::SessionUnavailable(format!(
                    "paired key but could not persist phone-key state: {e}"
                ))
            },
        )?;
        Ok(())
    }

    /// Starts the background `BlueZ` proximity/authentication service when the
    /// current key is paired to the configured VIN. Idempotent.
    pub(crate) async fn start_phone_key(&self) -> Result<(), OperationError> {
        let _gate = self.phone_key_gate.lock().await;
        // Shut down for good: a start could only fail, and would be retried
        // every few seconds with the CPU lease held.
        if self
            .session
            .as_ref()
            .is_some_and(ProtocolClient::is_cancelled)
        {
            return Err(OperationError::NoSession);
        }
        self.phone_key_awaits_key.store(false, Ordering::SeqCst);
        lock(&self.cfg)
            .ensure_writable()
            .map_err(OperationError::Persist)?;
        let (eligible_vin, connect, command) = {
            let cfg = lock(&self.cfg);
            (
                cfg.vin
                    .filter(|_| cfg.vin_state == VinState::Paired && self.key_stored()),
                cfg.connect_timeout_sec,
                cfg.command_timeout_sec,
            )
        };
        let decision = crate::lifecycle::start(
            self.phone_key_started.load(Ordering::SeqCst),
            self.session
                .as_ref()
                .is_some_and(ProtocolClient::is_presence_active),
            eligible_vin.is_some(),
        );
        let (vin, retire_first) = match (decision, eligible_vin) {
            (Start::Running, _) => return Ok(()),
            (Start::Launch { retire_first }, Some(vin)) => (vin, retire_first),
            (Start::NotEligible | Start::Launch { .. }, _) => {
                self.phone_key_started.store(false, Ordering::SeqCst);
                self.set_phone_key_enabled(false);
                crate::keylog::log("core", "phone-key start refused: not paired");
                return Err(OperationError::NotPaired);
            }
        };
        self.phone_key_started.store(false, Ordering::SeqCst);
        let Some(session) = &self.session else {
            crate::keylog::log("core", "phone-key start refused: no session client");
            return Err(OperationError::NoSession);
        };
        // Presence also restarts in the background: never prompt from here.
        let key = match self.private_key(false) {
            Ok(key) => key,
            Err(error) => {
                self.set_phone_key_enabled(false);
                self.phone_key_awaits_key
                    .store(self.key_locked(), Ordering::SeqCst);
                crate::keylog::log("core", &format!("phone-key start refused: {error}"));
                return Err(OperationError::KeygenFailed(error.to_string()));
            }
        };
        if retire_first {
            // Retire a dead/non-presence generation before starting scanning.
            // Its pending stopped event must not restart the replacement again.
            session.invalidate().await;
        }
        self.set_phone_key_enabled(true);
        crate::keylog::log(
            "core",
            &format!("phone-key start vin={vin} connect={connect}s"),
        );
        match session
            .start_presence(vin, &key, Timeouts { connect, command })
            .await
        {
            Ok(()) => {
                self.phone_key_started.store(true, Ordering::SeqCst);
                *lock(&self.phone_key_retry_at) = None;
                crate::keylog::log("core", "phone-key presence started");
                Ok(())
            }
            Err(error) => {
                self.phone_key_started.store(false, Ordering::SeqCst);
                self.schedule_phone_key_retry();
                crate::keylog::log("core", &format!("phone-key start failed: {error}"));
                Err(match error {
                    SessionError::BluetoothOff(message) => OperationError::BluetoothOff(message),
                    other => OperationError::PresenceFailed(other.to_string()),
                })
            }
        }
    }

    /// Stops proximity mode and closes its live BLE connection. Idempotent.
    pub(crate) async fn stop_phone_key(&self) {
        let _gate = self.phone_key_gate.lock().await;
        self.stop_phone_key_locked().await;
    }

    async fn stop_phone_key_locked(&self) {
        self.phone_key_awaits_key.store(false, Ordering::SeqCst);
        self.set_phone_key_enabled(false);
        *lock(&self.phone_key_retry_at) = None;
        if !self.phone_key_started.load(Ordering::SeqCst) {
            return;
        }
        crate::keylog::log("core", "phone-key stop");
        if let Some(session) = &self.session {
            if session.stop_presence().await.is_err() {
                session.invalidate().await;
            }
        }
        self.phone_key_started.store(false, Ordering::SeqCst);
    }

    pub(crate) fn phone_key_enabled(&self) -> bool {
        self.phone_key_enabled.load(Ordering::SeqCst)
    }

    /// Whether the MCE CPU lease is wanted now: always while the phone key
    /// is on, unless the phone may sleep and the car is waited for by
    /// address (see `Config::phone_may_sleep`). Even then, briefly while the
    /// car is near and a connection retry is pending
    /// (`phone_key::RetryAwake`).
    pub(crate) fn cpu_lease_wanted(&self) -> bool {
        if !self.phone_key_enabled() {
            return false;
        }
        let Some(session) = self.session.as_ref() else {
            return true;
        };
        !(self.phone_may_sleep() && session.connects_by_address()) || session.retry_awake()
    }

    pub(crate) fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub(crate) fn update_check(&self) -> crate::update::UpdateCheck {
        lock(&self.cfg).update_check
    }

    /// Persists the update check setting.
    pub(crate) fn set_update_check(
        &self,
        check: crate::update::UpdateCheck,
    ) -> Result<(), OperationError> {
        self.update_config(
            |cfg| {
                cfg.update_check = check;
                Ok(())
            },
            OperationError::Persist,
        )
        .map(drop)
    }

    pub(crate) fn phone_may_sleep(&self) -> bool {
        lock(&self.cfg).phone_may_sleep
    }

    /// Persists whether the phone may sleep and wakes the lease task so it
    /// takes or drops the lease at once. Never touches the BLE session, so
    /// never waits for the lifecycle gate.
    pub(crate) fn set_phone_may_sleep(&self, enabled: bool) -> Result<(), OperationError> {
        self.update_config(
            |cfg| {
                cfg.phone_may_sleep = enabled;
                Ok(())
            },
            OperationError::Persist,
        )?;
        self.wake_keepalive();
        Ok(())
    }

    fn set_phone_key_enabled(&self, enabled: bool) {
        self.phone_key_enabled.store(enabled, Ordering::SeqCst);
        self.wake_keepalive();
    }

    /// Has the CPU lease task look at the lease again.
    pub(crate) fn wake_keepalive(&self) {
        self.keepalive_wakeup.notify_one();
    }

    /// The latest body controller reading of the connected phone key.
    pub(crate) fn take_body_status(&self) -> Option<crate::protocol_client::BodyStatus> {
        self.session.as_ref()?.take_body_status()
    }

    /// Event observation is independent of lifecycle locks and radio I/O.
    pub(crate) fn drain_phone_key_event(&self) -> Option<SessionEvent> {
        let session = self.session.as_ref()?;
        if session.take_wait_mode_changed() {
            self.wake_keepalive();
        }
        let due = lock(&self.vehicle_address_retry_at).is_none_or(|at| Instant::now() >= at);
        if due {
            if let Some(reported) = session.take_reported_address() {
                self.remember_vehicle_address(session, reported);
            }
        }
        session.poll_event()
    }

    /// Saves the car's Bluetooth address reported by the protocol session.
    /// Never waits for the lifecycle gate, only for another config save.
    /// When the save fails, the address is put back and retried later (see
    /// [`Self::wait_phone_key_event`]). An address for another VIN than the
    /// configured one is dropped.
    fn remember_vehicle_address(&self, session: &ProtocolClient, reported: VehicleAddress) {
        let saved = self.update_config(
            |cfg| {
                if cfg.vin == Some(reported.vin) {
                    cfg.vehicle_address = Some(reported.address);
                }
                Ok(())
            },
            |error| error,
        );
        match saved {
            Ok(true) => crate::keylog::log("core", "vehicle address saved"),
            Ok(false) => (),
            Err(error) => {
                crate::keylog::log("core", &format!("vehicle address not saved: {error}"));
                self.retry_vehicle_address(session, reported);
                return;
            }
        }
        *lock(&self.vehicle_address_retry_at) = None;
    }

    /// Puts a reported address whose save failed back, for another try
    /// after `VEHICLE_ADDRESS_SAVE_RETRY`.
    fn retry_vehicle_address(&self, session: &ProtocolClient, reported: VehicleAddress) {
        session.restore_reported_address(reported);
        *lock(&self.vehicle_address_retry_at) = Some(Instant::now() + VEHICLE_ADDRESS_SAVE_RETRY);
    }

    /// Waits for a phone-key event, or until a vehicle address that could
    /// not be saved yet is due for another try.
    pub(crate) async fn wait_phone_key_event(&self) {
        let Some(session) = &self.session else {
            return std::future::pending::<()>().await;
        };
        let retry_at = *lock(&self.vehicle_address_retry_at);
        tokio::select! {
            () = session.wait_event() => {}
            () = rt::sleep_until(retry_at) => {}
        }
    }

    pub(crate) fn session_generation(&self) -> u64 {
        self.session.as_ref().map_or(0, ProtocolClient::generation)
    }

    /// When a presence restart after a failed start becomes due, if one is
    /// still to come. One that has passed is none: the executor sleeps until
    /// this.
    #[cfg(test)]
    pub(crate) fn phone_key_retry_deadline(&self) -> Option<Instant> {
        self.phone_key_retry_deadline_at(Instant::now())
    }

    /// [`Self::phone_key_retry_deadline`] as of `now`: the executor decides
    /// whether a restart is due, and how long to sleep, from one reading of
    /// the clock. With two, a deadline passing in between was neither due
    /// nor slept until.
    pub(crate) fn phone_key_retry_deadline_at(&self, now: Instant) -> Option<Instant> {
        (*lock(&self.phone_key_retry_at)).filter(|deadline| *deadline > now)
    }

    /// Called only by the serial lifecycle executor. Never from the UI/control
    /// event drain: restarting can wait for a complete radio round trip.
    #[cfg(test)]
    pub(crate) async fn maintain_phone_key(
        &self,
        stopped_generation: u64,
    ) -> Option<Result<(), OperationError>> {
        self.maintain_phone_key_at(stopped_generation, Instant::now())
            .await
    }

    /// [`Self::maintain_phone_key`], due as of `now` (see
    /// [`Self::phone_key_retry_deadline_at`]).
    pub(crate) async fn maintain_phone_key_at(
        &self,
        stopped_generation: u64,
        now: Instant,
    ) -> Option<Result<(), OperationError>> {
        if self.retire_for_maintenance(stopped_generation, now).await {
            Some(self.start_phone_key().await)
        } else {
            None
        }
    }

    /// The first half of [`Self::maintain_phone_key`], under the gate:
    /// whether presence must start again, its session already retired.
    async fn retire_for_maintenance(&self, stopped_generation: u64, now: Instant) -> bool {
        let _gate = self.phone_key_gate.lock().await;
        let due = self.phone_key_retry_deadline_at(now).is_none();
        let decision = crate::lifecycle::maintain(
            stopped_generation,
            self.session_generation(),
            self.phone_key_enabled(),
            self.phone_key_started.load(Ordering::SeqCst),
            due,
        );
        if decision.stopped {
            self.phone_key_started.store(false, Ordering::SeqCst);
        }
        if decision.restart {
            if let Some(session) = &self.session {
                session.invalidate().await;
            }
        }
        decision.restart
    }

    /// Non-blocking shutdown request (safe on the GUI thread).
    pub(crate) fn cancel_session(&self) {
        self.set_phone_key_enabled(false);
        if let Some(session) = &self.session {
            session.cancel();
        }
    }

    pub(crate) async fn reap_session(&self) {
        if let Some(session) = &self.session {
            session.invalidate().await;
        }
    }

    fn schedule_phone_key_retry(&self) {
        *lock(&self.phone_key_retry_at) = Some(Instant::now() + PHONE_KEY_RETRY);
    }

    /// Called when the device resumes from system suspend. The `org.bluez`
    /// system-bus connection and any live GATT link are typically stale after
    /// the freezer, so retire the session; the caller then starts presence
    /// on a fresh one ([`Self::start_phone_key`]).
    pub(crate) async fn handle_resume(&self) {
        let _gate = self.phone_key_gate.lock().await;
        crate::keylog::log("core", "resume from suspend - recycling BLE session");
        // Allow `start_phone_key` to claim the flag again.
        self.phone_key_started.store(false, Ordering::SeqCst);
        if let Some(session) = &self.session {
            // Clears its events too.
            session.invalidate().await;
        }
    }

    /// Test-only access to the protocol client.
    #[cfg(test)]
    pub(crate) fn protocol(&self) -> &ProtocolClient {
        self.session.as_ref().expect("protocol client")
    }

    #[cfg(test)]
    pub(crate) async fn set_config(
        &self,
        vin: &str,
        model: &str,
        key_name: &str,
        connect_timeout_sec: i32,
        command_timeout_sec: i32,
    ) -> Result<(), OperationError> {
        self.set_config_with_cover_actions(
            vin,
            model,
            key_name,
            connect_timeout_sec,
            command_timeout_sec,
            None,
        )
        .await
    }

    /// Persists new settings. Only a VIN or timeout change retires the
    /// protocol session; cosmetic settings (model, key name, cover actions)
    /// never disturb a live phone-key link.
    pub(crate) async fn set_config_with_cover_actions(
        &self,
        vin: &str,
        model: &str,
        key_name: &str,
        connect_timeout_sec: i32,
        command_timeout_sec: i32,
        cover_actions: Option<(Option<CoverAction>, Option<CoverAction>)>,
    ) -> Result<(), OperationError> {
        let crate::config::ValidConfig {
            vin,
            model,
            key_name,
        } = crate::config::validate_config(
            vin,
            model,
            key_name,
            connect_timeout_sec,
            command_timeout_sec,
        )?;

        let gate = self.phone_key_gate.lock().await;
        let logged_key_name = key_name.clone();
        let (mut vin_changed, mut session_changed) = (false, false);
        self.update_config(
            |cfg| {
                vin_changed = cfg.vin != vin;
                session_changed = vin_changed
                    || cfg.connect_timeout_sec != connect_timeout_sec
                    || cfg.command_timeout_sec != command_timeout_sec;
                cfg.vin = vin;
                cfg.model = model;
                cfg.key_name = key_name;
                cfg.connect_timeout_sec = connect_timeout_sec;
                cfg.command_timeout_sec = command_timeout_sec;
                if let Some((left, right)) = cover_actions {
                    cfg.cover_left_action = left;
                    cfg.cover_right_action = right;
                }
                if vin_changed {
                    cfg.vin_state = VinState::Unpaired;
                    // A different car: its name and address have to be
                    // learned again.
                    cfg.vehicle_name.clear();
                    cfg.vehicle_address = None;
                }
                Ok(())
            },
            OperationError::Persist,
        )?;
        eprintln!(
            "Core: set_config(vin={}, model={model:?}, keyName={logged_key_name:?}, connectTimeout={connect_timeout_sec}s, commandTimeout={command_timeout_sec}s)",
            crate::keylog::redact(&vin.map_or_default(|vin| vin.to_string())),
        );
        // Only for a different car: an address the radio reported during
        // the save must not be overwritten with the one read before it.
        if vin_changed {
            if let Some(session) = &self.session {
                session.set_vehicle_address(vin, None);
            }
        }
        if !session_changed {
            return Ok(());
        }
        // Presence runs with the old VIN/timeouts: retire it.
        self.stop_phone_key_locked().await;
        if let Some(session) = &self.session {
            session.invalidate().await;
        }
        drop(gate);
        if !vin_changed {
            let _ = self.start_phone_key().await;
        }
        Ok(())
    }

    /// Parses shared text without sending anything, so the Navigation page
    /// can show "will send coordinates" vs "will send address" before the
    /// user confirms. Returns (kind, value1, value2): ("gps", lat, lon) or
    /// ("address", text, "").
    pub(crate) fn preview_destination(
        text: &str,
    ) -> Result<(DestinationKind, String, String), HelperError> {
        parse_shared_text(text)
            .map(|destination| destination.preview())
            .map_err(|e| HelperError::InvalidArgument(e.to_string()))
    }

    /// Sends a parsed destination to the car navigation over the live BLE
    /// session (signed field-53/field-21 actions — see
    /// `docs/navigation-share.md`). Serializes against other BLE commands.
    pub(crate) async fn share_destination(
        &self,
        text: &str,
    ) -> Result<(bool, String, String), HelperError> {
        let dest =
            parse_shared_text(text).map_err(|e| HelperError::InvalidArgument(e.to_string()))?;
        let (vin, key, timeouts) = self.snapshot().await?;
        let session = self.session.as_ref().ok_or_else(|| {
            HelperError::SessionUnavailable("persistent BLE session is unavailable".to_string())
        })?;
        let operation = match dest {
            Destination::LatLon { lat, lon } => Operation::NavigateGps {
                latitude: lat,
                longitude: lon,
            },
            Destination::Address(address) => Operation::NavigateAddress(address),
        };
        eprintln!("Core: share_destination()");
        session
            .execute_in(Domain::Infotainment, operation, vin, &key, timeouts)
            .await
            .map(|o| (o.ok, o.stdout, o.stderr))
            .map_err(|e| HelperError::SessionUnavailable(format!("navigation share failed: {e}")))
    }

    /// The configured VIN, without any filesystem access.
    pub(crate) fn vin(&self) -> Option<Vin> {
        lock(&self.cfg).vin
    }

    pub(crate) fn get_config(&self) -> GetConfigReply {
        // Snapshot config under the lock, then do filesystem I/O unlocked.
        let (vin, model, key_name, connect_timeout_sec, command_timeout_sec) = {
            let cfg = lock(&self.cfg);
            (
                cfg.vin,
                cfg.model,
                cfg.key_name.clone(),
                cfg.connect_timeout_sec,
                cfg.command_timeout_sec,
            )
        };
        // A key needs both halves: the public file and a stored private key.
        let pub_key =
            rt::blocking(|| std::fs::read_to_string(self.public_key_path())).unwrap_or_default();
        let has_key = !pub_key.trim().is_empty() && self.key_stored();
        (
            vin,
            model,
            key_name,
            connect_timeout_sec,
            command_timeout_sec,
            has_key,
            pub_key,
        )
    }

    /// Persists the status-notification settings alone; a cosmetic change
    /// that never touches the phone-key session, so never waits for the
    /// lifecycle gate.
    pub(crate) fn set_notification(
        &self,
        enabled: bool,
        actions: &[CoverAction],
    ) -> Result<(), OperationError> {
        let actions = crate::config::normalize_notification_actions(actions);
        self.update_config(
            |cfg| {
                cfg.notification_enabled = enabled;
                cfg.notification_actions = actions;
                Ok(())
            },
            OperationError::Persist,
        )?;
        Ok(())
    }

    /// Caches the car's own name in the config. Best effort: an unchanged
    /// or invalid name, or a failed save, keeps the previous one.
    /// The names the user gave the car's keys, by public key (hex point).
    pub(crate) fn key_names(&self) -> std::collections::BTreeMap<String, String> {
        lock(&self.cfg).key_names.clone()
    }

    /// Names the key `public_key` (hex, PEM or a file, as `add-key` takes
    /// it); an empty name forgets it.
    pub(crate) fn set_key_name(&self, public_key: &str, name: &str) -> Result<(), String> {
        /// Longer is not a name: the list shows one line.
        const MAX: usize = 64;
        let point = crate::keys::hex(&crate::protocol_commands::public_key(public_key)?);
        let name = name.trim();
        if name.chars().count() > MAX || name.chars().any(char::is_control) {
            return Err(format!("a key name is one line of up to {MAX} characters"));
        }
        self.update_config(
            |cfg| {
                if name.is_empty() {
                    cfg.key_names.remove(&point);
                } else {
                    cfg.key_names.insert(point, name.to_string());
                }
                Ok(())
            },
            |error| error.to_string(),
        )
        .map(drop)
    }

    fn remember_vehicle_name(&self, name: &str) {
        let Ok(name) = crate::config::validate_vehicle_name(name) else {
            return;
        };
        let saved = self.update_config(
            |cfg| {
                cfg.vehicle_name = name.to_string();
                Ok(())
            },
            |error| error,
        );
        if let Err(error) = saved {
            crate::keylog::log("core", &format!("vehicle name not saved: {error}"));
        }
    }

    /// "What's new": the versions not seen yet, or all of them.
    #[cfg(feature = "runtime")]
    pub(crate) fn changelog(&self, unseen: bool) -> Vec<crate::changelog::Release> {
        if unseen {
            crate::changelog::unseen(&lock(&self.cfg).seen_version)
        } else {
            crate::changelog::releases()
        }
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn changelog_pending(&self) -> bool {
        !self.changelog(true).is_empty()
    }

    /// This version's changes were shown.
    #[cfg(feature = "runtime")]
    pub(crate) fn mark_changelog_seen(&self) -> Result<(), String> {
        self.update_config(
            |cfg| {
                env!("CARGO_PKG_VERSION").clone_into(&mut cfg.seen_version);
                Ok(())
            },
            |error| error.to_string(),
        )
        .map(drop)
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn vehicle_name(&self) -> String {
        lock(&self.cfg).vehicle_name.clone()
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn notification_settings(&self) -> (bool, Vec<CoverAction>) {
        let cfg = lock(&self.cfg);
        (cfg.notification_enabled, cfg.notification_actions.clone())
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn cover_actions(&self) -> (CoverAction, CoverAction) {
        let cfg = lock(&self.cfg);
        (
            cfg.cover_left_action.unwrap_or(CoverAction::FrunkOpen),
            cfg.cover_right_action.unwrap_or(CoverAction::TrunkOpen),
        )
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        // The runtime explicitly cancels/stops workers before final destruction.
        // The protocol client, dropped next, retires its session.
        self.set_phone_key_enabled(false);
        *lock(&self.phone_key_retry_at) = None;
        self.phone_key_started.store(false, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod replay_tests;

/// Test setup shared across modules.
#[cfg(test)]
pub(crate) mod testing {
    use super::Core;
    use crate::config::{Config, VinState};
    use crate::protocol_client::ProtocolClient;
    use crate::tesla_ble::fake;
    use std::path::Path;

    /// A core in `dir` for `vin`, with a key, on the production protocol
    /// client over the fake Go library.
    pub(crate) fn fake_core(dir: &Path, vin: &str, state: VinState) -> Core {
        fake_core_with(
            dir,
            &Config {
                vin: Some(crate::ids::vin(vin)),
                vin_state: state,
                ..Config::default()
            },
        )
    }

    /// Waits until `done`, for up to 5 s, failing the test with `what`.
    pub(crate) fn eventually(what: &str, done: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "no {what}");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    /// [`fake_core`] with the configuration `config`.
    pub(crate) fn fake_core_with(dir: &Path, config: &Config) -> Core {
        config.save(&dir.join("config.json")).unwrap();
        crate::keys::write_legacy_files(&dir.join("private_key.pem"), &dir.join("public_key.pem"));
        Core::new(dir, Some(ProtocolClient::with_library(fake::library()))).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::Core;
    use crate::config::{Config, VinState};
    use crate::keys::PrivateKey;
    use crate::protocol_client::{ProtocolClient, VehicleAddress};
    use crate::rt;
    use crate::share::DestinationKind;
    use crate::tesla_ble::fake;
    use crate::vault::{KeyVault, TestVault};
    use std::sync::atomic::Ordering;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use super::testing::fake_core;

    #[test]
    fn vehicle_address_is_saved_for_its_vin_and_cleared_with_the_vin() {
        let dir = tempfile::tempdir().unwrap();
        let vin = "5YJ3E1EA0PF100009";
        let core = fake_core(dir.path(), vin, VinState::Paired);
        let session = core.session.as_ref().unwrap();
        let saved = || {
            Config::load(&dir.path().join("config.json"))
                .unwrap()
                .vehicle_address
        };
        let reported = |vin: &str, address: &str| VehicleAddress {
            vin: crate::ids::vin(vin),
            address: crate::ids::address(address),
        };
        // An address reported for another VIN is dropped.
        core.remember_vehicle_address(session, reported("5YJ3E1EA0PF100010", "C0:FF:EE:12:34:56"));
        assert_eq!(saved(), None);
        assert!(core.vehicle_address_retry_at.lock().unwrap().is_none());
        core.remember_vehicle_address(session, reported(vin, "C0:FF:EE:12:34:56"));
        assert_eq!(saved(), Some(crate::ids::address("C0:FF:EE:12:34:56")));
        // The lifecycle gate does not hold it up.
        {
            let _gate = core.phone_key_gate.blocking_lock();
            core.remember_vehicle_address(session, reported(vin, "C0:FF:EE:12:34:57"));
        }
        assert_eq!(saved(), Some(crate::ids::address("C0:FF:EE:12:34:57")));
        // One whose save failed is kept, with a retry deadline that wakes the
        // event loop, and saved by a later drain.
        core.retry_vehicle_address(session, reported(vin, "C0:FF:EE:12:34:58"));
        assert_eq!(saved(), Some(crate::ids::address("C0:FF:EE:12:34:57")));
        assert!(core.vehicle_address_retry_at.lock().unwrap().is_some());
        let _ = core.drain_phone_key_event();
        assert_eq!(
            saved(),
            Some(crate::ids::address("C0:FF:EE:12:34:57")),
            "not due yet"
        );
        *core.vehicle_address_retry_at.lock().unwrap() = Some(Instant::now());
        // The due retry wakes the event loop. Not under Miri: the wait starts
        // the async runtime, whose worker threads outlive the test.
        #[cfg(not(miri))]
        rt::test_block_on(core.wait_phone_key_event());
        let _ = core.drain_phone_key_event();
        assert_eq!(saved(), Some(crate::ids::address("C0:FF:EE:12:34:58")));
        assert!(core.vehicle_address_retry_at.lock().unwrap().is_none());
        // A different car: the address goes with the VIN.
        rt::test_block_on(core.set_config("5YJ3E1EA0PF100010", "", "phone", 20, 5)).unwrap();
        assert_eq!(saved(), None);
    }

    /// After a failed save the file may differ from memory: the next change
    /// is written even if memory would not change. A failed sync after the
    /// rename could otherwise leave a new key marked paired on disk.
    #[test]
    fn a_failed_save_is_followed_by_a_write() {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(dir.path(), None).unwrap();
        let path = dir.path().join("config.json");
        let may_sleep = core.phone_may_sleep();
        // A directory in its place: the save fails.
        std::fs::remove_file(&path).ok();
        std::fs::create_dir(&path).unwrap();
        assert!(core.set_phone_may_sleep(!may_sleep).is_err());
        std::fs::remove_dir(&path).unwrap();
        // Unchanged in memory, written all the same.
        core.set_phone_may_sleep(may_sleep).unwrap();
        assert!(path.is_file());
        // Then unchanged settings are skipped again.
        std::fs::remove_file(&path).unwrap();
        core.set_phone_may_sleep(may_sleep).unwrap();
        assert!(!path.exists());
    }

    /// A migration whose save failed at startup is written by the next
    /// change, even one that changes nothing.
    #[test]
    fn a_failed_migration_save_is_followed_by_a_write() {
        use std::os::unix::fs::PermissionsExt;
        // Root writes into a read-only directory: nothing would fail.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{"version":1,"vin":"5YJ3E1EA0PF100016","key_name":"phone","connect_timeout_sec":20,"command_timeout_sec":5,"paired_vin":""}"#,
        )
        .unwrap();
        let mode =
            |bits| std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(bits));
        mode(0o555).unwrap();
        let core = Core::new(dir.path(), None).unwrap();
        mode(0o755).unwrap();
        assert!(std::fs::read_to_string(&path)
            .unwrap()
            .contains(r#""version":1"#));
        core.set_phone_may_sleep(core.phone_may_sleep()).unwrap();
        assert!(!std::fs::read_to_string(&path)
            .unwrap()
            .contains(r#""version":1"#));
    }

    /// A retry deadline that passes after the executor read the clock is
    /// still one to sleep until, as of that reading: with a second reading
    /// it was neither due nor slept until, and the retry came up to 30 s
    /// late.
    #[test]
    fn a_deadline_passing_after_the_reading_is_still_slept_until() {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(dir.path(), None).unwrap();
        let now = Instant::now();
        let deadline = now + Duration::from_millis(20);
        *core.phone_key_retry_at.lock().unwrap() = Some(deadline);
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(core.phone_key_retry_deadline_at(now), Some(deadline));
        assert_eq!(core.phone_key_retry_deadline(), None, "passed by now");
    }

    /// A setting saved as it already is writes nothing: no file write, no
    /// fsync on the phone's flash.
    #[test]
    fn unchanged_settings_are_not_written() {
        let dir = tempfile::tempdir().unwrap();
        let vin = "5YJ3E1EA0PF100015";
        let core = fake_core(dir.path(), vin, VinState::Paired);
        let path = dir.path().join("config.json");
        std::fs::remove_file(&path).unwrap();
        core.set_phone_may_sleep(core.phone_may_sleep()).unwrap();
        let (enabled, actions) = core.notification_settings();
        core.set_notification(enabled, &actions).unwrap();
        let (_, model, key_name, connect, command, _, _) = core.get_config();
        rt::test_block_on(core.set_config(vin, model.into(), key_name.as_str(), connect, command))
            .unwrap();
        assert!(!path.exists(), "an unchanged setting was written");
        core.set_phone_may_sleep(!core.phone_may_sleep()).unwrap();
        assert!(path.exists());
    }

    /// Saving the settings keeps an address the radio reported meanwhile,
    /// not yet saved: the next session must start with it.
    #[test]
    fn saving_settings_keeps_a_newly_reported_vehicle_address() {
        let dir = tempfile::tempdir().unwrap();
        let vin = "5YJ3E1EA0PF100018";
        let core = fake_core(dir.path(), vin, VinState::Paired);
        let session = core.session.as_ref().unwrap();
        let reported = Some(crate::ids::address("C0:FF:EE:12:34:59"));
        session.set_vehicle_address(Some(crate::ids::vin(vin)), reported);
        rt::test_block_on(core.set_config(vin, "", "phone", 20, 5)).unwrap();
        assert_eq!(session.vehicle_address().1, reported);
        // A different car starts without one.
        rt::test_block_on(core.set_config("5YJ3E1EA0PF100019", "", "phone", 20, 5)).unwrap();
        assert_eq!(
            session.vehicle_address(),
            (Some(crate::ids::vin("5YJ3E1EA0PF100019")), None)
        );
    }

    #[test]
    fn invalid_vehicle_address_in_config_is_cleared() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let cfg = Config {
            vin: Some(crate::ids::vin("5YJ3E1EA0PF100009")),
            vehicle_address: Some(crate::ids::address("C0:FF:EE:12:34:56")),
            ..Config::default()
        };
        cfg.save(&path).unwrap();
        // Hand-edited to lowercase, which BlueZ never writes.
        let text = std::fs::read_to_string(&path)
            .unwrap()
            .replace("C0:FF:EE:12:34:56", "c0:ff:ee:12:34:56");
        std::fs::write(&path, text).unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.vehicle_address, None);
        assert_eq!(loaded.vin, cfg.vin, "a bad address never costs the VIN");
    }

    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn renaming_the_car_caches_the_trimmed_name_and_rejects_bad_names() {
        let dir = tempfile::tempdir().unwrap();
        let vin = "5YJ3E1EA0PF100020";
        let core = fake_core(dir.path(), vin, VinState::Paired);
        let outcome = rt::test_block_on(core.run("set-vehicle-name", &["  Eel  ".into()])).unwrap();
        assert!(outcome.ok, "{outcome:?}");
        assert_eq!(core.cfg.lock().unwrap().vehicle_name, "Eel");
        assert_eq!(
            Config::load(&dir.path().join("config.json"))
                .unwrap()
                .vehicle_name,
            "Eel"
        );
        // Invalid names never reach the car or the config.
        assert!(rt::test_block_on(core.run("set-vehicle-name", &["   ".into()])).is_err());
        assert_eq!(core.cfg.lock().unwrap().vehicle_name, "Eel");
    }

    fn failing_watch(vin: &str) {
        fake::script(
            vin,
            fake::Script {
                statuses: [(fake::WATCH_START, (fake::FAILED, "radio failure".into()))].into(),
                ..fake::Script::default()
            },
        );
    }

    fn wait_for_event(
        core: &Core,
        kind: crate::phone_key::PresenceEvent,
    ) -> crate::protocol_client::SessionEvent {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Some(event) = core.drain_phone_key_event() {
                if event.kind == kind {
                    return event;
                }
            }
            assert!(Instant::now() < deadline, "no {kind} event");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn stale_stopped_generation_cannot_retire_a_replacement_session() {
        let dir = tempfile::tempdir().unwrap();
        let core = fake_core(dir.path(), "5YJ3E1EA0PF100001", VinState::Paired);
        rt::test_block_on(core.start_phone_key()).unwrap();
        let generation = core.session_generation();
        rt::test_block_on(core.session.as_ref().unwrap().invalidate());
        // The replacement session (a new generation) is started.
        rt::test_block_on(core.start_phone_key()).unwrap();
        let current = core.session_generation();
        assert!(current > generation);
        assert!(rt::test_block_on(core.maintain_phone_key(generation)).is_none());
        assert_eq!(core.session_generation(), current);
        assert!(core.session.as_ref().unwrap().is_presence_active());
        assert!(core.phone_key_started.load(Ordering::SeqCst));
        rt::test_block_on(core.stop_phone_key());
    }

    /// Found by the Quint model (`model/phone_key_lifecycle.qnt`): presence
    /// died just before pairing, and its `Stopped` was still waiting for the
    /// executor when pairing restarted presence. That restart must run in a
    /// new generation, or the stale `Stopped` retires it.
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn stopped_before_pairing_cannot_retire_presence_started_by_pairing() {
        let dir = tempfile::tempdir().unwrap();
        let vin = "5YJ3E1EA0PF100013";
        let core = fake_core(dir.path(), vin, VinState::Paired);
        rt::test_block_on(core.start_phone_key()).unwrap();
        let generation = core.session_generation();
        core.protocol().emit_for_test(
            crate::ids::vin(vin),
            crate::phone_key::PresenceEvent::Stopped,
            "session faulted",
            false,
        );
        let stopped = wait_for_event(&core, crate::phone_key::PresenceEvent::Stopped);
        assert_eq!(stopped.generation, generation);
        let (ok, _, error) = rt::test_block_on(core.pair()).unwrap();
        assert!(ok, "pairing failed: {error}");
        assert!(core.session.as_ref().unwrap().is_presence_active());
        let current = core.session_generation();
        assert!(rt::test_block_on(core.maintain_phone_key(stopped.generation)).is_none());
        assert_eq!(core.session_generation(), current);
        assert!(core.session.as_ref().unwrap().is_presence_active());
        rt::test_block_on(core.stop_phone_key());
    }

    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn concurrent_phone_key_starts_share_one_confirmed_service() {
        use std::sync::{Arc, Barrier};
        let dir = tempfile::tempdir().unwrap();
        let vin = "5YJ3E1EA0PF100002";
        let core = Arc::new(fake_core(dir.path(), vin, VinState::Paired));
        let barrier = Arc::new(Barrier::new(2));
        let callers: Vec<_> = (0..2)
            .map(|_| {
                let core = Arc::clone(&core);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    rt::test_block_on(core.start_phone_key())
                })
            })
            .collect();
        for caller in callers {
            caller.join().unwrap().unwrap();
        }
        let starts = fake::submitted(vin)
            .into_iter()
            .filter(|operation| *operation == fake::WATCH_START)
            .count();
        assert_eq!(starts, 1, "concurrent starts created duplicate services");
        rt::test_block_on(core.stop_phone_key());
    }

    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn phone_key_loss_restarts_and_failed_retries_keep_the_lease_without_spinning() {
        let dir = tempfile::tempdir().unwrap();
        let vin = "5YJ3E1EA0PF100003";
        let core = fake_core(dir.path(), vin, VinState::Paired);
        rt::test_block_on(core.start_phone_key()).unwrap();
        // The watcher fails: the controller reports a terminal stop.
        fake::observe(vin, fake::ObservationKind::WatchFailed, fake::FAILED);
        let stopped = wait_for_event(&core, crate::phone_key::PresenceEvent::Stopped);
        assert_eq!(stopped.vin, crate::ids::vin(vin));
        let generation = core.session_generation();
        assert!(
            rt::test_block_on(core.maintain_phone_key(stopped.generation))
                .unwrap()
                .is_ok()
        );
        assert!(core.session_generation() > generation);
        assert!(core.phone_key_started.load(Ordering::SeqCst));

        // A second loss whose restart fails keeps lease intent and backs off.
        failing_watch(vin);
        fake::observe(vin, fake::ObservationKind::WatchFailed, fake::FAILED);
        let stopped = wait_for_event(&core, crate::phone_key::PresenceEvent::Stopped);
        assert!(
            rt::test_block_on(core.maintain_phone_key(stopped.generation))
                .unwrap()
                .is_err()
        );
        assert!(!core.phone_key_started.load(Ordering::SeqCst));
        assert!(
            core.phone_key_enabled(),
            "retry must retain the CPU lease intent"
        );
        assert!(core.phone_key_retry_deadline().is_some());
        assert!(
            rt::test_block_on(core.maintain_phone_key(0)).is_none(),
            "a failed start must not spin before its retry deadline"
        );
        *core.phone_key_retry_at.lock().unwrap() = Some(Instant::now());
        assert!(rt::test_block_on(core.maintain_phone_key(0))
            .unwrap()
            .is_err());
        assert!(
            core.phone_key_enabled(),
            "a failed retry must retain the CPU lease intent"
        );
        rt::test_block_on(core.stop_phone_key());
        assert!(!core.phone_key_enabled());
        assert!(core.phone_key_retry_deadline().is_none());
    }

    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn failed_initial_start_retains_cpu_lease_intent_until_stop() {
        let dir = tempfile::tempdir().unwrap();
        let vin = "5YJ3E1EA0PF100004";
        failing_watch(vin);
        let core = fake_core(dir.path(), vin, VinState::Paired);
        assert!(rt::test_block_on(core.start_phone_key()).is_err());
        assert!(
            core.phone_key_enabled(),
            "failed startup must keep the phone awake for retry"
        );
        rt::test_block_on(core.stop_phone_key());
        assert!(
            !core.phone_key_enabled(),
            "an explicit stop must release the lease intent"
        );
    }

    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn schedules_with_signed_coordinates_and_end_only_time_are_sent() {
        let dir = tempfile::tempdir().unwrap();
        let core = fake_core(dir.path(), "5YJ3E1EA0PF100005", VinState::Unpaired);
        for args in [
            ["all", "22:00-06:00", "-33.8688", "151.2093"],
            ["all", "22:00-06:00", "37.7749", "-122.4194"],
            ["all", "-06:00", "48.8584", "2.2945"],
        ] {
            let args = args.map(str::to_string);
            let result = rt::test_block_on(core.run("charging-schedule-add", &args));
            assert!(
                result.as_ref().is_ok_and(|outcome| outcome.ok),
                "valid schedule {args:?} rejected: {result:?}"
            );
        }
    }

    #[test]
    fn out_of_range_arguments_are_rejected_before_the_radio() {
        let dir = tempfile::tempdir().unwrap();
        let vin = "5YJ3E1EA0PF100006";
        let core = fake_core(dir.path(), vin, VinState::Unpaired);
        assert!(matches!(
            rt::test_block_on(core.run("charging-set-limit", &["101".into()])),
            Err(crate::error::HelperError::InvalidArgument(_))
        ));
        assert_eq!(fake::submitted(vin), Vec::<u32>::new());
    }

    // Regression: generate_key used to lock cfg twice on the same thread.
    #[cfg_attr(miri, ignore = "key generation outlasts its 5 s deadline under Miri")]
    #[test]
    fn test_generate_key_does_not_deadlock() {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(dir.path(), None).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(rt::test_block_on(core.generate_key(false)));
        });
        let pem = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("generate_key did not return within 5s")
            .unwrap();
        assert!(pem.starts_with("-----BEGIN PUBLIC KEY-----"));
    }

    #[test]
    fn test_generate_key_reuse_keeps_pairing() {
        let dir = tempfile::tempdir().unwrap();
        let core = fake_core(dir.path(), "5YJ3E1EA0PF100007", VinState::Paired);
        let existing = std::fs::read_to_string(core.public_key_path()).unwrap();
        let pubkey = rt::test_block_on(core.generate_key(false))
            .expect("reuse must preserve the existing enrollment");
        assert_eq!(pubkey, existing.trim());
        let cfg = Config::load(&dir.path().join("config.json")).unwrap();
        assert_eq!(cfg.vin_state, VinState::Paired);
        // Forcing a new key resets the enrollment.
        let replaced = rt::test_block_on(core.generate_key(true)).unwrap();
        assert_ne!(replaced, pubkey);
        let cfg = Config::load(&dir.path().join("config.json")).unwrap();
        assert_eq!(cfg.vin_state, VinState::Unpaired);
    }

    #[test]
    fn unknown_config_schema_refuses_settings_keys_and_pairing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let original = r#"{"version":99,"vin":"5YJ3E1EA0PF000000","model":"","key_name":"phone","connect_timeout_sec":20,"command_timeout_sec":5,"vin_state":"paired","future_setting":true}"#;
        std::fs::write(&path, original).unwrap();
        let state_dir = dir.path().to_string_lossy().into_owned();
        let core = Core::new(state_dir, None).unwrap();
        assert!(
            rt::test_block_on(core.set_config("5YJ3E1EA0PF111111", "", "phone", 20, 5)).is_err()
        );
        assert!(rt::test_block_on(core.generate_key(true)).is_err());
        assert!(rt::test_block_on(core.pair()).is_err());
        assert!(matches!(
            rt::test_block_on(core.start_phone_key()),
            Err(crate::error::OperationError::Persist(_))
        ));
        assert_eq!(std::fs::read_to_string(path).unwrap(), original);
        assert!(!core.private_key_path().exists());
    }

    #[test]
    fn review_vin_change_stays_unpaired_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().to_string_lossy().into_owned();
        let core = Core::new(state_dir.clone(), None).unwrap();
        rt::test_block_on(core.set_config("5YJ3E1EA0PF000000", "", "phone", 20, 5)).unwrap();
        // A previous vehicle's key files remain when Settings changes VIN.
        std::fs::write(core.private_key_path(), "previous vehicle private key").unwrap();
        std::fs::write(core.public_key_path(), "previous vehicle public key").unwrap();
        rt::test_block_on(core.set_config("5YJ3E1EA0PF111111", "", "phone", 20, 5)).unwrap();
        drop(core);

        let reopened = Core::new(state_dir, None).unwrap();
        let result = rt::test_block_on(reopened.start_phone_key());
        assert!(
            matches!(result, Err(crate::error::OperationError::NotPaired)),
            "changing VIN requires enrollment for that vehicle, including after restart: {result:?}"
        );
    }

    #[test]
    fn review_startup_does_not_rewrite_unknown_config_schema() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let original = r#"{"version":99,"vin":"5YJ3E1EA0PF000000","model":"","key_name":"phone","connect_timeout_sec":20,"command_timeout_sec":5,"vin_state":"unpaired","future_setting":{"keep":true}}"#;
        std::fs::write(&path, original).unwrap();
        std::fs::write(dir.path().join("private_key.pem"), "private").unwrap();
        std::fs::write(dir.path().join("public_key.pem"), "public").unwrap();
        let state_dir = dir.path().to_string_lossy().into_owned();
        let _core = Core::new(state_dir, None).unwrap();
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            original,
            "an older build must not destroy fields from a newer config schema"
        );
    }

    #[test]
    fn review_failed_config_save_preserves_running_config() {
        let dir = tempfile::tempdir().unwrap();
        let state_dir = dir.path().to_string_lossy().into_owned();
        let core = Core::new(state_dir, None).unwrap();
        rt::test_block_on(core.set_config("5YJ3E1EA0PF000000", "model3", "phone", 20, 5)).unwrap();
        let before = core.get_config();
        // Deterministic rename failure, including when tests run as root.
        std::fs::remove_file(core.config_path()).unwrap();
        std::fs::create_dir(core.config_path()).unwrap();
        assert!(
            rt::test_block_on(core.set_config("5YJ3E1EA0PF111111", "modely", "other", 30, 10))
                .is_err()
        );
        assert_eq!(
            core.get_config(),
            before,
            "a rejected save must not silently change the active vehicle/settings"
        );
    }

    #[test]
    fn test_get_version_is_semver() {
        // The app compares this to its own APP_VERSION on the Settings page
        // and flags a mismatch, so a malformed/empty version would either
        // trip every install with a false warning or hide a real one.
        let v = env!("CARGO_PKG_VERSION");
        let parts: Vec<&str> = v.split('.').collect();
        assert_eq!(parts.len(), 3, "version {v:?} must be x.y.z");
        assert!(
            v.chars().all(|c| c.is_ascii_digit() || c == '.'),
            "version {v:?} must be digits and dots only"
        );
    }

    #[test]
    fn test_preview_destination_vectors() {
        let (kind, v1, v2) = Core::preview_destination("geo:48.8584,2.2945").unwrap();
        assert_eq!(
            (kind, v1.as_str(), v2.as_str()),
            (DestinationKind::Gps, "48.8584", "2.2945")
        );
        let (kind, v1, _) = Core::preview_destination("1600 Amphitheatre Parkway").unwrap();
        assert_eq!(kind, DestinationKind::Address);
        assert_eq!(v1, "1600 Amphitheatre Parkway");
        assert!(Core::preview_destination("").is_err());
        assert!(Core::preview_destination("999,999").is_err());
    }

    #[test]
    fn test_share_destination_needs_vin_and_session() {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(dir.path(), None).unwrap();
        // Unparseable text is refused before anything else.
        assert!(rt::test_block_on(core.share_destination("")).is_err());
        assert!(rt::test_block_on(core.share_destination("999,999")).is_err());
        // No VIN configured (default config) is refused.
        assert!(
            rt::test_block_on(core.share_destination("geo:48.8584,2.2945"))
                .unwrap_err()
                .to_string()
                .contains("VIN")
        );
    }

    #[test]
    fn test_phone_key_requires_completed_pairing() {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(dir.path(), None).unwrap();
        let result = rt::test_block_on(core.start_phone_key());
        assert!(
            result.is_err(),
            "unpaired core must refuse to start a phone key"
        );
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("completed pairing"),
            "reason should point at the missing pairing"
        );
    }

    #[test]
    fn test_legacy_paired_key_is_migrated() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("private_key.pem"), "private").unwrap();
        std::fs::write(dir.path().join("public_key.pem"), "public").unwrap();
        std::fs::write(
            dir.path().join("config.json"),
            r#"{"vin":"5YJ3E1EA0PF000000","model":"","key_name":"harbour-electric-eel","connect_timeout_sec":20,"command_timeout_sec":5}"#,
        )
        .unwrap();
        let core = Core::new(dir.path(), None).unwrap();
        assert_eligible_but_no_session(&core);
    }

    #[test]
    fn test_v2_explicit_unpaired_with_key_files_is_preserved() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("private_key.pem"), "private").unwrap();
        std::fs::write(dir.path().join("public_key.pem"), "public").unwrap();
        std::fs::write(
            dir.path().join("config.json"),
            r#"{"version":2,"vin":"5YJ3E1EA0PF000000","model":"","key_name":"harbour-electric-eel","connect_timeout_sec":20,"command_timeout_sec":5,"vin_state":"unpaired"}"#,
        )
        .unwrap();
        let core = Core::new(dir.path(), None).unwrap();
        assert!(matches!(
            rt::test_block_on(core.start_phone_key()),
            Err(crate::error::OperationError::NotPaired)
        ));
        let cfg = crate::config::Config::load(&dir.path().join("config.json")).unwrap();
        assert_eq!(cfg.vin_state, crate::config::VinState::Unpaired);
    }

    #[test]
    fn test_key_files_without_vin_stay_unpaired() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("private_key.pem"), "private").unwrap();
        std::fs::write(dir.path().join("public_key.pem"), "public").unwrap();
        let core = Core::new(dir.path(), None).unwrap();
        let result = rt::test_block_on(core.start_phone_key());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("completed pairing"),
            "no VIN means phone-key must still wait for pairing"
        );
    }

    #[test]
    fn test_get_config_has_key_requires_usable_keypair() {
        // The UI gates every command on has_key, so a half-present key must
        // not show "Key ready" and then fail every run() with NoKey.
        let dir = tempfile::tempdir().unwrap();
        let key = crate::keys::write_legacy_files(
            &dir.path().join("private_key.pem"),
            &dir.path().join("public_key.pem"),
        );
        std::fs::write(dir.path().join("public_key.pem"), "").unwrap();
        let core = Core::new(dir.path(), None).unwrap();
        let (_, _, _, _, _, has_key, _) = core.get_config();
        assert!(
            !has_key,
            "empty public_key.pem must not count as a usable key"
        );
        crate::keys::write_public(&key, &core.public_key_path()).unwrap();
        assert!(core.get_config().5);

        let other = tempfile::tempdir().unwrap();
        crate::keys::write_public(&key, &other.path().join("public_key.pem")).unwrap();
        let core = Core::new(other.path(), None).unwrap();
        assert!(
            !core.get_config().5,
            "a public key without a stored private key is not a usable key"
        );
    }

    fn vault_core(dir: &std::path::Path) -> (Core, Arc<TestVault>) {
        let vault = Arc::new(TestVault::in_dir(dir));
        let core = Core::with_vault(dir, None, vault.clone()).unwrap();
        (core, vault)
    }

    fn stored_key(vault: &TestVault) -> PrivateKey {
        PrivateKey::from_pem(&vault.stored().expect("a stored key")).unwrap()
    }

    #[test]
    fn legacy_key_file_moves_into_the_vault() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("private_key.pem");
        let key = crate::keys::write_legacy_files(&legacy, &dir.path().join("public_key.pem"));
        let (core, vault) = vault_core(dir.path());
        assert!(!legacy.exists(), "the clear-text key file must be deleted");
        assert_eq!(stored_key(&vault), key);
        assert_eq!(core.private_key(true).unwrap(), key);
    }

    #[test]
    fn legacy_key_file_is_kept_while_the_vault_cannot_take_it() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("private_key.pem");
        let key = crate::keys::write_legacy_files(&legacy, &dir.path().join("public_key.pem"));
        let vault = Arc::new(TestVault::in_dir(dir.path()));
        vault.fail_store.store(true, Ordering::SeqCst);
        let core = Core::with_vault(dir.path(), None, vault.clone()).unwrap();
        assert!(legacy.exists(), "the only copy of the key must survive");
        assert_eq!(core.private_key(true).unwrap(), key);
        drop(core);

        // A locked vault at startup also falls back to the file.
        vault.fail_store.store(false, Ordering::SeqCst);
        vault.fail_load.store(true, Ordering::SeqCst);
        let core = Core::with_vault(dir.path(), None, vault.clone()).unwrap();
        assert!(legacy.exists());
        assert_eq!(core.private_key(true).unwrap(), key);
        drop(core);

        // The next start with a working vault completes the move.
        vault.fail_load.store(false, Ordering::SeqCst);
        let core = Core::with_vault(dir.path(), None, vault.clone()).unwrap();
        assert!(!legacy.exists());
        assert_eq!(stored_key(&vault), key);
        assert_eq!(core.private_key(true).unwrap(), key);
    }

    #[test]
    fn an_interrupted_move_deletes_only_a_matching_legacy_file() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join("private_key.pem");
        let key = crate::keys::write_legacy_files(&legacy, &dir.path().join("public_key.pem"));
        let vault = TestVault::in_dir(dir.path());
        vault.store(key.to_pem().unwrap().as_bytes()).unwrap();
        let _core = Core::with_vault(dir.path(), None, Arc::new(vault)).unwrap();
        assert!(!legacy.exists());

        let other = tempfile::tempdir().unwrap();
        let legacy = other.path().join("private_key.pem");
        crate::keys::write_legacy_files(&legacy, &other.path().join("public_key.pem"));
        let vault = TestVault::in_dir(other.path());
        let stored = PrivateKey::generate();
        vault.store(stored.to_pem().unwrap().as_bytes()).unwrap();
        let core = Core::with_vault(other.path(), None, Arc::new(vault)).unwrap();
        assert!(legacy.exists(), "a different key is never deleted");
        assert_eq!(core.private_key(true).unwrap(), stored);
    }

    #[test]
    fn generated_key_lives_in_the_vault_and_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let (core, vault) = vault_core(dir.path());
        let public = rt::test_block_on(core.generate_key(false)).unwrap();
        assert!(!core.private_key_path().exists());
        assert_eq!(stored_key(&vault), core.private_key(true).unwrap());
        drop(core);
        // Reuse after a restart needs no vault write.
        vault.fail_store.store(true, Ordering::SeqCst);
        let core = Core::with_vault(dir.path(), None, vault).unwrap();
        assert_eq!(rt::test_block_on(core.generate_key(false)).unwrap(), public);
    }

    #[test]
    fn failed_vault_write_reports_an_error_and_writes_no_key_file() {
        let dir = tempfile::tempdir().unwrap();
        let (core, vault) = vault_core(dir.path());
        vault.fail_store.store(true, Ordering::SeqCst);
        let error = rt::test_block_on(core.generate_key(false))
            .unwrap_err()
            .to_string();
        assert!(error.contains("secure storage"), "{error}");
        assert!(!core.private_key_path().exists());
        assert!(!core.public_key_path().exists());
        assert!(!core.get_config().5);
    }

    #[test]
    fn locked_vault_is_not_mistaken_for_a_missing_key() {
        let dir = tempfile::tempdir().unwrap();
        let vin = "5YJ3E1EA0PF100011";
        Config {
            vin: Some(crate::ids::vin(vin)),
            vin_state: VinState::Paired,
            ..Config::default()
        }
        .save(&dir.path().join("config.json"))
        .unwrap();
        let vault = Arc::new(TestVault::in_dir(dir.path()));
        let key = PrivateKey::generate();
        vault.store(key.to_pem().unwrap().as_bytes()).unwrap();
        crate::keys::write_public(&key, &dir.path().join("public_key.pem")).unwrap();
        vault.fail_load.store(true, Ordering::SeqCst);
        let core = Core::with_vault(dir.path(), None, vault.clone()).unwrap();

        assert!(core.get_config().5, "a stored key is still reported");
        for force in [false, true] {
            let error = rt::test_block_on(core.generate_key(force))
                .unwrap_err()
                .to_string();
            assert!(error.contains("unlock prompt"), "{error}");
        }
        assert_eq!(stored_key(&vault), key, "the stored key is never replaced");
        assert_eq!(
            Config::load(&dir.path().join("config.json"))
                .unwrap()
                .vin_state,
            VinState::Paired,
            "a refused replacement keeps the pairing"
        );
        let error = rt::test_block_on(core.run("honk", &[]))
            .unwrap_err()
            .to_string();
        assert!(error.contains("secure key storage"), "{error}");

        // Readable again: the key is picked up without a restart.
        vault.fail_load.store(false, Ordering::SeqCst);
        assert_eq!(core.private_key(true).unwrap(), key);
    }

    #[test]
    fn startup_opens_a_locked_vault_but_background_work_never_prompts() {
        let dir = tempfile::tempdir().unwrap();
        let vin = "5YJ3E1EA0PF100012";
        Config {
            vin: Some(crate::ids::vin(vin)),
            vin_state: VinState::Paired,
            ..Config::default()
        }
        .save(&dir.path().join("config.json"))
        .unwrap();
        let vault = Arc::new(TestVault::in_dir(dir.path()));
        let key = PrivateKey::generate();
        vault.store(key.to_pem().unwrap().as_bytes()).unwrap();
        crate::keys::write_public(&key, &dir.path().join("public_key.pem")).unwrap();

        // After a boot the collection is locked: startup may prompt.
        vault.locked.store(true, Ordering::SeqCst);
        let core = Core::with_vault(dir.path(), None, vault.clone()).unwrap();
        assert_eq!(core.private_key(true).unwrap(), key);
        drop(core);

        // The startup read failed (prompt dismissed): the background
        // phone-key start reads quietly and stays refused.
        vault.locked.store(true, Ordering::SeqCst);
        vault.fail_load.store(true, Ordering::SeqCst);
        let session = ProtocolClient::with_library(fake::library());
        let core = Core::with_vault(dir.path(), Some(session), vault.clone()).unwrap();
        vault.fail_load.store(false, Ordering::SeqCst);
        let quiet = vault.quiet_loads.load(Ordering::SeqCst);
        assert!(rt::test_block_on(core.start_phone_key()).is_err());
        assert_eq!(vault.quiet_loads.load(Ordering::SeqCst), quiet + 1);
        assert!(
            vault.locked.load(Ordering::SeqCst),
            "no prompt from background work"
        );
        // A user action may prompt, and recovers the key without a restart.
        assert_eq!(core.private_key(true).unwrap(), key);
    }

    #[test]
    fn corrupt_stored_key_is_not_silently_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let vault = Arc::new(TestVault::in_dir(dir.path()));
        vault.store(b"corrupt").unwrap();
        let core = Core::with_vault(dir.path(), None, vault.clone()).unwrap();
        assert!(rt::test_block_on(core.generate_key(false)).is_err());
        assert_eq!(vault.stored().unwrap(), b"corrupt");
        // Replace Key is the explicit recovery.
        let public = rt::test_block_on(core.generate_key(true)).unwrap();
        assert_eq!(stored_key(&vault).public_pem().unwrap().trim(), public);
    }

    fn assert_eligible_but_no_session(core: &Core) {
        let result = rt::test_block_on(core.start_phone_key());
        assert!(
            result.is_err(),
            "no persistent session must still refuse to start"
        );
        let reason = result.unwrap_err();
        assert!(
            reason.to_string().contains("persistent BLE session"),
            "key should pass pairing eligibility: {reason}"
        );
    }
}
