//! Autonomous application runtime: commands, presence/retries, UI notifications
//! and delayed status refreshes all run in Rust, as tasks on the async runtime
//! (`rt`), without Qt timers.
use std::ffi::{c_void, CString};
use std::os::raw::c_char;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;
use tokio::sync::{mpsc, Notify};
use tokio_util::sync::CancellationToken;

use crate::core::Core;
use crate::cpukeepalive::CpuKeepAlive;
use crate::notification::RemoteView;
use crate::notification::{Notification, PhoneKeyLink};
use crate::phone_key::PresenceEvent;
use crate::rt;
use crate::sync::lock;
use crate::unlock::UnlockWatch;
use crate::update::{UpdateCheck, UpdateChecker};

pub type UiCallback = unsafe extern "C" fn(*mut c_void, *const c_char);

struct Observer {
    callback: UiCallback,
    context: usize,
}

#[derive(Default)]
struct ObserverState {
    observer: Option<Observer>,
    in_flight: usize,
}

/// Where answers and state go: the UI ([`Notifications`], from the control
/// loop) or the control loop ([`Relay`], from the executor).
trait Outbox: Send + Sync {
    fn send(&self, value: &Notification);
    /// Shows the saved configuration.
    fn config_changed(&self, core: &Core);
}

/// The UI's: delivers to the observer Qt attached.
#[derive(Default)]
struct Notifications {
    observer: Mutex<ObserverState>,
    idle: Condvar,
}

/// The executor's: what it sends goes to the control loop. Not bounded, so
/// sending never waits: the one serial executor produces little, and the
/// control loop takes it at once.
struct Relay {
    sender: mpsc::UnboundedSender<Completion>,
}

impl Relay {
    fn new(sender: mpsc::UnboundedSender<Completion>) -> Self {
        Self { sender }
    }

    fn relay(&self, completion: Completion) {
        let _ = self.sender.send(completion);
    }
}

impl Outbox for Relay {
    fn send(&self, value: &Notification) {
        self.relay(Completion::Notification(Box::new(value.clone())));
    }

    /// See [`Completion::ConfigChanged`].
    fn config_changed(&self, _core: &Core) {
        self.relay(Completion::ConfigChanged);
    }
}

impl Outbox for Notifications {
    fn send(&self, value: &Notification) {
        Notifications::send(self, value);
    }

    fn config_changed(&self, core: &Core) {
        self.send(&config_loaded(core));
    }
}

enum Completion {
    // Boxed: a notification is far larger than the other completions.
    Notification(Box<Notification>),
    RefreshAt(Instant),
    /// The configuration changed: the control loop reads it when it gets
    /// here. A copy taken by the executor could be older than a switch the
    /// control loop saved and showed meanwhile.
    ConfigChanged,
}

impl Notifications {
    fn send(&self, value: &Notification) {
        // Clone the observer under the lock, then invoke the callback with
        // no lock held: the callback must never re-enter us (detach during
        // delivery would deadlock on the same mutex).
        let mut state = lock(&self.observer);
        let observer = state.observer.as_ref().map(|o| (o.callback, o.context));
        if observer.is_some() {
            state.in_flight += 1;
        }
        drop(state);
        if let Some((callback, context)) = observer {
            let Some(data) = serde_json::to_string(value)
                .ok()
                .and_then(|json| CString::new(json).ok())
            else {
                self.finish_delivery();
                return;
            };
            // SAFETY: detachment waits for in-flight callbacks before returning.
            unsafe { callback(context as *mut c_void, data.as_ptr()) };
            self.finish_delivery();
        }
    }

    fn finish_delivery(&self) {
        let mut state = lock(&self.observer);
        state.in_flight -= 1;
        self.idle.notify_all();
    }

    fn observe(&self, observer: Option<Observer>) {
        let mut state = lock(&self.observer);
        state.observer = None;
        while state.in_flight != 0 {
            state = self
                .idle
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        state.observer = observer;
    }
}

/// A request from the UI, as the Qt client sends it (`{"op": …}`): one the
/// serial executor serves, or one the control loop does. Each queue takes
/// its own type, so a request can only go where it is served.
#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum Request {
    Executor(ExecutorRequest),
    Control(ControlRequest),
}

/// How long quitting may take, all told: the workers, the phone key's stop,
/// the sessions' close, the control loop's own tasks (their network waits
/// cancelled, their writes finished), a token refresh and its save
/// (`Core::unstoppable`). Its longest wait is bounded already: a request's
/// time limit, then the vault's prompt; past both, and a margin, something
/// is stuck: the app says so in its log and aborts. The UI is gone by then.
const SHUTDOWN_LIMIT: Duration = crate::http::TIMEOUT
    .saturating_add(crate::vault::PROMPT_LIMIT)
    .saturating_add(Duration::from_secs(10));

/// The app must end, asked once: by a panic (`crashlog::on_panic`), on
/// whatever task or thread, or by a long-lived task that ended before its
/// time (`supervised`). The UI is told (`CoreStopped`) and quits; the
/// runtime then shuts down as at any quit.
#[derive(Default)]
pub(crate) struct Stop {
    asked: CancellationToken,
    /// The first reason given.
    why: Mutex<Option<String>>,
}

impl Stop {
    pub(crate) fn request(&self, why: &str) {
        crate::sync::lock(&self.why).get_or_insert_with(|| why.to_string());
        self.asked.cancel();
    }

    /// The first reason given.
    fn reason(&self) -> String {
        crate::sync::lock(&self.why).clone().unwrap_or_default()
    }

    /// Tells the UI the app must end (`CoreStopped`): it quits.
    fn tell(&self, sink: &Notifications) {
        sink.send(&Notification::CoreStopped {
            reason: self.reason(),
        });
    }
}

/// Runs a task meant to last the app's life: ended before `shutdown`, it
/// asks the app to stop (a panic asks through the panic hook).
async fn supervised(
    name: &'static str,
    stop: Arc<Stop>,
    shutdown: CancellationToken,
    task: impl std::future::Future<Output = ()>,
) {
    task.await;
    if !shutdown.is_cancelled() {
        crate::keylog::log("core", &format!("{name} ended before its time: stopping"));
        stop.request(&format!("{name} ended"));
    }
}

/// Asked to stop, tells the UI (`CoreStopped`): it quits, and dropping the
/// runtime shuts it down as at any quit.
fn watch_stop(
    stop: &Arc<Stop>,
    shutdown: &CancellationToken,
    sink: &Arc<Notifications>,
) -> tokio::task::JoinHandle<()> {
    let (stop, shutdown, sink) = (Arc::clone(stop), shutdown.clone(), Arc::clone(sink));
    rt::spawn(async move {
        tokio::select! {
            () = stop.asked.cancelled() => {
                crate::keylog::log("core", &format!("stopping: {}", stop.reason()));
                stop.tell(&sink);
            }
            () = shutdown.cancelled() => {}
        }
    })
}

/// Runs `work` to its end within `limit`; past it, `stuck` is told which of
/// its steps (`step`, as `work` sets it) it was at.
fn finish_within<Work>(
    limit: Duration,
    step: &Mutex<&'static str>,
    work: Work,
    stuck: impl FnOnce(&'static str),
) where
    Work: std::future::Future<Output = ()> + Send,
{
    // Its timer made on the runtime: a `Drop` calls this on the UI thread,
    // outside it.
    if rt::block_on(async move { tokio::time::timeout(limit, work).await }).is_err() {
        stuck(*crate::sync::lock(step));
    }
}

/// What the serial executor serves, one at a time: radio work, and what
/// must not overlap it.
#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum ExecutorRequest {
    Run {
        request_id: String,
        cmd: String,
        args: Vec<String>,
        /// `cmd`, parsed once at `submit` for every step after it (the way,
        /// the checks, the run); `None` for one this build does not know.
        #[serde(skip)]
        command: Option<crate::commands::Command>,
        #[serde(default)]
        refresh_status: bool,
        /// For `add-key`: the name the app gives the key (the car keeps
        /// none), saved once the car has it.
        #[serde(default)]
        key_name: String,
        /// The car configured when it was asked for (`submit`): the VIN
        /// may change before its turn.
        #[serde(skip)]
        vin: Option<crate::ids::Vin>,
        /// The one command's place (`Slot`), until it is answered.
        #[serde(skip)]
        slot: Option<SlotGuard>,
        /// Which way it goes: decided at its turn, or settled by one that
        /// failed (`Way`).
        #[serde(skip)]
        way: Way,
    },
    /// Key generation and pairing hold the one command's place too
    /// (`Slot`): an Unlock tapped meanwhile is refused, not run long after.
    GenerateKey {
        request_id: String,
        force: bool,
        #[serde(skip)]
        slot: Option<SlotGuard>,
    },
    Pair {
        request_id: String,
        #[serde(skip)]
        slot: Option<SlotGuard>,
    },
    SetConfig {
        vin: String,
        model: String,
        key_name: String,
        connect_timeout_sec: i32,
        command_timeout_sec: i32,
        cover_left_action: Option<crate::cover_action::CoverAction>,
        cover_right_action: Option<crate::cover_action::CoverAction>,
    },
    /// The dashboard's status, its four parts in one command
    /// (`Core::read_status`): answered as a command (`CommandFinished`),
    /// one JSON object by part.
    Status {
        request_id: String,
        /// As `Run`'s.
        #[serde(skip)]
        vin: Option<crate::ids::Vin>,
        /// As `Run`'s.
        #[serde(skip)]
        slot: Option<SlotGuard>,
    },
    ShareDestination {
        request_id: String,
        text: String,
        /// The car configured when it was asked for, as `Run`'s.
        #[serde(skip)]
        vin: Option<crate::ids::Vin>,
        /// As `Run`'s.
        #[serde(skip)]
        slot: Option<SlotGuard>,
        /// As `Run`'s.
        #[serde(skip)]
        way: Way,
    },
}

pub(crate) use crate::core::Way;

/// One command at a time, whichever way it goes (`submit`): another asked
/// for meanwhile is refused (`BUSY`), so none can land after one asked for
/// later (an unlock through a slow Home Assistant after a lock at the car).
/// The UI shows it running and waits. A dashboard status read changes
/// nothing: an action asked for meanwhile takes its place, and cuts it short
/// if it goes through the internet (`run_remote`); over Bluetooth it stops
/// after the part being read (`Core::bluetooth_status`): cutting a part
/// would drop the car's link.
#[derive(Default)]
pub(crate) struct Slot(Mutex<Option<Held>>);

struct Held {
    /// Which taking it was: a guard frees only its own.
    taken: u64,
    read: bool,
    cut: CancellationToken,
}

/// The slot, taken for one command, until dropped (its answer given).
pub(crate) struct SlotGuard {
    slot: Arc<Slot>,
    taken: u64,
    /// Cancelled when an action took the place of this status read.
    cut: CancellationToken,
}

impl Slot {
    /// Takes it for a command (`read`: the dashboard's status reading), or `None`
    /// when another runs: but an action takes a read's.
    fn take(self: &Arc<Self>, read: bool) -> Option<SlotGuard> {
        static TAKEN: AtomicU64 = AtomicU64::new(0);
        let mut held = crate::sync::lock(&self.0);
        match held.as_ref() {
            None => {}
            Some(running) if running.read && !read => running.cut.cancel(),
            Some(_) => return None,
        }
        let taken = TAKEN.fetch_add(1, Ordering::SeqCst);
        let cut = CancellationToken::new();
        *held = Some(Held {
            taken,
            read,
            cut: cut.clone(),
        });
        Some(SlotGuard {
            slot: Arc::clone(self),
            taken,
            cut,
        })
    }
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        let mut held = crate::sync::lock(&self.slot.0);
        if held
            .as_ref()
            .is_some_and(|running| running.taken == self.taken)
        {
            *held = None;
        }
    }
}

/// A command's exit code when another ran (`Slot`): refused, or a status
/// read cut short for an action. The dashboard ends its reading quietly
/// (`FirstPage.qml`): the action's own refresh follows.
pub(crate) const EXIT_BUSY: i32 = 75;
const BUSY: &str = "not run: another command is running";
const CUT_SHORT: &str = crate::core::STATUS_CUT;

/// How long after a command asking for it the status is read again: the
/// car's state settles first.
const REFRESH_AFTER_COMMAND: Duration = Duration::from_millis(2500);

impl ExecutorRequest {
    /// The one command's place (`Slot`) a request holds: every one but a
    /// configuration's.
    fn slot_mut(&mut self) -> Option<&mut Option<SlotGuard>> {
        match self {
            Self::Run { slot, .. }
            | Self::Status { slot, .. }
            | Self::ShareDestination { slot, .. }
            | Self::GenerateKey { slot, .. }
            | Self::Pair { slot, .. } => Some(slot),
            Self::SetConfig { .. } => None,
        }
    }

    /// The car a request is for, configured when it was asked for: those
    /// sent to the car.
    fn vin_mut(&mut self) -> Option<&mut Option<crate::ids::Vin>> {
        match self {
            Self::Run { vin, .. }
            | Self::Status { vin, .. }
            | Self::ShareDestination { vin, .. } => Some(vin),
            Self::GenerateKey { .. } | Self::Pair { .. } | Self::SetConfig { .. } => None,
        }
    }

    /// Ends, with the command's request ID, when an action took this status
    /// read's place (`Slot`); never for anything else.
    fn cut_short(&self) -> impl std::future::Future<Output = String> + 'static {
        let cut = match self {
            ExecutorRequest::Status {
                request_id,
                slot: Some(slot),
                ..
            } => Some((request_id.clone(), slot.cut.clone())),
            _ => None,
        };
        async move {
            match cut {
                Some((request_id, cut)) => {
                    cut.cancelled().await;
                    request_id
                }
                None => std::future::pending().await,
            }
        }
    }
}

/// The answer to `request`, a command refused as another runs (`Slot`).
fn busy(request: ExecutorRequest) -> Notification {
    crate::keylog::log("core", &format!("command {BUSY}"));
    refuse(request, BUSY).unwrap_or_else(|| unreachable!("only commands take the slot"))
}

/// A command (or a shared destination) not run, answered as its kind is,
/// with `why`; `None` for any other request.
fn refuse(request: ExecutorRequest, why: &str) -> Option<Notification> {
    match request {
        ExecutorRequest::ShareDestination { request_id, .. } => Some(Notification::ShareFinished {
            request_id,
            ok: false,
            output: String::new(),
            error: why.into(),
        }),
        ExecutorRequest::Run { request_id, .. } | ExecutorRequest::Status { request_id, .. } => {
            Some(refused(request_id, why))
        }
        ExecutorRequest::GenerateKey { request_id, .. } => Some(Notification::KeyGenerated {
            request_id,
            ok: false,
            pem: String::new(),
            error: why.into(),
            unusable: false,
        }),
        ExecutorRequest::Pair { request_id, .. } => Some(Notification::Paired {
            request_id,
            ok: false,
            output: String::new(),
            error: why.into(),
        }),
        ExecutorRequest::SetConfig { .. } => None,
    }
}

/// A command's answer when it did not run as another did (`EXIT_BUSY`).
fn refused(request_id: String, why: &str) -> Notification {
    Notification::CommandFinished {
        request_id,
        ok: false,
        stdout: String::new(),
        stderr: why.into(),
        exit_code: EXIT_BUSY,
        via: "",
    }
}

/// What the control loop serves at once.
#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum ControlRequest {
    /// Applies the status-notification settings on their own (Settings
    /// switches take effect without the page's Save), at once: saving them
    /// never waits for the executor or the lifecycle gate.
    SetNotification {
        enabled: bool,
        actions: Vec<crate::cover_action::CoverAction>,
    },
    /// Sets whether the phone may sleep while the car is away (honoured
    /// only with bluetoothd's `ConnectDevice`). Applied like
    /// [`ControlRequest::SetNotification`].
    SetPhoneMaySleep {
        enabled: bool,
    },
    /// Settings → "Check for updates". Turning it on keeps a skipped release.
    SetUpdateCheck {
        enabled: bool,
    },
    /// Settings → Home Assistant: find the car there with this token and,
    /// once found, send commands through it out of Bluetooth range.
    /// Answered by `HomeAssistantConnected`, then the configuration.
    ConnectHomeAssistant {
        request_id: String,
        url: String,
        token: String,
    },
    /// Settings → Away from the car: Bluetooth only, Home Assistant or the
    /// Fleet API (as connected before); the others keep their settings.
    SetRemote {
        mode: crate::config::RemoteMode,
    },
    /// Deletes Home Assistant's token and settings.
    ForgetHomeAssistant,
    /// Starts a Fleet API login with the user's developer app; answered by
    /// `fleet_login_started` with Tesla's login page.
    StartFleetLogin {
        request_id: String,
        client_id: String,
        client_secret: String,
        redirect_uri: String,
        region: crate::config::Region,
    },
    /// The redirect address the login's web view stopped at; answered by
    /// `fleet_connected`.
    FinishFleetLogin {
        request_id: String,
        url: String,
    },
    /// Checks the Fleet API login works now; answered by `fleet_connected`.
    CheckFleet {
        request_id: String,
    },
    /// Deletes the Fleet API's refresh token and settings.
    ForgetFleet,
    /// The login page closed without a login: the one under way (its
    /// client secret) is dropped.
    CancelFleetLogin,
    /// "What's new": the versions not seen yet (`unseen`), or all of them.
    /// Answered by `Changelog`.
    Changelog {
        request_id: String,
        unseen: bool,
    },
    /// "What's new" was shown: it is not due again until the next version.
    ChangelogSeen,
    /// Names a key of the car (an empty name forgets it).
    SetKeyName {
        public_key: String,
        name: String,
    },
    /// A `tesla.com/_ak/<domain>` link: fetch that app's public key, to
    /// add to the car (AppKeyPage.qml). Answered by `AppKeyFetched`.
    FetchAppKey {
        request_id: String,
        domain: String,
    },
    /// The update notification's "Skip this version": only a newer release
    /// notifies again.
    SkipUpdate {
        version: crate::update::Version,
    },
    GetConfig,
    ExportAutomagic {
        documents_dir: String,
    },
    PreviewDestination {
        request_id: String,
        text: String,
    },
    ApplicationState {
        state: AppState,
    },
    LogUi {
        message: String,
    },
    Snapshot,
    Shutdown,
}

/// `Qt::ApplicationState`, as named by the Qt client.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, strum::Display)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub(crate) enum AppState {
    Active,
    Inactive,
    Hidden,
    Suspended,
    #[serde(other)]
    Unknown,
}

pub struct Runtime {
    requests: mpsc::Sender<ControlRequest>,
    ble_requests: mpsc::Sender<ExecutorRequest>,
    ble_worker: tokio::task::JoinHandle<()>,
    /// Commands through Home Assistant or Tesla: their own serial queue, so
    /// their network waits (up to 90 s) do not hold up the serial executor.
    remote_requests: mpsc::Sender<ExecutorRequest>,
    remote_worker: tokio::task::JoinHandle<()>,
    /// The one command running (`Slot`).
    slot: Arc<Slot>,
    /// Ends the control loop at once, and the executor at its next check.
    shutdown: CancellationToken,
    core: Arc<Core>,
    notifications: Arc<Notifications>,
    worker: tokio::task::JoinHandle<()>,
    /// The control loop's own tasks (`detach`).
    detached: Arc<Detached>,
    /// Asked by a panic or a task ended early (`Stop`).
    stop: Arc<Stop>,
    /// Tells the UI when the app must stop.
    stop_watch: tokio::task::JoinHandle<()>,
    keepalive: Option<CpuKeepAlive>,
    /// Asks for a locked key after the phone unlock.
    unlock: Option<UnlockWatch>,
    update: Option<UpdateChecker>,
    /// What the unlock watch tells the executor, for tests that unlock.
    #[cfg(test)]
    lifecycle: Arc<Lifecycle>,
}

impl Runtime {
    /// `stop`: what a panic asks (`crashlog::on_panic`), made before the
    /// runtime's first task.
    pub(crate) fn new(core: Core, stop: Arc<Stop>) -> Self {
        Self::launch_with(core, true, stop)
    }

    #[cfg(test)]
    fn launch(core: Core, enable_lease: bool) -> Self {
        Self::launch_with(core, enable_lease, Arc::default())
    }

    fn launch_with(core: Core, enable_lease: bool, stop: Arc<Stop>) -> Self {
        let core = Arc::new(core);
        let keepalive = enable_lease.then(|| CpuKeepAlive::new(Arc::clone(&core)));
        let notifications = Arc::new(Notifications::default());
        let sink = Arc::clone(&notifications);
        let (requests, receiver) = mpsc::channel(64);
        let (ble_requests, ble_receiver) = mpsc::channel(64);
        let (remote_requests, remote_receiver) = mpsc::channel(64);
        let (completed, completions) = mpsc::unbounded_channel();
        let shutdown = CancellationToken::new();
        let lifecycle = Arc::new(Lifecycle {
            resume: AtomicBool::new(false),
            stopped: AtomicU64::new(0),
            ask_key: AtomicBool::new(false),
            unlocked: AtomicBool::new(false),
            wakeup: Notify::new(),
        });
        #[cfg(test)]
        let unlocked = Arc::clone(&lifecycle);
        let unlock =
            (enable_lease && core.key_locked()).then(|| Lifecycle::watch_unlock(&lifecycle));
        // Not in tests, as the lease: it would ask GitHub.
        let update = enable_lease.then(|| {
            let sink = Arc::clone(&sink);
            UpdateChecker::start(Arc::clone(&core), move |notification| {
                sink.send(notification);
            })
        });
        // The serial executor runs the work that must not overlap (commands,
        // pairing, key generation, the configuration changes that affect the
        // phone key, presence restarts) one request at a time, for the app's
        // whole life. The Settings switches and the car's address are saved
        // from the control loop.
        let ble_worker = {
            let (core, shutdown, lifecycle) =
                (Arc::clone(&core), shutdown.clone(), Arc::clone(&lifecycle));
            let relay = Relay::new(completed.clone());
            let remote = remote_requests.clone();
            let watched = (Arc::clone(&stop), shutdown.clone());
            rt::spawn(supervised(
                "the Bluetooth executor",
                watched.0,
                watched.1,
                async move {
                    let queues = (ble_receiver, remote);
                    run_ble(&core, queues, &relay, &shutdown, &lifecycle).await;
                },
            ))
        };
        // Commands through Home Assistant or Tesla, one at a time, beside
        // the serial executor: the network waits there, not Bluetooth work.
        let remote_worker = {
            let (core, shutdown) = (Arc::clone(&core), shutdown.clone());
            let relay = Relay::new(completed.clone());
            let ble = ble_requests.clone();
            let watched = (Arc::clone(&stop), shutdown.clone());
            rt::spawn(supervised(
                "the internet executor",
                watched.0,
                watched.1,
                async move {
                    run_remote(&core, remote_receiver, &ble, &relay, &shutdown).await;
                },
            ))
        };
        let detached = Arc::new(Detached::default());
        let worker = {
            let (core, shutdown) = (Arc::clone(&core), shutdown.clone());
            let detached = Arc::clone(&detached);
            // For the tasks the control loop starts: what they report comes
            // back through it, in order with what it saves and shows.
            let relay = Arc::new(Relay::new(completed));
            let watched = (Arc::clone(&stop), shutdown.clone());
            let sink = Arc::clone(&sink);
            rt::spawn(supervised(
                "the control loop",
                watched.0,
                watched.1,
                async move {
                    let channels = Channels {
                        receiver,
                        completions,
                        relay,
                        detached,
                    };
                    run(&core, channels, &sink, &shutdown, &lifecycle).await;
                },
            ))
        };
        let stop_watch = watch_stop(&stop, &shutdown, &sink);
        Self {
            requests,
            ble_requests,
            ble_worker,
            remote_requests,
            remote_worker,
            slot: Arc::default(),
            shutdown,
            core,
            notifications,
            worker,
            detached,
            stop,
            stop_watch,
            keepalive,
            unlock,
            update,
            #[cfg(test)]
            lifecycle: unlocked,
        }
    }

    pub(crate) fn submit(&self, json: &str) -> bool {
        if self.shutdown.is_cancelled() {
            return false;
        }
        serde_json::from_str(json).is_ok_and(|request| match request {
            Request::Control(ControlRequest::Shutdown) => {
                self.begin_shutdown();
                true
            }
            Request::Executor(mut request) => {
                if let ExecutorRequest::Run { cmd, command, .. } = &mut request {
                    *command = cmd.parse().ok();
                }
                // Only the dashboard's status reading gives way to an action:
                // any other command (a Diagnostics read too) is one the user
                // asked for, and is waited for.
                let read = matches!(request, ExecutorRequest::Status { .. });
                if request.slot_mut().is_some() {
                    let Some(taken) = self.slot.take(read) else {
                        // Answered at once: the UI shows it as refused.
                        self.notifications.send(&busy(request));
                        return true;
                    };
                    if let Some(slot) = request.slot_mut() {
                        *slot = Some(taken);
                    }
                }
                if let Some(vin) = request.vin_mut() {
                    *vin = self.core.vin();
                }
                if remote(&self.core, &request) {
                    &self.remote_requests
                } else {
                    &self.ble_requests
                }
                .try_send(request)
                .is_ok()
            }
            Request::Control(request) => self.requests.try_send(request).is_ok(),
        })
    }

    /// Stops admission and cancels protocol work without blocking the caller.
    fn begin_shutdown(&self) {
        // Ends the executor's wait, and the control loop's.
        self.shutdown.cancel();
        self.core.cancel_session();
    }

    /// # Safety
    /// The context must remain live until detachment returns. Callbacks must
    /// copy the borrowed JSON and enqueue UI work; never block or re-enter us.
    pub(crate) unsafe fn observe(&self, callback: Option<UiCallback>, context: *mut c_void) {
        self.notifications
            .observe(callback.map(|callback| Observer {
                callback,
                context: context as usize,
            }));
        if callback.is_some() {
            // A stop asked before the UI was there (a task's panic at
            // startup): said now, or it would go unseen.
            if self.stop.asked.is_cancelled() {
                self.stop.tell(&self.notifications);
                return;
            }
            // Snapshot must never be silently dropped: without "initialized"
            // the UI spinners never stop. try_send first (never block the UI
            // thread on a full control queue); on Full, deliver "initialized"
            // directly. The next state change publishes phone-key state.
            match self.requests.try_send(ControlRequest::Snapshot) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(_)) => self
                    .notifications
                    .send(&Notification::Initialized { ok: true }),
                // The control loop is gone: it asked to stop (`supervised`),
                // or is about to.
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    self.stop.request("the control loop ended");
                    self.stop.tell(&self.notifications);
                }
            }
        }
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        // Detach before joining so shutdown cannot call into a destroyed UI.
        self.notifications.observe(None);
        self.unlock.take();
        self.update.take();
        self.begin_shutdown();
        // Dropped on the UI thread at exit. Everything ends (the workers,
        // which stop the phone key and close the sessions; the control
        // loop's tasks, their network waits cancelled, their writes
        // finished), within `SHUTDOWN_LIMIT`: past it, something is stuck,
        // and the app aborts, saying where.
        let step = Mutex::new("the control loop");
        let (worker, remote, ble, watch) = (
            &mut self.worker,
            &mut self.remote_worker,
            &mut self.ble_worker,
            &mut self.stop_watch,
        );
        let detached = &self.detached;
        let unstoppable = &self.core.unstoppable;
        finish_within(
            SHUTDOWN_LIMIT,
            &step,
            async {
                let _ = worker.await;
                *crate::sync::lock(&step) = "the internet executor";
                let _ = remote.await;
                *crate::sync::lock(&step) = "the Bluetooth executor (the phone key's stop)";
                let _ = ble.await;
                *crate::sync::lock(&step) = "the control loop's tasks";
                detached.finish().await;
                *crate::sync::lock(&step) = "a token refresh";
                unstoppable.close();
                unstoppable.wait().await;
                let _ = watch.await;
            },
            |stuck| {
                crate::keylog::log("core", &format!("quitting stuck at {stuck}: aborting"));
                std::process::abort();
            },
        );
        // The worker stopped mode before this releases the lease and drops
        // the core's reference (which, the last, reaps Go; a task still
        // running past its grace holds another).
        self.keepalive.take();
    }
}

struct PhoneState {
    active: bool,
    status: String,
    link: PhoneKeyLink,
    generation: u64,
    away: crate::phone_key::AwayDeadline,
}

impl Default for PhoneState {
    /// Before the phone key is started.
    fn default() -> Self {
        Self {
            active: false,
            status: "Phone key inactive".into(),
            link: PhoneKeyLink::Stopped,
            generation: 0,
            away: crate::phone_key::AwayDeadline::default(),
        }
    }
}

impl PhoneState {
    fn publish(&self, sink: &dyn Outbox) {
        sink.send(&self.state());
    }

    fn state(&self) -> Notification {
        Notification::PhoneKeyState {
            active: self.active,
            link: self.link,
            status: self.status.clone(),
            generation: self.generation,
        }
    }

    fn publish_due_away(&mut self, core: &Core, sink: &dyn Outbox, now: Instant) {
        let vin = core.vin();
        if self.away.take_due(now, vin, core.session_generation()) {
            let kind = PresenceEvent::AwayConfirmed;
            crate::keylog::log(
                "presence",
                &format!("{kind} vin={}", vin.map_or_default(|vin| vin.to_string())),
            );
            sink.send(&Notification::PhoneKeyEvent {
                kind,
                vin,
                time: crate::keylog::utc_stamp(),
                error: String::new(),
                generation: core.session_generation(),
            });
        }
    }

    fn accept_completion(&mut self, core: &Core, event: &Notification) -> bool {
        if let Notification::PhoneKeyEvent {
            kind,
            vin,
            generation,
            ..
        } = event
        {
            if !crate::lifecycle::is_current(*generation, core.session_generation()) {
                return false;
            }
            self.away.observe(*kind, *vin, *generation, Instant::now());
        }
        if let Notification::PhoneKeyState {
            active,
            link,
            status,
            generation,
        } = event
        {
            // A start's late "scanning" must not undo what the phone key
            // reported since (connected), but follows a start that failed
            // (the key storage locked, then unlocked).
            if !crate::lifecycle::is_current(*generation, core.session_generation())
                || *generation < self.generation
                || (*generation != 0
                    && *generation == self.generation
                    && *link == PhoneKeyLink::Scanning
                    && self.active)
            {
                return false;
            }
            self.generation = *generation;
            self.active = *active;
            self.status.clone_from(status);
            self.link = *link;
        }
        true
    }

    async fn start(&mut self, core: &Core, sink: &dyn Outbox) {
        let result = core.start_phone_key().await;
        self.generation = core.session_generation();
        self.started(result, sink);
    }

    fn started(&mut self, result: Result<(), crate::error::OperationError>, sink: &dyn Outbox) {
        match result {
            Ok(()) => {
                self.active = true;
                self.status = "Phone key scanning".into();
                self.link = PhoneKeyLink::Scanning;
            }
            Err(error) => {
                self.active = false;
                self.status = error.to_string();
                self.link = match error {
                    crate::error::OperationError::NotPaired => PhoneKeyLink::Unpaired,
                    crate::error::OperationError::BluetoothOff(_) => PhoneKeyLink::BluetoothOff,
                    _ => PhoneKeyLink::Error,
                };
            }
        }
        self.publish(sink);
    }

    /// Publishes queued presence events. Returns whether a stop was recorded
    /// in `stopped`, i.e. whether the BLE executor must be woken.
    fn poll(&mut self, core: &Core, sink: &dyn Outbox, stopped: &AtomicU64) -> bool {
        let mut stop_seen = false;
        while let Some(event) = core.drain_phone_key_event() {
            if !crate::lifecycle::is_current(event.generation, core.session_generation()) {
                continue;
            }
            self.generation = event.generation;
            if event.kind == PresenceEvent::Stopped {
                stopped.fetch_max(event.generation, Ordering::SeqCst);
                stop_seen = true;
            }
            crate::keylog::log(
                "presence",
                &if event.error.is_empty() {
                    event.kind.to_string()
                } else {
                    format!("{} error={}", event.kind, event.error)
                },
            );
            self.away.observe(
                event.kind,
                Some(event.vin),
                event.generation,
                Instant::now(),
            );
            let (active, link, status) = match event.kind {
                PresenceEvent::Near => (
                    Some(true),
                    PhoneKeyLink::Connected,
                    Some("Phone key connected".to_string()),
                ),
                PresenceEvent::AuthOk => (
                    None,
                    PhoneKeyLink::Authorized,
                    Some("Phone key authorized".to_string()),
                ),
                PresenceEvent::Restarted => (
                    Some(true),
                    PhoneKeyLink::Scanning,
                    Some("Phone key scanning".to_string()),
                ),
                PresenceEvent::Far | PresenceEvent::Disconnected => (
                    None,
                    PhoneKeyLink::Scanning,
                    Some("Phone key scanning".to_string()),
                ),
                PresenceEvent::Stopped => (
                    Some(false),
                    PhoneKeyLink::Stopped,
                    Some(with_error("Phone key stopped", &event.error)),
                ),
                PresenceEvent::Error | PresenceEvent::AuthFailed => (
                    None,
                    PhoneKeyLink::Error,
                    Some(with_error("Phone key error", &event.error)),
                ),
                PresenceEvent::Inside | PresenceEvent::AwayConfirmed => (None, self.link, None),
            };
            if let Some(active) = active {
                self.active = active;
            }
            self.link = if event.bluetooth_off {
                PhoneKeyLink::BluetoothOff
            } else {
                link
            };
            if let Some(status) = status {
                self.status = status;
            }
            let time = if event.time.is_empty() {
                crate::keylog::utc_stamp()
            } else {
                event.time
            };
            sink.send(&Notification::PhoneKeyEvent {
                kind: event.kind,
                vin: Some(event.vin),
                time,
                error: event.error,
                generation: event.generation,
            });
            self.publish(sink);
        }
        if let Some(status) = core.take_body_status() {
            if crate::lifecycle::is_current(status.generation, core.session_generation()) {
                sink.send(&Notification::VehicleStatus {
                    vin: Some(status.vin),
                    command: "body-controller-state".into(),
                    stdout: status.json,
                });
            }
        }
        stop_seen
    }
}

/// State the control loop shares with the BLE executor.
struct Lifecycle {
    /// The phone woke from suspend: the session is recycled.
    resume: AtomicBool,
    /// The generation of a presence that stopped, for maintenance.
    stopped: AtomicU64,
    /// The app came to the front: read a locked key storage again, unless
    /// a prompt was dismissed just now (`Core::key_prompt_due`).
    ask_key: AtomicBool,
    /// The phone was unlocked: read a locked key storage again, the pause
    /// aside. The unlock opens the storage, and asks once: spent on the
    /// pause of startup's failed read, the phone key stayed off.
    unlocked: AtomicBool,
    /// Has the executor look at the flags above; one stored wake-up at most,
    /// so none is lost and repeated ones merge, as the flags do.
    wakeup: Notify,
}

impl Lifecycle {
    fn wake(&self) {
        self.wakeup.notify_one();
    }

    /// Watches for the phone's unlock: started before the first after a
    /// boot (autostart), the key storage still locked.
    fn watch_unlock(lifecycle: &Arc<Self>) -> UnlockWatch {
        let lifecycle = Arc::clone(lifecycle);
        UnlockWatch::start(move || lifecycle.device_unlocked())
    }

    /// The phone was unlocked (`UnlockWatch`): a locked key storage is read
    /// again.
    fn device_unlocked(&self) {
        self.unlocked.store(true, Ordering::SeqCst);
        self.wake();
    }
}

fn export_failed(error: String) -> Notification {
    Notification::AutomagicExportFinished {
        ok: false,
        path: String::new(),
        error,
    }
}

fn with_error(status: &str, error: &str) -> String {
    if error.is_empty() {
        status.into()
    } else {
        format!("{status}: {error}")
    }
}

enum Wake {
    Request(Option<ControlRequest>),
    Completion(Option<Completion>),
    Timer,
    Presence,
    Export(Notification),
}

async fn wait_wake(
    core: &Core,
    receiver: &mut mpsc::Receiver<ControlRequest>,
    completions: &mut mpsc::UnboundedReceiver<Completion>,
    export: Option<&mut tokio::task::JoinHandle<Notification>>,
    deadline: Option<Instant>,
    shutdown: &CancellationToken,
) -> Wake {
    tokio::select! {
        biased;
        () = shutdown.cancelled() => Wake::Request(None),
        request = receiver.recv() => Wake::Request(request),
        finished = rt::if_some(export) => Wake::Export(finished.unwrap_or_else(|_| {
            export_failed("Automagic export failed".into())
        })),
        completion = completions.recv() => Wake::Completion(completion),
        () = rt::sleep_until(deadline) => Wake::Timer,
        () = core.wait_phone_key_event() => Wake::Presence,
    }
}

/// The control loop's channels: its requests, the completions relayed to
/// it, and its own relay for the tasks it starts.
struct Channels {
    receiver: mpsc::Receiver<ControlRequest>,
    completions: mpsc::UnboundedReceiver<Completion>,
    relay: Arc<Relay>,
    detached: Arc<Detached>,
}

/// The tasks the control loop starts (`detach`): a login, a connect, a
/// forget. Quitting waits for them a moment (`Runtime`'s drop): one cut
/// between the vault's delete and its store would lose a token.
#[derive(Default)]
struct Detached(tokio_util::task::TaskTracker);

impl Detached {
    fn spawn<Task>(&self, task: Task)
    where
        Task: std::future::Future<Output = ()> + Send + 'static,
    {
        drop(rt::spawn(self.0.track_future(task)));
    }

    /// Waits for the tasks still running: at quit, their network waits are
    /// cancelled (`Core::until_quit`), their writes end.
    async fn finish(&self) {
        self.0.close();
        self.0.wait().await;
    }
}

#[expect(clippy::too_many_lines)]
async fn run(
    core: &Arc<Core>,
    channels: Channels,
    sink: &Arc<Notifications>,
    shutdown: &CancellationToken,
    lifecycle: &Lifecycle,
) {
    let Channels {
        mut receiver,
        mut completions,
        relay,
        detached,
    } = channels;
    // The tasks it starts (downloads, Home Assistant): they report through
    // the loop, never to the UI directly.
    let tasks = Tasks {
        relay: &relay,
        core,
        detached: &detached,
    };
    let core: &Core = core;
    let sink: &Notifications = sink;
    let mut phone = PhoneState::default();
    let mut refresh_at = None;
    let mut suspended = false;
    // The time the phone had slept at the state change before.
    let mut slept = crate::suspendlog::asleep();
    let mut export: Option<tokio::task::JoinHandle<Notification>> = None;
    loop {
        if shutdown.is_cancelled() {
            break;
        }
        // Drain already queued presence events before expiring a deadline, so
        // an inside event at the boundary wins over delayed-away publication.
        if phone.poll(core, sink, &lifecycle.stopped) {
            lifecycle.wake();
        }
        let now = Instant::now();
        phone.publish_due_away(core, sink, now);
        if refresh_at.is_some_and(|deadline| now >= deadline) {
            refresh_at = None;
            sink.send(&Notification::StatusRefreshRequested);
        }
        // Woken by what happens, not polled: presence events, requests and
        // completions each wake it, so it sleeps until one of its own two
        // deadlines, if any.
        let deadline = [refresh_at, phone.away.deadline()]
            .into_iter()
            .flatten()
            .min();
        let wake = wait_wake(
            core,
            &mut receiver,
            &mut completions,
            export.as_mut(),
            deadline,
            shutdown,
        )
        .await;
        if shutdown.is_cancelled() {
            break;
        }
        match wake {
            // The executor ends only on a shutdown; a panic asks the app to
            // stop (the panic hook, `Stop`), which then quits.
            Wake::Request(Some(ControlRequest::Shutdown) | None) | Wake::Completion(None) => break,
            // Presence events are drained at the top of the loop.
            Wake::Timer | Wake::Presence => (),
            Wake::Export(event) => {
                export = None;
                sink.send(&event);
            }
            Wake::Request(Some(ControlRequest::ExportAutomagic { documents_dir })) => {
                if export.is_some() {
                    sink.send(&export_failed(
                        "An Automagic export is already in progress".into(),
                    ));
                    continue;
                }
                // Filesystem I/O must not stall either the serial control loop
                // or BLE maintenance. There is at most one export task.
                export = Some(tokio::task::spawn_blocking(
                    move || match crate::automagic::export(std::path::Path::new(&documents_dir)) {
                        Ok(path) => Notification::AutomagicExportFinished {
                            ok: true,
                            path: path.to_string_lossy().into_owned(),
                            error: String::new(),
                        },
                        Err(error) => export_failed(error.to_string()),
                    },
                ));
            }
            Wake::Completion(Some(Completion::RefreshAt(deadline))) => refresh_at = Some(deadline),
            Wake::Completion(Some(Completion::ConfigChanged)) => {
                sink.config_changed(core);
            }
            Wake::Completion(Some(Completion::Notification(event))) => {
                if phone.accept_completion(core, &event) {
                    sink.send(&event);
                }
            }
            Wake::Request(Some(ControlRequest::ApplicationState { state })) => {
                crate::keylog::log("ui", &format!("applicationState={state}"));
                // Sailfish never says Suspended: the phone slept since the
                // state before if its time asleep grew (a clock set forward
                // does not move it).
                let now_slept = crate::suspendlog::asleep();
                // Long enough to have missed the car, not a moment the
                // kernel took to suspend and wake for a timer.
                let asleep = crate::suspendlog::asleep_between(slept, now_slept);
                if asleep.is_some_and(|asleep| asleep > Duration::from_secs(10)) {
                    suspended = true;
                }
                slept = now_slept;
                if state == AppState::Suspended {
                    suspended = true;
                } else if state == AppState::Active && suspended {
                    suspended = false;
                    lifecycle.resume.store(true, Ordering::SeqCst);
                    lifecycle.wake();
                }
                if state == AppState::Active && core.key_prompt_due() {
                    lifecycle.ask_key.store(true, Ordering::SeqCst);
                    lifecycle.wake();
                }
            }
            Wake::Request(Some(ControlRequest::LogUi { message })) => {
                crate::keylog::log("ui", &message);
            }
            Wake::Request(Some(ControlRequest::Snapshot)) => {
                sink.send(&Notification::Initialized { ok: true });
                phone.publish(sink);
            }
            Wake::Request(Some(ControlRequest::SetNotification { enabled, actions })) => {
                save_notification(core, enabled, &actions, sink);
            }
            Wake::Request(Some(ControlRequest::SetPhoneMaySleep { enabled })) => {
                save_phone_may_sleep(core, enabled, sink);
            }
            Wake::Request(Some(ControlRequest::SetUpdateCheck { enabled })) => {
                let check = match (enabled, core.update_check()) {
                    (false, _) => UpdateCheck::Off,
                    (true, UpdateCheck::Off) => UpdateCheck::default(),
                    (true, on) => on,
                };
                save_update_check(core, check, sink);
            }
            Wake::Request(Some(ControlRequest::ConnectHomeAssistant {
                request_id,
                url,
                token,
            })) => {
                // Over the network: its own task, so the control loop goes on.
                tasks.spawn(move |sink, core| async move {
                    // Wiped once used, as the Tesla client secret is.
                    let token = zeroize::Zeroizing::new(token);
                    let connected = core.connect_home_assistant(&url, &token).await;
                    match &connected {
                        Ok(done) => crate::keylog::log(
                            "core",
                            &format!(
                                "Home Assistant connected: {} controls, {} telemetry readings",
                                done.controls, done.readings
                            ),
                        ),
                        Err(error) => crate::keylog::log(
                            "core",
                            &format!("Home Assistant not connected: {error}"),
                        ),
                    }
                    let (ok, done, error) = answer(connected);
                    sink.send(&Notification::HomeAssistantConnected {
                        request_id,
                        ok,
                        controls: done.controls,
                        readings: done.readings,
                        error,
                        warning: done.warning.unwrap_or_default(),
                    });
                    sink.config_changed(&core);
                });
            }
            Wake::Request(Some(ControlRequest::SetRemote { mode })) => {
                let done = core.set_remote(mode);
                if done.is_ok() {
                    crate::keylog::log("core", &format!("remote control: {mode:?}"));
                }
                saved(core, sink, "set_remote", "remote control", done);
            }
            Wake::Request(Some(ControlRequest::SetKeyName { public_key, name })) => {
                let done = core.set_key_name(&public_key, &name);
                saved(core, sink, "set_key_name", "key name", done);
            }
            Wake::Request(Some(ControlRequest::StartFleetLogin {
                request_id,
                client_id,
                client_secret,
                redirect_uri,
                region,
            })) => {
                // This copy wiped once used (the JSON it came in, the UI's
                // and the token request's are not).
                let client_secret = zeroize::Zeroizing::new(client_secret);
                let started =
                    core.start_fleet_login(&client_id, &client_secret, &redirect_uri, region);
                if let Err(error) = &started {
                    crate::keylog::log("core", &format!("Tesla login not started: {error}"));
                }
                let (ok, url, error) = answer(started);
                sink.send(&Notification::FleetLoginStarted {
                    request_id,
                    ok,
                    url,
                    error,
                });
            }
            Wake::Request(Some(ControlRequest::FinishFleetLogin { request_id, url })) => {
                // Over the network: its own task, so the control loop goes on.
                tasks.spawn(move |sink, core| async move {
                    let done = core.finish_fleet_login(&url).await;
                    fleet_connected(&sink, &core, request_id, "Tesla login", done);
                });
            }
            Wake::Request(Some(ControlRequest::CheckFleet { request_id })) => {
                tasks.spawn(move |sink, core| async move {
                    let done = core.check_fleet().await.map(|()| None);
                    fleet_connected(&sink, &core, request_id, "Tesla login check", done);
                });
            }
            Wake::Request(Some(ControlRequest::Changelog { request_id, unseen })) => {
                sink.send(&Notification::Changelog {
                    request_id,
                    releases: core.changelog(unseen),
                });
            }
            Wake::Request(Some(ControlRequest::ChangelogSeen)) => {
                if let Err(error) = core.mark_changelog_seen() {
                    crate::keylog::log("core", &format!("changelog not marked seen: {error}"));
                }
                sink.config_changed(core);
            }
            Wake::Request(Some(ControlRequest::CancelFleetLogin)) => core.cancel_fleet_login(),
            Wake::Request(Some(ControlRequest::ForgetFleet)) => {
                // The vault may prompt, and a refresh under way finishes
                // first: its own task, so the control loop goes on.
                tasks.spawn(move |sink, core| async move {
                    let done = core.forget_fleet().await;
                    forgotten(&*sink, "fleet_api", "Tesla login", done);
                    sink.config_changed(&core);
                });
            }
            Wake::Request(Some(ControlRequest::ForgetHomeAssistant)) => {
                // The vault may prompt: its own task.
                tasks.spawn(move |sink, core| async move {
                    let done = core.forget_home_assistant().await;
                    forgotten(&*sink, "home_assistant", "Home Assistant", done);
                    sink.config_changed(&core);
                });
            }
            Wake::Request(Some(ControlRequest::FetchAppKey { request_id, domain })) => {
                // A download: its own task, so the control loop goes on.
                // Quitting cancels it: it changes nothing.
                tasks.spawn(move |sink, core| async move {
                    let fetched = match core.until_quit(crate::appkey::fetch_for(&domain)).await {
                        Ok(fetched) => fetched,
                        Err(quitting) => return crate::keylog::log("core", &quitting),
                    };
                    if let Err(error) = &fetched {
                        crate::keylog::log("core", &format!("app key not fetched: {error}"));
                    }
                    let (ok, key, error) = answer(fetched);
                    sink.send(&Notification::AppKeyFetched {
                        request_id,
                        ok,
                        key,
                        error,
                    });
                });
            }
            Wake::Request(Some(ControlRequest::SkipUpdate { version })) => {
                save_update_check(
                    core,
                    UpdateCheck::On {
                        skip: Some(version),
                    },
                    sink,
                );
            }
            Wake::Request(Some(ControlRequest::GetConfig)) => sink.send(&config_loaded(core)),
            Wake::Request(Some(ControlRequest::PreviewDestination { request_id, text })) => {
                sink.send(&preview(request_id, &text));
            }
        }
    }
}

async fn run_ble(
    core: &Core,
    (mut receiver, remote_queue): (
        mpsc::Receiver<ExecutorRequest>,
        mpsc::Sender<ExecutorRequest>,
    ),
    sink: &Relay,
    shutdown: &CancellationToken,
    lifecycle: &Lifecycle,
) {
    let mut phone = PhoneState::default();
    if !shutdown.is_cancelled() {
        phone.start(core, sink).await;
    }
    loop {
        if shutdown.is_cancelled() {
            break;
        }
        if lifecycle.resume.swap(false, Ordering::SeqCst) {
            core.handle_resume().await;
            phone.start(core, sink).await;
        }
        // Asked again here, not only when the flag was set: a prompt shown
        // since (the one whose dismissal brought the app to the front, or
        // a command's) and dismissed is not shown again within the pause.
        let unlocked = lifecycle.unlocked.swap(false, Ordering::SeqCst);
        let asked = lifecycle.ask_key.swap(false, Ordering::SeqCst);
        if (unlocked && core.key_locked()) || (asked && core.key_prompt_due()) {
            core.unlock_key();
        }
        if core.phone_key_can_start_now() {
            phone.start(core, sink).await;
        }
        // One reading of the clock for "is a restart due" and the sleep
        // below: a deadline cannot pass between the two unseen.
        let now = Instant::now();
        if let Some(result) = core
            .maintain_phone_key_at(lifecycle.stopped.swap(0, Ordering::SeqCst), now)
            .await
        {
            phone.generation = core.session_generation();
            sink.send(&Notification::PhoneKeyEvent {
                kind: if result.is_ok() {
                    PresenceEvent::Restarted
                } else {
                    PresenceEvent::Stopped
                },
                generation: phone.generation,
                vin: core.vin(),
                time: crate::keylog::utc_stamp(),
                error: result
                    .as_ref()
                    .err()
                    .map_or_else(String::new, ToString::to_string),
            });
            phone.started(result, sink);
        }
        // Sleep until a request, a wake-up (resume, presence stopped, the
        // phone unlocked) or the scheduled presence retry: nothing else.
        // A deadline set by a restart that took its time is in the future of
        // this reading too, so slept until; one passed since wakes at once.
        let retry = rt::sleep_until(core.phone_key_retry_deadline_at(now));
        let request = tokio::select! {
            biased;
            () = shutdown.cancelled() => break,
            request = receiver.recv() => request,
            () = lifecycle.wakeup.notified() => continue,
            () = retry => continue,
        };
        match request {
            Some(request) => {
                // (Not taken once shut down: the wait above checks that first.)
                let refresh = asks_refresh(&request);
                // The phone key lost the car since it was asked: through
                // Home Assistant or Tesla now, on their queue.
                if remote(core, &request) {
                    hand_over(request, &remote_queue, sink);
                    continue;
                }
                // A status read is not cut short here, mid-part: that would
                // drop the link. It stops between parts (`bluetooth_status`).
                let (answer, follow_up) = match dispatch(core, request, sink).await {
                    Dispatched::Answered(answer, follow_up) => (answer, follow_up),
                    // Not sent over Bluetooth: the way out of range, on its
                    // worker, which answers it (and reads the status after).
                    Dispatched::Away(request) => {
                        hand_over(*request, &remote_queue, sink);
                        continue;
                    }
                    // Only the internet worker's (`dispatch_remote`): decided
                    // here, nothing is handed back. Were one, it is answered.
                    Dispatched::Back(request) => {
                        if let Some(refused) = refuse(*request, crate::core::UNREACHED) {
                            sink.send(&refused);
                        }
                        continue;
                    }
                };
                sink.send(&answer);
                match follow_up {
                    // A key generated or paired: every page shows it, not
                    // only the pairing page (left meanwhile, maybe).
                    FollowUp::StartPhoneKey => {
                        sink.config_changed(core);
                        phone.start(core, sink).await;
                    }
                    FollowUp::RestartPhoneKey => phone.start(core, sink).await,
                    follow_up => follow(core, sink, follow_up),
                }
                if refresh {
                    refresh_soon(sink);
                }
            }
            None => break,
        }
    }
    core.stop_phone_key().await;
    core.reap_session().await;
}

/// Whether `request` asks the dashboard's status to be read again after
/// it (`refresh_soon`).
fn asks_refresh(request: &ExecutorRequest) -> bool {
    matches!(
        request,
        ExecutorRequest::Run {
            refresh_status: true,
            ..
        }
    )
}

/// Has the status read again once the car's state settled.
fn refresh_soon(sink: &Relay) {
    sink.relay(Completion::RefreshAt(
        Instant::now() + REFRESH_AFTER_COMMAND,
    ));
}

/// What the control loop's own tasks share (`Tasks::spawn`).
struct Tasks<'a> {
    relay: &'a Arc<Relay>,
    core: &'a Arc<Core>,
    detached: &'a Detached,
}

impl Tasks<'_> {
    /// Runs `work` as a task of its own, so the control loop goes on
    /// (network requests, the vault's prompt): it reports through the
    /// relay, so what it says reaches the UI in order with the loop's own.
    /// Kept, for quitting to wait for.
    fn spawn<Work, Done>(&self, work: Work)
    where
        Work: FnOnce(Arc<Relay>, Arc<Core>) -> Done,
        Done: std::future::Future<Output = ()> + Send + 'static,
    {
        self.detached
            .spawn(work(Arc::clone(self.relay), Arc::clone(self.core)));
    }
}

/// Whether `request` is a command that goes through Home Assistant or
/// Tesla now (`Core::route`).
fn remote(core: &Core, request: &ExecutorRequest) -> bool {
    remote_route(core, request).is_some()
}

/// The way `request` goes through Home Assistant or Tesla now, if it does
/// (`Core::route`).
fn remote_route(core: &Core, request: &ExecutorRequest) -> Option<crate::core::Route> {
    use crate::core::Route;
    let route = match request {
        // Not sent over Bluetooth: the way out of range, the phone key's
        // reach aside (it heard the car, but no link came up).
        ExecutorRequest::Run {
            command,
            args,
            way: Way::Away,
            ..
        } => return core.way_away((*command)?, args),
        ExecutorRequest::Run {
            way: Way::Bluetooth,
            ..
        }
        | ExecutorRequest::ShareDestination {
            way: Way::Bluetooth,
            ..
        } => return None,
        ExecutorRequest::Run { command, args, .. } => core.route((*command)?, args),
        ExecutorRequest::Status { .. } => {
            core.route(crate::commands::Command::BodyControllerState, &[])
        }
        // Through Tesla, the only way a destination goes out of range: the
        // phone key's reach aside for one Bluetooth did not send.
        ExecutorRequest::ShareDestination { way: Way::Away, .. }
            if core.destination_can_go_away() =>
        {
            Route::Fleet
        }
        ExecutorRequest::ShareDestination { .. } if core.destination_goes_remote() => Route::Fleet,
        _ => return None,
    };
    (route != Route::Bluetooth).then_some(route)
}

/// Puts `request` on the other executor's queue; full, it is answered as
/// refused, as `submit` would have.
fn hand_over(request: ExecutorRequest, queue: &mpsc::Sender<ExecutorRequest>, sink: &Relay) {
    const FULL: &str = "not run: the request queue is full";
    if let Err(error) = queue.try_send(request) {
        if let Some(refused) = refuse(error.into_inner(), FULL) {
            sink.send(&refused);
        }
    }
}

/// Runs the commands through Home Assistant or Tesla, one at a time. A
/// command whose phone key connected meanwhile goes back to the serial
/// executor, for Bluetooth. Quitting drops the one under way: network
/// requests, which nothing else ends, rather than wait (up to 90 s for Home
/// Assistant; its internet link closes itself, `run_over_internet`).
async fn run_remote(
    core: &Core,
    mut receiver: mpsc::Receiver<ExecutorRequest>,
    ble_queue: &mpsc::Sender<ExecutorRequest>,
    sink: &Relay,
    shutdown: &CancellationToken,
) {
    loop {
        let request = tokio::select! {
            biased;
            () = shutdown.cancelled() => break,
            request = receiver.recv() => request,
        };
        let Some(request) = request else { break };
        let Some(route) = remote_route(core, &request) else {
            hand_over(request, ble_queue, sink);
            continue;
        };
        let refresh = asks_refresh(&request);
        // A status read whose place an action took (`Slot`): dropped, it
        // changes nothing (a request to Home Assistant or Tesla let go).
        let cut = request.cut_short();
        let done = tokio::select! {
            biased;
            () = shutdown.cancelled() => break,
            id = cut => Dispatched::Answered(refused(id, CUT_SHORT), FollowUp::None),
            done = dispatch_remote(core, request, route, sink) => done,
        };
        let (answer, follow_up) = match done {
            Dispatched::Answered(answer, follow_up) => (answer, follow_up),
            // Tesla handed it back: over Bluetooth, on its queue, its place
            // kept (there a settings save waits for it).
            Dispatched::Back(request) => {
                hand_over(*request, ble_queue, sink);
                continue;
            }
            // The way kept here never turns to Bluetooth (`dispatch_remote`),
            // so nothing comes back unsent; were it to, it is answered.
            Dispatched::Away(request) => {
                if let Some(refused) = refuse(*request, crate::core::UNREACHED) {
                    sink.send(&refused);
                }
                continue;
            }
        };
        sink.send(&answer);
        follow(core, sink, follow_up);
        if refresh {
            refresh_soon(sink);
        }
    }
}

/// [`dispatch`]'s command run: answered, or (not sent over Bluetooth) its
/// request handed on the way out of range (`Dispatched::Away`). `route`: the
/// way the internet worker found (`dispatch_remote`), `None` on Bluetooth's.
async fn dispatch_run(
    core: &Core,
    request: ExecutorRequest,
    route: Option<crate::core::Route>,
) -> Dispatched {
    let ExecutorRequest::Run {
        request_id,
        cmd,
        args,
        command,
        refresh_status,
        key_name,
        vin,
        slot,
        way,
    } = request
    else {
        unreachable!("a command's run")
    };
    let Some(command) = command else {
        let error = crate::error::HelperError::UnknownCommand(cmd).to_string();
        return Dispatched::Answered(
            Notification::CommandError { request_id, error },
            FollowUp::None,
        );
    };
    let asked = args.clone();
    let again = |way| {
        Box::new(ExecutorRequest::Run {
            request_id: request_id.clone(),
            cmd,
            args: asked,
            command: Some(command),
            refresh_status,
            key_name: key_name.clone(),
            vin,
            slot,
            way,
        })
    };
    match run_command(
        core,
        request_id.clone(),
        vin,
        command,
        args,
        &key_name,
        way,
        route,
    )
    .await
    {
        Ran::Answered(answer, follow_up) => Dispatched::Answered(answer, follow_up),
        // Not sent: the way out of range, on its worker, which answers it.
        Ran::Away(()) => Dispatched::Away(again(Way::Away)),
        // Not sent: over Bluetooth, on its queue, which answers it.
        Ran::Back(()) => Dispatched::Back(again(Way::Bluetooth)),
    }
}

/// [`dispatch`] on the internet worker: a status read goes the way found
/// for it (`route`). Decided again, it could turn Bluetooth (the phone key
/// connected meanwhile), and a Bluetooth read cut short here would drop
/// the link.
async fn dispatch_remote(
    core: &Core,
    request: ExecutorRequest,
    route: crate::core::Route,
    sink: &Relay,
) -> Dispatched {
    match request {
        ExecutorRequest::Status {
            request_id,
            vin,
            slot,
        } => {
            let (answer, follow_up) = read_status(core, request_id, vin, slot, Some(route)).await;
            Dispatched::Answered(answer, follow_up)
        }
        // Kept: asked again, it could turn Bluetooth (the phone key heard
        // the car meanwhile), and one not sent there would be handed back
        // here with nothing to answer it.
        request @ ExecutorRequest::Run { .. } => dispatch_run(core, request, Some(route)).await,
        request @ ExecutorRequest::ShareDestination { .. } => {
            dispatch_share(core, request, Some(route)).await
        }
        request => dispatch(core, request, sink).await,
    }
}

/// Logs and answers a forget: Settings has cleared its fields already, so
/// a token secure storage did not delete must be said.
fn forgotten(sink: &dyn Outbox, service: &str, what: &str, done: Result<(), String>) {
    match &done {
        Ok(()) => crate::keylog::log("core", &format!("{what} forgotten")),
        Err(error) => crate::keylog::log("core", &format!("{what} not forgotten: {error}")),
    }
    sink.send(&Notification::Forgotten {
        service: service.into(),
        ok: done.is_ok(),
        error: done.err().unwrap_or_default(),
    });
}

/// Logs and answers a Fleet API login or check.
fn fleet_connected(
    sink: &Relay,
    core: &Arc<Core>,
    request_id: String,
    what: &str,
    done: Result<Option<String>, String>,
) {
    match &done {
        Ok(None) => crate::keylog::log("core", &format!("{what} ok")),
        Ok(Some(warning)) => crate::keylog::log("core", &format!("{what} ok, but {warning}")),
        Err(error) => crate::keylog::log("core", &format!("{what} failed: {error}")),
    }
    let (ok, warning, error) = answer(done);
    sink.send(&Notification::FleetConnected {
        request_id,
        ok,
        error,
        warning: warning.unwrap_or_default(),
    });
    sink.config_changed(core);
}

/// The saved configuration, as the UI shows it.
fn config_loaded(core: &Core) -> Notification {
    let cfg = core.config();
    let (has_key, pem) = core.public_key_pem();
    let point =
        crate::keys::parse_public(pem.as_bytes()).map_or_default(|point| crate::keys::hex(&point));
    let (cover_left_action, cover_right_action) = cfg.cover_actions();
    let remote = cfg.remote;
    let mut view = RemoteView {
        mode: remote.mode,
        usable: remote
            .home_assistant()
            .is_some_and(|ha| !ha.found.entities.is_empty())
            || remote.fleet_api().is_some(),
        ..RemoteView::default()
    };
    if let Some(ha) = remote.home_assistant {
        view.url = ha.url;
        view.controls = crate::ha::controls(&ha.found.entities);
        view.readings = crate::ha::readings(&ha.found.entities);
    }
    if let Some(fleet) = remote.fleet_api {
        view.fleet_client_id = fleet.client_id;
        view.fleet_redirect_uri = fleet.redirect_uri;
        view.fleet_region = Some(fleet.region);
    }
    Notification::ConfigLoaded {
        vin: cfg.vin,
        model: cfg.model,
        key_name: cfg.key_name,
        connect_timeout_sec: cfg.connect_timeout_sec,
        command_timeout_sec: cfg.command_timeout_sec,
        has_key,
        pem,
        point,
        cover_left_action,
        cover_right_action,
        vehicle_name: cfg.vehicle_name,
        notification_enabled: cfg.notification_enabled,
        notification_actions: cfg.notification_actions,
        phone_may_sleep: cfg.phone_may_sleep,
        update_check: cfg.update_check != UpdateCheck::Off,
        remote: Box::new(view),
        key_names: cfg.key_names,
        changelog_pending: crate::changelog::any_unseen(&cfg.seen_version),
    }
}

/// What follows an executor's answer, once it is sent.
pub(crate) enum FollowUp {
    None,
    /// The configuration changed: show it.
    ConfigChanged,
    /// Start the phone key, which the request may have made possible
    /// (a key generated or paired), and show the configuration on every
    /// page.
    StartPhoneKey,
    /// Start the phone key with saved settings (the configuration shown
    /// already, before the save's answer): the core leaves it to this.
    RestartPhoneKey,
    /// A key was added, but its name was not saved: said after the add's
    /// answer, which would otherwise cover it ("Key added"), and the
    /// configuration shown again.
    KeyNameNotSaved(String),
}

/// What an executor made of a request; `Request`, what goes on with one
/// not answered here: the request itself, or nothing (`Ran`).
#[expect(
    clippy::large_enum_variant,
    reason = "one per request, moved once: boxing the answer gains nothing"
)]
pub(crate) enum Dispatched<Request = Box<ExecutorRequest>> {
    /// Its answer, to be sent, and what follows it.
    Answered(Notification, FollowUp),
    /// Not sent over Bluetooth: no answer yet, it goes to the internet
    /// worker the way out of range, its place kept, and is answered there.
    Away(Request),
    /// Handed back by Tesla on the internet worker: not sent, it goes to
    /// the Bluetooth queue, its place kept, and is answered there.
    Back(Request),
}

/// What became of a command's run (`run_command`): its request is its
/// caller's to send on.
pub(crate) type Ran = Dispatched<()>;

/// What follows an answer, once sent; the phone key's start is the BLE
/// loop's own.
fn follow(core: &Core, sink: &Relay, follow_up: FollowUp) {
    match follow_up {
        FollowUp::None | FollowUp::StartPhoneKey | FollowUp::RestartPhoneKey => {}
        FollowUp::ConfigChanged => sink.config_changed(core),
        FollowUp::KeyNameNotSaved(error) => {
            sink.send(&Notification::SettingNotSaved {
                setting: "set_key_name".into(),
                error,
            });
            sink.config_changed(core);
        }
    }
}

/// Runs one vehicle command: its answer, and what follows it. `way`: as
/// its request's. `route`: the way found, by the internet worker
/// (`dispatch_remote`) or the Bluetooth queue (Bluetooth); `None` decides
/// it here. `Ran::Away`:
/// not sent over Bluetooth, and the way out of range can try it (not while
/// quitting: a cancelled connect is not sent either). `Ran::Back`: Tesla
/// handed it back on the internet worker, for the Bluetooth queue.
#[expect(clippy::too_many_arguments, reason = "one command's request, unpacked")]
pub(crate) async fn run_command(
    core: &Core,
    request_id: String,
    vin: Option<crate::ids::Vin>,
    cmd: crate::commands::Command,
    mut args: Vec<String>,
    key_name: &str,
    way: Way,
    route: Option<crate::core::Route>,
) -> Ran {
    use crate::core::Route;
    let name = core.vehicle_name();
    let added = read_added_key(cmd, &mut args);
    let ran = match (way, route) {
        (Way::Away, _) => core.run_away_for(vin, cmd, &args).await,
        (_, Some(route)) if route != Route::Bluetooth => {
            match core.run_remote_for(vin, cmd, &args, route).await {
                Ok(None) => {
                    crate::keylog::log(
                        "core",
                        &format!("command {cmd}: the phone key reaches the car, over Bluetooth"),
                    );
                    return Ran::Back(());
                }
                Ok(Some(outcome)) => Ok(outcome),
                Err(error) => Err(error),
            }
        }
        (Way::Bluetooth, _) => {
            core.run_command_for(vin, cmd, &args, Some(Route::Bluetooth))
                .await
        }
        // Bluetooth, the queue's decision kept (`Some`): decided again, it
        // could turn the way out of range and hold the queue meanwhile.
        (Way::Decide, route) => core.run_command_for(vin, cmd, &args, route).await,
    };
    if let Ok(outcome) = &ran {
        // Decided here only: one Tesla handed back is not sent there again.
        if way == Way::Decide
            && outcome.not_sent
            && !core.is_quitting()
            && core.way_away(cmd, &args).is_some()
        {
            crate::keylog::log("core", &format!("command {cmd}: not sent over Bluetooth"));
            return Ran::Away(());
        }
    }
    let (answer, follow_up) = match ran {
        Ok(outcome) => {
            let named = match (&added, key_name.trim()) {
                (Some(point), name) if outcome.ok && !name.is_empty() => {
                    match core.set_key_name(point, name) {
                        Ok(()) => Ok(true),
                        Err(error) => {
                            crate::keylog::log("core", &format!("key name not saved: {error}"));
                            Err(error)
                        }
                    }
                }
                _ => Ok(false),
            };
            // The car's name changed (renamed, read, or learned from a
            // status read through Tesla), a key was named, or a removed
            // key's name was forgotten: push the configuration to every
            // view.
            let renamed = matches!(named, Ok(true))
                || core.vehicle_name() != name
                || (outcome.ok && cmd == crate::commands::Command::RemoveKey);
            let answer = Notification::CommandFinished {
                request_id,
                ok: outcome.ok,
                stdout: outcome.stdout,
                stderr: outcome.stderr,
                exit_code: outcome.exit_code,
                via: outcome.via,
            };
            // The key is added; its name is not: said, as a rename's would
            // be.
            let follow_up = if let Err(error) = named {
                FollowUp::KeyNameNotSaved(error)
            } else if renamed {
                FollowUp::ConfigChanged
            } else {
                FollowUp::None
            };
            (answer, follow_up)
        }
        Err(e) => (
            Notification::CommandError {
                request_id,
                error: e.to_string(),
            },
            FollowUp::None,
        ),
    };
    Ran::Answered(answer, follow_up)
}

/// An `add-key`'s key, read once (a file, PEM or hex): its point, hex,
/// which replaces it in `args`. The car gets that point, and the key's name
/// goes with it, not with a file read again (moved or changed since). One
/// that cannot be read is left for the command to refuse.
fn read_added_key(cmd: crate::commands::Command, args: &mut [String]) -> Option<String> {
    if cmd != crate::commands::Command::AddKey {
        return None;
    }
    let given = args.first()?;
    let point = rt::blocking(|| crate::protocol_commands::public_key(given)).ok()?;
    let point = crate::keys::hex(&point);
    args[0].clone_from(&point);
    Some(point)
}

/// Reads the dashboard's status (`ExecutorRequest::Status`): answered as a
/// command.
async fn read_status(
    core: &Core,
    request_id: String,
    vin: Option<crate::ids::Vin>,
    slot: Option<SlotGuard>,
    route: Option<crate::core::Route>,
) -> (Notification, FollowUp) {
    // Cancelled when an action takes the reading's place.
    let cut = slot
        .as_ref()
        .map_or_else(CancellationToken::new, |slot| slot.cut.clone());
    let name = core.vehicle_name();
    let outcome = core.read_status(vin, &cut, route).await;
    // An action took its place meanwhile (over Bluetooth, between parts):
    // answered as cut short, the dashboard reads again after the action.
    if cut.is_cancelled() {
        return (refused(request_id, CUT_SHORT), FollowUp::None);
    }
    let answer = Notification::CommandFinished {
        request_id,
        ok: outcome.ok,
        stdout: outcome.stdout,
        stderr: outcome.stderr,
        exit_code: outcome.exit_code,
        via: outcome.via,
    };
    // Tesla's reading names the car: shown where it changed.
    let follow_up = if core.vehicle_name() == name {
        FollowUp::None
    } else {
        FollowUp::ConfigChanged
    };
    (answer, follow_up)
}

/// Serves an executor request: returns its answer, to be sent, and what
/// follows it. A command holds its slot (`Slot`) until it ends.
async fn dispatch(core: &Core, request: ExecutorRequest, sink: &Relay) -> Dispatched {
    let (answer, follow_up) = match request {
        // The Bluetooth queue decided its way (`remote`): Bluetooth.
        request @ ExecutorRequest::Run { .. } => {
            return dispatch_run(core, request, Some(crate::core::Route::Bluetooth)).await;
        }
        ExecutorRequest::GenerateKey {
            request_id,
            force,
            slot: _slot,
        } => {
            let result = core.generate_key(force).await;
            let unusable = matches!(result, Err(crate::error::OperationError::KeyUnusable(_)));
            let (ok, pem, error) = answer(result);
            (
                Notification::KeyGenerated {
                    request_id,
                    ok,
                    pem,
                    error,
                    unusable,
                },
                FollowUp::StartPhoneKey,
            )
        }
        ExecutorRequest::Pair {
            request_id,
            slot: _slot,
        } => {
            let (ok, output, error) = core
                .pair()
                .await
                .unwrap_or_else(|e| (false, String::new(), e.to_string()));
            (
                Notification::Paired {
                    request_id,
                    ok,
                    output,
                    error,
                },
                FollowUp::StartPhoneKey,
            )
        }
        ExecutorRequest::SetConfig {
            vin,
            model,
            key_name,
            connect_timeout_sec,
            command_timeout_sec,
            cover_left_action,
            cover_right_action,
        } => {
            let result = core
                .set_config_with_cover_actions(
                    &vin,
                    &model,
                    &key_name,
                    connect_timeout_sec,
                    command_timeout_sec,
                    Some((cover_left_action, cover_right_action)),
                )
                .await;
            let (ok, (), error) = answer(result);
            // Shown before the answer, which tells the page it is saved.
            if ok {
                sink.config_changed(core);
            }
            let follow_up = if ok {
                FollowUp::RestartPhoneKey
            } else {
                FollowUp::None
            };
            (Notification::ConfigSaved { ok, error }, follow_up)
        }
        ExecutorRequest::Status {
            request_id,
            vin,
            slot,
            // The Bluetooth queue decided its way (`remote`): Bluetooth.
        } => {
            read_status(
                core,
                request_id,
                vin,
                slot,
                Some(crate::core::Route::Bluetooth),
            )
            .await
        }
        request @ ExecutorRequest::ShareDestination { .. } => {
            // The Bluetooth queue decided its way (`remote`): Bluetooth.
            return dispatch_share(core, request, Some(crate::core::Route::Bluetooth)).await;
        }
    };
    Dispatched::Answered(answer, follow_up)
}

/// A shared destination's run, the way found for it (`route`: the
/// internet worker's, or the Bluetooth queue's): answered, or (not sent
/// over Bluetooth) handed on through Tesla (`Dispatched::Away`), or (Tesla
/// handed it back) to the Bluetooth queue (`Dispatched::Back`), as a
/// command is (`dispatch_run`).
pub(crate) async fn dispatch_share(
    core: &Core,
    request: ExecutorRequest,
    route: Option<crate::core::Route>,
) -> Dispatched {
    let ExecutorRequest::ShareDestination {
        request_id,
        text,
        vin,
        slot,
        way,
    } = request
    else {
        unreachable!("a shared destination")
    };
    let again = |way| {
        Box::new(ExecutorRequest::ShareDestination {
            request_id: request_id.clone(),
            text: text.clone(),
            vin,
            slot,
            way,
        })
    };
    let shared = match core.share_destination_for(vin, &text, way, route).await {
        // Tesla handed it back: the Bluetooth queue answers it.
        Ok(None) => {
            crate::keylog::log(
                "core",
                "destination: the phone key reaches the car, over Bluetooth",
            );
            return Dispatched::Back(again(Way::Bluetooth));
        }
        Ok(Some(outcome)) => Ok(outcome),
        Err(error) => Err(error),
    };
    if let Ok(outcome) = &shared {
        if way == Way::Decide
            && outcome.not_sent
            && !core.is_quitting()
            && core.destination_can_go_away()
        {
            crate::keylog::log("core", "destination not sent over Bluetooth");
            // The internet worker answers it.
            return Dispatched::Away(again(Way::Away));
        }
    }
    let (ok, output, error) = shared.map_or_else(
        |e| (false, String::new(), e.to_string()),
        |o| (o.ok, o.stdout, o.stderr),
    );
    Dispatched::Answered(
        Notification::ShareFinished {
            request_id,
            ok,
            output,
            error,
        },
        FollowUp::None,
    )
}

/// After a setting applied at once (`setting`, its request's op; `what`,
/// for the log): a failure said to the UI, which shows the switch as saved
/// again with the configuration that follows.
fn saved(core: &Core, sink: &Notifications, setting: &str, what: &str, done: Result<(), String>) {
    match done {
        Ok(()) => sink.send(&Notification::SettingSaved {
            setting: setting.into(),
        }),
        Err(error) => {
            crate::keylog::log("core", &format!("{what} not saved: {error}"));
            sink.send(&Notification::SettingNotSaved {
                setting: setting.into(),
                error,
            });
        }
    }
    sink.config_changed(core);
}

/// Saves the notification settings; shows what is saved, success or not.
fn save_notification(
    core: &Core,
    enabled: bool,
    actions: &[crate::cover_action::CoverAction],
    sink: &Notifications,
) {
    let done = core
        .set_notification(enabled, actions)
        .map_err(|e| e.to_string());
    saved(
        core,
        sink,
        "set_notification",
        "notification settings",
        done,
    );
}

/// Saves whether the phone may sleep; shows what is saved, success or not.
fn save_phone_may_sleep(core: &Core, enabled: bool, sink: &Notifications) {
    let done = core.set_phone_may_sleep(enabled).map_err(|e| e.to_string());
    if done.is_ok() {
        crate::keylog::log("core", &format!("phone_may_sleep set to {enabled}"));
    }
    saved(core, sink, "set_phone_may_sleep", "phone_may_sleep", done);
}

/// Saves the update check setting; shows what is saved, success or not.
fn save_update_check(core: &Core, check: UpdateCheck, sink: &Notifications) {
    let done = core.set_update_check(check).map_err(|e| e.to_string());
    if done.is_ok() {
        crate::keylog::log("core", &format!("update check set to {check:?}"));
    }
    saved(core, sink, "set_update_check", "update check", done);
}

/// A result as an answer's fields: whether it was done, what it gave (or
/// nothing), and why not (or nothing).
fn answer<T: Default, E: std::fmt::Display>(result: Result<T, E>) -> (bool, T, String) {
    match result {
        Ok(value) => (true, value, String::new()),
        Err(error) => (false, T::default(), error.to_string()),
    }
}

/// What sharing `text` would send, without sending anything.
fn preview(request_id: String, text: &str) -> Notification {
    let previewed = Core::preview_destination(text).map(|(kind, one, two)| (Some(kind), one, two));
    let (ok, (kind, value1, value2), error) = answer(previewed);
    Notification::DestinationPreviewed {
        request_id,
        ok,
        kind,
        value1,
        value2,
        error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tesla_ble::fake;
    use serde_json::{json, Value};
    use std::ffi::CStr;
    use std::sync::mpsc;
    use std::thread;

    unsafe extern "C" fn notification(context: *mut c_void, data: *const c_char) {
        // SAFETY: the test retains its boxed sender until after detachment.
        let sender = unsafe { &*context.cast::<mpsc::Sender<Value>>() };
        let json = unsafe { CStr::from_ptr(data) }.to_str().unwrap();
        sender.send(serde_json::from_str(json).unwrap()).unwrap();
    }

    /// A test observer's sender, where the runtime's callback reads it:
    /// owned through its raw pointer, so moving the owner moves no
    /// reference to it. (A `Box` moved after its pointer was handed out is
    /// retagged, a write Miri sees racing the callback's read.)
    struct Observed(*mut mpsc::Sender<Value>);

    impl Drop for Observed {
        fn drop(&mut self) {
            // SAFETY: from `Box::into_raw` (`observe`), freed once.
            drop(unsafe { Box::from_raw(self.0) });
        }
    }

    /// Attaches a test observer to `runtime`: what it notifies arrives on
    /// the receiver. The sender (`Observed`) must outlive the attachment
    /// (the runtime detaches it when dropped).
    fn observe(runtime: &Runtime) -> (mpsc::Receiver<Value>, Observed) {
        let (sender, receiver) = mpsc::channel::<Value>();
        let sender = Box::into_raw(Box::new(sender));
        // SAFETY: kept alive by the caller's `Observed`.
        unsafe { runtime.observe(Some(notification), sender.cast()) };
        (receiver, Observed(sender))
    }

    fn receive(receiver: &mpsc::Receiver<Value>, kind: &str, timeout: Duration) -> Value {
        let deadline = Instant::now() + timeout;
        loop {
            let event = receiver
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            if event["type"] == kind {
                return event;
            }
        }
    }

    use crate::core::testing::{fake_core, fake_core_with};

    use crate::core::testing::eventually;

    /// A save that changes a timeout starts the phone key once (here, the
    /// start failing: Bluetooth off), and shows the settings once: the core
    /// started it, then the runtime again, and said the settings twice.
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn a_timeout_change_starts_the_phone_key_once() {
        let dir = tempfile::tempdir().unwrap();
        let vin = "5YJ3E1EA0PF499980";
        let core = fake_core(dir.path(), vin, crate::config::VinState::Paired);
        fake::script(
            vin,
            fake::Script {
                statuses: [(
                    fake::WATCH_START,
                    (fake::BLUETOOTH_OFF, "Bluetooth is off".into()),
                )]
                .into(),
                ..fake::Script::default()
            },
        );
        let runtime = Runtime::launch(core, false);
        let (receiver, _sender) = observe(&runtime);
        receive(&receiver, "initialized", Duration::from_secs(2));
        thread::sleep(Duration::from_millis(300));
        while receiver.try_recv().is_ok() {}
        let starts = || {
            fake::submitted(vin)
                .iter()
                .filter(|op| **op == fake::WATCH_START)
                .count()
        };
        let before = starts();
        assert!(runtime.submit(&format!(
            r#"{{"op":"set_config","vin":"{vin}","model":"","key_name":"phone","connect_timeout_sec":25,"command_timeout_sec":5,"cover_left_action":"flash-lights","cover_right_action":"honk"}}"#
        )));
        receive(&receiver, "config_saved", Duration::from_secs(2));
        thread::sleep(Duration::from_millis(300));
        let shown = std::iter::from_fn(|| receiver.try_recv().ok())
            .filter(|event| event["type"] == "config_loaded")
            .count();
        assert_eq!(starts() - before, 1, "started twice");
        assert_eq!(shown, 0, "the settings said again after the save's answer");
    }

    /// Each request goes to the queue that serves it; an unknown one, or
    /// one with a field it does not take, is refused.
    #[test]
    fn requests_are_routed_by_type_and_unknown_ones_refused() {
        let parse = |json: &str| serde_json::from_str::<Request>(json);
        assert!(matches!(
            parse(r#"{"op":"pair","request_id":"pair-1"}"#),
            Ok(Request::Executor(ExecutorRequest::Pair { .. }))
        ));
        assert!(matches!(
            parse(r#"{"op":"get_config"}"#),
            Ok(Request::Control(ControlRequest::GetConfig))
        ));
        assert!(parse(r#"{"op":"no_such_request"}"#).is_err());
        // (Serde checks the fields of a variant that has some.)
        assert!(parse(r#"{"op":"generate_key","request_id":"k","force":true,"extra":1}"#).is_err());
        assert!(parse(r#"{"op":"log_ui","message":"m","extra":1}"#).is_err());
    }

    #[test]
    fn set_phone_may_sleep_accepts_the_qt_client_payload_and_persists() {
        // Exactly what TeslaClient::setPhoneMaySleep submits.
        let request: Request =
            serde_json::from_str(r#"{"op":"set_phone_may_sleep","enabled":true}"#).unwrap();
        let Request::Control(ControlRequest::SetPhoneMaySleep { enabled }) = request else {
            panic!("set_phone_may_sleep")
        };
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(dir.path(), None).unwrap();
        assert!(!core.phone_may_sleep());
        core.set_phone_may_sleep(enabled).unwrap();
        let reloaded = Core::new(dir.path(), None).unwrap();
        assert!(reloaded.phone_may_sleep());
        // A string is rejected, not coerced.
        assert!(serde_json::from_str::<Request>(
            r#"{"op":"set_phone_may_sleep","enabled":"never"}"#
        )
        .is_err());
    }

    /// What `TeslaClient`'s `setUpdateCheck` and `skipUpdate` submit: "Skip this
    /// version" keeps the check on, and turning it on again after that
    /// keeps the skipped release; off forgets it.
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn the_update_check_requests_persist_and_are_shown() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = Runtime::launch(Core::new(dir.path(), None).unwrap(), false);
        let (receiver, _sender) = observe(&runtime);
        receive(&receiver, "initialized", Duration::from_secs(2));
        let shown = |expected: bool| {
            while receive(&receiver, "config_loaded", Duration::from_secs(2))["update_check"]
                != expected
            {}
        };
        let skipping = UpdateCheck::On {
            skip: Some("0.7.0".parse().unwrap()),
        };
        assert_eq!(runtime.core.update_check(), UpdateCheck::default());
        assert!(runtime.submit(r#"{"op":"skip_update","version":"0.7.0"}"#));
        shown(true);
        assert_eq!(runtime.core.update_check(), skipping);
        assert!(runtime.submit(r#"{"op":"set_update_check","enabled":true}"#));
        shown(true);
        assert_eq!(runtime.core.update_check(), skipping);
        assert!(runtime.submit(r#"{"op":"set_update_check","enabled":false}"#));
        shown(false);
        assert_eq!(runtime.core.update_check(), UpdateCheck::Off);
        assert!(runtime.submit(r#"{"op":"set_update_check","enabled":true}"#));
        shown(true);
        assert_eq!(runtime.core.update_check(), UpdateCheck::default());
        drop(runtime);
        assert_eq!(
            Core::new(dir.path(), None).unwrap().update_check(),
            UpdateCheck::default()
        );
        // Not a version: refused.
        assert!(
            serde_json::from_str::<Request>(r#"{"op":"skip_update","version":"next"}"#).is_err()
        );
    }

    /// After an update, "What's new" is due: the versions not seen are
    /// sent, and once shown it is not due again; all versions stay
    /// readable from Settings.
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn whats_new_is_due_once_per_version() {
        let dir = tempfile::tempdir().unwrap();
        // A configuration from before "What's new": an update.
        let core = fake_core_with(
            dir.path(),
            &crate::config::Config {
                seen_version: String::new(),
                ..crate::config::Config::default()
            },
        );
        let runtime = Runtime::launch(core, false);
        let (receiver, _sender) = observe(&runtime);
        receive(&receiver, "initialized", Duration::from_secs(2));
        assert!(runtime.submit(r#"{"op":"get_config"}"#));
        let config = receive(&receiver, "config_loaded", Duration::from_secs(2));
        assert_eq!(config["changelog_pending"], true);
        assert!(runtime.submit(r#"{"op":"changelog","request_id":"c1","unseen":true}"#));
        let unseen = receive(&receiver, "changelog", Duration::from_secs(2));
        assert_eq!(unseen["request_id"], "c1");
        let releases = unseen["releases"].as_array().unwrap();
        assert_eq!(releases.len(), 1);
        assert_eq!(releases[0]["version"], env!("CARGO_PKG_VERSION"));
        assert!(runtime.submit(r#"{"op":"changelog_seen"}"#));
        let config = receive(&receiver, "config_loaded", Duration::from_secs(2));
        assert_eq!(config["changelog_pending"], false);
        assert!(runtime.submit(r#"{"op":"changelog","request_id":"c2","unseen":true}"#));
        let unseen = receive(&receiver, "changelog", Duration::from_secs(2));
        assert_eq!(unseen["releases"].as_array().unwrap().len(), 0);
        assert!(runtime.submit(r#"{"op":"changelog","request_id":"c3","unseen":false}"#));
        let all = receive(&receiver, "changelog", Duration::from_secs(2));
        assert!(all["releases"].as_array().unwrap().len() > 1);
        // A new install has nothing to show.
        let fresh = tempfile::tempdir().unwrap();
        let core = fake_core_with(fresh.path(), &crate::config::Config::default());
        assert!(!core.changelog_pending());
    }

    /// What Settings submits to connect Home Assistant: answered with the
    /// controls found, then the configuration shows it; turned off, it
    /// shows that too.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn home_assistant_is_connected_and_turned_off_from_settings() {
        use crate::ha::testing::{fake_home_assistant, TOKEN, VIN};
        let dir = tempfile::tempdir().unwrap();
        let (base, _received) = rt::block_on(fake_home_assistant("200 OK"));
        let runtime = Runtime::launch(
            fake_core(dir.path(), VIN, crate::config::VinState::Paired),
            false,
        );
        let (receiver, _sender) = observe(&runtime);
        receive(&receiver, "initialized", Duration::from_secs(2));
        let request = serde_json::json!({
            "op": "connect_home_assistant", "request_id": "h1", "url": base, "token": TOKEN
        });
        assert!(runtime.submit(&request.to_string()));
        let answer = receive(
            &receiver,
            "home_assistant_connected",
            Duration::from_secs(10),
        );
        assert_eq!(answer["request_id"], "h1");
        assert_eq!(answer["ok"], true, "{}", answer["error"]);
        assert_eq!(answer["controls"], 2);
        assert_eq!(answer["readings"], 1);
        let config = receive(&receiver, "config_loaded", Duration::from_secs(2));
        assert_eq!(config["remote_mode"], "home_assistant");
        assert_eq!(config["remote_usable"], true);
        assert_eq!(config["home_assistant_url"], base.as_str());
        assert_eq!(config["home_assistant_controls"], 2);
        assert_eq!(config["home_assistant_readings"], 1);
        assert!(
            !config.to_string().contains(TOKEN),
            "the token reached the UI"
        );
        assert!(runtime.submit(r#"{"op":"set_remote","mode":"off"}"#));
        let config = receive(&receiver, "config_loaded", Duration::from_secs(2));
        assert_eq!(config["remote_mode"], "off");
        assert_eq!(config["remote_usable"], false);
        // Kept, to turn it back on.
        assert_eq!(config["home_assistant_url"], base.as_str());
        assert_eq!(config["home_assistant_controls"], 2);
        assert!(runtime.submit(r#"{"op":"set_remote","mode":"home_assistant"}"#));
        let config = receive(&receiver, "config_loaded", Duration::from_secs(2));
        assert_eq!(config["remote_mode"], "home_assistant");
        assert!(runtime.submit(r#"{"op":"forget_home_assistant"}"#));
        let config = receive(&receiver, "config_loaded", Duration::from_secs(2));
        assert_eq!(config["remote_mode"], "off");
        assert_eq!(config["home_assistant_url"], "");
        drop(runtime);
    }

    /// A key added with a name is read once: the car gets its point, and
    /// the name goes with that point, though the file is gone by the time
    /// the car has the key. A name is never given to a file.
    #[test]
    fn a_key_added_is_read_once_and_named_by_its_point() {
        let dir = tempfile::tempdir().unwrap();
        let key = crate::keys::PrivateKey::generate();
        let file = dir.path().join("tablet.pem");
        std::fs::write(&file, key.public_pem().unwrap()).unwrap();
        let path = file.to_str().unwrap().to_string();
        let mut args = vec![path.clone(), "owner".into(), "cloud_key".into()];
        let point = read_added_key(crate::commands::Command::AddKey, &mut args).unwrap();
        assert_eq!(args[0], point);
        assert_eq!(point.len(), 130);
        // Moved since: the name still finds its key.
        std::fs::remove_file(&file).unwrap();
        let core = fake_core(
            dir.path(),
            "5YJ3E1EA0PF200044",
            crate::config::VinState::Paired,
        );
        core.set_key_name(&point, "Garage").unwrap();
        assert_eq!(core.key_names()[&point], "Garage");
        assert!(core.set_key_name(&path, "Garage").is_err());
        // Not an add, or a key that cannot be read: left alone.
        let mut other = vec![path.clone()];
        assert_eq!(
            read_added_key(crate::commands::Command::RemoveKey, &mut other),
            None
        );
        assert_eq!(
            read_added_key(crate::commands::Command::AddKey, &mut other),
            None
        );
        assert_eq!(other, [path]);
    }

    /// A switch whose setting is not saved says so, and the configuration
    /// after it shows what is saved: Settings puts the switch back.
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn a_setting_not_saved_is_said() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = Runtime::launch(
            fake_core(
                dir.path(),
                "5YJ3E1EA0PF200042",
                crate::config::VinState::Paired,
            ),
            false,
        );
        let (receiver, _sender) = observe(&runtime);
        receive(&receiver, "initialized", Duration::from_secs(2));
        // The configuration can no longer be written.
        let config = dir.path().join("config.json");
        std::fs::remove_file(&config).unwrap();
        std::fs::create_dir_all(config.join("in-the-way")).unwrap();
        assert!(runtime.submit(r#"{"op":"set_phone_may_sleep","enabled":true}"#));
        let refused = receive(&receiver, "setting_not_saved", Duration::from_secs(2));
        assert_eq!(refused["setting"], "set_phone_may_sleep");
        assert_ne!(refused["error"], "");
        let shown = receive(&receiver, "config_loaded", Duration::from_secs(2));
        assert_eq!(shown["phone_may_sleep"], false);
        drop(runtime);
    }

    /// A forget secure storage refuses is answered as failed: Settings has
    /// cleared its fields, and must say the token is still there.
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn a_failed_forget_is_answered() {
        let dir = tempfile::tempdir().unwrap();
        // A directory where the token's file goes: it cannot be deleted.
        std::fs::create_dir(dir.path().join("test-vault-home_assistant_token")).unwrap();
        std::fs::write(
            dir.path().join("test-vault-home_assistant_token").join("x"),
            "",
        )
        .unwrap();
        let runtime = Runtime::launch(
            fake_core(
                dir.path(),
                "5YJ3E1EA0PF200040",
                crate::config::VinState::Paired,
            ),
            false,
        );
        let (receiver, _sender) = observe(&runtime);
        receive(&receiver, "initialized", Duration::from_secs(2));
        assert!(runtime.submit(r#"{"op":"forget_home_assistant"}"#));
        let answer = receive(&receiver, "forgotten", Duration::from_secs(5));
        assert_eq!(answer["service"], "home_assistant");
        assert_eq!(answer["ok"], false);
        assert_ne!(answer["error"], "");
        drop(runtime);
    }

    /// Quitting waits for the control loop's tasks to end, however long
    /// (their network waits are cancelled: `Core::until_quit`); a stuck
    /// shutdown is told where it stuck, once past its limit.
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn quitting_waits_for_tasks_and_a_stuck_one_is_said() {
        let tasks = Detached::default();
        let done = Arc::new(AtomicBool::new(false));
        let ended = Arc::clone(&done);
        tasks.spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            ended.store(true, Ordering::SeqCst);
        });
        let step = Mutex::new("the tasks");
        let mut stuck = None;
        finish_within(Duration::from_secs(5), &step, tasks.finish(), |at| {
            stuck = Some(at);
        });
        assert!(done.load(Ordering::SeqCst));
        assert_eq!(stuck, None);
        let step = Mutex::new("a task that never ends");
        finish_within(
            Duration::from_millis(100),
            &step,
            std::future::pending(),
            |at| {
                stuck = Some(at);
            },
        );
        assert_eq!(stuck, Some("a task that never ends"));
    }

    /// A task meant to last the app's life that ends before the shutdown
    /// asks the app to stop; one ending at the shutdown does not.
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn a_task_ending_before_its_time_stops_the_app() {
        let stop = Arc::new(Stop::default());
        let shutdown = CancellationToken::new();
        rt::block_on(supervised(
            "the test loop",
            Arc::clone(&stop),
            shutdown.clone(),
            async {},
        ));
        assert!(stop.asked.is_cancelled());
        assert_eq!(
            crate::sync::lock(&stop.why).as_deref(),
            Some("the test loop ended")
        );
        let stop = Arc::new(Stop::default());
        shutdown.cancel();
        rt::block_on(supervised(
            "the test loop",
            Arc::clone(&stop),
            shutdown,
            async {},
        ));
        assert!(!stop.asked.is_cancelled());
    }

    /// Asked to stop (a panic, through the hook), the runtime tells the UI,
    /// which quits; the first reason is the one said.
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn a_stop_asked_tells_the_ui() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = Runtime::launch(
            fake_core(
                dir.path(),
                "5YJ3E1EA0PF200049",
                crate::config::VinState::Paired,
            ),
            false,
        );
        let (receiver, _sender) = observe(&runtime);
        receive(&receiver, "initialized", Duration::from_secs(2));
        runtime.stop.request("panic in thread worker: broke");
        runtime.stop.request("a later one");
        let stopped = receive(&receiver, "core_stopped", Duration::from_secs(2));
        assert_eq!(stopped["reason"], "panic in thread worker: broke");
        drop(runtime);
    }

    /// A stop asked before the UI observes (a task's panic at startup) is
    /// said once it does, rather than the snapshot: no observer heard it.
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn a_stop_asked_before_the_ui_is_said_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let stop = Arc::new(Stop::default());
        stop.request("panic in thread worker: at startup");
        let runtime = Runtime::launch_with(
            fake_core(
                dir.path(),
                "5YJ3E1EA0PF200049",
                crate::config::VinState::Paired,
            ),
            false,
            stop,
        );
        // Long enough for the watcher to have told no one.
        std::thread::sleep(Duration::from_millis(100));
        let (receiver, _sender) = observe(&runtime);
        let stopped = receive(&receiver, "core_stopped", Duration::from_secs(2));
        assert_eq!(stopped["reason"], "panic in thread worker: at startup");
        drop(runtime);
    }

    /// One command at a time: another is refused while it runs, but an
    /// action takes a status read's place and cuts it short. The read's end
    /// frees nothing of the action's.
    #[test]
    fn one_command_at_a_time_but_an_action_takes_a_reads_place() {
        let slot = Arc::new(Slot::default());
        let action = slot.take(false).unwrap();
        assert!(
            slot.take(false).is_none(),
            "a second action ran beside the first"
        );
        assert!(slot.take(true).is_none(), "a read ran beside an action");
        drop(action);
        let read = slot.take(true).unwrap();
        assert!(slot.take(true).is_none(), "two reads at once");
        let action = slot.take(false).expect("an action waited for a read");
        assert!(read.cut.is_cancelled(), "the read was not cut short");
        drop(read);
        assert!(
            slot.take(false).is_none(),
            "the read's end freed the action's place"
        );
        drop(action);
        assert!(slot.take(false).is_some());
    }

    /// A command asked for while another runs is answered at once as
    /// refused (`EXIT_BUSY`), a destination too: it never runs after it.
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn a_command_asked_for_while_another_runs_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = Runtime::launch(
            fake_core(
                dir.path(),
                "5YJ3E1EA0PF200041",
                crate::config::VinState::Paired,
            ),
            false,
        );
        let (receiver, _sender) = observe(&runtime);
        receive(&receiver, "initialized", Duration::from_secs(2));
        let running = runtime.slot.take(false).unwrap();
        let lock = json!({ "op": "run", "request_id": "r1", "cmd": "lock", "args": [] });
        assert!(runtime.submit(&lock.to_string()));
        let answer = receive(&receiver, "command_finished", Duration::from_secs(2));
        assert_eq!(answer["request_id"], "r1");
        assert_eq!(answer["ok"], false);
        assert_eq!(answer["exit_code"], EXIT_BUSY);
        let share =
            json!({ "op": "share_destination", "request_id": "s1", "text": "geo:45.4,9.1" });
        assert!(runtime.submit(&share.to_string()));
        let answer = receive(&receiver, "share_finished", Duration::from_secs(2));
        assert_eq!(answer["error"], BUSY);
        drop(running);
        drop(runtime);
    }

    /// A command waiting on Home Assistant runs on its own queue, and
    /// another command meanwhile is refused at once (`Slot`): it never
    /// lands after it. Quitting does not wait for it either.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_command_beside_a_slow_home_assistant_one_is_refused() {
        use crate::ha::testing::{fake_home_assistant, SERVICES_STALL, TOKEN, VIN};
        let dir = tempfile::tempdir().unwrap();
        let (base, calls) = rt::block_on(fake_home_assistant(SERVICES_STALL));
        let runtime = Runtime::launch(
            fake_core(dir.path(), VIN, crate::config::VinState::Paired),
            false,
        );
        let (receiver, _sender) = observe(&runtime);
        receive(&receiver, "initialized", Duration::from_secs(2));
        let connect = serde_json::json!({
            "op": "connect_home_assistant", "request_id": "h1", "url": base, "token": TOKEN
        });
        assert!(runtime.submit(&connect.to_string()));
        let answer = receive(
            &receiver,
            "home_assistant_connected",
            Duration::from_secs(10),
        );
        assert_eq!(answer["ok"], true, "{}", answer["error"]);
        assert!(runtime.submit(r#"{"op":"run","request_id":"slow","cmd":"unlock","args":[]}"#));
        eventually("the unlock at Home Assistant", || {
            calls
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.path == "/api/services/lock/unlock")
        });
        // The lock pressed at the car meanwhile: refused, not run after.
        assert!(runtime.submit(r#"{"op":"run","request_id":"ble","cmd":"lock","args":[]}"#));
        let refused = receive(&receiver, "command_finished", Duration::from_secs(1));
        assert_eq!(refused["request_id"], "ble");
        assert_eq!(refused["exit_code"], EXIT_BUSY);
        let start = Instant::now();
        drop(runtime);
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "{:?}",
            start.elapsed()
        );
    }

    /// The dashboard's status is one request, answered as a command, its
    /// parts in one JSON object; another status meanwhile is refused.
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn the_status_is_one_command() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = Runtime::launch(
            fake_core(
                dir.path(),
                "5YJ3E1EA0PF200048",
                crate::config::VinState::Paired,
            ),
            false,
        );
        let (receiver, _sender) = observe(&runtime);
        receive(&receiver, "initialized", Duration::from_secs(2));
        let reading = runtime.slot.take(true).unwrap();
        assert!(runtime.submit(r#"{"op":"status","request_id":"s0"}"#));
        let refused = receive(&receiver, "command_finished", Duration::from_secs(2));
        assert_eq!(refused["exit_code"], EXIT_BUSY);
        drop(reading);
        assert!(runtime.submit(r#"{"op":"status","request_id":"s1"}"#));
        let answer = receive(&receiver, "command_finished", Duration::from_secs(10));
        assert_eq!(answer["request_id"], "s1");
        assert_eq!(answer["via"], "");
        let parts: serde_json::Value =
            serde_json::from_str(answer["stdout"].as_str().unwrap()).unwrap();
        assert!(parts.is_object(), "{answer}");
        drop(runtime);
    }

    /// A status read through a slow Home Assistant gives way to an action:
    /// cut short (`EXIT_BUSY`), and the action runs at once.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn an_action_cuts_short_a_status_read_through_home_assistant() {
        use crate::ha::testing::{fake_home_assistant, STATES_STALL, TOKEN, VIN};
        let dir = tempfile::tempdir().unwrap();
        let (base, calls) = rt::block_on(fake_home_assistant(STATES_STALL));
        let runtime = Runtime::launch(
            fake_core(dir.path(), VIN, crate::config::VinState::Paired),
            false,
        );
        let (receiver, _sender) = observe(&runtime);
        receive(&receiver, "initialized", Duration::from_secs(2));
        let connect = serde_json::json!({
            "op": "connect_home_assistant", "request_id": "h1", "url": base, "token": TOKEN
        });
        assert!(runtime.submit(&connect.to_string()));
        let answer = receive(
            &receiver,
            "home_assistant_connected",
            Duration::from_secs(10),
        );
        assert_eq!(answer["ok"], true, "{}", answer["error"]);
        assert!(runtime.submit(r#"{"op":"status","request_id":"read"}"#));
        eventually("the read at Home Assistant", || {
            calls
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.path.starts_with("/api/states/"))
        });
        assert!(runtime.submit(r#"{"op":"run","request_id":"honk","cmd":"honk","args":[]}"#));
        let cut = receive(&receiver, "command_finished", Duration::from_secs(2));
        assert_eq!(cut["request_id"], "read");
        assert_eq!(cut["exit_code"], EXIT_BUSY);
        // The honk began at once (its entity checked first, which this Home
        // Assistant leaves unanswered too).
        eventually("the honk at Home Assistant", || {
            calls
                .lock()
                .unwrap()
                .iter()
                .any(|r| r.path.starts_with("/api/states/button."))
        });
        drop(runtime);
    }

    /// A Diagnostics read is the user's: an action asked for meanwhile is
    /// refused, not run in its place (only the dashboard's status gives
    /// way).
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn only_the_dashboards_status_gives_way_to_an_action() {
        use crate::ha::testing::{fake_home_assistant, STATES_STALL, TOKEN, VIN};
        let dir = tempfile::tempdir().unwrap();
        let (base, _calls) = rt::block_on(fake_home_assistant(STATES_STALL));
        let runtime = Runtime::launch(
            fake_core(dir.path(), VIN, crate::config::VinState::Paired),
            false,
        );
        let (receiver, _sender) = observe(&runtime);
        receive(&receiver, "initialized", Duration::from_secs(2));
        let connect = serde_json::json!({
            "op": "connect_home_assistant", "request_id": "h1", "url": base, "token": TOKEN
        });
        assert!(runtime.submit(&connect.to_string()));
        receive(
            &receiver,
            "home_assistant_connected",
            Duration::from_secs(10),
        );
        assert!(
            runtime.submit(r#"{"op":"run","request_id":"read","cmd":"state","args":["charge"]}"#)
        );
        assert!(runtime.submit(r#"{"op":"run","request_id":"honk","cmd":"honk","args":[]}"#));
        let refused = receive(&receiver, "command_finished", Duration::from_secs(2));
        assert_eq!(refused["request_id"], "honk");
        assert_eq!(refused["exit_code"], EXIT_BUSY);
        drop(runtime);
    }

    /// The Settings page's Fleet API requests are answered with their id:
    /// a login gets Tesla's page, a check without a login says so.
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn fleet_requests_are_answered_with_their_id() {
        let dir = tempfile::tempdir().unwrap();
        let core = crate::core::testing::fake_core(
            dir.path(),
            "5YJ3E1EA0PF100001",
            crate::config::VinState::Paired,
        );
        let runtime = Runtime::launch(core, false);
        let (receiver, _sender) = observe(&runtime);
        receive(&receiver, "initialized", Duration::from_secs(2));
        let start = |secret: &str| {
            let request = serde_json::json!({
                "op": "start_fleet_login", "request_id": "f1", "client_id": "client-id",
                "client_secret": secret, "redirect_uri": "https://eel.example.com/cb", "region": "europe"
            });
            assert!(runtime.submit(&request.to_string()));
            receive(&receiver, "fleet_login_started", Duration::from_secs(2))
        };
        let started = start("s3cret");
        assert_eq!(started["request_id"], "f1");
        assert_eq!(started["ok"], true, "{}", started["error"]);
        let url = started["url"].as_str().unwrap();
        assert!(url.starts_with(crate::fleet::AUTHORIZE_URL), "{url}");
        assert!(!url.contains("s3cret"));
        let refused = start("");
        assert_eq!(refused["ok"], false);
        assert_eq!(refused["url"], "");
        assert!(runtime.submit(r#"{"op":"check_fleet","request_id":"f2"}"#));
        let checked = receive(&receiver, "fleet_connected", Duration::from_secs(2));
        assert_eq!(checked["request_id"], "f2");
        assert_eq!(checked["ok"], false);
        assert_eq!(checked["error"], "log in to Tesla in Settings first");
        let config = receive(&receiver, "config_loaded", Duration::from_secs(2));
        assert_eq!(config["remote_mode"], "off");
        assert_eq!(config["fleet_client_id"], "");
        // Backed out of the login page: the login under way, and its
        // secret, are dropped; its redirect finishes nothing.
        assert_eq!(start("s3cret")["ok"], true);
        assert!(runtime.submit(r#"{"op":"cancel_fleet_login"}"#));
        let finish = serde_json::json!({
            "op": "finish_fleet_login", "request_id": "f3",
            "url": "https://eel.example.com/cb?code=c&state=s"
        });
        assert!(runtime.submit(&finish.to_string()));
        let finished = receive(&receiver, "fleet_connected", Duration::from_secs(2));
        assert_eq!(finished["ok"], false);
        assert_eq!(finished["error"], "no login under way: start it again");
        drop(runtime);
    }

    /// A key's name is kept by its point however the key was given (hex
    /// from the list, a .pem file from Add Key), and reaches the UI.
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn a_key_is_named_and_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        let key = crate::keys::PrivateKey::generate();
        let hex = crate::keys::hex(&key.public_point());
        let file = dir.path().join("tablet.pem");
        std::fs::write(&file, key.public_pem().unwrap()).unwrap();
        let runtime = Runtime::launch(Core::new(dir.path(), None).unwrap(), false);
        let (receiver, _sender) = observe(&runtime);
        receive(&receiver, "initialized", Duration::from_secs(2));
        let name = |key: &str, name: &str| {
            let request =
                serde_json::json!({"op": "set_key_name", "public_key": key, "name": name});
            assert!(runtime.submit(&request.to_string()));
            receive(&receiver, "config_loaded", Duration::from_secs(2))["key_names"].clone()
        };
        // A key is named by its point: never a file, which the control loop
        // would read again (the add names its key itself, read once).
        assert_eq!(
            name(file.to_str().unwrap(), "Garage tablet"),
            serde_json::json!({})
        );
        assert_eq!(
            name(&hex, " Garage tablet "),
            serde_json::json!({ &hex: "Garage tablet" })
        );
        assert_eq!(
            name(&hex.to_uppercase(), "Tablet"),
            serde_json::json!({ &hex: "Tablet" })
        );
        // Not a name: kept as it was.
        assert_eq!(
            name(&hex, &"x".repeat(65)),
            serde_json::json!({ &hex: "Tablet" })
        );
        assert_eq!(
            name(&hex, "two\nlines"),
            serde_json::json!({ &hex: "Tablet" })
        );
        assert_eq!(name(&hex, ""), serde_json::json!({}));
        drop(runtime);
    }

    /// What `TeslaClient::fetchAppKey` submits is answered by the control
    /// loop, not the executor: a link that names no domain fails at once.
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn an_app_key_request_is_answered_with_its_id() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = Runtime::launch(Core::new(dir.path(), None).unwrap(), false);
        let (receiver, _sender) = observe(&runtime);
        receive(&receiver, "initialized", Duration::from_secs(2));
        assert!(
            runtime.submit(r#"{"op":"fetch_app_key","request_id":"k1","domain":"example.com/x"}"#)
        );
        let answer = receive(&receiver, "app_key_fetched", Duration::from_secs(5));
        assert_eq!(answer["request_id"], "k1");
        assert_eq!(answer["ok"], false);
        assert_eq!(answer["key"], "");
        assert_eq!(answer["error"], "not a domain name");
        drop(runtime);
    }

    #[test]
    fn set_notification_accepts_the_qt_client_payload_and_persists() {
        // Exactly what TeslaClient::setNotificationSettings submits.
        let request: Request = serde_json::from_str(
            r#"{"op":"set_notification","enabled":true,"actions":["honk","lock","honk"]}"#,
        )
        .unwrap();
        let Request::Control(ControlRequest::SetNotification { enabled, actions }) = request else {
            panic!("set_notification")
        };
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(dir.path(), None).unwrap();
        core.set_notification(enabled, &actions).unwrap();
        let reloaded = Core::new(dir.path(), None).unwrap();
        assert_eq!(
            reloaded.notification_settings(),
            (
                true,
                vec![
                    crate::cover_action::CoverAction::Honk,
                    crate::cover_action::CoverAction::Lock
                ]
            )
        );
    }

    #[test]
    fn application_state_names_match_qt_client_and_tolerate_unknown_ones() {
        for (name, state) in [
            ("active", AppState::Active),
            ("inactive", AppState::Inactive),
            ("hidden", AppState::Hidden),
            ("suspended", AppState::Suspended),
            ("unknown", AppState::Unknown),
            ("something-new", AppState::Unknown),
        ] {
            let request = format!(r#"{{"op":"application_state","state":"{name}"}}"#);
            let Ok(Request::Control(ControlRequest::ApplicationState { state: parsed })) =
                serde_json::from_str(&request)
            else {
                panic!("{name}")
            };
            assert_eq!(parsed, state, "{name}");
        }
    }

    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn blocked_ble_keeps_control_and_presence_responsive_and_shutdown_skips_queue() {
        let dir = tempfile::tempdir().unwrap();
        let vin = "5YJ3E1EA0PF200001";
        // Vehicle commands never complete on their own: only shutdown ends them.
        fake::script(
            vin,
            fake::Script {
                hold: vec![fake::VEHICLE_COMMAND],
                ..fake::Script::default()
            },
        );
        let runtime = Runtime::launch(
            fake_core(dir.path(), vin, crate::config::VinState::Paired),
            false,
        );
        let (receiver, _sender) = observe(&runtime);
        receive(&receiver, "initialized", Duration::from_secs(2));
        // The car advertises nearby: presence connects.
        let near = loop {
            fake::observe_target(vin, fake::ObservationKind::Advertisement, 0, 7, -60);
            if let Ok(event) = receiver.recv_timeout(Duration::from_millis(50)) {
                if event["type"] == "phone_key_event" && event["kind"] == "presence_near" {
                    break event;
                }
            }
        };
        assert_eq!(near["vin"], vin);
        assert!(runtime.submit(r#"{"op":"run","request_id":"slow","cmd":"lock","args":[]}"#));
        eventually("a held operation", || fake::held(vin) == 1);

        let start = Instant::now();
        assert!(runtime.submit(r#"{"op":"get_config"}"#));
        let config = receive(&receiver, "config_loaded", Duration::from_millis(100));
        assert_eq!(config["vin"], vin);
        assert!(start.elapsed() < Duration::from_millis(100));
        // Presence observations are still processed while BLE work is blocked.
        fake::observe(vin, fake::ObservationKind::Authenticated, 0);
        let event = receive(&receiver, "phone_key_event", Duration::from_secs(1));
        assert_eq!(event["kind"], "presence_auth_ok");
        assert!(runtime.submit(r#"{"op":"snapshot"}"#));
        receive(&receiver, "initialized", Duration::from_millis(100));
        let snapshot = receive(&receiver, "phone_key_state", Duration::from_millis(100));
        assert_eq!(snapshot["link"], "authorized");
        assert!(runtime
            .submit(&json!({"op":"export_automagic", "documents_dir":dir.path()}).to_string()));
        let exported = receive(
            &receiver,
            "automagic_export_finished",
            Duration::from_secs(2),
        );
        assert_eq!(exported["ok"], true);
        assert!(std::path::Path::new(exported["path"].as_str().unwrap())
            .join("flows.json")
            .exists());
        // A second command while the lock runs: refused at once (`Slot`).
        assert!(runtime.submit(r#"{"op":"run","request_id":"second","cmd":"lock","args":[]}"#));
        let refused = receive(&receiver, "command_finished", Duration::from_millis(100));
        assert_eq!(refused["request_id"], "second");
        assert_eq!(refused["exit_code"], EXIT_BUSY);
        // The queue's bound: requests that take no command's place.
        let save = r#"{"op":"set_config","vin":"","model":"","key_name":"phone","connect_timeout_sec":20,"command_timeout_sec":5,"cover_left_action":"flash-lights","cover_right_action":"honk"}"#;
        for _ in 0..64 {
            assert!(runtime.submit(save));
        }
        assert!(!runtime.submit(save));
        assert!(
            runtime.submit(r#"{"op":"preview_destination","request_id":"nav","text":"geo:45,9"}"#)
        );
        receive(
            &receiver,
            "destination_previewed",
            Duration::from_millis(100),
        );
        let start = Instant::now();
        assert!(runtime.submit(r#"{"op":"shutdown"}"#));
        assert!(!runtime.submit(r#"{"op":"get_config"}"#));
        drop(runtime);
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn phone_key_machine_state_tracks_events_independently_of_diagnostics() {
        let dir = tempfile::tempdir().unwrap();
        let vin = "5YJ3E1EA0PF200002";
        let core = fake_core(dir.path(), vin, crate::config::VinState::Unpaired);
        let client = core.protocol();
        let sink = Notifications::default();
        let (sender, receiver) = mpsc::channel();
        let mut sender = Box::new(sender);
        sink.observe(Some(Observer {
            callback: notification,
            context: std::ptr::addr_of_mut!(*sender) as usize,
        }));
        let mut phone = PhoneState::default();
        let stopped = AtomicU64::new(0);
        for (kind, bluetooth_off, link, active) in [
            (PresenceEvent::Near, false, "connected", true),
            (PresenceEvent::AuthOk, false, "authorized", true),
            (PresenceEvent::Inside, false, "authorized", true),
            (PresenceEvent::Error, true, "bluetooth-off", true),
            (PresenceEvent::AuthFailed, false, "error", true),
            (PresenceEvent::Disconnected, false, "scanning", true),
            (PresenceEvent::Stopped, false, "stopped", false),
        ] {
            client.emit_for_test(
                crate::ids::vin(vin),
                kind,
                "diagnostic wording unrelated to state",
                bluetooth_off,
            );
            let stop_seen = phone.poll(&core, &sink, &stopped);
            assert_eq!(stop_seen, kind == PresenceEvent::Stopped);
            let state = receive(&receiver, "phone_key_state", Duration::from_secs(1));
            assert_eq!(state["link"], link, "{kind}");
            assert_eq!(state["active"], active, "{kind}");
        }
        assert_eq!(stopped.load(Ordering::SeqCst), core.session_generation());
        sink.observe(None);
    }

    #[test]
    fn delayed_away_publication_preserves_raw_events_and_uses_standard_event_shape() {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(
            dir.path(),
            Some(crate::protocol_client::ProtocolClient::with_library(
                fake::library(),
            )),
        )
        .unwrap();
        let vin = "5YJ3E1EA0PF200006";
        rt::test_block_on(core.set_config(vin, "", "phone", 20, 5)).unwrap();
        core.protocol()
            .emit_for_test(crate::ids::vin(vin), PresenceEvent::Far, "", false);
        let (sender, receiver) = mpsc::channel();
        let sink = Notifications::default();
        let mut sender = Box::new(sender);
        sink.observe(Some(Observer {
            callback: notification,
            context: std::ptr::addr_of_mut!(*sender) as usize,
        }));
        let mut phone = PhoneState {
            active: true,
            link: PhoneKeyLink::Scanning,
            ..PhoneState::default()
        };
        phone.poll(&core, &sink, &AtomicU64::new(0));
        assert_eq!(
            receive(&receiver, "phone_key_event", Duration::from_secs(1))["kind"],
            "presence_far"
        );
        receive(&receiver, "phone_key_state", Duration::from_secs(1));
        phone.publish_due_away(&core, &sink, phone.away.deadline().unwrap());
        let event = receive(&receiver, "phone_key_event", Duration::from_secs(1));
        assert_eq!(event["kind"], "presence_away_confirmed");
        assert_eq!(event["vin"], vin);
        assert_eq!(event["error"], "");
        assert!(event["time"].as_str().unwrap().ends_with('Z'));
        phone.publish_due_away(&core, &sink, Instant::now() + Duration::from_secs(360));
        assert!(receiver.try_recv().is_err());
        sink.observe(None);
    }

    /// The phone key's start failed (key storage locked); started once it
    /// is unlocked, its state is shown, not dropped as a late duplicate.
    /// A late "scanning" after it connected still is.
    #[test]
    fn a_start_after_a_failed_one_is_shown() {
        let dir = tempfile::tempdir().unwrap();
        let core = fake_core(
            dir.path(),
            "5YJ3E1EA0PF200047",
            crate::config::VinState::Paired,
        );
        let generation = core.session_generation();
        let state = |active, link| Notification::PhoneKeyState {
            active,
            link,
            status: String::new(),
            generation,
        };
        let mut phone = PhoneState::default();
        assert!(phone.accept_completion(&core, &state(false, PhoneKeyLink::Error)));
        assert!(
            phone.accept_completion(&core, &state(true, PhoneKeyLink::Scanning)),
            "the start after the failed one was dropped"
        );
        assert!(phone.active);
        phone.link = PhoneKeyLink::Connected;
        assert!(!phone.accept_completion(&core, &state(true, PhoneKeyLink::Scanning)));
        assert_eq!(phone.link, PhoneKeyLink::Connected);
    }

    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn blocked_key_generation_does_not_hold_the_configuration_lock() {
        let dir = tempfile::tempdir().unwrap();
        let vin = "5YJ3E1EA0PF200003";
        // Replacing the key stops presence first; that radio work never ends.
        fake::script(
            vin,
            fake::Script {
                hold: vec![fake::WATCH_STOP],
                ..fake::Script::default()
            },
        );
        let runtime = Runtime::launch(
            fake_core(dir.path(), vin, crate::config::VinState::Paired),
            false,
        );
        let (receiver, _sender) = observe(&runtime);
        receive(&receiver, "initialized", Duration::from_secs(2));
        eventually("phone key on", || runtime.core.phone_key_enabled());
        assert!(runtime.submit(r#"{"op":"generate_key","request_id":"key-1","force":true}"#));
        eventually("a held operation", || fake::held(vin) == 1);
        assert!(runtime.submit(r#"{"op":"get_config"}"#));
        assert_eq!(
            receive(&receiver, "config_loaded", Duration::from_millis(100))["has_key"],
            true
        );
        drop(runtime);
    }

    /// The executor holds `phone_key_gate` here through a key generation
    /// that does not end: the settings switches apply all the same, and the
    /// control loop goes on answering.
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn a_settings_switch_applies_while_the_executor_is_busy() {
        let dir = tempfile::tempdir().unwrap();
        let vin = "5YJ3E1EA0PF200013";
        fake::script(
            vin,
            fake::Script {
                hold: vec![fake::WATCH_STOP],
                ..fake::Script::default()
            },
        );
        let runtime = Runtime::launch(
            fake_core(dir.path(), vin, crate::config::VinState::Paired),
            false,
        );
        let (receiver, _sender) = observe(&runtime);
        receive(&receiver, "initialized", Duration::from_secs(2));
        eventually("phone key on", || runtime.core.phone_key_enabled());
        assert!(runtime.submit(r#"{"op":"generate_key","request_id":"key-1","force":true}"#));
        eventually("a held operation", || fake::held(vin) == 1);
        assert!(!runtime.core.phone_may_sleep());
        // An earlier `config_loaded` may still be queued: wait for one that
        // shows the change.
        let shown = |field: &str| {
            while receive(&receiver, "config_loaded", Duration::from_millis(500))[field] != true {}
        };
        assert!(runtime.submit(r#"{"op":"set_phone_may_sleep","enabled":true}"#));
        shown("phone_may_sleep");
        assert!(runtime.submit(r#"{"op":"set_notification","enabled":true,"actions":["honk"]}"#));
        shown("notification_enabled");
        assert!(fake::held(vin) == 1, "the executor was busy throughout");
        let saved = Core::new(dir.path(), None).unwrap();
        assert!(saved.phone_may_sleep());
        assert!(saved.notification_settings().0);
        drop(runtime);
    }

    /// The executor's config reply waits in the queue while the control loop
    /// saves and shows a switch: when it is handled, it must show the switch
    /// too, not the configuration of when it was queued.
    #[test]
    fn a_queued_config_reply_shows_a_switch_saved_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(dir.path(), None).unwrap();
        let (relay, mut completions) = tokio::sync::mpsc::unbounded_channel();
        let executor = Relay::new(relay);
        executor.config_changed(&core);
        core.set_phone_may_sleep(true).unwrap();
        let Ok(Completion::ConfigChanged) = completions.try_recv() else {
            panic!("the executor queues a copy of the configuration");
        };
        let Notification::ConfigLoaded {
            phone_may_sleep, ..
        } = config_loaded(&core)
        else {
            panic!("config_loaded");
        };
        assert!(phone_may_sleep);
    }

    /// A link lost while waiting for the NFC card ends pairing at once:
    /// nothing would connect again in the rest of the 90 s.
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn pairing_ends_at_once_when_the_link_is_lost() {
        let dir = tempfile::tempdir().unwrap();
        let vin = "5YJ3E1EA0PF200018";
        let lost = fake::Planned {
            status: fake::NOT_CONNECTED,
            error: "link lost".into(),
            close: None,
        };
        fake::script(
            vin,
            fake::Script {
                planned: [(fake::ENROLLMENT_STATUS, [lost].into())].into(),
                ..fake::Script::default()
            },
        );
        let runtime = Runtime::launch(
            fake_core(dir.path(), vin, crate::config::VinState::Unpaired),
            false,
        );
        let (receiver, _sender) = observe(&runtime);
        receive(&receiver, "initialized", Duration::from_secs(2));
        assert!(runtime.submit(r#"{"op":"pair","request_id":"pair-1"}"#));
        let paired = receive(&receiver, "paired", Duration::from_secs(3));
        assert_eq!(paired["ok"], false, "{paired}");
        drop(runtime);
    }

    /// Pairing holds the one command's place (`Slot`): an Unlock tapped
    /// while it waits for the card is refused, not run up to 90 s later.
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn pairing_holds_the_one_commands_place() {
        let dir = tempfile::tempdir().unwrap();
        let vin = "5YJ3E1EA0PF200016";
        fake::script(
            vin,
            fake::Script {
                hold: vec![fake::ENROLLMENT_STATUS],
                ..fake::Script::default()
            },
        );
        let runtime = Runtime::launch(
            fake_core(dir.path(), vin, crate::config::VinState::Unpaired),
            false,
        );
        let (receiver, _sender) = observe(&runtime);
        receive(&receiver, "initialized", Duration::from_secs(2));
        assert!(runtime.submit(r#"{"op":"pair","request_id":"pair-1"}"#));
        eventually("the pairing waiting for the card", || {
            fake::submitted(vin).contains(&fake::ENROLLMENT_STATUS)
        });
        // An Unlock tapped meanwhile: refused now, not run long after.
        assert!(runtime.submit(r#"{"op":"run","request_id":"u","cmd":"unlock","args":[]}"#));
        let refused = receive(&receiver, "command_finished", Duration::from_secs(2));
        assert_eq!(refused["request_id"], "u");
        assert_eq!(refused["exit_code"], EXIT_BUSY);
        // So is a second pairing, said as a pairing's answer to its own
        // request: the UI goes on showing the first one as running.
        assert!(runtime.submit(r#"{"op":"pair","request_id":"pair-2"}"#));
        let second = receive(&receiver, "paired", Duration::from_secs(2));
        assert_eq!(second["ok"], false);
        assert_eq!(second["request_id"], "pair-2");
        // A key generation refused as busy is not a key to replace.
        assert!(runtime.submit(r#"{"op":"generate_key","request_id":"key-2","force":false}"#));
        let generation = receive(&receiver, "key_generated", Duration::from_secs(2));
        assert_eq!(generation["request_id"], "key-2");
        assert_eq!(generation["ok"], false);
        assert_eq!(generation["unusable"], false);
        fake::release(vin);
        drop(runtime);
    }

    /// The car confirms a new key only once the NFC card is tapped: until
    /// then the executor waits between checks.
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn pairing_waits_for_the_nfc_card() {
        let dir = tempfile::tempdir().unwrap();
        let vin = "5YJ3E1EA0PF200015";
        let unconfirmed = fake::Planned {
            status: fake::FAILED,
            error: "not enrolled yet".into(),
            close: None,
        };
        fake::script(
            vin,
            fake::Script {
                planned: [(fake::ENROLLMENT_STATUS, [unconfirmed].into())].into(),
                ..fake::Script::default()
            },
        );
        let runtime = Runtime::launch(
            fake_core(dir.path(), vin, crate::config::VinState::Unpaired),
            false,
        );
        let (receiver, _sender) = observe(&runtime);
        receive(&receiver, "initialized", Duration::from_secs(2));
        assert!(runtime.submit(r#"{"op":"pair","request_id":"pair-1"}"#));
        let paired = receive(&receiver, "paired", Duration::from_secs(5));
        assert_eq!(paired["ok"], true, "{paired}");
        // Shown on every page, not only the pairing page's own read.
        receive(&receiver, "config_loaded", Duration::from_secs(2));
        let checks = fake::submitted(vin)
            .into_iter()
            .filter(|&code| code == fake::ENROLLMENT_STATUS)
            .count();
        assert_eq!(checks, 2);
        drop(runtime);
    }

    #[test]
    fn detachment_waits_for_callbacks_already_in_flight() {
        struct Context {
            entered: mpsc::Sender<()>,
            release: Mutex<mpsc::Receiver<()>>,
        }
        unsafe extern "C" fn blocked(context: *mut c_void, _: *const c_char) {
            let context = unsafe { &*context.cast::<Context>() };
            context.entered.send(()).unwrap();
            context.release.lock().unwrap().recv().unwrap();
        }
        let sink = Arc::new(Notifications::default());
        let (entered, entry) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let mut context = Box::new(Context {
            entered,
            release: Mutex::new(wait),
        });
        sink.observe(Some(Observer {
            callback: blocked,
            context: std::ptr::addr_of_mut!(*context) as usize,
        }));
        let delivery = thread::spawn({
            let sink = Arc::clone(&sink);
            move || sink.send(&Notification::Initialized { ok: true })
        });
        entry.recv_timeout(Duration::from_secs(1)).unwrap();
        let (done, detached) = mpsc::channel();
        let detach = thread::spawn({
            let sink = Arc::clone(&sink);
            move || {
                sink.observe(None);
                done.send(()).unwrap();
            }
        });
        assert!(matches!(
            detached.recv_timeout(Duration::from_millis(20)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        release.send(()).unwrap();
        detached.recv_timeout(Duration::from_secs(1)).unwrap();
        delivery.join().unwrap();
        detach.join().unwrap();
        drop(context);
        sink.send(&Notification::Initialized { ok: true });
    }

    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn cover_preferences_default_save_publish_and_survive_restart() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().to_string_lossy().into_owned();
        for first_start in [true, false] {
            let runtime = Runtime::new(Core::new(state.clone(), None).unwrap(), Arc::default());
            let (receiver, _sender) = observe(&runtime);
            assert!(runtime.submit(r#"{"op":"get_config"}"#));
            let loaded = receive(&receiver, "config_loaded", Duration::from_secs(2));
            assert_eq!(
                loaded["cover_left_action"],
                if first_start {
                    "frunk-open"
                } else {
                    "flash-lights"
                }
            );
            assert_eq!(
                loaded["cover_right_action"],
                if first_start { "trunk-open" } else { "honk" }
            );
            if first_start {
                assert!(runtime.submit(r#"{"op":"set_config","vin":"","model":"","key_name":"phone","connect_timeout_sec":20,"command_timeout_sec":5,"cover_left_action":"flash-lights","cover_right_action":"honk"}"#));
                // Saving pushes the new config to the cover without a UI poll.
                let updated = receive(&receiver, "config_loaded", Duration::from_secs(2));
                assert_eq!(updated["cover_left_action"], "flash-lights");
                assert_eq!(updated["cover_right_action"], "honk");
                assert_eq!(
                    receive(&receiver, "config_saved", Duration::from_secs(2))["ok"],
                    true
                );
            }
            drop(runtime);
        }
    }

    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn commands_and_delayed_refresh_are_rust_driven_and_callbacks_detach() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().to_string_lossy().into_owned();
        let runtime = Runtime::new(Core::new(state, None).unwrap(), Arc::default());
        let (receiver, sender) = observe(&runtime);
        assert!(
            receive(&receiver, "initialized", Duration::from_secs(2))["ok"]
                .as_bool()
                .unwrap()
        );
        assert!(
            !receive(&receiver, "phone_key_state", Duration::from_secs(2))["active"]
                .as_bool()
                .unwrap()
        );
        assert!(runtime.submit(r#"{"op":"get_config"}"#));
        assert!(
            !receive(&receiver, "config_loaded", Duration::from_secs(2))["has_key"]
                .as_bool()
                .unwrap()
        );
        assert!(
            runtime.submit(r#"{"op":"run","request_id":"command-7","cmd":"unknown","args":[]}"#)
        );
        assert_eq!(
            receive(&receiver, "command_error", Duration::from_secs(2))["request_id"],
            "command-7"
        );
        assert!(
            runtime.submit(r#"{"op":"preview_destination","request_id":"nav","text":"geo:45,9"}"#)
        );
        let preview = receive(&receiver, "destination_previewed", Duration::from_secs(2));
        assert_eq!(preview["request_id"], "nav");
        assert_eq!(preview["kind"], "gps");
        assert!(preview["ok"].as_bool().unwrap());
        assert!(!runtime.submit(r#"{"op":"unknown_operation"}"#));
        assert!(!runtime.submit(r#"{"op":"run","request_id":"bad","cmd":"ping","args":[7]}"#));
        assert!(runtime.submit(
            r#"{"op":"run","request_id":"toggle","cmd":"unknown","args":[],"refresh_status":true}"#
        ));
        // No event loop or UI poll: Rust expires the deadline while we sleep.
        thread::sleep(Duration::from_millis(2700));
        receive(
            &receiver,
            "status_refresh_requested",
            Duration::from_secs(1),
        );
        unsafe { runtime.observe(None, std::ptr::null_mut()) };
        while receiver.try_recv().is_ok() {}
        drop(sender);
        assert!(runtime.submit(r#"{"op":"get_config"}"#));
        drop(runtime); // Joins the worker; no stale callback may touch sender.
        assert!(receiver.try_recv().is_err());
    }

    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn preview_and_share_failures_publish_empty_results() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = Runtime::launch(Core::new(dir.path(), None).unwrap(), false);
        let (receiver, _sender) = observe(&runtime);
        assert!(
            runtime.submit(r#"{"op":"preview_destination","request_id":"ok","text":"geo:45,9"}"#)
        );
        assert_eq!(
            receive(&receiver, "destination_previewed", Duration::from_secs(2))["kind"],
            "gps"
        );
        assert!(
            runtime.submit(r#"{"op":"preview_destination","request_id":"bad","text":"999,999"}"#)
        );
        let failed = receive(&receiver, "destination_previewed", Duration::from_secs(2));
        assert_eq!(failed["request_id"], "bad");
        assert_eq!(failed["ok"], false);
        for field in ["kind", "value1", "value2"] {
            assert_eq!(
                failed[field], "",
                "{field} must not carry an earlier preview"
            );
        }
        assert_ne!(failed["error"], "");
        assert!(
            runtime.submit(r#"{"op":"share_destination","request_id":"share","text":"geo:45,9"}"#)
        );
        let shared = receive(&receiver, "share_finished", Duration::from_secs(2));
        assert_eq!(shared["ok"], false);
        assert_eq!(shared["output"], "");
        assert_ne!(shared["error"], "");
        unsafe { runtime.observe(None, std::ptr::null_mut()) };
        drop(runtime);
    }

    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn failed_start_is_retried_without_a_ui_poll() {
        let dir = tempfile::tempdir().unwrap();
        let vin = "5YJ3E1EA0PF200004";
        fake::script(
            vin,
            fake::Script {
                statuses: [(fake::WATCH_START, (fake::FAILED, "radio failure".into()))].into(),
                ..fake::Script::default()
            },
        );
        let runtime = Runtime::launch(
            fake_core(dir.path(), vin, crate::config::VinState::Paired),
            false,
        );
        let (receiver, _sender) = observe(&runtime);
        receive(&receiver, "initialized", Duration::from_secs(2));
        // The real five-second retry deadline must fire autonomously.
        let event = receive(&receiver, "phone_key_event", Duration::from_secs(8));
        assert_eq!(event["kind"], "presence_stopped");
        assert_eq!(event["vin"], vin);
        assert_ne!(event["error"].as_str().unwrap(), "");
        assert!(event["time"].as_str().unwrap().ends_with('Z'));
        unsafe { runtime.observe(None, std::ptr::null_mut()) };
        drop(runtime);
    }

    /// The key-storage prompt takes the screen: dismissed, the app is in
    /// front again, possibly before the prompt's failure is noted. That
    /// return must not bring the prompt straight back.
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn a_dismissed_key_prompt_does_not_come_straight_back() {
        let dir = tempfile::tempdir().unwrap();
        let vin = "5YJ3E1EA0PF499964";
        crate::config::Config {
            vin: Some(crate::ids::vin(vin)),
            vin_state: crate::config::VinState::Paired,
            ..crate::config::Config::default()
        }
        .save(&dir.path().join("config.json"))
        .unwrap();
        let vault = Arc::new(crate::vault::TestVault::in_dir(dir.path()));
        let key = crate::keys::PrivateKey::generate();
        crate::vault::KeyVault::store(&*vault, key.to_pem().unwrap().as_bytes()).unwrap();
        crate::keys::write_public(&key, &dir.path().join("public_key.pem")).unwrap();
        vault.locked.store(true, Ordering::SeqCst);
        // Every prompt is dismissed.
        vault.fail_load.store(true, Ordering::SeqCst);
        let client = crate::protocol_client::ProtocolClient::with_library(fake::library());
        let core = Core::with_vault(dir.path(), Some(client), vault.clone()).unwrap();
        let runtime = Runtime::launch(core, false);
        // A while after startup's own prompt (`Core::with_vault`).
        runtime.core.forget_key_prompt();
        vault.prompts.store(0, Ordering::SeqCst);
        let active = r#"{"op":"application_state","state":"active"}"#;
        vault.hold_prompt.store(true, Ordering::SeqCst);
        assert!(runtime.submit(active));
        eventually("the prompt", || vault.prompts.load(Ordering::SeqCst) == 1);
        // Dismissed: the app is in front again before the prompt returns.
        assert!(runtime.submit(r#"{"op":"application_state","state":"inactive"}"#));
        assert!(runtime.submit(active));
        thread::sleep(Duration::from_millis(100));
        vault.hold_prompt.store(false, Ordering::SeqCst);
        thread::sleep(Duration::from_millis(500));
        assert_eq!(
            vault.prompts.load(Ordering::SeqCst),
            1,
            "prompted again right after it was dismissed"
        );
        drop(runtime);
    }

    /// Autostarted after a boot, the app cannot read the key yet. It used to
    /// stay without phone key until it was restarted (user report, 0.5.5).
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn the_phone_key_starts_once_a_locked_key_is_readable() {
        for by_command in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let vin = if by_command {
                "5YJ3E1EA0PF499962"
            } else {
                "5YJ3E1EA0PF499963"
            };
            crate::config::Config {
                vin: Some(crate::ids::vin(vin)),
                vin_state: crate::config::VinState::Paired,
                ..crate::config::Config::default()
            }
            .save(&dir.path().join("config.json"))
            .unwrap();
            let vault = Arc::new(crate::vault::TestVault::in_dir(dir.path()));
            let key = crate::keys::PrivateKey::generate();
            crate::vault::KeyVault::store(&*vault, key.to_pem().unwrap().as_bytes()).unwrap();
            crate::keys::write_public(&key, &dir.path().join("public_key.pem")).unwrap();
            vault.locked.store(true, Ordering::SeqCst);
            vault.fail_load.store(true, Ordering::SeqCst);
            let client = crate::protocol_client::ProtocolClient::with_library(fake::library());
            let core = Core::with_vault(dir.path(), Some(client), vault.clone()).unwrap();
            let runtime = Runtime::launch(core, false);
            let active = r#"{"op":"application_state","state":"active"}"#;
            let idle = |what: &str| {
                thread::sleep(Duration::from_millis(300));
                assert!(!runtime.core.phone_key_enabled(), "{what}");
                assert!(vault.locked.load(Ordering::SeqCst), "{what}");
            };
            idle("the key cannot be read yet");
            // From now on the prompt would succeed.
            vault.fail_load.store(false, Ordering::SeqCst);
            assert!(runtime.submit(active));
            idle("prompted again right after the prompt was dismissed");

            if by_command {
                assert!(runtime.submit(r#"{"op":"run","request_id":"r","cmd":"lock","args":[]}"#));
            } else {
                runtime.core.forget_key_prompt(); // a while later
                assert!(runtime.submit(active));
            }
            eventually("phone key on", || runtime.core.phone_key_enabled());
            eventually("watch start", || {
                fake::submitted(vin).contains(&fake::WATCH_START)
            });
        }
    }

    /// Unlocked within the pause of startup's failed key read (the phone
    /// rebooted, its user unlocks it at once): the key is read all the
    /// same, the phone key starts. The unlock asks once; spent on the
    /// pause, the phone key stayed off until the app was opened.
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn an_unlock_during_the_prompt_pause_starts_the_phone_key() {
        let dir = tempfile::tempdir().unwrap();
        let vin = "5YJ3E1EA0PF499975";
        crate::config::Config {
            vin: Some(crate::ids::vin(vin)),
            vin_state: crate::config::VinState::Paired,
            ..crate::config::Config::default()
        }
        .save(&dir.path().join("config.json"))
        .unwrap();
        let vault = Arc::new(crate::vault::TestVault::in_dir(dir.path()));
        let key = crate::keys::PrivateKey::generate();
        crate::vault::KeyVault::store(&*vault, key.to_pem().unwrap().as_bytes()).unwrap();
        crate::keys::write_public(&key, &dir.path().join("public_key.pem")).unwrap();
        vault.locked.store(true, Ordering::SeqCst);
        // Startup's read fails: the pause starts.
        vault.fail_load.store(true, Ordering::SeqCst);
        let client = crate::protocol_client::ProtocolClient::with_library(fake::library());
        let core = Core::with_vault(dir.path(), Some(client), vault.clone()).unwrap();
        let runtime = Runtime::launch(core, false);
        assert!(!runtime.core.key_prompt_due(), "no pause");
        // Unlocked: the storage opens.
        vault.fail_load.store(false, Ordering::SeqCst);
        runtime.lifecycle.device_unlocked();
        eventually("phone key on", || runtime.core.phone_key_enabled());
    }

    /// Presence that cannot start because Bluetooth is off publishes
    /// `link: "bluetooth-off"`, the UI's own state for it. (The start's
    /// `Status::BluetoothOff` was lost on the way, as a generic
    /// `PresenceFailed`: the state was never shown at startup, and switched
    /// off while presence ran, only until the restart said `error`.)
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn a_bluetooth_off_start_failure_publishes_bluetooth_off_link() {
        let dir = tempfile::tempdir().unwrap();
        let vin = "5YJ3E1EA0PF300005";
        fake::script(
            vin,
            fake::Script {
                statuses: [(
                    fake::WATCH_START,
                    (
                        fake::BLUETOOTH_OFF,
                        "Bluetooth adapter is powered off".into(),
                    ),
                )]
                .into(),
                ..fake::Script::default()
            },
        );
        let runtime = Runtime::launch(
            fake_core(dir.path(), vin, crate::config::VinState::Paired),
            false,
        );
        let (receiver, _sender) = observe(&runtime);
        let state = loop {
            let state = receive(&receiver, "phone_key_state", Duration::from_secs(3));
            if state["link"] != "stopped" {
                break state;
            }
        };
        unsafe { runtime.observe(None, std::ptr::null_mut()) };
        drop(runtime);
        assert_eq!(state["active"], false);
        assert_eq!(
            state["link"], "bluetooth-off",
            "Bluetooth-off start failure published as {state}"
        );
    }
}
