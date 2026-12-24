//! MCE lease renewal in a Rust task of its own, independent of UI and BLE work.
use std::ops::ControlFlow;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use crate::backoff::Backoff;
use crate::core::Core;
use crate::rt;

const ID: &str = "harbour-electric-eel-phone-key";
const RETRY: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);
/// Setting up a system-bus connection takes milliseconds.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Waits, when dropped, for the task: MCE's lease must be released before
/// the app ends. Dropped by the UI runtime at shutdown (any thread would do,
/// see `rt::StoppedOnDrop`).
pub(crate) struct CpuKeepAlive {
    _task: rt::StoppedOnDrop,
}

impl CpuKeepAlive {
    pub(crate) fn new(core: Arc<Core>) -> Self {
        Self::at_address(core, None)
    }

    fn at_address(core: Arc<Core>, address: Option<String>) -> Self {
        let task = rt::StoppedOnDrop::spawn(|stop| async move {
            renew(&core, &stop, address.as_deref()).await;
        });
        Self { _task: task }
    }
}

fn interval(period: i32) -> Result<Duration, String> {
    let seconds = u64::try_from(period)
        .ok()
        .filter(|p| *p > 0)
        .ok_or_else(|| "invalid period reply".to_string())?;
    Ok(Duration::from_millis((seconds * 500).clamp(100, 15_000)))
}

/// Connects to the system bus, or to `address` in tests. The connection runs
/// on the app's runtime (`rt`), whose workers drive it between calls too. Its
/// socket stays open, and with it MCE's lease.
async fn connect(address: Option<&str>) -> zbus::Result<zbus::Connection> {
    connect_within(address, CONNECT_TIMEOUT).await
}

/// `method_timeout` covers the calls only: a bus that hangs while the
/// connection is set up would hold the task, deaf to mode changes.
async fn connect_within(
    address: Option<&str>,
    timeout: Duration,
) -> zbus::Result<zbus::Connection> {
    let connecting = crate::dbus::builder(address).method_timeout(RETRY).build();
    tokio::time::timeout(timeout, connecting)
        .await
        .unwrap_or_else(|_| Err(zbus::Error::Failure("connection setup timed out".into())))
}

async fn call(connection: &zbus::Connection, method: &str) -> Result<zbus::Message, String> {
    connection
        .call_method(
            Some(crate::dbus::MCE_SERVICE),
            crate::dbus::MCE_REQUEST_PATH,
            Some(crate::dbus::MCE_REQUEST_INTERFACE),
            method,
            &(ID,),
        )
        .await
        .map_err(|e| e.to_string())
}

async fn hold(connection: &zbus::Connection, method: &str) -> Result<(), String> {
    let accepted: bool = call(connection, method)
        .await?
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

/// The lease as the task holds it, over one system-bus connection.
struct Lease {
    connection: Option<zbus::Connection>,
    /// Something was asked of MCE (a period query grants a short lease too):
    /// stop it once the lease is no longer wanted.
    requested: bool,
    /// The renewal interval granted on this connection; none until granted.
    renewal: Option<Duration>,
    first_hold: bool,
    /// Instead of a 1 s hammer when bluetoothd or MCE is down. Reset only by
    /// a held lease (or going idle): a connection or a granted period may
    /// still be followed by the same failure.
    backoff: Backoff,
    /// When to renew or try again.
    next: Instant,
}

impl Lease {
    fn new() -> Self {
        Self {
            connection: None,
            requested: false,
            renewal: None,
            first_hold: true,
            backoff: Backoff::new(RETRY, MAX_BACKOFF),
            next: Instant::now(),
        }
    }

    /// Connects, asks for the period and holds the lease, as far as each
    /// step succeeds. Breaks if `stop` ended it.
    async fn renew(&mut self, stop: &CancellationToken, address: Option<&str>) -> ControlFlow<()> {
        if self.connection.is_none() {
            // Shutdown waits for this task: it does not wait for a slow bus.
            let Some(connected) = stop.run_until_cancelled(connect(address)).await else {
                return ControlFlow::Break(());
            };
            match connected {
                Ok(bus) => self.connection = Some(bus),
                Err(e) => {
                    failure("system bus connect", &e.to_string());
                    self.failed();
                }
            }
        }
        // A clone (a shared handle): a failure below may drop it.
        let Some(bus) = self.connection.clone() else {
            return ControlFlow::Continue(()); // Not connected: retried after the backoff.
        };
        self.requested = true;
        if self.renewal.is_none() {
            self.query(&bus).await;
        }
        // Only with a period granted on this connection: a start on one just
        // dropped would hold nothing, since MCE ends a lease when its holder
        // disconnects.
        if let Some(renewal) = self.renewal {
            self.start(&bus, renewal).await;
        }
        ControlFlow::Continue(())
    }

    async fn query(&mut self, bus: &zbus::Connection) {
        let result = call(bus, "req_cpu_keepalive_period")
            .await
            .and_then(|reply| {
                let period: i32 = reply.body().deserialize().map_err(|e| e.to_string())?;
                interval(period).map(|renewal| (period, renewal))
            });
        match result {
            Ok((period, renewal)) => {
                self.renewal = Some(renewal);
                crate::keylog::log(
                    "keepalive",
                    &format!("granted period={period}s renewal={}ms", renewal.as_millis()),
                );
            }
            Err(e) => {
                failure("req_cpu_keepalive_period", &e);
                // The bus may be gone: reconnect.
                self.connection = None;
                self.failed();
            }
        }
    }

    async fn start(&mut self, bus: &zbus::Connection, renewal: Duration) {
        match hold(bus, "req_cpu_keepalive_start").await {
            Ok(()) => {
                if std::mem::take(&mut self.first_hold) {
                    crate::keylog::log("keepalive", "first successful CPU hold");
                }
                self.backoff.reset();
                self.next = Instant::now() + renewal;
            }
            Err(e) => {
                failure("req_cpu_keepalive_start", &e);
                // Reconnect after a lost bus; MCE drops leases when the sender
                // disconnects. Re-query after reconnect.
                self.connection = None;
                self.renewal = None;
                self.failed();
            }
        }
    }

    /// Ends the lease: asks MCE to stop it, and disconnects, which releases
    /// it too if that failed.
    async fn release(&mut self) {
        if let Some(bus) = self.connection.take() {
            if let Err(e) = hold(&bus, "req_cpu_keepalive_stop").await {
                failure("req_cpu_keepalive_stop", &e);
            }
        }
        *self = Self::new();
    }

    /// Tries again after the backoff.
    fn failed(&mut self) {
        self.next = Instant::now() + self.backoff.next_delay();
    }

    /// Not wanted, nothing held. A failed bus connection granted no lease,
    /// but its old retry deadline must not delay a later enable either.
    fn idle(&mut self) {
        self.backoff.reset();
        self.next = Instant::now();
    }
}

/// Mode changes wake the task, so an idle one waits long.
const IDLE: Duration = Duration::from_secs(30);

async fn renew(core: &Core, stop: &CancellationToken, address: Option<&str>) {
    let mut lease = Lease::new();
    let mut suspends = crate::suspendlog::SuspendLog::new();
    let mut released = false;
    loop {
        suspends.check();
        // Drops a wake-up for a change already seen here: the wait below
        // wakes only for later ones.
        rt::take_permit(&core.keepalive_wakeup);
        if stop.is_cancelled() {
            break;
        }
        // Phone key on, the phone may sleep (never, while the car is waited
        // for by address): no lease.
        let wanted = core.cpu_lease_wanted();
        let enabled = core.phone_key_enabled();
        let may_sleep = core.phone_may_sleep();
        let sleeping_allowed = enabled && !wanted;
        if sleeping_allowed != released {
            released = sleeping_allowed;
            if enabled {
                let lease = if released { "without" } else { "with" };
                crate::keylog::log(
                    "keepalive",
                    &format!("phone key on {lease} CPU lease (phone_may_sleep={may_sleep})"),
                );
            }
        }
        // Renewals come at half the granted period; disabled and idle, the
        // task waits for a wake-up with a long deadline.
        let mut sleep_for = if wanted {
            if Instant::now() >= lease.next && lease.renew(stop, address).await.is_break() {
                break;
            }
            match lease.next.saturating_duration_since(Instant::now()) {
                Duration::ZERO => RETRY,
                due => due,
            }
        } else if lease.requested {
            lease.release().await;
            IDLE
        } else {
            lease.idle();
            IDLE
        };
        if released {
            // Only bounds how late after a resume the sleep is logged.
            sleep_for = sleep_for.min(Duration::from_secs(5));
        }
        // A change since the check above ends the wait at once: `Notify`
        // stores the wake-up.
        tokio::select! {
            biased;
            () = stop.cancelled() => break,
            () = core.keepalive_wakeup.notified() => {}
            () = tokio::time::sleep(sleep_for) => {}
        }
    }
    if lease.requested {
        lease.release().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::testing::{fake_core, fake_core_with};
    use crate::dbus::PrivateBus;
    use crate::tesla_ble::fake;
    use std::sync::mpsc;
    use std::thread;

    /// A bus that accepts the connection and then says nothing does not hold
    /// the task.
    #[test]
    fn a_hanging_bus_connection_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bus");
        let _listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let address = format!("unix:path={}", path.display());
        let started = std::time::Instant::now();
        let result = rt::block_on(connect_within(Some(&address), Duration::from_millis(200)));
        assert!(result.is_err());
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    struct Mce {
        calls: mpsc::Sender<(String, String)>,
        starts: usize,
        /// Replies to the period queries in turn; the last one repeats.
        periods: Vec<i32>,
        period_queries: usize,
    }

    #[zbus::interface(name = "com.nokia.mce.request")]
    impl Mce {
        #[zbus(name = "req_cpu_keepalive_period")]
        fn req_cpu_keepalive_period(&mut self, id: &str) -> i32 {
            self.calls.send(("period".into(), id.into())).unwrap();
            let reply = self.periods[self.period_queries.min(self.periods.len() - 1)];
            self.period_queries += 1;
            reply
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
    /// single drain can come too early to wake the lease task.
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

    /// Serves the fake MCE until dropped: the runtime's workers serve the
    /// connection it holds.
    struct Server {
        _connection: zbus::Connection,
    }

    /// A private bus serving a fake MCE.
    fn mce(period: i32) -> (PrivateBus, String, mpsc::Receiver<(String, String)>, Server) {
        mce_granting(vec![period])
    }

    /// A fake MCE replying `periods` to the period queries in turn.
    fn mce_granting(
        periods: Vec<i32>,
    ) -> (PrivateBus, String, mpsc::Receiver<(String, String)>, Server) {
        let daemon = PrivateBus::start();
        let address = daemon.address.clone();
        let (sender, receiver) = mpsc::channel();
        let connection = rt::block_on(
            zbus::connection::Builder::address(address.as_str())
                .serve_at(
                    crate::dbus::MCE_REQUEST_PATH,
                    Mce {
                        calls: sender,
                        starts: 0,
                        periods,
                        period_queries: 0,
                    },
                )
                .name(crate::dbus::MCE_SERVICE)
                .build(),
        )
        .expect("fake MCE started");
        let server = Server {
            _connection: connection,
        };
        (daemon, address, receiver, server)
    }

    /// "Never" lets the phone sleep only once the radio reports that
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
        let core = Arc::new(fake_core_with(dir.path(), &cfg));
        rt::block_on(core.start_phone_key()).unwrap();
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
        // The runtime drains on the session's wake; that wakes the lease task.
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
        rt::block_on(core.stop_phone_key());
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
        fake::script(
            &vin,
            fake::Script {
                statuses: [(fake::CONNECT, (fake::FAILED, "link dropped".into()))].into(),
                ..fake::Script::default()
            },
        );
        let core = Arc::new(fake_core_with(dir.path(), &cfg));
        rt::block_on(core.start_phone_key()).unwrap();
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
        rt::block_on(core.stop_phone_key());
        assert!(!core.cpu_lease_wanted());
        drop(lease);
    }

    /// A start fails, then the period query on the new connection fails too
    /// (0 is no valid period). Nothing is started until a period is granted:
    /// a start there would go over a connection about to be dropped, and
    /// MCE would release that lease at once while the task counted it held.
    #[test]
    fn a_failed_period_query_starts_nothing_until_a_period_is_granted() {
        let (_daemon, address, receiver, _server) = mce_granting(vec![60, 0, 60]);
        let dir = tempfile::tempdir().unwrap();
        let core = enabled_core(dir.path(), "5YJ3E1EA0PF499900");
        let lease = CpuKeepAlive::at_address(Arc::clone(&core), Some(address));
        let mut calls = Vec::new();
        while calls.len() < 5 {
            let Ok((call, id)) = receiver.recv_timeout(Duration::from_secs(5)) else {
                break;
            };
            assert_eq!(id, ID);
            calls.push(call);
        }
        // Granted, rejected start, failed query, granted, start.
        assert_eq!(calls, ["period", "start", "period", "period", "start"]);
        drop(lease);
        rt::block_on(core.stop_phone_key());
    }

    /// A paired core whose phone key is on, while presence keeps failing to
    /// start: the lease must still be held.
    fn enabled_core(dir: &std::path::Path, vin: &str) -> Arc<Core> {
        fake::script(
            vin,
            fake::Script {
                statuses: [(fake::WATCH_START, (fake::FAILED, "radio failure".into()))].into(),
                ..fake::Script::default()
            },
        );
        let core = Arc::new(fake_core(dir, vin, crate::config::VinState::Paired));
        assert!(rt::block_on(core.start_phone_key()).is_err());
        assert!(core.phone_key_enabled());
        core
    }

    /// MCE answers, but grants no valid period: each retry waits longer.
    #[test]
    fn a_failing_mce_is_retried_with_a_growing_backoff() {
        let (_daemon, address, receiver, _server) = mce_granting(vec![0]);
        let dir = tempfile::tempdir().unwrap();
        let core = enabled_core(dir.path(), "5YJ3E1EA0PF499901");
        let lease = CpuKeepAlive::at_address(Arc::clone(&core), Some(address));
        let mut queries = Vec::new();
        while queries.len() < 3 {
            let (call, id) = receiver.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!((call.as_str(), id.as_str()), ("period", ID));
            queries.push(Instant::now());
        }
        let (first, second) = (queries[1] - queries[0], queries[2] - queries[1]);
        // 1 s, then 2 s.
        assert!(
            second >= first + Duration::from_millis(500),
            "{first:?} then {second:?}"
        );
        drop(lease);
        rt::block_on(core.stop_phone_key());
    }

    fn exercise_lease(period: i32) {
        let (_daemon, address, receiver, _server) = mce(period);
        let dir = tempfile::tempdir().unwrap();
        let core = enabled_core(dir.path(), &format!("5YJ3E1EA0PF4{period:05}"));
        {
            let lease = CpuKeepAlive::at_address(Arc::clone(&core), Some(address.clone()));
            wait_for(&receiver, "period");
            wait_for(&receiver, "start"); // Rejection.
            wait_for(&receiver, "start"); // Retry succeeds.
            if period == 2 {
                wait_for(&receiver, "start"); // Renewal with no UI event loop.
            }
            rt::block_on(core.stop_phone_key());
            wait_for(&receiver, "stop");
            assert!(rt::block_on(core.start_phone_key()).is_err());
            wait_for(&receiver, "start");
            drop(lease); // Process shutdown also stops an enabled lease.
            wait_for(&receiver, "stop");
        }
        rt::block_on(core.stop_phone_key());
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
