//! Runs the operations that need the radio: watching for the car, connecting
//! and disconnecting. Vehicle operations go to the Go library, over the link
//! this module keeps.
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::adapter;
use super::bus::Bus;
use super::connect;
use super::context::Context;
use super::error::Error;
use super::link::{Link, Protocol};
use super::watcher::{Pacing, Reporter, Resumer, Setup, Watcher};
use crate::clock::Clock;
use crate::ids::BtAddress;
use crate::sync::lock;
use crate::tesla_ble::{self, Domain, Observation, ObservationKind, Operation, Outcome, Status};
use tokio_util::sync::{CancellationToken, DropGuard};

pub(crate) struct Radio {
    protocol: Arc<tesla_ble::Session>,
    beacon: String,
    /// Cancelled when the session stops, or the radio is dropped.
    stop: CancellationToken,
    _stop_on_drop: DropGuard,
    /// The operation in progress: a child of `stop`.
    operation: Mutex<Option<CancellationToken>>,
    /// Held during an operation: they run one at a time.
    state: tokio::sync::Mutex<State>,
    /// Where `BlueZ` is, for tests.
    address: Option<String>,
    pacing: Pacing,
    clock: Clock,
    /// Reaches the current watcher without the state's lock.
    resumer: Resumer,
    /// The latest link's id and whether its task runs, while it is kept:
    /// the model replay reads it without taking the state's lock, which
    /// would refuse the operation that comes meanwhile.
    #[cfg(test)]
    link_shadow: LinkShadow,
}

#[cfg(test)]
type LinkShadow = Arc<Mutex<(u64, Option<Arc<std::sync::atomic::AtomicBool>>)>>;

#[derive(Default)]
struct State {
    // `Radio::close` ends them in this order (the link and the watcher use
    // the bus); dropping alone does not wait for them.
    link: Option<Link>,
    watcher: Option<Watcher>,
    bus: Option<Arc<Bus>>,
    #[cfg(test)]
    link_shadow: LinkShadow,
    links: u64,
    /// This process connected to the car, so it can be waited for with
    /// `Device1.Connect` too.
    connected_before: bool,
    /// The car's address as last saved or reported.
    saved: Option<BtAddress>,
}

fn ok() -> Outcome {
    Outcome {
        status: Status::Ok,
        payload: Vec::new(),
        error: String::new(),
    }
}

impl Radio {
    pub(crate) fn new(
        protocol: Arc<tesla_ble::Session>,
        vin: &str,
        saved: Option<BtAddress>,
    ) -> Self {
        Self::at(protocol, vin, saved, None, Pacing::default(), Clock::Real)
    }

    pub(crate) fn at(
        protocol: Arc<tesla_ble::Session>,
        vin: &str,
        saved: Option<BtAddress>,
        address: Option<String>,
        pacing: Pacing,
        clock: Clock,
    ) -> Self {
        let stop = CancellationToken::new();
        #[cfg(test)]
        let link_shadow = LinkShadow::default();
        Self {
            protocol,
            beacon: adapter::beacon_name(vin),
            _stop_on_drop: stop.clone().drop_guard(),
            stop,
            operation: Mutex::new(None),
            state: tokio::sync::Mutex::new(State {
                saved,
                #[cfg(test)]
                link_shadow: Arc::clone(&link_shadow),
                ..State::default()
            }),
            address,
            pacing,
            clock,
            resumer: Resumer::default(),
            #[cfg(test)]
            link_shadow,
        }
    }

    /// Non-blocking: cancels the operation in progress and refuses new ones.
    /// [`Radio::close`] then waits for the link and the watcher to end.
    pub(crate) fn stop(&self) {
        self.stop.cancel();
    }

    /// Ends the radio and waits until it is cleaned up: the operation in
    /// progress, the link (the car disconnected), the watcher, then the bus.
    /// A radio dropped without it ends the same way, unwaited.
    pub(crate) async fn close(&self) {
        self.stop.cancel();
        let mut state = self.state.lock().await;
        state.end_link().await;
        state.end_watcher().await;
        if let Some(bus) = state.bus.take() {
            bus.close().await;
        }
    }

    pub(crate) fn cancel_operation(&self) {
        if let Some(operation) = &*lock(&self.operation) {
            operation.cancel();
        }
    }

    pub(crate) async fn execute(
        &self,
        operation: Operation,
        timeout: Duration,
    ) -> Result<Outcome, tesla_ble::Error> {
        let Ok(mut state) = self.state.try_lock() else {
            return Err(tesla_ble::Error::Rejected(Status::Busy));
        };
        if self.stop.is_cancelled() {
            return Err(tesla_ble::Error::Rejected(Status::Stopping));
        }
        let token = self.stop.child_token();
        *lock(&self.operation) = Some(token.clone());
        let context = Context::new(&token, timeout);
        // A watcher that failed has reported it: a new one may start.
        if state.watcher.as_ref().is_some_and(Watcher::is_finished) {
            state.end_watcher().await;
        }
        let outcome = match operation {
            Operation::WatchStart => Ok(state
                .watch(self, &context)
                .await
                .map_or_else(|error| error.outcome(), |()| ok())),
            Operation::WatchStop => {
                state.end_watcher().await;
                Ok(ok())
            }
            Operation::Connect(domain) => state.connect(self, &context, domain, None).await,
            Operation::ConnectTarget { domain, target } => {
                state.connect(self, &context, domain, Some(target)).await
            }
            Operation::Disconnect => {
                let outcome = self.forward(&context, Operation::Disconnect, timeout).await;
                state.end_link().await;
                outcome
            }
            other => {
                let outcome = self.forward(&context, other, timeout).await;
                state.reap_link().await;
                outcome
            }
        };
        *lock(&self.operation) = None;
        outcome
    }

    /// Runs an operation in the Go library. Go ignores a cancellation that
    /// comes before it accepted the operation, so it is repeated here.
    pub(super) async fn forward(
        &self,
        context: &Context,
        operation: Operation,
        timeout: Duration,
    ) -> Result<Outcome, tesla_ble::Error> {
        let mut outcome = std::pin::pin!(self.protocol.execute(operation, timeout));
        tokio::select! {
            // Polled first, which submits the operation.
            biased;
            outcome = &mut outcome => return outcome,
            () = context.cancelled() => self.protocol.cancel_operations(),
        }
        // Go ends the operation it was asked to cancel.
        outcome.await
    }
}

/// The radio's link, for the model replay.
#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LinkProbe {
    /// As the model names it: "none", "up" (its task runs) or "ended" (its
    /// task is done, and it was not closed yet).
    pub(crate) link: &'static str,
    /// The Go library asked to close the latest link.
    pub(crate) closed: bool,
}

#[cfg(test)]
impl Radio {
    pub(crate) fn link_probe(&self) -> LinkProbe {
        let (id, up) = &*lock(&self.link_shadow);
        let link = match up {
            None => "none",
            Some(up) if up.load(std::sync::atomic::Ordering::SeqCst) => "up",
            Some(_) => "ended",
        };
        let closed = *id > 0 && self.protocol.link_closed(*id);
        LinkProbe { link, closed }
    }

    /// `None` without a watcher.
    pub(crate) fn watcher_probe(&self) -> Option<super::watcher::Probe> {
        crate::rt::block_on(self.resumer.probe())
    }

    /// Ends the watcher's wait in progress (`Command::Expire`). False without
    /// a watcher.
    pub(crate) fn expire_watcher(&self) -> bool {
        self.resumer.expire()
    }
}

impl State {
    async fn bus(&mut self, radio: &Radio, context: &Context) -> Result<Arc<Bus>, Error> {
        if let Some(bus) = self.bus.as_ref().filter(|bus| !bus.is_closed()) {
            return Ok(Arc::clone(bus));
        }
        let builder = crate::dbus::builder(radio.address.as_deref());
        let bus = Arc::new(context.run(Bus::open(builder)).await??);
        self.bus = Some(Arc::clone(&bus));
        Ok(bus)
    }

    async fn watch(&mut self, radio: &Radio, context: &Context) -> Result<(), Error> {
        if self.watcher.is_some() {
            return Ok(());
        }
        self.reap_link().await;
        let bus = self.bus(radio, context).await?;
        let protocol = Arc::clone(&radio.protocol);
        let report: Reporter = Arc::new(move |observation| protocol.observe(observation));
        let setup = Setup {
            bus,
            beacon: radio.beacon.clone(),
            saved: self.saved,
            paused: self.link.is_some(),
            connected_before: self.connected_before,
            report,
            pacing: radio.pacing,
            clock: radio.clock,
            stop: radio.stop.clone(),
        };
        let watcher = Watcher::start(context, setup).await?;
        radio.resumer.follow(&watcher);
        if self.link.as_ref().is_none_or(Link::is_ending) {
            // It ended before it could tell this watcher.
            radio.resumer.resume();
        }
        self.watcher = Some(watcher);
        Ok(())
    }

    /// Finishes a link that ended by itself.
    async fn reap_link(&mut self) {
        if self.link.as_ref().is_some_and(|link| !link.is_up()) {
            self.end_link().await;
        }
    }

    async fn end_link(&mut self) {
        if let Some(link) = self.link.take() {
            link.close().await;
            #[cfg(test)]
            {
                lock(&self.link_shadow).1 = None;
            }
        }
    }

    async fn end_watcher(&mut self) {
        if let Some(watcher) = self.watcher.take() {
            watcher.stop().await;
        }
    }

    async fn connect(
        &mut self,
        radio: &Radio,
        context: &Context,
        domain: Domain,
        token: Option<u64>,
    ) -> Result<Outcome, tesla_ble::Error> {
        let target = match &self.watcher {
            Some(watcher) => watcher.target(token),
            None => None,
        };
        if token.is_some() && target.is_none() {
            return Ok(Outcome {
                status: Status::Invalid,
                payload: Vec::new(),
                error: "stale discovery target".into(),
            });
        }
        self.reap_link().await;
        let new = self.link.is_none();
        if new {
            if self.watcher.is_some() && target.is_none() {
                let error = Error::Other("no fresh advertisement target".into());
                return Ok(error.outcome());
            }
            // The link the watcher reported is gone: pausing the watcher would
            // only abandon the request it made for the next one, and
            // bluetoothd turns the requests after an abandoned one down until
            // it gives up on it. The watcher reports the link when it is back.
            if let Some(target) = target.as_ref().filter(|target| target.linked) {
                let bus = match self.bus(radio, context).await {
                    Ok(bus) => bus,
                    Err(error) => return Ok(error.outcome()),
                };
                if bus.connected(context, &target.path).await != Ok(true) {
                    super::log!("connect: the reported link is gone; the watcher goes on");
                    return Ok(Error::LinkLost.outcome());
                }
            }
            if let Err(error) = self.open_link(radio, context, target).await {
                return Ok(error.outcome());
            }
        }
        if let Err(error) = context.check() {
            if new {
                // Nothing uses it yet, and the watcher waits for its end.
                self.end_link().await;
            }
            return Ok(error.outcome());
        }
        // Go takes milliseconds, and 0 is invalid.
        let left = context.remaining().max(Duration::from_millis(1));
        let outcome = radio
            .forward(context, Operation::Connect(domain), left)
            .await;
        // A failed handshake on a new link ends it.
        self.reap_link().await;
        outcome
    }

    async fn open_link(
        &mut self,
        radio: &Radio,
        context: &Context,
        target: Option<adapter::Target>,
    ) -> Result<(), Error> {
        let bus = self.bus(radio, context).await?;
        if let Some(watcher) = &self.watcher {
            watcher.pause().await;
        }
        let established = match connect::connect(&bus, context, &radio.beacon, target).await {
            Ok(established) => established,
            Err(error) => {
                radio.resumer.resume();
                return Err(error);
            }
        };
        self.links += 1;
        let id = self.links;
        // Before the first message can arrive.
        radio.protocol.link_open(id);
        let protocol: Arc<dyn Protocol> = Arc::clone(&radio.protocol) as _;
        let requests = radio.protocol.link_events();
        let link = Link::start(
            id,
            Arc::clone(&bus),
            established,
            protocol,
            requests,
            radio.resumer.clone(),
            radio.stop.clone(),
        );
        #[cfg(test)]
        {
            *lock(&self.link_shadow) = (id, Some(link.up_flag()));
        }
        self.link = Some(link);
        self.connected_before = true;
        if let Some(watcher) = &self.watcher {
            watcher.connected();
            if let Some((address, kind)) = watcher.address().await {
                self.report_address(radio, &address, &kind);
            }
        }
        Ok(())
    }

    /// Reports the car's address for the next run, when it is new. A random
    /// one would not identify the car then.
    fn report_address(&mut self, radio: &Radio, address: &str, kind: &str) {
        let Ok(parsed) = address.parse::<BtAddress>() else {
            return;
        };
        if kind != "public" || self.saved == Some(parsed) {
            return;
        }
        self.saved = Some(parsed);
        radio.protocol.observe(Observation {
            kind: ObservationKind::VehicleAddress,
            payload: address.as_bytes().to_vec(),
            ..Observation::default()
        });
        super::log!("vehicle address reported for saving");
    }
}
