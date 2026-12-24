//! Brings up a GATT link to the car.
use std::time::{Duration, Instant};

use super::adapter::{self, Target, POLL};
use super::bus::{self, as_text, Bus, Signals, DEVICE, GATT_CHARACTERISTIC, GATT_SERVICE};
use super::context::Context;
use super::error::Error;
use super::{log, rounded};

const SERVICE_UUID: &str = "00000211-b2d1-43f0-9b88-960cebf8b91e";
const TO_VEHICLE_UUID: &str = "00000212-b2d1-43f0-9b88-960cebf8b91e";
const FROM_VEHICLE_UUID: &str = "00000213-b2d1-43f0-9b88-960cebf8b91e";

/// Retries back off: hammering bluetoothd every 100 ms crashed it.
const RETRY: Duration = Duration::from_millis(500);
const MAX_RETRY: Duration = Duration::from_secs(3);
/// `Discovering` is adapter-wide: another client (the Bluetooth settings
/// page) can keep it on whatever we do, so it is waited for only this long.
const DISCOVERY_STOP_GRACE: Duration = Duration::from_secs(1);
/// `Discovering` can change before the controller settles.
const SETTLE: Duration = Duration::from_millis(150);

/// ATT adds 3 bytes to each write. 23 is the MTU every device supports.
pub(crate) const ATT_HEADER: usize = 3;
pub(crate) const MIN_MTU: usize = 23;
const MAX_MTU: usize = 512 + ATT_HEADER;

/// An established link: notifications are on and `signals` gets them.
pub(crate) struct Established {
    pub(crate) device: String,
    /// The characteristic we write to, and the one the car notifies on.
    pub(crate) to_vehicle: String,
    pub(crate) from_vehicle: String,
    pub(crate) signals: Signals,
    /// Bytes per write.
    pub(crate) block: usize,
}

/// Connects to `target`, or scans for `beacon` first. Link and scan failures
/// are retried until the context ends.
pub(crate) async fn connect(
    bus: &Bus,
    context: &Context,
    beacon: &str,
    target: Option<Target>,
) -> Result<Established, Error> {
    let started = Instant::now();
    let mut retry = crate::backoff::Backoff::new(RETRY, MAX_RETRY);
    let mut attempts = 0;
    loop {
        attempts += 1;
        let attempt_started = Instant::now();
        let (error, retryable) = match attempt(bus, context, beacon, target.clone()).await {
            Ok(established) => {
                log!(
                    "connect ready attempts={attempts} elapsed={:?}",
                    rounded(started.elapsed())
                );
                return Ok(established);
            }
            Err(failure) => failure,
        };
        log!(
            "connect attempt={attempts} duration={:?} retry={retryable}: {error}",
            rounded(attempt_started.elapsed())
        );
        if !retryable || error.is_adapter_failure() {
            return Err(error);
        }
        if let Err(ended) = context.sleep(retry.next_delay()).await {
            log!(
                "connect deadline attempts={attempts} elapsed={:?}",
                rounded(started.elapsed())
            );
            return Err(match (ended, error) {
                (Error::TimedOut, error) if error != Error::TimedOut => {
                    Error::LastBeforeDeadline(error.to_string())
                }
                (ended, _) => ended,
            });
        }
    }
}

/// One attempt; a failure says whether another may follow.
async fn attempt(
    bus: &Bus,
    context: &Context,
    beacon: &str,
    target: Option<Target>,
) -> Result<Established, (Error, bool)> {
    let again = |error| (error, true);
    let target = match target {
        Some(target) => target,
        None => adapter::scan(bus, context, beacon).await.map_err(again)?,
    };
    let device = target.path.as_str();
    if target.linked {
        // The watcher has handed the link over: from here on it is ours to
        // end. Stopped or failed while checking it, it may still be up.
        let up = match bus.connected(context, device).await {
            Ok(up) => up,
            Err(error) => {
                log!("connect adopting auto-connected link: check failed: {error}");
                abort(bus, device).await;
                return Err((error, false));
            }
        };
        log!("connect adopting auto-connected link: connected={up}");
        if !up {
            // A Device1.Connect now would compete with the ConnectDevice
            // bluetoothd may still run for the car, and fail with
            // Input/output error until the deadline (field log, 0.4.0-5).
            // The watcher brings the link back.
            return Err((Error::LinkLost, false));
        }
        // No Device1.Connect either: a second one fails with InProgress
        // while the watcher's is in flight (field log, 0.4.0-2).
    } else {
        let adapter = adapter::find(bus, context)
            .await
            .map_err(|error| (error, false))?;
        make_link(bus, context, &adapter, device)
            .await
            .map_err(again)?;
    }
    log!("connect link up; waiting for ServicesResolved");
    if let Err(error) = services_resolved(bus, context, device).await {
        log_state(bus, device).await;
        abort(bus, device).await;
        // The watcher brings a dropped link back sooner than a retry here.
        let retryable = error != Error::LinkLost;
        return Err((error, retryable));
    }
    log!("connect services resolved; finding GATT characteristics");
    match open_characteristics(bus, context, device).await {
        Ok(established) => Ok(established),
        Err(error) => {
            abort(bus, device).await;
            Err(again(error))
        }
    }
}

async fn make_link(bus: &Bus, context: &Context, adapter: &str, device: &str) -> Result<(), Error> {
    if !bus.objects(context).await?.contains_key(device) {
        return Err(Error::Other(format!(
            "bluez: device {device} not found after scan"
        )));
    }
    // Connecting while the scanner runs is cancelled by the adapter
    // (le-connection-abort-by-local).
    let grace = Instant::now() + DISCOVERY_STOP_GRACE;
    while adapter::is_discovering(bus, context, adapter).await? {
        if Instant::now() > grace {
            log!("connect proceeding while another client keeps discovery active");
            break;
        }
        context.sleep(POLL / 2).await?;
    }
    // The end of an old link must not take the new one down.
    if bus.connected(context, device).await == Ok(true) {
        abort(bus, device).await;
        while bus.connected(context, device).await? {
            context.sleep(POLL / 2).await?;
        }
    }
    context.sleep(SETTLE).await?;
    log!("connect Device1.Connect begin");
    if let Err(error) = bus.call(context, device, DEVICE, "Connect", &()).await {
        abort(bus, device).await;
        return Err(error.during("bluez: connect to vehicle"));
    }
    Ok(())
}

/// Ends a pending or partial connection. `BlueZ` often keeps the kernel's
/// attempt going after the D-Bus call timed out, and the next one then fails.
pub(crate) async fn abort(bus: &Bus, device: &str) {
    let started = Instant::now();
    let context = Context::timeout(Duration::from_secs(2));
    let result = bus.call(&context, device, DEVICE, "Disconnect", &()).await;
    log!(
        "connect cleanup Disconnect duration={:?} error={}",
        rounded(started.elapsed()),
        result.map_or_else(|error| error.to_string(), |_| String::new())
    );
}

/// The car's GATT objects exist once its services are resolved.
async fn services_resolved(bus: &Bus, context: &Context, device: &str) -> Result<(), Error> {
    let started = Instant::now();
    let mut progress = started;
    let mut polls = 0;
    loop {
        let resolved = bus
            .get_bool(context, device, DEVICE, "ServicesResolved")
            .await
            .map_err(|error| error.during("bluez: read ServicesResolved"))?;
        polls += 1;
        if resolved {
            log!(
                "connect services wait complete elapsed={:?} polls={polls}",
                rounded(started.elapsed())
            );
            return Ok(());
        }
        // The link was up when the wait began. Waiting out the deadline on a
        // dead one left the phone idle for 90 s with the driver at the car
        // (field log, 0.4.0-3).
        let connected = bus.connected(context, device).await;
        if connected == Ok(false) {
            log!(
                "connect services wait: link dropped elapsed={:?} polls={polls}",
                rounded(started.elapsed())
            );
            return Err(Error::LinkLost);
        }
        if progress.elapsed() >= Duration::from_secs(3) {
            progress = Instant::now();
            log!(
                "connect services pending elapsed={:?} polls={polls} connected={connected:?}",
                rounded(started.elapsed())
            );
        }
        context.sleep(POLL).await?;
    }
}

/// The failed connect's context has usually ended: tell a missing link from
/// an unresponsive bluetoothd with a fresh one.
async fn log_state(bus: &Bus, device: &str) {
    let context = Context::timeout(Duration::from_secs(1));
    for name in ["Connected", "ServicesResolved"] {
        let value = bus.get_bool(&context, device, DEVICE, name).await;
        log!("connect services wait failed {name}={value:?}");
    }
}

/// Finds the car's characteristics and turns notifications on.
async fn open_characteristics(
    bus: &Bus,
    context: &Context,
    device: &str,
) -> Result<Established, Error> {
    let (to_vehicle, from_vehicle) = find_characteristics(bus, context, device).await?;
    let rules = link_rules(device, &from_vehicle);
    let mut added = 0;
    let mut result = Ok(());
    for rule in &rules {
        result = bus.add_match(context, rule).await;
        if result.is_err() {
            break;
        }
        added += 1;
    }
    // Subscribed before the car can send anything, and after the old link
    // was cleaned up, so none of its signals end up here.
    let signals = bus.subscribe();
    if result.is_ok() {
        result = bus
            .call(
                context,
                &from_vehicle,
                GATT_CHARACTERISTIC,
                "StartNotify",
                &(),
            )
            .await
            .map(drop)
            .map_err(|error| error.during("bluez: subscribe to vehicle RX characteristic"));
    }
    let mtu = match result {
        Ok(()) => read_mtu(bus, context, &to_vehicle).await,
        Err(error) => Err(error),
    };
    let mtu = match mtu {
        Ok(mtu) => mtu,
        Err(error) => {
            remove_rules(bus, &rules[..added]).await;
            return Err(error);
        }
    };
    Ok(Established {
        device: device.into(),
        to_vehicle,
        from_vehicle,
        signals,
        block: mtu - ATT_HEADER,
    })
}

/// The link's MTU. Older `BlueZ` does not tell: any failure but the end of the
/// operation means the largest, and `link::write` finds out if that is wrong.
async fn read_mtu(bus: &Bus, context: &Context, to_vehicle: &str) -> Result<usize, Error> {
    let read = bus
        .get(context, to_vehicle, GATT_CHARACTERISTIC, "MTU")
        .await;
    context.check()?;
    Ok(read
        .ok()
        .and_then(|value| u16::try_from(value).ok())
        .map(usize::from)
        .filter(|mtu| *mtu >= MIN_MTU)
        .unwrap_or(MAX_MTU))
}

/// Takes back [`link_rules`].
pub(crate) async fn remove_rules(bus: &Bus, rules: &[String]) {
    let context = Context::timeout(Duration::from_secs(2));
    for rule in rules {
        bus.remove_match(&context, rule).await;
    }
}

/// The signals a link needs: what the car sends, and the link's end.
pub(crate) fn link_rules(device: &str, from_vehicle: &str) -> [String; 2] {
    [bus::changes_of(from_vehicle), bus::changes_of(device)]
}

/// Only below the device: with two cars nearby, the UUIDs alone could pair
/// one car's characteristic with the other's.
async fn find_characteristics(
    bus: &Bus,
    context: &Context,
    device: &str,
) -> Result<(String, String), Error> {
    let below = format!("{device}/");
    let (mut service, mut to_vehicle, mut from_vehicle) = (false, None, None);
    for (path, interfaces) in bus.objects(context).await? {
        if !path.starts_with(&below) {
            continue;
        }
        let is = |interface: &str, uuid: &str| {
            interfaces
                .get(interface)
                .and_then(|properties| as_text(properties, "UUID"))
                .is_some_and(|found| found.eq_ignore_ascii_case(uuid))
        };
        if is(GATT_SERVICE, SERVICE_UUID) {
            service = true;
        } else if is(GATT_CHARACTERISTIC, TO_VEHICLE_UUID) {
            to_vehicle = Some(path);
        } else if is(GATT_CHARACTERISTIC, FROM_VEHICLE_UUID) {
            from_vehicle = Some(path);
        }
    }
    if !service {
        return Err(Error::Other("bluez: vehicle service not found".into()));
    }
    to_vehicle
        .zip(from_vehicle)
        .ok_or_else(|| Error::Other("bluez: vehicle characteristics not found".into()))
}
