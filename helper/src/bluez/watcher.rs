//! Waits for the car while it is away.
//!
//! One task owns all the state, so nothing is shared or locked. While no link
//! is up it either
//! - keeps a connection to the car pending (*passive*): once the car's device
//!   is known and bluetoothd offers `Adapter1.ConnectDevice`, or after this
//!   process connected once. For a pending LE connection the controller scans
//!   with an accept list holding only the car, so no other device wakes the
//!   phone, and the completed connection does;
//! - or runs discovery and reports the car's advertisements.
use std::collections::VecDeque;
use std::future::Future;
use std::pin::{pin, Pin};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use zbus::Variant;

use super::adapter::{self, Target};
use super::bus::{self, as_bool, as_rssi, Bus, Properties, Signal, Subscription};
use super::context::{Context, Token};
use super::error::Error;
use super::{log, rounded};
use crate::clock::Clock;
use crate::ids::BtAddress;
use crate::sync::lock;
use crate::tesla_ble::{Observation, ObservationKind};

/// How long discovery is trusted to be running without a sign it stopped.
const DISCOVERY_RECHECK: Duration = Duration::from_secs(10);
/// A reported target can be connected to for this long.
const TARGET_LIFETIME: Duration = Duration::from_secs(5);
const TARGETS_KEPT: usize = 64;
/// Bounds short `BlueZ` calls that nobody else bounds.
const QUICK: Duration = Duration::from_secs(2);

/// Pacing of the pending connection, shortened by tests.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Pacing {
    /// Longest single attempt.
    pub(crate) attempt: Duration,
    /// An attempt that lasted this long ended because the car is away (the
    /// kernel gives up after 40 s of awake time): the next follows at once. A
    /// shorter one failed, and the next waits.
    pub(crate) failed_fast: Duration,
    /// The wait after a fast failure, doubling up to `max_retry`.
    pub(crate) retry: Duration,
    pub(crate) max_retry: Duration,
    /// Fast failures in a row before falling back to discovery, for
    /// `Device1.Connect` and for `ConnectDevice`. The latter fails fast while
    /// bluetoothd still finishes an abandoned attempt.
    pub(crate) max_fast_device: u32,
    pub(crate) max_fast_address: u32,
    /// How often a link nobody took yet is reported again: targets expire,
    /// and presence may be waiting before its next attempt.
    pub(crate) hold_refresh: Duration,
}

impl Default for Pacing {
    fn default() -> Self {
        Self {
            attempt: Duration::from_secs(300),
            failed_fast: Duration::from_secs(5),
            retry: Duration::from_secs(2),
            max_retry: Duration::from_secs(30),
            max_fast_device: 5,
            max_fast_address: 20,
            hold_refresh: Duration::from_secs(1),
        }
    }
}

pub(crate) type Reporter = Arc<dyn Fn(Observation) + Send + Sync>;

/// The cars reported lately, by the token presence connects with.
#[derive(Default)]
pub(crate) struct Targets {
    clock: Clock,
    last: u64,
    recent: VecDeque<(u64, Instant, Target)>,
}

impl Targets {
    fn add(&mut self, target: Target) -> u64 {
        self.last += 1;
        if self.recent.len() == TARGETS_KEPT {
            self.recent.pop_front();
        }
        self.recent.push_back((self.last, self.clock.now(), target));
        self.last
    }

    /// The target of `token`, or the latest one, if it is fresh.
    pub(crate) fn fresh(&self, token: Option<u64>) -> Option<Target> {
        let (_, at, target) = match token {
            Some(token) => self.recent.iter().find(|(id, _, _)| *id == token)?,
            None => self.recent.back()?,
        };
        let age = self.clock.now().saturating_duration_since(*at);
        (age <= TARGET_LIFETIME).then(|| target.clone())
    }
}

enum Command {
    /// A link is being made or is up: stop looking for the car. Answered once
    /// nothing of ours is in the way of a connection.
    Pause(async_channel::Sender<()>),
    Resume,
    /// This process connected to the car.
    Connected,
    /// The car's address and address type, if known.
    Address(async_channel::Sender<Option<(String, String)>>),
    #[cfg(test)]
    Probe(async_channel::Sender<Probe>),
    /// The wait in progress is over: the retry wait or the hold refresh is
    /// due, or the pending attempt lasted long enough to have been given up
    /// by the kernel (see `Pacing::failed_fast`).
    #[cfg(test)]
    Expire,
}

/// What the watcher is doing, for the model replay.
#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Probe {
    pub(crate) paused: bool,
    /// As the model names `Pending`: "none", "calling", "waiting", "held".
    pub(crate) pending: &'static str,
    pub(crate) fast: u32,
    pub(crate) passive_failed: bool,
}

pub(crate) struct Watcher {
    /// Closed to stop the task.
    commands: async_channel::Sender<Command>,
    targets: Arc<Mutex<Targets>>,
    thread: Option<JoinHandle<()>>,
}

/// What a watcher starts from.
pub(crate) struct Setup {
    pub(crate) bus: Arc<Bus>,
    /// The name the car advertises.
    pub(crate) beacon: String,
    /// The car's (public) address from an earlier run.
    pub(crate) saved: Option<BtAddress>,
    /// A link is up already.
    pub(crate) paused: bool,
    /// This process connected to the car before.
    pub(crate) connected_before: bool,
    pub(crate) report: Reporter,
    pub(crate) pacing: Pacing,
    pub(crate) clock: Clock,
    /// Ends the watcher, like dropping it.
    pub(crate) stop: Token,
}

impl Watcher {
    /// Starts watching. Fails if there is no usable adapter.
    pub(crate) async fn start(context: &Context, setup: Setup) -> Result<Self, Error> {
        let (commands, receiver) = async_channel::unbounded();
        let targets = Arc::new(Mutex::new(Targets {
            clock: setup.clock,
            ..Targets::default()
        }));
        let mut task = Task::new(context, setup, Arc::clone(&targets)).await?;
        // The first step reports a radio that cannot scan as a failed start.
        if let Err(error) = task.seek(context).await {
            task.finish().await;
            return Err(error);
        }
        log!("event watcher started adapter={}", task.adapter);
        let thread = thread::Builder::new()
            .name("ble-watch".into())
            .spawn(move || futures_lite::future::block_on(task.run(receiver)))
            .map_err(|error| Error::Other(format!("bluez: watcher thread: {error}")))?;
        Ok(Self {
            commands,
            targets,
            thread: Some(thread),
        })
    }

    /// Whether the task ended by itself, after reporting why.
    pub(crate) fn is_finished(&self) -> bool {
        self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }

    pub(crate) fn target(&self, token: Option<u64>) -> Option<Target> {
        lock(&self.targets).fresh(token)
    }

    pub(crate) async fn pause(&self) {
        let (sender, done) = async_channel::bounded(1);
        if self.commands.send(Command::Pause(sender)).await.is_ok() {
            let _ = done.recv().await;
        }
    }

    pub(crate) fn connected(&self) {
        let _ = self.commands.try_send(Command::Connected);
    }

    pub(crate) async fn address(&self) -> Option<(String, String)> {
        let (sender, answer) = async_channel::bounded(1);
        self.commands.send(Command::Address(sender)).await.ok()?;
        answer.recv().await.ok()?
    }

    #[cfg(test)]
    pub(crate) fn resume(&self) {
        let _ = self.commands.try_send(Command::Resume);
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.commands.close();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Lets the current watcher, if any, look for the car again once a link
/// ended. Shared with the link, which may be older than the watcher (a
/// command connected before the phone key started).
#[derive(Clone, Default)]
pub(crate) struct Resumer(Arc<Mutex<Option<async_channel::WeakSender<Command>>>>);

impl Resumer {
    pub(crate) fn follow(&self, watcher: &Watcher) {
        *lock(&self.0) = Some(watcher.commands.downgrade());
    }

    pub(crate) fn resume(&self) {
        if let Some(commands) = self.commands() {
            let _ = commands.try_send(Command::Resume);
        }
    }

    fn commands(&self) -> Option<async_channel::Sender<Command>> {
        lock(&self.0)
            .as_ref()
            .and_then(async_channel::WeakSender::upgrade)
    }

    /// What the current watcher is doing.
    #[cfg(test)]
    pub(crate) async fn probe(&self) -> Option<Probe> {
        let (sender, answer) = async_channel::bounded(1);
        self.commands()?.send(Command::Probe(sender)).await.ok()?;
        answer.recv().await.ok()
    }

    /// Ends the current watcher's wait in progress. False without one.
    #[cfg(test)]
    pub(crate) fn expire(&self) -> bool {
        self.commands()
            .is_some_and(|commands| commands.try_send(Command::Expire).is_ok())
    }
}

/// Whether bluetoothd offers `Adapter1.ConnectDevice` (`bluetoothd -E`). It
/// connects by address, so it works after `BlueZ` deleted the car's object,
/// which it does whenever a connection to an unpaired device fails.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ByAddress {
    Unknown,
    Available,
    Unavailable,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Via {
    Adapter,
    Device,
}

type Boxed<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// The pending connection.
enum Pending {
    None,
    /// `BlueZ` is waiting for the car.
    Calling {
        via: Via,
        /// The car's object path then: `Task::device` may change meanwhile.
        device: String,
        started: Instant,
        call: Boxed<Result<(), Error>>,
    },
    /// Waiting after a fast failure.
    Waiting(async_io::Timer),
    /// The link is up and reported, but not taken yet.
    Held(async_io::Timer),
}

#[allow(clippy::struct_excessive_bools)] // Independent facts, not a state machine.
struct Task {
    bus: Arc<Bus>,
    adapter: String,
    beacon: String,
    subscription: Subscription,
    report: Reporter,
    targets: Arc<Mutex<Targets>>,
    pacing: Pacing,
    clock: Clock,
    stop: Token,

    paused: bool,
    connected_before: bool,
    by_address: ByAddress,
    /// The car's object path. Once known it is kept: it is derived from the
    /// address, while `BlueZ` replaces the name after a connection with the
    /// one the owner gave the car.
    device: Option<String>,
    address_type: Option<String>,
    /// The match rule for device changes: all devices until the car is
    /// known. With `DuplicateData` every advertisement of every device is a
    /// signal, hundreds a second in a crowded place.
    device_rule: String,

    /// This client's discovery session runs, as far as we know.
    discovering: bool,
    /// When discovery was last seen running; `None` to check now.
    checked: Option<Instant>,

    pending: Pending,
    /// Fast failures in a row, and the wait after the next one.
    fast_failures: u32,
    retry: Duration,
    /// The next attempt goes through `Device1.Connect`: `BlueZ` still holds
    /// the car's object, which `ConnectDevice` refuses.
    via_device_once: bool,
    /// The pending connection kept failing: use discovery until the next
    /// successful connection.
    passive_failed: bool,
    /// The pending connection's link was reported on its `Connected` signal,
    /// which comes before the request's reply (by 130-380 ms in field logs).
    announced: bool,

    /// Reads an RSSI that a signal left out.
    rssi: Option<Boxed<Option<i16>>>,
}

enum Event {
    Command(Option<Command>),
    Signal(Option<Signal>),
    /// The pending call ended.
    Called(Result<(), Error>),
    /// The wait after a failure, or the hold refresh, is over.
    Due,
    Rssi(Option<i16>),
    Recheck,
}

impl Task {
    async fn new(
        context: &Context,
        setup: Setup,
        targets: Arc<Mutex<Targets>>,
    ) -> Result<Self, Error> {
        let Setup {
            bus,
            beacon,
            saved,
            paused,
            connected_before,
            report,
            pacing,
            clock,
            stop,
        } = setup;
        let adapter = adapter::find(&bus, context).await?;
        adapter::ensure_powered(&bus, context, &adapter).await?;
        let subscription = bus.subscribe();
        let device_rule = bus::changes_below(&adapter);
        let rules = [
            bus::changes_of(&adapter),
            bus::devices_added(),
            device_rule.clone(),
        ];
        for (added, rule) in rules.iter().enumerate() {
            if let Err(error) = bus.add_match(context, rule).await {
                let cleanup = Context::timeout(QUICK);
                for rule in &rules[..added] {
                    bus.remove_match(&cleanup, rule).await;
                }
                return Err(error.during("bluez: subscribe to device signals"));
            }
        }
        let mut task = Self {
            bus,
            adapter,
            beacon,
            subscription,
            report,
            targets,
            pacing,
            clock,
            stop,
            paused,
            connected_before,
            by_address: ByAddress::Unknown,
            device: None,
            address_type: None,
            device_rule,
            discovering: false,
            checked: None,
            pending: Pending::None,
            fast_failures: 0,
            retry: pacing.retry,
            via_device_once: false,
            passive_failed: false,
            announced: false,
            rssi: None,
        };
        if let Err(error) = task.identify(context, saved).await {
            task.finish().await;
            return Err(error);
        }
        Ok(task)
    }

    /// Finds out what is known about the car and what bluetoothd offers.
    async fn identify(&mut self, context: &Context, saved: Option<BtAddress>) -> Result<(), Error> {
        let objects = self.bus.objects(context).await?;
        // Identity only: BlueZ may keep the RSSI of a car that left.
        self.device =
            adapter::find_beacon(&objects, &self.adapter, &self.beacon).map(|(path, _)| path);
        self.probe_by_address(context).await;
        if let (None, Some(saved), ByAddress::Available) = (&self.device, saved, self.by_address) {
            // BlueZ names objects after the address, so the path is known
            // even while it has no object for the car.
            let address = saved.to_string().replace(':', "_");
            self.device = Some(adapter::device_prefix(&self.adapter) + &address);
            self.address_type = Some("public".into());
            log!("watcher vehicle address restored from the config");
        }
        self.report_by_address();
        self.follow_device(context).await;
        Ok(())
    }

    async fn probe_by_address(&mut self, context: &Context) {
        let introspection = self
            .bus
            .call(
                &context.within(QUICK),
                &self.adapter,
                "org.freedesktop.DBus.Introspectable",
                "Introspect",
                &(),
            )
            .await
            .and_then(|reply| Ok(reply.body().deserialize::<String>()?));
        self.by_address = match introspection {
            Ok(xml) if xml.contains("\"ConnectDevice\"") => {
                log!("watcher ConnectDevice available: pending connect by address");
                ByAddress::Available
            }
            Ok(_) => {
                log!("watcher ConnectDevice unavailable (bluetoothd without -E): pending Device1.Connect");
                ByAddress::Unavailable
            }
            Err(error) => {
                // The first pending connection finds out.
                log!("watcher ConnectDevice probe failed: {error}");
                ByAddress::Unknown
            }
        };
    }

    fn set_by_address(&mut self, value: ByAddress) {
        if self.by_address != value {
            self.by_address = value;
            self.report_by_address();
        }
    }

    /// Whether the car can be waited for by address decides whether the phone
    /// may sleep.
    fn report_by_address(&self) {
        (self.report)(Observation {
            kind: ObservationKind::ConnectByAddress,
            value: u32::from(self.by_address == ByAddress::Available),
            ..Observation::default()
        });
    }

    async fn run(mut self, commands: async_channel::Receiver<Command>) {
        let signals = self.subscription.signals.clone();
        loop {
            match self.next(&commands, &signals).await {
                Event::Command(None) => break,
                Event::Command(Some(command)) => self.command(command).await,
                Event::Signal(None) => {
                    self.fail(&Error::Other("bluez: the D-Bus connection closed".into()));
                    break;
                }
                Event::Signal(Some(signal)) => self.signal(signal).await,
                Event::Called(result) => self.called(result).await,
                Event::Due => self.due().await,
                Event::Rssi(rssi) => self.advertised(rssi),
                Event::Recheck => {}
            }
            if let Err(error) = self.seek(&Context::timeout(5 * QUICK)).await {
                self.fail(&error);
                break;
            }
        }
        log!("watcher stopping adapter={}", self.adapter);
        self.finish().await;
    }

    async fn next(
        &mut self,
        commands: &async_channel::Receiver<Command>,
        signals: &async_channel::Receiver<Signal>,
    ) -> Event {
        // Only discovery needs looking after; a pending connection tells.
        let recheck = match self.checked {
            Some(checked) if !self.paused && self.discovering => {
                async_io::Timer::at(checked + DISCOVERY_RECHECK)
            }
            _ => async_io::Timer::never(),
        };
        let mut recheck = pin!(recheck);
        let stop = self.stop.clone();
        let mut stop = pin!(stop.cancelled());
        let mut command = pin!(commands.recv());
        let mut signal = pin!(signals.recv());
        std::future::poll_fn(|cx| {
            if stop.as_mut().poll(cx).is_ready() {
                return Poll::Ready(Event::Command(None));
            }
            if let Poll::Ready(command) = command.as_mut().poll(cx) {
                return Poll::Ready(Event::Command(command.ok()));
            }
            if let Poll::Ready(signal) = signal.as_mut().poll(cx) {
                return Poll::Ready(Event::Signal(signal.ok()));
            }
            match &mut self.pending {
                Pending::None => {}
                Pending::Calling { call, .. } => {
                    if let Poll::Ready(result) = call.as_mut().poll(cx) {
                        return Poll::Ready(Event::Called(result));
                    }
                }
                Pending::Waiting(timer) | Pending::Held(timer) => {
                    if Pin::new(timer).poll(cx).is_ready() {
                        return Poll::Ready(Event::Due);
                    }
                }
            }
            if let Some(read) = &mut self.rssi {
                if let Poll::Ready(rssi) = read.as_mut().poll(cx) {
                    self.rssi = None;
                    return Poll::Ready(Event::Rssi(rssi));
                }
            }
            recheck.as_mut().poll(cx).map(|_| Event::Recheck)
        })
        .await
    }

    async fn command(&mut self, command: Command) {
        match command {
            Command::Pause(done) => {
                self.paused = true;
                self.rssi = None;
                self.abandon_pending().await;
                self.stop_discovery().await;
                let _ = done.try_send(());
            }
            Command::Resume => self.paused = false,
            Command::Connected => {
                if !std::mem::replace(&mut self.connected_before, true) {
                    log!("pending connect armed: no continuous discovery while disconnected");
                }
                self.passive_failed = false;
            }
            Command::Address(answer) => {
                let _ = answer.try_send(self.address().await);
            }
            #[cfg(test)]
            Command::Probe(answer) => {
                let _ = answer.try_send(self.probe());
            }
            #[cfg(test)]
            Command::Expire => self.expire().await,
        }
    }

    #[cfg(test)]
    fn probe(&self) -> Probe {
        Probe {
            paused: self.paused,
            pending: match self.pending {
                Pending::None => "none",
                Pending::Calling { .. } => "calling",
                Pending::Waiting(_) => "waiting",
                Pending::Held(_) => "held",
            },
            fast: self.fast_failures,
            passive_failed: self.passive_failed,
        }
    }

    #[cfg(test)]
    async fn expire(&mut self) {
        let given_up = self.clock.now().checked_sub(self.pacing.failed_fast);
        match &mut self.pending {
            Pending::Calling { started, .. } => *started = given_up.unwrap_or(*started),
            Pending::Waiting(_) | Pending::Held(_) => self.due().await,
            Pending::None => {}
        }
    }

    async fn address(&mut self) -> Option<(String, String)> {
        let address = device_address(self.device.as_deref()?)?;
        Some((address, self.address_type().await))
    }

    /// The car's address type, kept because its object may be gone by the
    /// next attempt. Tesla vehicles use public addresses.
    async fn address_type(&mut self) -> String {
        if let Some(known) = &self.address_type {
            return known.clone();
        }
        let Some(device) = &self.device else {
            return "public".into();
        };
        let context = Context::timeout(Duration::from_secs(1));
        let read = self
            .bus
            .get(&context, device, bus::DEVICE, "AddressType")
            .await;
        let kind = match read.map(String::try_from) {
            Ok(Ok(kind)) if kind == "public" || kind == "random" => kind,
            Err(error) => {
                log!("watcher vehicle AddressType unreadable ({error}); assuming public");
                "public".into()
            }
            Ok(_) => "public".into(),
        };
        self.address_type = Some(kind.clone());
        kind
    }

    async fn signal(&mut self, signal: Signal) {
        let (path, properties) = match signal {
            Signal::Changed {
                path,
                interface,
                properties,
            } => {
                if interface == bus::ADAPTER && path == self.adapter {
                    self.checked = None;
                    self.adapter_changed(&properties).await;
                    return;
                }
                if interface != bus::DEVICE {
                    return;
                }
                (path, properties)
            }
            Signal::DeviceAdded { path, properties } => (path, properties),
        };
        if !path.starts_with(&adapter::device_prefix(&self.adapter)) {
            return;
        }
        // A car that reappears under another address is another object.
        if adapter::advertises(&properties, &self.beacon) && self.device.as_ref() != Some(&path) {
            self.device = Some(path.clone());
            self.address_type = None;
            self.follow_device(&Context::timeout(QUICK)).await;
        }
        if self.paused || self.device.as_ref() != Some(&path) {
            return;
        }
        match as_bool(&properties, "Connected") {
            // Not paused, so this is the pending connection's link (or
            // another client's).
            // Once per link: a held one was reported when it was held.
            Some(true) if !matches!(self.pending, Pending::Held(_)) => {
                log!("watcher vehicle connected (pending connect)");
                self.publish(0, true);
                self.announced = true;
            }
            Some(true) => {}
            Some(false) => {
                if matches!(self.pending, Pending::Held(_)) {
                    self.check_held().await;
                }
            }
            None => {
                if let Some(rssi) = as_rssi(&properties) {
                    self.advertised(Some(rssi));
                } else if is_advertisement(&properties) && self.rssi.is_none() {
                    self.rssi = Some(self.read_rssi(path));
                }
            }
        }
    }

    /// Bluetooth coming back on ends the wait after attempts it refused:
    /// otherwise the next one could be up to `Pacing::max_retry` away.
    async fn adapter_changed(&mut self, properties: &Properties) {
        if self.paused
            || as_bool(properties, "Powered") != Some(true)
            || !matches!(self.pending, Pending::Waiting(_))
        {
            return;
        }
        log!("watcher adapter powered on: pending connect again");
        self.reset_failures();
        self.attempt().await;
    }

    fn read_rssi(&self, path: String) -> Boxed<Option<i16>> {
        let bus = Arc::clone(&self.bus);
        Box::pin(async move {
            let context = Context::timeout(Duration::from_millis(400));
            let value = bus.get(&context, &path, bus::DEVICE, "RSSI").await.ok()?;
            i16::try_from(value).ok()
        })
    }

    fn advertised(&self, rssi: Option<i16>) {
        if let Some(rssi) = rssi {
            self.publish(i32::from(rssi), false);
        }
    }

    /// Reports the car to presence. A link has no RSSI of its own: 0 stands
    /// for "in range".
    fn publish(&self, rssi: i32, linked: bool) {
        let Some(path) = self.device.clone().filter(|_| !self.paused) else {
            return;
        };
        let target = lock(&self.targets).add(Target { path, linked });
        (self.report)(Observation {
            kind: ObservationKind::Advertisement,
            target,
            rssi,
            ..Observation::default()
        });
    }

    fn fail(&self, error: &Error) {
        log!("watcher failed: {error}");
        (self.report)(Observation {
            kind: ObservationKind::WatchFailed,
            status: error.status(),
            error: error.to_string(),
            ..Observation::default()
        });
    }

    /// Narrows the device subscription to the car once it is known. A failed
    /// change keeps the old rule.
    async fn follow_device(&mut self, context: &Context) {
        let rule = match &self.device {
            Some(device) => bus::changes_of(device),
            None => bus::changes_below(&self.adapter),
        };
        if rule == self.device_rule {
            return;
        }
        if let Err(error) = self.bus.add_match(context, &rule).await {
            log!("watcher subscription move failed: {error}");
            return;
        }
        self.bus.remove_match(context, &self.device_rule).await;
        self.device_rule = rule;
        log!("watcher subscribed device={:?}", self.device);
    }

    fn passive(&self) -> bool {
        self.device.is_some()
            && !self.passive_failed
            && (self.connected_before || self.by_address == ByAddress::Available)
    }

    /// Makes sure the car is being looked for, one way or the other. An error
    /// means the radio cannot: the watcher ends and is restarted later.
    async fn seek(&mut self, context: &Context) -> Result<(), Error> {
        if self.paused {
            return Ok(());
        }
        if self.passive() {
            if matches!(self.pending, Pending::None) {
                self.start_pending().await;
            }
            return Ok(());
        }
        self.abandon_pending().await;
        if self.discovering
            && self
                .checked
                .is_some_and(|checked| checked.elapsed() < DISCOVERY_RECHECK)
        {
            return Ok(());
        }
        adapter::ensure_powered(&self.bus, context, &self.adapter).await?;
        let running = adapter::is_discovering(&self.bus, context, &self.adapter).await;
        if !self.discovering || running != Ok(true) {
            if self.discovering {
                log!("watcher discovery lost adapter={}", self.adapter);
            }
            self.discovering = false;
            adapter::start_discovery(&self.bus, context, &self.adapter).await?;
            self.discovering = true;
        }
        self.checked = Some(Instant::now());
        Ok(())
    }

    async fn stop_discovery(&mut self) {
        self.checked = None;
        if std::mem::take(&mut self.discovering) {
            adapter::stop_discovery(&self.bus, &self.adapter).await;
        }
    }

    async fn start_pending(&mut self) {
        // Read before the object can go away.
        self.address_type().await;
        self.stop_discovery().await;
        log!(
            "watcher passive: no discovery, connection to {} kept pending",
            self.device.as_deref().unwrap_or_default()
        );
        self.reset_failures();
        self.via_device_once = false;
        self.attempt().await;
    }

    fn reset_failures(&mut self) {
        self.fast_failures = 0;
        self.retry = self.pacing.retry;
    }

    /// Issues the next attempt, or holds the link if it is up already.
    async fn attempt(&mut self) {
        let Some(device) = self.device.clone() else {
            self.pending = Pending::None;
            return;
        };
        if self.is_linked(&device).await {
            self.hold(true);
            return;
        }
        self.announced = false;
        let address = device_address(&device);
        let path = device.clone();
        let by_address =
            !std::mem::take(&mut self.via_device_once) && self.by_address != ByAddress::Unavailable;
        let context = Context::timeout(self.pacing.attempt);
        let bus = Arc::clone(&self.bus);
        let (via, call): (Via, Boxed<_>) = if let Some(address) = address.filter(|_| by_address) {
            let adapter = self.adapter.clone();
            let kind = self.address_type().await;
            let call = async move {
                let properties = std::collections::HashMap::from([
                    ("Address", Variant::from(address)),
                    ("AddressType", Variant::from(kind)),
                ]);
                bus.call(
                    &context,
                    &adapter,
                    bus::ADAPTER,
                    "ConnectDevice",
                    &(properties,),
                )
                .await
                .map(drop)
            };
            (Via::Adapter, Box::pin(call))
        } else {
            let call = async move {
                bus.call(&context, &device, bus::DEVICE, "Connect", &())
                    .await
                    .map(drop)
            };
            (Via::Device, Box::pin(call))
        };
        self.pending = Pending::Calling {
            via,
            device: path,
            started: self.clock.now(),
            call,
        };
    }

    async fn is_linked(&self, device: &str) -> bool {
        self.bus.connected(&Context::timeout(QUICK), device).await == Ok(true)
    }

    async fn called(&mut self, result: Result<(), Error>) {
        let Pending::Calling { via, started, .. } =
            std::mem::replace(&mut self.pending, Pending::None)
        else {
            return;
        };
        let lasted = self.clock.now().saturating_duration_since(started);
        let by_address = via == Via::Adapter;
        let Err(error) = result else {
            if by_address {
                self.set_by_address(ByAddress::Available);
            }
            log!(
                "watcher pending connect: vehicle connected after {:?} (byAddress={by_address})",
                rounded(lasted)
            );
            self.reset_failures();
            if std::mem::take(&mut self.announced) {
                // Reported already: only held.
                self.pending = Pending::Held(self.clock.timer(self.pacing.hold_refresh));
            } else {
                self.hold(true);
            }
            return;
        };
        if by_address && error.is("org.freedesktop.DBus.Error.UnknownMethod") {
            log!("watcher ConnectDevice unavailable (bluetoothd without -E): pending Device1.Connect");
            self.set_by_address(ByAddress::Unavailable);
            self.attempt().await;
            return;
        }
        if by_address && error.is("org.bluez.Error.AlreadyExists") {
            log!("watcher ConnectDevice: BlueZ still holds the vehicle's object; pending Device1.Connect");
            self.set_by_address(ByAddress::Available);
            self.via_device_once = true;
            self.attempt().await;
            return;
        }
        log!(
            "watcher pending connect ended after {:?} (byAddress={by_address}): {error}",
            rounded(lasted)
        );
        if lasted >= self.pacing.failed_fast {
            // Reissue at once: without a pending attempt nothing would wake
            // the phone when the car comes.
            self.reset_failures();
            self.attempt().await;
            return;
        }
        if error.is_bluetooth_off() || error.is("org.bluez.Error.NotReady") {
            // Bluetooth is off, not the car away: no step towards discovery.
            // The adapter's Powered signal ends the wait; the timer is a
            // fallback should the signal be missed.
            self.pending = Pending::Waiting(self.clock.timer(self.retry));
            self.retry = (self.retry * 2).min(self.pacing.max_retry);
            return;
        }
        self.fast_failures += 1;
        let most = if by_address {
            self.pacing.max_fast_address
        } else {
            self.pacing.max_fast_device
        };
        if self.fast_failures >= most {
            log!("watcher pending connect keeps failing; back to discovery");
            self.passive_failed = true;
            return;
        }
        self.pending = Pending::Waiting(self.clock.timer(self.retry));
        self.retry = (self.retry * 2).min(self.pacing.max_retry);
    }

    async fn due(&mut self) {
        match self.pending {
            Pending::Waiting(_) => self.attempt().await,
            Pending::Held(_) => self.check_held().await,
            Pending::None | Pending::Calling { .. } => {}
        }
    }

    /// Reports the link and keeps it until it is taken (`Pause`) or drops.
    fn hold(&mut self, announce: bool) {
        if announce {
            log!("watcher vehicle connected (pending connect)");
        }
        self.publish(0, true);
        self.pending = Pending::Held(self.clock.timer(self.pacing.hold_refresh));
    }

    async fn check_held(&mut self) {
        let Some(device) = self.device.clone() else {
            return;
        };
        if self.is_linked(&device).await {
            self.hold(false);
        } else {
            log!("watcher vehicle link dropped before presence took it");
            self.reset_failures();
            self.attempt().await;
        }
    }

    /// Ends the pending connection so that another can be made. A link that
    /// just came up is kept.
    async fn abandon_pending(&mut self) {
        let Pending::Calling { via, device, .. } =
            std::mem::replace(&mut self.pending, Pending::None)
        else {
            return;
        };
        if self.is_linked(&device).await {
            return;
        }
        match via {
            // bluetoothd tracks it by address only: it ends when the car
            // connects or the kernel gives up.
            Via::Adapter => {
                log!("watcher pending connect: ConnectDevice attempt left to bluetoothd");
            }
            Via::Device => super::connect::abort(&self.bus, &device).await,
        }
    }

    async fn finish(&mut self) {
        self.paused = true;
        self.abandon_pending().await;
        self.stop_discovery().await;
        let context = Context::timeout(QUICK);
        for rule in [
            bus::changes_of(&self.adapter),
            bus::devices_added(),
            self.device_rule.clone(),
        ] {
            self.bus.remove_match(&context, &rule).await;
        }
    }
}

fn is_advertisement(properties: &Properties) -> bool {
    [
        "ManufacturerData",
        "ServiceData",
        "AdvertisingFlags",
        "TxPower",
    ]
    .iter()
    .any(|name| properties.contains_key(*name))
}

/// `/org/bluez/hciN/dev_AA_BB_CC_DD_EE_FF` -> `AA:BB:CC:DD:EE:FF`.
pub(crate) fn device_address(path: &str) -> Option<String> {
    let (_, address) = path.rsplit_once("/dev_")?;
    (address.len() == 17).then(|| address.replace('_', ":"))
}
