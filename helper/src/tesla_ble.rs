//! Safe owner of the in-process Go protocol library (ABI v5, see
//! `helper/session/abi/tesla_ble.h`), driven by `ble.rs`.
//!
//! The library has no Bluetooth: it exchanges whole messages with the car
//! through the link Rust keeps (`link_*`, [`LinkEvent`]).
//!
//! Submission is non-blocking; completion callbacks copy into Rust channels.
//! A session is stopped ([`Session::stop`], non-blocking) and then dropped.
//! Drop stops it too, then blocks in Go's destroy until no callback still
//! runs: only then is the callback data freed.
//! Successfully loaded Go libraries remain loaded for the process lifetime.

use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, Notify};
use tokio_util::sync::CancellationToken;

use crate::sync::lock;

const ABI_VERSION: u32 = 5;
const MAX_CALLBACK_BYTES: usize = 1024 * 1024;

#[repr(C)]
#[derive(Clone, Copy)]
struct Bytes {
    data: *const u8,
    len: u64,
}

impl Bytes {
    /// Empty bytes are `NULL`, never the dangling pointer of an empty slice
    /// (`0x1`): Go holds `data` as a pointer, and its stack copying aborts
    /// the process on a pointer below 4096 ("invalid pointer found on
    /// stack", field crash in `ee_link_sent`, 2026-12-23).
    fn borrowed(bytes: &[u8]) -> Self {
        Self {
            data: if bytes.is_empty() {
                std::ptr::null()
            } else {
                bytes.as_ptr()
            },
            len: bytes.len() as u64,
        }
    }
}

#[repr(C)]
struct Config {
    size: u32,
    version: u32,
    vin: Bytes,
    private_scalar: Bytes,
}

#[repr(C)]
struct Request {
    size: u32,
    operation: u32,
    id: u64,
    timeout_ms: u64,
    domain: u32,
    reserved: u32,
    latitude: f64,
    longitude: f64,
    text: Bytes,
    command: u32,
    count: u32,
    values: *const RawValue,
}

#[repr(C)]
struct RawValue {
    kind: u32,
    reserved: u32,
    integer: u64,
    number: f64,
    bytes: Bytes,
}

#[derive(Debug, Clone)]
pub enum Value {
    Integer(u64),
    Number(f64),
    Bytes(Vec<u8>),
}

/// Typed command parameter tags (`ee_value.kind`); 0 means omitted.
#[derive(Clone, Copy)]
#[repr(u32)]
enum ValueKind {
    Integer = 1,
    Number = 2,
    Bytes = 3,
}

/// Callback message kinds (`enum ee_notification`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, strum::FromRepr)]
#[repr(u32)]
enum CallbackKind {
    Complete = 1,
    Diagnostic = 2,
    Stopped = 3,
    Observation = 4,
    LinkSend = 5,
    LinkClose = 6,
}

/// What the Go library asks of the link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkEvent {
    /// Send `message` to the car and answer with [`Session::link_sent`].
    Send {
        link: u64,
        send: u64,
        message: Vec<u8>,
    },
    /// The library is done with the link, or (`unusable`) gave up on it.
    Close { link: u64, unusable: bool },
}

/// How a send ended (`enum ee_send_result`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SendResult {
    Sent,
    /// The car cannot have received it.
    NotSent(String),
    /// The car may have received it: never repeat it blindly.
    Uncertain(String),
}

/// What happened, from the Go library (`enum ee_observation`) or the radio.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, strum::FromRepr)]
#[repr(u32)]
pub enum ObservationKind {
    /// The car is in range (radio).
    #[default]
    Advertisement = 1,
    /// The link ended by itself (radio).
    Disconnected = 2,
    Authenticated = 3,
    AuthFailed = 4,
    /// The car is no longer looked for (radio).
    WatchFailed = 5,
    Log = 6,
    /// The vehicle's public Bluetooth address, for the next session (radio).
    VehicleAddress = 7,
    /// `value` 1: bluetoothd offers `ConnectDevice`, so the phone may sleep
    /// while the car is away; 0: it must stay awake to find the car (radio).
    ConnectByAddress = 8,
}

#[derive(Debug, Clone, Default)]
pub struct Observation {
    pub kind: ObservationKind,
    pub target: u64,
    pub rssi: i32,
    pub value: u32,
    pub status: Status,
    pub error: String,
    /// `VehicleAddress` only: the address.
    pub payload: Vec<u8>,
}

#[repr(C)]
struct Message {
    size: u32,
    kind: u32,
    session: u64,
    request: u64,
    status: u32,
    reserved: u32,
    payload: Bytes,
    error: Bytes,
    event: u32,
    value: u32,
    link: u64,
}

type Callback = unsafe extern "C" fn(*mut libc::c_void, *const Message);
type Create = unsafe extern "C" fn(*mut Config, Callback, *mut libc::c_void, *mut u64) -> u32;
type Submit = unsafe extern "C" fn(u64, *mut Request) -> u32;
type Cancel = unsafe extern "C" fn(u64, u64) -> u32;
type Lifecycle = unsafe extern "C" fn(u64) -> u32;
type LinkState = unsafe extern "C" fn(u64, u64) -> u32;
type LinkReceive = unsafe extern "C" fn(u64, u64, Bytes) -> u32;
type LinkSent = unsafe extern "C" fn(u64, u64, u64, u32, Bytes) -> u32;

/// Values mirror `helper/session/abi/tesla_ble.h`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Status {
    #[default]
    Ok,
    Invalid,
    Busy,
    Stopping,
    InvalidHandle,
    Failed,
    Cancelled,
    TimedOut,
    InternalBug,
    Uncertain,
    NotConnected,
    BluetoothOff,
    AuthenticationFailed,
    Unknown(u32),
}

impl Status {
    /// Whether an operation that ended so may have lost the link: the
    /// session no longer counts as connected.
    pub(crate) fn may_have_lost_link(self) -> bool {
        matches!(
            self,
            Self::Uncertain | Self::Cancelled | Self::TimedOut | Self::NotConnected
        )
    }
}

impl From<u32> for Status {
    fn from(value: u32) -> Self {
        match value {
            0 => Self::Ok,
            1 => Self::Invalid,
            2 => Self::Busy,
            3 => Self::Stopping,
            4 => Self::InvalidHandle,
            5 => Self::Failed,
            6 => Self::Cancelled,
            7 => Self::TimedOut,
            8 => Self::InternalBug,
            9 => Self::Uncertain,
            10 => Self::NotConnected,
            11 => Self::BluetoothOff,
            12 => Self::AuthenticationFailed,
            other => Self::Unknown(other),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Domain {
    Unauthenticated,
    Vcsec,
    Infotainment,
}

#[derive(Debug)]
pub enum Operation {
    PublicKey,
    Connect(Domain),
    Disconnect,
    BodyControllerState,
    NavigateGps { latitude: f64, longitude: f64 },
    NavigateAddress(String),
    ConnectTarget { domain: Domain, target: u64 },
    WatchStart,
    WatchStop,
    PassiveEntry(bool),
    EnrollmentStatus(Vec<u8>),
    Command { command: u32, values: Vec<Value> },
}

#[derive(Debug)]
pub struct Outcome {
    pub status: Status,
    pub payload: Vec<u8>,
    pub error: String,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("cannot load Tesla BLE library: {0}")]
    Load(String),
    #[error("incompatible Tesla BLE ABI version: {0}")]
    Version(u32),
    #[error("Tesla BLE submission/lifecycle rejected: {0:?}")]
    Rejected(Status),
    #[error("Tesla BLE callback channel closed")]
    Closed,
}

pub struct Library {
    create: Create,
    submit: Submit,
    cancel: Cancel,
    stop: Lifecycle,
    destroy: Lifecycle,
    link_open: LinkState,
    link_receive: LinkReceive,
    link_sent: LinkSent,
    link_down: LinkState,
    /// The in-process test library, which answers radio operations itself.
    #[cfg(test)]
    fake: bool,
}

impl Library {
    #[cfg(test)]
    pub(crate) fn is_fake(&self) -> bool {
        self.fake
    }

    /// Load trusted application code, never a user-supplied library path.
    /// The ABI is checked before any session can be constructed.
    ///
    /// # Errors
    /// Returns an error for loader/symbol failures or an incompatible ABI.
    ///
    /// # Safety
    /// The path must identify trusted application code implementing the exact
    /// ABI in `tesla_ble.h`. A version number alone cannot validate signatures.
    pub unsafe fn load(path: &Path) -> Result<Arc<Self>, Error> {
        let path = CString::new(path.as_os_str().as_bytes())
            .map_err(|error| Error::Load(error.to_string()))?;
        // SAFETY: NUL-terminated path; the handle is either null or a dlopen handle.
        let handle = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if handle.is_null() {
            return Err(Error::Load(dl_error()));
        }
        // Do not dlclose a Go shared library, including on symbol/version errors:
        // its runtime may already have started threads in library constructors.
        let version: unsafe extern "C" fn() -> u32 =
            unsafe { function(handle, c"ee_abi_version")? };
        // SAFETY: every ABI version's function takes nothing and returns u32.
        let version = unsafe { version() };
        if version != ABI_VERSION {
            return Err(Error::Version(version));
        }
        // SAFETY: trusted library of this ABI exports tesla_ble.h's signatures,
        // each field's type the one its symbol has.
        unsafe {
            Ok(Arc::new(Self {
                create: function(handle, c"ee_session_create")?,
                submit: function(handle, c"ee_session_submit")?,
                cancel: function(handle, c"ee_session_cancel")?,
                stop: function(handle, c"ee_session_stop")?,
                destroy: function(handle, c"ee_session_destroy")?,
                link_open: function(handle, c"ee_link_open")?,
                link_receive: function(handle, c"ee_link_receive")?,
                link_sent: function(handle, c"ee_link_sent")?,
                link_down: function(handle, c"ee_link_down")?,
                #[cfg(test)]
                fake: false,
            }))
        }
    }
}

/// The library's function `name`, as `F`, a function pointer type.
///
/// # Safety
/// As [`symbol`]'s; `F` must be the exact type of the function exported as
/// `name`.
unsafe fn function<F: Copy>(handle: *mut libc::c_void, name: &CStr) -> Result<F, Error> {
    const {
        assert!(std::mem::size_of::<F>() == std::mem::size_of::<*mut libc::c_void>());
    }
    // SAFETY: the caller's.
    let address = unsafe { symbol(handle, name)? };
    // SAFETY: a function pointer of the same size, its type the caller's.
    Ok(unsafe { std::mem::transmute_copy::<*mut libc::c_void, F>(&address) })
}

fn dl_error() -> String {
    // SAFETY: dlerror returns a thread-local NUL-terminated string or null.
    let error = unsafe { libc::dlerror() };
    if error.is_null() {
        "unknown dynamic loader error".into()
    } else {
        unsafe { CStr::from_ptr(error) }
            .to_string_lossy()
            .into_owned()
    }
}

unsafe fn symbol(handle: *mut libc::c_void, name: &CStr) -> Result<*mut libc::c_void, Error> {
    // SAFETY: valid live dlopen handle and NUL-terminated symbol name.
    let address = unsafe { libc::dlsym(handle, name.as_ptr()) };
    if address.is_null() {
        Err(Error::Load(dl_error()))
    } else {
        Ok(address)
    }
}

struct CallbackState {
    handle: AtomicU64,
    pending: Mutex<HashMap<u64, oneshot::Sender<Outcome>>>,
    /// Cancelled by the `Stopped` callback.
    stopped: CancellationToken,
    diagnostics: mpsc::Sender<String>,
    lost_diagnostics: AtomicU64,
    faulted: AtomicBool,
    events: Mutex<std::collections::VecDeque<Observation>>,
    /// One stored wake-up at most, like a channel of capacity one.
    event_ready: Notify,
    link_events: mpsc::UnboundedSender<LinkEvent>,
    /// The requests for internet links (`INTERNET_LINK`), which the radio's
    /// link must not take.
    internet_events: mpsc::UnboundedSender<LinkEvent>,
    /// The last link the library asked to end. Link ids only grow.
    closed_link: AtomicU64,
}

/// Marks a link id carried over Tesla's Fleet API rather than Bluetooth
/// (`EE_INTERNET_LINK`): the library authenticates on it as over the
/// internet, and its requests come on [`Session::internet_events`]. Numbered
/// apart from the radio's links.
pub(crate) const INTERNET_LINK: u64 = 1 << 63;

impl CallbackState {
    fn fail(&self, reason: &str) {
        self.faulted.store(true, Ordering::SeqCst);
        let pending = std::mem::take(&mut *lock(&self.pending));
        for (_, sender) in pending {
            let _ = sender.send(Outcome {
                status: Status::InternalBug,
                payload: Vec::new(),
                error: reason.into(),
            });
        }
        self.diagnose(reason.into());
    }
}

impl CallbackState {
    fn diagnose(&self, diagnostic: String) {
        if self.diagnostics.try_send(diagnostic).is_err() {
            self.lost_diagnostics.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn observe(&self, message: &Message) {
        let Some(kind) = ObservationKind::from_repr(message.event) else {
            self.diagnose(format!(
                "ignoring unknown ABI observation kind {}",
                message.event
            ));
            return;
        };
        let error = unsafe { copy_bytes(message.error) }.unwrap_or_default();
        self.push(Observation {
            kind,
            value: message.value,
            status: message.status.into(),
            error: String::from_utf8_lossy(&error).into_owned(),
            ..Observation::default()
        });
    }

    fn push(&self, event: Observation) {
        if event.kind == ObservationKind::Log {
            self.diagnose(event.error);
            return;
        }
        if event.status == Status::InternalBug {
            self.faulted.store(true, Ordering::SeqCst);
        }
        let mut events = lock(&self.events);
        // Coalesce advertisement snapshots, never silently discard a
        // terminal/error observation. Overflow faults the session.
        if event.kind == ObservationKind::Advertisement {
            events.retain(|event| event.kind != ObservationKind::Advertisement);
        }
        if events.len() == 64 {
            self.fail("protocol observation queue overflow");
        } else {
            events.push_back(event);
        }
        self.event_ready.notify_one();
    }
}

unsafe fn copy_bytes(bytes: Bytes) -> Option<Vec<u8>> {
    let length = usize::try_from(bytes.len).ok()?;
    if length > MAX_CALLBACK_BYTES || (length != 0 && bytes.data.is_null()) {
        return None;
    }
    if length == 0 {
        return Some(Vec::new());
    }
    // SAFETY: the trusted library provides readable storage for this callback.
    Some(unsafe { std::slice::from_raw_parts(bytes.data, length) }.to_vec())
}

unsafe extern "C" fn callback(context: *mut libc::c_void, message: *const Message) {
    // The context remains owned until destroy's barrier. A panic here ends the
    // process, as any other: it cannot unwind into Go.
    let deliver = || {
        if context.is_null() || message.is_null() {
            return;
        }
        // SAFETY: library callback contract; the context is Go's reference to
        // the state (`Session::new`), alive until destroy returns.
        let state = unsafe { &*context.cast::<CallbackState>() };
        let message = unsafe { &*message };
        if message.size as usize != std::mem::size_of::<Message>()
            || message.reserved != 0
            || message.session != state.handle.load(Ordering::SeqCst)
        {
            state.fail("invalid ABI callback envelope/session");
            return;
        }
        let Some(kind) = CallbackKind::from_repr(message.kind) else {
            state.fail("unknown ABI callback kind");
            return;
        };
        match kind {
            CallbackKind::Complete => {
                let payload = unsafe { copy_bytes(message.payload) };
                let error = unsafe { copy_bytes(message.error) };
                let outcome = match (payload, error) {
                    (Some(payload), Some(error)) => Outcome {
                        status: message.status.into(),
                        payload,
                        error: String::from_utf8_lossy(&error).into_owned(),
                    },
                    _ => Outcome {
                        status: Status::InternalBug,
                        payload: Vec::new(),
                        error: "invalid callback buffer".into(),
                    },
                };
                if outcome.status == Status::InternalBug {
                    state.faulted.store(true, Ordering::SeqCst);
                }
                let sender = lock(&state.pending).remove(&message.request);
                if let Some(sender) = sender {
                    let _ = sender.send(outcome); // Exactly one completion.
                } else {
                    state.fail("duplicate or unknown operation completion");
                }
            }
            CallbackKind::Diagnostic => {
                state.faulted.store(true, Ordering::SeqCst);
                if let Some(error) = unsafe { copy_bytes(message.error) } {
                    state.diagnose(String::from_utf8_lossy(&error).into_owned());
                }
            }
            CallbackKind::Stopped => {
                // Ends the waits for a diagnostic or an observation. A pending
                // operation ends only when Go completes it or `fail` runs.
                state.stopped.cancel();
            }
            CallbackKind::Observation => state.observe(message),
            CallbackKind::LinkSend => {
                // SAFETY: the library keeps the payload through the callback.
                let Some(bytes) = (unsafe { copy_bytes(message.payload) }) else {
                    state.fail("invalid link message");
                    return;
                };
                let event = LinkEvent::Send {
                    link: message.link,
                    send: message.request,
                    message: bytes,
                };
                let _ = if message.link & INTERNET_LINK == 0 {
                    state.link_events.send(event)
                } else {
                    state.internet_events.send(event)
                };
            }
            CallbackKind::LinkClose => {
                let event = LinkEvent::Close {
                    link: message.link,
                    unusable: message.value != 0,
                };
                if message.link & INTERNET_LINK != 0 {
                    // Not the radio's: its ids would pass every radio link's.
                    let _ = state.internet_events.send(event);
                    return;
                }
                let _ = state.link_events.send(event);
                // After the request is queued: who sees this finds it there.
                state.closed_link.fetch_max(message.link, Ordering::SeqCst);
            }
        }
    };
    deliver();
}

/// The library's link requests, handed from link to link: the current link
/// alone reads them.
pub(crate) type LinkEvents = Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<LinkEvent>>>;

pub struct Session {
    library: Arc<Library>,
    handle: u64,
    /// Shared with Go's callbacks, which hold a reference of their own (the
    /// callback context) until `destroy` returns. Shared, not boxed: a `Box`
    /// would claim unique access while Go's thread reads the same state.
    state: Arc<CallbackState>,
    /// Read by one waiter at a time (the maintenance task).
    diagnostics: tokio::sync::Mutex<mpsc::Receiver<String>>,
    next_id: AtomicU64,
    admission: Mutex<()>,
    link_events: LinkEvents,
    internet_events: LinkEvents,
    #[cfg(test)]
    link_losses: AtomicU64,
}

impl Session {
    /// Construct a protocol session without touching Bluetooth or the filesystem.
    ///
    /// # Errors
    /// Returns a rejection if the VIN, key or ABI configuration is invalid.
    pub fn new(library: Arc<Library>, vin: &str, private_scalar: &[u8; 32]) -> Result<Self, Error> {
        let (log_tx, diagnostics) = mpsc::channel(64);
        let (link_tx, link_events) = mpsc::unbounded_channel();
        let (internet_tx, internet_events) = mpsc::unbounded_channel();
        let state = Arc::new(CallbackState {
            handle: AtomicU64::new(0),
            pending: Mutex::new(HashMap::new()),
            stopped: CancellationToken::new(),
            diagnostics: log_tx,
            lost_diagnostics: AtomicU64::new(0),
            faulted: AtomicBool::new(false),
            events: Mutex::new(std::collections::VecDeque::new()),
            event_ready: Notify::new(),
            link_events: link_tx,
            internet_events: internet_tx,
            closed_link: AtomicU64::new(0),
        });
        let mut config = Config {
            size: u32::try_from(std::mem::size_of::<Config>())
                .map_err(|_| Error::Rejected(Status::Invalid))?,
            version: ABI_VERSION,
            vin: Bytes::borrowed(vin.as_bytes()),
            private_scalar: Bytes::borrowed(private_scalar),
        };
        let mut handle = 0;
        // Go's reference to the state, released by `drop` after destroy.
        let context = Arc::into_raw(Arc::clone(&state));
        // SAFETY: borrowed config lives through create; the state stays alive
        // through Go's reference until destroy; Go copies all configuration/key
        // bytes before returning.
        let status = unsafe {
            (library.create)(
                &raw mut config,
                callback,
                context.cast_mut().cast(),
                &raw mut handle,
            )
        };
        if status != 0 {
            // SAFETY: a failed create keeps no context: take Go's reference back.
            drop(unsafe { Arc::from_raw(context) });
            return Err(Error::Rejected(status.into()));
        }
        state.handle.store(handle, Ordering::SeqCst);
        Ok(Self {
            library,
            handle,
            state,
            diagnostics: tokio::sync::Mutex::new(diagnostics),
            next_id: AtomicU64::new(1),
            admission: Mutex::new(()),
            link_events: Arc::new(tokio::sync::Mutex::new(link_events)),
            internet_events: Arc::new(tokio::sync::Mutex::new(internet_events)),
            #[cfg(test)]
            link_losses: AtomicU64::new(0),
        })
    }

    #[expect(clippy::too_many_lines)] // Explicit ABI layouts and operation mapping.
    fn submit(
        &self,
        operation: &Operation,
        timeout: Duration,
    ) -> Result<(u64, oneshot::Receiver<Outcome>), Error> {
        let _admission = lock(&self.admission);
        if self.state.faulted.load(Ordering::SeqCst) {
            return Err(Error::Rejected(Status::InternalBug));
        }
        // The admission mutex serializes ID allocation and submission order.
        let id = self.next_id.load(Ordering::Relaxed);
        let next = id.checked_add(1).ok_or(Error::Rejected(Status::Invalid))?;
        self.next_id.store(next, Ordering::Relaxed);
        let mut request = Request {
            size: u32::try_from(std::mem::size_of::<Request>())
                .map_err(|_| Error::Rejected(Status::Invalid))?,
            operation: 0,
            id,
            timeout_ms: u64::try_from(timeout.as_millis())
                .map_err(|_| Error::Rejected(Status::Invalid))?,
            domain: 0,
            reserved: 0,
            latitude: 0.0,
            longitude: 0.0,
            text: Bytes::borrowed(&[]),
            command: 0,
            count: 0,
            values: std::ptr::null(),
        };
        let raw_values: Vec<RawValue> = match operation {
            Operation::Command { values, .. } => values
                .iter()
                .map(|value| match value {
                    Value::Integer(integer) => RawValue {
                        kind: ValueKind::Integer as u32,
                        reserved: 0,
                        integer: *integer,
                        number: 0.0,
                        bytes: Bytes::borrowed(&[]),
                    },
                    Value::Number(number) => RawValue {
                        kind: ValueKind::Number as u32,
                        reserved: 0,
                        integer: 0,
                        number: *number,
                        bytes: Bytes::borrowed(&[]),
                    },
                    Value::Bytes(bytes) => RawValue {
                        kind: ValueKind::Bytes as u32,
                        reserved: 0,
                        integer: 0,
                        number: 0.0,
                        bytes: Bytes::borrowed(bytes),
                    },
                })
                .collect(),
            _ => Vec::new(),
        };
        match operation {
            Operation::PublicKey => request.operation = 11,
            Operation::Connect(domain) | Operation::ConnectTarget { domain, .. } => {
                request.operation = 1;
                request.domain = match domain {
                    Domain::Unauthenticated => 0,
                    Domain::Vcsec => 1,
                    Domain::Infotainment => 2,
                };
            }
            Operation::Disconnect => request.operation = 2,
            Operation::BodyControllerState => request.operation = 3,
            Operation::NavigateGps {
                latitude,
                longitude,
            } => {
                request.operation = 4;
                request.latitude = *latitude;
                request.longitude = *longitude;
            }
            Operation::NavigateAddress(text) => {
                request.operation = 5;
                request.text = Bytes::borrowed(text.as_bytes());
            }
            // The radio's: only the test library takes these.
            Operation::WatchStart => request.operation = 6,
            Operation::WatchStop => request.operation = 7,
            Operation::PassiveEntry(enabled) => {
                request.operation = 8;
                request.domain = u32::from(*enabled);
            }
            Operation::EnrollmentStatus(key) => {
                request.operation = 9;
                request.text = Bytes::borrowed(key);
            }
            Operation::Command { command, .. } => {
                request.operation = 10;
                request.command = *command;
                request.count = u32::try_from(raw_values.len())
                    .map_err(|_| Error::Rejected(Status::Invalid))?;
                // Like `Bytes`: never a dangling pointer for Go.
                request.values = if raw_values.is_empty() {
                    std::ptr::null()
                } else {
                    raw_values.as_ptr()
                };
            }
        }
        let (sender, receiver) = oneshot::channel();
        lock(&self.state.pending).insert(id, sender);
        // SAFETY: live handle; request/buffers remain valid until Go has copied them.
        let status = unsafe { (self.library.submit)(self.handle, &raw mut request) };
        if status != 0 {
            lock(&self.state.pending).remove(&id);
            return Err(Error::Rejected(status.into()));
        }
        Ok((id, receiver))
    }

    /// Submit an operation and await its completion. Dropping this future requests
    /// cancellation; it never implies that a transmitted vehicle action was undone.
    ///
    /// # Errors
    /// Returns admission errors (including busy/stopping) or a closed callback channel.
    pub async fn execute(&self, operation: Operation, timeout: Duration) -> Result<Outcome, Error> {
        let (id, receiver) = self.submit(&operation, timeout)?;
        let mut cancellation = CancelOnDrop {
            session: self,
            id,
            armed: true,
        };
        let result = receiver.await.map_err(|_| Error::Closed);
        cancellation.armed = false;
        result
    }

    pub fn stop(&self) {
        // SAFETY: live session; stop is non-blocking and idempotent.
        unsafe { (self.library.stop)(self.handle) };
    }

    pub fn cancel_operations(&self) {
        let ids: Vec<u64> = lock(&self.state.pending).keys().copied().collect();
        for id in ids {
            // SAFETY: valid live handle; missing/already-completed IDs are rejected.
            unsafe { (self.library.cancel)(self.handle, id) };
        }
    }

    /// Receive a panic diagnostic without doing file I/O on a Go callback thread.
    ///
    /// # Errors
    /// Returns an error if the diagnostic channel has closed.
    pub async fn diagnostic(&self) -> Result<String, Error> {
        let mut diagnostics = self.diagnostics.lock().await;
        tokio::select! {
            // What came before the stop is still read.
            biased;
            message = diagnostics.recv() => message.ok_or(Error::Closed),
            () = self.state.stopped.cancelled() => Err(Error::Closed),
        }
    }

    pub fn lost_diagnostics(&self) -> u64 {
        self.state.lost_diagnostics.load(Ordering::Relaxed)
    }

    /// Reports what the radio saw, in order with the library's reports.
    pub(crate) fn observe(&self, observation: Observation) {
        #[cfg(test)]
        if observation.kind == ObservationKind::Disconnected {
            self.link_losses.fetch_add(1, Ordering::SeqCst);
        }
        self.state.push(observation);
    }

    #[cfg(test)]
    pub(crate) fn link_losses(&self) -> u64 {
        self.link_losses.load(Ordering::SeqCst)
    }

    /// A link to the car is up; `Connect` then uses it.
    pub(crate) fn link_open(&self, link: u64) {
        // SAFETY: live handle.
        unsafe { (self.library.link_open)(self.handle, link) };
    }

    /// The car sent `message`. In order: call from one task per link.
    pub(crate) fn link_received(&self, link: u64, message: &[u8]) {
        // SAFETY: live handle; the library copies the message.
        unsafe { (self.library.link_receive)(self.handle, link, Bytes::borrowed(message)) };
    }

    /// Answers a [`LinkEvent::Send`].
    pub(crate) fn link_sent(&self, link: u64, send: u64, result: &SendResult) {
        let (code, error) = match result {
            SendResult::Sent => (0, ""),
            SendResult::NotSent(error) => (1, error.as_str()),
            SendResult::Uncertain(error) => (2, error.as_str()),
        };
        // SAFETY: live handle; the library copies the error.
        unsafe {
            (self.library.link_sent)(
                self.handle,
                link,
                send,
                code,
                Bytes::borrowed(error.as_bytes()),
            )
        };
    }

    /// The link is gone.
    pub(crate) fn link_down(&self, link: u64) {
        // SAFETY: live handle.
        unsafe { (self.library.link_down)(self.handle, link) };
    }

    /// Whether the library asked to end `link`. Known once the operation that
    /// gave up on the link completes, unlike the [`LinkEvent`]'s handling.
    pub(crate) fn link_closed(&self, link: u64) -> bool {
        self.state.closed_link.load(Ordering::SeqCst) >= link
    }

    pub(crate) fn link_events(&self) -> LinkEvents {
        Arc::clone(&self.link_events)
    }

    /// The library's requests for internet links (`INTERNET_LINK`).
    pub(crate) fn internet_events(&self) -> LinkEvents {
        Arc::clone(&self.internet_events)
    }

    pub fn poll_observation(&self) -> Option<Observation> {
        lock(&self.state.events).pop_front()
    }

    pub async fn wait_observation(&self) {
        tokio::select! {
            () = self.state.event_ready.notified() => {}
            () = self.state.stopped.cancelled() => {}
        }
    }

    /// Gives back a wake-up [`Self::wait_observation`] took for a waiter that
    /// no longer reads the observations.
    pub(crate) fn wake_observation(&self) {
        self.state.event_ready.notify_one();
    }

    pub fn poll_diagnostic(&self) -> Option<String> {
        self.diagnostics.try_lock().ok()?.try_recv().ok()
    }

    pub fn faulted(&self) -> bool {
        self.state.faulted.load(Ordering::SeqCst)
    }

    pub fn stopped(&self) -> bool {
        self.state.stopped.is_cancelled()
    }
}

struct CancelOnDrop<'a> {
    session: &'a Session,
    id: u64,
    armed: bool,
}

impl Drop for CancelOnDrop<'_> {
    fn drop(&mut self) {
        if self.armed {
            // SAFETY: the borrowed session outlives this guard.
            unsafe { (self.session.library.cancel)(self.session.handle, self.id) };
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop();
        // SAFETY: stop precedes destroy, no methods can race Rust destruction,
        // and Go's reference keeps the state alive until its barrier returns.
        let status = unsafe { (self.library.destroy)(self.handle) };
        if status == 0 {
            // SAFETY: Go's successful destroy proves no callback retains its
            // reference, created by `Arc::into_raw` in `new`.
            unsafe { Arc::decrement_strong_count(Arc::as_ptr(&self.state)) };
        } else {
            // An ABI bug cannot authorize freeing memory still owned by Go.
            // Keep Go's reference for diagnosis rather than risk use-after-free.
            eprintln!(
                "Tesla BLE destroy failed: {:?}; retaining callback context",
                Status::from(status)
            );
        }
    }
}

/// Test-only, in-process stand-in for the Go ABI (`tesla_ble.h`), so the
/// production `ProtocolClient`/`Core`/runtime path can be exercised without
/// the Go shared library. Sessions are scripted by VIN: every operation
/// completes synchronously with `Ok` unless the VIN's script overrides it.
#[cfg(test)]
pub(crate) mod fake {
    pub(crate) use super::ObservationKind;
    use super::{
        Arc, Bytes, Callback, CallbackKind, CallbackState, Config, Library, Message, Observation,
        Request,
    };
    use std::collections::{HashMap, VecDeque};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{LazyLock, Mutex};
    use std::time::Duration;

    /// Operation codes from `tesla_ble.h`.
    pub(crate) const CONNECT: u32 = 1;
    pub(crate) const DISCONNECT: u32 = 2;
    pub(crate) const BODY_CONTROLLER_STATE: u32 = 3;
    pub(crate) const WATCH_START: u32 = 6;
    pub(crate) const WATCH_STOP: u32 = 7;
    pub(crate) const PASSIVE_ENTRY: u32 = 8;
    pub(crate) const ENROLLMENT_STATUS: u32 = 9;
    pub(crate) const VEHICLE_COMMAND: u32 = 10;
    /// Status codes.
    pub(crate) const FAILED: u32 = 5;
    pub(crate) const CANCELLED: u32 = 6;
    pub(crate) const TIMED_OUT: u32 = 7;
    pub(crate) const UNCERTAIN: u32 = 9;
    pub(crate) const NOT_CONNECTED: u32 = 10;
    pub(crate) const BLUETOOTH_OFF: u32 = 11;

    #[derive(Clone, Default)]
    pub(crate) struct Script {
        /// Completion (status, error) per operation code; default is `Ok`.
        pub(crate) statuses: HashMap<u32, (u32, String)>,
        /// Operations that complete only when released, cancelled or stopped.
        pub(crate) hold: Vec<u32>,
        /// Time `ee_session_destroy` spends in backend teardown.
        pub(crate) destroy_delay: Duration,
        /// Outcomes for the next operations of a code, used before `statuses`.
        pub(crate) planned: HashMap<u32, VecDeque<Planned>>,
        /// The reply payload per operation code, when it completes as
        /// `statuses` says; default empty.
        pub(crate) payloads: HashMap<u32, Vec<u8>>,
    }

    /// One operation's outcome.
    #[derive(Clone, Debug)]
    pub(crate) struct Planned {
        pub(crate) status: u32,
        pub(crate) error: String,
        /// Before completing, ask to close the latest link, as unusable or not.
        pub(crate) close: Option<bool>,
    }

    struct Live {
        callback: Callback,
        context: usize,
        vin: String,
        stopped: bool,
        held: Vec<u64>,
        /// The latest link opened.
        link: u64,
    }

    static SCRIPTS: LazyLock<Mutex<HashMap<String, Script>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    static LIVE: LazyLock<Mutex<HashMap<u64, Live>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
    /// Every submitted operation code, per VIN.
    static SUBMITTED: LazyLock<Mutex<HashMap<String, Vec<u32>>>> =
        LazyLock::new(|| Mutex::new(HashMap::new()));
    static NEXT: AtomicU64 = AtomicU64::new(1);

    pub(crate) fn script(vin: &str, script: Script) {
        SCRIPTS.lock().unwrap().insert(vin.into(), script);
    }

    /// Operation codes submitted so far for this VIN.
    pub(crate) fn submitted(vin: &str) -> Vec<u32> {
        SUBMITTED
            .lock()
            .unwrap()
            .get(vin)
            .cloned()
            .unwrap_or_default()
    }

    /// Planned outcomes not used yet, for this VIN.
    pub(crate) fn unplanned(vin: &str) -> usize {
        SCRIPTS
            .lock()
            .unwrap()
            .get(vin)
            .map_or(0, |script| script.planned.values().map(VecDeque::len).sum())
    }

    /// Sessions for this VIN that Go has not destroyed.
    pub(crate) fn live(vin: &str) -> usize {
        LIVE.lock()
            .unwrap()
            .values()
            .filter(|live| live.vin == vin)
            .count()
    }

    /// Number of held (not yet completed) operations for this VIN.
    pub(crate) fn held(vin: &str) -> usize {
        LIVE.lock()
            .unwrap()
            .values()
            .filter(|live| live.vin == vin)
            .map(|live| live.held.len())
            .sum()
    }

    pub(crate) fn library() -> Arc<Library> {
        Arc::new(Library {
            create,
            submit,
            cancel,
            stop,
            destroy,
            link_open,
            link_receive: no_receive,
            link_sent: no_sent,
            link_down: no_link,
            fake: true,
        })
    }

    // Messages are not exchanged: operations complete as scripted.
    unsafe extern "C" fn link_open(handle: u64, link: u64) -> u32 {
        if let Some(live) = LIVE.lock().unwrap().get_mut(&handle) {
            live.link = link;
        }
        0
    }
    unsafe extern "C" fn no_link(_: u64, _: u64) -> u32 {
        0
    }
    unsafe extern "C" fn no_receive(_: u64, _: u64, _: Bytes) -> u32 {
        0
    }
    unsafe extern "C" fn no_sent(_: u64, _: u64, _: u64, _: u32, _: Bytes) -> u32 {
        0
    }

    fn message(kind: CallbackKind, session: u64) -> Message {
        Message {
            size: u32::try_from(std::mem::size_of::<Message>()).unwrap(),
            kind: kind as u32,
            session,
            request: 0,
            status: 0,
            reserved: 0,
            payload: Bytes::borrowed(&[]),
            error: Bytes::borrowed(&[]),
            event: 0,
            value: 0,
            link: 0,
        }
    }

    fn deliver(handle: u64, message: &Message) {
        let target = LIVE
            .lock()
            .unwrap()
            .get(&handle)
            .map(|live| (live.callback, live.context));
        if let Some((callback, context)) = target {
            // SAFETY: the context stays live until destroy removes the handle.
            unsafe { callback(context as *mut libc::c_void, message) };
        }
    }

    fn complete(handle: u64, request: u64, status: u32, error: &str) {
        complete_with(handle, request, status, error, &[]);
    }

    fn complete_with(handle: u64, request: u64, status: u32, error: &str, payload: &[u8]) {
        let mut completion = message(CallbackKind::Complete, handle);
        completion.request = request;
        completion.status = status;
        completion.error = Bytes::borrowed(error.as_bytes());
        completion.payload = Bytes::borrowed(payload);
        deliver(handle, &completion);
    }

    /// Handles of this VIN's sessions that are not stopped.
    fn live_handles(vin: &str) -> Vec<u64> {
        LIVE.lock()
            .unwrap()
            .iter()
            .filter(|(_, live)| live.vin == vin && !live.stopped)
            .map(|(handle, _)| *handle)
            .collect()
    }

    /// Complete this VIN's held operations with `Ok`.
    pub(crate) fn release(vin: &str) {
        for handle in live_handles(vin) {
            let held = LIVE
                .lock()
                .unwrap()
                .get_mut(&handle)
                .map_or_default(|live| std::mem::take(&mut live.held));
            for request in held {
                complete(handle, request, 0, "");
            }
        }
    }

    /// Stop every live session of this VIN from the library's side, as Go
    /// does when a session ends by itself.
    pub(crate) fn stop_sessions(vin: &str) {
        for handle in live_handles(vin) {
            // SAFETY: a live handle; stop is non-blocking and idempotent.
            unsafe { stop(handle) };
        }
    }

    /// Reports as both the library and the radio do.
    fn report(handle: u64, observation: Observation) {
        let context = LIVE
            .lock()
            .unwrap()
            .get(&handle)
            .map(|live| live.context as *const CallbackState);
        if let Some(context) = context {
            // SAFETY: the context stays live until destroy removes the handle.
            unsafe { &*context }.push(observation);
        }
    }

    /// Ask to end a link, as Go does when it gives up on one.
    pub(crate) fn close_link(vin: &str, link: u64, unusable: bool) {
        for handle in live_handles(vin) {
            let mut close = message(CallbackKind::LinkClose, handle);
            close.link = link;
            close.value = u32::from(unusable);
            deliver(handle, &close);
        }
    }

    /// Deliver one raw observation to every live session of this VIN.
    pub(crate) fn observe(vin: &str, event: ObservationKind, status: u32) {
        observe_target(vin, event, status, 0, 0);
    }

    /// Deliver an observation carrying a `value` (e.g. `ConnectByAddress`).
    pub(crate) fn observe_value(vin: &str, event: ObservationKind, value: u32) {
        for handle in live_handles(vin) {
            report(
                handle,
                Observation {
                    kind: event,
                    value,
                    ..Observation::default()
                },
            );
        }
    }

    /// Deliver an observation carrying a discovery target and RSSI.
    pub(crate) fn observe_target(
        vin: &str,
        event: ObservationKind,
        status: u32,
        target: u64,
        rssi: i32,
    ) {
        for handle in live_handles(vin) {
            report(
                handle,
                Observation {
                    kind: event,
                    status: status.into(),
                    target,
                    rssi,
                    ..Observation::default()
                },
            );
        }
    }

    unsafe extern "C" fn create(
        config: *mut Config,
        callback: Callback,
        context: *mut libc::c_void,
        handle: *mut u64,
    ) -> u32 {
        // SAFETY: Rust's Session::new passes a live config and handle slot.
        let config = unsafe { &*config };
        let length = usize::try_from(config.vin.len).unwrap();
        // SAFETY: the VIN bytes are borrowed for the duration of create.
        let vin = unsafe { std::slice::from_raw_parts(config.vin.data, length) };
        let id = NEXT.fetch_add(1, Ordering::SeqCst);
        LIVE.lock().unwrap().insert(
            id,
            Live {
                callback,
                context: context as usize,
                vin: String::from_utf8_lossy(vin).into_owned(),
                stopped: false,
                held: Vec::new(),
                link: 0,
            },
        );
        // SAFETY: caller-owned output slot.
        unsafe { *handle = id };
        0
    }

    unsafe extern "C" fn submit(handle: u64, request: *mut Request) -> u32 {
        // SAFETY: Rust's Session::submit passes a live request.
        let request = unsafe { &*request };
        let vin = match LIVE.lock().unwrap().get(&handle) {
            Some(live) if !live.stopped => live.vin.clone(),
            Some(_) => return 3,
            None => return 4,
        };
        SUBMITTED
            .lock()
            .unwrap()
            .entry(vin.clone())
            .or_default()
            .push(request.operation);
        let planned = SCRIPTS
            .lock()
            .unwrap()
            .get_mut(&vin)
            .and_then(|script| script.planned.get_mut(&request.operation)?.pop_front());
        if let Some(planned) = planned {
            if let Some(unusable) = planned.close {
                let link = LIVE
                    .lock()
                    .unwrap()
                    .get(&handle)
                    .map_or(0, |live| live.link);
                let mut close = message(CallbackKind::LinkClose, handle);
                close.link = link;
                close.value = u32::from(unusable);
                deliver(handle, &close);
            }
            complete(handle, request.id, planned.status, &planned.error);
            return 0;
        }
        let script = SCRIPTS
            .lock()
            .unwrap()
            .get(&vin)
            .cloned()
            .unwrap_or_default();
        if script.hold.contains(&request.operation) {
            if let Some(live) = LIVE.lock().unwrap().get_mut(&handle) {
                live.held.push(request.id);
            }
            return 0;
        }
        let (status, error) = script
            .statuses
            .get(&request.operation)
            .cloned()
            .unwrap_or_default();
        let payload = script
            .payloads
            .get(&request.operation)
            .cloned()
            .unwrap_or_default();
        complete_with(handle, request.id, status, &error, &payload);
        0
    }

    unsafe extern "C" fn cancel(handle: u64, request: u64) -> u32 {
        let held = LIVE.lock().unwrap().get_mut(&handle).is_some_and(|live| {
            let before = live.held.len();
            live.held.retain(|id| *id != request);
            live.held.len() != before
        });
        if held {
            complete(handle, request, CANCELLED, "cancelled");
        }
        0
    }

    unsafe extern "C" fn stop(handle: u64) -> u32 {
        let held = LIVE.lock().unwrap().get_mut(&handle).and_then(|live| {
            (!std::mem::replace(&mut live.stopped, true)).then(|| std::mem::take(&mut live.held))
        });
        if let Some(held) = held {
            for request in held {
                complete(handle, request, CANCELLED, "session stopped");
            }
            deliver(handle, &message(CallbackKind::Stopped, handle));
        }
        0
    }

    unsafe extern "C" fn destroy(handle: u64) -> u32 {
        let vin = LIVE
            .lock()
            .unwrap()
            .get(&handle)
            .map(|live| live.vin.clone());
        let delay = vin
            .and_then(|vin| SCRIPTS.lock().unwrap().get(&vin).map(|s| s.destroy_delay))
            .unwrap_or_default();
        std::thread::sleep(delay);
        LIVE.lock().unwrap().remove(&handle);
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::elliptic_curve::sec1::ToSec1Point;

    /// The header's `EE_ABI_VERSION` is the one Go, the C smoke test and the
    /// Qt runtime test use; Rust cannot include it, so it is checked here.
    #[test]
    fn the_abi_version_is_the_headers() {
        let header = include_str!("../session/abi/tesla_ble.h");
        let line = header
            .lines()
            .find_map(|line| line.strip_prefix("#define EE_ABI_VERSION "))
            .expect("tesla_ble.h defines EE_ABI_VERSION");
        assert_eq!(
            line.trim().trim_end_matches('u').parse::<u32>().ok(),
            Some(ABI_VERSION)
        );
    }

    /// Go aborts on a pointer below 4096 in a pointer-typed value.
    #[test]
    fn empty_bytes_are_passed_as_null() {
        assert!(Bytes::borrowed(&[]).data.is_null());
        assert!(Bytes::borrowed(b"").data.is_null());
        assert!(Bytes::borrowed(String::new().as_bytes()).data.is_null());
        let text = b"x";
        assert_eq!(Bytes::borrowed(text).data, text.as_ptr());
    }

    #[cfg_attr(miri, ignore = "dlopen is outside Miri")]
    #[test]
    fn missing_library_is_an_explicit_error() {
        assert!(matches!(
            unsafe { Library::load(Path::new("/nonexistent/libteslable.so")) },
            Err(Error::Load(_))
        ));
    }

    // Run explicitly with TESLA_BLE_TEST_LIBRARY pointing at the actual Go .so.
    #[test]
    #[ignore = "requires the built Go shared library"]
    fn real_go_library_copies_keys_delivers_results_and_stops() {
        let path = std::env::var_os("TESLA_BLE_TEST_LIBRARY").expect("TESLA_BLE_TEST_LIBRARY");
        // SAFETY: test path names the Go library built from this repository.
        let library = unsafe { Library::load(Path::new(&path)) }.unwrap();
        let mut scalar = [0; 32];
        scalar[31] = 1;
        assert!(matches!(
            Session::new(Arc::clone(&library), "invalid", &scalar),
            Err(Error::Rejected(Status::Invalid))
        ));
        let session = Session::new(library, "5YJ3E1EA7KF000001", &scalar).unwrap();
        scalar.fill(0);
        crate::rt::block_on(async {
            let key = session
                .execute(Operation::PublicKey, Duration::from_secs(1))
                .await
                .unwrap();
            let mut original = [0; 32];
            original[31] = 1;
            assert_eq!(
                key.payload,
                p256::SecretKey::from_slice(&original)
                    .unwrap()
                    .public_key()
                    .to_sec1_point(false)
                    .as_bytes()
            );
            let result = session
                .execute(Operation::Disconnect, Duration::from_secs(1))
                .await
                .unwrap();
            assert_eq!(result.status, Status::Ok);
            let result = session
                .execute(Operation::BodyControllerState, Duration::from_secs(1))
                .await
                .unwrap();
            assert_eq!(result.status, Status::NotConnected);
            let result = session
                .execute(
                    Operation::NavigateGps {
                        latitude: 100.0,
                        longitude: 0.0,
                    },
                    Duration::from_secs(1),
                )
                .await
                .unwrap();
            assert_eq!(result.status, Status::Invalid);
            session.stop();
            session.state.stopped.cancelled().await;
            assert!(matches!(
                session
                    .execute(Operation::Disconnect, Duration::from_secs(1))
                    .await,
                Err(Error::Rejected(Status::Stopping))
            ));
        });
        drop(session); // Exercises Go's callback return barrier before Box release.
    }
}
