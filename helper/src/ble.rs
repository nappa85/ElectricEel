//! A session with the car: the Go library's protocol over Rust's radio.
//!
//! The operations that need the radio run in [`crate::bluez`]; the others go
//! to the Go library ([`tesla_ble::Session`]), which sends and receives
//! through the link the radio keeps.
use std::sync::Arc;
use std::time::Duration;

use crate::ids::BtAddress;
use crate::tesla_ble::{self, Error, Library, Observation, Operation, Outcome};

pub(crate) struct Session {
    // `close` ends the radio (its link and watcher report to the protocol)
    // before the protocol session is dropped; dropping alone does not wait.
    radio: Radio,
    protocol: Arc<tesla_ble::Session>,
}

enum Radio {
    #[cfg(feature = "runtime")]
    Bluez(Box<crate::bluez::Radio>),
    /// The test library answers the radio's operations too.
    #[cfg(test)]
    Scripted,
    /// Built without D-Bus.
    #[cfg(not(feature = "runtime"))]
    None,
}

/// Builds a session's radio: tests put the fake bluetoothd behind it.
#[cfg(all(test, feature = "runtime"))]
pub(crate) type MakeRadio = Arc<
    dyn Fn(Arc<tesla_ble::Session>, &str, Option<BtAddress>) -> crate::bluez::Radio + Send + Sync,
>;

impl Session {
    /// Does not touch Bluetooth yet.
    pub(crate) fn new(
        library: Arc<Library>,
        vin: &str,
        private_scalar: &[u8; 32],
        saved: Option<BtAddress>,
    ) -> Result<Self, Error> {
        #[cfg(test)]
        let scripted = library.is_fake();
        let protocol = Arc::new(tesla_ble::Session::new(library, vin, private_scalar)?);
        #[cfg(feature = "runtime")]
        let radio = Radio::Bluez(Box::new(crate::bluez::Radio::new(
            Arc::clone(&protocol),
            vin,
            saved,
        )));
        #[cfg(not(feature = "runtime"))]
        let radio = {
            let _ = saved;
            Radio::None
        };
        #[cfg(test)]
        let radio = if scripted { Radio::Scripted } else { radio };
        Ok(Self { radio, protocol })
    }

    /// A session over the library given, with the radio `make` builds.
    #[cfg(all(test, feature = "runtime"))]
    pub(crate) fn with_radio(
        library: Arc<Library>,
        vin: &str,
        private_scalar: &[u8; 32],
        saved: Option<BtAddress>,
        make: &MakeRadio,
    ) -> Result<Self, Error> {
        let protocol = Arc::new(tesla_ble::Session::new(library, vin, private_scalar)?);
        let radio = Radio::Bluez(Box::new(make(Arc::clone(&protocol), vin, saved)));
        Ok(Self { radio, protocol })
    }

    #[cfg(all(test, feature = "runtime"))]
    pub(crate) fn bluez(&self) -> Option<&crate::bluez::Radio> {
        match &self.radio {
            Radio::Bluez(radio) => Some(radio),
            Radio::Scripted => None,
        }
    }

    /// The protocol session, for a link the radio does not carry (an
    /// internet link, `fleet::serve_link`).
    #[cfg(feature = "runtime")]
    pub(crate) fn protocol(&self) -> Arc<tesla_ble::Session> {
        Arc::clone(&self.protocol)
    }

    /// Links the radio reported lost (`ObservationKind::Disconnected`).
    #[cfg(test)]
    pub(crate) fn link_losses(&self) -> u64 {
        self.protocol.link_losses()
    }

    pub(crate) async fn execute(
        &self,
        operation: Operation,
        timeout: Duration,
    ) -> Result<Outcome, Error> {
        match &self.radio {
            #[cfg(feature = "runtime")]
            Radio::Bluez(radio) => radio.execute(operation, timeout).await,
            #[cfg(test)]
            Radio::Scripted => self.protocol.execute(operation, timeout).await,
            #[cfg(not(feature = "runtime"))]
            Radio::None => self.protocol.execute(operation, timeout).await,
        }
    }

    /// Non-blocking. [`Session::close`] then waits for the radio to end.
    pub(crate) fn stop(&self) {
        match &self.radio {
            #[cfg(feature = "runtime")]
            Radio::Bluez(radio) => radio.stop(),
            #[cfg(any(test, not(feature = "runtime")))]
            _ => {}
        }
        self.protocol.stop();
    }

    /// Ends the radio and waits for its cleanup (the car disconnected), so
    /// that dropping the session afterwards destroys Go's on the caller's
    /// thread: nothing of the radio holds it any more.
    #[cfg_attr(
        not(feature = "runtime"),
        allow(clippy::unused_async, clippy::unused_async_trait_impl)
    )]
    pub(crate) async fn close(&self) {
        match &self.radio {
            #[cfg(feature = "runtime")]
            Radio::Bluez(radio) => radio.close().await,
            #[cfg(any(test, not(feature = "runtime")))]
            _ => {}
        }
    }

    pub(crate) fn cancel_operations(&self) {
        match &self.radio {
            #[cfg(feature = "runtime")]
            Radio::Bluez(radio) => radio.cancel_operation(),
            #[cfg(any(test, not(feature = "runtime")))]
            _ => {}
        }
        self.protocol.cancel_operations();
    }

    pub(crate) fn poll_observation(&self) -> Option<Observation> {
        self.protocol.poll_observation()
    }

    pub(crate) async fn wait_observation(&self) {
        self.protocol.wait_observation().await;
    }

    pub(crate) fn wake_observation(&self) {
        self.protocol.wake_observation();
    }

    pub(crate) async fn diagnostic(&self) -> Result<String, Error> {
        self.protocol.diagnostic().await
    }

    pub(crate) fn poll_diagnostic(&self) -> Option<String> {
        self.protocol.poll_diagnostic()
    }

    pub(crate) fn lost_diagnostics(&self) -> u64 {
        self.protocol.lost_diagnostics()
    }

    pub(crate) fn faulted(&self) -> bool {
        self.protocol.faulted()
    }

    pub(crate) fn stopped(&self) -> bool {
        self.protocol.stopped()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop();
    }
}
