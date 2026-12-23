//! Rust-owned phone-key controller and operation orchestration on top of the
//! in-process Go protocol library (`tesla_ble`).
use crate::keys::PrivateKey;
use crate::sync::lock;
use crate::{
    ble::Session,
    clock::Clock,
    commands::Command,
    ids::{BtAddress, Vin},
    phone_key::{PresenceEvent, Proximity, RetryAwake},
    tesla_ble::{self, Domain, ObservationKind, Operation, Status, Value},
};
use serde::Deserialize;
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// A phone-key lifecycle/state event for the runtime.
#[derive(Clone, Debug)]
pub(crate) struct SessionEvent {
    pub kind: PresenceEvent,
    pub vin: Vin,
    pub time: String,
    pub error: String,
    /// The event was caused by the Bluetooth adapter being powered off.
    pub bluetooth_off: bool,
    pub generation: u64,
}

/// The body controller's state, as the connected phone key's status poll
/// read it: the dashboard shows it without a request of its own.
#[derive(Debug)]
pub(crate) struct BodyStatus {
    pub vin: Vin,
    pub generation: u64,
    /// The same JSON the `body-controller-state` command prints.
    pub json: String,
}

/// Result of one vehicle command.
#[derive(Debug)]
pub(crate) struct RunOutcome {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum SessionError {
    #[error("{0}")]
    Library(String),
    /// The Bluetooth adapter is powered off (`EE_BLUETOOTH_OFF`).
    #[error("{0}")]
    BluetoothOff(String),
    #[error("operation cancelled")]
    Cancelled,
}

#[derive(Deserialize)]
struct BodyControllerState {
    #[serde(default, rename = "userPresence")]
    user_presence: UserPresence,
}

#[derive(Debug, Default, PartialEq, Eq, Deserialize)]
enum UserPresence {
    #[default]
    #[serde(rename = "VEHICLE_USER_PRESENCE_UNKNOWN")]
    Unknown,
    #[serde(rename = "VEHICLE_USER_PRESENCE_NOT_PRESENT")]
    NotPresent,
    #[serde(rename = "VEHICLE_USER_PRESENCE_PRESENT")]
    Present,
}

fn user_present(payload: &[u8]) -> bool {
    serde_json::from_slice::<BodyControllerState>(payload)
        .is_ok_and(|state| state.user_presence == UserPresence::Present)
}

/// Idle foreground links are closed after this long without a command.
const IDLE_DISCONNECT: Duration = Duration::from_secs(90);
/// Upper bound on a maintenance sleep; every relevant change also wakes it.
const MAINTENANCE_SAFETY_WAKE: Duration = Duration::from_secs(60);

fn seconds(value: i32) -> Duration {
    Duration::from_secs(u64::try_from(value.max(1)).unwrap_or(1))
}
fn failure(error: impl std::fmt::Display) -> SessionError {
    SessionError::Library(error.to_string())
}
/// A non-`Ok` completion as an error, keeping the Bluetooth-off cause typed.
fn rejected(result: tesla_ble::Outcome) -> SessionError {
    typed_error(result.status, result.error)
}
fn typed_error(status: Status, error: String) -> SessionError {
    if status == Status::BluetoothOff {
        SessionError::BluetoothOff(error)
    } else {
        SessionError::Library(error)
    }
}
fn outcome(result: tesla_ble::Outcome) -> RunOutcome {
    RunOutcome {
        ok: result.status == Status::Ok,
        stdout: String::from_utf8_lossy(&result.payload).into_owned(),
        stderr: result.error,
        exit_code: i32::from(result.status != Status::Ok),
    }
}
fn execute(
    session: &Session,
    operation: Operation,
    timeout: Duration,
) -> Result<tesla_ble::Outcome, SessionError> {
    futures_lite::future::block_on(session.execute(operation, timeout)).map_err(failure)
}
/// The public key an add-key request enrolls (its first, byte-string value).
fn enrollment_key(request: &Operation) -> Option<Vec<u8>> {
    match request {
        Operation::Command { values, .. } => match values.first() {
            Some(Value::Bytes(key)) => Some(key.clone()),
            _ => None,
        },
        _ => None,
    }
}

type Slot = Option<(Vin, PrivateKey, Arc<Session>)>;

/// A VIN and its vehicle's Bluetooth address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct VehicleAddress {
    pub vin: Vin,
    pub address: BtAddress,
}

struct Inner {
    path: PathBuf,
    /// The configured VIN and its vehicle's Bluetooth address from
    /// config.json (each `None` while unknown). The address is passed only
    /// to a new session for that VIN, so the pending connect can start
    /// before the vehicle is seen again; reports for any other VIN are
    /// ignored.
    vehicle_address: Mutex<(Option<Vin>, Option<BtAddress>)>,
    /// An address the radio reported that differs from `vehicle_address`, with its
    /// VIN, for `Core` to save in config.json.
    reported_address: Mutex<Option<VehicleAddress>>,
    /// Whether the radio waits for the car by address (bluetoothd
    /// `-E`), as last reported, and whether the phone must stay awake for a
    /// deferred connection retry (`phone_key::RetryAwake`);
    /// `wait_mode_changed` tells `Core` to let the CPU lease thread
    /// re-evaluate either.
    connects_by_address: AtomicBool,
    retry_awake: AtomicBool,
    wait_mode_changed: AtomicBool,
    /// A watcher failure the maintenance thread drained (status and error).
    /// It is reported once and the watcher is gone, so it must end the start
    /// in progress or, if presence began running meanwhile, the controller.
    watch_failed: Mutex<Option<(Status, String)>>,
    library: Mutex<Option<Arc<tesla_ble::Library>>>,
    /// Only ever held briefly: blocking teardown happens after the session
    /// was taken out, so `cancel` (GUI thread) never waits for Go.
    session: Mutex<Slot>,
    operation: async_lock::Mutex<()>,
    generation: AtomicU64,
    mode: AtomicBool,
    cancelled: AtomicBool,
    connected: AtomicBool,
    /// The presence controller's time, and its state that depends on it.
    clock: Clock,
    proximity: Mutex<Proximity>,
    keep_awake: Mutex<RetryAwake>,
    /// The last status poll while connected.
    status_at: Mutex<Option<Instant>>,
    /// The last successful status poll's reading, until the runtime takes it.
    body_status: Mutex<Option<BodyStatus>>,
    last_command: Mutex<Option<Instant>>,
    events: Mutex<VecDeque<SessionEvent>>,
    terminal: Mutex<Option<SessionEvent>>,
    ready: async_channel::Sender<()>,
    wait: async_channel::Receiver<()>,
    /// Wakes the maintenance thread to recompute its deadline.
    maintenance_wake: async_channel::Sender<()>,
    maintenance_wait: async_channel::Receiver<()>,
    /// Wakes the presence controller so a stop does not wait for its tick.
    controller_wake: async_channel::Sender<()>,
    controller_wait: async_channel::Receiver<()>,
    #[cfg(all(test, feature = "runtime"))]
    make_radio: Option<crate::ble::MakeRadio>,
}

impl Inner {
    fn wake_maintenance(&self) {
        let _ = self.maintenance_wake.try_send(());
    }
    /// Has `Core` wake the CPU lease thread to re-evaluate the lease.
    fn wake_lease(&self) {
        self.wait_mode_changed.store(true, Ordering::SeqCst);
        let _ = self.ready.try_send(());
    }
    fn take_watch_failed(&self) -> Option<(Status, String)> {
        lock(&self.watch_failed).take()
    }
    fn wake_controller(&self) {
        let _ = self.controller_wake.try_send(());
    }
    fn current(&self) -> Option<Arc<Session>> {
        lock(&self.session)
            .as_ref()
            .map(|(_, _, session)| Arc::clone(session))
    }
}

pub(crate) struct ProtocolClient {
    inner: Arc<Inner>,
    controller: Mutex<Option<JoinHandle<()>>>,
    maintenance: Mutex<Option<JoinHandle<()>>>,
}

impl ProtocolClient {
    pub fn new(path: PathBuf) -> Self {
        let (ready, wait) = async_channel::bounded(1);
        let (maintenance_wake, maintenance_wait) = async_channel::bounded(1);
        let (controller_wake, controller_wait) = async_channel::bounded(1);
        Self {
            inner: Arc::new(Inner {
                path,
                vehicle_address: Mutex::new((None, None)),
                reported_address: Mutex::new(None),
                connects_by_address: AtomicBool::new(false),
                retry_awake: AtomicBool::new(false),
                wait_mode_changed: AtomicBool::new(false),
                watch_failed: Mutex::new(None),
                library: Mutex::new(None),
                session: Mutex::new(None),
                operation: async_lock::Mutex::new(()),
                generation: AtomicU64::new(1),
                mode: AtomicBool::new(false),
                cancelled: AtomicBool::new(false),
                connected: AtomicBool::new(false),
                clock: Clock::Real,
                proximity: Mutex::new(Proximity::default()),
                keep_awake: Mutex::new(RetryAwake::default()),
                status_at: Mutex::new(None),
                body_status: Mutex::new(None),
                last_command: Mutex::new(None),
                events: Mutex::new(VecDeque::new()),
                terminal: Mutex::new(None),
                ready,
                wait,
                maintenance_wake,
                maintenance_wait,
                controller_wake,
                controller_wait,
                #[cfg(all(test, feature = "runtime"))]
                make_radio: None,
            }),
            controller: Mutex::new(None),
            maintenance: Mutex::new(None),
        }
    }
    /// The configured VIN and its saved vehicle address (`None`: unknown),
    /// for the next session. Call whenever the configured VIN changes.
    pub(crate) fn set_vehicle_address(&self, vin: Option<Vin>, address: Option<BtAddress>) {
        *lock(&self.inner.vehicle_address) = (vin, address);
    }
    /// Whether the phone may sleep while the car is away: the radio
    /// keeps a connection to it pending by address.
    pub fn connects_by_address(&self) -> bool {
        self.is_presence_active() && self.inner.connects_by_address.load(Ordering::SeqCst)
    }
    /// Whether the phone must stay awake for a deferred connection retry:
    /// the car is near, the key not connected, and the per-approach cap
    /// (`phone_key::RETRY_AWAKE_CAP`) has not run out.
    pub fn retry_awake(&self) -> bool {
        self.is_presence_active() && self.inner.retry_awake.load(Ordering::SeqCst)
    }
    /// Whether `connects_by_address` or `retry_awake` changed since the last
    /// call.
    pub fn take_wait_mode_changed(&self) -> bool {
        self.inner.wait_mode_changed.swap(false, Ordering::SeqCst)
    }
    /// A newly reported vehicle address and its VIN, once.
    /// The latest reading of the connected phone key's status poll, once.
    pub(crate) fn take_body_status(&self) -> Option<BodyStatus> {
        lock(&self.inner.body_status).take()
    }
    pub(crate) fn take_reported_address(&self) -> Option<VehicleAddress> {
        lock(&self.inner.reported_address).take()
    }
    /// Puts back a reported address `Core` could not save yet.
    pub(crate) fn restore_reported_address(&self, reported: VehicleAddress) {
        lock(&self.inner.reported_address).get_or_insert(reported);
    }
    fn ensure(&self, vin: Vin, key: &PrivateKey) -> Result<Arc<Session>, SessionError> {
        if self.inner.cancelled.load(Ordering::SeqCst) {
            return Err(SessionError::Cancelled);
        }
        // Decide under the slot lock, but stop/join/drop the old session only
        // after releasing it: destroy blocks until Go's teardown completes.
        let old = {
            let mut slot = lock(&self.inner.session);
            if let Some((old_vin, old_key, session)) = &*slot {
                if *old_vin == vin && old_key == key && !session.stopped() && !session.faulted() {
                    return Ok(Arc::clone(session));
                }
                session.stop();
            }
            slot.take()
        };
        let mut worker = lock(&self.maintenance);
        if let Some(old) = worker.take() {
            let _ = old.join();
        }
        drop(old);
        let library = {
            let mut library = lock(&self.inner.library);
            if library.is_none() {
                // SAFETY: app-owned fixed library path, never supplied through UI.
                *library =
                    Some(unsafe { tesla_ble::Library::load(&self.inner.path) }.map_err(failure)?);
            }
            Arc::clone(library.as_ref().ok_or_else(|| failure("missing library"))?)
        };
        let scalar = key.scalar();
        let address = match *lock(&self.inner.vehicle_address) {
            (Some(saved), Some(address)) if saved == vin => Some(address),
            _ => None,
        };
        #[cfg(all(test, feature = "runtime"))]
        let session = match &self.inner.make_radio {
            Some(make) => Session::with_radio(library, vin.as_str(), &scalar, address, make),
            None => Session::new(library, vin.as_str(), &scalar, address),
        };
        #[cfg(not(all(test, feature = "runtime")))]
        let session = Session::new(library, vin.as_str(), &scalar, address);
        let session = Arc::new(session.map_err(failure)?);
        *lock(&self.inner.session) = Some((vin, key.clone(), Arc::clone(&session)));
        self.inner.connected.store(false, Ordering::SeqCst);
        // The old session's report says nothing about this one. Not reset in
        // `start_presence`: a watcher already running does not report again.
        self.inner
            .connects_by_address
            .store(false, Ordering::SeqCst);
        let inner = Arc::clone(&self.inner);
        let session_for_worker = Arc::clone(&session);
        *worker = Some(thread::spawn(move || {
            maintenance(&inner, &session_for_worker);
        }));
        Ok(session)
    }
    pub fn generation(&self) -> u64 {
        self.inner.generation.load(Ordering::SeqCst)
    }
    pub fn is_alive(&self) -> bool {
        lock(&self.inner.session)
            .as_ref()
            .is_some_and(|(_, _, session)| !session.stopped() && !session.faulted())
    }
    /// Whether presence runs on a live session, wherever the car is.
    pub fn is_presence_active(&self) -> bool {
        self.inner.mode.load(Ordering::SeqCst) && self.is_alive()
    }
    /// Permanent shutdown. Non-blocking: safe on the GUI thread.
    pub fn cancel(&self) {
        self.inner.cancelled.store(true, Ordering::SeqCst);
        self.inner.mode.store(false, Ordering::SeqCst);
        if let Some((_, _, session)) = &*lock(&self.inner.session) {
            // Stop is non-blocking; the slot lock is never held across teardown.
            session.stop();
        }
        let _ = self.inner.ready.try_send(());
        self.inner.wake_maintenance();
        self.inner.wake_controller();
    }
    pub fn invalidate(&self) {
        self.inner.mode.store(false, Ordering::SeqCst);
        self.inner.wake_controller();
        if let Some((_, _, session)) = &*lock(&self.inner.session) {
            session.stop();
        }
        self.join_controller();
        if let Some(worker) = lock(&self.maintenance).take() {
            let _ = worker.join();
        }
        let _operation = self.inner.operation.lock_blocking();
        let old = lock(&self.inner.session).take();
        // Destroy (blocking) runs here, with the slot lock already released.
        drop(old);
        self.inner.generation.fetch_add(1, Ordering::SeqCst);
        self.inner.connected.store(false, Ordering::SeqCst);
        self.clear_events();
        *lock(&self.inner.proximity) = Proximity::default();
    }
    fn join_controller(&self) {
        if let Some(worker) = lock(&self.controller).take() {
            let _ = worker.join();
        }
    }
    pub fn start_presence(
        &self,
        vin: Vin,
        key: &PrivateKey,
        connect: i32,
        command: i32,
    ) -> Result<(), SessionError> {
        if self.is_presence_active() {
            return Ok(());
        }
        self.join_controller();
        let session = self.ensure(vin, key)?;
        let _operation = self.inner.operation.lock_blocking();
        // A failure of an earlier watcher does not concern this start.
        let _ = self.inner.take_watch_failed();
        let result = execute(&session, Operation::WatchStart, seconds(connect))?;
        if result.status != Status::Ok {
            return Err(rejected(result));
        }
        let result = execute(&session, Operation::PassiveEntry(true), seconds(command))?;
        if result.status != Status::Ok {
            return Err(rejected(result));
        }
        if let Some((status, error)) = self.inner.take_watch_failed() {
            // The watcher is gone, and `PassiveEntry` was accepted without
            // one: nothing scans. Stop the session so the retry starts clean.
            session.stop();
            return Err(typed_error(status, error));
        }
        self.inner.mode.store(true, Ordering::SeqCst);
        // The maintenance thread must stop competing for observations: one it
        // takes the wake for would wait for the controller's next tick.
        self.inner.wake_maintenance();
        // `connects_by_address` counts only from here on: without this the
        // lease was released at its next renewal, up to 15 s later.
        self.inner.wake_lease();
        // Drop a wake left over from an earlier stop.
        let _ = self.inner.controller_wait.try_recv();
        let inner = Arc::clone(&self.inner);
        let generation = self.generation();
        *lock(&self.controller) = Some(thread::spawn(move || {
            controller(
                &inner,
                &session,
                vin,
                generation,
                seconds(connect),
                seconds(command),
            );
            set_retry_awake(&inner, false);
        }));
        Ok(())
    }
    pub fn stop_presence(&self) -> Result<(), SessionError> {
        self.inner.mode.store(false, Ordering::SeqCst);
        self.inner.wake_maintenance();
        self.inner.wake_controller();
        let session = self.inner.current();
        if let Some(session) = &session {
            session.cancel_operations();
        }
        self.join_controller();
        let _operation = self.inner.operation.lock_blocking();
        if let Some(session) = session.filter(|session| !session.stopped()) {
            for operation in [
                Operation::PassiveEntry(false),
                Operation::WatchStop,
                Operation::Disconnect,
            ] {
                let result = execute(&session, operation, Duration::from_secs(5))?;
                if result.status != Status::Ok {
                    return Err(failure(result.error));
                }
            }
            // The next watcher reports again.
            self.inner
                .connects_by_address
                .store(false, Ordering::SeqCst);
        }
        self.inner.connected.store(false, Ordering::SeqCst);
        *lock(&self.inner.proximity) = Proximity::default();
        Ok(())
    }
    /// Executes one parsed command. `cmd` selects the link's domain; an
    /// `add-key-request` additionally waits for NFC approval of that key.
    pub fn run(
        &self,
        cmd: Command,
        operation: Operation,
        vin: Vin,
        key: &PrivateKey,
        connect: i32,
        command: i32,
    ) -> Result<RunOutcome, SessionError> {
        if cmd == Command::AddKeyRequest {
            let public = enrollment_key(&operation)
                .ok_or_else(|| failure("add-key-request requires a public key"))?;
            let restart = self.is_presence_active();
            let result = self.enroll(operation, &public, vin, key, connect, command);
            if restart && !self.inner.cancelled.load(Ordering::SeqCst) {
                match self.start_presence(vin, key, connect, command) {
                    Ok(()) => emit(
                        &self.inner,
                        vin,
                        self.generation(),
                        PresenceEvent::Restarted,
                        "",
                        Status::Ok,
                    ),
                    Err(error) => emit(
                        &self.inner,
                        vin,
                        self.generation(),
                        PresenceEvent::Stopped,
                        &error.to_string(),
                        if matches!(error, SessionError::BluetoothOff(_)) {
                            Status::BluetoothOff
                        } else {
                            Status::Failed
                        },
                    ),
                }
            }
            return result;
        }
        self.execute_in(
            crate::protocol_commands::domain(cmd),
            operation,
            vin,
            key,
            connect,
            command,
        )
    }
    /// Executes one operation on a link authenticated for `domain`.
    pub fn execute_in(
        &self,
        domain: Domain,
        operation: Operation,
        vin: Vin,
        key: &PrivateKey,
        connect: i32,
        command: i32,
    ) -> Result<RunOutcome, SessionError> {
        let _operation = self.inner.operation.lock_blocking();
        let session = self.ensure(vin, key)?;
        if self.inner.mode.load(Ordering::SeqCst)
            && !self.inner.connected.load(Ordering::SeqCst)
            && !lock(&self.inner.proximity).can_connect(self.inner.clock.now())
        {
            return Err(failure(
                "vehicle not nearby; wait for phone key to connect and retry",
            ));
        }
        let result = execute(&session, Operation::Connect(domain), seconds(connect))?;
        if result.status != Status::Ok {
            self.inner.connected.store(false, Ordering::SeqCst);
            return Ok(outcome(result));
        }
        self.inner.connected.store(true, Ordering::SeqCst);
        let result = execute(&session, operation, seconds(command))?;
        if [
            Status::Uncertain,
            Status::Cancelled,
            Status::TimedOut,
            Status::NotConnected,
        ]
        .contains(&result.status)
        {
            self.inner.connected.store(false, Ordering::SeqCst);
        }
        *lock(&self.inner.last_command) = Some(Instant::now());
        self.inner.wake_maintenance();
        Ok(outcome(result))
    }
    /// Enrolls this phone's own key as an owner phone key. The public file must
    /// belong to `key`, so an interrupted key rotation can never enroll a stale
    /// public half.
    pub fn pair(
        &self,
        public_key: &Path,
        vin: Vin,
        key: &PrivateKey,
        connect: i32,
        command: i32,
    ) -> Result<RunOutcome, SessionError> {
        let public = crate::keys::public_bytes(public_key).map_err(failure)?;
        if public != key.public_point() {
            return Err(failure("pairing public key does not match private key"));
        }
        let args = [
            public_key.to_string_lossy().into_owned(),
            "owner".into(),
            "android_device".into(),
        ];
        let request =
            crate::protocol_commands::parse(Command::AddKeyRequest, &args).map_err(failure)?;
        self.enroll(request, &public, vin, key, connect, command)
    }
    fn enroll(
        &self,
        request: Operation,
        public: &[u8],
        vin: Vin,
        key: &PrivateKey,
        connect: i32,
        command: i32,
    ) -> Result<RunOutcome, SessionError> {
        self.stop_presence()?;
        let _operation = self.inner.operation.lock_blocking();
        let session = self.ensure(vin, key)?;
        // Never retain a connection established for unauthenticated enrollment,
        // regardless of rejection, deadline, cancellation or verification result.
        let _disconnect = DisconnectOnDrop {
            session: Arc::clone(&session),
        };
        let result = execute(
            &session,
            Operation::Connect(Domain::Unauthenticated),
            seconds(connect),
        )?;
        if result.status != Status::Ok {
            return Ok(outcome(result));
        }
        let sent = execute(&session, request, seconds(command))?;
        if sent.status != Status::Ok {
            return Ok(outcome(sent));
        }
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            if self.inner.cancelled.load(Ordering::SeqCst) {
                return Err(SessionError::Cancelled);
            }
            let result = execute(
                &session,
                Operation::EnrollmentStatus(public.to_vec()),
                Duration::from_secs(3).min(deadline.saturating_duration_since(Instant::now())),
            )?;
            if result.status == Status::Ok {
                let _ = execute(&session, Operation::Disconnect, Duration::from_secs(5));
                return Ok(outcome(result));
            }
            if Instant::now() >= deadline {
                let _ = execute(&session, Operation::Disconnect, Duration::from_secs(5));
                return Err(failure("NFC enrollment was not confirmed"));
            }
            for _ in 0..10 {
                if self.inner.cancelled.load(Ordering::SeqCst) {
                    return Err(SessionError::Cancelled);
                }
                thread::sleep(Duration::from_millis(100));
            }
        }
    }
    pub fn poll_event(&self) -> Option<SessionEvent> {
        if let Some(event) = lock(&self.inner.terminal).take() {
            return Some(event);
        }
        lock(&self.inner.events).pop_front()
    }
    pub async fn wait_event(&self) {
        let _ = self.inner.wait.recv().await;
    }
    pub fn clear_events(&self) {
        lock(&self.inner.terminal).take();
        lock(&self.inner.events).clear();
        while self.inner.wait.try_recv().is_ok() {}
    }
}
struct DisconnectOnDrop {
    session: Arc<Session>,
}
impl Drop for DisconnectOnDrop {
    fn drop(&mut self) {
        if !self.session.stopped() {
            let _ = execute(&self.session, Operation::Disconnect, Duration::from_secs(5));
        }
    }
}
impl Drop for ProtocolClient {
    fn drop(&mut self) {
        self.cancel();
        self.invalidate();
    }
}
fn emit(
    inner: &Inner,
    vin: Vin,
    generation: u64,
    kind: PresenceEvent,
    error: &str,
    status: Status,
) {
    let event = SessionEvent {
        kind,
        vin,
        time: crate::keylog::utc_stamp(),
        error: error.into(),
        bluetooth_off: status == Status::BluetoothOff,
        generation,
    };
    if kind == PresenceEvent::Stopped {
        *lock(&inner.terminal) = Some(event);
        lock(&inner.events).clear();
        let _ = inner.ready.try_send(());
        return;
    }
    let mut events = lock(&inner.events);
    // Coalesce derived state snapshots, never command completions. A terminal
    // lifecycle event has its own priority slot and cannot be evicted.
    events.retain(|old| old.kind != event.kind);
    events.push_back(event);
    drop(events);
    let _ = inner.ready.try_send(());
}

/// Records an address the radio reported for `Core` to save, and uses it for the
/// next session at once. A report from a session for another VIN than the
/// configured one (a session still running across a VIN change) is ignored.
fn report_address(inner: &Inner, vin: Vin, payload: &[u8]) {
    let Some(address) = std::str::from_utf8(payload)
        .ok()
        .and_then(|text| text.parse::<BtAddress>().ok())
    else {
        return;
    };
    {
        let mut current = lock(&inner.vehicle_address);
        if current.0 != Some(vin) || current.1 == Some(address) {
            return;
        }
        current.1 = Some(address);
    }
    *lock(&inner.reported_address) = Some(VehicleAddress { vin, address });
    let _ = inner.ready.try_send(());
}

#[allow(clippy::too_many_lines)] // Single owner for the phone-key transition loop.
fn controller(
    inner: &Arc<Inner>,
    session: &Arc<Session>,
    vin: Vin,
    generation: u64,
    connect: Duration,
    command: Duration,
) {
    let clock = inner.clock;
    // The key was found disconnected after this pass's connection step: the
    // next pass reconnects at once, not a tick later.
    let mut again = false;
    let mut connected_at = None;
    let mut present = false;
    let mut inside = false;
    *lock(&inner.status_at) = None;
    *lock(&inner.keep_awake) = RetryAwake::default();
    while inner.mode.load(Ordering::SeqCst)
        && !inner.cancelled.load(Ordering::SeqCst)
        && generation == inner.generation.load(Ordering::SeqCst)
    {
        if session.faulted() || session.stopped() {
            session.stop();
            emit(
                inner,
                vin,
                generation,
                PresenceEvent::Stopped,
                "protocol session faulted",
                Status::InternalBug,
            );
            break;
        }
        // Taken by the maintenance thread just as presence began running.
        if let Some((status, error)) = inner.take_watch_failed() {
            end_failed_watch(inner, session, vin, generation, status, &error);
            return;
        }
        while let Some(event) = session.poll_observation() {
            match event.kind {
                ObservationKind::Advertisement => {
                    let mut proximity = lock(&inner.proximity);
                    let was_near = proximity.near;
                    proximity.advertisement(clock.now(), event.target, event.rssi);
                    if proximity.near && !was_near {
                        crate::keylog::log("presence", &format!("near rssi={}", event.rssi));
                    }
                }
                ObservationKind::Disconnected => {
                    lock(&inner.proximity).link_lost();
                    inner.connected.store(false, Ordering::SeqCst);
                    connected_at = None;
                    *lock(&inner.status_at) = None;
                    inside = false;
                    emit(
                        inner,
                        vin,
                        generation,
                        PresenceEvent::Disconnected,
                        &event.error,
                        event.status,
                    );
                }
                ObservationKind::Authenticated => emit(
                    inner,
                    vin,
                    generation,
                    PresenceEvent::AuthOk,
                    "",
                    event.status,
                ),
                ObservationKind::AuthFailed => emit(
                    inner,
                    vin,
                    generation,
                    PresenceEvent::AuthFailed,
                    &event.error,
                    event.status,
                ),
                ObservationKind::WatchFailed => {
                    end_failed_watch(inner, session, vin, generation, event.status, &event.error);
                    return;
                }
                // Log observations are routed to diagnostics by the callback.
                ObservationKind::Log => (),
                ObservationKind::VehicleAddress => report_address(inner, vin, &event.payload),
                ObservationKind::ConnectByAddress => {
                    set_connects_by_address(inner, event.value == 1);
                }
            }
        }
        let connected = inner.connected.load(Ordering::SeqCst);
        let now = clock.now();
        let (depart, can_connect, target) = {
            let mut proximity = lock(&inner.proximity);
            (
                proximity.tick(now, connected),
                proximity.can_connect(now),
                proximity.target,
            )
        };
        if let Some(_operation) = inner.operation.try_lock() {
            if depart {
                let _ = execute(session, Operation::Disconnect, command);
                emit(inner, vin, generation, PresenceEvent::Far, "", Status::Ok);
            }
            if !connected && can_connect {
                match execute(
                    session,
                    Operation::ConnectTarget {
                        domain: Domain::Vcsec,
                        target,
                    },
                    connect,
                ) {
                    Ok(result) if result.status == Status::Ok => {
                        inner.connected.store(true, Ordering::SeqCst);
                        lock(&inner.proximity).connected();
                        connected_at = Some(clock.now());
                        *lock(&inner.status_at) = None;
                        inside = false;
                        emit(inner, vin, generation, PresenceEvent::Near, "", Status::Ok);
                    }
                    result => {
                        let (status, error) = match result {
                            Ok(result) => (result.status, result.error),
                            Err(error) => (Status::Failed, error.to_string()),
                        };
                        let mut proximity = lock(&inner.proximity);
                        if status == Status::NotConnected {
                            proximity.link_dropped(clock.now());
                        } else {
                            proximity.failed(clock.now());
                        }
                        drop(proximity);
                        emit(inner, vin, generation, PresenceEvent::Error, &error, status);
                    }
                }
            }
            let poll_due = lock(&inner.status_at)
                .is_none_or(|at| clock.now().duration_since(at) >= Duration::from_secs(15));
            if inner.connected.load(Ordering::SeqCst) && poll_due {
                match execute(session, Operation::BodyControllerState, command) {
                    Ok(result) if result.status == Status::Ok => {
                        present = user_present(&result.payload);
                        *lock(&inner.status_at) = Some(clock.now());
                        *lock(&inner.body_status) = Some(BodyStatus {
                            vin,
                            generation,
                            json: String::from_utf8_lossy(&result.payload).into_owned(),
                        });
                        let _ = inner.ready.try_send(());
                        if connected_at.is_none() {
                            connected_at = Some(clock.now());
                        }
                    }
                    result => {
                        present = false;
                        *lock(&inner.status_at) = Some(clock.now());
                        if let Ok(result) = result {
                            if [
                                Status::Uncertain,
                                Status::Cancelled,
                                Status::TimedOut,
                                Status::NotConnected,
                            ]
                            .contains(&result.status)
                            {
                                inner.connected.store(false, Ordering::SeqCst);
                                connected_at = None;
                                inside = false;
                                again = true;
                                emit(
                                    inner,
                                    vin,
                                    generation,
                                    PresenceEvent::Disconnected,
                                    &result.error,
                                    result.status,
                                );
                            }
                        }
                    }
                }
            }
        }
        let status_at = *lock(&inner.status_at);
        if !inside
            && connected_at
                .zip(status_at)
                .is_some_and(|(connected, status)| {
                    crate::phone_key::inside(connected, status, clock.now(), present)
                })
        {
            inside = true;
            emit(
                inner,
                vin,
                generation,
                PresenceEvent::Inside,
                "",
                Status::Ok,
            );
        }
        let near = lock(&inner.proximity).near;
        let awake = lock(&inner.keep_awake).wanted(
            clock.now(),
            near,
            inner.connected.load(Ordering::SeqCst),
        );
        set_retry_awake(inner, awake);
        if std::mem::take(&mut again) {
            continue;
        }
        // Advertisements, link changes and stops wake the loop; the tick only
        // drives the time-based transitions (departure, retry backoff, status
        // polls), all of which have second-scale windows. Sleeping in 100 ms
        // slices woke the phone ten times a second for nothing.
        async_io::block_on(futures_lite::future::race(
            futures_lite::future::race(session.wait_observation(), async {
                let _ = inner.controller_wait.recv().await;
            }),
            async {
                clock.timer(CONTROLLER_TICK).await;
            },
        ));
    }
    inner.mode.store(false, Ordering::SeqCst);
}

/// Ends presence after its watcher failed; `Core` then restarts it.
fn end_failed_watch(
    inner: &Inner,
    session: &Session,
    vin: Vin,
    generation: u64,
    status: Status,
    error: &str,
) {
    emit(inner, vin, generation, PresenceEvent::Error, error, status);
    session.stop();
    emit(
        inner,
        vin,
        generation,
        PresenceEvent::Stopped,
        error,
        status,
    );
    inner.mode.store(false, Ordering::SeqCst);
}

/// Publishes how the radio waits for the car and, on a change, wakes `Core` so the
/// CPU lease thread re-evaluates.
fn set_connects_by_address(inner: &Inner, by_address: bool) {
    if inner.connects_by_address.swap(by_address, Ordering::SeqCst) == by_address {
        return;
    }
    crate::keylog::log(
        "presence",
        if by_address {
            "waiting for the car by address: the phone may sleep"
        } else {
            "no ConnectDevice (bluetoothd without -E): the phone stays awake"
        },
    );
    inner.wake_lease();
}

/// Publishes whether the phone must stay awake for a connection retry and,
/// on a change, wakes `Core` so the CPU lease thread re-evaluates.
fn set_retry_awake(inner: &Inner, awake: bool) {
    if inner.retry_awake.swap(awake, Ordering::SeqCst) == awake {
        return;
    }
    crate::keylog::log(
        "presence",
        if awake {
            "car near, key not connected: phone kept awake for retries"
        } else {
            "phone no longer kept awake for retries"
        },
    );
    inner.wake_lease();
}

/// Longest the presence controller sleeps without an event.
const CONTROLLER_TICK: Duration = Duration::from_secs(1);

enum MaintenanceWake {
    Diagnostic(String),
    Other,
}

/// Per-session housekeeping: writes Go diagnostics to the daily log, drains
/// raw observations while presence is off (an unread backlog would overflow
/// and fault the session), keeping only those the radio sends once per watcher, and
/// closes idle foreground links. While presence is on the controller consumes
/// the observations. Sleeps until a diagnostic, an observation
/// (presence off), an explicit wake or the idle deadline.
fn maintenance(inner: &Arc<Inner>, session: &Arc<Session>) {
    let mut lost = 0;
    while !inner.cancelled.load(Ordering::SeqCst) && !session.stopped() {
        while let Some(message) = session.poll_diagnostic() {
            crate::keylog::log("go", &message);
        }
        let current = session.lost_diagnostics();
        if current != lost {
            crate::keylog::log(
                "go",
                &format!(
                    "diagnostic queue overflow: {} records dropped",
                    current - lost
                ),
            );
            lost = current;
        }
        let presence = inner.mode.load(Ordering::SeqCst);
        if !presence {
            // Stale without presence, except what the radio reports once per
            // watcher: it can arrive right after `WatchStart`, when `mode` is
            // not set yet (`start_presence` sets it after `PassiveEntry`).
            while let Some(event) = session.poll_observation() {
                match event.kind {
                    ObservationKind::ConnectByAddress => {
                        set_connects_by_address(inner, event.value == 1);
                    }
                    ObservationKind::WatchFailed => {
                        *lock(&inner.watch_failed) = Some((event.status, event.error));
                        inner.wake_controller();
                    }
                    _ => (),
                }
            }
        }
        let last_command = *lock(&inner.last_command);
        let idle_at = last_command
            .filter(|_| !presence)
            .map(|at| at + IDLE_DISCONNECT);
        if idle_at.is_some_and(|at| Instant::now() >= at) {
            if let Some(_operation) = inner.operation.try_lock() {
                let _ = execute(session, Operation::Disconnect, Duration::from_secs(5));
                inner.connected.store(false, Ordering::SeqCst);
                *lock(&inner.last_command) = None;
                continue;
            }
        }
        let now = Instant::now();
        let deadline = idle_at
            .filter(|at| *at > now)
            .map_or(now + MAINTENANCE_SAFETY_WAKE, |at| {
                // A busy foreground operation defers the idle check briefly.
                at.min(now + MAINTENANCE_SAFETY_WAKE)
            })
            .max(now + Duration::from_millis(100));
        let wake = async_io::block_on(futures_lite::future::race(
            async {
                match session.diagnostic().await {
                    Ok(message) => MaintenanceWake::Diagnostic(message),
                    Err(_) => MaintenanceWake::Other,
                }
            },
            futures_lite::future::race(
                async {
                    let _ = inner.maintenance_wait.recv().await;
                    MaintenanceWake::Other
                },
                futures_lite::future::race(
                    async {
                        if presence {
                            std::future::pending::<()>().await;
                        }
                        session.wait_observation().await;
                        MaintenanceWake::Other
                    },
                    async {
                        async_io::Timer::at(deadline).await;
                        MaintenanceWake::Other
                    },
                ),
            ),
        ));
        if let MaintenanceWake::Diagnostic(message) = wake {
            crate::keylog::log("go", &message);
        }
    }
    while let Some(message) = session.poll_diagnostic() {
        crate::keylog::log("go", &message);
    }
}

#[cfg(test)]
impl ProtocolClient {
    /// Test-only: a client whose protocol library is already loaded (e.g. the
    /// in-process `tesla_ble::fake`), so no shared object is opened.
    pub(crate) fn with_library(library: Arc<tesla_ble::Library>) -> Self {
        let client = Self::new(PathBuf::from("/test-library-is-preloaded"));
        *client.inner.library.lock().unwrap() = Some(library);
        client
    }

    /// Test-only: sessions use the radio `make` builds (the fake bluetoothd),
    /// and presence runs on `clock`.
    #[cfg(feature = "runtime")]
    pub(crate) fn with_radio(
        library: Arc<tesla_ble::Library>,
        clock: Clock,
        make: crate::ble::MakeRadio,
    ) -> Self {
        let mut client = Self::with_library(library).on_clock(clock);
        Arc::get_mut(&mut client.inner)
            .expect("not shared yet")
            .make_radio = Some(make);
        client
    }

    /// Test-only: presence runs on `clock`.
    pub(crate) fn on_clock(mut self, clock: Clock) -> Self {
        Arc::get_mut(&mut self.inner).expect("not shared yet").clock = clock;
        self
    }

    pub(crate) fn session_for_test(&self) -> Option<Arc<Session>> {
        self.inner.current()
    }

    /// Presence as the radio model sees it.
    pub(crate) fn presence_probe(&self) -> PresenceProbe {
        let now = self.inner.clock.now();
        let proximity = lock(&self.inner.proximity);
        PresenceProbe {
            connected: self.inner.connected.load(Ordering::SeqCst),
            near: proximity.near,
            fresh_target: proximity.fresh_target(now),
            retry_due: proximity.retry_due(now),
            episode: lock(&self.inner.keep_awake).episode(now),
            connects_by_address: self.connects_by_address(),
            retry_awake: self.retry_awake(),
        }
    }

    /// Makes `deadline` pass, on a frozen clock, and wakes the controller.
    pub(crate) fn expire_for_test(&self, deadline: Deadline) {
        let now = self.inner.clock.now();
        let long_ago = now
            .checked_sub(Duration::from_hours(1))
            .expect("a frozen clock starts a day ahead");
        match deadline {
            Deadline::Target => {
                let mut proximity = lock(&self.inner.proximity);
                if proximity.target_at.is_some() {
                    proximity.target_at = Some(long_ago);
                }
            }
            Deadline::Retry => {
                let mut proximity = lock(&self.inner.proximity);
                if proximity.retry_at.is_some() {
                    proximity.retry_at = Some(now);
                }
            }
            Deadline::Departure => lock(&self.inner.proximity).set_last_seen(long_ago),
            Deadline::KeepAwake => lock(&self.inner.keep_awake).set_since(long_ago),
            Deadline::StatusPoll => {
                let mut status_at = lock(&self.inner.status_at);
                if status_at.is_some() {
                    *status_at = Some(long_ago);
                }
            }
        }
        self.inner.wake_controller();
    }

    /// Test-only: publish a phone-key event as the controller would.
    pub(crate) fn emit_for_test(
        &self,
        vin: Vin,
        kind: PresenceEvent,
        error: &str,
        bluetooth_off: bool,
    ) {
        emit(
            &self.inner,
            vin,
            self.generation(),
            kind,
            error,
            if bluetooth_off {
                Status::BluetoothOff
            } else {
                Status::Ok
            },
        );
    }

    /// Test-only views for the model replay (`core/replay_tests.rs`).
    pub(crate) fn mode_for_test(&self) -> bool {
        self.inner.mode.load(Ordering::SeqCst)
    }

    /// Whether the slot holds a session, and if so whether it is alive.
    pub(crate) fn slot_for_test(&self) -> Option<bool> {
        self.inner
            .session
            .lock()
            .unwrap()
            .as_ref()
            .map(|(_, _, session)| !session.stopped() && !session.faulted())
    }

    pub(crate) fn controller_running_for_test(&self) -> bool {
        self.controller
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|controller| !controller.is_finished())
    }

    /// The generation of the queued terminal event, 0 if none.
    pub(crate) fn terminal_for_test(&self) -> u64 {
        self.inner
            .terminal
            .lock()
            .unwrap()
            .as_ref()
            .map_or(0, |event| event.generation)
    }
}

/// The presence controller's state, for the radio model replay.
#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub(crate) struct PresenceProbe {
    pub connected: bool,
    pub near: bool,
    pub fresh_target: bool,
    pub retry_due: bool,
    /// `RetryAwake`: "off", "on" or "spent".
    pub episode: &'static str,
    pub connects_by_address: bool,
    pub retry_awake: bool,
}

/// A deadline of the presence controller.
#[cfg(test)]
#[derive(Clone, Copy, Debug)]
pub(crate) enum Deadline {
    /// The target is too old to connect to.
    Target,
    /// The connection retry is due.
    Retry,
    /// The car was not heard for 15 s.
    Departure,
    /// `RetryAwake`'s cap ran out.
    KeepAwake,
    /// The next status poll is due.
    StatusPoll,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reported_vehicle_address_is_kept_once_and_validated() {
        let vin = crate::ids::vin("5YJ3E1EA7KF000001");
        let reported = |address: &str| VehicleAddress {
            vin,
            address: crate::ids::address(address),
        };
        let client = ProtocolClient::new(PathBuf::from("/unused"));
        client.set_vehicle_address(Some(vin), Some(crate::ids::address("C0:FF:EE:12:34:56")));
        report_address(&client.inner, vin, b"not an address");
        assert_eq!(client.take_reported_address(), None);
        report_address(&client.inner, vin, b"C0:FF:EE:12:34:56");
        assert_eq!(client.take_reported_address(), None, "unchanged address");
        // A session still running for the previous car after a VIN change.
        report_address(
            &client.inner,
            crate::ids::vin("5YJ3E1EA7KF000002"),
            b"C0:FF:EE:12:34:58",
        );
        assert_eq!(client.take_reported_address(), None, "another VIN");
        report_address(&client.inner, vin, b"C0:FF:EE:12:34:57");
        assert_eq!(
            client.take_reported_address(),
            Some(reported("C0:FF:EE:12:34:57"))
        );
        assert_eq!(client.take_reported_address(), None, "taken once");
        client.restore_reported_address(reported("C0:FF:EE:12:34:57"));
        assert!(client.take_reported_address().is_some(), "put back");
        assert_eq!(
            *client.inner.vehicle_address.lock().unwrap(),
            (Some(vin), Some(crate::ids::address("C0:FF:EE:12:34:57")))
        );
    }

    /// The radio reports how it waits for the car right after `WatchStart`, while
    /// presence is not marked running until `PassiveEntry` completes. The
    /// maintenance thread drains observations in that window and must keep
    /// the report: it comes once, so losing it held the CPU lease for as
    /// long as the app ran (user report, 0.5.0 to 0.5.3).
    #[cfg_attr(
        miri,
        ignore = "async-io timers need timerfd, which Miri cannot emulate"
    )]
    #[test]
    fn wait_mode_reported_before_presence_runs_is_kept() {
        use crate::tesla_ble::fake;
        let text = "5YJ3E1EA0PF499997";
        let vin = crate::ids::vin(text);
        let key = PrivateKey::generate();
        let client = ProtocolClient::with_library(fake::library());
        // The session and its maintenance thread are up, presence is not.
        fake::script(
            text,
            fake::Script {
                statuses: [(fake::PASSIVE_ENTRY, (fake::FAILED, "not yet".into()))].into(),
                ..fake::Script::default()
            },
        );
        assert!(client.start_presence(vin, &key, 1, 1).is_err());
        fake::observe_value(text, fake::ObservationKind::ConnectByAddress, 1);
        let deadline = Instant::now() + Duration::from_secs(3);
        // The flag is set last, so taking it leaves none behind for the
        // assertion after the start.
        while !client.take_wait_mode_changed() {
            assert!(Instant::now() < deadline, "the report was dropped");
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!client.connects_by_address(), "presence is not running");

        fake::script(text, fake::Script::default());
        client.start_presence(vin, &key, 1, 1).unwrap();
        assert!(client.connects_by_address(), "the phone may sleep");
        assert!(
            client.take_wait_mode_changed(),
            "the lease is re-evaluated once presence runs"
        );
        client.stop_presence().unwrap();
        assert!(
            !client.inner.connects_by_address.load(Ordering::SeqCst),
            "the next watcher has not reported yet"
        );
    }

    /// A session replaced without `WatchStop` leaves its report behind; it
    /// says nothing about the next one (bluetoothd may have lost `-E`).
    #[cfg_attr(
        miri,
        ignore = "async-io timers need timerfd, which Miri cannot emulate"
    )]
    #[test]
    fn wait_mode_is_not_carried_into_the_next_session() {
        use crate::tesla_ble::fake;
        let text = "5YJ3E1EA0PF499996";
        let vin = crate::ids::vin(text);
        let key = PrivateKey::generate();
        let client = ProtocolClient::with_library(fake::library());
        client.start_presence(vin, &key, 1, 1).unwrap();
        fake::observe_value(text, fake::ObservationKind::ConnectByAddress, 1);
        let deadline = Instant::now() + Duration::from_secs(3);
        while !client.connects_by_address() {
            assert!(Instant::now() < deadline, "the report was dropped");
            thread::sleep(Duration::from_millis(5));
        }
        // The session ends by itself: no invalidate, no WatchStop.
        fake::stop_sessions(text);
        client.start_presence(vin, &key, 1, 1).unwrap();
        assert!(!client.connects_by_address(), "nothing was reported yet");
        client.stop_presence().unwrap();
    }

    /// A failed watcher is reported once and ends. `PassiveEntry` then
    /// succeeds without one, so a failure drained before presence counts as
    /// running must fail the start: otherwise nothing scans and nothing
    /// retries.
    #[cfg_attr(
        miri,
        ignore = "async-io timers need timerfd, which Miri cannot emulate"
    )]
    #[test]
    fn watcher_failure_during_start_fails_the_start() {
        use crate::tesla_ble::fake;
        let text = "5YJ3E1EA0PF499995";
        let vin = crate::ids::vin(text);
        let key = PrivateKey::generate();
        let client = ProtocolClient::with_library(fake::library());
        fake::script(
            text,
            fake::Script {
                hold: vec![fake::PASSIVE_ENTRY],
                ..fake::Script::default()
            },
        );
        let result = thread::scope(|scope| {
            let start = scope.spawn(|| client.start_presence(vin, &key, 5, 5));
            let deadline = Instant::now() + Duration::from_secs(3);
            while fake::held(text) == 0 {
                assert!(Instant::now() < deadline, "PassiveEntry not submitted");
                thread::sleep(Duration::from_millis(5));
            }
            fake::observe(
                text,
                fake::ObservationKind::WatchFailed,
                fake::BLUETOOTH_OFF,
            );
            while client.inner.watch_failed.lock().unwrap().is_none() {
                assert!(Instant::now() < deadline, "the failure was dropped");
                thread::sleep(Duration::from_millis(5));
            }
            fake::release(text);
            start.join().unwrap()
        });
        assert!(
            matches!(result, Err(SessionError::BluetoothOff(_))),
            "{result:?}"
        );
        assert!(!client.is_presence_active());
        assert!(!client.is_alive(), "the retry starts on a new session");

        // The failure belongs to that start only.
        fake::script(text, fake::Script::default());
        client.start_presence(vin, &key, 1, 1).unwrap();
        assert!(client.is_presence_active());
        client.stop_presence().unwrap();
    }

    /// The maintenance thread can take the failure off the queue before
    /// presence runs and record it only after the start has checked.
    #[cfg_attr(
        miri,
        ignore = "async-io timers need timerfd, which Miri cannot emulate"
    )]
    #[test]
    fn watcher_failure_recorded_after_the_start_ends_presence() {
        use crate::tesla_ble::fake;
        let vin = crate::ids::vin("5YJ3E1EA0PF499994");
        let client = ProtocolClient::with_library(fake::library());
        client
            .start_presence(vin, &PrivateKey::generate(), 1, 1)
            .unwrap();
        *client.inner.watch_failed.lock().unwrap() = Some((Status::Failed, "radio".into()));
        client.inner.wake_controller();
        let deadline = Instant::now() + Duration::from_secs(3);
        while client.terminal_for_test() == 0 {
            assert!(Instant::now() < deadline, "no stopped event for Core");
            thread::sleep(Duration::from_millis(5));
        }
        client.join_controller();
        assert!(!client.is_presence_active());
    }

    /// Links at the edge of range drop within a second, many times in a row.
    /// They must not lengthen the retry delay: in a field test (0.5.4) it had
    /// grown to 60 s when the driver reached the car with the link up.
    #[cfg_attr(
        miri,
        ignore = "async-io timers need timerfd, which Miri cannot emulate"
    )]
    #[test]
    fn dropped_links_are_retried_at_a_steady_pace() {
        use crate::tesla_ble::fake;
        let text = "5YJ3E1EA0PF499993";
        let client = ProtocolClient::with_library(fake::library());
        fake::script(
            text,
            fake::Script {
                statuses: [(fake::CONNECT, (fake::NOT_CONNECTED, "link dropped".into()))].into(),
                ..fake::Script::default()
            },
        );
        client
            .start_presence(crate::ids::vin(text), &PrivateKey::generate(), 1, 1)
            .unwrap();
        let attempts = || {
            fake::submitted(text)
                .iter()
                .filter(|operation| **operation == fake::CONNECT)
                .count()
        };
        // At 0, 1, 2 and 3 s; the growing delay would reach the fourth at 7 s.
        let deadline = Instant::now() + Duration::from_secs(6);
        while attempts() < 4 {
            assert!(Instant::now() < deadline, "{} attempts", attempts());
            fake::observe_target(text, fake::ObservationKind::Advertisement, 0, 7, 0);
            thread::sleep(Duration::from_millis(50));
        }
        // The car is no longer heard: no attempts on the link that is gone,
        // each of which would cancel the pending connection.
        thread::sleep(Duration::from_millis(1500));
        let before = attempts();
        thread::sleep(Duration::from_millis(2500));
        assert_eq!(attempts(), before, "retried without a link");
        client.stop_presence().unwrap();
    }

    /// Connect operations submitted so far for `vin`.
    fn connects(vin: &str) -> usize {
        crate::tesla_ble::fake::submitted(vin)
            .iter()
            .filter(|operation| **operation == crate::tesla_ble::fake::CONNECT)
            .count()
    }

    fn eventually(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !done() {
            assert!(Instant::now() < deadline, "no {what}");
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// Retrying on what was heard before the link was lost paused the
    /// watcher just as the link's end resumed it (radio model replay).
    #[cfg_attr(
        miri,
        ignore = "async-io timers need timerfd, which Miri cannot emulate"
    )]
    #[test]
    fn a_lost_link_takes_its_target_with_it() {
        use crate::tesla_ble::fake;
        let text = "5YJ3E1EA0PF499971";
        // Frozen: the target stays fresh, and the tick never comes.
        let client = ProtocolClient::with_library(fake::library()).on_clock(Clock::frozen());
        fake::script(text, fake::Script::default());
        client
            .start_presence(crate::ids::vin(text), &PrivateKey::generate(), 1, 1)
            .unwrap();
        fake::observe_target(text, fake::ObservationKind::Advertisement, 0, 7, 0);
        eventually("connection", || client.presence_probe().connected);
        fake::observe(
            text,
            fake::ObservationKind::Disconnected,
            fake::NOT_CONNECTED,
        );
        eventually("loss", || !client.presence_probe().connected);
        thread::sleep(Duration::from_millis(200));
        assert_eq!(connects(text), 1, "retried on the lost link's target");
        assert!(!client.presence_probe().fresh_target);
        // The next report is connected to.
        fake::observe_target(text, fake::ObservationKind::Advertisement, 0, 8, 0);
        eventually("reconnection", || connects(text) == 2);
        client.stop_presence().unwrap();
    }

    /// The reconnection waited for the next tick, a timer that stops in
    /// suspend (radio model replay).
    #[cfg_attr(
        miri,
        ignore = "async-io timers need timerfd, which Miri cannot emulate"
    )]
    #[test]
    fn a_failed_status_poll_is_followed_by_a_reconnection_at_once() {
        use crate::tesla_ble::fake;
        let text = "5YJ3E1EA0PF499972";
        let client = ProtocolClient::with_library(fake::library()).on_clock(Clock::frozen());
        let timed_out = fake::Planned {
            status: fake::TIMED_OUT,
            error: "no answer".into(),
            close: None,
        };
        fake::script(
            text,
            fake::Script {
                planned: [(fake::BODY_CONTROLLER_STATE, [timed_out].into())].into(),
                ..fake::Script::default()
            },
        );
        client
            .start_presence(crate::ids::vin(text), &PrivateKey::generate(), 1, 1)
            .unwrap();
        fake::observe_target(text, fake::ObservationKind::Advertisement, 0, 7, 0);
        // On a frozen clock only the controller's own next pass can do it.
        eventually("reconnection", || connects(text) == 2);
        eventually("connection", || client.presence_probe().connected);
        client.stop_presence().unwrap();
    }

    /// The dashboard shows the phone key's status polls instead of asking
    /// for the same reading itself.
    #[cfg_attr(
        miri,
        ignore = "async-io timers need timerfd, which Miri cannot emulate"
    )]
    #[test]
    fn a_status_poll_reading_is_kept_for_the_dashboard() {
        use crate::tesla_ble::fake;
        let text = "5YJ3E1EA0PF499973";
        let client = ProtocolClient::with_library(fake::library()).on_clock(Clock::frozen());
        client
            .start_presence(crate::ids::vin(text), &PrivateKey::generate(), 1, 1)
            .unwrap();
        assert!(client.take_body_status().is_none(), "nothing read yet");
        fake::observe_target(text, fake::ObservationKind::Advertisement, 0, 7, 0);
        let taken = std::cell::RefCell::new(None);
        eventually("a reading", || {
            *taken.borrow_mut() = client.take_body_status();
            taken.borrow().is_some()
        });
        let status = taken.into_inner().unwrap();
        assert_eq!(status.vin, crate::ids::vin(text));
        assert!(client.take_body_status().is_none(), "handed over once");
        client.stop_presence().unwrap();
    }

    #[test]
    fn presence_payload_validates_protocol_enum_and_decodes_escapes() {
        let plain =
            br#"{"userPresence":"VEHICLE_USER_PRESENCE_PRESENT","ignored":{"nested":[1,true]}}"#;
        assert!(user_present(plain));

        let escaped = br#"{"userPresence":"VEHICLE_USER_PRESENCE_\u0050RESENT"}"#;
        assert!(user_present(escaped));

        for (name, expected) in [
            ("VEHICLE_USER_PRESENCE_UNKNOWN", UserPresence::Unknown),
            (
                "VEHICLE_USER_PRESENCE_NOT_PRESENT",
                UserPresence::NotPresent,
            ),
            ("VEHICLE_USER_PRESENCE_PRESENT", UserPresence::Present),
        ] {
            let payload = format!(r#"{{"userPresence":"{name}"}}"#);
            let state: BodyControllerState = serde_json::from_str(&payload).unwrap();
            assert_eq!(state.user_presence, expected);
        }
        assert!(
            serde_json::from_str::<BodyControllerState>(r#"{"userPresence":"UNKNOWN"}"#).is_err()
        );
    }

    #[test]
    fn absent_or_invalid_presence_is_not_present() {
        for payload in [
            "{}",
            r#"{"userPresence":null}"#,
            r#"{"userPresence":42}"#,
            r#"{"userPresence":{"unexpected":true}}"#,
            r#"{"userPresence":"VEHICLE_USER_PRESENCE_NOT_PRESENT"}"#,
            r#"{"userPresence":"VEHICLE_USER_PRESENCE_UNKNOWN"}"#,
            r#"{"userPresence":"UNKNOWN"}"#,
            r#"{"userPresence":"VEHICLE_USER_PRESENCE_PRESENT","broken":}"#,
            "null",
            "[]",
        ] {
            assert!(!user_present(payload.as_bytes()), "{payload}");
        }
    }

    #[test]
    fn terminal_state_is_not_lost_in_an_observation_storm() {
        let client = ProtocolClient::new(PathBuf::from("/unused"));
        for _ in 0..200 {
            emit(
                &client.inner,
                crate::ids::vin("5YJ3E1EA7KF000009"),
                1,
                PresenceEvent::AuthOk,
                "",
                Status::Ok,
            );
        }
        emit(
            &client.inner,
            crate::ids::vin("5YJ3E1EA7KF000009"),
            1,
            PresenceEvent::Stopped,
            "bug",
            Status::InternalBug,
        );
        for _ in 0..200 {
            emit(
                &client.inner,
                crate::ids::vin("5YJ3E1EA7KF000009"),
                1,
                PresenceEvent::Error,
                "radio",
                Status::Failed,
            );
        }
        assert_eq!(client.poll_event().unwrap().kind, PresenceEvent::Stopped);
        assert_eq!(client.inner.events.lock().unwrap().len(), 1);
    }

    #[test]
    fn pairing_rejects_a_stale_public_half_before_loading_go_or_touching_ble() {
        let directory = tempfile::tempdir().unwrap();
        let private = directory.path().join("private_key.pem");
        let public = directory.path().join("public_key.pem");
        let key = crate::keys::write_legacy_files(&private, &public);
        let other_private = directory.path().join("other_private.pem");
        let other_public = directory.path().join("other_public.pem");
        crate::keys::write_legacy_files(&other_private, &other_public);
        let client = ProtocolClient::new(PathBuf::from("/must-not-load"));
        let error = client
            .pair(
                &other_public,
                crate::ids::vin("5YJ3E1EA7KF000001"),
                &key,
                20,
                5,
            )
            .err()
            .unwrap();
        assert!(error.to_string().contains("does not match"));
        assert!(client.inner.library.lock().unwrap().is_none());
    }

    #[test]
    #[ignore = "requires the built Go shared library"]
    fn real_library_uses_rust_persisted_keys_and_invalidates_without_children() {
        let path = std::env::var_os("TESLA_BLE_TEST_LIBRARY").expect("TESLA_BLE_TEST_LIBRARY");
        let directory = tempfile::tempdir().unwrap();
        let client = ProtocolClient::new(path.into());
        let private = directory.path().join("private_key.pem");
        let public = directory.path().join("public_key.pem");
        let key = crate::keys::write_legacy_files(&private, &public);
        let session = client
            .ensure(crate::ids::vin("5YJ3E1EA7KF000001"), &key)
            .unwrap();
        let result = execute(&session, Operation::PublicKey, Duration::from_secs(1)).unwrap();
        assert_eq!(result.status, Status::Ok);
        assert_eq!(result.payload, crate::keys::public_bytes(&public).unwrap());
        let generation = client.generation();
        client.invalidate();
        assert!(session.stopped());
        assert!(client.generation() > generation);
        assert!(!client.is_alive());
        drop(session);
        drop(client);
    }
}
