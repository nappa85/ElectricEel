//! Runs the operations that need the radio: watching for the car, connecting
//! and disconnecting. Vehicle operations go to the Go library, over the link
//! this module keeps.
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::adapter;
use super::bus::Bus;
use super::connect;
use super::context::{Canceller, Context, Token};
use super::error::Error;
use super::link::{Link, Protocol};
use super::watcher::{Pacing, Reporter, Resumer, Setup, Watcher};
use crate::ids::BtAddress;
use crate::sync::lock;
use crate::tesla_ble::{self, Domain, Observation, ObservationKind, Operation, Outcome, Status};

pub(crate) struct Radio {
    protocol: Arc<tesla_ble::Session>,
    beacon: String,
    /// Cancelled when the session stops.
    stop: Canceller,
    stopped: Token,
    /// Cancels the operation in progress.
    operation: Mutex<Option<Canceller>>,
    /// Held during an operation: they run one at a time.
    state: async_lock::Mutex<State>,
    /// Where `BlueZ` is, for tests.
    address: Option<String>,
    pacing: Pacing,
}

#[derive(Default)]
struct State {
    // Dropped in this order: the link and the watcher use the bus.
    link: Option<Link>,
    watcher: Option<Watcher>,
    resumer: Resumer,
    bus: Option<Arc<Bus>>,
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
        Self::at(protocol, vin, saved, None, Pacing::default())
    }

    pub(crate) fn at(
        protocol: Arc<tesla_ble::Session>,
        vin: &str,
        saved: Option<BtAddress>,
        address: Option<String>,
        pacing: Pacing,
    ) -> Self {
        let (stop, stopped) = Canceller::new();
        Self {
            protocol,
            beacon: adapter::beacon_name(vin),
            stop,
            stopped,
            operation: Mutex::new(None),
            state: async_lock::Mutex::new(State {
                saved,
                ..State::default()
            }),
            address,
            pacing,
        }
    }

    /// Non-blocking: cancels the operation in progress and refuses new ones.
    /// Dropping the radio waits for the link and the watcher to end.
    pub(crate) fn stop(&self) {
        self.stop.cancel();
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
        let Some(mut state) = self.state.try_lock() else {
            return Err(tesla_ble::Error::Rejected(Status::Busy));
        };
        if self.stopped.is_cancelled() {
            return Err(tesla_ble::Error::Rejected(Status::Stopping));
        }
        let (canceller, token) = Canceller::new();
        *lock(&self.operation) = Some(canceller);
        let context = Context::new(&[&self.stopped, &token], timeout);
        // A watcher that failed has reported it: a new one may start.
        if state.watcher.as_ref().is_some_and(Watcher::is_finished) {
            state.watcher = None;
        }
        let outcome = match operation {
            Operation::WatchStart => Ok(state
                .watch(self, &context)
                .await
                .map_or_else(|error| error.outcome(), |()| ok())),
            Operation::WatchStop => {
                state.watcher = None;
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
        // Polled first, which submits the operation.
        let outcome = self.protocol.execute(operation, timeout);
        let cancel = async {
            context.cancelled().await;
            self.protocol.cancel_operations();
            std::future::pending().await
        };
        futures_lite::future::or(outcome, cancel).await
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
            stop: radio.stopped.clone(),
        };
        let watcher = Watcher::start(context, setup).await?;
        self.resumer.follow(&watcher);
        if self.link.as_ref().is_none_or(Link::is_ending) {
            // It ended before it could tell this watcher.
            self.resumer.resume();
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
                self.resumer.resume();
                return Err(error);
            }
        };
        self.links += 1;
        let id = self.links;
        // Before the first message can arrive.
        radio.protocol.link_open(id);
        let protocol: Arc<dyn Protocol> = Arc::clone(&radio.protocol) as _;
        let requests = radio.protocol.link_events();
        let device = established.device.clone();
        let rules = connect::link_rules(&device, &established.from_vehicle);
        let link = Link::start(
            id,
            Arc::clone(&bus),
            established,
            protocol,
            requests,
            self.resumer.clone(),
            radio.stopped.clone(),
        );
        match link {
            Ok(link) => self.link = Some(link),
            Err(error) => {
                radio.protocol.link_down(id);
                connect::abort(&bus, &device).await;
                connect::remove_rules(&bus, &rules).await;
                self.resumer.resume();
                return Err(error);
            }
        }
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
