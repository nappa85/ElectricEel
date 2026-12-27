# Architecture

Single Harbour RPM (`harbour-electric-eel`). No system service, no
capabilities, no `devel-su` install. Sailjail permissions:
`Bluetooth;Documents;Internet;Secrets` (`Documents` covers the
`Documents/ElectricEel` phone-key logs; `Secrets` the private key, see
[Private key](#private-key); `Internet` the [update check](#update-check)
alone).

## Components

- **Application entrypoint** (`helper/src/app.rs`, Rust, `app-entry` feature):
  exports `electric_eel_app_main` from the static library, called by a thin C++
  `main` forwarding function. It calls Qt's platform setup to resolve Sailjail
  paths, constructs and owns the runtime, runs the UI with a borrowed runtime
  handle, then joins Rust's tasks, stops presence and joins the Go library
  before Qt teardown. There is one application process; the UI does not
  construct, start, poll or free the Rust core.
- **Application runtime** (`helper/src/runtime.rs`): starts phone-key mode
  independently of the UI. An async control loop serves configuration reads,
  snapshots and destination previews while a separate serial executor task handles
  commands, pairing, key generation, configuration mutations and presence
  lifecycle work. Both UI queues are bounded at 64. Presence events wake the
  control loop immediately; restarting presence never runs in the event
  drain. The executor drives five-second retries and coalesced resume
  recovery. Neither polls: each sleeps until something wakes it (a request, a
  presence event, a `Notify` wake-up) or until a deadline of its own. Session-generation tags reject
  stale events and start results. The control loop owns the published phone-key
  state and the 2.5-second refresh deadline, measured from command completion.
  A separate Rust lease task keeps renewing during BLE work.
- **Silica UI** (`app/qml`, `app/src`): the `TeslaClient` QObject is injected
  into QML by the UI callback. It serializes UI actions to `runtime_submit`
  and copies pushed Rust notifications into queued Qt deliveries, updating
  properties and emitting signals on the GUI thread. Configuration is exposed
  as properties (`vin`, `model`, `hasKey`, `publicKeyPem`, `configReady`,
  `configError`, `coverLeftAction`, `coverRightAction`) that pages bind to
  instead of caching their own copies. Callback detachment is a
  synchronization barrier before UI destruction. There are no Qt worker
  threads or backend timers: a system suspend is detected on the next
  application-state change, when wall-clock time has advanced more than 10 s
  beyond the monotonic clock, and reported to Rust as `suspended` before the
  new state. QML retains only the dashboard's label-age timer, which updates
  presentation without touching the car. QML pages: FirstPage (dashboard +
  categories), CategoryPage (generic command list, following the live
  dashboard status), ArgumentDialog (per-command form: translated field
  names and choices, time and file pickers), ResultPage (a reply as
  label/value rows), KeysPage (the car's keys, added, named and removed
  there: the car keeps no names, its Locks screen gets them from Tesla's
  servers, so ElectricEel keeps its own in the config's `key_names`),
  SchedulesPage and ScheduleDialog (charge and preconditioning schedules:
  days, times, the car's location), PairingPage, SettingsPage,
  NavigationPage, with shared `ConfigErrorBanner.qml`, `VersionWarning.qml`,
  `js/CommandText.js` and `js/CommandResult.js` (the car's protojson replies
  made readable). The dialog's fields keep their own values: a Repeater
  hands each delegate a copy of its model element, so values written there
  never reached the dialog. `app/tests/qml` runs the dialogs in a real QML
  engine, with stand-ins for the Sailfish components. Configuration-load failures
  are explicit errors rather than fabricated empty data. The dashboard
  refreshes when the VIN or key changes, when Rust requests it, and on
  pull-down; a refresh requested while a chain is running is re-run after it.
  While the phone key runs, commands go over its connection, so until the
  car is connected a refresh waits instead of failing ("Waiting for the
  car"). The connection then brings the status by itself: every status poll
  of the connected phone key (`body-controller-state`, every 15 s) is pushed
  to the dashboard (`vehicle_status`), except over a lock/unlock in flight;
  and the infotainment reads (closures, climate, charge) run once per
  connection, when the app is in the foreground. They are not repeated: they
  keep the car's infotainment computer awake.
  Only state-changing commands (`Catalog.refreshesStatus`, including cover
  actions) request a post-command refresh. Dashboard requests are tagged by
  page, sequence and VIN; changing VIN clears telemetry and rejects late
  replies. Per-category ages keep partial refreshes from making retained
  readings appear fresh. Bluetooth being off is a typed phone-key link state
  (`bluetooth-off`) that the UI shows persistently.
- **Control core** (`helper/src`, Rust staticlib `libelectriceelcore.a`,
  C ABI via cbindgen `electriceelcore.h`: `runtime_submit`,
  `runtime_observe` and `electric_eel_app_main` only):
  config and public key (`config.json`, `public_key.pem` under the app data
  dir; `config.json` also keeps the car's Bluetooth address, learned on the
  first connection and cleared with the VIN), the private key (Sailfish Secrets, held in memory; see
  [Private key](#private-key)), command catalog (`commands.rs`), destination
  parser (`share.rs`) and the single command-argument validator
  (`protocol_commands::parse`, ranges/arity/units). Key handling lives in
  `keys.rs`, its storage in `vault.rs` and `app/src/keyvault.c`. The core holds an optional `ProtocolClient` (`None` only
  when the Go library could not be loaded, i.e. BLE is unavailable). Foreground BLE commands run one
  at a time, on the serial executor. Saving Settings restarts the protocol
  session only when the VIN or timeout changed.
- **Phone-key controller** (`helper/src/protocol_client.rs`, `phone_key.rs`):
  Rust owns proximity, target eligibility, reconnect backoff, idle retention,
  periodic status, inside inference and NFC enrollment polling. Its controller
  and logging/idle maintenance run independently of the UI executor; the
  presence controller wakes on observations and stops, with a one-second tick
  for its time-based transitions; a status poll that finds the key
  disconnected is followed by a reconnection at once.
- **Radio** (`helper/src/bluez`, Rust): finds the car, keeps the GATT link and
  carries messages over it; see [Bluetooth transport](#bluetooth-transport).
  `ble.rs` puts it and the protocol library together as one session.
- **Protocol library** (`helper/session/library`, Go `libteslable.so` in
  `/usr/share/harbour-electric-eel/lib/`): holds authenticated vehicle sessions
  over Rust's link and executes typed operations through an async C ABI. It calls pinned
  vehicle-command v0.4.1 directly, without the CLI dispatcher. Passive-entry
  responses are independent of foreground commands. Navigation uses
  the existing vehicle protocol methods
  (field-53/field-21 actions, see `navigation-share.md`).
  Fresh and reused links authenticate only the domain required by the command:
  passive entry, locks and body-controller actions use VCSEC, while climate,
  charging, media, windows and navigation use infotainment.

## Asynchronous protocol ABI

`helper/session/abi/tesla_ble.h` defines ABI v4. Rust checks the private library's
version and symbols before creating sessions. The Go runtime remains loaded for
process lifetime; session replacement never unloads it.

Rust submits typed operations with monotonic request IDs and awaits copied
completion data. Serialized callbacks can race submission return and run on Go
threads; they only copy/enqueue/wake Rust state. The app uses no communication
socket, JSON frame envelope, subprocess, hello handshake or heartbeat.

The radio reports fresh advertisements with opaque time-bounded target tokens,
link loss and watcher failures; Go reports authentication outcomes and
diagnostics. Both arrive in one queue, from which the phone-key controller
derives near/far/inside events. Advertisements and derived state snapshots can coalesce;
command completions and terminal lifecycle notifications are reliable. Complex
telemetry retains protobuf-derived JSON result payloads.

Cancellation and stop bypass operation admission. An operation has one deadline
for the radio's part and Go's. Uncertain or cancelled action streams are retired before reuse;
cancellation cannot undo a sent action. Only an explicit ATT write-length
rejection permits MTU fallback on a stream.

Shutdown stops admission, detaches Qt observers, cancels Go operations and waits
for the Rust controller/maintenance tasks. Ending a session (shutdown, resume, a
replaced session) then waits for the radio's cleanup (`Radio::close`): the link
ends (the car disconnected), then the watcher, then the D-Bus connection; only
then is Go's vehicle session destroyed, a blocking call made through
`rt::blocking`: the worker it runs on hands its other tasks over first. A
resume starts the next session at once: a late
disconnect of the old link would drop the new one's. Destroy waits for the
terminal callback itself to return before Rust frees callback memory. A stuck
teardown or teardown panic cannot fabricate a successful ownership barrier.

Recoverable Go operation/background panics are logged with stacks and fault the
session; they are bugs to repair. Fatal runtime or dependency-goroutine failures
can still terminate the application. See [tesla-ble-abi.md](tesla-ble-abi.md).

Configuration changes are persisted before runtime settings/session changes.
Unknown newer schemas are read-only (or rejected if their shape is unsupported).
Explicit unpaired state survives restarts; only pre-phone-key V0 configurations
use the legacy enrollment migration. Key generation reuses the stored key and
requires force to replace an unusable one. A new key is stored before it is
used, with enrollment reset persisted before key rotation; the public key file
replacement is atomic and synced.

## Private key

The phone key's private key is one secret (`phone_key`) in an app-owned
collection (`electriceel`, `OwnerOnlyMode`) of Sailfish Secrets' default
encrypted storage plugin, encrypted with the device lock key. Only ElectricEel
can read it, and never in clear from disk. `app/src/keyvault.c` reaches it
through the GLib C API (`libsailfishsecretscrypto`, Harbour-allowed since
Sailfish OS 4.5.0), running its own main context so Rust can call it from any
thread; `helper/src/vault.rs` wraps it.

The secrets daemon does not follow the lock screen. A device-locked collection
starts locked whenever the daemon starts, that is after every boot, and opens
only after a system prompt (through polkit). On the Jolla Phone (Sailfish OS
5.2), right after the phone unlock that prompt only asks to allow access; no
lock code is typed.
The collection is `DeviceLockKeepUnlocked`, so it then stays open until the
next boot; `DeviceLockRelock` would lock it again after every access and prompt
on each read. Hence:

- At startup the core reads the key once, interactively: the first launch
  after a boot shows the system prompt, later launches do not. The key stays
  in Rust memory (`keys::PrivateKey`, zeroized on drop) and is what commands,
  pairing and the phone key use.
- The key is written only from the pairing page (Generate/Replace Key), and
  on the first start after an upgrade (see below). The daemon refuses to
  overwrite a secret, so a replacement deletes the old one first; if the
  write fails, the core reloads what the vault holds.
- If the startup read fails (prompt dismissed, daemon unavailable), the key
  is reported as stored but locked, never as missing, so Generate Key cannot
  silently unpair the phone. A command or key generation, started by the user,
  reads again and may prompt, and so does returning to the app (not within 10 s
  of the last prompt: dismissing it brings the app to the front). The background
  phone-key start reads without interaction and never prompts.
- An app started before the first unlock after a boot (autostart) cannot show
  the prompt yet. It shows it once, after that unlock (`unlock.rs`, MCE's
  `tklock_mode_ind`). Whatever opens the storage, the phone key then starts by
  itself. Before 0.6 it stayed off until the app was restarted.

Older versions kept `private_key.pem` in clear in the app data dir. At startup
the core stores that key in the vault, checks that it reads back identically,
then overwrites the file with zeros and deletes it. While the vault cannot take
it, the file stays and is used as before, and the move is retried at the next
start. A file that differs from the key already in the vault is left alone.

Pairing requires the protocol library. After transmitting the NFC request,
Rust polls enrollment of the requested key for up to 90 seconds; pairing
this phone's key also requires a successful authenticated VCSEC handshake.
Transmission alone is never persisted as successful pairing.
Rust also checks that the public key belongs to this
phone's private key before touching BLE, so an interrupted key-file update
cannot pair a stale public half and mark a different private key enrolled.

## Bluetooth transport

Cooperative `org.bluez` D-Bus backend in Rust (`helper/src/bluez/`, over
zbus): discovery, GATT connect, notify/write framing over the system bus. The
radio stays owned by the OS stack, so other Bluetooth users (e.g. a
soundbar) remain owned by the OS stack. The former standalone daemon, session
child process and legacy socket/raw-HCI transport have been removed.

The async runtime is one Tokio runtime (`rt.rs`), made on first use, with two
worker threads. All of the app's work runs as tasks on it: the serial BLE
executor, the UI control loop, the BlueZ signal pump, the watcher, each link,
the presence controller and the session's maintenance, the CPU lease and the
unlock watch, along with the tasks zbus spawns for its connections. `Core` and
the protocol client are async too: the executor awaits them one request at a
time. The locks they hold across waits are Tokio's: `phone_key_gate`, which
key generation and pairing hold through the key storage prompt and a start
through radio work, and the protocol client's operation lock and its
maintenance-task slot. The Settings switches and a reported
vehicle address are saved from the control loop and take only `cfg_write`, a
std mutex held just while the file is written. A task must not block: blocking
calls (the key vault, which may wait on the unlock prompt, config and key file
writes, Go's session destroy) go through `rt::blocking`, which is
`block_in_place`: the worker hands its other tasks over meanwhile. The
Automagic export runs on `spawn_blocking`. What is synchronous is only the edge:
the C ABI Qt calls (which only queues work), Go's callbacks, and the `Drop`s
that must wait for a task's cleanup (the runtime at exit, the CPU lease, which
releases MCE's lease before the app ends, and the protocol client). Those reach
async code through `rt::block_on`, which works on any thread: outside the
runtime it is Tokio's `Handle::block_on`; on a worker it first hands the
thread's other tasks over (`block_in_place`, as the `tokio-async-drop` crate
does), so a value may be dropped there too.
A watcher or link dropped without `stop` or `close` still ends and cleans up,
unwaited. Tasks coordinate with Tokio's primitives only:
`mpsc` queues, `oneshot` replies, `Notify` for coalesced wake-ups (one stored at
most), `tokio_util`'s `CancellationToken` (an operation's token is a child of
its session's), and Tokio's async `Mutex`. Go's callback threads only
`try_send`, `send` or `notify`: none of them blocks.

Each protocol session has its own system-bus connection, with one task that
reads its signals. The watcher (`watcher.rs`) and each link (`link.rs`) are one
task each, which owns all their state: nothing is shared or locked, and whatever
ends a link ends it in one place. They log with the tag `ble`. Connect waits at
most one second for the adapter's discovery to stop and then connects anyway
(another client may be scanning). Radio-off and adapter errors are permanent:
they are not retried and surface as `BluetoothOff`. On a reused link, a rejected
or unanswered handshake does not tear the link down; only
`NotConnected`/`Uncertain` outcomes do. A command on a dropped link reports
`NotConnected` and never reconnects silently. Devices are not permanently marked
trusted. A failed watcher reports why and ends; it can be restarted.

## Phone-key presence

After NFC pairing, the Rust controller runs a proximity loop
while the app is alive: it keeps an authenticated session up while the
vehicle beacon is near and answers VCSEC `AuthenticationRequest` messages,
so handle-pull unlock and drive work without tapping. Only genuine
authentication requests are queued for passive entry (newest wins); a
replaced request is logged as a diagnostic, not a fault. The car asks as soon
as the link is up, while the session handshake still runs: a request waits
for the link's VCSEC session, then the newest one is answered. Answered at
once, the first request on each connection failed with "cannot send
authenticated command before establishing a vehicle session", and the app
showed a phone-key error until the car asked again. Nearness uses RSSI
hysteresis (`helper/src/phone_key.rs`): one sample at or above -90 dBm enters
near (discovery reports the car about once per scan session, so waiting for
a second sample cost 20–30 s of handle pulling in field tests); a sample
weaker than -95 dBm never refreshes presence; samples in between only keep
an already-near vehicle near. A link that comes up by itself (see below)
counts as near. The vehicle's beacon name is derived from the VIN locally in
`helper/src/bluez/adapter.rs`.
`ErrKeyNotPaired` and inactive-key responses are reported as authentication
failures. It never locks/unlocks proactively; walk-away locking
stays the vehicle's own setting.

While disconnected, the watcher (`helper/src/bluez/watcher.rs`) waits for the
car in one of two ways:

- **By address** (passive mode), once the car's address is known (seen this
  run, or `vehicle_address` from `config.json`): discovery stops and a
  connection to the car stays pending. With bluetoothd's experimental
  `Adapter1.ConnectDevice` (`-E`) the call needs no BlueZ device object, so it
  survives BlueZ deleting the unpaired car after a failed attempt; an attempt
  the kernel ends (40 s of awake time) is re-issued at once, fast failures back
  off and eventually fall back to discovery. Without `-E` the same is done with
  `Device1.Connect`, which works only until BlueZ deletes the object; then the
  watcher falls back to discovery. For a pending LE connection the controller
  scans with an accept list holding only the car, so other devices do not wake
  the phone, and the completed connection wakes it (field tests). The link is
  handed to presence as auto-connected and adopted without a second connect;
  one that drops before its GATT services resolve goes straight back to the
  watcher. While presence is backing off after failures, the watcher holds
  the link: it reports it again every second and re-issues the connect only
  once the link drops. At the edge of range the car's radio is sometimes
  heard from far away: such links come up and drop within about 0.3–0.8 s
  (field logs, 0.5.1). A connect that fails because the link dropped
  waits for the next link, and at least 1 s; only other failures (the car
  refusing the key, for example) back off up to 60 s. Counting dropped links
  had the retry most of a minute away when the driver reached the car (field
  test, 0.5.4). Retrying without a new link would only cancel the pending
  connection: a lost link takes its target with it, and a connect checks
  that a reported link is still up before it pauses the watcher. A link is
  reported once when it comes up, on its `Connected` signal, which comes
  before the reply to the pending request.
  The radio reports whether `ConnectDevice` is available and the car's address
  after a connection (saved by `Core` in `config.json`, cleared with the VIN).
  With `ConnectDevice` and a known address no scan is ever started.
- **Discovery** otherwise: continuous and event-driven. An independent BlueZ
  signal subscription receives new devices and advertisement property updates.
  Discovery results are not delivered while the phone is suspended.

BlueZ renames the car's object after connecting (its GAP Device Name, the
owner's name for the car); the watcher keeps the car by object path, which is
derived from the address.
With `DuplicateData` BlueZ signals every advertisement of every nearby device,
so once the vehicle's object is known the property subscription narrows to
that object (plus the adapter's own state); `InterfacesAdded` stays subscribed
so a vehicle that reappears under another address is followed. A BlueZ
`Pattern` discovery filter would drop other devices inside bluetoothd too, but
it applies to every discovery client, hiding other devices from the system
Bluetooth settings while the phone key runs, so it is not used. The watcher
re-reads the adapter's `Powered`/`Discovering` state only after an adapter
signal, a pause, or ten quiet seconds, not on every advertisement, and not at
all while a connection is pending: that needs no timer. While a vehicle link is
up, the watcher sleeps until it ends. Cached RSSI snapshots seed device identity only; they cannot trigger presence
connections. GATT links each own a fresh signal queue to avoid replaying an
old disconnect on a replacement connection.

While the core's `phone_key_enabled` flag is true, Rust's `CpuKeepAlive` holds
an MCE CPU lease on the system bus (`com.nokia.mce`, `/com/nokia/mce/request`).
The lease task reads mode intent directly from the core's atomic flag and is
woken through a `Notify` when it changes (it stores one wake-up, so a change
just before the wait is not lost), independently of commands or UI callbacks. It
acquires the lease even while an initial presence start is still blocking.
Failed starts and `presence_stopped` retries keep the lease: connection status
is separate from mode intent. The task queries `req_cpu_keepalive_period` and
renews `req_cpu_keepalive_start` with the stable ID
`harbour-electric-eel-phone-key`, sleeping for half the granted period (clamped
to 100 ms–15 s). Its D-Bus calls have a one-second timeout, and connecting to
the bus five seconds; failures retry after a wait that starts at one second and
doubles up to 30 s, until the lease is held again. Renewal needs neither a GUI
timer nor a Qt event loop.
`req_cpu_keepalive_stop` releases the lease when mode is off or on shutdown.
Sailjail's base permission already permits MCE access.

Display blanking remains enabled. Settings → Phone key → "Let the phone sleep
while the car is away" (`phone_may_sleep` in `config.json`) chooses:

- off (default): the lease is held whenever the phone key is on.
- on: no lease while the radio reports that it waits for the car by address
  (`ConnectDevice`, observation kind 8). Without that the lease is held
  anyway: the phone could only find the car by scanning, and discovery
  results are not delivered while it sleeps. The switch is disabled in
  Settings until bluetoothd offers `ConnectDevice`. Even when on, the lease
  is held while the car is near and the key is not connected
  (`phone_key::RetryAwake`), for at most 60 s per approach. Once the car's
  link is up, nothing is left pending to wake the phone, and the retry backoff
  is a timer, which does not run while the phone is suspended. In a field test
  (0.5.2) the retry waited 40 s for the phone to be taken out of a pocket. An
  approach ends when the car is far (15 s unseen) or the key connects; the cap
  stops a car hovering at the edge of range from keeping the phone awake.

`phone_may_sleep` replaces the former `cpu_keepalive` setting: `"never"` reads
as on; `"always"` and `"battery_saver"` (a 30-second background job keeping
the phone awake 8 s to scan) read as off. Battery saver only added wakeups
with `ConnectDevice`, and without it it was never field-tested.

Field tests on a MediaTek phone (Bluetooth through `bluebinder`) showed that
advertisements do not wake a suspended phone, while a pending LE connection
completing does: with `ConnectDevice` the link came up about a second after the
car appeared, and the phone was asleep 78–92% of the time while the car was
away. After every resume
the phone-key log gets a `suspend` line with the time asleep and the Bluetooth
driver's wakeup-source event counts (`suspendlog.rs`), then the battery:
percentage, remaining charge in mAh and whether it is charging, from
`/sys/class/power_supply/battery`. The charge is not always finer than the
percentage: on the test phone (MediaTek) it moves in 1% steps (37.6 mAh), so
drain is measured over hours, not over one sleep. The suspend count and wakeup IRQ read `?`
inside Sailjail. Daily phone-key logs record the granted period, first
successful hold, every D-Bus failure, and display status (`0` unknown, `1` off,
`2` dimmed, `3` on), separately from Qt app lifecycle. Periodic wakeups cannot
preserve an authenticated GATT session and are not used.

Rust is the only log writer: it owns daily append handles, pruning, retention
and the 10 MiB daily cap. Each line is written before `log` returns, so what
came before a crash or a kill is in the file: a short append at a low rate,
which the runtime's tasks also make. Go's callbacks enqueue diagnostics
(observation kind 6) for the session's maintenance task, which logs them.
Overflow is counted and reported; private key material is not diagnostic data.

A run that ends badly leaves traces next to the daily logs (`crashlog.rs`): the
phone's system journal keeps only about 90 s, so a crash at night would leave
none. A Rust panic is a bug, and nothing recovers from it: the app is built
with `panic = "abort"`, so the process ends rather than carry on from the
state the bug left. Before that the panic hook writes it to the daily log, with
its thread and, on the runtime, its task ID, leaves a `crashed` file with the
message, and posts a system notification that the phone key stopped: nothing
restarts the app. At the next start the `crashed` file is logged and a second
notification says the phone key had been off. The process's stderr goes to `stderr-YYYY-MM-DD.log`, where Go
and Qt print their fatal errors, and where a SIGTERM leaves a line; the daily
log no longer copies its lines there. A `running` marker is removed on a clean
exit: found at the next start, it is logged as a run that crashed, was killed or
hung.

Phone-key events are also published on the session bus through
`org.electriceel.PhoneKey1`, including the fork's settled `presence_inside`
notification. See [phone-key-events.md](phone-key-events.md) for the signal
contract and integration examples.

The runtime serializes a single three-minute departure deadline per VIN/session.
It leaves `presence_far` immediate and emits `presence_away_confirmed` if no
`presence_inside` cancels the wait. Stops, restarts, identity changes and app
exit discard the deadline. Automagic hotspot flows only perform their respective
actions; no shared-state tokens or concurrent flow timers are required.

Settings exports an embedded Automagic import preset to a fresh Documents
folder through a bounded Rust background task. Qt supplies the platform's
Documents path and displays completion; filesystem work runs independently of
both control and BLE processing. Automagic handles importing and daemon reload.
The app needs neither cross-app configuration access nor a custom permission.
Runtime completion channels carry the serializable `Notification` enum, with
typed link states and internal session-generation metadata. JSON serialization
happens only when delivering a notification through the Qt C ABI; internal
dispatch does not use string tags or `serde_json::Value` lookups.

## Bluetooth experimental mode

Letting the phone sleep needs bluetoothd started with `-E`, which exposes
`Adapter1.ConnectDevice` (and also loads BlueZ's other experimental plugins).
Settings → Phone key detects it by introspecting the first adapter and shows
the root command (`devel-su`) to enable or undo it. The command writes a
systemd drop-in, `/etc/systemd/system/bluetooth.service.d/electriceel-experimental.conf`,
that repeats the stock `ExecStart` (Sailfish 5.2, BlueZ 5.87) with `-E`, then
reloads systemd and restarts Bluetooth. A drop-in rather than
`Experimental = true` in `main.conf`: on Sailfish every `/etc/bluetooth` file
belongs to the device adaptation package without being marked `%config`, so
an OS update would silently replace it, and BlueZ reads no `main.conf.d`.
Undo by deleting the drop-in and restarting Bluetooth. ElectricEel must be
reopened after either change: the watcher probes for `ConnectDevice` when
it starts (and notices it disappearing at the next failed call).

## Away from the car: Home Assistant

Settings → **Away from the car** chooses how commands reach the car out of
Bluetooth range (`remote` in `config.json`): not at all (the default), or
through Home Assistant's Tesla Fleet integration (`tesla_fleet`), which
sends them through Tesla's servers; or through Tesla's Fleet API directly
(below).

- **When.** A command goes through Home Assistant when it is set up, the
  phone key has no link to the car at that moment, and Home Assistant can do
  it (`ha.rs` `plan`). In range, Bluetooth is always used. What the
  integration does not offer (keys, schedules, state queries, valet and
  guest modes, ...) still goes over Bluetooth, and fails as before when the
  car is away.
- **Which entity.** Entity IDs come from names in Home Assistant's language
  (`lock.model_3_serratura`), so they are not guessed: connecting reads Home
  Assistant's entity registry over its WebSocket API (the REST API does not
  serve it) and keeps the car's Tesla Fleet entities by the integration's
  fixed keys, from their unique IDs `<VIN>-<key>` (`vehicle_state_locked`,
  `charge_state_charge_limit_soc`, `vehicle_state_ft`, ...). Disabled
  entities and other cars are left out. The map is saved in the config, with
  Home Assistant's temperature unit; connecting again refreshes it, with the
  saved token when the field is left empty.
- **The dashboard's status** comes from Home Assistant out of range: the
  same four reads it makes over Bluetooth (`body-controller-state`, `state
  closures/climate/charge`) are answered from the entities' states
  (`GET /api/states/<entity>`), in the shape of the car's replies, so the
  dashboard reads them unchanged. What Home Assistant does not know now
  (`unavailable`) is left out; temperatures are converted from Home
  Assistant's unit. The dashboard then does not wait for the car: it
  refreshes on opening when its reading is a minute old, and labels it
  "through Home Assistant", since it is Home Assistant's latest reading.
- **Tesla Fleet Telemetry.** When Home Assistant also has the Tesla Fleet
  Telemetry integration (`tesla_telemetry`, unique IDs
  `<VIN>_<key>_telemetry`), connecting keeps its entities too, under keys
  starting `telemetry.` (`telemetry.binary_sensor.lock`), logs which it
  found, and Settings counts them apart from the controls. Status reads prefer them: the car pushes them as they change,
  and they keep their last value through a Home Assistant restart. Each
  field falls back to Tesla Fleet's when telemetry has no entity for it or
  does not know it now; climate always comes from Tesla Fleet (telemetry
  has no climate setting). Telemetry's lock is a binary sensor of the lock
  class, on when unlocked; its doors, trunks and windows are on when open.
  It reads only: commands stay with `tesla_fleet`, and a setup with
  telemetry alone has status but no commands.
- **Two entities may share a key** (the charging sensor and switch are both
  `charge_state_charging_state`): the map is by type and key
  (`switch.charge_state_charging_state`), the type being the service's.
- **The cache, and Wake.** Status reads never reach the car: they read
  Home Assistant's states, which the integration refreshes by polling the
  car every 10 minutes, without waking it. After Home Assistant starts with
  the car asleep, they are `unknown` until the car is read, and the reads
  say so. Wake through Home Assistant then asks it to read the car at once
  (`homeassistant.update_entity` on the lock: the car's entities share one
  reading), rather than at the next poll.
- **Time.** Home Assistant answers a service call once it is done, and the
  integration first wakes a sleeping car (waiting up to 30 s, besides its
  calls to Tesla): calls may take 90 s; status reads, 30 s.
- **Calls.** Each command is one or more REST service calls
  (`POST /api/services/lock/unlock` with `entity_id`), with the token as a
  bearer. Home Assistant's errors are shown as it gives them.
- **The token** is a long-lived access token, kept in Sailfish Secrets
  (`home_assistant_token`, next to the private key; `keyvault.c` takes the
  secret's name), never in the config or the UI. It is read from there once,
  on the first command, which may show the unlock prompt.
- **Off and forget.** "Bluetooth only" keeps Home Assistant's address, the
  car's entities and the token (`remote.mode` beside `remote.home_assistant`
  in the config): someone saving mobile data turns it back on without
  connecting again. Only "Forget Home Assistant", behind a remorse timer,
  deletes the token from Sailfish Secrets (`electric_eel_vault_delete`) and
  the settings.

## Away from the car: Tesla's Fleet API

For those without Home Assistant (`fleet.rs`), with the user's own
developer app at developer.tesla.com.

- **Login.** OAuth's authorization code flow with PKCE, in a
  `Sailfish.WebView` page (`FleetLoginPage.qml`, Sailjail's `WebView`
  permission). The page stops at the redirect address registered in the
  app and hands it back, so nothing need be served there; the core checks
  the login's state and exchanges the code. That exchange is the only use of
  the client secret (Tesla authenticates clients only by `client_secret_post`),
  which is not kept: refreshing needs only the client ID.
- **Tokens.** The refresh token is in Sailfish Secrets
  (`fleet_refresh_token`), the access token only in memory, refreshed 5
  minutes before it expires. Refresh tokens are single use: the new one is
  saved before the access token is used, and refreshes are serialized (a
  second at once would spend a spent token). One unused for 3 months
  expires: Settings asks to log in again.
- **The car.** A login checks the car is on the account with the list of
  its cars, which never wakes a car.
- **Signing.** Commands are signed with the phone key, as over Bluetooth:
  Tesla relays a command signed by any key the car knows (tested with a key
  Tesla never registered for the app), so the app's own key is not needed.
- **Commands.** Out of Bluetooth range, a command runs on an *internet
  link*: an id with `EE_INTERNET_LINK` (the top bit) set, on which the Go
  library authenticates as vehicle-command's internet connector does
  (HMAC, 10 s latency). Rust carries each of its messages to
  `api/1/vehicles/{vin}/signed_command` and the car's answer back
  (`fleet::serve_link`); its requests come on their own channel, so the
  radio's link never takes them. The vehicle session is ended before and
  after, so neither link reuses the other's. Key management stays on
  Bluetooth.
- **Sessions.** Every message through Tesla is billed, and a fresh session
  costs a handshake before the command. The Go library keeps the car's
  sessions between internet links (vehicle-command's `cache`, in memory,
  never used by Bluetooth links), so a command is one `signed_command`. A
  stale one (the car slept, or Bluetooth used the key since) is refused
  with fresh session info, and vehicle-command retries, as its own tools
  with a session cache do.
- **Status.** The dashboard's four status reads come from one
  `vehicle_data` (charge, climate and vehicle state), shared for 30
  seconds and dropped by any command through Tesla; `fleet::status` turns
  it into the car's own replies, as `ha::read` does. Its `vehicle_name`
  names the car. The dashboard reads it on opening when the last reading
  is more than five minutes old, or on Refresh.
- **Waking.** A command or status read first asks Tesla for the car's
  state (its record: never wakes it, and free, unlike a refused request).
  Asleep, it fails saying so: waking costs the most of Tesla's budget, so
  only Wake does it (`wake_up`, then the state until online, up to a
  minute).

## Links

ElectricEel opens two kinds of links: `https://tesla.com/_ak/<domain>`, with
which an app such as Home Assistant's Tesla Fleet asks for a key to the car
(Tesla's own app handles the same link from a QR code), and map links, which
go to the navigation page and on to the car. Its `.desktop` entry declares
them, and other apps' links offer ElectricEel next to the browser. How the
system hands them over was found by testing on the phone (Sailfish 5.2), as
the documentation does not say:

- **Hosts, not paths.** `MimeType=x-url-handler/<host>` claims every link
  of that host (`libcontentaction`'s `actionsForUrl`), so only hosts that
  serve maps or Tesla are listed: not `www.google.com`, which would offer
  ElectricEel for every Google link. `x-scheme-handler/geo` adds `geo:`
  URIs. Other `tesla.com` pages are handed back with `Qt.openUrlExternally`,
  so the chooser shows once more: the sandbox does not let a Harbour app
  call the browser's D-Bus interface (Sailjail's permissions keep it for
  Jolla's apps), and the call is dropped without an error.
- **A D-Bus call, with Sailjail's activation.** Lipstick calls
  `org.electriceel.Link1.openUrl(as)` on `/org/electriceel/Link`
  (`X-Maemo-Service/Object-Path/Method`). When ElectricEel is not running,
  Sailjail starts it for the call (`ExecDBus=harbour-electric-eel` in
  `[X-Sailjail]`, the bare name the Harbour validator allows; Sailjail
  generates the D-Bus service file at run time), and the call waits until
  the app owns its name. The receiver (`src/linkreceiver.h`) is registered
  from C++ before QML loads, as QML's adaptors claim the name: a call
  arriving first would find no object.
- **Not `Exec=… %u`.** That starts the app with the link as an argument, and
  Sailfish Secrets identifies apps by their command line: the key storage
  then refused the app as another one, and the phone key did not start.
  With the app running, `invoker --single-instance` only raises its window,
  and the link is lost.
- **A reboot** (or a lipstick restart) makes lipstick see a changed entry.

The key an app publishes is at
`https://<domain>/.well-known/appspecific/com.tesla.3p.public-key.pem`
(`appkey.rs`: a host name only, https, at most 8 KiB, a P-256 public key).
`AppKeyPage.qml` shows the domain and the key's fingerprint, and adds it as
Tesla's own app does: role fleet manager (`ROLE_FM`), no form factor
(`KEY_FORM_FACTOR_UNKNOWN`), as the car's key list showed after Tesla's app
enrolled the same key. Added as an owner `cloud_key` before, Tesla's servers
did not report the key paired, and Fleet Telemetry would not stream; after
Tesla's app re-enrolled it, they did (whether for the role and form factor,
or because Tesla's app also tells Tesla's servers, that test cannot tell).
A fleet manager cannot add or remove keys. The `add-key` is signed by this
phone's owner key over Bluetooth: the phone key must be connected to the
car.

## Update check

`helper/src/update.rs`. Settings → **Check for updates**, on by default. Once a
day the core asks GitHub's API for the latest release
(`/repos/nappa85/ElectricEel/releases/latest`) and, when its tag is newer than
this build, the UI posts a notification (`UpdateNotification.qml`) with three
actions: open the release page, skip this version, don't check again. Nothing
else goes over the internet: no identifier is sent, but GitHub sees the
phone's IP address.

- **Never wakes the phone.** The task looks again after each hour of the
  runtime's clock, which stops while the phone sleeps, and checks only when a
  day has passed on the wall clock since the last successful check (saved in
  `update-checked`, beside `config.json`). A failed check, for example with no
  network, is tried at the next look.
- **The setting** is `update_check` in `config.json`: `{"mode":"off"}` or
  `{"mode":"on"}`, with `"skip":"x.y.z"` after "Skip this version", so that
  only a newer release notifies again. Turning the check back on keeps a
  skipped release; turning it off forgets it. A value this build does not
  understand resets the setting, never the rest of the file.
- **HTTP** is reqwest, on the app's Tokio runtime, with rustls. Its crypto is
  graviola (`rustls-graviola`, by rustls' author): Rust and assembly, so the
  phone's build needs no C compiler (reqwest's default, aws-lc-rs, is a large
  C library), and it includes post-quantum key exchange. It needs the `aes`,
  `pmull`, `sha2` and `neon` CPU features on aarch64 and asserts them at first
  use; a CPU without them skips the update check, with a log line, rather
  than end the app. Certificates are checked against the phone's own store
  (`rustls-platform-verifier`).
- **The notification's actions** call back over the app's D-Bus name, as the
  status notification's do. They take no arguments and act only on the release
  the core reported, since any session process can call them. The release page
  is built from the version, not taken from GitHub's answer.

## What's new

`helper/src/changelog.rs`, `ChangelogPage.qml`. The changes shown are the
RPM spec's `%changelog`, built into the core (`include_str!`), so the
changelog is written once, in English, and the release job's check that its
newest entry is the tagged version also covers what the app shows. The
packager's name and address are not kept.

- **Once per version.** The config's `seen_version` is the version whose
  changes were shown. A new install starts at its own version, so it shows
  nothing; a config from before this setting reads as `""`, an update, which
  shows the running version's changes. When it differs from the running
  version, `config_loaded` says `changelog_pending`, and the window
  (`ChangelogLauncher.qml`) asks for the versions after it (`changelog`,
  `unseen`), then shows them the first time it is in the foreground (the
  phone key may start the app in the background), and marks them seen
  (`changelog_seen`). It shows them at most once per run: `changelog_pending`
  turns false only with the next `config_loaded`.
- **Any time** from Settings → About, under the version: all versions.
- **One version.** The core is linked into the app and built from the same
  checkout, so Settings shows a single version; `make-app-bundle.sh` refuses
  a build whose `.pro` and `Cargo.toml` versions differ.

## Source layout

```
helper/src/{app,runtime,cpukeepalive,lib,core,ffi,config,commands,share,error}.rs
helper/src/{tesla_ble,protocol_client,protocol_commands,phone_key,keys,keylog}.rs
helper/src/ble.rs                 a session: the radio and the protocol library
helper/src/bluez/                 org.bluez D-Bus transport (tests: a fake BlueZ)
helper/src/unlock.rs              asks for a locked key after the phone unlock
helper/src/update.rs              the once-a-day update check (GitHub releases)
helper/src/changelog.rs           "What's new", from the RPM spec's %changelog
helper/src/vault.rs               private key storage (Sailfish Secrets / tests)
app/src/keyvault.c                Sailfish Secrets C API client for vault.rs
helper/src/cover_action.rs        cover quick-action allow-list
helper/src/automagic.rs           Documents export of the embedded import preset
helper/src/notification.rs        typed runtime-to-Qt notification contract
docs/automagic-hotspot/           canonical hotspot sources/actions/flows
helper/session/abi/              public C ABI and C smoke test
helper/session/cmd/teslable/     Go c-shared entrypoint
helper/session/library/          protocol operations, link adapter, auth responder
helper/session/thirdparty/vehicle-command/   patched upstream (see vehicle-command-patch.md)
app/src/teslaclient.{h,cpp}      UI-only action/notification adapter
app/qml/{harbour-electric-eel.qml,cover/CoverPage.qml,pages/*.qml,js/*.js}
app/translations/                qsTr catalogs (see translations.md)
app/rpm/harbour-electric-eel.spec
helper/make-app-bundle.sh        stages Rust staticlib + private Go library
helper/build-go-library-sdk.sh   cgo cross-build against Sailfish's libc
```

`app/thirdparty/` and `app/lib/` are build output (gitignored),
regenerated by `make-app-bundle.sh`. The Rust staticlib targets
`aarch64-unknown-linux-gnu` (glibc, links against Qt); the Go library uses cgo
and the Sailfish target toolchain. The installed library has 0644 permissions;
both installed ELF files are stripped for Harbour.
