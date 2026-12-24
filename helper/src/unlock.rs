//! Tells when the phone is unlocked, for an app started before that.
//!
//! The key storage asks to allow access once per boot. An app started
//! right after the boot cannot show that prompt yet, so it is shown after the
//! first unlock instead. Nothing runs once that has happened.
use std::time::Duration;

use tokio_stream::StreamExt;

use crate::dbus::{MCE_REQUEST_INTERFACE, MCE_REQUEST_PATH, MCE_SERVICE, MCE_SIGNAL_INTERFACE};
use crate::rt;
/// Lets the lock screen go away before a prompt appears.
const SETTLE: Duration = Duration::from_secs(1);

/// Waits, when dropped, until the watch has ended (on any thread, see
/// `rt::StoppedOnDrop`).
pub(crate) struct UnlockWatch {
    _task: rt::StoppedOnDrop,
}

impl UnlockWatch {
    /// Calls `unlocked` once, at the next unlock. Never if the phone is
    /// unlocked now: the user has seen the prompt then. `unlocked` runs on
    /// one of the runtime's workers, so it must not block.
    pub(crate) fn start(unlocked: impl FnOnce() + Send + 'static) -> Self {
        Self::at_address(None, unlocked)
    }

    fn at_address(address: Option<String>, unlocked: impl FnOnce() + Send + 'static) -> Self {
        let task = rt::StoppedOnDrop::spawn(|stopped| async move {
            let outcome = stopped
                .run_until_cancelled(next_unlock(address.as_deref()))
                .await
                .unwrap_or(Ok(false));
            match outcome {
                Ok(true) => unlocked(),
                Ok(false) => {}
                Err(error) => {
                    crate::keylog::log("core", &format!("cannot see the phone unlock: {error}"));
                }
            }
        });
        Self { _task: task }
    }
}

/// Waits for the phone to be unlocked; false if it is already.
async fn next_unlock(address: Option<&str>) -> zbus::Result<bool> {
    let connection = crate::dbus::builder(address).build().await?;
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(MCE_SERVICE)
        .interface(MCE_SIGNAL_INTERFACE)
        .member("tklock_mode_ind")
        .build()?;
    let mut changes = zbus::MessageStream::for_match_rule(rule, &connection, None).await?;
    // After subscribing, so an unlock in between is not missed. Right after
    // a boot MCE may not answer yet: then the phone is locked.
    if is_unlocked(&connection).await {
        return Ok(false);
    }
    crate::keylog::log(
        "core",
        "key storage is locked; asking after the phone unlock",
    );
    while let Some(message) = changes.next().await {
        if message?.body().deserialize::<String>()? != "unlocked" {
            continue;
        }
        tokio::time::sleep(SETTLE).await;
        if is_unlocked(&connection).await {
            return Ok(true);
        }
    }
    Err(zbus::Error::Failure("the D-Bus connection closed".into()))
}

async fn is_unlocked(connection: &zbus::Connection) -> bool {
    let mode = connection
        .call_method(
            Some(MCE_SERVICE),
            MCE_REQUEST_PATH,
            Some(MCE_REQUEST_INTERFACE),
            "get_tklock_mode",
            &(),
        )
        .await
        .and_then(|reply| reply.body().deserialize::<String>());
    mode.is_ok_and(|mode| mode == "unlocked")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dbus::PrivateBus;
    use std::sync::{mpsc, Arc, Mutex};
    use std::thread;

    struct Phone {
        bus: PrivateBus,
        connection: zbus::Connection,
        mode: Arc<Mutex<&'static str>>,
    }

    impl Phone {
        fn new(mode: &'static str) -> Self {
            let bus = PrivateBus::start();
            let connection = rt::block_on(
                zbus::connection::Builder::address(bus.address.as_str())
                    .name(MCE_SERVICE)
                    .build(),
            )
            .unwrap();
            let mode = Arc::new(Mutex::new(mode));
            let (server, current) = (connection.clone(), Arc::clone(&mode));
            // Before `new` returns: a stream misses what came before it.
            let mut calls = zbus::MessageStream::from(&server);
            thread::spawn(move || {
                rt::block_on(async {
                    while let Some(Ok(call)) = calls.next().await {
                        if call.message_type() == zbus::message::Type::MethodCall {
                            let mode = *current.lock().unwrap();
                            let _ = server.reply(&call.header(), &mode).await;
                        }
                    }
                });
            });
            Self {
                bus,
                connection,
                mode,
            }
        }

        fn becomes(&self, mode: &'static str) {
            *self.mode.lock().unwrap() = mode;
            rt::block_on(self.connection.emit_signal(
                None::<&str>,
                crate::dbus::MCE_SIGNAL_PATH,
                MCE_SIGNAL_INTERFACE,
                "tklock_mode_ind",
                &mode,
            ))
            .unwrap();
        }

        fn watch(&self) -> (UnlockWatch, mpsc::Receiver<()>) {
            let (sender, unlocked) = mpsc::channel();
            let watch = UnlockWatch::at_address(Some(self.bus.address.clone()), move || {
                sender.send(()).unwrap();
            });
            (watch, unlocked)
        }
    }

    #[test]
    fn reports_the_first_unlock_only() {
        let phone = Phone::new("locked");
        let (_watch, unlocked) = phone.watch();
        thread::sleep(Duration::from_millis(300));
        // Locked again before the prompt could appear: wait for the next.
        phone.becomes("unlocked");
        phone.becomes("locked");
        assert!(unlocked.recv_timeout(2 * SETTLE).is_err());
        phone.becomes("unlocked");
        unlocked.recv_timeout(5 * SETTLE).unwrap();
        assert_eq!(
            unlocked.recv(),
            Err(mpsc::RecvError),
            "it is over after one"
        );
    }

    #[test]
    fn an_unlocked_phone_is_not_watched() {
        let phone = Phone::new("unlocked");
        let (_watch, unlocked) = phone.watch();
        assert_eq!(unlocked.recv(), Err(mpsc::RecvError));
    }

    #[test]
    fn stops_at_once() {
        let phone = Phone::new("locked");
        let (watch, unlocked) = phone.watch();
        drop(watch);
        assert_eq!(unlocked.recv(), Err(mpsc::RecvError));
    }
}
