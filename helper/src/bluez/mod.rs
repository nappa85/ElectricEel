//! The car's Bluetooth link over `BlueZ`'s `org.bluez` D-Bus interface.
//!
//! The radio stays owned by the OS Bluetooth stack: raw HCI access would need
//! the whole adapter and drop every other connection on the phone (an audio
//! stream, for example).
//!
//! - [`bus`]: the system-bus connection, calls, properties and signals;
//! - [`adapter`]: the controller, discovery and the car's beacon;
//! - [`watcher`]: waits for the car while it is away;
//! - [`connect`]: brings a GATT link up;
//! - [`link`]: carries messages over it;
//! - [`radio`]: what `ble::Session` drives.
//!
//! Tesla's protocol (session crypto, commands) stays in the Go library, which
//! exchanges whole messages with [`link`] (`docs/tesla-ble-abi.md`).

mod adapter;
mod bus;
mod connect;
mod context;
mod error;
mod link;
mod radio;
mod watcher;

#[cfg(test)]
mod fake;
#[cfg(test)]
mod replay_tests;
#[cfg(test)]
mod tests;

pub(crate) use radio::Radio;

/// Writes a line of the phone-key log. Device paths are redacted there.
macro_rules! log {
    ($($arg:tt)*) => { crate::keylog::log("ble", &format!($($arg)*)) };
}
use log;

/// Milliseconds precision, as in "1.234s": enough to read a field log.
fn rounded(duration: std::time::Duration) -> std::time::Duration {
    std::time::Duration::from_millis(u64::try_from(duration.as_millis()).unwrap_or(u64::MAX))
}
