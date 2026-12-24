//! The system-bus connection: calls to `BlueZ`, its properties and signals.
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use tokio_stream::StreamExt;
use zbus::{names::OwnedInterfaceName, OwnedObjectPath, OwnedVariant, Variant};

use super::context::Context;
use super::error::Error;
use crate::rt;
use crate::sync::lock;

pub(crate) const SERVICE: &str = "org.bluez";
pub(crate) const ADAPTER: &str = "org.bluez.Adapter1";
pub(crate) const DEVICE: &str = "org.bluez.Device1";
pub(crate) const GATT_SERVICE: &str = "org.bluez.GattService1";
pub(crate) const GATT_CHARACTERISTIC: &str = "org.bluez.GattCharacteristic1";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const OBJECT_MANAGER: &str = "org.freedesktop.DBus.ObjectManager";

pub(crate) type Properties = HashMap<String, OwnedVariant>;
/// `BlueZ`'s object tree: path -> interface -> properties.
pub(crate) type Objects = HashMap<String, HashMap<String, Properties>>;

#[derive(Clone, Debug)]
pub(crate) enum Signal {
    Changed {
        path: String,
        interface: String,
        properties: Properties,
    },
    /// A device object appeared, with its `Device1` properties.
    DeviceAdded {
        path: String,
        properties: Properties,
    },
}

pub(crate) fn as_bool(properties: &Properties, name: &str) -> Option<bool> {
    bool::try_from(properties.get(name)?).ok()
}

pub(crate) fn as_text<'a>(properties: &'a Properties, name: &str) -> Option<&'a str> {
    <&str>::try_from(properties.get(name)?).ok()
}

pub(crate) fn as_rssi(properties: &Properties) -> Option<i16> {
    i16::try_from(properties.get("RSSI")?).ok()
}

/// Dropping its [`Signals`] ends a subscription: the pump then drops the
/// sender at the next signal.
type Subscribers = Arc<Mutex<Vec<mpsc::UnboundedSender<Signal>>>>;

/// One connection per protocol session, shared by the watcher and the link.
pub(crate) struct Bus {
    connection: zbus::Connection,
    subscribers: Subscribers,
    /// Reads every incoming message: zbus stops reading replies once a
    /// stream's queue is full, so nobody who also waits for replies may own
    /// the stream.
    pump: Mutex<Option<JoinHandle<()>>>,
}

/// Signals from the moment of [`Bus::subscribe`] on, until dropped. Each
/// watcher and link has its own, so a new link never sees the previous one's
/// last signals.
pub(crate) type Signals = mpsc::UnboundedReceiver<Signal>;

impl Bus {
    /// The connection runs on the app's runtime (`rt`), so it works from any
    /// thread.
    pub(crate) async fn open(builder: zbus::connection::Builder<'_>) -> Result<Self, Error> {
        let connection = builder.build().await?;
        let mut stream = zbus::MessageStream::from(&connection);
        let subscribers = Subscribers::default();
        let sinks = Arc::clone(&subscribers);
        let pump = rt::spawn(async move {
            while let Some(message) = stream.next().await {
                let Some(signal) = message.ok().as_ref().and_then(decode) else {
                    continue;
                };
                lock(&sinks).retain(|sink| sink.send(signal.clone()).is_ok());
            }
            // The connection is gone: let every subscriber know.
            lock(&sinks).clear();
        });
        Ok(Self {
            connection,
            subscribers,
            pump: Mutex::new(Some(pump)),
        })
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.connection.is_closed()
    }

    pub(crate) fn subscribe(&self) -> Signals {
        let (sender, signals) = mpsc::unbounded_channel();
        lock(&self.subscribers).push(sender);
        signals
    }

    /// Closes the connection and waits for the signal pump to end. `BlueZ`
    /// releases what this client held (a discovery session, for example).
    pub(crate) async fn close(&self) {
        let _ = self.connection.clone().close().await;
        let pump = lock(&self.pump).take();
        if let Some(pump) = pump {
            let _ = pump.await;
        }
    }

    async fn request<B>(
        &self,
        context: &Context,
        service: &str,
        path: &str,
        interface: &str,
        method: &str,
        body: &B,
    ) -> Result<zbus::Message, Error>
    where
        B: serde::Serialize + zbus::DynamicType,
    {
        Ok(context
            .run(
                self.connection
                    .call_method(Some(service), path, Some(interface), method, body),
            )
            .await??)
    }

    /// Calls a `BlueZ` method and waits for the reply.
    pub(crate) async fn call<B>(
        &self,
        context: &Context,
        path: &str,
        interface: &str,
        method: &str,
        body: &B,
    ) -> Result<zbus::Message, Error>
    where
        B: serde::Serialize + zbus::DynamicType,
    {
        self.request(context, SERVICE, path, interface, method, body)
            .await
    }

    pub(crate) async fn get(
        &self,
        context: &Context,
        path: &str,
        interface: &str,
        name: &str,
    ) -> Result<OwnedVariant, Error> {
        let reply = self
            .call(context, path, PROPERTIES, "Get", &(interface, name))
            .await?;
        Ok(reply.body().deserialize()?)
    }

    pub(crate) async fn get_bool(
        &self,
        context: &Context,
        path: &str,
        interface: &str,
        name: &'static str,
    ) -> Result<bool, Error> {
        bool::try_from(self.get(context, path, interface, name).await?)
            .map_err(|_| Error::Other(format!("bluez: invalid {name} property")))
    }

    pub(crate) async fn set_bool(
        &self,
        context: &Context,
        path: &str,
        interface: &str,
        name: &str,
        value: bool,
    ) -> Result<(), Error> {
        let body = (interface, name, Variant::from(value));
        self.call(context, path, PROPERTIES, "Set", &body)
            .await
            .map(drop)
    }

    pub(crate) async fn connected(&self, context: &Context, device: &str) -> Result<bool, Error> {
        self.get_bool(context, device, DEVICE, "Connected").await
    }

    /// [`Bus::connected`] within `timeout`, as a future that borrows
    /// nothing: a task can wait on it without holding a reference to its own
    /// state, which would then have to be `Sync` to move between workers.
    pub(crate) fn connected_within(
        self: &Arc<Self>,
        device: &str,
        timeout: std::time::Duration,
    ) -> impl std::future::Future<Output = Result<bool, Error>> + Send + 'static {
        let bus = Arc::clone(self);
        let device = device.to_owned();
        async move { bus.connected(&Context::timeout(timeout), &device).await }
    }

    pub(crate) async fn objects(&self, context: &Context) -> Result<Objects, Error> {
        type Tree = HashMap<OwnedObjectPath, HashMap<OwnedInterfaceName, Properties>>;
        let reply = self
            .call(context, "/", OBJECT_MANAGER, "GetManagedObjects", &())
            .await
            .map_err(|error| error.during("bluez: enumerate objects"))?;
        let tree: Tree = reply.body().deserialize()?;
        Ok(tree
            .into_iter()
            .map(|(path, interfaces)| {
                let interfaces = interfaces
                    .into_iter()
                    .map(|(name, properties)| (name.to_string(), properties))
                    .collect();
                (path.to_string(), interfaces)
            })
            .collect())
    }

    async fn match_rule(&self, context: &Context, method: &str, rule: &str) -> Result<(), Error> {
        self.request(
            context,
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            method,
            &(rule,),
        )
        .await
        .map(drop)
    }

    /// Asks the bus daemon for the signals matching `rule`.
    pub(crate) async fn add_match(&self, context: &Context, rule: &str) -> Result<(), Error> {
        self.match_rule(context, "AddMatch", rule).await
    }

    pub(crate) async fn remove_match(&self, context: &Context, rule: &str) {
        let _ = self.match_rule(context, "RemoveMatch", rule).await;
    }
}

impl Drop for Bus {
    /// Without [`Bus::close`] the connection still closes, unwaited: a bus
    /// may be dropped on one of the runtime's workers.
    fn drop(&mut self) {
        // Closed already. Otherwise the pump ends with the connection;
        // nothing waits for it.
        if lock(&self.pump).take().is_none() {
            return;
        }
        let connection = self.connection.clone();
        rt::spawn(async move {
            let _ = connection.close().await;
        });
    }
}

/// Property changes of one object (`path`), or of a whole subtree.
pub(crate) fn changes_of(path: &str) -> String {
    properties_rule("path", path)
}

pub(crate) fn changes_below(path: &str) -> String {
    properties_rule("path_namespace", path)
}

fn properties_rule(key: &str, path: &str) -> String {
    format!(
        "type='signal',sender='{SERVICE}',interface='{PROPERTIES}',\
         member='PropertiesChanged',{key}='{path}'"
    )
}

pub(crate) fn devices_added() -> String {
    format!(
        "type='signal',sender='{SERVICE}',interface='{OBJECT_MANAGER}',\
         member='InterfacesAdded',path='/'"
    )
}

fn decode(message: &zbus::Message) -> Option<Signal> {
    let header = message.header();
    if header.message_type() != zbus::message::Type::Signal {
        return None;
    }
    match (header.interface()?.as_str(), header.member()?.as_str()) {
        (PROPERTIES, "PropertiesChanged") => {
            let body = message.body();
            let (interface, properties, _gone): (String, Properties, Vec<String>) =
                body.deserialize().ok()?;
            Some(Signal::Changed {
                path: header.path()?.to_string(),
                interface,
                properties,
            })
        }
        (OBJECT_MANAGER, "InterfacesAdded") => {
            type Added = (OwnedObjectPath, HashMap<OwnedInterfaceName, Properties>);
            let body = message.body();
            let (path, mut interfaces): Added = body.deserialize().ok()?;
            let name = OwnedInterfaceName::try_from(DEVICE).ok()?;
            Some(Signal::DeviceAdded {
                path: path.to_string(),
                properties: interfaces.remove(&name)?,
            })
        }
        _ => None,
    }
}
