//! A fake bluetoothd with one adapter and one car, on a private D-Bus
//! daemon: calls, types and match rules are the real thing.
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use rt::block_on;
use zbus::{ObjectPath, Variant};

use crate::dbus::PrivateBus;
use crate::rt;

use super::bus::{Bus, ADAPTER, DEVICE, GATT_CHARACTERISTIC, GATT_SERVICE};

pub(super) const VIN: &str = "5YJ3E1EA0PF000000";
pub(super) const ADDRESS: &str = "C0:FF:EE:12:34:56";
pub(super) const HCI: &str = "/org/bluez/hci1";
pub(super) const CAR: &str = "/org/bluez/hci1/dev_C0_FF_EE_12_34_56";
const SERVICE_PATH: &str = "/org/bluez/hci1/dev_C0_FF_EE_12_34_56/service0001";
const TX: &str = "/org/bluez/hci1/dev_C0_FF_EE_12_34_56/service0001/char0002";
const RX: &str = "/org/bluez/hci1/dev_C0_FF_EE_12_34_56/service0001/char0004";

/// How bluetoothd answers a connection request.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Answer {
    Connected,
    /// Waits for the car: see `car_arrives` and `attempts_end`.
    Waits,
    Error(&'static str),
}

#[expect(clippy::struct_excessive_bools)]
pub(super) struct State {
    pub(super) powered: bool,
    /// Why turning the adapter on is refused.
    pub(super) power_error: Option<&'static str>,
    pub(super) adapter_present: bool,
    /// A second adapter, off, before the one in use.
    pub(super) spare_adapter: bool,
    /// This client's discovery session, and another client's.
    pub(super) discovering: bool,
    pub(super) foreign_discovery: bool,
    /// `BlueZ` has an object for the car.
    pub(super) car_known: bool,
    pub(super) name: String,
    pub(super) rssi: Option<i16>,
    pub(super) connected: bool,
    pub(super) resolved: bool,
    pub(super) mtu: u16,
    /// bluetoothd runs with -E.
    pub(super) experimental: bool,
    pub(super) connect: Answer,
    pub(super) connect_device: Answer,
    /// The longest write the car takes, and a failure for every write.
    pub(super) longest_write: usize,
    pub(super) write_error: Option<&'static str>,
    pub(super) notifying: bool,
    /// Methods and properties whose calls are never answered, and how many
    /// such calls came.
    pub(super) silent: Vec<&'static str>,
    pub(super) unanswered: usize,
    pub(super) calls: Vec<String>,
    /// The paths `Disconnect` was called on.
    pub(super) disconnects: Vec<String>,
    pub(super) writes: Vec<Vec<u8>>,
    pub(super) waiting: Vec<zbus::Message>,
    /// `Connected` reads answered with true before the link drops.
    pub(super) drop_after_reads: Option<u32>,
}

pub(super) struct FakeBluez {
    state: Arc<Mutex<State>>,
    connection: zbus::Connection,
    pub(super) address: String,
    _daemon: PrivateBus,
}

impl FakeBluez {
    pub(super) fn start() -> Self {
        let daemon = PrivateBus::start();
        let address = daemon.address.clone();
        let connection = block_on(
            zbus::connection::Builder::address(address.as_str())
                .name("org.bluez")
                .build(),
        )
        .unwrap();
        let state = Arc::new(Mutex::new(State {
            powered: true,
            power_error: None,
            adapter_present: true,
            spare_adapter: false,
            discovering: false,
            foreign_discovery: false,
            car_known: true,
            name: super::adapter::beacon_name(VIN),
            rssi: Some(-60),
            connected: false,
            resolved: true,
            mtu: 103,
            experimental: false,
            connect: Answer::Connected,
            connect_device: Answer::Waits,
            longest_write: usize::MAX,
            write_error: None,
            notifying: false,
            silent: Vec::new(),
            unanswered: 0,
            calls: Vec::new(),
            disconnects: Vec::new(),
            writes: Vec::new(),
            waiting: Vec::new(),
            drop_after_reads: None,
        }));
        let server = connection.clone();
        let shared = Arc::clone(&state);
        // Made before `start` returns: a stream gets only the messages that
        // arrive after it exists, and a call it misses is never answered.
        let mut stream = zbus::MessageStream::from(&server);
        // Ends with the daemon, which closes the connection.
        thread::spawn(move || {
            block_on(async {
                while let Some(Ok(message)) = stream.next().await {
                    if message.message_type() == zbus::message::Type::MethodCall {
                        answer(&server, &shared, message).await;
                    }
                }
            });
        });
        Self {
            state,
            connection,
            address,
            _daemon: daemon,
        }
    }

    pub(super) fn bus(&self) -> Arc<Bus> {
        let builder = zbus::connection::Builder::address(self.address.as_str());
        Arc::new(block_on(Bus::open(builder)).unwrap())
    }

    pub(super) fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// How often `method` was called.
    pub(super) fn calls(&self, method: &str) -> usize {
        self.state()
            .calls
            .iter()
            .filter(|call| *call == method)
            .count()
    }

    pub(super) fn wait(&self, what: &str, done: impl Fn(&State) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !done(&self.state()) {
            assert!(
                Instant::now() < deadline,
                "no {what}: {:?}",
                self.state().calls
            );
            thread::sleep(Duration::from_millis(2));
        }
    }

    pub(super) fn wait_calls(&self, method: &str, count: usize) {
        self.wait(&format!("{count} {method}"), |state| {
            state.calls.iter().filter(|call| *call == method).count() >= count
        });
    }

    pub(super) fn changed(&self, path: &str, interface: &str, changed: &[(&str, Variant<'_>)]) {
        emit_changed(&self.connection, path, interface, changed);
    }

    /// The car advertises.
    pub(super) fn advertises(&self, rssi: i16) {
        self.state().rssi = Some(rssi);
        self.changed(CAR, DEVICE, &[("RSSI", rssi.into())]);
    }

    /// The car comes into range: waiting attempts connect.
    pub(super) fn car_arrives(&self) {
        self.link_comes_up();
        self.attempts_succeed();
    }

    /// The link to the car is up, signalled, while the attempts that made it
    /// are not answered yet.
    pub(super) fn link_comes_up(&self) {
        {
            let mut state = self.state();
            state.connected = true;
            state.car_known = true;
        }
        self.changed(CAR, DEVICE, &[("Connected", true.into())]);
    }

    /// Bluetooth is switched on, as the settings do: `BlueZ` signals it.
    pub(super) fn powers_on(&self) {
        self.state().powered = true;
        self.changed(HCI, ADAPTER, &[("Powered", true.into())]);
    }

    /// Waiting attempts succeed.
    pub(super) fn attempts_succeed(&self) {
        let waiting = std::mem::take(&mut self.state().waiting);
        for call in waiting {
            block_on(connected(&self.connection, &call));
        }
    }

    /// Waiting attempts end with `error`.
    pub(super) fn attempts_end(&self, error: &str) {
        let waiting = std::mem::take(&mut self.state().waiting);
        for call in waiting {
            block_on(
                self.connection
                    .reply_error(&call.header(), error, &("ended",)),
            )
            .unwrap();
        }
    }

    /// The latest waiting attempt ends with `error`; earlier ones go on.
    pub(super) fn latest_attempt_ends(&self, error: &str) {
        let Some(call) = self.state().waiting.pop() else {
            return;
        };
        block_on(
            self.connection
                .reply_error(&call.header(), error, &("ended",)),
        )
        .unwrap();
    }

    /// Connection requests waiting for the car, answered or abandoned by
    /// their caller.
    pub(super) fn waiting(&self) -> usize {
        self.state().waiting.len()
    }

    /// The link drops.
    pub(super) fn car_leaves(&self) {
        self.state().connected = false;
        self.changed(CAR, DEVICE, &[("Connected", false.into())]);
    }

    /// The car sends a block.
    pub(super) fn notifies(&self, block: &[u8]) {
        self.changed(RX, GATT_CHARACTERISTIC, &[("Value", block.to_vec().into())]);
    }

    /// Another device appears, or the car under another path.
    pub(super) fn device_added(&self, path: &str, name: &str) {
        let properties = HashMap::from([("Name", Variant::from(name))]);
        block_on(self.connection.emit_signal(
            None::<&str>,
            "/",
            "org.freedesktop.DBus.ObjectManager",
            "InterfacesAdded",
            &(
                ObjectPath::try_from(path).unwrap(),
                HashMap::from([(DEVICE, properties)]),
            ),
        ))
        .unwrap();
    }
}

fn emit_changed(
    connection: &zbus::Connection,
    path: &str,
    interface: &str,
    changed: &[(&str, Variant<'_>)],
) {
    let changed: HashMap<&str, &Variant<'_>> =
        changed.iter().map(|(name, value)| (*name, value)).collect();
    block_on(connection.emit_signal(
        None::<&str>,
        path,
        "org.freedesktop.DBus.Properties",
        "PropertiesChanged",
        &(interface, changed, Vec::<&str>::new()),
    ))
    .unwrap();
}

async fn connected(connection: &zbus::Connection, call: &zbus::Message) {
    let header = call.header();
    if header.member().unwrap().as_str() == "ConnectDevice" {
        let path = ObjectPath::try_from(CAR).unwrap();
        connection.reply(&header, &path).await.unwrap();
    } else {
        connection.reply(&header, &()).await.unwrap();
    }
}

type Interfaces = HashMap<&'static str, HashMap<&'static str, Variant<'static>>>;

fn objects(state: &State) -> HashMap<ObjectPath<'static>, Interfaces> {
    let mut objects = HashMap::new();
    let mut add =
        |path: &'static str, interface, properties: Vec<(&'static str, Variant<'static>)>| {
            objects.insert(
                ObjectPath::try_from(path).unwrap(),
                HashMap::from([(interface, properties.into_iter().collect())]),
            );
        };
    if state.spare_adapter {
        add("/org/bluez/hci0", ADAPTER, vec![("Powered", false.into())]);
    }
    if state.adapter_present {
        add(HCI, ADAPTER, vec![("Powered", state.powered.into())]);
    }
    add(
        "/org/bluez/hci1/dev_11_22_33_44_55_66",
        DEVICE,
        vec![("Name", "headphones".into()), ("RSSI", (-40_i16).into())],
    );
    if state.car_known {
        let mut properties = vec![("Name", Variant::from(state.name.clone()))];
        if let Some(rssi) = state.rssi {
            properties.push(("RSSI", rssi.into()));
        }
        add(CAR, DEVICE, properties);
        if state.connected && state.resolved {
            let uuid = |n| Variant::from(format!("0000021{n}-b2d1-43f0-9b88-960cebf8b91e"));
            add(SERVICE_PATH, GATT_SERVICE, vec![("UUID", uuid(1))]);
            add(TX, GATT_CHARACTERISTIC, vec![("UUID", uuid(2))]);
            add(RX, GATT_CHARACTERISTIC, vec![("UUID", uuid(3))]);
        }
    }
    objects
}

enum Reply {
    Empty,
    Value(Variant<'static>),
    Text(String),
    Objects(HashMap<ObjectPath<'static>, Interfaces>),
    Connected,
    Later,
    Never,
    Error(&'static str),
}

async fn answer(connection: &zbus::Connection, shared: &Mutex<State>, call: zbus::Message) {
    let header = call.header();
    let member = header.member().unwrap().as_str().to_string();
    let path = header.path().unwrap().to_string();
    let (reply, signals) = {
        let mut state = shared.lock().unwrap();
        let before = (state.connected, state.discovering);
        let reply = handle(&mut state, &call, &member, &path);
        let mut signals = Vec::new();
        if state.connected != before.0 {
            signals.push((CAR, DEVICE, "Connected", state.connected));
        }
        if state.discovering != before.1 {
            signals.push((HCI, ADAPTER, "Discovering", state.discovering));
        }
        if matches!(reply, Reply::Later) {
            state.waiting.push(call.clone());
        }
        (reply, signals)
    };
    for (path, interface, name, value) in signals {
        let changed = HashMap::from([(name, Variant::from(value))]);
        let body = (interface, changed, Vec::<&str>::new());
        connection
            .emit_signal(
                None::<&str>,
                path,
                "org.freedesktop.DBus.Properties",
                "PropertiesChanged",
                &body,
            )
            .await
            .unwrap();
    }
    let sent = match reply {
        Reply::Empty => connection.reply(&header, &()).await,
        Reply::Value(value) => connection.reply(&header, &value).await,
        Reply::Text(text) => connection.reply(&header, &text).await,
        Reply::Objects(objects) => connection.reply(&header, &objects).await,
        Reply::Connected => {
            connected(connection, &call).await;
            Ok(())
        }
        Reply::Later | Reply::Never => Ok(()),
        Reply::Error(name) => connection.reply_error(&header, name, &("fake",)).await,
    };
    // The caller may be gone already.
    let _ = sent;
}

fn handle(state: &mut State, call: &zbus::Message, member: &str, path: &str) -> Reply {
    let body = call.body();
    if member == "Get" {
        let (_, name): (String, String) = body.deserialize().unwrap();
        if state.silent.contains(&name.as_str()) {
            state.unanswered += 1;
            return Reply::Never;
        }
        return get(state, path, &name);
    }
    if member != "GetManagedObjects" && member != "Introspect" {
        state.calls.push(member.to_string());
    }
    if state.silent.contains(&member) {
        state.unanswered += 1;
        return Reply::Never;
    }
    match member {
        "Set" => {
            let (_, name, value): (String, String, zbus::OwnedVariant) =
                body.deserialize().unwrap();
            assert_eq!(name, "Powered");
            if let Some(error) = state.power_error {
                return Reply::Error(error);
            }
            state.powered = bool::try_from(value).unwrap();
            Reply::Empty
        }
        "GetManagedObjects" => Reply::Objects(objects(state)),
        "Introspect" => Reply::Text(format!(
            "<node><interface name=\"{ADAPTER}\"><method name=\"StartDiscovery\"/>{}</interface></node>",
            if state.experimental {
                "<method name=\"ConnectDevice\"/>"
            } else {
                ""
            }
        )),
        "SetDiscoveryFilter" => {
            let (filter,): (HashMap<String, zbus::OwnedVariant>,) = body.deserialize().unwrap();
            assert_eq!(<&str>::try_from(&filter["Transport"]).unwrap(), "le");
            assert!(bool::try_from(&filter["DuplicateData"]).unwrap());
            Reply::Empty
        }
        "StartDiscovery" if !state.powered => Reply::Error("org.bluez.Error.NotReady"),
        "StartDiscovery" if state.discovering => Reply::Error("org.bluez.Error.InProgress"),
        "StartDiscovery" => {
            state.discovering = true;
            Reply::Empty
        }
        "StopDiscovery" if !state.discovering => Reply::Error("org.bluez.Error.Failed"),
        "StopDiscovery" => {
            state.discovering = false;
            Reply::Empty
        }
        "ConnectDevice" if !state.experimental => {
            Reply::Error("org.freedesktop.DBus.Error.UnknownMethod")
        }
        "ConnectDevice" | "Connect" if !state.powered => Reply::Error("org.bluez.Error.NotReady"),
        "ConnectDevice" => {
            let (car,): (HashMap<String, zbus::OwnedVariant>,) = body.deserialize().unwrap();
            assert_eq!(<&str>::try_from(&car["Address"]).unwrap(), ADDRESS);
            assert_eq!(<&str>::try_from(&car["AddressType"]).unwrap(), "public");
            let answer = state.connect_device.clone();
            connecting(state, &answer)
        }
        "Connect" if !state.car_known => Reply::Error("org.freedesktop.DBus.Error.UnknownObject"),
        "Connect" => {
            let answer = state.connect.clone();
            connecting(state, &answer)
        }
        "Disconnect" => {
            state.disconnects.push(path.to_string());
            state.connected = false;
            state.notifying = false;
            Reply::Empty
        }
        "StartNotify" => {
            assert_eq!(path, RX);
            state.notifying = true;
            Reply::Empty
        }
        "StopNotify" => {
            state.notifying = false;
            Reply::Empty
        }
        "WriteValue" => {
            assert_eq!(path, TX);
            let (block, options): (Vec<u8>, HashMap<String, zbus::OwnedVariant>) =
                body.deserialize().unwrap();
            assert_eq!(<&str>::try_from(&options["type"]).unwrap(), "request");
            if block.len() > state.longest_write {
                return Reply::Error("org.bluez.Error.InvalidValueLength");
            }
            state.writes.push(block);
            state.write_error.map_or(Reply::Empty, Reply::Error)
        }
        other => panic!("unexpected call {other}"),
    }
}

fn connecting(state: &mut State, answer: &Answer) -> Reply {
    match answer {
        Answer::Connected => {
            state.connected = true;
            Reply::Connected
        }
        Answer::Waits => Reply::Later,
        Answer::Error(name) => Reply::Error(name),
    }
}

fn get(state: &mut State, path: &str, name: &str) -> Reply {
    let value: Variant<'static> = match (path, name) {
        (HCI, "Powered") => state.powered.into(),
        (HCI, "Discovering") => (state.discovering || state.foreign_discovery).into(),
        (TX, "MTU") => state.mtu.into(),
        _ if path != CAR || !state.car_known => {
            return Reply::Error("org.freedesktop.DBus.Error.UnknownObject")
        }
        (_, "Connected") => {
            if let Some(left) = &mut state.drop_after_reads {
                if *left == 0 {
                    state.connected = false;
                } else {
                    *left -= 1;
                }
            }
            state.connected.into()
        }
        (_, "ServicesResolved") => (state.connected && state.resolved).into(),
        (_, "AddressType") => "public".into(),
        (_, "RSSI") => match state.rssi {
            Some(rssi) => rssi.into(),
            None => return Reply::Error("org.freedesktop.DBus.Error.InvalidArgs"),
        },
        _ => return Reply::Error("org.freedesktop.DBus.Error.InvalidArgs"),
    };
    Reply::Value(value)
}
