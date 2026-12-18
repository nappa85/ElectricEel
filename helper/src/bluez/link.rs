//! Carries messages over a GATT link, and ends it.
//!
//! Each message is framed with its length (2 bytes, big endian) and written
//! in blocks; the car's notifications are put back together the same way.
//! One task per link owns it, so whatever ends the link ends in one place.
use std::collections::VecDeque;
use std::future::Future;
use std::pin::{pin, Pin};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::Poll;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use zbus::Variant;

use super::bus::{as_bool, Bus, Signal, DEVICE, GATT_CHARACTERISTIC};
use super::connect::{self, Established, ATT_HEADER, MIN_MTU};
use super::context::{Context, Token};
use super::error::Error;
use super::log;
use super::watcher::Resumer;
use crate::framing::{frame, Reassembly};
use crate::tesla_ble::{self, LinkEvent, Observation, ObservationKind, SendResult, Status};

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
    /// Closed to end the link.
    close: async_channel::Sender<()>,
    ended: async_channel::Receiver<()>,
    thread: Option<JoinHandle<()>>,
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
        requests: async_channel::Receiver<LinkEvent>,
        watcher: Resumer,
        stop: Token,
    ) -> Result<Self, Error> {
        let up = Arc::new(AtomicBool::new(true));
        let (close, closed) = async_channel::bounded(1);
        let (finished, ended) = async_channel::bounded(1);
        let task = Task {
            id,
            bus,
            block: established.block,
            established,
            protocol: Arc::clone(&protocol),
            up: Arc::clone(&up),
            checking: None,
            writing: None,
            waiting: VecDeque::new(),
            reassembly: Reassembly::default(),
            unseen: 0,
        };
        let thread = thread::Builder::new()
            .name("ble-link".into())
            .spawn(move || {
                futures_lite::future::block_on(task.run(closed, stop, requests));
                watcher.resume();
                drop(finished);
            })
            .map_err(|error| Error::Other(format!("bluez: link thread: {error}")))?;
        Ok(Self {
            id,
            protocol,
            up,
            close,
            ended,
            thread: Some(thread),
        })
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
        !self.up.load(Ordering::SeqCst)
    }

    /// Ends the link and waits until it is cleaned up.
    pub(crate) async fn close(self) {
        self.close.close();
        let _ = self.ended.recv().await;
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.close.close();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

type Checking = Pin<Box<dyn Future<Output = Result<bool, Error>> + Send>>;
type Writing = Pin<Box<dyn Future<Output = (SendResult, usize)> + Send>>;

struct Task {
    id: u64,
    bus: Arc<Bus>,
    established: Established,
    block: usize,
    protocol: Arc<dyn Protocol>,
    up: Arc<AtomicBool>,
    /// The message being written. One at a time: blocks must not mix.
    writing: Option<(u64, Writing)>,
    waiting: VecDeque<(u64, Vec<u8>)>,
    reassembly: Reassembly,
    /// The check in progress. Not awaited in place: an answer can take long,
    /// and the link must still end at once.
    checking: Option<Checking>,
    /// Checks in a row that found the link down.
    unseen: u32,
}

enum Event {
    Close,
    Signal(Option<Signal>),
    Request(Option<LinkEvent>),
    Written(u64, SendResult, usize),
    Check,
    Checked(Result<bool, Error>),
}

impl Task {
    async fn run(
        mut self,
        close: async_channel::Receiver<()>,
        stop: Token,
        requests: async_channel::Receiver<LinkEvent>,
    ) {
        let signals = self.established.subscription.signals.clone();
        let mut check = async_io::Timer::after(CHECK);
        let end = loop {
            let end = match self
                .next(&close, &stop, &signals, &requests, &mut check)
                .await
            {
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
                Event::Check => {
                    check = async_io::Timer::never();
                    self.checking = Some(self.check());
                    None
                }
                Event::Checked(connected) => {
                    check = async_io::Timer::after(CHECK);
                    self.checked(&connected)
                }
            };
            if let Some(end) = end {
                break end;
            }
            self.write_next();
        };
        self.end(end).await;
    }

    async fn next(
        &mut self,
        close: &async_channel::Receiver<()>,
        stop: &Token,
        signals: &async_channel::Receiver<Signal>,
        requests: &async_channel::Receiver<LinkEvent>,
        check: &mut async_io::Timer,
    ) -> Event {
        let mut stop = pin!(stop.cancelled());
        let mut close = pin!(close.recv());
        let mut signal = pin!(signals.recv());
        let mut request = pin!(requests.recv());
        std::future::poll_fn(|cx| {
            if stop.as_mut().poll(cx).is_ready() {
                return Poll::Ready(Event::Close);
            }
            if let Poll::Ready(signal) = signal.as_mut().poll(cx) {
                return Poll::Ready(Event::Signal(signal.ok()));
            }
            if let Some((send, writing)) = &mut self.writing {
                if let Poll::Ready((result, block)) = writing.as_mut().poll(cx) {
                    return Poll::Ready(Event::Written(*send, result, block));
                }
            }
            if let Poll::Ready(request) = request.as_mut().poll(cx) {
                return Poll::Ready(Event::Request(request.ok()));
            }
            // After the requests: one may say that the link is unusable, which
            // has to be reported.
            if close.as_mut().poll(cx).is_ready() {
                return Poll::Ready(Event::Close);
            }
            if let Some(checking) = &mut self.checking {
                if let Poll::Ready(connected) = checking.as_mut().poll(cx) {
                    self.checking = None;
                    return Poll::Ready(Event::Checked(connected));
                }
            }
            Pin::new(&mut *check).poll(cx).map(|_| Event::Check)
        })
        .await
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
        if path == self.established.device && interface == DEVICE {
            return (as_bool(&properties, "Connected") == Some(false)).then_some(End::Dropped);
        }
        if path == self.established.from_vehicle && interface == GATT_CHARACTERISTIC {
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
                self.established.to_vehicle.clone(),
                message,
                self.block,
            );
            self.writing = Some((send, Box::pin(write)));
        }
    }

    fn check(&self) -> Checking {
        let bus = Arc::clone(&self.bus);
        let device = self.established.device.clone();
        Box::pin(async move {
            let context = Context::timeout(Duration::from_millis(400));
            bus.connected(&context, &device).await
        })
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

    async fn end(self, end: End) {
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
        let Established {
            device,
            from_vehicle,
            ..
        } = &self.established;
        if end != End::Dropped {
            // Its own time limit: the disconnect must follow in any case.
            let context = Context::timeout(Duration::from_secs(2));
            let _ = self
                .bus
                .call(
                    &context,
                    from_vehicle,
                    GATT_CHARACTERISTIC,
                    "StopNotify",
                    &(),
                )
                .await;
            connect::abort(&self.bus, device).await;
        }
        connect::remove_rules(&self.bus, &connect::link_rules(device, from_vehicle)).await;
    }
}
