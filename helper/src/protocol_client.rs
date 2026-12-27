//! Rust-owned phone-key controller and operation orchestration on top of the
//! in-process Go protocol library (`tesla_ble`).
use crate::keys::PrivateKey;
use crate::rt;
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
    time::{Duration, Instant},
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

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
async fn execute(
    session: &Session,
    operation: Operation,
    timeout: Duration,
) -> Result<tesla_ble::Outcome, SessionError> {
    session.execute(operation, timeout).await.map_err(failure)
}
/// Ends `session` and waits for its cleanup: the car disconnected, then Go's
/// session destroyed, once nothing else holds it. Destroy blocks until Go's
/// callbacks have returned: the worker hands its other tasks over meanwhile.
/// A resume starts the next session right after: a late disconnect of the old
/// link dropped the new one's.
async fn close(session: Arc<Session>) {
    session.stop();
    session.close().await;
    rt::blocking(move || drop(session));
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

/// How long to wait, in seconds as configured: for a connection, and for a
/// command's answer. Together, so the two cannot be swapped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Timeouts {
    pub(crate) connect: i32,
    pub(crate) command: i32,
}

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
    /// `wait_mode_changed` tells `Core` to let the CPU lease task
    /// re-evaluate either.
    connects_by_address: AtomicBool,
    retry_awake: AtomicBool,
    wait_mode_changed: AtomicBool,
    /// A watcher failure the maintenance task drained. It is reported once
    /// and the watcher is gone, so it must end the start in progress or, if
    /// presence began running meanwhile, the controller.
    watch_failed: Mutex<Option<WatchFailure>>,
    /// Loaded on first use, then for the process's lifetime.
    library: tokio::sync::OnceCell<Arc<tesla_ble::Library>>,
    /// Only ever held briefly: blocking teardown happens after the session
    /// was taken out, so `cancel` (GUI thread) never waits for Go.
    session: Mutex<Slot>,
    operation: tokio::sync::Mutex<()>,
    /// The last internet link's number (`tesla_ble::INTERNET_LINK` apart).
    #[cfg(feature = "runtime")]
    internet_links: AtomicU64,
    generation: AtomicU64,
    mode: AtomicBool,
    /// Permanent: set by `cancel`, never cleared.
    cancelled: CancellationToken,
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
    /// Wakes the runtime for new events; one stored wake-up at most.
    ready: Notify,
    /// Wakes the maintenance task to recompute its deadline.
    maintenance_wake: Notify,
    /// Wakes the presence controller so a stop does not wait for its tick.
    controller_wake: Notify,
    #[cfg(all(test, feature = "runtime"))]
    make_radio: Option<crate::ble::MakeRadio>,
}

impl Inner {
    fn wake_maintenance(&self) {
        self.maintenance_wake.notify_one();
    }
    /// Has `Core` wake the CPU lease task to re-evaluate the lease.
    fn wake_lease(&self) {
        self.wait_mode_changed.store(true, Ordering::SeqCst);
        self.ready.notify_one();
    }
    fn take_watch_failed(&self) -> Option<WatchFailure> {
        lock(&self.watch_failed).take()
    }
    fn wake_controller(&self) {
        self.controller_wake.notify_one();
    }
    fn current(&self) -> Option<Arc<Session>> {
        lock(&self.session)
            .as_ref()
            .map(|(_, _, session)| Arc::clone(session))
    }
}

pub(crate) struct ProtocolClient {
    inner: Arc<Inner>,
    controller: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Held while a session is replaced, across its waits.
    maintenance: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl ProtocolClient {
    pub fn new(path: PathBuf) -> Self {
        Self {
            inner: Arc::new(Inner {
                path,
                vehicle_address: Mutex::new((None, None)),
                reported_address: Mutex::new(None),
                connects_by_address: AtomicBool::new(false),
                retry_awake: AtomicBool::new(false),
                wait_mode_changed: AtomicBool::new(false),
                watch_failed: Mutex::new(None),
                library: tokio::sync::OnceCell::new(),
                session: Mutex::new(None),
                operation: tokio::sync::Mutex::new(()),
                #[cfg(feature = "runtime")]
                internet_links: AtomicU64::new(0),
                generation: AtomicU64::new(1),
                mode: AtomicBool::new(false),
                cancelled: CancellationToken::new(),
                connected: AtomicBool::new(false),
                clock: Clock::Real,
                proximity: Mutex::new(Proximity::default()),
                keep_awake: Mutex::new(RetryAwake::default()),
                status_at: Mutex::new(None),
                body_status: Mutex::new(None),
                last_command: Mutex::new(None),
                events: Mutex::new(VecDeque::new()),
                terminal: Mutex::new(None),
                ready: Notify::new(),
                maintenance_wake: Notify::new(),
                controller_wake: Notify::new(),
                #[cfg(all(test, feature = "runtime"))]
                make_radio: None,
            }),
            controller: Mutex::new(None),
            maintenance: tokio::sync::Mutex::new(None),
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
    /// The latest reading of the connected phone key's status poll, once.
    pub(crate) fn take_body_status(&self) -> Option<BodyStatus> {
        lock(&self.inner.body_status).take()
    }
    /// A newly reported vehicle address and its VIN, once.
    pub(crate) fn take_reported_address(&self) -> Option<VehicleAddress> {
        lock(&self.inner.reported_address).take()
    }
    /// Puts back a reported address `Core` could not save yet.
    pub(crate) fn restore_reported_address(&self, reported: VehicleAddress) {
        lock(&self.inner.reported_address).get_or_insert(reported);
    }
    async fn ensure(&self, vin: Vin, key: &PrivateKey) -> Result<Arc<Session>, SessionError> {
        if self.inner.cancelled.is_cancelled() {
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
        let mut worker = self.maintenance.lock().await;
        join(worker.take()).await;
        if let Some((_, _, session)) = old {
            // A controller still running holds the old session too: the stop
            // ends its loop.
            self.inner.wake_controller();
            self.join_controller().await;
            close(session).await;
        }
        let library = self
            .inner
            .library
            .get_or_try_init(|| async {
                // dlopen starts the Go runtime: blocking.
                // SAFETY: app-owned fixed library path, never supplied through UI.
                rt::blocking(|| unsafe { tesla_ble::Library::load(&self.inner.path) })
                    .map_err(failure)
            })
            .await
            .map(Arc::clone)?;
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
        // `cancel` may have run while the old session closed, and found the
        // slot empty. It cancels before it takes the slot: either it saw this
        // session and stopped it, or this sees the cancellation.
        if self.inner.cancelled.is_cancelled() {
            session.stop();
            return Err(SessionError::Cancelled);
        }
        self.inner.connected.store(false, Ordering::SeqCst);
        // The old session's report says nothing about this one. Not reset in
        // `start_presence`: a watcher already running does not report again.
        self.inner
            .connects_by_address
            .store(false, Ordering::SeqCst);
        let inner = Arc::clone(&self.inner);
        let session_for_worker = Arc::clone(&session);
        *worker = Some(rt::spawn(async move {
            maintenance(&inner, &session_for_worker).await;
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
    /// Whether [`Self::cancel`] ended it for good.
    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.is_cancelled()
    }
    /// Permanent shutdown. Non-blocking: safe on the GUI thread.
    pub fn cancel(&self) {
        self.inner.cancelled.cancel();
        self.inner.mode.store(false, Ordering::SeqCst);
        if let Some((_, _, session)) = &*lock(&self.inner.session) {
            // Stop is non-blocking; the slot lock is never held across teardown.
            session.stop();
        }
        self.inner.ready.notify_one();
        self.inner.wake_maintenance();
        self.inner.wake_controller();
    }
    pub async fn invalidate(&self) {
        self.inner.mode.store(false, Ordering::SeqCst);
        self.inner.wake_controller();
        if let Some((_, _, session)) = &*lock(&self.inner.session) {
            session.stop();
        }
        self.join_controller().await;
        let maintenance = self.maintenance.lock().await.take();
        join(maintenance).await;
        let _operation = self.inner.operation.lock().await;
        let old = lock(&self.inner.session).take();
        // With the slot lock already released.
        if let Some((_, _, session)) = old {
            close(session).await;
        }
        self.inner.generation.fetch_add(1, Ordering::SeqCst);
        self.inner.connected.store(false, Ordering::SeqCst);
        self.clear_events();
        *lock(&self.inner.proximity) = Proximity::default();
    }
    async fn join_controller(&self) {
        let controller = lock(&self.controller).take();
        join(controller).await;
    }
    pub async fn start_presence(
        &self,
        vin: Vin,
        key: &PrivateKey,
        timeouts: Timeouts,
    ) -> Result<(), SessionError> {
        if self.is_presence_active() {
            return Ok(());
        }
        self.join_controller().await;
        let session = self.ensure(vin, key).await?;
        let _operation = self.inner.operation.lock().await;
        // A failure of an earlier watcher does not concern this start.
        let _ = self.inner.take_watch_failed();
        let result = execute(&session, Operation::WatchStart, seconds(timeouts.connect)).await?;
        if result.status != Status::Ok {
            return Err(rejected(result));
        }
        let result = execute(
            &session,
            Operation::PassiveEntry(true),
            seconds(timeouts.command),
        )
        .await?;
        if result.status != Status::Ok {
            return Err(rejected(result));
        }
        if let Some(failure) = self.inner.take_watch_failed() {
            // The watcher is gone, and `PassiveEntry` was accepted without
            // one: nothing scans. Stop the session so the retry starts clean.
            session.stop();
            return Err(typed_error(failure.status, failure.error));
        }
        self.inner.mode.store(true, Ordering::SeqCst);
        // The maintenance task must stop competing for observations: one it
        // takes the wake for would wait for the controller's next tick.
        self.inner.wake_maintenance();
        // `connects_by_address` counts only from here on: without this the
        // lease was released at its next renewal, up to 15 s later.
        self.inner.wake_lease();
        // Drop a wake left over from an earlier stop.
        rt::take_permit(&self.inner.controller_wake);
        let inner = Arc::clone(&self.inner);
        let generation = self.generation();
        *lock(&self.controller) = Some(rt::spawn(async move {
            controller(
                &inner,
                &session,
                vin,
                generation,
                seconds(timeouts.connect),
                seconds(timeouts.command),
            )
            .await;
            set_retry_awake(&inner, false);
        }));
        Ok(())
    }
    pub async fn stop_presence(&self) -> Result<(), SessionError> {
        self.inner.mode.store(false, Ordering::SeqCst);
        self.inner.wake_maintenance();
        self.inner.wake_controller();
        let session = self.inner.current();
        // Cancelled until the controller has ended: an operation it submits
        // just after a first cancel (a connect, waiting out its whole limit)
        // is cancelled too.
        let controller = lock(&self.controller).take();
        if let Some(mut controller) = controller {
            loop {
                if let Some(session) = &session {
                    session.cancel_operations();
                }
                tokio::select! {
                    _ = &mut controller => break,
                    () = tokio::time::sleep(Duration::from_millis(100)) => {}
                }
            }
        }
        let _operation = self.inner.operation.lock().await;
        if let Some(session) = session.filter(|session| !session.stopped()) {
            for operation in [
                Operation::PassiveEntry(false),
                Operation::WatchStop,
                Operation::Disconnect,
            ] {
                let result = execute(&session, operation, Duration::from_secs(5)).await?;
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
    /// Whether a link to the car is up now.
    pub(crate) fn is_connected(&self) -> bool {
        self.inner.connected.load(Ordering::SeqCst)
    }

    pub async fn run(
        &self,
        cmd: Command,
        operation: Operation,
        vin: Vin,
        key: &PrivateKey,
        timeouts: Timeouts,
    ) -> Result<RunOutcome, SessionError> {
        if cmd == Command::AddKeyRequest {
            let public = enrollment_key(&operation)
                .ok_or_else(|| failure("add-key-request requires a public key"))?;
            let restart = self.is_presence_active();
            let result = self.enroll(operation, &public, vin, key, timeouts).await;
            if restart && !self.inner.cancelled.is_cancelled() {
                match self.start_presence(vin, key, timeouts).await {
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
            timeouts,
        )
        .await
    }
    /// Executes `cmd` on a new internet link, which `serve` carries through
    /// Tesla's servers (`fleet::serve_link`) until the library closes it.
    /// Leaves the Bluetooth link's state alone: the phone key is not
    /// connected, else the command would go over Bluetooth.
    #[cfg(feature = "runtime")]
    pub(crate) async fn run_over_internet<Serve, Served>(
        &self,
        cmd: Command,
        operation: Operation,
        vin: Vin,
        key: &PrivateKey,
        timeouts: Timeouts,
        serve: Serve,
    ) -> Result<RunOutcome, SessionError>
    where
        Serve: FnOnce(Arc<tesla_ble::Session>, u64) -> Served,
        Served: std::future::Future<Output = ()> + Send + 'static,
    {
        let _operation = self.inner.operation.lock().await;
        let session = self.ensure(vin, key).await?;
        // A vehicle session left on a Bluetooth link would take the command:
        // end it, so the next connect uses the internet link.
        execute(&session, Operation::Disconnect, Duration::from_secs(5)).await?;
        let link = tesla_ble::INTERNET_LINK
            | (self.inner.internet_links.fetch_add(1, Ordering::SeqCst) + 1);
        let protocol = session.protocol();
        protocol.link_open(link);
        let server = rt::spawn(serve(Arc::clone(&protocol), link));
        let result = async {
            let connected = execute(
                &session,
                Operation::Connect(crate::protocol_commands::domain(cmd)),
                seconds(timeouts.connect),
            )
            .await?;
            if connected.status != Status::Ok {
                return Ok(outcome(connected));
            }
            Ok(outcome(
                execute(&session, operation, seconds(timeouts.command)).await?,
            ))
        }
        .await;
        // Never left for a Bluetooth command to reuse.
        let _ = execute(&session, Operation::Disconnect, Duration::from_secs(5)).await;
        protocol.link_down(link);
        server.abort();
        result
    }

    /// Executes one operation on a link authenticated for `domain`.
    pub async fn execute_in(
        &self,
        domain: Domain,
        operation: Operation,
        vin: Vin,
        key: &PrivateKey,
        timeouts: Timeouts,
    ) -> Result<RunOutcome, SessionError> {
        let _operation = self.inner.operation.lock().await;
        let session = self.ensure(vin, key).await?;
        if self.inner.mode.load(Ordering::SeqCst)
            && !self.inner.connected.load(Ordering::SeqCst)
            && !lock(&self.inner.proximity).can_connect(self.inner.clock.now())
        {
            return Err(failure(
                "vehicle not nearby; wait for phone key to connect and retry",
            ));
        }
        let result = execute(
            &session,
            Operation::Connect(domain),
            seconds(timeouts.connect),
        )
        .await?;
        if result.status != Status::Ok {
            self.inner.connected.store(false, Ordering::SeqCst);
            return Ok(outcome(result));
        }
        self.inner.connected.store(true, Ordering::SeqCst);
        let result = execute(&session, operation, seconds(timeouts.command)).await?;
        if result.status.may_have_lost_link() {
            self.inner.connected.store(false, Ordering::SeqCst);
        }
        *lock(&self.inner.last_command) = Some(Instant::now());
        self.inner.wake_maintenance();
        Ok(outcome(result))
    }
    /// Enrolls this phone's own key as an owner phone key. The public file must
    /// belong to `key`, so an interrupted key rotation can never enroll a stale
    /// public half.
    pub async fn pair(
        &self,
        public_key: &Path,
        vin: Vin,
        key: &PrivateKey,
        timeouts: Timeouts,
    ) -> Result<RunOutcome, SessionError> {
        let args = [
            public_key.to_string_lossy().into_owned(),
            "owner".into(),
            "android_device".into(),
        ];
        // Reads the key file: once, and not on a worker's time.
        let request =
            rt::blocking(|| crate::protocol_commands::parse(Command::AddKeyRequest, &args))
                .map_err(failure)?;
        let public = enrollment_key(&request).ok_or_else(|| failure("no public key"))?;
        if public != key.public_point() {
            return Err(failure("pairing public key does not match private key"));
        }
        self.enroll(request, &public, vin, key, timeouts).await
    }
    async fn enroll(
        &self,
        request: Operation,
        public: &[u8],
        vin: Vin,
        key: &PrivateKey,
        timeouts: Timeouts,
    ) -> Result<RunOutcome, SessionError> {
        self.stop_presence().await?;
        let _operation = self.inner.operation.lock().await;
        let session = self.ensure(vin, key).await?;
        let result =
            Self::enroll_on(&session, &self.inner.cancelled, request, public, timeouts).await;
        // Never retain a connection established for unauthenticated enrollment,
        // regardless of rejection, deadline, cancellation or verification result.
        if !session.stopped() {
            let _ = execute(&session, Operation::Disconnect, Duration::from_secs(5)).await;
        }
        result
    }
    /// [`Self::enroll`] on its session, under the operation lock.
    async fn enroll_on(
        session: &Session,
        cancelled: &CancellationToken,
        request: Operation,
        public: &[u8],
        timeouts: Timeouts,
    ) -> Result<RunOutcome, SessionError> {
        let result = execute(
            session,
            Operation::Connect(Domain::Unauthenticated),
            seconds(timeouts.connect),
        )
        .await?;
        if result.status != Status::Ok {
            return Ok(outcome(result));
        }
        let sent = execute(session, request, seconds(timeouts.command)).await?;
        if sent.status != Status::Ok {
            return Ok(outcome(sent));
        }
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            if cancelled.is_cancelled() {
                return Err(SessionError::Cancelled);
            }
            // Checked before each request too: one sent with no time left
            // would be refused as invalid, hiding why pairing ended.
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(failure("NFC enrollment was not confirmed"));
            }
            let result = execute(
                session,
                Operation::EnrollmentStatus(public.to_vec()),
                Duration::from_secs(3).min(left),
            )
            .await?;
            // Confirmed, or the link is gone: nothing here connects again,
            // so waiting out the rest of the 90 s would be for nothing.
            if matches!(
                result.status,
                Status::Ok | Status::NotConnected | Status::BluetoothOff
            ) {
                return Ok(outcome(result));
            }
            let pause = tokio::time::sleep(Duration::from_secs(1));
            if cancelled.run_until_cancelled(pause).await.is_none() {
                return Err(SessionError::Cancelled);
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
        self.inner.ready.notified().await;
    }
    /// Drops the presence events. Not a stored wake-up: `ready` also stands
    /// for a reported address, a lease change and a status reading, which
    /// stay; one wake-up too many costs nothing.
    pub fn clear_events(&self) {
        lock(&self.inner.terminal).take();
        lock(&self.inner.events).clear();
    }
}
impl Drop for ProtocolClient {
    /// Dropped with the core, after the runtime's tasks: on the GUI thread
    /// at exit, or a test's.
    fn drop(&mut self) {
        self.cancel();
        // Nothing to wait for: no session, no task. Not even the runtime is
        // started then (a client that never connected, as in most tests).
        let idle = lock(&self.inner.session).is_none()
            && lock(&self.controller).is_none()
            && self.maintenance.get_mut().is_none();
        if !idle {
            rt::block_on(self.invalidate());
        }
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
        inner.ready.notify_one();
        return;
    }
    let mut events = lock(&inner.events);
    // Coalesce derived state snapshots, never command completions. A terminal
    // lifecycle event has its own priority slot and cannot be evicted.
    events.retain(|old| old.kind != event.kind);
    events.push_back(event);
    drop(events);
    inner.ready.notify_one();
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
    inner.ready.notify_one();
}

#[expect(clippy::too_many_lines)] // Single owner for the phone-key transition loop.
async fn controller(
    inner: &Inner,
    session: &Session,
    vin: Vin,
    generation: u64,
    connect: Duration,
    command: Duration,
) {
    let clock = inner.clock;
    // The key was found disconnected after this pass's connection step: the
    // next pass reconnects at once, not a tick later.
    let mut again = false;
    // A departure `tick` reported, kept until the operation lock is free:
    // `tick` says it only once, and a command's connect (up to 20 s) pauses
    // the watcher, so the car can look gone while the command reaches it.
    let mut departure_pending = false;
    let mut connected_at = None;
    let mut present = false;
    let mut inside = false;
    *lock(&inner.status_at) = None;
    *lock(&inner.keep_awake) = RetryAwake::default();
    while inner.mode.load(Ordering::SeqCst)
        && !inner.cancelled.is_cancelled()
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
        // Taken by the maintenance task just as presence began running.
        if let Some(failure) = inner.take_watch_failed() {
            end_failed_watch(inner, session, vin, generation, &failure);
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
                    let failure = WatchFailure::from(event);
                    end_failed_watch(inner, session, vin, generation, &failure);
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
        departure_pending |= depart;
        if let Ok(_operation) = inner.operation.try_lock() {
            // Decided now, on what is true now: a command that connected
            // meanwhile, or the car heard again, means it never left.
            if std::mem::take(&mut departure_pending)
                && !inner.connected.load(Ordering::SeqCst)
                && !lock(&inner.proximity).near
            {
                let _ = execute(session, Operation::Disconnect, command).await;
                inner.connected.store(false, Ordering::SeqCst);
                emit(inner, vin, generation, PresenceEvent::Far, "", Status::Ok);
            }
            // Not once presence is stopping: its stop would wait for it.
            if !connected && can_connect && inner.mode.load(Ordering::SeqCst) {
                match execute(
                    session,
                    Operation::ConnectTarget {
                        domain: Domain::Vcsec,
                        target,
                    },
                    connect,
                )
                .await
                {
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
                match execute(session, Operation::BodyControllerState, command).await {
                    Ok(result) if result.status == Status::Ok => {
                        present = user_present(&result.payload);
                        *lock(&inner.status_at) = Some(clock.now());
                        *lock(&inner.body_status) = Some(BodyStatus {
                            vin,
                            generation,
                            json: String::from_utf8_lossy(&result.payload).into_owned(),
                        });
                        inner.ready.notify_one();
                        if connected_at.is_none() {
                            connected_at = Some(clock.now());
                        }
                    }
                    result => {
                        present = false;
                        *lock(&inner.status_at) = Some(clock.now());
                        if let Ok(result) = result {
                            if result.status.may_have_lost_link() {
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
        tokio::select! {
            () = session.wait_observation() => {}
            () = inner.controller_wake.notified() => {}
            () = clock.timer(CONTROLLER_TICK) => {}
        }
    }
    inner.mode.store(false, Ordering::SeqCst);
}

/// Why the watcher no longer looks for the car.
#[derive(Debug, Clone)]
struct WatchFailure {
    status: Status,
    error: String,
}

impl From<tesla_ble::Observation> for WatchFailure {
    fn from(event: tesla_ble::Observation) -> Self {
        Self {
            status: event.status,
            error: event.error,
        }
    }
}

/// Ends presence after its watcher failed; `Core` then restarts it.
fn end_failed_watch(
    inner: &Inner,
    session: &Session,
    vin: Vin,
    generation: u64,
    failure: &WatchFailure,
) {
    let (status, error) = (failure.status, failure.error.as_str());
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
/// CPU lease task re-evaluates.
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
/// on a change, wakes `Core` so the CPU lease task re-evaluates.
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

/// Waits for a task to end, if there is one.
async fn join(task: Option<tokio::task::JoinHandle<()>>) {
    if let Some(task) = task {
        let _ = task.await;
    }
}

/// Per-session housekeeping: writes Go diagnostics to the daily log, drains
/// raw observations while presence is off (an unread backlog would overflow
/// and fault the session), keeping only those the radio sends once per watcher, and
/// closes idle foreground links. While presence is on the controller consumes
/// the observations. Sleeps until a diagnostic, an observation
/// (presence off), an explicit wake or the idle deadline.
async fn maintenance(inner: &Inner, session: &Session) {
    let mut lost = 0;
    while !inner.cancelled.is_cancelled() && !session.stopped() {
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
                        *lock(&inner.watch_failed) = Some(WatchFailure::from(event));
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
            if let Ok(_operation) = inner.operation.try_lock() {
                let _ = execute(session, Operation::Disconnect, Duration::from_secs(5)).await;
                inner.connected.store(false, Ordering::SeqCst);
                *lock(&inner.last_command) = None;
                continue;
            }
        }
        let now = Instant::now();
        let deadline = idle_at
            .filter(|at| *at > now)
            // An overdue check a command deferred waits for that command,
            // which wakes this as it ends (`execute_in`); the safety wake is
            // only the backstop.
            .map_or(now + MAINTENANCE_SAFETY_WAKE, |at| {
                at.min(now + MAINTENANCE_SAFETY_WAKE)
            })
            .max(now + Duration::from_millis(100));
        let diagnostic = tokio::select! {
            // Presence starting wakes this first, so the observation wake-up
            // stays for the controller.
            biased;
            () = inner.maintenance_wake.notified() => None,
            diagnostic = session.diagnostic() => diagnostic.ok(),
            // With presence on, the controller takes the observations.
            () = session.wait_observation(), if !presence => {
                // Presence started meanwhile: the wake-up was the controller's.
                if inner.mode.load(Ordering::SeqCst) {
                    session.wake_observation();
                }
                None
            }
            () = tokio::time::sleep_until(deadline.into()) => None,
        };
        if let Some(message) = diagnostic {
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
        assert!(client.inner.library.set(library).is_ok());
        client
    }

    /// Test-only: the car's address the next session starts with.
    pub(crate) fn vehicle_address(&self) -> (Option<Vin>, Option<BtAddress>) {
        *lock(&self.inner.vehicle_address)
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
#[expect(clippy::struct_excessive_bools)]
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
    use crate::tesla_ble::fake;
    use std::thread;

    /// What most tests give: one second for each.
    const TIMEOUTS: Timeouts = Timeouts {
        connect: 1,
        command: 1,
    };

    /// Clearing the presence events keeps the wake-up for what is not one:
    /// a reported car address waiting to be saved still wakes `Core`.
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn clearing_events_keeps_the_wake_up_for_a_reported_address() {
        let client = ProtocolClient::with_library(tesla_ble::fake::library());
        let vin = crate::ids::vin("5YJ3E1EA0PF499905");
        client.set_vehicle_address(Some(vin), None);
        report_address(&client.inner, vin, b"C0:FF:EE:12:34:59");
        client.clear_events();
        let woken = rt::block_on(async {
            tokio::time::timeout(Duration::from_secs(1), client.wait_event()).await
        });
        assert!(woken.is_ok(), "the reported address woke nobody");
        assert!(client.take_reported_address().is_some());
    }

    /// A shutdown while a dead session is being replaced: closing the old
    /// one takes seconds, and `cancel` then finds the slot empty. The new
    /// session must not run the command anyway.
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn a_shutdown_while_a_session_is_replaced_sends_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let vin = "5YJ3E1EA0PF300016";
        fake::script(
            vin,
            fake::Script {
                destroy_delay: Duration::from_secs(1),
                ..fake::Script::default()
            },
        );
        let private = dir.path().join("private_key.pem");
        let key = crate::keys::write_legacy_files(&private, &dir.path().join("public_key.pem"));
        let client = Arc::new(ProtocolClient::with_library(fake::library()));
        let honk = || {
            let operation =
                crate::protocol_commands::parse(crate::commands::Command::Honk, &[]).unwrap();
            (crate::commands::Command::Honk, operation)
        };
        let (command, operation) = honk();
        let run = rt::block_on(client.run(
            command,
            operation,
            crate::ids::vin(vin),
            &key,
            Timeouts {
                connect: 20,
                command: 5,
            },
        ));
        assert!(run.unwrap().ok);
        // The session ends by itself: the next command replaces it.
        fake::stop_sessions(vin);
        let replacing = thread::spawn({
            let client = Arc::clone(&client);
            move || {
                let (command, operation) = honk();
                rt::block_on(client.run(
                    command,
                    operation,
                    crate::ids::vin(vin),
                    &key,
                    Timeouts {
                        connect: 20,
                        command: 5,
                    },
                ))
            }
        });
        thread::sleep(Duration::from_millis(300));
        client.cancel();
        let outcome = replacing.join().unwrap();
        assert!(
            matches!(outcome, Err(SessionError::Cancelled)),
            "{:?}",
            outcome.map(|outcome| outcome.ok)
        );
    }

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
    /// maintenance task drains observations in that window and must keep
    /// the report: it comes once, so losing it held the CPU lease for as
    /// long as the app ran (user report, 0.5.0 to 0.5.3).
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn wait_mode_reported_before_presence_runs_is_kept() {
        let text = "5YJ3E1EA0PF499997";
        let vin = crate::ids::vin(text);
        let key = PrivateKey::generate();
        let client = ProtocolClient::with_library(fake::library());
        // The session and its maintenance task are up, presence is not.
        fake::script(
            text,
            fake::Script {
                statuses: [(fake::PASSIVE_ENTRY, (fake::FAILED, "not yet".into()))].into(),
                ..fake::Script::default()
            },
        );
        assert!(rt::block_on(client.start_presence(vin, &key, TIMEOUTS)).is_err());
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
        rt::block_on(client.start_presence(vin, &key, TIMEOUTS)).unwrap();
        assert!(client.connects_by_address(), "the phone may sleep");
        assert!(
            client.take_wait_mode_changed(),
            "the lease is re-evaluated once presence runs"
        );
        rt::block_on(client.stop_presence()).unwrap();
        assert!(
            !client.inner.connects_by_address.load(Ordering::SeqCst),
            "the next watcher has not reported yet"
        );
    }

    /// A session replaced without `WatchStop` leaves its report behind; it
    /// says nothing about the next one (bluetoothd may have lost `-E`).
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn wait_mode_is_not_carried_into_the_next_session() {
        let text = "5YJ3E1EA0PF499996";
        let vin = crate::ids::vin(text);
        let key = PrivateKey::generate();
        let client = ProtocolClient::with_library(fake::library());
        rt::block_on(client.start_presence(vin, &key, TIMEOUTS)).unwrap();
        fake::observe_value(text, fake::ObservationKind::ConnectByAddress, 1);
        let deadline = Instant::now() + Duration::from_secs(3);
        while !client.connects_by_address() {
            assert!(Instant::now() < deadline, "the report was dropped");
            thread::sleep(Duration::from_millis(5));
        }
        // The session ends by itself: no invalidate, no WatchStop.
        fake::stop_sessions(text);
        rt::block_on(client.start_presence(vin, &key, TIMEOUTS)).unwrap();
        assert!(!client.connects_by_address(), "nothing was reported yet");
        rt::block_on(client.stop_presence()).unwrap();
    }

    /// A failed watcher is reported once and ends. `PassiveEntry` then
    /// succeeds without one, so a failure drained before presence counts as
    /// running must fail the start: otherwise nothing scans and nothing
    /// retries.
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn watcher_failure_during_start_fails_the_start() {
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
            let start = scope.spawn(|| {
                rt::block_on(client.start_presence(
                    vin,
                    &key,
                    Timeouts {
                        connect: 5,
                        command: 5,
                    },
                ))
            });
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
        rt::block_on(client.start_presence(vin, &key, TIMEOUTS)).unwrap();
        assert!(client.is_presence_active());
        rt::block_on(client.stop_presence()).unwrap();
    }

    /// The maintenance task can take the failure off the queue before
    /// presence runs and record it only after the start has checked.
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn watcher_failure_recorded_after_the_start_ends_presence() {
        let vin = crate::ids::vin("5YJ3E1EA0PF499994");
        let client = ProtocolClient::with_library(fake::library());
        rt::block_on(client.start_presence(vin, &PrivateKey::generate(), TIMEOUTS)).unwrap();
        *client.inner.watch_failed.lock().unwrap() = Some(WatchFailure {
            status: Status::Failed,
            error: "radio".into(),
        });
        client.inner.wake_controller();
        let deadline = Instant::now() + Duration::from_secs(3);
        while client.terminal_for_test() == 0 {
            assert!(Instant::now() < deadline, "no stopped event for Core");
            thread::sleep(Duration::from_millis(5));
        }
        rt::block_on(client.join_controller());
        assert!(!client.is_presence_active());
    }

    /// Links at the edge of range drop within a second, many times in a row.
    /// They must not lengthen the retry delay: in a field test (0.5.4) it had
    /// grown to 60 s when the driver reached the car with the link up.
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn dropped_links_are_retried_at_a_steady_pace() {
        let text = "5YJ3E1EA0PF499993";
        let client = ProtocolClient::with_library(fake::library());
        fake::script(
            text,
            fake::Script {
                statuses: [(fake::CONNECT, (fake::NOT_CONNECTED, "link dropped".into()))].into(),
                ..fake::Script::default()
            },
        );
        rt::block_on(client.start_presence(
            crate::ids::vin(text),
            &PrivateKey::generate(),
            TIMEOUTS,
        ))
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
        rt::block_on(client.stop_presence()).unwrap();
    }

    /// Connect operations submitted so far for `vin`.
    fn connects(vin: &str) -> usize {
        crate::tesla_ble::fake::submitted(vin)
            .iter()
            .filter(|operation| **operation == crate::tesla_ble::fake::CONNECT)
            .count()
    }

    use crate::core::testing::eventually;

    /// Retrying on what was heard before the link was lost paused the
    /// watcher just as the link's end resumed it (radio model replay).
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn a_lost_link_takes_its_target_with_it() {
        let text = "5YJ3E1EA0PF499971";
        // Frozen: the target stays fresh, and the tick never comes.
        let client = ProtocolClient::with_library(fake::library()).on_clock(Clock::frozen());
        fake::script(text, fake::Script::default());
        rt::block_on(client.start_presence(
            crate::ids::vin(text),
            &PrivateKey::generate(),
            TIMEOUTS,
        ))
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
        rt::block_on(client.stop_presence()).unwrap();
    }

    /// The reconnection waited for the next tick, a timer that stops in
    /// suspend (radio model replay).
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn a_failed_status_poll_is_followed_by_a_reconnection_at_once() {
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
        rt::block_on(client.start_presence(
            crate::ids::vin(text),
            &PrivateKey::generate(),
            TIMEOUTS,
        ))
        .unwrap();
        fake::observe_target(text, fake::ObservationKind::Advertisement, 0, 7, 0);
        // On a frozen clock only the controller's own next pass can do it.
        eventually("reconnection", || connects(text) == 2);
        eventually("connection", || client.presence_probe().connected);
        rt::block_on(client.stop_presence()).unwrap();
    }

    /// A departure seen while a command holds the radio is reported once
    /// the radio is free, if the car is still gone: a command's connect
    /// pauses the watcher, so the car can look gone while it is reached.
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn a_departure_during_a_command_is_reported_after_it() {
        let text = "5YJ3E1EA0PF499961";
        let client = near_client(text);
        let command = client.inner.operation.blocking_lock();
        client.inner.connected.store(false, Ordering::SeqCst);
        client.expire_for_test(Deadline::Departure);
        client.inner.wake_controller();
        eventually("the departure seen", || !client.presence_probe().near);
        thread::sleep(Duration::from_millis(100));
        assert!(
            !saw(&client, PresenceEvent::Far),
            "decided while the command runs"
        );
        drop(command);
        client.inner.wake_controller();
        eventually("far", || saw(&client, PresenceEvent::Far));
        assert!(!client.inner.connected.load(Ordering::SeqCst));
        rt::block_on(client.stop_presence()).unwrap();
    }

    /// A slow connect looks like a departure, the car silent while the
    /// command reaches it: once it has connected, the car never left. No
    /// "far", and the link it made is kept.
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn a_slow_connect_is_no_departure() {
        let text = "5YJ3E1EA0PF499964";
        let client = near_client(text);
        let command = client.inner.operation.blocking_lock();
        client.inner.connected.store(false, Ordering::SeqCst);
        client.expire_for_test(Deadline::Departure);
        client.inner.wake_controller();
        eventually("the departure seen", || !client.presence_probe().near);
        // The command connects, then lets go of the radio.
        client.inner.connected.store(true, Ordering::SeqCst);
        drop(command);
        client.inner.wake_controller();
        eventually("the next pass", || client.presence_probe().near);
        thread::sleep(Duration::from_millis(200));
        assert!(!saw(&client, PresenceEvent::Far));
        assert!(client.inner.connected.load(Ordering::SeqCst));
        assert!(!fake::submitted(text).contains(&fake::DISCONNECT));
        rt::block_on(client.stop_presence()).unwrap();
    }

    /// A departure seen during a command whose connect then failed is no
    /// departure if the car was heard again meanwhile: the watcher, paused
    /// for the connect, hears it as soon as it resumes.
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn a_car_heard_again_after_a_slow_connect_is_no_departure() {
        let text = "5YJ3E1EA0PF499965";
        let client = near_client(text);
        let command = client.inner.operation.blocking_lock();
        client.inner.connected.store(false, Ordering::SeqCst);
        client.expire_for_test(Deadline::Departure);
        client.inner.wake_controller();
        eventually("the departure seen", || !client.presence_probe().near);
        // The connect failed; the watcher hears the car again.
        fake::observe_target(text, fake::ObservationKind::Advertisement, 0, 7, 0);
        eventually("heard again", || client.presence_probe().near);
        drop(command);
        client.inner.wake_controller();
        thread::sleep(Duration::from_millis(200));
        assert!(!saw(&client, PresenceEvent::Far));
        rt::block_on(client.stop_presence()).unwrap();
    }

    /// A client running presence, connected to the car, its events drained.
    fn near_client(text: &str) -> ProtocolClient {
        let client = ProtocolClient::with_library(fake::library()).on_clock(Clock::frozen());
        rt::block_on(client.start_presence(
            crate::ids::vin(text),
            &PrivateKey::generate(),
            TIMEOUTS,
        ))
        .unwrap();
        fake::observe_target(text, fake::ObservationKind::Advertisement, 0, 7, 0);
        eventually("near", || client.presence_probe().connected);
        assert!(saw(&client, PresenceEvent::Near));
        client
    }

    /// Whether `kind` is among the events waiting, which are taken.
    fn saw(client: &ProtocolClient, kind: PresenceEvent) -> bool {
        std::iter::from_fn(|| client.poll_event()).any(|event| event.kind == kind)
    }

    /// The dashboard shows the phone key's status polls instead of asking
    /// for the same reading itself.
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn a_status_poll_reading_is_kept_for_the_dashboard() {
        let text = "5YJ3E1EA0PF499960";
        let client = ProtocolClient::with_library(fake::library()).on_clock(Clock::frozen());
        rt::block_on(client.start_presence(
            crate::ids::vin(text),
            &PrivateKey::generate(),
            TIMEOUTS,
        ))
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
        rt::block_on(client.stop_presence()).unwrap();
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
        let error = rt::test_block_on(client.pair(
            &other_public,
            crate::ids::vin("5YJ3E1EA7KF000001"),
            &key,
            Timeouts {
                connect: 20,
                command: 5,
            },
        ))
        .err()
        .unwrap();
        assert!(error.to_string().contains("does not match"));
        assert!(!client.inner.library.initialized());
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
        let session =
            rt::block_on(client.ensure(crate::ids::vin("5YJ3E1EA7KF000001"), &key)).unwrap();
        let result = rt::block_on(execute(
            &session,
            Operation::PublicKey,
            Duration::from_secs(1),
        ))
        .unwrap();
        assert_eq!(result.status, Status::Ok);
        assert_eq!(result.payload, crate::keys::public_bytes(&public).unwrap());
        let generation = client.generation();
        rt::block_on(client.invalidate());
        assert!(session.stopped());
        assert!(client.generation() > generation);
        assert!(!client.is_alive());
        drop(session);
        drop(client);
    }
}
