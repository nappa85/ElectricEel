//! The Bluetooth controller, discovery and the car's beacon.
use std::collections::HashMap;
use std::time::{Duration, Instant};

use zbus::Variant;

use super::bus::{as_bool, as_rssi, as_text, Bus, Objects, Properties, ADAPTER, DEVICE};
use super::context::Context;
use super::error::Error;
use super::{log, rounded};

/// For one-shot scans and GATT setup only: while the car is away the watcher
/// waits for signals instead.
pub(crate) const POLL: Duration = Duration::from_millis(100);

/// A car to connect to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    /// Its `Device1` object path.
    pub(crate) path: String,
    /// The watcher's pending connection already brought the link up: connect
    /// adopts it instead of making a new one.
    pub(crate) linked: bool,
}

/// The local name the car advertises: "S" + hex(sha1(vin)[..8]) + "C", as in
/// Tesla's `pkg/connector/ble.VehicleLocalName`.
pub(crate) fn beacon_name(vin: &str) -> String {
    use sha1::Digest;
    use std::fmt::Write;
    let digest = sha1::Sha1::digest(vin.as_bytes());
    let mut name = String::from("S");
    for byte in &digest[..8] {
        let _ = write!(name, "{byte:02x}");
    }
    name.push('C');
    name
}

/// The name in `properties` to compare with `want`: the alias counts too,
/// since `BlueZ` may know the car under either.
pub(crate) fn advertises(properties: &Properties, want: &str) -> bool {
    as_text(properties, "Name") == Some(want) || as_text(properties, "Alias") == Some(want)
}

pub(crate) fn device_prefix(adapter: &str) -> String {
    format!("{adapter}/dev_")
}

/// The first powered controller by path, else the first one. An unpowered
/// extra controller picked at random made scanning fail now and then.
pub(crate) async fn find(bus: &Bus, context: &Context) -> Result<String, Error> {
    let objects = bus.objects(context).await?;
    let mut adapters: Vec<(bool, String)> = objects
        .into_iter()
        .filter_map(|(path, mut interfaces)| {
            let properties = interfaces.remove(ADAPTER)?;
            Some((as_bool(&properties, "Powered") != Some(true), path))
        })
        .collect();
    adapters.sort();
    let (_, path) = adapters.into_iter().next().ok_or(Error::NoAdapter)?;
    Ok(path)
}

pub(crate) async fn ensure_powered(
    bus: &Bus,
    context: &Context,
    adapter: &str,
) -> Result<(), Error> {
    let powered = || bus.get_bool(context, adapter, ADAPTER, "Powered");
    if powered()
        .await
        .map_err(|error| error.during("bluez: read adapter Powered"))?
    {
        return Ok(());
    }
    let Err(error) = bus
        .set_bool(context, adapter, ADAPTER, "Powered", true)
        .await
    else {
        return Ok(());
    };
    // Sailfish often denies this write (ConnMan owns the radio's power), but
    // the adapter may be coming up already.
    if powered().await == Ok(true) {
        return Ok(());
    }
    Err(match error {
        ended @ (Error::Cancelled | Error::TimedOut) => ended,
        other => Error::BluetoothOff(other.to_string()),
    })
}

pub(crate) async fn is_discovering(
    bus: &Bus,
    context: &Context,
    adapter: &str,
) -> Result<bool, Error> {
    bus.get_bool(context, adapter, ADAPTER, "Discovering")
        .await
        .map_err(|error| error.during("bluez: read adapter Discovering"))
}

/// Starts a discovery session of this client. LE only: that is where the car
/// is. `DuplicateData` makes `BlueZ` report every advertisement instead of
/// leaving a stale RSSI on the device. The filter is best effort: an
/// unfiltered scan finds the car too.
pub(crate) async fn start_discovery(
    bus: &Bus,
    context: &Context,
    adapter: &str,
) -> Result<(), Error> {
    let filter = HashMap::from([
        ("Transport", Variant::from("le")),
        ("DuplicateData", Variant::from(true)),
    ]);
    let _ = bus
        .call(context, adapter, ADAPTER, "SetDiscoveryFilter", &(filter,))
        .await;
    match bus
        .call(context, adapter, ADAPTER, "StartDiscovery", &())
        .await
    {
        // This client's session is running already.
        Err(error) if error.is("org.bluez.Error.InProgress") => Ok(()),
        result => result
            .map(drop)
            .map_err(|error| error.during("bluez: start discovery")),
    }
}

/// Ends this client's discovery session; another client's keeps running.
pub(crate) async fn stop_discovery(bus: &Bus, adapter: &str) {
    let context = Context::timeout(Duration::from_secs(2));
    if let Err(error) = bus
        .call(&context, adapter, ADAPTER, "StopDiscovery", &())
        .await
    {
        log!("stop discovery failed adapter={adapter}: {error}");
    }
}

/// The car in `objects`: its path and RSSI. `BlueZ` keeps devices after they
/// stop advertising, but without an RSSI.
pub(crate) fn find_beacon(
    objects: &Objects,
    adapter: &str,
    name: &str,
) -> Option<(String, Option<i16>)> {
    let prefix = device_prefix(adapter);
    objects.iter().find_map(|(path, interfaces)| {
        let device = interfaces.get(DEVICE)?;
        (path.starts_with(&prefix) && advertises(device, name))
            .then(|| (path.clone(), as_rssi(device)))
    })
}

/// Looks for the car's beacon until it is heard.
pub(crate) async fn scan(bus: &Bus, context: &Context, name: &str) -> Result<Target, Error> {
    let started = Instant::now();
    let adapter = find(bus, context).await?;
    ensure_powered(bus, context, &adapter).await?;
    start_discovery(bus, context, &adapter).await?;
    log!("scan started adapter={adapter}");
    let mut polls = 0;
    let result = loop {
        polls += 1;
        let objects = match bus.objects(context).await {
            Ok(objects) => objects,
            Err(error) => break Err(error),
        };
        if let Some((path, Some(rssi))) = find_beacon(&objects, &adapter, name) {
            log!(
                "scan found beacon after={:?} polls={polls} rssi={rssi}",
                rounded(started.elapsed())
            );
            break Ok(Target {
                path,
                linked: false,
            });
        }
        if let Err(error) = context.sleep(POLL).await {
            break Err(error);
        }
    };
    if let Err(error) = &result {
        log!(
            "scan ended after={:?} polls={polls}: {error}",
            rounded(started.elapsed())
        );
    }
    stop_discovery(bus, &adapter).await;
    result
}
