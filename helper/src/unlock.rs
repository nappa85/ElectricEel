//! Tells when the phone is unlocked, for an app started before that.
//!
//! The key storage asks to allow access once per boot. An app started
//! right after the boot cannot show that prompt yet, so it is shown after the
//! first unlock instead. Nothing runs once that has happened.
use std::thread::{self, JoinHandle};
use std::time::Duration;

use futures_lite::StreamExt;

const SERVICE: &str = "com.nokia.mce";
/// Lets the lock screen go away before a prompt appears.
const SETTLE: Duration = Duration::from_secs(1);

pub(crate) struct UnlockWatch {
    /// Closed to stop watching.
    quit: async_channel::Sender<()>,
    thread: Option<JoinHandle<()>>,
}

impl UnlockWatch {
    /// Calls `unlocked` once, at the next unlock. Never if the phone is
    /// unlocked now: the user has seen the prompt then.
    pub(crate) fn start(unlocked: impl FnOnce() + Send + 'static) -> Self {
        Self::at_address(None, unlocked)
    }

    fn at_address(address: Option<String>, unlocked: impl FnOnce() + Send + 'static) -> Self {
        let (quit, stopped) = async_channel::bounded::<()>(1);
        let thread = thread::spawn(move || {
            // Outside `zbus::block_on`, so zbus drives the connection itself.
            let outcome = async_io::block_on(futures_lite::future::or(
                async {
                    let _ = stopped.recv().await;
                    Ok(false)
                },
                next_unlock(address.as_deref()),
            ));
            match outcome {
                Ok(true) => unlocked(),
                Ok(false) => {}
                Err(error) => {
                    crate::keylog::log("core", &format!("cannot see the phone unlock: {error}"));
                }
            }
        });
        Self {
            quit,
            thread: Some(thread),
        }
    }
}

impl Drop for UnlockWatch {
    fn drop(&mut self) {
        self.quit.close();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Waits for the phone to be unlocked; false if it is already.
async fn next_unlock(address: Option<&str>) -> zbus::Result<bool> {
    let connection = crate::dbus::builder(address).build().await?;
    let rule = zbus::MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(SERVICE)
        .interface("com.nokia.mce.signal")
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
        async_io::Timer::after(SETTLE).await;
        if is_unlocked(&connection).await {
            return Ok(true);
        }
    }
    Err(zbus::Error::Failure("the D-Bus connection closed".into()))
}

async fn is_unlocked(connection: &zbus::Connection) -> bool {
    let mode = connection
        .call_method(
            Some(SERVICE),
            "/com/nokia/mce/request",
            Some("com.nokia.mce.request"),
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

    struct Phone {
        bus: PrivateBus,
        connection: zbus::Connection,
        mode: Arc<Mutex<&'static str>>,
    }

    impl Phone {
        fn new(mode: &'static str) -> Self {
            let bus = PrivateBus::start();
            let connection = futures_lite::future::block_on(
                zbus::connection::Builder::address(bus.address.as_str())
                    .name(SERVICE)
                    .build(),
            )
            .unwrap();
            let mode = Arc::new(Mutex::new(mode));
            let (server, current) = (connection.clone(), Arc::clone(&mode));
            thread::spawn(move || {
                futures_lite::future::block_on(async {
                    let mut calls = zbus::MessageStream::from(&server);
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
            futures_lite::future::block_on(self.connection.emit_signal(
                None::<&str>,
                "/com/nokia/mce/signal",
                "com.nokia.mce.signal",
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
