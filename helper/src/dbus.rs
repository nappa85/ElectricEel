//! Which D-Bus daemon to talk to, and the names of MCE's on it.

/// MCE, Sailfish's mode control (CPU lease, lock screen).
pub(crate) const MCE_SERVICE: &str = "com.nokia.mce";
pub(crate) const MCE_REQUEST_PATH: &str = "/com/nokia/mce/request";
pub(crate) const MCE_REQUEST_INTERFACE: &str = "com.nokia.mce.request";
/// Where MCE sends its signals from; the tests' fake MCE does too.
#[cfg(test)]
pub(crate) const MCE_SIGNAL_PATH: &str = "/com/nokia/mce/signal";
pub(crate) const MCE_SIGNAL_INTERFACE: &str = "com.nokia.mce.signal";

/// The system bus, or the daemon at `address` in tests.
pub(crate) fn builder(address: Option<&str>) -> zbus::connection::Builder<'_> {
    address.map_or_else(
        zbus::connection::Builder::system,
        zbus::connection::Builder::address,
    )
}

/// A D-Bus daemon of the test's own, until dropped.
#[cfg(test)]
pub(crate) struct PrivateBus {
    daemon: std::process::Child,
    pub(crate) address: String,
}

#[cfg(test)]
impl PrivateBus {
    pub(crate) fn start() -> Self {
        use std::io::{BufRead, BufReader};
        let daemon = std::process::Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("dbus-daemon installed for integration test");
        let mut bus = Self {
            daemon,
            address: String::new(),
        };
        let output = bus.daemon.stdout.take().unwrap();
        BufReader::new(output).read_line(&mut bus.address).unwrap();
        bus.address.truncate(bus.address.trim_end().len());
        bus
    }
}

#[cfg(test)]
impl Drop for PrivateBus {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}
