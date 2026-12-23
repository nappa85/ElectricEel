//! In-process control core for harbour-electric-eel (see `docs/architecture.md`).
//! The runtime drives it from its serial BLE executor; config, key files and
//! the in-process protocol library (`protocol_client.rs`) are owned by Rust.
//! The private key is read from the vault once, at startup, and kept in memory.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::commands::Command;
use crate::config::{Config, ConfigVersion, Model, VinState};
use crate::cover_action::CoverAction;
use crate::error::{HelperError, OperationError};
use crate::ids::{KeyName, Vin};
use crate::keys::PrivateKey;
use crate::lifecycle::Start;
use crate::protocol_client::{
    ProtocolClient, RunOutcome, SessionError, SessionEvent, VehicleAddress,
};
use crate::share::{parse_shared_text, Destination, DestinationKind};
use crate::sync::lock;
use crate::tesla_ble::{Domain, Operation};
use crate::vault::KeyVault;

/// `get_config`'s payload: (vin, model, `key_name`, `connect_timeout_sec`,
/// `command_timeout_sec`, `has_key`, `public_key_pem`).
pub(crate) type GetConfigReply = (Option<Vin>, Model, KeyName, i32, i32, bool, String);

/// A pairing between its preparation and its enrollment.
struct Pairing {
    vin: Vin,
    key: PrivateKey,
    connect: i32,
    command: i32,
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
    key: Mutex<KeyState>,
    /// Capacity-1 foreground-command admission gate. Background protocol
    /// responses remain independent of foreground command scheduling.
    ble_sem: Mutex<()>,
    state_dir: PathBuf,
    /// The protocol library client; `None` only when BLE is unavailable.
    session: Option<ProtocolClient>,
    /// Serializes lifecycle/config/key mutations (every writer of `cfg` holds
    /// it, so `cfg` itself is only locked briefly and never across I/O).
    /// Always acquired before cfg.
    phone_key_gate: Mutex<()>,
    /// Whether the `BlueZ` proximity/authentication service is currently started.
    phone_key_started: AtomicBool,
    phone_key_enabled: AtomicBool,
    pub(crate) keepalive_wakeup: Arc<(Mutex<u64>, Condvar)>,
    phone_key_retry_at: Mutex<Option<Instant>>,
    /// When to try again to save a reported vehicle address that could not
    /// be saved yet (gate busy or save failed); `None` while none waits.
    vehicle_address_retry_at: Mutex<Option<Instant>>,
    /// The phone key should run, but the key storage was locked.
    phone_key_awaits_key: AtomicBool,
    /// When a read that may prompt last failed.
    key_prompted_at: Mutex<Option<Instant>>,
}

/// Dismissing the unlock prompt brings the app back to the front, which must
/// not bring the prompt back too.
const KEY_PROMPT_PAUSE: Duration = Duration::from_secs(10);

/// Retry delay for a vehicle address while the lifecycle gate is busy.
const VEHICLE_ADDRESS_BUSY_RETRY: Duration = Duration::from_secs(1);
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
        if dirty {
            if let Err(e) = cfg.save(&config_path) {
                eprintln!("Core: could not persist config migration: {e}");
            }
        }
        if let Some(session) = &session {
            session.set_vehicle_address(cfg.vin, cfg.vehicle_address);
        }
        let prompted = matches!(key, KeyState::Unavailable(_)).then(Instant::now);
        Ok(Core {
            cfg: Mutex::new(cfg),
            vault,
            key: Mutex::new(key),
            ble_sem: Mutex::new(()),
            state_dir,
            session,
            phone_key_gate: Mutex::new(()),
            phone_key_started: AtomicBool::new(false),
            phone_key_enabled: AtomicBool::new(false),
            keepalive_wakeup: Arc::new((Mutex::new(0), Condvar::new())),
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
        let loaded = Self::key_state(self.vault.load(interactive));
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
    fn snapshot(&self) -> Result<(Vin, PrivateKey, i32, i32), HelperError> {
        let _gate = lock(&self.phone_key_gate);
        self.snapshot_locked()
    }

    /// [`Self::snapshot`] for a caller holding the phone-key gate.
    fn snapshot_locked(&self) -> Result<(Vin, PrivateKey, i32, i32), HelperError> {
        let (vin, connect, command) = {
            let cfg = lock(&self.cfg);
            (cfg.vin, cfg.connect_timeout_sec, cfg.command_timeout_sec)
        };
        let (vin, key) = self.ensure_ready(vin)?;
        Ok((vin, key, connect, command))
    }

    fn library(&self) -> Result<&ProtocolClient, HelperError> {
        self.session.as_ref().ok_or_else(|| {
            HelperError::SessionUnavailable("protocol library unavailable".to_string())
        })
    }

    /// Executes a known command through the protocol library.
    pub(crate) fn run(&self, cmd: &str, args: &[String]) -> Result<RunOutcome, HelperError> {
        let cmd: Command = cmd
            .parse()
            .map_err(|_| HelperError::UnknownCommand(cmd.to_string()))?;
        // The single argument parser validates ranges/arity/units and builds
        // the typed operation; a rejection is the caller's argument error.
        let operation = crate::protocol_commands::parse(cmd, args)
            .map_err(|e| HelperError::InvalidArgument(format!("{cmd}: {e}")))?;
        let _permit = self
            .ble_sem
            .try_lock()
            .map_err(|_| HelperError::Busy("another BLE command is in progress".to_string()))?;
        let (vin, key, connect, command) = self.snapshot()?;
        // PINs are always redacted; schedule coordinates are location data
        // and get the same treatment (arg count only, never values).
        if cmd.has_pin() || cmd.has_location() {
            eprintln!("Core: run({cmd}, [{} redacted args])", args.len());
        } else {
            eprintln!("Core: run({cmd}, {args:?})");
        }
        let result = self
            .library()?
            .run(cmd, operation, vin, &key, connect, command)
            .map_err(|e| HelperError::SessionUnavailable(format!("{cmd}: {e}")));
        if let Ok(outcome) = &result {
            if outcome.ok {
                match cmd {
                    Command::VehicleName => self.remember_vehicle_name(&outcome.stdout),
                    Command::SetVehicleName => self.remember_vehicle_name(&args[0]),
                    _ => (),
                }
            }
        }
        // Failures reach the UI only as transient text; keep them in the
        // phone-key log too. Never log arguments (PINs, coordinates).
        match &result {
            Ok(outcome) if !outcome.ok => crate::keylog::log(
                "core",
                &format!(
                    "command {cmd} failed exit={}: {}",
                    outcome.exit_code,
                    outcome.stderr.trim()
                ),
            ),
            Err(error) => crate::keylog::log("core", &format!("command failed: {error}")),
            Ok(_) => (),
        }
        result
    }

    /// Creates (or, without `force`, reuses) the private key and returns its
    /// PEM public key. A new key is stored in the vault before it is used.
    pub(crate) fn generate_key(&self, force: bool) -> Result<String, OperationError> {
        let _gate = lock(&self.phone_key_gate);
        let current = lock(&self.cfg).clone();
        current.ensure_writable().map_err(OperationError::Persist)?;
        let state = self.refreshed_key(true);
        match (&state, force) {
            (KeyState::Ready(key), false) => {
                eprintln!("Core: generate_key(force=false) reusing the stored key");
                return crate::keys::write_public(key, &self.public_key_path())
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
        // write. A failure must never leave a new key marked paired.
        let mut candidate = current;
        candidate.vin_state = VinState::Unpaired;
        candidate
            .save(&self.config_path())
            .map_err(OperationError::Persist)?;
        *lock(&self.cfg) = candidate;
        self.stop_phone_key_locked();
        // A live session holds the old private key: retire it before the key
        // changes so nothing signs with a stale key.
        if let Some(session) = &self.session {
            session.invalidate();
        }
        eprintln!("Core: generate_key(force={force})");
        let key = PrivateKey::generate();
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
        crate::keys::write_public(&key, &self.public_key_path())
            .map_err(OperationError::KeygenFailed)
    }

    /// Enrolls the current public key with the vehicle via BLE, requiring
    /// physical NFC-card approval at the center console.
    pub(crate) fn pair(&self) -> Result<(bool, String, String), HelperError> {
        let Ok(_permit) = self.ble_sem.try_lock() else {
            return Err(HelperError::Busy(
                "another BLE command is in progress".to_string(),
            ));
        };
        let pairing = match self.prepare_pairing()? {
            Ok(pairing) => pairing,
            Err(refusal) => return Ok((false, String::new(), refusal)),
        };
        let outcome = self.enroll(&pairing)?;
        if !outcome.ok {
            return Ok((false, outcome.stdout, outcome.stderr.trim().to_string()));
        }
        self.finish_pairing(&pairing)?;
        if let Err(start_error) = self.start_phone_key() {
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
    fn prepare_pairing(&self) -> Result<Result<Pairing, String>, HelperError> {
        let _gate = lock(&self.phone_key_gate);
        let session = self.session.as_ref().ok_or_else(|| {
            HelperError::SessionUnavailable(
                "pairing requires a persistent session to confirm NFC enrollment".to_string(),
            )
        })?;
        lock(&self.cfg)
            .ensure_writable()
            .map_err(|e| HelperError::SessionUnavailable(e.to_string()))?;
        self.stop_phone_key_locked();
        // Start presence after pairing in a new generation: a `Stopped` from
        // the presence stopped here may still be queued, and must not match
        // (and retire) the restarted one (see model/phone_key_lifecycle.qnt).
        session.invalidate();
        let (vin, key, connect, command) = self.snapshot_locked()?;
        let public_key_path = self.public_key_path();
        if std::fs::metadata(&public_key_path).is_err() {
            return Ok(Err(
                "no public key on file; call GenerateKey first".to_string()
            ));
        }
        let public_key =
            crate::keys::public_bytes(&public_key_path).map_err(HelperError::SessionUnavailable)?;
        Ok(Ok(Pairing {
            vin,
            key,
            connect,
            command,
            public_key_path,
            public_key,
        }))
    }

    /// Pairing's second part, without the gate: configuration changes and
    /// presence stop must not wait for NFC approval. Only the protocol
    /// library confirms vehicle enrollment.
    fn enroll(&self, pairing: &Pairing) -> Result<RunOutcome, HelperError> {
        eprintln!("Core: pair()");
        self.library()?
            .pair(
                &pairing.public_key_path,
                pairing.vin,
                &pairing.key,
                pairing.connect,
                pairing.command,
            )
            .map_err(|e| {
                HelperError::SessionUnavailable(format!(
                    "persistent session failed during pairing: {e}"
                ))
            })
    }

    /// Pairing's last part, under the gate again: mark the VIN paired if
    /// neither it nor the key changed meanwhile. The caller then starts
    /// presence.
    fn finish_pairing(&self, pairing: &Pairing) -> Result<(), HelperError> {
        let _gate = lock(&self.phone_key_gate);
        let mut candidate = lock(&self.cfg).clone();
        candidate
            .ensure_writable()
            .map_err(|e| HelperError::SessionUnavailable(e.to_string()))?;
        if candidate.vin != Some(pairing.vin) {
            return Err(HelperError::SessionUnavailable(
                "configuration changed during pairing; refusing to mark another VIN paired".into(),
            ));
        }
        if crate::keys::public_bytes(&pairing.public_key_path)
            .map_err(HelperError::SessionUnavailable)?
            != pairing.public_key
        {
            return Err(HelperError::SessionUnavailable(
                "key changed during pairing; refusing to mark an unenrolled key paired".into(),
            ));
        }
        candidate.vin_state = VinState::Paired;
        candidate.save(&self.config_path()).map_err(|e| {
            HelperError::SessionUnavailable(format!(
                "paired key but could not persist phone-key state: {e}"
            ))
        })?;
        *lock(&self.cfg) = candidate;
        Ok(())
    }

    /// Starts the background `BlueZ` proximity/authentication service when the
    /// current key is paired to the configured VIN. Idempotent.
    pub(crate) fn start_phone_key(&self) -> Result<(), OperationError> {
        let _gate = lock(&self.phone_key_gate);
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
            session.invalidate();
        }
        self.set_phone_key_enabled(true);
        crate::keylog::log(
            "core",
            &format!("phone-key start vin={vin} connect={connect}s"),
        );
        match session.start_presence(vin, &key, connect, command) {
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
    pub(crate) fn stop_phone_key(&self) {
        let _gate = lock(&self.phone_key_gate);
        self.stop_phone_key_locked();
    }

    fn stop_phone_key_locked(&self) {
        self.phone_key_awaits_key.store(false, Ordering::SeqCst);
        self.set_phone_key_enabled(false);
        *lock(&self.phone_key_retry_at) = None;
        if !self.phone_key_started.load(Ordering::SeqCst) {
            return;
        }
        crate::keylog::log("core", "phone-key stop");
        if let Some(session) = &self.session {
            if session.stop_presence().is_err() {
                session.invalidate();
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

    pub(crate) fn phone_may_sleep(&self) -> bool {
        lock(&self.cfg).phone_may_sleep
    }

    /// Persists whether the phone may sleep and wakes the lease thread so it
    /// takes or drops the lease at once. Never touches the BLE session.
    pub(crate) fn set_phone_may_sleep(&self, enabled: bool) -> Result<(), OperationError> {
        {
            let _gate = lock(&self.phone_key_gate);
            let mut candidate = lock(&self.cfg).clone();
            candidate.phone_may_sleep = enabled;
            candidate
                .save(&self.config_path())
                .map_err(OperationError::Persist)?;
            *lock(&self.cfg) = candidate;
        }
        let mut generation = lock(&self.keepalive_wakeup.0);
        *generation = generation.wrapping_add(1);
        self.keepalive_wakeup.1.notify_all();
        Ok(())
    }

    fn set_phone_key_enabled(&self, enabled: bool) {
        let mut generation = lock(&self.keepalive_wakeup.0);
        self.phone_key_enabled.store(enabled, Ordering::SeqCst);
        *generation = generation.wrapping_add(1);
        self.keepalive_wakeup.1.notify_all();
    }

    /// The latest body controller reading of the connected phone key.
    pub(crate) fn take_body_status(&self) -> Option<crate::protocol_client::BodyStatus> {
        self.session.as_ref()?.take_body_status()
    }

    /// Event observation is independent of lifecycle locks and radio I/O.
    pub(crate) fn drain_phone_key_event(&self) -> Option<SessionEvent> {
        let session = self.session.as_ref()?;
        if session.take_wait_mode_changed() {
            let mut generation = lock(&self.keepalive_wakeup.0);
            *generation = generation.wrapping_add(1);
            self.keepalive_wakeup.1.notify_all();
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
    /// Never waits for the lifecycle gate: while it is busy, or when the save
    /// fails, the address is put back and retried later (see
    /// [`Self::wait_phone_key_event`]). An address for another VIN than the
    /// configured one is dropped.
    fn remember_vehicle_address(&self, session: &ProtocolClient, reported: VehicleAddress) {
        let Ok(_gate) = self.phone_key_gate.try_lock() else {
            self.retry_vehicle_address(session, reported, VEHICLE_ADDRESS_BUSY_RETRY);
            return;
        };
        let mut candidate = lock(&self.cfg).clone();
        if candidate.vin == Some(reported.vin)
            && candidate.vehicle_address != Some(reported.address)
        {
            candidate.vehicle_address = Some(reported.address);
            if let Err(error) = candidate.save(&self.config_path()) {
                crate::keylog::log("core", &format!("vehicle address not saved: {error}"));
                self.retry_vehicle_address(session, reported, VEHICLE_ADDRESS_SAVE_RETRY);
                return;
            }
            *lock(&self.cfg) = candidate;
            crate::keylog::log("core", "vehicle address saved");
        }
        *lock(&self.vehicle_address_retry_at) = None;
    }

    /// Puts a reported address back for another try after `delay`.
    fn retry_vehicle_address(
        &self,
        session: &ProtocolClient,
        reported: VehicleAddress,
        delay: Duration,
    ) {
        session.restore_reported_address(reported);
        *lock(&self.vehicle_address_retry_at) = Some(Instant::now() + delay);
    }

    /// Waits for a phone-key event, or until a vehicle address that could
    /// not be saved yet is due for another try.
    pub(crate) async fn wait_phone_key_event(&self) {
        let Some(session) = &self.session else {
            return std::future::pending::<()>().await;
        };
        let retry_at = *lock(&self.vehicle_address_retry_at);
        match retry_at {
            Some(at) => {
                futures_lite::future::race(session.wait_event(), async {
                    async_io::Timer::at(at).await;
                })
                .await;
            }
            None => session.wait_event().await,
        }
    }

    pub(crate) fn session_generation(&self) -> u64 {
        self.session.as_ref().map_or(0, ProtocolClient::generation)
    }

    /// When a scheduled presence restart becomes due, if one is pending.
    pub(crate) fn phone_key_retry_deadline(&self) -> Option<Instant> {
        *lock(&self.phone_key_retry_at)
    }

    /// Called only by the serial lifecycle executor. Never from the UI/control
    /// event drain: restarting can wait for a complete radio round trip.
    pub(crate) fn maintain_phone_key(
        &self,
        stopped_generation: u64,
    ) -> Option<Result<(), OperationError>> {
        self.retire_for_maintenance(stopped_generation)
            .then(|| self.start_phone_key())
    }

    /// The first half of [`Self::maintain_phone_key`], under the gate:
    /// whether presence must start again, its session already retired.
    fn retire_for_maintenance(&self, stopped_generation: u64) -> bool {
        let _gate = lock(&self.phone_key_gate);
        let due = lock(&self.phone_key_retry_at).is_none_or(|deadline| Instant::now() >= deadline);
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
                session.invalidate();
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

    pub(crate) fn reap_session(&self) {
        if let Some(session) = &self.session {
            session.invalidate();
        }
    }

    fn schedule_phone_key_retry(&self) {
        *lock(&self.phone_key_retry_at) = Some(Instant::now() + PHONE_KEY_RETRY);
    }

    /// Called when the device resumes from system suspend. The `org.bluez`
    /// system-bus connection and any live GATT link are typically stale after
    /// the freezer, so retire the session; the caller then starts presence
    /// on a fresh one ([`Self::start_phone_key`]).
    pub(crate) fn handle_resume(&self) {
        let _gate = lock(&self.phone_key_gate);
        crate::keylog::log("core", "resume from suspend - recycling BLE session");
        // Allow `start_phone_key` to claim the flag again.
        self.phone_key_started.store(false, Ordering::SeqCst);
        if let Some(session) = &self.session {
            session.clear_events();
            session.invalidate();
        }
    }

    /// Test-only access to the protocol client.
    #[cfg(test)]
    pub(crate) fn protocol(&self) -> &ProtocolClient {
        self.session.as_ref().expect("protocol client")
    }

    #[cfg(test)]
    pub(crate) fn set_config(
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
    }

    /// Persists new settings. Only a VIN or timeout change retires the
    /// protocol session; cosmetic settings (model, key name, cover actions)
    /// never disturb a live phone-key link.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn set_config_with_cover_actions(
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

        let gate = lock(&self.phone_key_gate);
        let current = lock(&self.cfg).clone();
        let vin_changed = current.vin != vin;
        let session_changed = vin_changed
            || current.connect_timeout_sec != connect_timeout_sec
            || current.command_timeout_sec != command_timeout_sec;
        let mut candidate = current;
        candidate.vin = vin;
        candidate.model = model;
        candidate.key_name = key_name;
        candidate.connect_timeout_sec = connect_timeout_sec;
        candidate.command_timeout_sec = command_timeout_sec;
        if let Some((left, right)) = cover_actions {
            candidate.cover_left_action = left;
            candidate.cover_right_action = right;
        }
        if vin_changed {
            candidate.vin_state = VinState::Unpaired;
            // A different car: its name and address have to be learned again.
            candidate.vehicle_name.clear();
            candidate.vehicle_address = None;
        }
        // The gate serializes writers, so the save needs no cfg lock.
        candidate
            .save(&self.config_path())
            .map_err(OperationError::Persist)?;
        eprintln!(
            "Core: set_config(vin={}, model={:?}, keyName={:?}, connectTimeout={}s, commandTimeout={}s)",
            crate::keylog::redact(&candidate.vin.map_or_default(|vin| vin.to_string())), candidate.model, candidate.key_name, connect_timeout_sec, command_timeout_sec
        );
        if let Some(session) = &self.session {
            session.set_vehicle_address(candidate.vin, candidate.vehicle_address);
        }
        *lock(&self.cfg) = candidate;
        if !session_changed {
            return Ok(());
        }
        // Presence runs with the old VIN/timeouts: retire it.
        self.stop_phone_key_locked();
        if let Some(session) = &self.session {
            session.invalidate();
        }
        drop(gate);
        if !vin_changed {
            let _ = self.start_phone_key();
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
    pub(crate) fn share_destination(
        &self,
        text: &str,
    ) -> Result<(bool, String, String), HelperError> {
        let dest =
            parse_shared_text(text).map_err(|e| HelperError::InvalidArgument(e.to_string()))?;
        let _permit = self
            .ble_sem
            .try_lock()
            .map_err(|_| HelperError::Busy("another BLE command is in progress".to_string()))?;
        let (vin, key, connect, command) = self.snapshot()?;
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
            .execute_in(Domain::Infotainment, operation, vin, &key, connect, command)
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
        let pub_key = std::fs::read_to_string(self.public_key_path()).unwrap_or_default();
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
    /// that never touches the phone-key session.
    pub(crate) fn set_notification(
        &self,
        enabled: bool,
        actions: &[CoverAction],
    ) -> Result<(), OperationError> {
        let _gate = lock(&self.phone_key_gate);
        let mut candidate = lock(&self.cfg).clone();
        candidate.notification_enabled = enabled;
        candidate.notification_actions = crate::config::normalize_notification_actions(actions);
        candidate
            .save(&self.config_path())
            .map_err(OperationError::Persist)?;
        *lock(&self.cfg) = candidate;
        Ok(())
    }

    /// Caches the car's own name in the config. Best effort: an unchanged
    /// or invalid name, or a failed save, keeps the previous one.
    fn remember_vehicle_name(&self, name: &str) {
        let Ok(name) = crate::config::validate_vehicle_name(name) else {
            return;
        };
        let _gate = lock(&self.phone_key_gate);
        let mut candidate = lock(&self.cfg).clone();
        if candidate.vehicle_name == name {
            return;
        }
        candidate.vehicle_name = name.to_string();
        match candidate.save(&self.config_path()) {
            Ok(()) => *lock(&self.cfg) = candidate,
            Err(error) => {
                crate::keylog::log("core", &format!("vehicle name not saved: {error}"));
            }
        }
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
        // Invalidation is the lifetime backstop.
        self.set_phone_key_enabled(false);
        *lock(&self.phone_key_retry_at) = None;
        self.phone_key_started.store(false, Ordering::SeqCst);
        if let Some(session) = &self.session {
            session.invalidate();
        }
    }
}

#[cfg(test)]
mod replay_tests;

#[cfg(test)]
mod tests {
    use super::Core;
    use crate::config::{Config, VinState};
    use crate::keys::PrivateKey;
    use crate::protocol_client::{ProtocolClient, VehicleAddress};
    use crate::share::DestinationKind;
    use crate::tesla_ble::fake;
    use crate::vault::{KeyVault, TestVault};
    use std::sync::atomic::Ordering;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    /// A paired-or-not core on the production protocol client over the fake
    /// Go library, with a real key pair on disk.
    fn fake_core(dir: &std::path::Path, vin: &str, state: VinState) -> Core {
        Config {
            vin: Some(crate::ids::vin(vin)),
            vin_state: state,
            ..Config::default()
        }
        .save(&dir.join("config.json"))
        .unwrap();
        crate::keys::write_legacy_files(&dir.join("private_key.pem"), &dir.join("public_key.pem"));
        Core::new(dir, Some(ProtocolClient::with_library(fake::library()))).unwrap()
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
        // While the lifecycle gate is busy it is kept, with a retry deadline
        // that wakes the event loop, and saved by a later drain.
        {
            let _gate = core.phone_key_gate.lock().unwrap();
            core.remember_vehicle_address(session, reported(vin, "C0:FF:EE:12:34:57"));
        }
        assert_eq!(saved(), Some(crate::ids::address("C0:FF:EE:12:34:56")));
        assert!(core.vehicle_address_retry_at.lock().unwrap().is_some());
        let _ = core.drain_phone_key_event();
        assert_eq!(
            saved(),
            Some(crate::ids::address("C0:FF:EE:12:34:56")),
            "not due yet"
        );
        *core.vehicle_address_retry_at.lock().unwrap() = Some(Instant::now());
        futures_lite::future::block_on(core.wait_phone_key_event());
        let _ = core.drain_phone_key_event();
        assert_eq!(saved(), Some(crate::ids::address("C0:FF:EE:12:34:57")));
        assert!(core.vehicle_address_retry_at.lock().unwrap().is_none());
        // A different car: the address goes with the VIN.
        core.set_config("5YJ3E1EA0PF100010", "", "phone", 20, 5)
            .unwrap();
        assert_eq!(saved(), None);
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

    #[cfg_attr(
        miri,
        ignore = "async-io timers need timerfd, which Miri cannot emulate"
    )]
    #[test]
    fn renaming_the_car_caches_the_trimmed_name_and_rejects_bad_names() {
        let dir = tempfile::tempdir().unwrap();
        let vin = "5YJ3E1EA0PF100009";
        let core = fake_core(dir.path(), vin, VinState::Paired);
        let outcome = core.run("set-vehicle-name", &["  Eel  ".into()]).unwrap();
        assert!(outcome.ok, "{outcome:?}");
        assert_eq!(core.cfg.lock().unwrap().vehicle_name, "Eel");
        assert_eq!(
            Config::load(&dir.path().join("config.json"))
                .unwrap()
                .vehicle_name,
            "Eel"
        );
        // Invalid names never reach the car or the config.
        assert!(core.run("set-vehicle-name", &["   ".into()]).is_err());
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

    #[cfg_attr(
        miri,
        ignore = "async-io timers need timerfd, which Miri cannot emulate"
    )]
    #[test]
    fn stale_stopped_generation_cannot_retire_a_replacement_session() {
        let dir = tempfile::tempdir().unwrap();
        let core = fake_core(dir.path(), "5YJ3E1EA0PF100001", VinState::Paired);
        core.start_phone_key().unwrap();
        let generation = core.session_generation();
        core.session.as_ref().unwrap().invalidate();
        // The replacement session (a new generation) is started.
        core.start_phone_key().unwrap();
        let current = core.session_generation();
        assert!(current > generation);
        assert!(core.maintain_phone_key(generation).is_none());
        assert_eq!(core.session_generation(), current);
        assert!(core.session.as_ref().unwrap().is_presence_active());
        assert!(core.phone_key_started.load(Ordering::SeqCst));
        core.stop_phone_key();
    }

    /// Found by the Quint model (`model/phone_key_lifecycle.qnt`): presence
    /// died just before pairing, and its `Stopped` was still waiting for the
    /// executor when pairing restarted presence. That restart must run in a
    /// new generation, or the stale `Stopped` retires it.
    #[cfg_attr(
        miri,
        ignore = "async-io timers need timerfd, which Miri cannot emulate"
    )]
    #[test]
    fn stopped_before_pairing_cannot_retire_presence_started_by_pairing() {
        let dir = tempfile::tempdir().unwrap();
        let vin = "5YJ3E1EA0PF100013";
        let core = fake_core(dir.path(), vin, VinState::Paired);
        core.start_phone_key().unwrap();
        let generation = core.session_generation();
        core.protocol().emit_for_test(
            crate::ids::vin(vin),
            crate::phone_key::PresenceEvent::Stopped,
            "session faulted",
            false,
        );
        let stopped = wait_for_event(&core, crate::phone_key::PresenceEvent::Stopped);
        assert_eq!(stopped.generation, generation);
        let (ok, _, error) = core.pair().unwrap();
        assert!(ok, "pairing failed: {error}");
        assert!(core.session.as_ref().unwrap().is_presence_active());
        let current = core.session_generation();
        assert!(core.maintain_phone_key(stopped.generation).is_none());
        assert_eq!(core.session_generation(), current);
        assert!(core.session.as_ref().unwrap().is_presence_active());
        core.stop_phone_key();
    }

    #[cfg_attr(
        miri,
        ignore = "async-io timers need timerfd, which Miri cannot emulate"
    )]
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
                    core.start_phone_key()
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
        core.stop_phone_key();
    }

    #[cfg_attr(
        miri,
        ignore = "async-io timers need timerfd, which Miri cannot emulate"
    )]
    #[test]
    fn phone_key_loss_restarts_and_failed_retries_keep_the_lease_without_spinning() {
        let dir = tempfile::tempdir().unwrap();
        let vin = "5YJ3E1EA0PF100003";
        let core = fake_core(dir.path(), vin, VinState::Paired);
        core.start_phone_key().unwrap();
        // The watcher fails: the controller reports a terminal stop.
        fake::observe(vin, fake::ObservationKind::WatchFailed, fake::FAILED);
        let stopped = wait_for_event(&core, crate::phone_key::PresenceEvent::Stopped);
        assert_eq!(stopped.vin, crate::ids::vin(vin));
        let generation = core.session_generation();
        assert!(core.maintain_phone_key(stopped.generation).unwrap().is_ok());
        assert!(core.session_generation() > generation);
        assert!(core.phone_key_started.load(Ordering::SeqCst));

        // A second loss whose restart fails keeps lease intent and backs off.
        failing_watch(vin);
        fake::observe(vin, fake::ObservationKind::WatchFailed, fake::FAILED);
        let stopped = wait_for_event(&core, crate::phone_key::PresenceEvent::Stopped);
        assert!(core
            .maintain_phone_key(stopped.generation)
            .unwrap()
            .is_err());
        assert!(!core.phone_key_started.load(Ordering::SeqCst));
        assert!(
            core.phone_key_enabled(),
            "retry must retain the CPU lease intent"
        );
        assert!(core.phone_key_retry_deadline().is_some());
        assert!(
            core.maintain_phone_key(0).is_none(),
            "a failed start must not spin before its retry deadline"
        );
        *core.phone_key_retry_at.lock().unwrap() = Some(Instant::now());
        assert!(core.maintain_phone_key(0).unwrap().is_err());
        assert!(
            core.phone_key_enabled(),
            "a failed retry must retain the CPU lease intent"
        );
        core.stop_phone_key();
        assert!(!core.phone_key_enabled());
        assert!(core.phone_key_retry_deadline().is_none());
    }

    #[cfg_attr(
        miri,
        ignore = "async-io timers need timerfd, which Miri cannot emulate"
    )]
    #[test]
    fn failed_initial_start_retains_cpu_lease_intent_until_stop() {
        let dir = tempfile::tempdir().unwrap();
        let vin = "5YJ3E1EA0PF100004";
        failing_watch(vin);
        let core = fake_core(dir.path(), vin, VinState::Paired);
        assert!(core.start_phone_key().is_err());
        assert!(
            core.phone_key_enabled(),
            "failed startup must keep the phone awake for retry"
        );
        core.stop_phone_key();
        assert!(
            !core.phone_key_enabled(),
            "an explicit stop must release the lease intent"
        );
    }

    #[cfg_attr(
        miri,
        ignore = "async-io timers need timerfd, which Miri cannot emulate"
    )]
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
            let result = core.run("charging-schedule-add", &args);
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
            core.run("charging-set-limit", &["101".into()]),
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
            let _ = tx.send(core.generate_key(false));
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
        let pubkey = core
            .generate_key(false)
            .expect("reuse must preserve the existing enrollment");
        assert_eq!(pubkey, existing.trim());
        let cfg = Config::load(&dir.path().join("config.json")).unwrap();
        assert_eq!(cfg.vin_state, VinState::Paired);
        // Forcing a new key resets the enrollment.
        let replaced = core.generate_key(true).unwrap();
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
        assert!(core
            .set_config("5YJ3E1EA0PF111111", "", "phone", 20, 5)
            .is_err());
        assert!(core.generate_key(true).is_err());
        assert!(core.pair().is_err());
        assert!(matches!(
            core.start_phone_key(),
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
        core.set_config("5YJ3E1EA0PF000000", "", "phone", 20, 5)
            .unwrap();
        // A previous vehicle's key files remain when Settings changes VIN.
        std::fs::write(core.private_key_path(), "previous vehicle private key").unwrap();
        std::fs::write(core.public_key_path(), "previous vehicle public key").unwrap();
        core.set_config("5YJ3E1EA0PF111111", "", "phone", 20, 5)
            .unwrap();
        drop(core);

        let reopened = Core::new(state_dir, None).unwrap();
        let result = reopened.start_phone_key();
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
        core.set_config("5YJ3E1EA0PF000000", "model3", "phone", 20, 5)
            .unwrap();
        let before = core.get_config();
        // Deterministic rename failure, including when tests run as root.
        std::fs::remove_file(core.config_path()).unwrap();
        std::fs::create_dir(core.config_path()).unwrap();
        assert!(core
            .set_config("5YJ3E1EA0PF111111", "modely", "other", 30, 10)
            .is_err());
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
        assert!(core.share_destination("").is_err());
        assert!(core.share_destination("999,999").is_err());
        // No VIN configured (default config) is refused.
        assert!(core
            .share_destination("geo:48.8584,2.2945")
            .unwrap_err()
            .to_string()
            .contains("VIN"));
    }

    #[test]
    fn test_phone_key_requires_completed_pairing() {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(dir.path(), None).unwrap();
        let result = core.start_phone_key();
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
            core.start_phone_key(),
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
        let result = core.start_phone_key();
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
        let public = core.generate_key(false).unwrap();
        assert!(!core.private_key_path().exists());
        assert_eq!(stored_key(&vault), core.private_key(true).unwrap());
        drop(core);
        // Reuse after a restart needs no vault write.
        vault.fail_store.store(true, Ordering::SeqCst);
        let core = Core::with_vault(dir.path(), None, vault).unwrap();
        assert_eq!(core.generate_key(false).unwrap(), public);
    }

    #[test]
    fn failed_vault_write_reports_an_error_and_writes_no_key_file() {
        let dir = tempfile::tempdir().unwrap();
        let (core, vault) = vault_core(dir.path());
        vault.fail_store.store(true, Ordering::SeqCst);
        let error = core.generate_key(false).unwrap_err().to_string();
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
            let error = core.generate_key(force).unwrap_err().to_string();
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
        let error = core.run("honk", &[]).unwrap_err().to_string();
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
        assert!(core.start_phone_key().is_err());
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
        assert!(core.generate_key(false).is_err());
        assert_eq!(vault.stored().unwrap(), b"corrupt");
        // Replace Key is the explicit recovery.
        let public = core.generate_key(true).unwrap();
        assert_eq!(stored_key(&vault).public_pem().unwrap().trim(), public);
    }

    fn assert_eligible_but_no_session(core: &Core) {
        let result = core.start_phone_key();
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
