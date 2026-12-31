//! In-process control core for harbour-electric-eel (see `docs/architecture.md`).
//! The runtime drives it from its serial BLE executor; config, key files and
//! the in-process protocol library (`protocol_client.rs`) are owned by Rust.
//! The private key is read from the vault once, at startup, and kept in memory.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::commands::Command;
use crate::config::{Config, ConfigVersion, VinState};
use crate::cover_action::CoverAction;
use crate::error::{HelperError, OperationError};
use crate::ids::Vin;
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
#[cfg(test)]
pub(crate) type GetConfigReply = (
    Option<Vin>,
    crate::config::Model,
    crate::ids::KeyName,
    i32,
    i32,
    bool,
    String,
);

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

/// The time limits of a signed command through Tesla's servers: connecting
/// (two round trips) and the command (one), on a session of its own: the
/// radio is left to the phone key.
#[cfg(feature = "runtime")]
const INTERNET_CONNECT_SECONDS: i32 = 20;
#[cfg(feature = "runtime")]
const INTERNET_COMMAND_SECONDS: i32 = 20;

/// The dashboard's status parts (`Core::read_status`), by their names in
/// its reply (`VehicleState.js` `STATUS_PARTS`).
#[cfg(feature = "runtime")]
const STATUS_PARTS: [(crate::reply::Read, &str); 4] = [
    (crate::reply::Read::Body, "body"),
    (crate::reply::Read::Closures, "closures"),
    (crate::reply::Read::Climate, "climate"),
    (crate::reply::Read::Charge, "charge"),
];

/// A status reading's part not read: an action was asked for meanwhile, and
/// took its place (`runtime.rs` `Slot`).
#[cfg(feature = "runtime")]
pub(crate) const STATUS_CUT: &str = "not read: a command was asked for meanwhile";

/// The command reading a status part over Bluetooth, and its arguments.
#[cfg(feature = "runtime")]
fn status_command(part: crate::reply::Read) -> (Command, Vec<String>) {
    use crate::reply::Read;
    match part {
        Read::Body => (Command::BodyControllerState, Vec::new()),
        Read::Closures => (Command::State, vec!["closures".into()]),
        Read::Climate => (Command::State, vec!["climate".into()]),
        Read::Charge => (Command::State, vec!["charge".into()]),
    }
}

/// `cmd`'s typed operation: the single argument parser validates
/// ranges, arity and units (key commands read a key file); a rejection is
/// the caller's argument error.
fn parse_command(
    cmd: Command,
    args: &[String],
) -> Result<crate::tesla_ble::Operation, HelperError> {
    rt::blocking(|| crate::protocol_commands::parse(cmd, args))
        .map_err(|e| HelperError::InvalidArgument(format!("{cmd}: {e}")))
}

/// The status parts read (`STATUS_PARTS`' order) as one reply: each part
/// read under its name, the others' errors under `errors`. Done when one
/// was read; the first error is said either way.
#[cfg(feature = "runtime")]
fn status_outcome(read: &[Result<String, String>]) -> RunOutcome {
    let mut reply = serde_json::Map::new();
    let mut errors = serde_json::Map::new();
    let mut first_error = None;
    for ((_, name), part) in STATUS_PARTS.iter().zip(read) {
        let parsed = part.as_ref().map_err(Clone::clone).and_then(|text| {
            serde_json::from_str::<serde_json::Value>(text).map_err(|e| e.to_string())
        });
        match parsed {
            Ok(value) => {
                reply.insert((*name).into(), value);
            }
            Err(error) => {
                first_error.get_or_insert_with(|| error.clone());
                errors.insert((*name).into(), error.into());
            }
        }
    }
    let ok = !reply.is_empty();
    if !errors.is_empty() {
        reply.insert("errors".into(), errors.into());
    }
    RunOutcome {
        ok,
        stdout: serde_json::Value::Object(reply).to_string(),
        stderr: first_error.unwrap_or_default(),
        exit_code: i32::from(!ok),
        via: "",
        not_sent: false,
    }
}

/// A command asked for one car, the VIN changed before it ran.
const COMMAND_VIN_CHANGED: &str =
    "the car's VIN changed since this command was sent: not sent, send it again";

/// A connection or login finished for a car no longer configured.
#[cfg(feature = "runtime")]
const VIN_CHANGED: &str = "the car's VIN changed meanwhile: connect again";

/// The Fleet API's tokens: the access token in memory only, the refresh
/// token in the vault (single use: each refresh replaces it).
#[cfg(feature = "runtime")]
pub(crate) struct FleetTokens {
    pub(crate) access: Option<crate::fleet::Access>,
    pub(crate) refresh: secret::StoredSecret,
}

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
    /// Home Assistant's access token (`ha.rs`).
    #[cfg(feature = "runtime")]
    home_assistant_token: tokio::sync::Mutex<secret::StoredSecret>,
    /// Held through connecting Home Assistant and forgetting it: the later
    /// choice wins, rather than a connection that finishes after a forget.
    #[cfg(feature = "runtime")]
    home_assistant_change: tokio::sync::Mutex<()>,
    /// The Fleet API login under way, between its page and its redirect,
    /// and when it began: it holds the client secret, so it expires
    /// (`FLEET_LOGIN_EXPIRY`) even if the page's cancel is lost.
    #[cfg(feature = "runtime")]
    fleet_login: Arc<Mutex<Option<(crate::clock::BootInstant, crate::fleet::Login)>>>,
    /// The Fleet API's tokens in memory. Held through a refresh, a login
    /// and a logout: refresh tokens are single use, so two refreshing at
    /// once would lose the login, and a refresh must not bring back a login
    /// forgotten or replaced meanwhile.
    #[cfg(feature = "runtime")]
    pub(crate) fleet_tokens: Arc<tokio::sync::Mutex<FleetTokens>>,
    /// Work that runs to its end even if what asked for it is dropped (a
    /// command cut short, the app quitting): a token refresh and its save.
    /// Quitting waits for it (`runtime.rs`).
    #[cfg(feature = "runtime")]
    pub(crate) unstoppable: tokio_util::task::TaskTracker,
    /// Where Tesla's servers are: Tesla's own, or a test's fake.
    #[cfg(feature = "runtime")]
    pub(crate) fleet_endpoints: Mutex<crate::fleet::Endpoints>,
    /// Cancelled as the app quits (`cancel_session`): a Settings task's
    /// network wait ends at once (`until_quit`), before it wrote anything.
    #[cfg(feature = "runtime")]
    quitting: tokio_util::sync::CancellationToken,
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
    /// The vault's last refused prompt: the key's and the tokens'.
    prompt_pause: Arc<PromptPause>,
}

/// Dismissing the unlock prompt brings the app back to the front, which must
/// not bring the prompt back too.
pub(crate) const KEY_PROMPT_PAUSE: Duration = Duration::from_secs(10);

/// When the vault last refused a read or save that may prompt (the unlock
/// prompt dismissed), and why. One for the key and the tokens, which share
/// one locked collection: none prompts again for `KEY_PROMPT_PAUSE`, the
/// phone's suspend counted.
#[derive(Default)]
pub(crate) struct PromptPause(
    Mutex<Option<(crate::clock::BootInstant, String)>>,
    /// Prompts on screen now (`showing`): they pause the others too, as
    /// one dismissed brings the app to the front before its read answers.
    std::sync::atomic::AtomicUsize,
);

/// A vault call that may show the prompt, under way (`PromptPause::showing`).
pub(crate) struct PromptShown<'a>(&'a PromptPause);

impl Drop for PromptShown<'_> {
    fn drop(&mut self) {
        self.0 .1.fetch_sub(1, Ordering::SeqCst);
    }
}

impl PromptPause {
    /// A vault call that may show the prompt begins; it ends with the
    /// guard.
    pub(crate) fn showing(&self) -> PromptShown<'_> {
        self.1.fetch_add(1, Ordering::SeqCst);
        PromptShown(self)
    }

    /// The vault refused, for `why`: the pause starts.
    pub(crate) fn refused(&self, why: &str) {
        *lock(&self.0) = Some((crate::clock::BootInstant::now(), why.to_string()));
    }

    /// The vault answered: no pause.
    pub(crate) fn clear(&self) {
        *lock(&self.0) = None;
    }

    /// Why the vault refused last, while that pauses prompts, or that a
    /// prompt is on screen.
    pub(crate) fn paused(&self) -> Option<String> {
        if self.1.load(Ordering::SeqCst) > 0 {
            return Some("the unlock prompt is open".into());
        }
        lock(&self.0)
            .as_ref()
            .filter(|(at, _)| at.elapsed() < KEY_PROMPT_PAUSE)
            .map(|(_, why)| why.clone())
    }
}

/// A command no way could send: Bluetooth's not up, and the way out of range
/// having none to give.
pub(crate) const UNREACHED: &str = "not sent: the car could not be reached";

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
        let key = Self::open_key(vault.as_ref(), &state_dir.join("private_key.pem"), true);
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
        let prompt_pause = Arc::new(PromptPause::default());
        if let KeyState::Unavailable(why) = &key {
            prompt_pause.refused(why);
        }
        #[cfg(feature = "runtime")]
        let (home_assistant_token, fleet_refresh) = (
            secret::StoredSecret::new(
                vault.secret(crate::vault::HOME_ASSISTANT_TOKEN),
                "Home Assistant token",
                Arc::clone(&prompt_pause),
            ),
            secret::StoredSecret::new(
                vault.secret(crate::vault::FLEET_REFRESH_TOKEN),
                "Tesla login",
                Arc::clone(&prompt_pause),
            ),
        );
        Ok(Core {
            cfg: Mutex::new(cfg),
            vault,
            #[cfg(feature = "runtime")]
            home_assistant_token: tokio::sync::Mutex::new(home_assistant_token),
            #[cfg(feature = "runtime")]
            home_assistant_change: tokio::sync::Mutex::new(()),
            #[cfg(feature = "runtime")]
            fleet_login: Arc::new(Mutex::new(None)),
            #[cfg(feature = "runtime")]
            fleet_tokens: Arc::new(tokio::sync::Mutex::new(FleetTokens {
                access: None,
                refresh: fleet_refresh,
            })),
            #[cfg(feature = "runtime")]
            unstoppable: tokio_util::task::TaskTracker::new(),
            // In tests, nowhere (a port that refuses): a test that does not
            // point it at its fake Tesla never reaches the real one.
            #[cfg(all(feature = "runtime", not(test)))]
            fleet_endpoints: Mutex::new(crate::fleet::Endpoints::default()),
            #[cfg(all(feature = "runtime", test))]
            fleet_endpoints: Mutex::new(crate::fleet::Endpoints::at("http://127.0.0.1:1")),
            #[cfg(feature = "runtime")]
            quitting: tokio_util::sync::CancellationToken::new(),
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
            prompt_pause,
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
    /// At startup, with the user in the app, the read may show the system
    /// unlock prompt (once per boot: `interactive`).
    fn open_key(vault: &dyn KeyVault, legacy: &Path, interactive: bool) -> KeyState {
        let stored = vault.load(interactive);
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
                // A file not read is most likely one a migration was erasing
                // (`scrub_legacy`): the key is in the vault, locked. Said
                // unusable, Replace Key would be offered, which unpairs.
                crate::keys::load_file(legacy).map_or_else(
                    |unread| {
                        crate::keylog::log("core", &format!("legacy key file not read: {unread}"));
                        KeyState::Unavailable(error)
                    },
                    KeyState::Ready,
                )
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
        let shown = interactive.then(|| self.prompt_pause.showing());
        let loaded = Self::key_state(rt::blocking(|| self.vault.load(interactive)));
        drop(shown);
        if interactive {
            match &loaded {
                KeyState::Unavailable(why) => self.prompt_pause.refused(why),
                _ => self.prompt_pause.clear(),
            }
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
        self.key_locked() && self.prompt_pause.paused().is_none()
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
        self.prompt_pause.clear();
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
    /// `by_user`: for what the user asked for (a command), which may show
    /// the unlock prompt; else (the dashboard's own status reads) only
    /// outside the pause after one dismissed (`PromptPause`).
    fn ensure_ready(
        &self,
        vin: Option<Vin>,
        by_user: bool,
    ) -> Result<(Vin, PrivateKey), HelperError> {
        let vin = vin.ok_or_else(|| {
            HelperError::NotConfigured("VIN is not set; call SetConfig first".to_string())
        })?;
        let interactive = by_user || self.prompt_pause.paused().is_none();
        Ok((vin, self.private_key(interactive)?))
    }

    /// VIN, key and timeouts for one operation (snapshot isolation: a
    /// concurrent config change applies to the next operation).
    async fn snapshot(&self, by_user: bool) -> Result<(Vin, PrivateKey, Timeouts), HelperError> {
        let _gate = self.phone_key_gate.lock().await;
        self.snapshot_ungated(by_user)
    }

    /// The phone-key gate, held as a phone-key start holds it: for tests.
    #[cfg(test)]
    pub(crate) async fn hold_phone_key_gate(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.phone_key_gate.lock().await
    }

    /// [`Self::snapshot`] without the phone-key gate: for a caller holding
    /// it, or one apart from the phone key (a command through Tesla).
    fn snapshot_ungated(&self, by_user: bool) -> Result<(Vin, PrivateKey, Timeouts), HelperError> {
        let (vin, connect, command) = {
            let cfg = lock(&self.cfg);
            (cfg.vin, cfg.connect_timeout_sec, cfg.command_timeout_sec)
        };
        let (vin, key) = self.ensure_ready(vin, by_user)?;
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

    /// `update_config` for a change whose error is said as it is.
    fn save_config(
        &self,
        change: impl FnOnce(&mut Config) -> Result<(), String>,
    ) -> Result<(), String> {
        self.update_config(change, |error| error.to_string())
            .map(drop)
    }

    /// Executes a known command: through the protocol library, over
    /// Bluetooth, or through Home Assistant or Tesla's Fleet API when the
    /// car is out of range and one is set up.
    #[cfg(test)]
    pub(crate) async fn run(&self, cmd: &str, args: &[String]) -> Result<RunOutcome, HelperError> {
        self.run_for(self.vin(), cmd, args).await
    }

    /// [`Self::run`] for the car `expected`, the one configured when the
    /// command was asked for: refused once the VIN changed (it may have
    /// waited in a queue), and never signed for another car than the one
    /// whose state was checked.
    #[cfg(test)]
    pub(crate) async fn run_for(
        &self,
        expected: Option<Vin>,
        cmd: &str,
        args: &[String],
    ) -> Result<RunOutcome, HelperError> {
        let cmd: Command = cmd
            .parse()
            .map_err(|_| HelperError::UnknownCommand(cmd.to_string()))?;
        #[cfg(feature = "runtime")]
        return self.run_command_for(expected, cmd, args, None).await;
        #[cfg(not(feature = "runtime"))]
        self.run_command_for(expected, cmd, args).await
    }

    /// The dashboard's status (`ExecutorRequest::Status`): its four parts
    /// (`STATUS_PARTS`) read in one command, the way commands go now:
    /// through Tesla one `vehicle_data`, through Home Assistant every
    /// entity at once, over Bluetooth one read after another. The reply is
    /// one JSON object, by part, with the parts not read under `errors`;
    /// done when any part was read, else failed with the first error.
    /// `cut`: cancelled when an action takes the reading's place (`Slot`).
    /// `route`: the way it goes, if decided already (the internet worker
    /// did); `None`, decided now.
    #[cfg(feature = "runtime")]
    pub(crate) async fn read_status(
        &self,
        expected: Option<Vin>,
        cut: &tokio_util::sync::CancellationToken,
        route: Option<Route>,
    ) -> RunOutcome {
        use crate::reply::Read;
        if self.vin() != expected {
            return RunOutcome::failed(COMMAND_VIN_CHANGED.into());
        }
        let parts: Vec<Read> = STATUS_PARTS.iter().map(|(part, _)| *part).collect();
        let route = route.unwrap_or_else(|| self.route(Command::BodyControllerState, &[]));
        let read: Result<Vec<Result<String, String>>, String> = match route {
            Route::HomeAssistant => self.home_assistant_status(&parts).await,
            Route::Fleet => self.fleet_status(expected).await.map(|data| {
                parts
                    .iter()
                    .map(|&part| crate::fleet::status(&data, part).map_err(|e| e.to_string()))
                    .collect()
            }),
            Route::Bluetooth => Ok(self.bluetooth_status(expected, &parts, cut).await),
        };
        let outcome = match read {
            Ok(read) => status_outcome(&read),
            Err(error) => RunOutcome::failed(error),
        };
        RunOutcome {
            via: route.via(),
            ..outcome
        }
    }

    /// The status parts read over Bluetooth, one after another, each up to
    /// the command time limit; they stop early rather than wait for nothing:
    /// - an action asked for meanwhile (`cut`) ends the reading: it runs
    ///   next, at once;
    /// - no link to the car after a part failed (the car away, the phone
    ///   key off) ends it: the next would try to connect again;
    /// - an infotainment part failed (asleep): the others are the same
    ///   domain, and say the same. The body controller's answer still
    ///   counts (it answers while the infotainment sleeps).
    ///
    /// A read not sent (`RunOutcome::not_sent`, the edge of range) is not
    /// tried the way out of range, as a command is: through Tesla it would
    /// be a billed read, not worth a status.
    #[cfg(feature = "runtime")]
    async fn bluetooth_status(
        &self,
        expected: Option<Vin>,
        parts: &[crate::reply::Read],
        cut: &tokio_util::sync::CancellationToken,
    ) -> Vec<Result<String, String>> {
        let mut read: Vec<Result<String, String>> = Vec::new();
        for &part in parts {
            if cut.is_cancelled() {
                read.resize(parts.len(), Err(STATUS_CUT.into()));
                break;
            }
            if let Some(Err(asleep)) = read
                .last()
                .filter(|_| part != crate::reply::Read::Body && read.len() > 1)
            {
                // The infotainment part before failed: so does this one.
                let asleep = Err(asleep.clone());
                read.push(asleep);
                continue;
            }
            let (cmd, args) = status_command(part);
            let ran = match crate::protocol_commands::parse(cmd, &args) {
                Ok(operation) => self
                    .run_over_bluetooth(expected, cmd, operation, &args, false)
                    .await
                    .map_err(|e| e.to_string()),
                Err(error) => Err(error),
            };
            match ran {
                Ok(outcome) if outcome.ok => read.push(Ok(outcome.stdout)),
                Ok(outcome) if self.phone_key_linked() => read.push(Err(outcome.stderr)),
                // No link left: the car away, or the phone key off.
                Ok(outcome) => {
                    read.resize(parts.len(), Err(outcome.stderr));
                    break;
                }
                Err(error) => {
                    read.resize(parts.len(), Err(error));
                    break;
                }
            }
        }
        // The car's name, not known yet, once every part was read (the
        // infotainment awake): with the status, which gives an action its
        // place, not as a command of its own, which held it.
        if read.iter().all(Result::is_ok) && self.vehicle_name().is_empty() && !cut.is_cancelled() {
            let cmd = Command::VehicleName;
            if let Ok(operation) = crate::protocol_commands::parse(cmd, &[]) {
                // Remembered by `after_command`; a failure leaves it unknown.
                let _ = self
                    .run_over_bluetooth(expected, cmd, operation, &[], false)
                    .await;
            }
        }
        read
    }

    /// [`Self::run_for`] for a command parsed already (`submit` does, once),
    /// on the Bluetooth queue. `route`: a way decided already (Bluetooth,
    /// for one Tesla handed back: `run_remote_for`); `None` decides it here.
    pub(crate) async fn run_command_for(
        &self,
        expected: Option<Vin>,
        cmd: Command,
        args: &[String],
        #[cfg(feature = "runtime")] route: Option<Route>,
    ) -> Result<RunOutcome, HelperError> {
        if self.vin() != expected {
            return Ok(RunOutcome::failed(COMMAND_VIN_CHANGED.into()));
        }
        let operation = parse_command(cmd, args)?;
        #[cfg(feature = "runtime")]
        {
            let route = route.unwrap_or_else(|| self.route(cmd, args));
            let handed_back = route != Route::Bluetooth;
            let operation = if handed_back {
                match self
                    .run_away(route, expected, cmd, args, operation, true)
                    .await
                {
                    Ok(outcome) => return Ok(outcome),
                    Err(operation) => {
                        crate::keylog::log(
                            "core",
                            &format!(
                                "command {cmd}: the phone key reaches the car, over Bluetooth"
                            ),
                        );
                        operation
                    }
                }
            } else {
                operation
            };
            let outcome = self
                .run_over_bluetooth(expected, cmd, operation, args, true)
                .await?;
            // Back from Tesla already: not sent there again
            // (`runtime.rs` `run_command` sends one not sent over
            // Bluetooth the way out of range, on its own worker).
            Ok(RunOutcome {
                not_sent: outcome.not_sent && !handed_back,
                ..outcome
            })
        }
        #[cfg(not(feature = "runtime"))]
        self.run_over_bluetooth(expected, cmd, operation, args, true)
            .await
    }

    /// Runs `cmd` the way out of range that can do it, the phone key's
    /// reach aside: one Bluetooth did not send (`RunOutcome::not_sent`).
    /// Tesla's answer stands, asleep included: Bluetooth failed already.
    #[cfg(feature = "runtime")]
    pub(crate) async fn run_away_for(
        &self,
        expected: Option<Vin>,
        cmd: Command,
        args: &[String],
    ) -> Result<RunOutcome, HelperError> {
        if self.vin() != expected {
            return Ok(RunOutcome::failed(COMMAND_VIN_CHANGED.into()));
        }
        let Some(route) = self.way_away(cmd, args) else {
            return Ok(RunOutcome::failed(
                "not sent over Bluetooth, and no other way can do it".into(),
            ));
        };
        let operation = parse_command(cmd, args)?;
        Ok(self
            .run_away(route, expected, cmd, args, operation, false)
            .await
            .unwrap_or_else(|_| RunOutcome::failed(UNREACHED.into())))
    }

    /// Runs `cmd` the way out of range `route` the internet worker found
    /// for it, on that worker. `None`: Tesla handed it back (the phone key
    /// connected meanwhile, or hears the car Tesla finds asleep), not run:
    /// for the Bluetooth queue, where a settings save waits for it rather
    /// than cut it.
    #[cfg(feature = "runtime")]
    pub(crate) async fn run_remote_for(
        &self,
        expected: Option<Vin>,
        cmd: Command,
        args: &[String],
        route: Route,
    ) -> Result<Option<RunOutcome>, HelperError> {
        if self.vin() != expected {
            return Ok(Some(RunOutcome::failed(COMMAND_VIN_CHANGED.into())));
        }
        let operation = parse_command(cmd, args)?;
        Ok(self
            .run_away(route, expected, cmd, args, operation, true)
            .await
            .ok())
    }

    /// Quitting begun, the sessions not yet stopped: for tests.
    #[cfg(all(feature = "runtime", test))]
    pub(crate) fn begin_quitting(&self) {
        self.quitting.cancel();
    }

    /// Whether the app is quitting (`cancel_session`).
    #[cfg(feature = "runtime")]
    pub(crate) fn is_quitting(&self) -> bool {
        self.quitting.is_cancelled()
    }

    /// Runs `cmd` the way out of range `route` (Home Assistant or Tesla),
    /// said and logged as such. `Err`: Tesla handed it back (the car asleep
    /// or offline, and the phone key hears it), for Bluetooth; not with
    /// `hand_back` false (Bluetooth failed already: Tesla's answer stands).
    #[cfg(feature = "runtime")]
    async fn run_away(
        &self,
        route: Route,
        expected: Option<Vin>,
        cmd: Command,
        args: &[String],
        operation: crate::tesla_ble::Operation,
        hand_back: bool,
    ) -> Result<RunOutcome, crate::tesla_ble::Operation> {
        if route == Route::HomeAssistant {
            let outcome = RunOutcome {
                via: route.via(),
                ..self.run_through_home_assistant(cmd, args).await
            };
            log_outcome(cmd, " through Home Assistant", &outcome);
            return Ok(outcome);
        }
        let read = crate::reply::read_plan(cmd, args);
        let domain = crate::protocol_commands::domain(cmd);
        let outcome = self
            .run_through_fleet(expected, Some(cmd), domain, read, operation, hand_back)
            .await?;
        let outcome = RunOutcome {
            via: route.via(),
            ..outcome
        };
        if let Some(vin) = expected {
            self.after_command(vin, cmd, args, &outcome);
        }
        log_outcome(cmd, " through Tesla's servers", &outcome);
        Ok(outcome)
    }

    /// What a command that succeeded changes here, whichever way it went:
    /// the car's name, a removed key's.
    fn after_command(&self, vin: Vin, cmd: Command, args: &[String], outcome: &RunOutcome) {
        if !outcome.ok {
            return;
        }
        match cmd {
            Command::VehicleName => self.remember_vehicle_name(vin.as_str(), &outcome.stdout),
            Command::SetVehicleName => self.remember_vehicle_name(vin.as_str(), &args[0]),
            // Its name has nothing left to name.
            // (Named by its point: a key given as a file or PEM is read for
            // it.)
            Command::RemoveKey => {
                let forgotten = rt::blocking(|| crate::protocol_commands::public_key(&args[0]))
                    .and_then(|point| self.set_key_name(&crate::keys::hex(&point), ""));
                if let Err(error) = forgotten {
                    crate::keylog::log("core", &format!("key name not forgotten: {error}"));
                }
            }
            _ => (),
        }
    }

    /// Runs `cmd` through the phone key's own link: the protocol library,
    /// over Bluetooth. `by_user`: as `ensure_ready`'s.
    async fn run_over_bluetooth(
        &self,
        expected: Option<Vin>,
        cmd: Command,
        operation: crate::tesla_ble::Operation,
        args: &[String],
        by_user: bool,
    ) -> Result<RunOutcome, HelperError> {
        let (vin, key, timeouts) = self.snapshot(by_user).await?;
        if Some(vin) != expected {
            return Ok(RunOutcome::failed(COMMAND_VIN_CHANGED.into()));
        }
        // The command and its argument count only: arguments can be a PIN,
        // a place, a key or the car's name, and this log is kept in
        // Documents (`log_outcome`'s rule).
        eprintln!("Core: run({cmd}, {} args)", args.len());
        let result = self
            .library()?
            .run(cmd, operation, vin, &key, timeouts)
            .await
            .map_err(|e| HelperError::SessionUnavailable(format!("{cmd}: {e}")));
        if let Ok(outcome) = &result {
            self.after_command(vin, cmd, args, outcome);
        }
        match &result {
            Ok(outcome) => log_outcome(cmd, "", outcome),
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
                return Err(OperationError::KeyUnusable(error.clone()));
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
        let stored = key.to_pem().and_then(|pem| {
            let _shown = self.prompt_pause.showing();
            self.vault.store(pem.as_bytes())
        });
        if let Err(error) = stored {
            // The vault may have dropped the old key before failing: read
            // back without a prompt (the store's was just dismissed, maybe),
            // and none shown again for the pause.
            self.prompt_pause.refused(&error);
            *lock(&self.key) = Self::open_key(self.vault.as_ref(), &self.private_key_path(), false);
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
        let (vin, key, timeouts) = self.snapshot_ungated(true)?;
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
        #[cfg(feature = "runtime")]
        self.quitting.cancel();
        self.set_phone_key_enabled(false);
        if let Some(session) = &self.session {
            session.cancel();
        }
    }

    /// Awaits `wait`, unless the app quits first: then it is dropped (a
    /// network wait with nothing written yet) and this says so. Not for a
    /// write, nor a token refresh (Tesla spends the old token).
    #[cfg(feature = "runtime")]
    pub(crate) async fn until_quit<Wait: std::future::Future>(
        &self,
        wait: Wait,
    ) -> Result<Wait::Output, String> {
        tokio::select! {
            biased;
            () = self.quitting.cancelled() => Err("cancelled: the app is quitting".into()),
            done = wait => Ok(done),
        }
    }

    pub(crate) async fn reap_session(&self) {
        if let Some(session) = &self.session {
            session.invalidate().await;
            #[cfg(feature = "runtime")]
            session.close_internet().await;
        }
    }

    fn schedule_phone_key_retry(&self) {
        *lock(&self.phone_key_retry_at) = Some(Instant::now() + PHONE_KEY_RETRY);
    }

    /// Called when the device resumes from system suspend. Without a link
    /// to the car, the `org.bluez` connection may be stale after the
    /// freezer: the session is retired, and the caller starts presence on a
    /// fresh one ([`Self::start_phone_key`]). A phone-key link that is up
    /// is kept: the link itself can wake the phone (field tests), and one
    /// lost meanwhile is found by presence's status poll, due by then.
    pub(crate) async fn handle_resume(&self) {
        let _gate = self.phone_key_gate.lock().await;
        if self
            .session
            .as_ref()
            .is_some_and(ProtocolClient::is_connected)
        {
            crate::keylog::log(
                "core",
                "resume from suspend - phone key linked, session kept",
            );
            return;
        }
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
                    // Home Assistant's entities were the old car's: none
                    // until it is connected again for this one.
                    if let Some(ha) = cfg.remote.home_assistant.as_mut() {
                        ha.found.entities.clear();
                    }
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
        // Presence runs with the old VIN/timeouts: retire it. The runtime
        // starts it again, once (`FollowUp::RestartPhoneKey`).
        self.stop_phone_key_locked().await;
        if let Some(session) = &self.session {
            session.invalidate().await;
        }
        drop(gate);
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
    #[cfg(test)]
    pub(crate) async fn share_destination(
        &self,
        text: &str,
    ) -> Result<(bool, String, String), HelperError> {
        let shared = self
            .share_destination_for(self.vin(), text, Way::Decide, None)
            .await?
            .expect("decided here: never handed back");
        Ok((shared.ok, shared.stdout, shared.stderr))
    }

    /// [`Self::share_destination`] for the car `expected`, configured when
    /// it was asked for: refused once the VIN changed (it may have waited in
    /// a queue), as commands are (`run_for`). `way` and `route` as a
    /// command's (`runtime::run_command`): through Tesla, the only way a
    /// destination goes out of range, or over Bluetooth. `not_sent`: not
    /// sent over Bluetooth, and Tesla not tried yet (`Way::Away` may).
    /// `None`: Tesla handed it back on the internet worker (`route`
    /// Tesla), not sent, for the Bluetooth queue.
    pub(crate) async fn share_destination_for(
        &self,
        expected: Option<Vin>,
        text: &str,
        way: Way,
        route: Option<Route>,
    ) -> Result<Option<RunOutcome>, HelperError> {
        if self.vin() != expected {
            return Ok(Some(RunOutcome::failed(COMMAND_VIN_CHANGED.into())));
        }
        let dest =
            parse_shared_text(text).map_err(|e| HelperError::InvalidArgument(e.to_string()))?;
        let operation = match dest {
            Destination::LatLon { lat, lon } => Operation::NavigateGps {
                latitude: lat,
                longitude: lon,
            },
            Destination::Address(address) => Operation::NavigateAddress(address),
        };
        // Away from the car, through Tesla when logged in (Home Assistant's
        // integration cannot send a destination). Found for Tesla on the
        // internet worker (`route`), one Tesla hands back goes to the
        // Bluetooth queue.
        let found_remote = route.is_some_and(|route| route != Route::Bluetooth);
        #[cfg(feature = "runtime")]
        let through_tesla = match (way, route) {
            (Way::Away, _) => true,
            _ if found_remote => true,
            (Way::Bluetooth, _) | (_, Some(_)) => false,
            (Way::Decide, None) => self.destination_goes_remote(),
        };
        // No way but Bluetooth without the runtime.
        #[cfg(not(feature = "runtime"))]
        let through_tesla = {
            let _ = found_remote;
            false
        };
        #[cfg(feature = "runtime")]
        let operation = if through_tesla {
            match self
                .run_through_fleet(
                    expected,
                    None,
                    Domain::Infotainment,
                    None,
                    operation,
                    way != Way::Away,
                )
                .await
            {
                Ok(outcome) => {
                    log_destination(" through Tesla's servers", &outcome);
                    return Ok(Some(outcome));
                }
                // The phone key connected meanwhile, or hears the car
                // Tesla finds asleep: on the internet worker, for the
                // Bluetooth queue.
                Err(_) if found_remote => return Ok(None),
                Err(operation) => operation,
            }
        } else {
            operation
        };
        let (vin, key, timeouts) = self.snapshot(true).await?;
        if Some(vin) != expected {
            return Ok(Some(RunOutcome::failed(COMMAND_VIN_CHANGED.into())));
        }
        let session = self.session.as_ref().ok_or_else(|| {
            HelperError::SessionUnavailable("persistent BLE session is unavailable".to_string())
        })?;
        eprintln!("Core: share_destination()");
        let outcome = session
            .execute_in(Domain::Infotainment, operation, vin, &key, timeouts)
            .await
            .map_err(|e| HelperError::SessionUnavailable(format!("navigation share failed: {e}")));
        match &outcome {
            Ok(outcome) => log_destination(" over Bluetooth", outcome),
            Err(error) => crate::keylog::log("core", &format!("destination not sent: {error}")),
        }
        // Back from Tesla already: not sent there again.
        outcome.map(|o| {
            Some(RunOutcome {
                not_sent: o.not_sent && !through_tesla && way == Way::Decide,
                ..o
            })
        })
    }

    /// The configured VIN, without any filesystem access.
    pub(crate) fn vin(&self) -> Option<Vin> {
        lock(&self.cfg).vin
    }

    #[cfg(test)]
    pub(crate) fn get_config(&self) -> GetConfigReply {
        let cfg = self.config();
        let (has_key, pem) = self.public_key_pem();
        (
            cfg.vin,
            cfg.model,
            cfg.key_name,
            cfg.connect_timeout_sec,
            cfg.command_timeout_sec,
            has_key,
            pem,
        )
    }

    /// The configuration, all of it as of one moment (one lock): what the
    /// UI shows is never half one save, half the next.
    pub(crate) fn config(&self) -> Config {
        lock(&self.cfg).clone()
    }

    /// Whether there is a key, and its public PEM (read from its file, so
    /// outside the configuration's lock). A key needs both halves: the
    /// public file and a stored private key.
    pub(crate) fn public_key_pem(&self) -> (bool, String) {
        let pem =
            rt::blocking(|| std::fs::read_to_string(self.public_key_path())).unwrap_or_default();
        (!pem.trim().is_empty() && self.key_stored(), pem)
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

    /// The names the user gave the car's keys, by public key (hex point).
    #[cfg(test)]
    pub(crate) fn key_names(&self) -> std::collections::BTreeMap<String, String> {
        lock(&self.cfg).key_names.clone()
    }

    /// Names the key `public_key` (its point, hex: never a file, which the
    /// control loop would read, and which may have changed since the key
    /// was added); an empty name forgets it.
    pub(crate) fn set_key_name(&self, public_key: &str, name: &str) -> Result<(), String> {
        // Longer is not a name: the list shows one line. As long as the
        // app's own key's name may be.
        const MAX: usize = crate::ids::MAX_KEY_NAME_LEN;
        let hex = public_key.trim();
        if hex.len() != 130 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("a key is named by its point, in hex".into());
        }
        let point = crate::keys::hex(&crate::protocol_commands::public_key(hex)?);
        let name = crate::config::one_line(name, MAX)
            .ok_or_else(|| format!("a key name is one line of up to {MAX} characters"))?;
        self.save_config(|cfg| {
            if name.is_empty() {
                cfg.key_names.remove(&point);
            } else {
                cfg.key_names.insert(point, name.to_string());
            }
            Ok(())
        })
    }

    /// Caches the car's own name in the config. Best effort: an unchanged
    /// or invalid name, or a failed save, keeps the previous one.
    /// `vin`: the car the name was read from. The VIN may have changed
    /// since (reads through Tesla run beside Settings): then it is not this
    /// car's name, and is not kept.
    pub(crate) fn remember_vehicle_name(&self, vin: &str, name: &str) {
        let Ok(name) = crate::config::validate_vehicle_name(name) else {
            return;
        };
        let saved = self.update_config(
            |cfg| {
                if cfg.vin.as_ref().map(Vin::as_str) != Some(vin) {
                    return Err(std::io::Error::other(
                        "the VIN changed since the name was read",
                    ));
                }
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

    #[cfg(all(test, feature = "runtime"))]
    pub(crate) fn changelog_pending(&self) -> bool {
        crate::changelog::any_unseen(&lock(&self.cfg).seen_version)
    }

    /// This version's changes were shown.
    #[cfg(feature = "runtime")]
    pub(crate) fn mark_changelog_seen(&self) -> Result<(), String> {
        self.save_config(|cfg| {
            env!("CARGO_PKG_VERSION").clone_into(&mut cfg.seen_version);
            Ok(())
        })
    }

    #[cfg(feature = "runtime")]
    pub(crate) fn vehicle_name(&self) -> String {
        lock(&self.cfg).vehicle_name.clone()
    }

    #[cfg(all(test, feature = "runtime"))]
    pub(crate) fn notification_settings(&self) -> (bool, Vec<CoverAction>) {
        let cfg = lock(&self.cfg);
        (cfg.notification_enabled, cfg.notification_actions.clone())
    }
}

/// Logs how command `cmd` went (`via`: which way, after "ok"/"failed").
/// Outcomes reach the UI only as transient text; they are kept in the
/// phone-key log too. Never with arguments (PINs, coordinates, keys).
fn log_outcome(cmd: Command, via: &str, outcome: &RunOutcome) {
    let line = if outcome.ok {
        format!("command {cmd} ok{via}")
    } else {
        format!(
            "command {cmd} failed{via} exit={}: {}",
            outcome.exit_code,
            outcome.stderr.trim()
        )
    };
    crate::keylog::log("core", &line);
}

/// A shared destination's outcome, `via` how it went; never the
/// destination itself (a place).
fn log_destination(via: &str, outcome: &RunOutcome) {
    let line = if outcome.ok {
        format!("destination sent{via}")
    } else {
        format!("destination not sent{via}: {}", outcome.stderr.trim())
    };
    crate::keylog::log("core", &line);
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

// Only the runtime goes out of Bluetooth range: without it, these name
// Bluetooth alone.
/// Which way a command goes (`Core::route`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(feature = "runtime"),
    expect(dead_code, reason = "only the runtime goes out of range")
)]
pub(crate) enum Route {
    /// The phone key's own link.
    Bluetooth,
    HomeAssistant,
    /// Tesla's Fleet API.
    Fleet,
}

impl Route {
    /// As the UI names it (`RunOutcome::via`): "" for Bluetooth.
    pub(crate) fn via(self) -> &'static str {
        match self {
            Route::Bluetooth => "",
            Route::HomeAssistant => "home_assistant",
            Route::Fleet => "fleet_api",
        }
    }
}

/// Which way a command or shared destination goes (`ExecutorRequest`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(
    not(feature = "runtime"),
    expect(dead_code, reason = "only the runtime goes out of range")
)]
pub(crate) enum Way {
    /// Decided at its turn (`Core::route`).
    #[default]
    Decide,
    /// Not sent over Bluetooth (the edge of range): the way out of range,
    /// on its worker (`Dispatched::Away`).
    Away,
    /// Handed back by Tesla (the phone key reaches the car): over
    /// Bluetooth, on its queue (`Dispatched::Back`).
    Bluetooth,
}

#[cfg(feature = "runtime")]
mod bound;
#[cfg(feature = "runtime")]
mod remote;
#[cfg(feature = "runtime")]
mod secret;
#[cfg(all(feature = "runtime", test))]
pub(crate) use remote::HomeAssistantConnected;
#[cfg(feature = "runtime")]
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
    /// Only a VIN or timeout change retires the phone key's session: a
    /// cosmetic or identical Settings save keeps it (same generation).
    /// (Every save stopped presence and tore down the link and the Go
    /// session: in the car, saving the cover's buttons dropped the phone
    /// key.)
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn cosmetic_settings_save_keeps_the_live_phone_key_session() {
        let dir = tempfile::tempdir().unwrap();
        let vin = "5YJ3E1EA0PF300001";
        let core =
            crate::core::testing::fake_core(dir.path(), vin, crate::config::VinState::Paired);
        crate::rt::test_block_on(core.start_phone_key()).unwrap();
        assert!(core.phone_key_enabled());
        let generation = core.session_generation();

        crate::rt::test_block_on(core.set_config_with_cover_actions(
            vin,
            "model3",
            "harbour-electric-eel",
            20,
            5,
            Some((
                Some(crate::cover_action::CoverAction::Lock),
                Some(crate::cover_action::CoverAction::Unlock),
            )),
        ))
        .unwrap();

        assert_eq!(
            core.session_generation(),
            generation,
            "a cover/model-only save must not tear down the phone-key session"
        );
        crate::rt::test_block_on(core.stop_phone_key());
    }

    /// An argument the typed parser refuses is said as an invalid argument
    /// (`HelperError::InvalidArgument`), as every other argument check.
    /// (It was said as the Bluetooth session failing, though nothing
    /// touched it.)
    #[test]
    fn typed_argument_errors_are_reported_as_invalid_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let core = crate::core::testing::fake_core(
            dir.path(),
            "5YJ3E1EA0PF300003",
            crate::config::VinState::Unpaired,
        );
        let result = crate::rt::test_block_on(
            core.run("seat-heater", &["bogus-seat".into(), "high".into()]),
        );
        assert!(
            matches!(result, Err(crate::error::HelperError::InvalidArgument(_))),
            "bad enum argument misreported as {result:?}"
        );
    }

    /// What the argument check accepts, the typed parser runs: "21 C" is
    /// 21 °C. (The two parsers trimmed differently, and a value checked
    /// fine failed afterwards.)
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn temperature_accepted_by_validator_is_accepted_by_typed_parser() {
        let dir = tempfile::tempdir().unwrap();
        let core = crate::core::testing::fake_core(
            dir.path(),
            "5YJ3E1EA0PF300004",
            crate::config::VinState::Unpaired,
        );
        let result = crate::rt::test_block_on(core.run("climate-set-temp", &["21 C".into()]));
        assert!(
            result.as_ref().is_ok_and(|outcome| outcome.ok),
            "validated temperature was rejected later: {result:?}"
        );
    }

    /// A status reading over Bluetooth stops early rather than wait for
    /// nothing: the car out of reach ends it at the first part; the
    /// infotainment asleep ends its other parts; an action asked for ends it.
    #[cfg(feature = "runtime")]
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn a_bluetooth_status_reading_stops_rather_than_wait_for_nothing() {
        use crate::tesla_ble::fake;
        let count = |vin: &str, op: u32| fake::submitted(vin).iter().filter(|o| **o == op).count();
        let failing = |op: u32| fake::Script {
            statuses: [(op, (fake::TIMED_OUT, "no answer".to_string()))].into(),
            ..fake::Script::default()
        };
        // Out of reach: the first connect fails, no other is tried.
        let away = "5YJ3E1EA0PF200051";
        fake::script(away, failing(fake::CONNECT));
        let dir = tempfile::tempdir().unwrap();
        let core = fake_core(dir.path(), away, VinState::Paired);
        let read = crate::rt::block_on(core.read_status(
            core.vin(),
            &tokio_util::sync::CancellationToken::default(),
            None,
        ));
        assert!(!read.ok);
        assert_eq!(
            count(away, fake::CONNECT),
            1,
            "connected again for each part"
        );
        // The infotainment asleep, next to the car: the body read, one
        // infotainment part tried (the phone key keeps the link).
        let asleep = "5YJ3E1EA0PF200052";
        let planned = |status: u32| fake::Planned {
            status,
            error: if status == 0 {
                String::new()
            } else {
                "no answer".into()
            },
            close: None,
        };
        // The phone key's link and the body's handshake answered; the
        // infotainment's unanswered (Go keeps the link).
        fake::script(
            asleep,
            fake::Script {
                planned: [(
                    fake::CONNECT,
                    [0, 0, fake::TIMED_OUT, fake::TIMED_OUT, fake::TIMED_OUT]
                        .map(planned)
                        .into(),
                )]
                .into(),
                ..fake::Script::default()
            },
        );
        let dir = tempfile::tempdir().unwrap();
        let core = fake_core(dir.path(), asleep, VinState::Paired);
        crate::rt::test_block_on(core.start_phone_key()).unwrap();
        fake::observe_target(asleep, fake::ObservationKind::Advertisement, 0, 7, 0);
        let deadline = Instant::now() + Duration::from_secs(3);
        while !core.phone_key_linked() {
            assert!(Instant::now() < deadline, "the phone key never linked");
            std::thread::sleep(Duration::from_millis(10));
        }
        let connects = count(asleep, fake::CONNECT);
        let read = crate::rt::block_on(core.read_status(
            core.vin(),
            &tokio_util::sync::CancellationToken::default(),
            None,
        ));
        // (The fake answers the body with nothing: not a reply.)
        let reply: serde_json::Value = serde_json::from_str(&read.stdout).unwrap();
        for part in ["closures", "climate", "charge"] {
            assert_eq!(reply["errors"][part], "no answer", "{reply}");
        }
        assert!(core.phone_key_linked());
        let tried = count(asleep, fake::CONNECT) - connects;
        assert_eq!(tried, 2, "each asleep part waited");
        // An action asked for: nothing more is read.
        let cut = tokio_util::sync::CancellationToken::new();
        cut.cancel();
        let before = fake::submitted(asleep).len();
        let read = crate::rt::block_on(core.read_status(core.vin(), &cut, None));
        assert!(!read.ok);
        assert_eq!(fake::submitted(asleep).len(), before);
        crate::rt::test_block_on(core.stop_phone_key());
    }

    /// The status parts as one reply: those read under their names, the
    /// others' errors under `errors`, the first said; done when one was
    /// read (the body controller answers while the infotainment sleeps).
    #[cfg(feature = "runtime")]
    #[test]
    fn the_status_parts_make_one_reply() {
        let read = [
            Ok(r#"{"vehicleLockState":"VEHICLELOCKSTATE_LOCKED"}"#.to_string()),
            Err("infotainment asleep".to_string()),
            Err("infotainment asleep too".to_string()),
            Ok("not json".to_string()),
        ];
        let outcome = super::status_outcome(&read);
        assert!(outcome.ok);
        assert_eq!(outcome.stderr, "infotainment asleep");
        let reply: serde_json::Value = serde_json::from_str(&outcome.stdout).unwrap();
        assert_eq!(reply["body"]["vehicleLockState"], "VEHICLELOCKSTATE_LOCKED");
        assert_eq!(reply["errors"]["closures"], "infotainment asleep");
        assert!(reply["errors"]["charge"].is_string(), "{reply}");
        assert!(reply.get("climate").is_none());
        let none = super::status_outcome(&[
            Err("not nearby".into()),
            Err("not nearby".into()),
            Err("not nearby".into()),
            Err("not nearby".into()),
        ]);
        assert!(!none.ok);
        assert_eq!(none.stderr, "not nearby");
    }

    /// Through Home Assistant, the status reads every entity it uses once,
    /// all at once, and says it went that way.
    #[cfg(feature = "runtime")]
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn the_status_through_home_assistant_reads_each_entity_once() {
        use crate::ha::testing::{fake_home_assistant, TOKEN, VIN};
        let dir = tempfile::tempdir().unwrap();
        let core = crate::core::testing::fake_core(dir.path(), VIN, VinState::Paired);
        let (outcome, received) = crate::rt::test_block_on(async {
            let (base, received) = fake_home_assistant("200 OK").await;
            core.connect_home_assistant(&base, TOKEN).await.unwrap();
            received.lock().unwrap().clear();
            (
                core.read_status(
                    core.vin(),
                    &tokio_util::sync::CancellationToken::default(),
                    None,
                )
                .await,
                received,
            )
        });
        assert_eq!(outcome.via, "home_assistant");
        assert!(outcome.ok, "{}", outcome.stderr);
        let reply: serde_json::Value = serde_json::from_str(&outcome.stdout).unwrap();
        assert!(reply["body"].is_object(), "{reply}");
        let paths: Vec<String> = received
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.path.clone())
            .collect();
        let mut unique = paths.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(paths.len(), unique.len(), "an entity read twice: {paths:?}");
    }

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

    /// A name read for one car is not kept once the VIN is another's: a
    /// read through Tesla may finish after Settings changed it.
    #[cfg(feature = "runtime")]
    #[test]
    fn a_name_read_for_another_car_is_not_kept() {
        let dir = tempfile::tempdir().unwrap();
        let core = fake_core(dir.path(), "5YJ3E1EA0PF100011", VinState::Paired);
        core.remember_vehicle_name("5YJ3E1EA0PF100012", "Other car");
        assert_eq!(core.vehicle_name(), "");
        core.remember_vehicle_name("5YJ3E1EA0PF100011", "Teresa");
        assert_eq!(core.vehicle_name(), "Teresa");
    }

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
    #[cfg(feature = "runtime")]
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
        let error = rt::test_block_on(core.generate_key(false)).unwrap_err();
        // A key never stored is not one to replace.
        assert!(!matches!(
            error,
            crate::error::OperationError::KeyUnusable(_)
        ));
        let error = error.to_string();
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
        // Said as unusable: the one failure the UI offers Replace Key for.
        assert!(matches!(
            rt::test_block_on(core.generate_key(false)),
            Err(crate::error::OperationError::KeyUnusable(_))
        ));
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
