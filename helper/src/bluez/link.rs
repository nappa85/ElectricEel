//! Carries messages over a GATT link, and ends it.
//!
//! Each message is framed with its length (2 bytes, big endian) and written
//! in blocks; the car's notifications are put back together the same way.
//! One task per link owns it, so whatever ends the link ends in one place.
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use zbus::Variant;

use super::bus::{as_bool, Bus, Signal, Signals, DEVICE, GATT_CHARACTERISTIC};
use super::connect::{self, Established, ATT_HEADER, MIN_MTU};
use super::context::Context;
use super::error::Error;
use super::log;
use super::watcher::Resumer;
use crate::framing::{frame, Reassembly};
use crate::rt;
use crate::tesla_ble::{
    self, LinkEvent, LinkEvents, Observation, ObservationKind, SendResult, Status,
};
use tokio_util::sync::{CancellationToken, DropGuard};

/// The write block every car accepts.
const MIN_BLOCK: usize = MIN_MTU - ATT_HEADER;
/// Longer than any reply takes: the Bluetooth stack gives up after 30 s.
const WRITE_TIMEOUT: Duration = Duration::from_secs(35);
/// How often the link is checked, in case its end was not signalled.
const CHECK: Duration = Duration::from_secs(2);

/// Writes one message in blocks; returns the result and the block size to
/// use from now on. Only a rejected block length proves a block was not
/// transmitted: after any other failure the car may have the message, and the
/// stream may hold part of one, so it is not retried.
async fn write(
    bus: Arc<Bus>,
    characteristic: String,
    message: Vec<u8>,
    mut block: usize,
) -> (SendResult, usize) {
    let Some(framed) = frame(&message) else {
        return (SendResult::NotSent("message too long".into()), block);
    };
    let context = Context::timeout(WRITE_TIMEOUT);
    let mut rest = framed.as_slice();
    while !rest.is_empty() {
        let (next, after) = rest.split_at(block.min(rest.len()));
        let options = std::collections::HashMap::from([("type", Variant::from("request"))]);
        let written = bus
            .call(
                &context,
                &characteristic,
                GATT_CHARACTERISTIC,
                "WriteValue",
                &(next, options),
            )
            .await;
        match written {
            Ok(_) => rest = after,
            Err(error) if block > MIN_BLOCK && is_length_error(&error) => block = MIN_BLOCK,
            Err(error) => return (SendResult::Uncertain(error.to_string()), block),
        }
    }
    (SendResult::Sent, block)
}

fn is_length_error(error: &Error) -> bool {
    error.is("org.bluez.Error.InvalidValueLength")
        || error.to_string().contains("attribute value too large")
}

/// The protocol side of a link: the Go library, or a test.
pub(crate) trait Protocol: Send + Sync {
    fn received(&self, link: u64, message: &[u8]);
    fn sent(&self, link: u64, send: u64, result: &SendResult);
    fn down(&self, link: u64);
    /// Whether the library asked to end the link, also if the request was not
    /// handled yet.
    fn closed(&self, link: u64) -> bool;
    fn report(&self, observation: Observation);
}

impl Protocol for tesla_ble::Session {
    fn received(&self, link: u64, message: &[u8]) {
        self.link_received(link, message);
    }
    fn sent(&self, link: u64, send: u64, result: &SendResult) {
        self.link_sent(link, send, result);
    }
    fn down(&self, link: u64) {
        self.link_down(link);
    }
    fn closed(&self, link: u64) -> bool {
        self.link_closed(link)
    }
    fn report(&self, observation: Observation) {
        self.observe(observation);
    }
}

pub(crate) struct Link {
    id: u64,
    protocol: Arc<dyn Protocol>,
    up: Arc<AtomicBool>,
    /// Dropping it (with the link, or in [`Link::close`]) ends the link.
    close: DropGuard,
    task: tokio::task::JoinHandle<()>,
}

/// Why a link ended.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum End {
    /// We or the Go library are done with it.
    Released,
    /// The car or the radio ended it: there is nothing to disconnect.
    Dropped,
    /// Its stream can no longer be trusted.
    Unusable,
}

impl Link {
    pub(crate) fn start(
        id: u64,
        bus: Arc<Bus>,
        established: Established,
        protocol: Arc<dyn Protocol>,
        requests: LinkEvents,
        watcher: Resumer,
        stop: CancellationToken,
    ) -> Self {
        let up = Arc::new(AtomicBool::new(true));
        let close = CancellationToken::new();
        let Established {
            device,
            to_vehicle,
            from_vehicle,
            signals,
            block,
        } = established;
        let guard = Ended {
            id,
            up: Arc::clone(&up),
            protocol: Arc::clone(&protocol),
            bus: Arc::clone(&bus),
            device: device.clone(),
            from_vehicle: from_vehicle.clone(),
            watcher,
        };
        let checking = next_check(&bus, &device);
        let task = Task {
            id,
            bus,
            device,
            to_vehicle,
            from_vehicle,
            block,
            protocol: Arc::clone(&protocol),
            up: Arc::clone(&up),
            checking,
            writing: None,
            waiting: VecDeque::new(),
            reassembly: Reassembly::default(),
            unseen: 0,
        };
        let closed = close.clone();
        let task = rt::spawn(async move {
            let end = task.run(closed, stop, signals, requests).await;
            guard.end(end).await;
            guard.watcher.resume();
        });
        Self {
            id,
            protocol,
            up,
            close: close.drop_guard(),
            task,
        }
    }

    /// Whether a new operation can use the link.
    pub(crate) fn is_up(&self) -> bool {
        !self.is_ending() && !self.protocol.closed(self.id)
    }

    /// Set while the link's task runs.
    #[cfg(test)]
    pub(crate) fn up_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.up)
    }

    /// Whether the link's task is done with it, apart from cleaning up.
    pub(crate) fn is_ending(&self) -> bool {
        !self.up.load(Ordering::SeqCst) || self.task.is_finished()
    }

    /// Ends the link and waits until it is cleaned up.
    pub(crate) async fn close(self) {
        let Self { close, task, .. } = self;
        drop(close);
        let _ = task.await;
    }
}

/// What ends the link once its task is over, however it ended: the one
/// place a link ends. The watcher may then look for the car again.
struct Ended {
    id: u64,
    up: Arc<AtomicBool>,
    protocol: Arc<dyn Protocol>,
    bus: Arc<Bus>,
    device: String,
    from_vehicle: String,
    watcher: Resumer,
}

impl Ended {
    /// Ends the link, waited for: a disconnect still pending could drop the
    /// next link to the car. Tells the Go library, then disconnects the car
    /// unless it is gone already, and removes the link's match rules.
    async fn end(&self, end: End) {
        // Cleared first, as when the task ends it itself. `close` returns
        // only after it.
        self.up.store(false, Ordering::SeqCst);
        // Unanswered sends end with the link: the Go library treats the one
        // in flight as possibly received.
        self.protocol.down(self.id);
        if end != End::Released {
            self.protocol.report(Observation {
                kind: ObservationKind::Disconnected,
                status: Status::NotConnected,
                error: "GATT link dropped".into(),
                ..Observation::default()
            });
        }
        let (bus, device, from_vehicle) = (&self.bus, &self.device, &self.from_vehicle);
        if end != End::Dropped {
            // Its own time limit: the disconnect must follow in any case.
            let context = Context::timeout(Duration::from_secs(2));
            let _ = bus
                .call(
                    &context,
                    from_vehicle,
                    GATT_CHARACTERISTIC,
                    "StopNotify",
                    &(),
                )
                .await;
            connect::abort(bus, device).await;
        }
        connect::remove_rules(bus, &connect::link_rules(device, from_vehicle)).await;
    }
}

type Checking = Pin<Box<dyn Future<Output = Result<bool, Error>> + Send>>;

/// The link's next check, `CHECK` from now: whether `BlueZ` still has the
/// car connected.
fn next_check(bus: &Arc<Bus>, device: &str) -> Checking {
    let connected = bus.connected_within(device, Duration::from_millis(400));
    Box::pin(async move {
        tokio::time::sleep(CHECK).await;
        connected.await
    })
}
type Writing = Pin<Box<dyn Future<Output = (SendResult, usize)> + Send>>;

struct Task {
    id: u64,
    bus: Arc<Bus>,
    device: String,
    /// The characteristic we write to, and the one the car notifies on.
    to_vehicle: String,
    from_vehicle: String,
    block: usize,
    protocol: Arc<dyn Protocol>,
    up: Arc<AtomicBool>,
    /// The message being written. One at a time: blocks must not mix.
    writing: Option<(u64, Writing)>,
    waiting: VecDeque<(u64, Vec<u8>)>,
    reassembly: Reassembly,
    /// The next check: a wait, then a question to `BlueZ`. Not awaited in
    /// place: an answer can take long, and the link must still end at once.
    checking: Checking,
    /// Checks in a row that found the link down.
    unseen: u32,
}

enum Event {
    Close,
    Signal(Option<Signal>),
    Request(Option<LinkEvent>),
    Written(u64, SendResult, usize),
    Checked(Result<bool, Error>),
}

impl Task {
    async fn run(
        mut self,
        close: CancellationToken,
        stop: CancellationToken,
        mut signals: Signals,
        requests: LinkEvents,
    ) -> End {
        // The previous link has let go of them by now: it ended first.
        let mut requests = requests.lock_owned().await;
        let end = loop {
            let end = match self.next(&close, &stop, &mut signals, &mut requests).await {
                Event::Close | Event::Request(None) => Some(End::Released),
                Event::Signal(None) => Some(End::Dropped),
                Event::Signal(Some(signal)) => self.signal(signal),
                Event::Request(Some(request)) => self.request(request),
                Event::Written(send, result, block) => {
                    self.writing = None;
                    self.block = block;
                    self.protocol.sent(self.id, send, &result);
                    matches!(result, SendResult::Uncertain(_)).then_some(End::Unusable)
                }
                Event::Checked(connected) => {
                    self.checking = next_check(&self.bus, &self.device);
                    self.checked(&connected)
                }
            };
            if let Some(end) = end {
                break end;
            }
            self.write_next();
        };
        // Ended from here on; [`Ended::end`] cleans up.
        self.up.store(false, Ordering::SeqCst);
        end
    }

    async fn next(
        &mut self,
        close: &CancellationToken,
        stop: &CancellationToken,
        signals: &mut Signals,
        requests: &mut tokio::sync::mpsc::UnboundedReceiver<LinkEvent>,
    ) -> Event {
        let written = self.writing.as_mut().map(|(send, writing)| {
            let send = *send;
            async move {
                let (result, block) = writing.await;
                Event::Written(send, result, block)
            }
        });
        tokio::select! {
            biased;
            () = stop.cancelled() => Event::Close,
            signal = signals.recv() => Event::Signal(signal),
            event = rt::if_some(written) => event,
            request = requests.recv() => Event::Request(request),
            // After the requests: one may say that the link is unusable,
            // which has to be reported.
            () = close.cancelled() => Event::Close,
            connected = self.checking.as_mut() => Event::Checked(connected),
        }
    }

    fn signal(&mut self, signal: Signal) -> Option<End> {
        let Signal::Changed {
            path,
            interface,
            mut properties,
        } = signal
        else {
            return None;
        };
        if path == self.device && interface == DEVICE {
            return (as_bool(&properties, "Connected") == Some(false)).then_some(End::Dropped);
        }
        if path == self.from_vehicle && interface == GATT_CHARACTERISTIC {
            let value = properties.remove("Value")?;
            let block = Vec::<u8>::try_from(value).ok()?;
            for message in self.reassembly.push(&block, Instant::now()) {
                self.protocol.received(self.id, &message);
            }
        }
        None
    }

    fn request(&mut self, request: LinkEvent) -> Option<End> {
        match request {
            // Left over from an earlier link.
            LinkEvent::Send { link, .. } | LinkEvent::Close { link, .. } if link != self.id => None,
            LinkEvent::Send { send, message, .. } => {
                self.waiting.push_back((send, message));
                None
            }
            LinkEvent::Close { unusable, .. } => Some(if unusable {
                End::Unusable
            } else {
                End::Released
            }),
        }
    }

    fn write_next(&mut self) {
        if self.writing.is_some() {
            return;
        }
        if let Some((send, message)) = self.waiting.pop_front() {
            let write = write(
                Arc::clone(&self.bus),
                self.to_vehicle.clone(),
                message,
                self.block,
            );
            self.writing = Some((send, Box::pin(write)));
        }
    }

    fn checked(&mut self, connected: &Result<bool, Error>) -> Option<End> {
        match connected {
            Ok(true) => self.unseen = 0,
            Ok(false) => self.unseen += 1,
            Err(_) => {}
        }
        (self.unseen >= 2).then(|| {
            log!("link: BlueZ reports disconnected");
            End::Dropped
        })
    }
}
