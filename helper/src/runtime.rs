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

/// What the serial executor serves, one at a time: radio work, and what
/// must not overlap it.
#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum ExecutorRequest {
    Run {
        request_id: String,
        cmd: String,
        args: Vec<String>,
        #[serde(default)]
        refresh_status: bool,
    },
    GenerateKey {
        force: bool,
    },
    Pair,
    SetConfig {
        vin: String,
        model: String,
        key_name: String,
        connect_timeout_sec: i32,
        command_timeout_sec: i32,
        cover_left_action: Option<crate::cover_action::CoverAction>,
        cover_right_action: Option<crate::cover_action::CoverAction>,
    },
    ShareDestination {
        request_id: String,
        text: String,
    },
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
    /// Ends the control loop at once, and the executor at its next check.
    shutdown: CancellationToken,
    core: Arc<Core>,
    notifications: Arc<Notifications>,
    worker: tokio::task::JoinHandle<()>,
    keepalive: Option<CpuKeepAlive>,
    /// Asks for a locked key after the phone unlock.
    unlock: Option<UnlockWatch>,
    update: Option<UpdateChecker>,
}

impl Runtime {
    pub(crate) fn new(core: Core) -> Self {
        Self::launch(core, true)
    }

    fn launch(core: Core, enable_lease: bool) -> Self {
        let core = Arc::new(core);
        let keepalive = enable_lease.then(|| CpuKeepAlive::new(Arc::clone(&core)));
        let notifications = Arc::new(Notifications::default());
        let sink = Arc::clone(&notifications);
        let (requests, receiver) = mpsc::channel(64);
        let (ble_requests, ble_receiver) = mpsc::channel(64);
        let (completed, completions) = mpsc::unbounded_channel();
        let shutdown = CancellationToken::new();
        let lifecycle = Arc::new(Lifecycle {
            resume: AtomicBool::new(false),
            stopped: AtomicU64::new(0),
            ask_key: AtomicBool::new(false),
            wakeup: Notify::new(),
        });
        // Started before the first unlock after a boot (autostart).
        let unlock = (enable_lease && core.key_locked()).then(|| {
            let lifecycle = Arc::clone(&lifecycle);
            UnlockWatch::start(move || {
                lifecycle.ask_key.store(true, Ordering::SeqCst);
                lifecycle.wake();
            })
        });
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
            let relay = Relay::new(completed);
            rt::spawn(async move {
                run_ble(&core, ble_receiver, &relay, &shutdown, &lifecycle).await;
            })
        };
        let worker = {
            let (core, shutdown) = (Arc::clone(&core), shutdown.clone());
            rt::spawn(async move {
                run(&core, receiver, completions, &sink, &shutdown, &lifecycle).await;
            })
        };
        Self {
            requests,
            ble_requests,
            ble_worker,
            shutdown,
            core,
            notifications,
            worker,
            keepalive,
            unlock,
            update,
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
            Request::Executor(request) => self.ble_requests.try_send(request).is_ok(),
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
            // Snapshot must never be silently dropped: without "initialized"
            // the UI spinners never stop. try_send first (never block the UI
            // thread on a full control queue); on Full, deliver "initialized"
            // directly. The next state change publishes phone-key state.
            if self.requests.try_send(ControlRequest::Snapshot).is_err() {
                self.notifications
                    .send(&Notification::Initialized { ok: true });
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
        // Dropped on the UI thread at exit.
        let _ = rt::block_on(&mut self.worker);
        let _ = rt::block_on(&mut self.ble_worker);
        // The worker stopped mode before this releases the lease and drops
        // the final core reference (which reaps Go).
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
            if !crate::lifecycle::is_current(*generation, core.session_generation())
                || *generation < self.generation
                || (*generation != 0
                    && *generation == self.generation
                    && *link == PhoneKeyLink::Scanning)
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
    /// The phone was unlocked: read a locked key storage again.
    ask_key: AtomicBool,
    /// Has the executor look at the flags above; one stored wake-up at most,
    /// so none is lost and repeated ones merge, as the flags do.
    wakeup: Notify,
}

impl Lifecycle {
    fn wake(&self) {
        self.wakeup.notify_one();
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

#[expect(clippy::too_many_lines)]
async fn run(
    core: &Arc<Core>,
    mut receiver: mpsc::Receiver<ControlRequest>,
    mut completions: mpsc::UnboundedReceiver<Completion>,
    sink: &Arc<Notifications>,
    shutdown: &CancellationToken,
    lifecycle: &Lifecycle,
) {
    // Shared with the tasks it starts (downloads, Home Assistant).
    let shared = sink;
    let shared_core = core;
    let core: &Core = core;
    let sink: &Notifications = sink;
    let mut phone = PhoneState::default();
    let mut refresh_at = None;
    let mut suspended = false;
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
            // The executor ends only on a shutdown: a panic ends the process.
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
                let (sink, core) = (Arc::clone(shared), Arc::clone(shared_core));
                drop(rt::spawn(async move {
                    let connected = core.connect_home_assistant(&url, &token).await;
                    match &connected {
                        Ok(count) => crate::keylog::log(
                            "core",
                            &format!(
                                "Home Assistant connected: {} controls, {} telemetry readings",
                                count.0, count.1
                            ),
                        ),
                        Err(error) => crate::keylog::log(
                            "core",
                            &format!("Home Assistant not connected: {error}"),
                        ),
                    }
                    let (ok, (controls, readings), error) = match connected {
                        Ok(count) => (true, count, String::new()),
                        Err(error) => (false, (0, 0), error),
                    };
                    sink.send(&Notification::HomeAssistantConnected {
                        request_id,
                        ok,
                        controls,
                        readings,
                        error,
                    });
                    sink.config_changed(&core);
                }));
            }
            Wake::Request(Some(ControlRequest::SetRemote { mode })) => {
                match core.set_remote(mode) {
                    Ok(()) => crate::keylog::log("core", &format!("remote control: {mode:?}")),
                    Err(error) => {
                        crate::keylog::log("core", &format!("remote control not set: {error}"));
                    }
                }
                sink.config_changed(core);
            }
            Wake::Request(Some(ControlRequest::SetKeyName { public_key, name })) => {
                if let Err(error) = core.set_key_name(&public_key, &name) {
                    crate::keylog::log("core", &format!("key name not saved: {error}"));
                }
                sink.config_changed(core);
            }
            Wake::Request(Some(ControlRequest::StartFleetLogin {
                request_id,
                client_id,
                client_secret,
                redirect_uri,
                region,
            })) => {
                let started =
                    core.start_fleet_login(&client_id, &client_secret, &redirect_uri, region);
                if let Err(error) = &started {
                    crate::keylog::log("core", &format!("Tesla login not started: {error}"));
                }
                let (ok, url, error) = match started {
                    Ok(url) => (true, url, String::new()),
                    Err(error) => (false, String::new(), error),
                };
                sink.send(&Notification::FleetLoginStarted {
                    request_id,
                    ok,
                    url,
                    error,
                });
            }
            Wake::Request(Some(ControlRequest::FinishFleetLogin { request_id, url })) => {
                // Over the network: its own task, so the control loop goes on.
                let (sink, core) = (Arc::clone(shared), Arc::clone(shared_core));
                drop(rt::spawn(async move {
                    let done = core.finish_fleet_login(&url).await;
                    fleet_connected(&sink, &core, request_id, "Tesla login", done);
                }));
            }
            Wake::Request(Some(ControlRequest::CheckFleet { request_id })) => {
                let (sink, core) = (Arc::clone(shared), Arc::clone(shared_core));
                drop(rt::spawn(async move {
                    let done = core.check_fleet().await;
                    fleet_connected(&sink, &core, request_id, "Tesla login check", done);
                }));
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
            Wake::Request(Some(ControlRequest::ForgetFleet)) => {
                match core.forget_fleet().await {
                    Ok(()) => crate::keylog::log("core", "Tesla login forgotten"),
                    Err(error) => {
                        crate::keylog::log("core", &format!("Tesla login not forgotten: {error}"));
                    }
                }
                sink.config_changed(core);
            }
            Wake::Request(Some(ControlRequest::ForgetHomeAssistant)) => {
                match core.forget_home_assistant() {
                    Ok(()) => crate::keylog::log("core", "Home Assistant forgotten"),
                    Err(error) => crate::keylog::log(
                        "core",
                        &format!("Home Assistant not forgotten: {error}"),
                    ),
                }
                sink.config_changed(core);
            }
            Wake::Request(Some(ControlRequest::FetchAppKey { request_id, domain })) => {
                // A download: its own task, so the control loop goes on.
                let sink = Arc::clone(shared);
                drop(rt::spawn(async move {
                    let fetched = crate::appkey::fetch_for(&domain).await;
                    if let Err(error) = &fetched {
                        crate::keylog::log("core", &format!("app key not fetched: {error}"));
                    }
                    let (ok, key, error) = match fetched {
                        Ok(key) => (true, key, String::new()),
                        Err(error) => (false, String::new(), error.to_string()),
                    };
                    sink.send(&Notification::AppKeyFetched {
                        request_id,
                        ok,
                        key,
                        error,
                    });
                }));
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
    mut receiver: mpsc::Receiver<ExecutorRequest>,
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
        if lifecycle.ask_key.swap(false, Ordering::SeqCst) && core.key_locked() {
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
                let refresh = matches!(
                    &request,
                    ExecutorRequest::Run {
                        refresh_status: true,
                        ..
                    }
                );
                let (answer, follow_up) = dispatch(core, request, sink).await;
                sink.send(&answer);
                match follow_up {
                    FollowUp::None => {}
                    FollowUp::ConfigChanged => sink.config_changed(core),
                    FollowUp::StartPhoneKey => phone.start(core, sink).await,
                }
                if refresh {
                    sink.relay(Completion::RefreshAt(
                        Instant::now() + Duration::from_millis(2500),
                    ));
                }
            }
            None => break,
        }
    }
    core.stop_phone_key().await;
    core.reap_session().await;
}

/// Logs and answers a Fleet API login or check.
fn fleet_connected(
    sink: &Arc<Notifications>,
    core: &Arc<Core>,
    request_id: String,
    what: &str,
    done: Result<(), String>,
) {
    match &done {
        Ok(()) => crate::keylog::log("core", &format!("{what} ok")),
        Err(error) => crate::keylog::log("core", &format!("{what} failed: {error}")),
    }
    sink.send(&Notification::FleetConnected {
        request_id,
        ok: done.is_ok(),
        error: done.err().unwrap_or_default(),
    });
    sink.config_changed(core);
}

/// The saved configuration, as the UI shows it.
fn config_loaded(core: &Core) -> Notification {
    let (vin, model, key_name, connect_timeout_sec, command_timeout_sec, has_key, pem) =
        core.get_config();
    let (cover_left_action, cover_right_action) = core.cover_actions();
    let (notification_enabled, notification_actions) = core.notification_settings();
    Notification::ConfigLoaded {
        vin,
        model,
        key_name,
        connect_timeout_sec,
        command_timeout_sec,
        has_key,
        pem,
        cover_left_action,
        cover_right_action,
        vehicle_name: core.vehicle_name(),
        notification_enabled,
        notification_actions,
        phone_may_sleep: core.phone_may_sleep(),
        update_check: core.update_check() != UpdateCheck::Off,
        remote: {
            let remote = core.remote();
            let mut view = RemoteView {
                mode: remote.mode,
                ..RemoteView::default()
            };
            if let Some(ha) = remote.home_assistant {
                view.url = ha.url;
                view.controls = crate::ha::controls(&ha.entities);
                view.readings = crate::ha::readings(&ha.entities);
            }
            if let Some(fleet) = remote.fleet_api {
                view.fleet_client_id = fleet.client_id;
                view.fleet_region = serde_json::to_value(fleet.region)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default();
            }
            view
        },
        key_names: core.key_names(),
        changelog_pending: core.changelog_pending(),
    }
}

/// What follows an executor's answer, once it is sent.
enum FollowUp {
    None,
    /// The configuration changed: show it.
    ConfigChanged,
    /// Start the phone key, which the request may have made possible.
    StartPhoneKey,
}

/// Runs one vehicle command: its answer, and what follows it.
async fn run_command(
    core: &Core,
    request_id: String,
    cmd: &str,
    args: &[String],
) -> (Notification, FollowUp) {
    match core.run(cmd, args).await {
        Ok(outcome) => {
            // The cached car name changed: push it to every view.
            let renamed = outcome.ok
                && matches!(
                    cmd.parse(),
                    Ok(crate::commands::Command::VehicleName
                        | crate::commands::Command::SetVehicleName)
                );
            let answer = Notification::CommandFinished {
                request_id,
                ok: outcome.ok,
                stdout: outcome.stdout,
                stderr: outcome.stderr,
                exit_code: outcome.exit_code,
            };
            let follow_up = if renamed {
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
    }
}

/// Serves an executor request: returns its answer, to be sent, and what
/// follows it.
async fn dispatch(core: &Core, request: ExecutorRequest, sink: &Relay) -> (Notification, FollowUp) {
    match request {
        ExecutorRequest::Run {
            request_id,
            cmd,
            args,
            ..
        } => run_command(core, request_id, &cmd, &args).await,
        ExecutorRequest::GenerateKey { force } => {
            let (ok, pem, error) = match core.generate_key(force).await {
                Ok(pem) => (true, pem, String::new()),
                Err(e) => (false, String::new(), e.to_string()),
            };
            (
                Notification::KeyGenerated { ok, pem, error },
                FollowUp::StartPhoneKey,
            )
        }
        ExecutorRequest::Pair => {
            let (ok, output, error) = core
                .pair()
                .await
                .unwrap_or_else(|e| (false, String::new(), e.to_string()));
            (
                Notification::Paired { ok, output, error },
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
            let ok = result.is_ok();
            let error = result.err().map_or_else(String::new, |e| e.to_string());
            // Shown before the answer, which tells the page it is saved.
            if ok {
                sink.config_changed(core);
            }
            let follow_up = if ok {
                FollowUp::StartPhoneKey
            } else {
                FollowUp::None
            };
            (Notification::ConfigSaved { ok, error }, follow_up)
        }
        ExecutorRequest::ShareDestination { request_id, text } => {
            let (ok, output, error) = core
                .share_destination(&text)
                .await
                .unwrap_or_else(|e| (false, String::new(), e.to_string()));
            (
                Notification::ShareFinished {
                    request_id,
                    ok,
                    output,
                    error,
                },
                FollowUp::None,
            )
        }
    }
}

/// Saves the notification settings; shows what is saved, success or not.
fn save_notification(
    core: &Core,
    enabled: bool,
    actions: &[crate::cover_action::CoverAction],
    sink: &Notifications,
) {
    if let Err(error) = core.set_notification(enabled, actions) {
        crate::keylog::log("core", &format!("notification settings not saved: {error}"));
    }
    sink.config_changed(core);
}

/// Saves whether the phone may sleep; shows what is saved, success or not.
fn save_phone_may_sleep(core: &Core, enabled: bool, sink: &Notifications) {
    match core.set_phone_may_sleep(enabled) {
        Ok(()) => crate::keylog::log("core", &format!("phone_may_sleep set to {enabled}")),
        Err(error) => crate::keylog::log("core", &format!("phone_may_sleep not saved: {error}")),
    }
    sink.config_changed(core);
}

/// Saves the update check setting; shows what is saved, success or not.
fn save_update_check(core: &Core, check: UpdateCheck, sink: &Notifications) {
    match core.set_update_check(check) {
        Ok(()) => crate::keylog::log("core", &format!("update check set to {check:?}")),
        Err(error) => crate::keylog::log("core", &format!("update check not saved: {error}")),
    }
    sink.config_changed(core);
}

/// What sharing `text` would send, without sending anything.
fn preview(request_id: String, text: &str) -> Notification {
    let (ok, kind, value1, value2, error) = match Core::preview_destination(text) {
        Ok((kind, value1, value2)) => (true, Some(kind), value1, value2, String::new()),
        Err(e) => (false, None, String::new(), String::new(), e.to_string()),
    };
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

    /// Attaches a test observer to `runtime`: what it notifies arrives on
    /// the receiver. The sender must outlive the attachment (the runtime
    /// detaches it when dropped).
    fn observe(runtime: &Runtime) -> (mpsc::Receiver<Value>, Box<mpsc::Sender<Value>>) {
        let (sender, receiver) = mpsc::channel::<Value>();
        let mut sender = Box::new(sender);
        // SAFETY: the box is returned and kept alive by the caller.
        unsafe { runtime.observe(Some(notification), std::ptr::addr_of_mut!(*sender).cast()) };
        (receiver, sender)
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

    /// Each request goes to the queue that serves it; an unknown one, or
    /// one with a field it does not take, is refused.
    #[test]
    fn requests_are_routed_by_type_and_unknown_ones_refused() {
        let parse = |json: &str| serde_json::from_str::<Request>(json);
        assert!(matches!(
            parse(r#"{"op":"pair"}"#),
            Ok(Request::Executor(ExecutorRequest::Pair))
        ));
        assert!(matches!(
            parse(r#"{"op":"get_config"}"#),
            Ok(Request::Control(ControlRequest::GetConfig))
        ));
        assert!(parse(r#"{"op":"no_such_request"}"#).is_err());
        // (Serde checks the fields of a variant that has some.)
        assert!(parse(r#"{"op":"generate_key","force":true,"extra":1}"#).is_err());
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
        assert_eq!(
            name(file.to_str().unwrap(), " Garage tablet "),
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
        for _ in 0..64 {
            assert!(runtime.submit(r#"{"op":"run","request_id":"queued","cmd":"lock","args":[]}"#));
        }
        assert!(!runtime.submit(r#"{"op":"run","request_id":"full","cmd":"lock","args":[]}"#));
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
        assert!(runtime.submit(r#"{"op":"generate_key","force":true}"#));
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
        assert!(runtime.submit(r#"{"op":"generate_key","force":true}"#));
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
        assert!(runtime.submit(r#"{"op":"pair"}"#));
        let paired = receive(&receiver, "paired", Duration::from_secs(3));
        assert_eq!(paired["ok"], false, "{paired}");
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
        assert!(runtime.submit(r#"{"op":"pair"}"#));
        let paired = receive(&receiver, "paired", Duration::from_secs(5));
        assert_eq!(paired["ok"], true, "{paired}");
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
            let runtime = Runtime::new(Core::new(state.clone(), None).unwrap());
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
        let runtime = Runtime::new(Core::new(state, None).unwrap());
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

    // REVIEW ROUND 3 BUG (protocol_client.rs `outcome`/`start_presence`,
    // error.rs `OperationError::PresenceFailed(String)`, runtime.rs
    // `PhoneState::started`): when presence cannot start because Bluetooth is
    // off, the radio reports `Status::BluetoothOff`, but `RunOutcome` keeps only the error
    // text, `Core` wraps it as a generic `PresenceFailed`, and the runtime
    // publishes link `error`. The dedicated `bluetooth-off` UI state is thus
    // unreachable at startup, and when Bluetooth is switched off while
    // presence runs it is shown only until the immediate restart attempt
    // (within ~100 ms) overwrites it with `error`, re-published every 5 s.
    // Desired: a start failure classified as Bluetooth-off publishes
    // `link: "bluetooth-off"`.
    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn review_round3_bluetooth_off_start_failure_publishes_bluetooth_off_link() {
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
