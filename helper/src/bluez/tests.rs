use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rt::block_on;

use super::adapter::{self, Target};
use super::bus::Bus;
use super::connect;
use super::context::Context;
use super::error::Error;
use super::fake::{Answer, FakeBluez, ADDRESS, CAR, VIN};
use super::link::{Link, Protocol};
use super::radio::Radio;
use super::watcher::{device_address, Pacing, Resumer, Setup, Watcher};
use crate::clock::Clock;
use crate::framing::{frame, Reassembly};
use crate::rt;
use crate::tesla_ble::{
    self, fake as scripted, Domain, LinkEvent, Observation, ObservationKind, Operation, Outcome,
    SendResult, Status,
};
use tokio_util::sync::{CancellationToken, DropGuard};

fn soon() -> Context {
    Context::timeout(Duration::from_secs(5))
}

fn beacon() -> String {
    adapter::beacon_name(VIN)
}

use crate::core::testing::eventually;

fn heard(linked: bool) -> Target {
    Target {
        path: CAR.into(),
        linked,
    }
}

// --- context ---------------------------------------------------------------

#[test]
fn a_context_ends_by_its_token_its_sessions_or_its_deadline() {
    let session = CancellationToken::new();
    let operation = session.child_token();
    let context = Context::new(&operation, Duration::from_secs(60));
    assert_eq!(context.check(), Ok(()));
    let never = std::future::pending::<()>;
    let short = context.within(Duration::from_millis(5));
    assert_eq!(block_on(short.run(never())), Err(Error::TimedOut));
    assert!(short.remaining().is_zero());
    thread::scope(|scope| {
        let waiting = scope.spawn(|| block_on(context.run(never())));
        thread::sleep(Duration::from_millis(10));
        operation.cancel();
        assert_eq!(waiting.join().unwrap(), Err(Error::Cancelled));
    });
    let context = Context::new(&session.child_token(), Duration::from_secs(60));
    session.cancel();
    assert_eq!(block_on(context.run(never())), Err(Error::Cancelled));
}

// --- adapter and scan ------------------------------------------------------

#[test]
fn beacon_names_match_teslas() {
    // From pkg/connector/ble.VehicleLocalName.
    assert_eq!(
        adapter::beacon_name("5YJ3E1EA0PF000000"),
        "S42dd5d2b49b3fecbC"
    );
    assert_eq!(
        adapter::beacon_name("5YJS0000000000000"),
        "S1a87a5a75f3df858C"
    );
}

#[test]
fn the_powered_adapter_is_used() {
    let fake = FakeBluez::start();
    let bus = fake.bus();
    fake.state().spare_adapter = true;
    assert_eq!(
        block_on(adapter::find(&bus, &soon())).unwrap(),
        "/org/bluez/hci1"
    );
    fake.state().spare_adapter = false;
    fake.state().adapter_present = false;
    let error = block_on(adapter::find(&bus, &soon())).unwrap_err();
    assert_eq!(error, Error::NoAdapter);
}

#[test]
fn a_radio_that_is_off_is_turned_on_or_reported() {
    let fake = FakeBluez::start();
    let bus = fake.bus();
    fake.state().powered = false;
    block_on(adapter::ensure_powered(&bus, &soon(), "/org/bluez/hci1")).unwrap();
    assert!(fake.state().powered);

    fake.state().powered = false;
    fake.state().power_error = Some("org.freedesktop.DBus.Error.AccessDenied");
    let started = Instant::now();
    let error = block_on(connect::connect(&bus, &soon(), &beacon(), None))
        .err()
        .unwrap();
    assert_eq!(error.status(), Status::BluetoothOff);
    assert!(error.to_string().contains("AccessDenied"), "{error}");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "retried a radio that is off"
    );
}

#[test]
fn a_scan_waits_for_a_live_beacon_and_stops_discovery() {
    let fake = FakeBluez::start();
    let bus = fake.bus();
    fake.state().rssi = None; // a cached object of a car that left
    thread::scope(|scope| {
        let scan = scope.spawn(|| block_on(adapter::scan(&bus, &soon(), &beacon())));
        fake.wait("discovery", |state| state.discovering);
        thread::sleep(Duration::from_millis(250));
        assert!(!scan.is_finished(), "a cached device was taken for the car");
        fake.state().rssi = Some(-70);
        assert_eq!(scan.join().unwrap(), Ok(heard(false)));
    });
    assert!(!fake.state().discovering);

    // The deadline releases discovery too.
    fake.state().car_known = false;
    let short = Context::timeout(Duration::from_millis(150));
    let error = block_on(adapter::scan(&bus, &short, &beacon())).unwrap_err();
    assert_eq!(error.status(), Status::TimedOut);
    assert!(!fake.state().discovering);
}

// --- connect ---------------------------------------------------------------

#[test]
fn connects_to_a_heard_car() {
    let fake = FakeBluez::start();
    let bus = fake.bus();
    let link = block_on(connect::connect(
        &bus,
        &soon(),
        &beacon(),
        Some(heard(false)),
    ))
    .unwrap();
    assert_eq!(link.block, 100, "the negotiated MTU less the header");
    assert!(fake.state().notifying);
    assert_eq!(fake.calls("StartDiscovery"), 0, "scanned for a known car");
    assert_eq!(fake.calls("Connect"), 1);
}

#[test]
fn scans_when_the_car_was_not_heard() {
    let fake = FakeBluez::start();
    let bus = fake.bus();
    block_on(connect::connect(&bus, &soon(), &beacon(), None)).unwrap();
    let calls = fake.state().calls.clone();
    let at = |name: &str| calls.iter().position(|call| call == name).unwrap();
    // Connecting while the scanner runs is cancelled by the adapter.
    assert!(at("StopDiscovery") < at("Connect"), "{calls:?}");
}

#[test]
fn a_failed_connect_is_cleaned_up_and_retried() {
    let fake = FakeBluez::start();
    let bus = fake.bus();
    fake.state().connect = Answer::Error("org.bluez.Error.Failed");
    thread::scope(|scope| {
        let connecting = scope.spawn(|| {
            block_on(connect::connect(
                &bus,
                &soon(),
                &beacon(),
                Some(heard(false)),
            ))
        });
        fake.wait_calls("Disconnect", 1);
        fake.state().connect = Answer::Connected;
        connecting.join().unwrap().unwrap();
    });
    assert_eq!(fake.calls("Connect"), 2);
}

#[test]
fn the_deadline_keeps_the_last_error_for_the_log() {
    let fake = FakeBluez::start();
    let bus = fake.bus();
    fake.state().connect = Answer::Error("org.bluez.Error.Failed");
    let context = Context::timeout(Duration::from_millis(400));
    let error = block_on(connect::connect(
        &bus,
        &context,
        &beacon(),
        Some(heard(false)),
    ))
    .err()
    .unwrap();
    assert_eq!(error.status(), Status::TimedOut);
    assert!(
        error.to_string().contains("org.bluez.Error.Failed"),
        "{error}"
    );
}

#[test]
fn cancelling_a_connect_aborts_it_in_bluez() {
    let fake = FakeBluez::start();
    let bus = fake.bus();
    fake.state().connect = Answer::Waits;
    let canceller = CancellationToken::new();
    let context = Context::new(&canceller, Duration::from_secs(20));
    thread::scope(|scope| {
        let connecting = scope.spawn(|| {
            block_on(connect::connect(
                &bus,
                &context,
                &beacon(),
                Some(heard(false)),
            ))
        });
        fake.wait_calls("Connect", 1);
        canceller.cancel();
        let error = connecting.join().unwrap().err().unwrap();
        assert_eq!(error.status(), Status::Cancelled);
    });
    assert_eq!(fake.calls("Disconnect"), 1);
}

/// Stopped while it checks the link the watcher handed over, the connection
/// still ends it: nobody else holds it any more.
#[test]
fn a_link_being_adopted_is_ended_when_the_connect_is_cancelled() {
    let fake = FakeBluez::start();
    let bus = fake.bus();
    fake.state().connected = true;
    fake.state().silent = vec!["Connected"];
    let canceller = CancellationToken::new();
    let context = Context::new(&canceller, Duration::from_secs(20));
    thread::scope(|scope| {
        let connecting = scope.spawn(|| {
            block_on(connect::connect(
                &bus,
                &context,
                &beacon(),
                Some(heard(true)),
            ))
        });
        eventually("the check", || fake.state().unanswered == 1);
        canceller.cancel();
        let error = connecting.join().unwrap().err().unwrap();
        assert_eq!(error.status(), Status::Cancelled);
    });
    assert_eq!(fake.calls("Disconnect"), 1);
}

/// `Device1.Connect` on a link that is up fails with `InProgress` while the
/// watcher's is in flight (field log, 0.4.0-2).
#[test]
fn adopts_the_watchers_link() {
    let fake = FakeBluez::start();
    let bus = fake.bus();
    fake.state().connected = true;
    block_on(connect::connect(
        &bus,
        &soon(),
        &beacon(),
        Some(heard(true)),
    ))
    .unwrap();
    assert_eq!(fake.calls("Connect"), 0);
    assert_eq!(fake.calls("Disconnect"), 0);
}

/// A `Device1.Connect` for a link that is gone competes with the
/// `ConnectDevice` bluetoothd may still run (field log, 0.4.0-5).
#[test]
fn leaves_a_gone_link_to_the_watcher() {
    let fake = FakeBluez::start();
    let bus = fake.bus();
    let error = block_on(connect::connect(
        &bus,
        &soon(),
        &beacon(),
        Some(heard(true)),
    ))
    .err()
    .unwrap();
    assert_eq!(error, Error::LinkLost);
    assert_eq!(error.status(), Status::NotConnected);
    assert_eq!(fake.calls("Connect"), 0);
}

/// Waiting out the deadline on a dead link left the phone idle for 90 s with
/// the driver at the car (field log, 0.4.0-3).
#[test]
fn a_link_that_drops_while_resolving_fails_at_once() {
    let fake = FakeBluez::start();
    let bus = fake.bus();
    fake.state().connected = true;
    fake.state().resolved = false;
    fake.state().drop_after_reads = Some(3);
    let started = Instant::now();
    let error = block_on(connect::connect(
        &bus,
        &soon(),
        &beacon(),
        Some(heard(true)),
    ))
    .err()
    .unwrap();
    assert_eq!(error, Error::LinkLost);
    assert!(started.elapsed() < Duration::from_secs(2));
}

#[test]
fn another_clients_discovery_is_not_waited_for_forever() {
    let fake = FakeBluez::start();
    let bus = fake.bus();
    fake.state().foreign_discovery = true;
    let started = Instant::now();
    block_on(connect::connect(
        &bus,
        &soon(),
        &beacon(),
        Some(heard(false)),
    ))
    .unwrap();
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[test]
fn an_old_link_is_ended_before_a_new_one() {
    let fake = FakeBluez::start();
    let bus = fake.bus();
    fake.state().connected = true;
    block_on(connect::connect(
        &bus,
        &soon(),
        &beacon(),
        Some(heard(false)),
    ))
    .unwrap();
    let calls = fake.state().calls.clone();
    assert_eq!(calls[..2], ["Disconnect", "Connect"], "{calls:?}");
}

// --- link ------------------------------------------------------------------

#[derive(Default)]
struct Recorder {
    received: Mutex<Vec<Vec<u8>>>,
    sent: Mutex<Vec<(u64, SendResult)>>,
    down: Mutex<Vec<u64>>,
    reports: Mutex<Vec<Observation>>,
}

impl Protocol for Recorder {
    fn received(&self, _: u64, message: &[u8]) {
        self.received.lock().unwrap().push(message.to_vec());
    }
    fn sent(&self, _: u64, send: u64, result: &SendResult) {
        self.sent.lock().unwrap().push((send, result.clone()));
    }
    fn down(&self, link: u64) {
        self.down.lock().unwrap().push(link);
    }
    fn closed(&self, _: u64) -> bool {
        false
    }
    fn report(&self, observation: Observation) {
        self.reports.lock().unwrap().push(observation);
    }
}

struct Linked {
    link: Link,
    recorder: Arc<Recorder>,
    requests: tokio::sync::mpsc::UnboundedSender<LinkEvent>,
    _stop: DropGuard,
}

impl Linked {
    fn new(fake: &FakeBluez, bus: &Arc<Bus>) -> Self {
        let established = block_on(connect::connect(
            bus,
            &soon(),
            &beacon(),
            Some(heard(false)),
        ))
        .unwrap();
        fake.state().calls.clear();
        let recorder = Arc::new(Recorder::default());
        let (requests, receiver) = tokio::sync::mpsc::unbounded_channel();
        let stop = CancellationToken::new();
        let stopped = stop.clone();
        let link = Link::start(
            5,
            Arc::clone(bus),
            established,
            Arc::clone(&recorder) as _,
            Arc::new(tokio::sync::Mutex::new(receiver)),
            Resumer::default(),
            stopped,
        );
        Self {
            link,
            recorder,
            requests,
            _stop: stop.drop_guard(),
        }
    }

    fn send(&self, send: u64, message: &[u8]) -> SendResult {
        self.requests
            .send(LinkEvent::Send {
                link: 5,
                send,
                message: message.to_vec(),
            })
            .unwrap();
        let answered = || {
            self.recorder
                .sent
                .lock()
                .unwrap()
                .iter()
                .find(|(id, _)| *id == send)
                .map(|(_, result)| result.clone())
        };
        eventually("answer", || answered().is_some());
        answered().unwrap()
    }

    fn ended(&self) {
        eventually("end", || !self.link.is_up());
    }
}

#[test]
fn carries_messages_both_ways() {
    let fake = FakeBluez::start();
    let bus = fake.bus();
    let linked = Linked::new(&fake, &bus);
    let message: Vec<u8> = (0..230).collect();
    assert_eq!(linked.send(1, &message), SendResult::Sent);
    {
        let state = fake.state();
        let sizes: Vec<usize> = state.writes.iter().map(Vec::len).collect();
        assert_eq!(sizes, [100, 100, 32]);
        assert_eq!(state.writes.concat(), frame(&message).unwrap());
    }
    fake.notifies(&[0, 3, 1]);
    fake.notifies(&[2, 3]);
    eventually("message", || {
        *linked.recorder.received.lock().unwrap() == [[1, 2, 3]]
    });

    block_on(linked.link.close());
    assert_eq!(*linked.recorder.down.lock().unwrap(), [5]);
    assert!(
        linked.recorder.reports.lock().unwrap().is_empty(),
        "a link we closed was reported as lost"
    );
    assert!(!fake.state().connected && !fake.state().notifying);
}

#[test]
fn smaller_blocks_are_used_when_the_car_refuses_long_ones() {
    let fake = FakeBluez::start();
    let bus = fake.bus();
    let linked = Linked::new(&fake, &bus);
    fake.state().longest_write = 20;
    assert_eq!(linked.send(1, &[7; 50]), SendResult::Sent);
    assert_eq!(fake.state().writes.concat(), frame(&[7; 50]).unwrap());
    let refused = fake.calls("WriteValue") - fake.state().writes.len();
    assert_eq!(linked.send(2, &[8; 50]), SendResult::Sent);
    assert_eq!(
        fake.calls("WriteValue") - fake.state().writes.len(),
        refused,
        "the smaller block was forgotten"
    );
}

/// Any failure but a refused length may have reached the car: the message is
/// not repeated, and nothing follows it on the broken stream.
#[test]
fn a_failed_write_is_uncertain_and_ends_the_link() {
    let fake = FakeBluez::start();
    let bus = fake.bus();
    let linked = Linked::new(&fake, &bus);
    fake.state().write_error = Some("org.bluez.Error.Failed");
    assert!(matches!(
        linked.send(1, &[1; 300]),
        SendResult::Uncertain(_)
    ));
    linked.ended();
    assert_eq!(fake.calls("WriteValue"), 1);
    fake.wait_calls("Disconnect", 1);
    eventually("report", || {
        !linked.recorder.reports.lock().unwrap().is_empty()
    });
    let reports = linked.recorder.reports.lock().unwrap();
    assert_eq!(reports[0].kind, ObservationKind::Disconnected);
}

#[test]
fn a_dropped_link_is_reported_and_not_disconnected() {
    let fake = FakeBluez::start();
    let bus = fake.bus();
    let linked = Linked::new(&fake, &bus);
    fake.car_leaves();
    linked.ended();
    let Linked { link, recorder, .. } = linked;
    block_on(link.close());
    let reports = recorder.reports.lock().unwrap();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].status, Status::NotConnected);
    assert_eq!(*recorder.down.lock().unwrap(), [5]);
    assert_eq!(fake.calls("Disconnect"), 0, "nothing to disconnect");
}

#[test]
fn a_new_link_does_not_see_the_old_ones_end() {
    let fake = FakeBluez::start();
    let bus = fake.bus();
    let linked = Linked::new(&fake, &bus);
    fake.car_leaves();
    linked.ended();
    drop(linked);
    let linked = Linked::new(&fake, &bus);
    thread::sleep(Duration::from_millis(50));
    assert!(linked.link.is_up());
    // Requests for the old link are not for this one.
    linked
        .requests
        .send(LinkEvent::Close {
            link: 4,
            unusable: true,
        })
        .unwrap();
    assert_eq!(linked.send(1, &[1]), SendResult::Sent);
    linked
        .requests
        .send(LinkEvent::Close {
            link: 5,
            unusable: false,
        })
        .unwrap();
    linked.ended();
    fake.wait_calls("Disconnect", 1);
    assert!(linked.recorder.reports.lock().unwrap().is_empty());
}

#[test]
fn a_link_whose_end_was_not_signalled_is_noticed() {
    let fake = FakeBluez::start();
    let bus = fake.bus();
    let linked = Linked::new(&fake, &bus);
    fake.state().connected = false;
    linked.ended();
}

/// One call `BlueZ` does not answer must not keep the car connected.
#[test]
fn a_link_is_disconnected_even_if_stop_notify_hangs() {
    let fake = FakeBluez::start();
    let bus = fake.bus();
    let linked = Linked::new(&fake, &bus);
    fake.state().silent = vec!["StopNotify"];
    block_on(linked.link.close());
    assert!(!fake.state().connected);
}

// --- watcher ---------------------------------------------------------------

struct Watched {
    watcher: Watcher,
    reports: Arc<Mutex<Vec<Observation>>>,
    stop: CancellationToken,
}

#[derive(Clone, Copy)]
struct Options {
    saved: bool,
    connected_before: bool,
    paused: bool,
    pacing: Pacing,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            saved: false,
            connected_before: false,
            paused: false,
            pacing: Pacing {
                retry: Duration::from_millis(5),
                max_retry: Duration::from_millis(20),
                ..Pacing::default()
            },
        }
    }
}

impl Watched {
    /// Ends the watcher and waits for its cleanup, as the radio does.
    fn stop(self) {
        block_on(self.watcher.stop());
    }

    fn try_start(bus: &Arc<Bus>, options: Options) -> Result<Self, Error> {
        let reports = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&reports);
        let stop = CancellationToken::new();
        let stopped = stop.clone();
        let setup = Setup {
            bus: Arc::clone(bus),
            beacon: beacon(),
            saved: options.saved.then(|| ADDRESS.parse().unwrap()),
            paused: options.paused,
            connected_before: options.connected_before,
            report: Arc::new(move |observation| sink.lock().unwrap().push(observation)),
            pacing: options.pacing,
            clock: Clock::Real,
            stop: stopped,
        };
        Ok(Self {
            watcher: block_on(Watcher::start(&soon(), setup))?,
            reports,
            stop,
        })
    }

    fn start(bus: &Arc<Bus>, options: Options) -> Self {
        Self::try_start(bus, options).unwrap()
    }

    fn of(&self, kind: ObservationKind) -> Vec<Observation> {
        let reports = self.reports.lock().unwrap();
        reports.iter().filter(|r| r.kind == kind).cloned().collect()
    }

    fn cars(&self) -> Vec<Observation> {
        self.of(ObservationKind::Advertisement)
    }

    fn by_address(&self) -> Vec<u32> {
        let reports = self.of(ObservationKind::ConnectByAddress);
        reports.iter().map(|report| report.value).collect()
    }

    fn linked(&self) -> bool {
        self.watcher
            .target(None)
            .is_some_and(|target| target.linked)
    }
}

#[test]
fn advertisements_are_reported_but_not_cached_ones() {
    let fake = FakeBluez::start();
    let bus = fake.bus();
    let watched = Watched::start(&bus, Options::default());
    assert!(fake.state().discovering);
    assert_eq!(watched.by_address(), [0]);
    thread::sleep(Duration::from_millis(100));
    assert!(watched.cars().is_empty(), "a cached RSSI is not a sighting");

    fake.advertises(-77);
    eventually("report", || watched.cars().len() == 1);
    let car = &watched.cars()[0];
    assert_eq!(car.rssi, -77);
    assert_eq!(watched.watcher.target(Some(car.target)), Some(heard(false)));
    assert_eq!(watched.watcher.target(Some(car.target + 1)), None);

    // An advertisement whose signal leaves the RSSI out: it is read.
    fake.state().rssi = Some(-66);
    fake.changed(CAR, "org.bluez.Device1", &[("TxPower", 4_i16.into())]);
    eventually("report", || {
        watched.cars().last().is_some_and(|car| car.rssi == -66)
    });
    assert_eq!(fake.calls("StartDiscovery"), 1, "restarted discovery");
    watched.stop();
    assert!(!fake.state().discovering);
}

#[test]
fn a_car_that_appears_later_is_recognized() {
    let fake = FakeBluez::start();
    let bus = fake.bus();
    fake.state().car_known = false;
    let watched = Watched::start(&bus, Options::default());
    fake.device_added("/org/bluez/hci1/dev_11_11_11_11_11_11", "someone else's");
    fake.state().car_known = true;
    fake.device_added(CAR, &beacon());
    // The subscription follows the car before the next advertisement.
    thread::sleep(Duration::from_millis(50));
    fake.advertises(-50);
    eventually("report", || !watched.cars().is_empty());
}

/// Every advertisement of every nearby device woke the app hundreds of
/// times a second in a crowded place.
#[test]
fn other_devices_do_not_wake_the_watcher_once_the_car_is_known() {
    let fake = FakeBluez::start();
    let bus = fake.bus();
    let mut signals = bus.subscribe();
    let _watched = Watched::start(&bus, Options::default());
    while signals.try_recv().is_ok() {}
    let other = "/org/bluez/hci1/dev_11_22_33_44_55_66";
    fake.changed(other, "org.bluez.Device1", &[("RSSI", (-40_i16).into())]);
    fake.advertises(-50);
    // Signals keep their order, so the car's comes after the other's.
    loop {
        let signal = block_on(soon().run(signals.recv())).unwrap().unwrap();
        let signal = format!("{signal:?}");
        assert!(!signal.contains(other), "{signal}");
        if signal.contains(CAR) {
            break;
        }
    }
}

#[test]
fn lost_discovery_is_restarted() {
    let fake = FakeBluez::start();
    let bus = fake.bus();
    let _watched = Watched::start(&bus, Options::default());
    thread::sleep(Duration::from_millis(50));
    fake.state().discovering = false;
    fake.changed(
        "/org/bluez/hci1",
        "org.bluez.Adapter1",
        &[("Discovering", false.into())],
    );
    fake.wait_calls("StartDiscovery", 2);
}

#[test]
fn a_radio_turned_off_ends_the_watcher() {
    let fake = FakeBluez::start();
    let bus = fake.bus();
    let watched = Watched::start(&bus, Options::default());
    {
        let mut state = fake.state();
        state.powered = false;
        state.discovering = false;
        state.power_error = Some("org.freedesktop.DBus.Error.AccessDenied");
    }
    fake.changed(
        "/org/bluez/hci1",
        "org.bluez.Adapter1",
        &[("Powered", false.into())],
    );
    eventually("end", || watched.watcher.is_finished());
    let failures = watched.of(ObservationKind::WatchFailed);
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].status, Status::BluetoothOff);
    // And a start fails likewise.
    let error = Watched::try_start(&bus, Options::default()).err().unwrap();
    assert_eq!(error.status(), Status::BluetoothOff);
}

#[test]
fn the_end_of_the_bus_connection_ends_the_watcher() {
    let fake = FakeBluez::start();
    let bus = fake.bus();
    let watched = Watched::start(&bus, Options::default());
    drop(fake);
    eventually("end", || watched.watcher.is_finished());
    assert_eq!(watched.of(ObservationKind::WatchFailed).len(), 1);
    assert!(bus.is_closed());
}

#[test]
fn waits_by_address_without_scanning() {
    let fake = FakeBluez::start();
    fake.state().experimental = true;
    let bus = fake.bus();
    let watched = Watched::start(&bus, Options::default());
    fake.wait_calls("ConnectDevice", 1);
    assert_eq!(watched.by_address(), [1], "the phone may sleep");
    assert_eq!(fake.calls("StartDiscovery"), 0);
    thread::sleep(Duration::from_millis(50));
    assert_eq!(fake.calls("ConnectDevice"), 1, "one attempt at a time");

    fake.car_arrives();
    eventually("link", || watched.linked());
    assert_eq!(watched.cars()[0].rssi, 0);
}

/// `BlueZ` forgets an unpaired car after a failed connection, so after a
/// restart only a scan would find it again.
#[test]
fn a_saved_address_is_waited_for_without_an_object() {
    let fake = FakeBluez::start();
    fake.state().experimental = true;
    fake.state().car_known = false;
    let bus = fake.bus();
    let saved = Options {
        saved: true,
        ..Options::default()
    };
    let watched = Watched::start(&bus, saved);
    fake.wait_calls("ConnectDevice", 1);
    assert_eq!(
        block_on(watched.watcher.address()),
        Some((ADDRESS.into(), "public".into()))
    );
    fake.car_arrives();
    eventually("link", || watched.linked());
    watched.stop();

    // A pending Device1.Connect needs the object: scan instead.
    fake.state().connected = false;
    fake.state().experimental = false;
    fake.state().car_known = false;
    let saved = Options {
        saved: true,
        ..Options::default()
    };
    let _watched = Watched::start(&bus, saved);
    assert!(fake.state().discovering);
}

/// Presence may be waiting before its next attempt. The watcher used to
/// report the same link every 3 ms meanwhile (field log, 0.5.1).
#[test]
fn a_link_nobody_takes_is_held_and_refreshed() {
    let fake = FakeBluez::start();
    fake.state().experimental = true;
    fake.state().connect_device = Answer::Connected;
    let bus = fake.bus();
    let mut options = Options::default();
    options.pacing.hold_refresh = Duration::from_millis(50);
    let watched = Watched::start(&bus, options);
    thread::sleep(Duration::from_millis(500));
    let reported = watched.cars().len();
    assert!((5..=14).contains(&reported), "reported {reported} times");
    assert_eq!(fake.calls("ConnectDevice"), 1);
}

/// Its `Connected` signal comes before the request's reply (130-380 ms in
/// field logs). Reported on both, a connection made in between that failed
/// got its target back from the second (radio model replay).
#[test]
fn a_link_that_comes_up_is_reported_once() {
    let fake = FakeBluez::start();
    fake.state().experimental = true;
    let bus = fake.bus();
    let mut options = Options::default();
    options.pacing.hold_refresh = Duration::from_secs(3600);
    let watched = Watched::start(&bus, options);
    fake.wait_calls("ConnectDevice", 1);
    fake.link_comes_up();
    eventually("link", || watched.linked());
    fake.attempts_succeed();
    thread::sleep(Duration::from_millis(50));
    assert_eq!(watched.cars().len(), 1);
    // Held: it drops, and the watcher asks for the next one.
    fake.car_leaves();
    fake.wait_calls("ConnectDevice", 2);
}

#[test]
fn a_held_link_that_drops_is_waited_for_again_at_once() {
    let fake = FakeBluez::start();
    fake.state().experimental = true;
    let bus = fake.bus();
    let mut options = Options::default();
    options.pacing.hold_refresh = Duration::from_secs(3600);
    let watched = Watched::start(&bus, options);
    fake.wait_calls("ConnectDevice", 1);
    fake.car_arrives();
    eventually("link", || watched.linked());
    thread::sleep(Duration::from_millis(50));
    fake.car_leaves();
    fake.wait_calls("ConnectDevice", 2);
}

/// The car reappears under another address while its link is held: the
/// held link is still reported under its own path, or presence connects to
/// the other one, finds no link, and gets the same wrong report again.
#[test]
fn a_held_link_is_reported_under_its_own_path() {
    let fake = FakeBluez::start();
    fake.state().experimental = true;
    fake.state().connect_device = Answer::Connected;
    let bus = fake.bus();
    let mut options = Options::default();
    options.pacing.hold_refresh = Duration::from_millis(50);
    let watched = Watched::start(&bus, options);
    eventually("held", || !watched.cars().is_empty());
    let elsewhere = "/org/bluez/hci1/dev_C0_FF_EE_65_43_21";
    fake.device_added(elsewhere, &beacon());
    eventually("the new address", || {
        block_on(watched.watcher.address()).is_some_and(|(at, _)| at == "C0:FF:EE:65:43:21")
    });
    let reported = watched.cars().len();
    eventually("a refresh", || watched.cars().len() > reported + 1);
    let latest = watched.cars().last().unwrap().target;
    let target = watched
        .watcher
        .target(Some(latest))
        .expect("a fresh target");
    assert!(target.linked);
    assert_eq!(target.path, CAR);
}

/// Stopped while it holds a link presence never took, the watcher ends it:
/// the car would otherwise stay connected after the phone key stops. Not
/// covered: a `ConnectDevice` attempt still pending then, which `BlueZ` gives
/// no way to cancel, may connect the car later (see `abandon_pending`).
#[test]
fn a_held_link_is_disconnected_when_the_watcher_stops() {
    let fake = FakeBluez::start();
    fake.state().experimental = true;
    let bus = fake.bus();
    let mut options = Options::default();
    options.pacing.hold_refresh = Duration::from_secs(3600);
    let watched = Watched::start(&bus, options);
    fake.wait_calls("ConnectDevice", 1);
    fake.car_arrives();
    eventually("link", || watched.linked());
    watched.stop();
    assert_eq!(fake.calls("Disconnect"), 1);
    assert!(!fake.state().connected);
}

/// Without a pending attempt nothing wakes the phone when the car comes.
#[test]
fn an_attempt_the_kernel_gave_up_is_reissued_at_once() {
    let fake = FakeBluez::start();
    fake.state().experimental = true;
    let bus = fake.bus();
    let mut options = Options::default();
    options.pacing.failed_fast = Duration::from_millis(30);
    options.pacing.retry = Duration::from_secs(3600);
    let _watched = Watched::start(&bus, options);
    for attempt in 1..4 {
        fake.wait_calls("ConnectDevice", attempt);
        thread::sleep(Duration::from_millis(60));
        fake.attempts_end("org.bluez.Failed");
    }
    fake.wait_calls("ConnectDevice", 4);
}

/// A link presence takes from a pending attempt ends the failures in a row:
/// the attempt's reply, which would have, is then never read (radio model
/// replay, under load).
#[test]
fn a_link_signalled_up_ends_the_failures_in_a_row() {
    let fake = FakeBluez::start();
    fake.state().experimental = true;
    let bus = fake.bus();
    let mut options = Options::default();
    options.pacing.failed_fast = Duration::from_secs(3600);
    options.pacing.retry = Duration::from_millis(20);
    let watched = Watched::start(&bus, options);
    let resumer = Resumer::default();
    resumer.follow(&watched.watcher);
    let probe = || block_on(resumer.probe()).unwrap();
    fake.wait_calls("ConnectDevice", 1);
    fake.attempts_end("org.bluez.Failed");
    fake.wait_calls("ConnectDevice", 2);
    assert_eq!(probe().fast, 1);
    // Up, but the attempt not answered yet; presence takes the link.
    fake.link_comes_up();
    eventually("the link", || watched.linked());
    block_on(watched.watcher.pause());
    assert_eq!(probe().fast, 0);
}

/// At the edge of range a link can come up and drop before its attempt is
/// answered: each is still a fast failure, so the wait grows and the watcher
/// falls back to discovery, as with no link at all.
#[test]
fn a_link_dropping_before_its_reply_is_a_fast_failure() {
    let fake = FakeBluez::start();
    fake.state().experimental = true;
    let bus = fake.bus();
    let mut options = Options::default();
    options.pacing.failed_fast = Duration::from_secs(3600);
    options.pacing.retry = Duration::from_millis(20);
    options.pacing.max_fast_address = 4;
    let watched = Watched::start(&bus, options);
    let resumer = Resumer::default();
    resumer.follow(&watched.watcher);
    for attempt in 1..=4_u32 {
        fake.wait_calls("ConnectDevice", attempt as usize);
        fake.link_comes_up();
        eventually("the link", || watched.linked());
        fake.car_leaves();
        fake.attempts_end("org.bluez.Failed");
        if attempt < 4 {
            eventually("counted", || {
                block_on(resumer.probe()).unwrap().fast == attempt
            });
        }
    }
    eventually("back to discovery", || fake.state().discovering);
}

/// Field log: with Bluetooth switched back on the next attempt was 11-15 s
/// away, the wait doubling while it was off.
#[test]
fn bluetooth_coming_back_on_brings_the_next_attempt_at_once() {
    let fake = FakeBluez::start();
    fake.state().experimental = true;
    let bus = fake.bus();
    let mut options = Options::default();
    options.pacing.retry = Duration::from_secs(3600);
    // A refusal while off must not count towards discovery.
    options.pacing.max_fast_address = 1;
    let _watched = Watched::start(&bus, options);
    fake.wait_calls("ConnectDevice", 1);
    fake.state().powered = false;
    fake.attempts_end("org.bluez.Error.NotReady");
    thread::sleep(Duration::from_millis(50));
    assert_eq!(fake.calls("ConnectDevice"), 1, "an attempt while off");
    fake.powers_on();
    fake.wait_calls("ConnectDevice", 2);
    assert!(!fake.state().discovering);
}

#[test]
fn attempts_that_keep_failing_fall_back_to_discovery() {
    for (experimental, method, most) in [(true, "ConnectDevice", 4), (false, "Connect", 3)] {
        let fake = FakeBluez::start();
        {
            let mut state = fake.state();
            state.experimental = experimental;
            state.connect_device = Answer::Error("org.bluez.Error.Failed");
            state.connect = Answer::Error("org.bluez.Error.Failed");
        }
        let bus = fake.bus();
        let mut options = Options {
            connected_before: true,
            ..Options::default()
        };
        options.pacing.max_fast_address = 4;
        options.pacing.max_fast_device = 3;
        let watched = Watched::start(&bus, options);
        fake.wait("discovery", |state| state.discovering);
        assert_eq!(fake.calls(method), most);
        // The next successful connection allows it again.
        watched.watcher.connected();
        fake.wait_calls(method, most + 1);
    }
}

#[test]
fn a_bluetoothd_without_connect_device_uses_the_cars_object() {
    let fake = FakeBluez::start();
    fake.state().connect = Answer::Waits;
    let bus = fake.bus();
    let options = Options {
        connected_before: true,
        ..Options::default()
    };
    let watched = Watched::start(&bus, options);
    fake.wait_calls("Connect", 1);
    assert_eq!(fake.calls("ConnectDevice"), 0);
    assert_eq!(watched.by_address(), [0], "the phone must stay awake");
    fake.car_arrives();
    eventually("link", || watched.linked());
}

#[test]
fn losing_connect_device_is_reported() {
    let fake = FakeBluez::start();
    fake.state().experimental = true;
    fake.state().connect = Answer::Waits;
    let bus = fake.bus();
    let mut options = Options::default();
    options.pacing.failed_fast = Duration::ZERO;
    let watched = Watched::start(&bus, options);
    fake.wait_calls("ConnectDevice", 1);
    // bluetoothd restarted without -E.
    fake.state().experimental = false;
    fake.attempts_end("org.freedesktop.DBus.Error.NoReply");
    fake.wait_calls("ConnectDevice", 2);
    eventually("report", || watched.by_address() == [1, 0]);
}

#[test]
fn an_object_bluez_still_holds_is_connected_through() {
    let fake = FakeBluez::start();
    fake.state().experimental = true;
    fake.state().connect_device = Answer::Error("org.bluez.Error.AlreadyExists");
    fake.state().connect = Answer::Waits;
    let bus = fake.bus();
    let watched = Watched::start(&bus, Options::default());
    fake.wait_calls("Connect", 1);
    assert_eq!(watched.by_address(), [1]);
    fake.car_arrives();
    eventually("link", || watched.linked());
}

#[test]
fn pausing_clears_the_way_for_a_connection() {
    // Device1.Connect is aborted in bluetoothd.
    let fake = FakeBluez::start();
    fake.state().connect = Answer::Waits;
    let bus = fake.bus();
    let options = Options {
        connected_before: true,
        ..Options::default()
    };
    let watched = Watched::start(&bus, options);
    fake.wait_calls("Connect", 1);
    block_on(watched.watcher.pause());
    assert_eq!(fake.calls("Disconnect"), 1);
    fake.advertises(-40);
    thread::sleep(Duration::from_millis(50));
    assert!(watched.cars().is_empty(), "reported while paused");
    watched.watcher.resume();
    fake.wait_calls("Connect", 2);
    watched.stop();

    // ConnectDevice cannot be: it is left to bluetoothd.
    let fake = FakeBluez::start();
    fake.state().experimental = true;
    let bus = fake.bus();
    let watched = Watched::start(&bus, Options::default());
    fake.wait_calls("ConnectDevice", 1);
    block_on(watched.watcher.pause());
    assert_eq!(fake.calls("Disconnect"), 0);
    watched.stop();

    // A link that just came up is kept.
    let fake = FakeBluez::start();
    fake.state().connect = Answer::Waits;
    let bus = fake.bus();
    let options = Options {
        connected_before: true,
        ..Options::default()
    };
    let watched = Watched::start(&bus, options);
    fake.wait_calls("Connect", 1);
    fake.state().connected = true;
    block_on(watched.watcher.pause());
    assert_eq!(fake.calls("Disconnect"), 0);
}

#[test]
fn pausing_aborts_the_attempt_that_was_made() {
    let fake = FakeBluez::start();
    fake.state().connect = Answer::Waits;
    let bus = fake.bus();
    let options = Options {
        connected_before: true,
        ..Options::default()
    };
    let watched = Watched::start(&bus, options);
    fake.wait_calls("Connect", 1);
    // The car reappears under another address meanwhile.
    let elsewhere = "/org/bluez/hci1/dev_C0_FF_EE_65_43_21";
    fake.device_added(elsewhere, &beacon());
    eventually("the new address", || {
        block_on(watched.watcher.address()).is_some_and(|(at, _)| at == "C0:FF:EE:65:43:21")
    });
    block_on(watched.watcher.pause());
    assert_eq!(fake.state().disconnects, [CAR]);
}

#[test]
fn pausing_stops_discovery_and_resuming_restarts_it() {
    let fake = FakeBluez::start();
    let bus = fake.bus();
    let paused = Options {
        paused: true,
        ..Options::default()
    };
    let watched = Watched::start(&bus, paused);
    assert!(!fake.state().discovering, "a link is up");
    watched.watcher.resume();
    fake.wait("discovery", |state| state.discovering);
    block_on(watched.watcher.pause());
    assert!(!fake.state().discovering);
}

/// After a connection `BlueZ` replaces the car's name with the one its owner
/// gave it. The watcher then forgot the car (field test, 0.4.0-5).
#[test]
fn a_renamed_car_is_not_forgotten() {
    let fake = FakeBluez::start();
    fake.state().experimental = true;
    let bus = fake.bus();
    let watched = Watched::start(&bus, Options::default());
    fake.wait_calls("ConnectDevice", 1);
    fake.state().name = "My car".into();
    fake.changed(CAR, "org.bluez.Device1", &[("Name", "My car".into())]);
    block_on(watched.watcher.pause());
    watched.watcher.resume();
    fake.wait_calls("ConnectDevice", 2);
    fake.car_arrives();
    eventually("link", || watched.linked());
}

#[test]
fn stopping_the_session_stops_the_watcher() {
    let fake = FakeBluez::start();
    let bus = fake.bus();
    let watched = Watched::start(&bus, Options::default());
    watched.stop.cancel();
    eventually("end", || watched.watcher.is_finished());
    assert!(!fake.state().discovering);
}

#[test]
fn addresses_come_from_object_paths() {
    assert_eq!(device_address(CAR).as_deref(), Some(ADDRESS));
    assert_eq!(device_address("/org/bluez/hci0"), None);
    assert_eq!(device_address("/org/bluez/hci0/dev_AA"), None);
}

// --- radio, over the fake library or Tesla's -------------------------------

const DIAL: Duration = Duration::from_secs(5);

struct Session {
    radio: Radio,
    protocol: Arc<tesla_ble::Session>,
    seen: Mutex<Vec<Observation>>,
}

impl Session {
    fn new(fake: &FakeBluez, library: Arc<tesla_ble::Library>, vin: &str) -> Self {
        let mut scalar = [0; 32];
        scalar[31] = 1;
        let protocol = Arc::new(tesla_ble::Session::new(library, vin, &scalar).unwrap());
        let address = Some(fake.address.clone());
        // The car's beacon is that of `VIN`, whatever the session's.
        let radio = Radio::at(
            Arc::clone(&protocol),
            VIN,
            None,
            address,
            Pacing::default(),
            Clock::Real,
        );
        Self {
            radio,
            protocol,
            seen: Mutex::default(),
        }
    }

    fn run(&self, operation: Operation) -> Outcome {
        block_on(self.radio.execute(operation, DIAL)).unwrap()
    }

    fn ok(&self, operation: Operation) {
        let outcome = self.run(operation);
        assert_eq!(outcome.status, Status::Ok, "{}", outcome.error);
    }

    /// The next observation of `kind`.
    fn observed(&self, kind: ObservationKind) -> Observation {
        let mut found = None;
        eventually(&format!("{kind:?}"), || {
            let mut seen = self.seen.lock().unwrap();
            while let Some(observation) = self.protocol.poll_observation() {
                seen.push(observation);
            }
            seen.iter().any(|seen| seen.kind == kind)
        });
        let mut seen = self.seen.lock().unwrap();
        if let Some(at) = seen.iter().position(|seen| seen.kind == kind) {
            found = Some(seen.remove(at));
        }
        found.unwrap()
    }

    fn connect_to_reported_car(&self) {
        let target = self.observed(ObservationKind::Advertisement).target;
        self.ok(Operation::ConnectTarget {
            domain: Domain::Unauthenticated,
            target,
        });
    }
}

#[test]
fn a_phone_key_connects_drops_and_reconnects() {
    let fake = FakeBluez::start();
    fake.state().experimental = true;
    let session = Session::new(&fake, scripted::library(), "5YJ3E1EA0PF499990");
    session.ok(Operation::WatchStart);
    session.ok(Operation::WatchStart); // already watching
    assert_eq!(session.observed(ObservationKind::ConnectByAddress).value, 1);
    fake.wait_calls("ConnectDevice", 1);
    fake.car_arrives();
    session.connect_to_reported_car();
    let address = session.observed(ObservationKind::VehicleAddress);
    assert_eq!(address.payload, ADDRESS.as_bytes());
    assert_eq!(fake.calls("Connect"), 0, "the link was not adopted");

    // A second connect uses the link there is.
    session.ok(Operation::Connect(Domain::Unauthenticated));
    assert_eq!(fake.calls("StartNotify"), 1);

    // It drops: reported, and the car is waited for again without being told.
    fake.car_leaves();
    let end = session.observed(ObservationKind::Disconnected);
    assert_eq!(end.status, Status::NotConnected);
    fake.wait_calls("ConnectDevice", 2);
    fake.car_arrives();
    session.connect_to_reported_car();
    assert_eq!(fake.calls("StartNotify"), 2);

    session.ok(Operation::WatchStop);
    session.ok(Operation::Disconnect);
    assert!(!fake.state().connected);
    assert_eq!(
        session.protocol.poll_observation().map(|o| o.kind),
        None,
        "the address was reported twice, or our disconnect as a drop"
    );
}

#[test]
fn only_fresh_cars_are_connected_to_while_watching() {
    let fake = FakeBluez::start();
    let session = Session::new(&fake, scripted::library(), "5YJ3E1EA0PF499989");
    session.ok(Operation::WatchStart);
    let stale = session.run(Operation::ConnectTarget {
        domain: Domain::Vcsec,
        target: 99,
    });
    assert_eq!(stale.status, Status::Invalid);
    let unheard = session.run(Operation::Connect(Domain::Vcsec));
    assert_eq!(unheard.status, Status::Failed);
    assert_eq!(fake.calls("Connect"), 0);
    // A failed connect lets the watcher go on.
    fake.state().connect = Answer::Error("org.bluez.Error.NotReady");
    fake.advertises(-50);
    let target = session.observed(ObservationKind::Advertisement).target;
    let failed = session.run(Operation::ConnectTarget {
        domain: Domain::Vcsec,
        target,
    });
    assert_eq!(failed.status, Status::Failed);
    fake.wait("discovery", |state| state.discovering);
}

#[test]
fn a_command_without_the_phone_key_scans_first() {
    let fake = FakeBluez::start();
    let session = Session::new(&fake, scripted::library(), "5YJ3E1EA0PF499988");
    session.ok(Operation::Connect(Domain::Unauthenticated));
    assert_eq!(fake.calls("StartDiscovery"), 1);
    assert!(!fake.state().discovering);
    // Presence starts on the link there is, without looking for the car.
    session.ok(Operation::WatchStart);
    thread::sleep(Duration::from_millis(50));
    assert!(!fake.state().discovering);
    session.ok(Operation::Disconnect);
    fake.wait_calls("Connect", 2); // connected before: passive without -E
}

#[test]
fn stopping_ends_a_connect_in_progress() {
    let fake = FakeBluez::start();
    fake.state().connect = Answer::Waits;
    let session = Session::new(&fake, scripted::library(), "5YJ3E1EA0PF499987");
    thread::scope(|scope| {
        let connecting = scope.spawn(|| session.run(Operation::Connect(Domain::Vcsec)));
        fake.wait_calls("Connect", 1);
        assert!(matches!(
            block_on(session.radio.execute(Operation::Disconnect, DIAL)),
            Err(tesla_ble::Error::Rejected(Status::Busy))
        ));
        session.radio.cancel_operation();
        assert_eq!(connecting.join().unwrap().status, Status::Cancelled);
        let connecting = scope.spawn(|| session.run(Operation::Connect(Domain::Vcsec)));
        fake.wait_calls("Connect", 2);
        session.radio.stop();
        assert_eq!(connecting.join().unwrap().status, Status::Cancelled);
    });
    assert!(matches!(
        block_on(session.radio.execute(Operation::WatchStart, DIAL)),
        Err(tesla_ble::Error::Rejected(Status::Stopping))
    ));
}

/// Pausing the watcher abandons its request, and bluetoothd turns the next
/// ones down until it gives up on it: a connection that cannot succeed must
/// not pause it (radio model replay).
#[test]
fn a_connection_to_a_gone_link_leaves_the_watchers_request_alone() {
    let fake = FakeBluez::start();
    fake.state().experimental = true;
    let session = Session::new(&fake, scripted::library(), "5YJ3E1EA0PF499973");
    session.ok(Operation::WatchStart);
    fake.wait_calls("ConnectDevice", 1);
    fake.car_arrives();
    let target = session.observed(ObservationKind::Advertisement).target;
    fake.car_leaves();
    fake.wait_calls("ConnectDevice", 2);
    let outcome = session.run(Operation::ConnectTarget {
        domain: Domain::Vcsec,
        target,
    });
    assert_eq!(outcome.status, Status::NotConnected);
    thread::sleep(Duration::from_millis(50));
    assert_eq!(fake.calls("ConnectDevice"), 2, "the request was abandoned");
    assert_eq!(fake.waiting(), 1);
}

/// Go's request to end a link is handled by the link's task, later than the
/// operation that gave up on it returns: the next one must not use that link.
#[test]
fn a_link_the_library_closed_is_not_used_again() {
    let vin = "5YJ3E1EA0PF499986";
    let fake = FakeBluez::start();
    let session = Session::new(&fake, scripted::library(), vin);
    let connect = || session.ok(Operation::Connect(Domain::Unauthenticated));
    connect();
    for link in 1..=5 {
        scripted::close_link(vin, link, true);
        connect();
        assert_eq!(
            fake.calls("StartNotify"),
            usize::try_from(link).unwrap() + 1
        );
        // Found by the next operation or not, its end is reported.
        session.observed(ObservationKind::Disconnected);
    }
    // Not even while the link's task waits for BlueZ.
    fake.state().silent = vec!["Connected"];
    fake.wait("check", |state| state.unanswered > 0);
    let started = Instant::now();
    scripted::close_link(vin, 6, true);
    session.observed(ObservationKind::Disconnected);
    assert!(started.elapsed() < Duration::from_millis(200));
    fake.state().silent.clear();
    connect();
    assert_eq!(fake.calls("StartNotify"), 7);
}

#[test]
fn cancelling_while_a_link_is_set_up_is_not_lost() {
    let vin = "5YJ3E1EA0PF499985";
    let fake = FakeBluez::start();
    fake.state().silent = vec!["MTU"];
    let session = Session::new(&fake, scripted::library(), vin);
    thread::scope(|scope| {
        let connecting = scope.spawn(|| session.run(Operation::Connect(Domain::Vcsec)));
        fake.wait("MTU read", |state| state.unanswered > 0);
        session.radio.cancel_operation();
        assert_eq!(connecting.join().unwrap().status, Status::Cancelled);
    });
    assert!(!fake.state().connected);
    assert!(!scripted::submitted(vin).contains(&scripted::CONNECT));
}

/// A cancellation between the last check and Go accepting the operation.
#[test]
fn cancelling_before_the_library_has_the_operation_is_not_lost() {
    let vin = "5YJ3E1EA0PF499984";
    scripted::script(
        vin,
        scripted::Script {
            hold: vec![scripted::CONNECT],
            ..scripted::Script::default()
        },
    );
    let fake = FakeBluez::start();
    let session = Session::new(&fake, scripted::library(), vin);
    let canceller = CancellationToken::new();
    let context = Context::new(&canceller, DIAL);
    canceller.cancel();
    let operation = Operation::Connect(Domain::Vcsec);
    let outcome = block_on(session.radio.forward(&context, operation, DIAL)).unwrap();
    assert_eq!(outcome.status, Status::Cancelled);
}

#[test]
fn a_bus_that_does_not_answer_is_not_waited_for_forever() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("bus");
    let _silent = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let mut scalar = [0; 32];
    scalar[31] = 1;
    let vin = "5YJ3E1EA0PF499983";
    let protocol = Arc::new(tesla_ble::Session::new(scripted::library(), vin, &scalar).unwrap());
    let address = Some(format!("unix:path={}", path.display()));
    let radio = Radio::at(protocol, vin, None, address, Pacing::default(), Clock::Real);
    let short = Duration::from_millis(200);
    let started = Instant::now();
    let outcome = block_on(radio.execute(Operation::WatchStart, short)).unwrap();
    assert_eq!(outcome.status, Status::TimedOut);
    assert!(started.elapsed() < Duration::from_secs(2));
}

/// A DRIVE request of the car, as `FromVCSECMessage` (see the Go library's
/// `internal/phoneprotocol/auth_test.go`).
const AUTHENTICATION_REQUEST: [u8; 12] = [
    0x1a, 0x0a, 0x12, 0x06, 0x0a, 0x04, 0x00, 0x01, 0x0f, 0x2c, 0x18, 0x02,
];

/// The whole way: Rust's radio, Tesla's Go library, and back.
#[test]
#[ignore = "requires the built Go shared library"]
fn teslas_library_talks_over_rusts_link() {
    let path = std::env::var_os("TESLA_BLE_TEST_LIBRARY").expect("TESLA_BLE_TEST_LIBRARY");
    // SAFETY: test path names the Go library built from this repository.
    let library = unsafe { tesla_ble::Library::load(std::path::Path::new(&path)) }.unwrap();
    let fake = FakeBluez::start();
    fake.state().experimental = true;
    let session = Session::new(&fake, library, VIN);
    session.ok(Operation::WatchStart);
    session.ok(Operation::PassiveEntry(true));
    fake.wait_calls("ConnectDevice", 1);
    fake.car_arrives();
    session.connect_to_reported_car();

    // The car asks for the key, each time in two blocks. There is no
    // vehicle session to sign the answer with: the requests wait for one,
    // and a third replaces the one still queued, which Go reports. It can
    // only say so if the requests arrived whole.
    let request = frame(&AUTHENTICATION_REQUEST).unwrap();
    for _ in 0..3 {
        fake.notifies(&request[..5]);
        fake.notifies(&request[5..]);
    }
    let replaced = block_on(async {
        tokio::time::timeout(Duration::from_secs(5), session.protocol.diagnostic()).await
    })
    .expect("no diagnostic")
    .unwrap();
    assert!(
        replaced.contains("replaced an unanswered authentication request"),
        "{replaced}"
    );

    // A handshake goes out through BlueZ, whole. This car never answers.
    let short = Duration::from_millis(300);
    let handshake = block_on(
        session
            .radio
            .execute(Operation::Connect(Domain::Vcsec), short),
    )
    .unwrap();
    assert_eq!(handshake.status, Status::TimedOut, "{}", handshake.error);
    {
        let written = fake.state().writes.concat();
        let messages = Reassembly::default().push(&written, Instant::now());
        assert!(!messages.is_empty(), "no handshake: {written:?}");
        assert_eq!(
            messages.iter().map(|m| m.len() + 2).sum::<usize>(),
            written.len()
        );
    }
    // The link is fine: it stays.
    assert!(fake.state().connected);

    // A write that fails may have reached the car: the operation says so,
    // and the link is replaced.
    fake.state().write_error = Some("org.bluez.Error.Failed");
    let unsure = block_on(
        session
            .radio
            .execute(Operation::Connect(Domain::Vcsec), short),
    )
    .unwrap();
    assert_eq!(unsure.status, Status::Uncertain, "{}", unsure.error);
    session.observed(ObservationKind::Disconnected);
    assert!(!fake.state().connected);
    // The requests were never answered without a session: the link ended
    // first. Answered at once, each failed (it used to, with ErrNoSession).
    {
        let mut seen = session.seen.lock().unwrap();
        while let Some(observation) = session.protocol.poll_observation() {
            seen.push(observation);
        }
        assert!(
            !seen
                .iter()
                .any(|seen| seen.kind == ObservationKind::AuthFailed),
            "answered without a session"
        );
    }
    fake.wait_calls("ConnectDevice", 2);

    // The link drops during an operation.
    fake.state().write_error = None;
    fake.car_arrives();
    session.connect_to_reported_car();
    fake.car_leaves();
    session.observed(ObservationKind::Disconnected);
    let gone = session.run(Operation::BodyControllerState);
    assert_eq!(gone.status, Status::NotConnected, "{}", gone.error);

    // A failed handshake on a new link ends that link.
    fake.wait_calls("ConnectDevice", 3);
    fake.car_arrives();
    let target = session.observed(ObservationKind::Advertisement).target;
    let failed = block_on(session.radio.execute(
        Operation::ConnectTarget {
            domain: Domain::Vcsec,
            target,
        },
        Duration::from_millis(500),
    ))
    .unwrap();
    assert_eq!(failed.status, Status::TimedOut, "{}", failed.error);
    assert!(!fake.state().connected);

    session.radio.stop();
    session.protocol.stop();
}

/// Ending a session waits for its link and watcher: by the time `invalidate`
/// returns the car is disconnected and Go's session destroyed. A resume
/// starts the next session at once, and a late `Disconnect` of the old link
/// dropped the new session's link.
#[test]
fn invalidating_a_session_waits_for_its_link_to_end() {
    let text = "5YJ3E1EA0PF499974";
    let fake = FakeBluez::start();
    fake.state().experimental = true;
    let address = fake.address.clone();
    let make: crate::ble::MakeRadio = Arc::new(move |protocol, _vin, saved| {
        Radio::at(
            protocol,
            VIN,
            saved,
            Some(address.clone()),
            Pacing::default(),
            Clock::Real,
        )
    });
    let client =
        crate::protocol_client::ProtocolClient::with_radio(scripted::library(), Clock::Real, make);
    let vin = crate::ids::vin(text);
    client.set_vehicle_address(Some(vin), Some(ADDRESS.parse().unwrap()));
    scripted::script(text, scripted::Script::default());
    rt::block_on(client.start_presence(
        vin,
        &crate::keys::PrivateKey::generate(),
        crate::protocol_client::Timeouts {
            connect: 3,
            command: 2,
        },
    ))
    .unwrap();
    fake.wait_calls("ConnectDevice", 1);
    fake.car_arrives();
    eventually("connection", || client.presence_probe().connected);
    // The link's cleanup now takes until its own time limit.
    fake.state().silent = vec!["StopNotify"];
    rt::block_on(client.invalidate());
    assert!(
        !fake.state().disconnects.is_empty(),
        "the car is still connected"
    );
    assert_eq!(
        scripted::live(text),
        0,
        "Go's session outlived the client's"
    );
}

/// A command through Tesla's servers goes straight to the library on the
/// internet link: the radio neither scans for the car nor connects to it,
/// whether the phone key is off or waiting for the car.
#[test]
fn an_internet_command_does_not_use_the_radio() {
    let text = "5YJ3E1EA0PF499952";
    let fake = FakeBluez::start();
    fake.state().experimental = true;
    let address = fake.address.clone();
    let make: crate::ble::MakeRadio = Arc::new(move |protocol, _vin, saved| {
        Radio::at(
            protocol,
            VIN,
            saved,
            Some(address.clone()),
            Pacing::default(),
            Clock::Real,
        )
    });
    let client =
        crate::protocol_client::ProtocolClient::with_radio(scripted::library(), Clock::Real, make);
    let vin = crate::ids::vin(text);
    let key = crate::keys::PrivateKey::generate();
    let timeouts = crate::protocol_client::Timeouts {
        connect: 3,
        command: 2,
    };
    scripted::script(text, scripted::Script::default());
    let run = || {
        rt::block_on(client.run_over_internet(
            Domain::Vcsec,
            Operation::BodyControllerState,
            vin,
            &key,
            timeouts,
            true,
            |_, _| async {},
        ))
        .unwrap()
        .unwrap_or_else(|_| panic!("handed back for Bluetooth"))
    };
    // Phone key off.
    let outcome = run();
    assert!(outcome.ok, "{}", outcome.stderr);
    // Phone key on, the car not heard yet.
    client.set_vehicle_address(Some(vin), Some(ADDRESS.parse().unwrap()));
    rt::block_on(client.start_presence(vin, &key, timeouts)).unwrap();
    let outcome = run();
    assert!(outcome.ok, "{}", outcome.stderr);
    assert_eq!(
        scripted::submitted(text)
            .iter()
            .filter(|code| **code == scripted::CONNECT)
            .count(),
        2,
        "{:?}",
        scripted::submitted(text)
    );
    assert_eq!(fake.calls("StartDiscovery"), 0);
    assert!(!fake.state().connected, "the radio connected to the car");
    rt::block_on(client.invalidate());
}
