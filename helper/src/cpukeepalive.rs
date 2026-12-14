//! MCE lease renewal on a Rust-owned thread, independent of UI and BLE work.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::core::Core;

const ID: &str = "harbour-electric-eel-phone-key";
const RETRY: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

pub(crate) struct CpuKeepAlive {
    quit: Arc<AtomicBool>,
    wakeup: Arc<(Mutex<u64>, Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl CpuKeepAlive {
    pub(crate) fn new(core: Arc<Core>) -> Self {
        Self::at_address(core, None)
    }

    fn at_address(core: Arc<Core>, address: Option<String>) -> Self {
        let quit = Arc::new(AtomicBool::new(false));
        let wakeup = Arc::clone(&core.keepalive_wakeup);
        let worker_quit = Arc::clone(&quit);
        let thread = thread::spawn(move || renew(&core, &worker_quit, address.as_deref()));
        Self {
            quit,
            wakeup,
            thread: Some(thread),
        }
    }
}

impl Drop for CpuKeepAlive {
    fn drop(&mut self) {
        let mut generation = self
            .wakeup
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.quit.store(true, Ordering::SeqCst);
        *generation = generation.wrapping_add(1);
        self.wakeup.1.notify_all();
        drop(generation);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn interval(period: i32) -> Result<Duration, String> {
    let seconds = u64::try_from(period)
        .ok()
        .filter(|p| *p > 0)
        .ok_or_else(|| "invalid period reply".to_string())?;
    Ok(Duration::from_millis((seconds * 500).clamp(100, 15_000)))
}

/// Connects to the system bus, or to `address` in tests. zbus runs the
/// connection on the runtime of the thread that calls `zbus::block_on`, so
/// the lease thread must make every call on it. Between calls nothing drives
/// the connection, which a pure client does not need: its socket stays open,
/// and with it MCE's lease.
fn connect(address: Option<&str>) -> zbus::Result<zbus::Connection> {
    let builder = address.map_or_else(
        zbus::connection::Builder::system,
        zbus::connection::Builder::address,
    );
    zbus::block_on(builder.method_timeout(RETRY).build())
}

fn call(connection: &zbus::Connection, method: &str) -> Result<zbus::Message, String> {
    zbus::block_on(connection.call_method(
        Some("com.nokia.mce"),
        "/com/nokia/mce/request",
        Some("com.nokia.mce.request"),
        method,
        &(ID,),
    ))
    .map_err(|e| e.to_string())
}

fn hold(connection: &zbus::Connection, method: &str) -> Result<(), String> {
    let accepted: bool = call(connection, method)?
        .body()
        .deserialize()
        .map_err(|e| e.to_string())?;
    if accepted {
        Ok(())
    } else {
        Err("MCE rejected request".to_string())
    }
}

fn failure(method: &str, error: &str) {
    crate::keylog::log("keepalive", &format!("{method} failed: {error}"));
}

#[allow(clippy::too_many_lines)]
fn renew(core: &Core, quit: &AtomicBool, address: Option<&str>) {
    let mut connection = None;
    let mut requested = false;
    let mut first_hold = true;
    let mut period_known = false;
    let mut delay = RETRY;
    let mut backoff = RETRY;
    let mut next = Instant::now();
    let mut suspends = crate::suspendlog::SuspendLog::new();
    let mut released = false;
    loop {
        suspends.check();
        let guard = core
            .keepalive_wakeup
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if quit.load(Ordering::SeqCst) {
            break;
        }
        let generation = *guard;
        drop(guard);
        // Sleep target: when disabled and idle, wait on the condvar with a
        // long deadline instead of waking 10x/sec; renewals use half the
        // granted period. Assigned fresh in every branch below.
        let mut sleep_for: Duration;
        // Phone key on, the phone may sleep (never, while the car is waited
        // for by address): no lease.
        let wanted = core.cpu_lease_wanted();
        let enabled = core.phone_key_enabled();
        let may_sleep = core.phone_may_sleep();
        let sleeping_allowed = enabled && !wanted;
        if sleeping_allowed != released {
            released = sleeping_allowed;
            let message = if released {
                format!("phone key on without CPU lease (phone_may_sleep={may_sleep})")
            } else if enabled {
                format!("phone key on with CPU lease (phone_may_sleep={may_sleep})")
            } else {
                String::new()
            };
            if !message.is_empty() {
                crate::keylog::log("keepalive", &message);
            }
        }
        if wanted {
            if Instant::now() >= next {
                if connection.is_none() {
                    match connect(address) {
                        Ok(bus) => {
                            connection = Some(bus);
                            backoff = RETRY;
                        }
                        Err(e) => {
                            failure("system bus connect", &e.to_string());
                            // Exponential backoff with cap instead of a 1s
                            // hammer when bluetoothd/MCE is down.
                            next = Instant::now() + backoff;
                            backoff = (backoff * 2).min(MAX_BACKOFF);
                        }
                    }
                }
                if let Some(bus) = &connection {
                    // A period query itself grants a short lease; stop it even
                    // if the subsequent start fails or the mode is disabled.
                    requested = true;
                    if !period_known {
                        let result = call(bus, "req_cpu_keepalive_period").and_then(|reply| {
                            let period: i32 =
                                reply.body().deserialize().map_err(|e| e.to_string())?;
                            interval(period).map(|delay| (period, delay))
                        });
                        match result {
                            Ok((period, granted_delay)) => {
                                delay = granted_delay;
                                period_known = true;
                                backoff = RETRY;
                                crate::keylog::log(
                                    "keepalive",
                                    &format!(
                                        "granted period={period}s renewal={}ms",
                                        delay.as_millis()
                                    ),
                                );
                            }
                            Err(e) => {
                                failure("req_cpu_keepalive_period", &e);
                                next = Instant::now() + backoff;
                                backoff = (backoff * 2).min(MAX_BACKOFF);
                            }
                        }
                    }
                    if period_known || delay != RETRY {
                        match hold(bus, "req_cpu_keepalive_start") {
                            Ok(()) => {
                                if first_hold {
                                    crate::keylog::log("keepalive", "first successful CPU hold");
                                    first_hold = false;
                                }
                                backoff = RETRY;
                                next = Instant::now() + delay;
                            }
                            Err(e) => {
                                failure("req_cpu_keepalive_start", &e);
                                // Reconnect after a lost bus; MCE drops leases when
                                // the sender disconnects. Re-query after reconnect.
                                connection = None;
                                period_known = false;
                                next = Instant::now() + backoff;
                                backoff = (backoff * 2).min(MAX_BACKOFF);
                            }
                        }
                    }
                }
            }
            // Sleep until the next renewal deadline (or quit).
            sleep_for = next.saturating_duration_since(Instant::now());
            if sleep_for.is_zero() {
                sleep_for = RETRY;
            }
        } else if requested {
            if let Some(bus) = &connection {
                if let Err(e) = hold(bus, "req_cpu_keepalive_stop") {
                    failure("req_cpu_keepalive_stop", &e);
                }
            }
            // Disconnect also releases any lease if stop failed.
            connection = None;
            requested = false;
            period_known = false;
            first_hold = true;
            delay = RETRY;
            backoff = RETRY;
            next = Instant::now();
            // Mode changes notify the condvar, so idle can park immediately.
            sleep_for = Duration::from_secs(30);
        } else {
            // Disabled and idle: park on the condvar instead of waking 10x/s.
            // A failed bus connection granted no lease, but its old retry
            // deadline must not delay a later explicit enable either.
            backoff = RETRY;
            next = Instant::now();
            sleep_for = Duration::from_secs(30);
        }
        if released {
            // Only bounds how late after a resume the sleep is logged.
            sleep_for = sleep_for.min(Duration::from_secs(5));
        }
        let guard = core
            .keepalive_wakeup
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if quit.load(Ordering::SeqCst) {
            break;
        }
        // Generation is checked while holding the notifier lock, so a mode
        // change between evaluating it and parking cannot lose its wakeup.
        let _ = core
            .keepalive_wakeup
            .1
            .wait_timeout_while(guard, sleep_for, |current| {
                *current == generation && !quit.load(Ordering::SeqCst)
            });
    }
    if requested {
        if let Some(bus) = &connection {
            if let Err(e) = hold(bus, "req_cpu_keepalive_stop") {
                failure("req_cpu_keepalive_stop", &e);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tesla_ble::fake;
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    use std::sync::mpsc;

    struct Mce {
        calls: mpsc::Sender<(String, String)>,
        starts: usize,
        period: i32,
    }

    #[zbus::interface(name = "com.nokia.mce.request")]
    impl Mce {
        #[zbus(name = "req_cpu_keepalive_period")]
        fn req_cpu_keepalive_period(&self, id: &str) -> i32 {
            self.calls.send(("period".into(), id.into())).unwrap();
            self.period
        }
        #[zbus(name = "req_cpu_keepalive_start")]
        fn req_cpu_keepalive_start(&mut self, id: &str) -> bool {
            self.calls.send(("start".into(), id.into())).unwrap();
            self.starts += 1;
            self.starts > 1
        }
        #[zbus(name = "req_cpu_keepalive_stop")]
        fn req_cpu_keepalive_stop(&self, id: &str) -> bool {
            self.calls.send(("stop".into(), id.into())).unwrap();
            true
        }
    }

    fn wait_for(receiver: &mpsc::Receiver<(String, String)>, method: &str) {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let (call, id) = receiver
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap();
            assert_eq!(id, ID);
            if call == method {
                return;
            }
        }
    }

    /// Waits for `method` while draining presence events, as the runtime's
    /// control loop does on every session wake. The controller reports the
    /// wait-mode change after the state `cpu_lease_wanted` reads, so a
    /// single drain can come too early to wake the lease thread.
    fn wait_for_draining(core: &Core, receiver: &mpsc::Receiver<(String, String)>, method: &str) {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let _ = core.drain_phone_key_event();
            match receiver.recv_timeout(Duration::from_millis(20)) {
                Ok((call, id)) => {
                    assert_eq!(id, ID);
                    if call == method {
                        return;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    assert!(Instant::now() < deadline, "no {method} call");
                }
                Err(error) => panic!("{error}"),
            }
        }
    }

    #[test]
    fn rust_lease_renews_during_failed_start_and_stops_without_any_ui() {
        exercise_lease(2);
    }

    #[test]
    fn mode_changes_interrupt_long_renewal_and_idle_waits() {
        exercise_lease(60);
    }

    /// Kills and reaps the private D-Bus daemon.
    struct Daemon(std::process::Child);

    impl Drop for Daemon {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Serves the fake MCE until dropped. A served connection only runs
    /// while a thread is inside `zbus::block_on`, so it gets one of its own.
    struct Server {
        stop: async_channel::Sender<()>,
        thread: Option<thread::JoinHandle<()>>,
    }

    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.stop.try_send(());
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    /// A private bus serving a fake MCE.
    fn mce(period: i32) -> (Daemon, String, mpsc::Receiver<(String, String)>, Server) {
        let child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address=1"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("dbus-daemon installed for integration test");
        let daemon = Daemon(child);
        let mut address = String::new();
        let mut daemon = daemon;
        BufReader::new(daemon.0.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        let address = address.trim().to_string();
        let (sender, receiver) = mpsc::channel();
        let (stop, stopped) = async_channel::bounded(1);
        let (ready, serving) = mpsc::channel();
        let bus = address.clone();
        let thread = thread::spawn(move || {
            zbus::block_on(async move {
                let _connection = zbus::connection::Builder::address(bus.as_str())
                    .serve_at(
                        "/com/nokia/mce/request",
                        Mce {
                            calls: sender,
                            starts: 0,
                            period,
                        },
                    )
                    .name("com.nokia.mce")
                    .build()
                    .await
                    .unwrap();
                ready.send(()).unwrap();
                let _ = stopped.recv().await;
            });
        });
        serving.recv().expect("fake MCE started");
        let server = Server {
            stop,
            thread: Some(thread),
        };
        (daemon, address, receiver, server)
    }

    /// "Never" lets the phone sleep only once the Go session reports that
    /// it waits for the car by address; without that (bluetoothd without
    /// `-E`) the phone would never find the car, so the lease is kept.
    #[test]
    fn never_sleeps_only_while_the_car_is_waited_for_by_address() {
        let (_daemon, address, receiver, _server) = mce(60);
        let dir = tempfile::tempdir().unwrap();
        let vin = "5YJ3E1EA0PF499999".to_string();
        let cfg = crate::config::Config {
            vin: Some(crate::ids::vin(&vin)),
            vin_state: crate::config::VinState::Paired,
            phone_may_sleep: true,
            ..crate::config::Config::default()
        };
        cfg.save(&dir.path().join("config.json")).unwrap();
        crate::keys::write_legacy_files(
            &dir.path().join("private_key.pem"),
            &dir.path().join("public_key.pem"),
        );
        let client = crate::protocol_client::ProtocolClient::with_library(fake::library());
        let core = Arc::new(Core::new(dir.path(), Some(client)).unwrap());
        core.start_phone_key().unwrap();
        assert!(core.phone_key_enabled());
        assert!(core.cpu_lease_wanted(), "no ConnectDevice reported yet");
        let lease = CpuKeepAlive::at_address(Arc::clone(&core), Some(address));
        wait_for(&receiver, "period");
        wait_for(&receiver, "start"); // Rejection.
        wait_for(&receiver, "start"); // Retry succeeds: the lease is held.
        fake::observe_value(&vin, fake::ObservationKind::ConnectByAddress, 1);
        let deadline = Instant::now() + Duration::from_secs(3);
        while core.cpu_lease_wanted() {
            assert!(
                Instant::now() < deadline,
                "lease still wanted with ConnectDevice"
            );
            let _ = core.drain_phone_key_event();
            thread::sleep(Duration::from_millis(20));
        }
        // The runtime drains on the session's wake; that wakes this thread.
        wait_for_draining(&core, &receiver, "stop");
        // bluetoothd restarted without -E: the phone must stay awake again.
        fake::observe_value(&vin, fake::ObservationKind::ConnectByAddress, 0);
        let deadline = Instant::now() + Duration::from_secs(3);
        while !core.cpu_lease_wanted() {
            assert!(
                Instant::now() < deadline,
                "lease not wanted without ConnectDevice"
            );
            let _ = core.drain_phone_key_event();
            thread::sleep(Duration::from_millis(20));
        }
        wait_for_draining(&core, &receiver, "start");
        drop(lease);
        core.stop_phone_key();
    }

    /// While the phone may sleep, a car that is near while the connection
    /// keeps failing takes the lease: the retry backoff is a timer, which does
    /// not run while the phone is suspended (field test, 0.5.2).
    #[test]
    fn a_near_car_keeps_the_phone_awake_for_retries() {
        let (_daemon, address, receiver, _server) = mce(60);
        let dir = tempfile::tempdir().unwrap();
        let vin = "5YJ3E1EA0PF499998".to_string();
        let cfg = crate::config::Config {
            vin: Some(crate::ids::vin(&vin)),
            vin_state: crate::config::VinState::Paired,
            phone_may_sleep: true,
            ..crate::config::Config::default()
        };
        cfg.save(&dir.path().join("config.json")).unwrap();
        crate::keys::write_legacy_files(
            &dir.path().join("private_key.pem"),
            &dir.path().join("public_key.pem"),
        );
        fake::script(
            &vin,
            fake::Script {
                statuses: [(fake::CONNECT, (fake::FAILED, "link dropped".into()))].into(),
                ..fake::Script::default()
            },
        );
        let client = crate::protocol_client::ProtocolClient::with_library(fake::library());
        let core = Arc::new(Core::new(dir.path(), Some(client)).unwrap());
        core.start_phone_key().unwrap();
        let lease = CpuKeepAlive::at_address(Arc::clone(&core), Some(address));
        wait_for(&receiver, "period");
        wait_for(&receiver, "start"); // Rejection.
        wait_for(&receiver, "start"); // Retry succeeds: the lease is held.
        fake::observe_value(&vin, fake::ObservationKind::ConnectByAddress, 1);
        wait_for_draining(&core, &receiver, "stop");
        assert!(!core.cpu_lease_wanted(), "car away: the phone may sleep");

        // The car's link comes up but the connection fails: retries pending.
        fake::observe_target(&vin, fake::ObservationKind::Advertisement, 0, 7, 0);
        wait_for_draining(&core, &receiver, "start");
        assert!(core.cpu_lease_wanted());

        // Stopping the phone key releases it.
        core.stop_phone_key();
        assert!(!core.cpu_lease_wanted());
        drop(lease);
    }

    fn exercise_lease(period: i32) {
        let (_daemon, address, receiver, _server) = mce(period);
        let dir = tempfile::tempdir().unwrap();
        let vin = format!("5YJ3E1EA0PF4{period:05}");
        let cfg = crate::config::Config {
            vin: Some(crate::ids::vin(&vin)),
            vin_state: crate::config::VinState::Paired,
            ..crate::config::Config::default()
        };
        cfg.save(&dir.path().join("config.json")).unwrap();
        crate::keys::write_legacy_files(
            &dir.path().join("private_key.pem"),
            &dir.path().join("public_key.pem"),
        );
        // Presence keeps failing to start: the lease must still be held.
        fake::script(
            &vin,
            fake::Script {
                statuses: [(fake::WATCH_START, (fake::FAILED, "radio failure".into()))].into(),
                ..fake::Script::default()
            },
        );
        let client = crate::protocol_client::ProtocolClient::with_library(fake::library());
        let core = Arc::new(Core::new(dir.path(), Some(client)).unwrap());
        assert!(core.start_phone_key().is_err());
        assert!(core.phone_key_enabled());
        {
            let lease = CpuKeepAlive::at_address(Arc::clone(&core), Some(address.clone()));
            wait_for(&receiver, "period");
            wait_for(&receiver, "start"); // Rejection.
            wait_for(&receiver, "start"); // Retry succeeds.
            if period == 2 {
                wait_for(&receiver, "start"); // Renewal with no UI event loop.
            }
            core.stop_phone_key();
            wait_for(&receiver, "stop");
            assert!(core.start_phone_key().is_err());
            wait_for(&receiver, "start");
            drop(lease); // Process shutdown also stops an enabled lease.
            wait_for(&receiver, "stop");
        }
        core.stop_phone_key();
    }

    #[test]
    fn renewal_period_is_bounded_and_invalid_grants_are_rejected() {
        assert_eq!(super::interval(60).unwrap().as_millis(), 15_000);
        assert_eq!(super::interval(2).unwrap().as_millis(), 1000);
        assert_eq!(super::interval(i32::MAX).unwrap().as_millis(), 15_000);
        assert!(super::interval(0).is_err());
        assert!(super::interval(-1).is_err());
    }
}
