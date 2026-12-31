# Architecture

Single Harbour RPM (`harbour-electric-eel`). No system service, no
capabilities, no `devel-su` install. Sailjail permissions:
`Bluetooth;Documents;Internet;Secrets;WebView` (`Documents` covers the
`Documents/ElectricEel` phone-key logs; `Secrets` the private key and the
Home Assistant and Tesla tokens, see [Private key](#private-key);
`Internet` the [update check](#update-check), the keys apps publish
([Links](#links)), [Home Assistant](#away-from-the-car-home-assistant) and
[Tesla's Fleet API](#away-from-the-car-teslas-fleet-api); `WebView` the
Tesla login page).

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
  lifecycle work. Commands that go through Home Assistant or Tesla
  (`Core::route`, the one place the way is decided) run on a third task:
  their network waits (up to 90 s) hold up no Bluetooth work, and quitting
  drops the one under way. Each task checks the route again when a
  command's turn comes and hands it to the other if it changed (the phone
  key connected, or lost the car).
- **One command at a time** (`runtime.rs` `Slot`), whichever way it goes:
  a command (or a shared destination, a key generated, a pairing) asked
  for while another runs is not
  queued but refused at once (`EXIT_BUSY`), so none can land after one
  asked for later (an unlock through a slow Home Assistant after a lock at
  the car). The UI shows the command running and waits for it
  (`TeslaClient.actionRunning`, set for any command but the dashboard's
  status; `CommandRunner.qml`, whose `busy` says a refusal, and a car
  list refused so reads again once none runs); a timeout holds the slot for the command's
  whole time limit. A command a page no longer awaits (a schedule's place
  typed while the car's location is read) still holds it: the schedule
  dialog saves only once it ended. Only the dashboard's status read gives
  way (a Diagnostics read is the user's, and is waited for): an action
  asked for meanwhile takes its place, and cuts it short
  when it goes through the internet (the request let go: the internet
  worker reads the way it found for it, never turning to Bluetooth there,
  where cutting it would drop the link); over Bluetooth
  it stops after the part being read (cutting a part would drop the car's
  link: Go disconnects on a cancelled operation), so the action runs right
  after it. A reading cut short or refused reads again once what held the
  place ended (an action, or a reading of another page), 3 s later: past
  Rust's own read 2.5 s after an action that asks for it, which is then
  the one read, not a second one (through Tesla both would be billed). The
  car's name comes with the status: over Bluetooth, while unknown, Rust
  reads it after the parts, once every part was read (the infotainment
  awake), giving an action its place as the parts do; through Tesla it is
  in the data. A command of the dashboard's own for it held the one
  command's place. A dashboard action's failure is shown in place
  of the status until the next action, a command that went through from
  anywhere (the cover, the notification), or Refresh Status.
- **The dashboard's status is one command** (`status`, `Core::read_status`),
  not one read per part: its four parts (the body controller: lock and
  doors, answering while the infotainment sleeps; closures, climate,
  charge) are read the way commands go now: through Tesla one
  `vehicle_data`, through Home Assistant every entity at once, over
  Bluetooth one read after another (the protocol's `GetVehicleData` can
  ask for several categories at once; vehicle-command asks one, and the
  car answering several is untested). Over Bluetooth it stops early rather
  than wait out each part's time limit (`Core::bluetooth_status`): no link
  left after a part failed (the car away, the phone key off) ends it, as
  does an infotainment part unanswered (asleep: the others are the same
  domain) and an action asked for. The reply is one JSON object by
  part, those not read under `errors` (the infotainment asleep: the lock
  and doors are still shown, its error said); `VehicleState.mergeStatus`
  merges it with each part's own merge.
  A signed command through Tesla has fixed limits: 20 s to connect, 20 s
  for the command (about 45 s at most with the disconnect). The UI queues
  are bounded at 64. Presence events wake the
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
  threads or backend timers: Sailfish never reports `ApplicationSuspended`,
  so Rust tells a system suspend at the next application-state change from
  the phone's time asleep (`suspendlog::asleep`, boot time less monotonic
  time) having grown more than 10 s: a clock set forward does not move it.
  QML's timers only order or space the UI's own work, none touching the
  car on its own: the dashboard's label age, a read a configuration's
  properties ask for together (one, `configRefresh`), one after a read
  an action interrupted, and Silica's remorse countdowns. QML pages: FirstPage (dashboard +
  categories), CategoryPage (generic command list, following the live
  dashboard status), ArgumentDialog (per-command form: translated field
  names and choices, time and file pickers), ResultPage (a reply as
  label/value rows), KeysPage (the car's keys, added, named and removed
  there: the car keeps no names, its Locks screen gets them from Tesla's
  servers, so ElectricEel keeps its own in the config's `key_names`, by
  the key's point: an add reads its key once and names that point once the
  car has it, an app key's too, so leaving its page early loses no name;
  a setting Rust did not save is said, `setting_not_saved`: Settings
  shows what is saved again, and keeps the failure said through the
  configuration read after it, until the same setting is saved
  (`setting_saved` for that setting, not another's) or the next save. A
  field focused before the configuration first came is still filled from
  it (left empty, the VIN would save empty: another car for Rust), and
  Save waits for the answer to the save before. A save says "Saving..." at once, as
  it waits its turn behind a command over Bluetooth; and the key pages say a name not saved, an
  add's after its answer, so "Key added" does not cover it; this phone's
  key is marked by the configuration's `point`, its hex),
  SchedulesPage and ScheduleDialog (charge and preconditioning schedules:
  days, times, the car's location), PairingPage, SettingsPage,
  NavigationPage, with shared `ConfigErrorBanner.qml`, `RemoteSettings.qml`
  (Settings' "Away from the car"), `TimePicker.qml`, `NoteLabel.qml` (the
  pages' small wrapped notes, plain text: one may show what a server
  said), `CarListPage.qml`
  (the Keys and Schedules pages' list: its read, the changes, the list read
  again after each, failed ones too (one timed out may have been done), a
  failed read said apart from the change before it; its text is `message`,
  as Silica's own `Page.status` runs a removal's remorse timer when the
  page is left; a removal counts down on the page's `RemorsePopup` (one
  at a time: Silica's drops a first action unsaid when given a second,
  so nothing else starts meanwhile; Settings' forgets alike, Pairing's
  Replace Key, and a catalog command that cannot be undone, Erase Guest
  Data: `Catalog.confirmed`, `RemorseGuard.qml`), not
  its row's, as the list read again after an earlier one replaces the rows),
  `CommandRunner.qml` (a page's car commands, one at a time: one asked for
  while another runs is refused, as Rust refuses it; `idle` while none
  runs here nor anywhere else; every page running car commands, the cover
  and the status notification go through it, the dashboard's own status
  reads apart; a new VIN cancels it, on every page, as the reply due is
  the car before's, and says so (`cancelled`), for the page to drop what
  it said of it; the key and schedule lists drop the car before's and read
  the new one's),
  `js/CommandText.js` and `js/CommandResult.js` (the car's protojson replies
  made readable). The dialog's fields keep their own values: a Repeater
  hands each delegate a copy of its model element, so values written there
  never reached the dialog. `app/tests/qml` runs the dialogs in a real QML
  engine, with stand-ins for the Sailfish components. CI's engine is Qt 5.15, the phone's 5.6: `qt56_compat_test.cjs` fails on what came after 5.6 (`Qt.callLater`, imports past QtQuick 2.6, ES6 syntax). Configuration-load failures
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
  `runtime_observe`, `electric_eel_app_main`, and `fleet_is_redirect`, the
  Tesla login page's question whether an address is the redirect it waits
  for, answered by the same code the login's finish uses):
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

`helper/session/abi/tesla_ble.h` defines ABI v5 (v5: the schedule-add
operations' added argument), its version once (`EE_ABI_VERSION`): Go, the
C smoke test and the Qt runtime test use it, and a Rust test checks
`tesla_ble.rs`'s copy against it. Rust checks the private library's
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
resume (the app back in front after the phone slept) ends the session only
without a link up: a phone-key link that is up, on a session that runs, is
kept (`Core::handle_resume`), as the link itself can wake the phone, and
one lost meanwhile is found by presence's status poll, due by then. A
resume that ends it starts the next session at once: a late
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
thread; `helper/src/vault.rs` wraps it. Each read, store or delete has one
deadline for all its D-Bus calls (30 s, 60 s when it may prompt; a store is
up to four calls): quitting allows that much, and a store cut between its
delete and its set would lose the secret.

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
  on the first start after an upgrade (see below). Replace Key is offered
  only when Rust says the stored key cannot be used (`KeyUnusable`,
  `key_generated`'s `unusable`), never for another failure (a busy
  refusal, a locked vault); the page offers nothing while any command
  runs, and its key generation and pairing carry their own request IDs,
  so a second one refused (the page opened again) does not end the first. The daemon refuses to
  overwrite a secret, so a replacement deletes the old one first; if the
  write fails, the core reloads what the vault holds.
- If the startup read fails (prompt dismissed, daemon unavailable), the key
  is reported as stored but locked, never as missing, so Generate Key cannot
  silently unpair the phone. A command or key generation, started by the user,
  reads again and may prompt, and so does returning to the app (not within 10 s
  of the last prompt: dismissing it brings the app to the front, which can
  arrive before the dismissal is noted, so the executor asks again when it
  takes the request). The background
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
none. A Rust panic is a bug, and nothing recovers from it: the app stops
rather than carry on from the state the bug left, but cleanly. The panic
hook runs for every panic, on whatever task or thread, so none dies
unnoticed, and asks the app to stop (`runtime.rs` `Stop`, also asked when
one of the three workers ends before its time); the UI is told
(`core_stopped`), quits, and the runtime shuts down as at any quit: the
phone key stopped, the sessions closed, the control loop's tasks ended
(their network waits cancelled, their writes finished, a token refresh
and its save run out), all within `SHUTDOWN_LIMIT` (a request's 30 s and
the vault's 60 s, the longest waits, and 10 s), past which it logs
where it was stuck and aborts. The stop is made, and given to the panic
hook, before the runtime's first task; one asked before the UI observes
(a panic at startup) is said to it as it does, instead of the snapshot.
A panic in a function C++ or Go calls into still aborts at once: Rust
cannot unwind there. The panic hook first writes it to the daily log, with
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
  phone key does not reach the car at that moment
  (`Core::phone_key_reaches_car`: no link, and the car not heard in the
  last seconds; heard, it goes over Bluetooth, which connects as the
  command goes, so a command tapped as the phone wakes beside the car does
  not go to Tesla, which would find the car asleep or have no coverage;
  one sent to Tesla that finds the car asleep or offline while the phone
  key hears it by then, or whose phone key linked meanwhile, is handed to
  Bluetooth, which wakes it for free: back on the Bluetooth queue, its
  place kept (`Dispatched::Back`), never run over Bluetooth on the internet
  worker, where a settings save would cut it;
  one over Bluetooth that was never sent, its link not up or its
  handshake failed (the edge of range: `RunOutcome::not_sent`), is then
  tried the way out of range, which can do it, Tesla's answer standing
  there, asleep included, and its link, if still up, no reason to hand it
  back, on the internet worker, its place kept
  (`Dispatched::Away`); not once the app is quitting, and a connect cut by
  the quit is not "not sent"; one that may have run is never tried again;
  on the internet worker a command keeps the way found for it, never asked
  again there, where it could turn Bluetooth and, not sent, be left
  unanswered; the dashboard's status read is the exception: one Bluetooth
  did not send says so and is not tried the way out of range, as through
  Tesla it would be a billed read for a status, not a command)
  (a handshake the car
  refused or left unanswered on a live link keeps it: only a link found
  gone is lost; without the phone key, a command's link lost is noticed at
  once, not at the 90 s idle disconnect), and the car's entities
  can do it (`ha.rs` `supports`: each of its service calls has its entity;
  a status read, some entity). In range, Bluetooth is always used. What the
  entities do not offer (keys, schedules, state queries, valet and guest
  modes, any command with telemetry alone, ...) still goes over Bluetooth,
  and fails as before when the car is away. Volume Up and Down are not
  sent there either: Home Assistant steps the volume from the level it read
  last, read again for no press (unknown or at the end it does nothing and
  answers done; stale, it sets another volume); Set Volume is.
- **Which entity.** Entity IDs come from names in Home Assistant's language
  (`lock.model_3_serratura`), so they are not guessed: connecting reads Home
  Assistant's entity registry over its WebSocket API (the REST API does not
  serve it) and keeps the car's Tesla Fleet entities by the integration's
  fixed keys, from their unique IDs `<VIN>-<key>` (`vehicle_state_locked`,
  `charge_state_charge_limit_soc`, `vehicle_state_ft`, ...). Disabled
  entities and other cars are left out. The map is saved in the config, with
  Home Assistant's temperature unit; connecting again refreshes it, with the
  saved token when the field is left empty (not written again). A new VIN
  clears it: another car's entities never take this one's commands, until
  connected again; a VIN changed while connecting saves nothing, and
  connecting and forgetting are serialized, so the later one wins. A new
  token is stored bound to its address (`core/bound.rs`, below): its
  address and entities then not saved, it never goes to the old address,
  and connecting again is asked for. Connected with the token not stored
  yet (the vault refused), Settings says so: it is stored again when next
  used, and lost if the app quits before. A
  forget the secure storage refuses is reported (`forgotten`), and Settings
  shows the settings it kept again, with the error.
- **The dashboard's status** comes from Home Assistant out of range: the
  same four parts it reads over Bluetooth (`body-controller-state`, `state
  closures/climate/charge`) are answered from the entities' states
  (`GET /api/states/<entity>`, every entity of the four read once: the
  first alone, so a refused token fails once, then six at a time, the
  first failure ending the reading without waiting for the rest:
  `ha::read_all`), in the shape of the car's replies, so the dashboard
  reads them unchanged. What Home Assistant does not know now
  (`unavailable`) is left out, and the dashboard keeps what it showed, with
  its age: the age shown is that of the oldest value shown (`readAt` in
  `VehicleState.js`), not of the last reply; temperatures are converted
  from Home Assistant's unit. The dashboard then does not wait for the car: it
  refreshes on opening when it last read the car a minute ago (once: a
  read starting clears every refresh due, so opening the app and the phone
  key connecting do not read twice; five through
  Tesla: `VehicleState.lastReadAt`, not the oldest value's age, which a
  value left out keeps), and labels it
  "through Home Assistant", since it is Home Assistant's latest reading.
  The label goes by the way Rust says each read went (`via` in
  `command_finished`), not the way it was sent: the phone key may connect
  between the two. A status read never keeps the dashboard's buttons
  disabled: an action takes its place (one command at a time, above).
- **Tesla Fleet Telemetry.** When Home Assistant also has the Tesla Fleet
  Telemetry integration (`tesla_telemetry`, unique IDs
  `<VIN>_<key>_telemetry`), connecting keeps its entities too, under keys
  starting `telemetry.` (`telemetry.binary_sensor.lock`), logs which it
  found, and Settings counts them apart from the controls. Status reads prefer them: the car pushes them as they change,
  and they keep their last value through a Home Assistant restart. Each
  field falls back to Tesla Fleet's when telemetry has no entity for it or
  does not know it now (`ha::telemetry_first`): telemetry is set up to
  replace Tesla Fleet's polling (often turned off with it), and a sleeping
  car's polls only rewrite their last reading, so where telemetry knows a
  value it is the one. Only entities enabled when the car was found are
  used; one disabled since has no state, and Tesla Fleet's is read. A
  telemetry setup that stopped working is to be disabled in Home
  Assistant. A temperature sensor
  set to its own unit is read in it. The replies' field names are one
  struct each in `reply.rs` (`Closures`, `Climate`, `Charge`), for Home
  Assistant's and Tesla's alike. The climate setting always comes from Tesla Fleet (telemetry
  has no climate setting). Telemetry's lock is a binary sensor of the lock
  class, on when unlocked; its doors, trunks and windows are on when open.
  Tesla Fleet's covers read as the car's closures do: opening is open,
  closing closed; a lock locking, unlocking or jammed is unknown.
  It reads only: commands stay with `tesla_fleet`, and a setup with
  telemetry alone has status but no commands.
- **By type and key**: the map's keys are `switch.charge_state_user_charge_enable_request`,
  the type being the service's. A unique ID is not always the entity's
  description key: the charging switch describes `charge_state_charging_state`
  (the sensor's), but its unique ID ends in `charge_state_user_charge_enable_request`
  (tesla_fleet's `switch.py`), and that is what the registry lists.
- **The cache, and Wake.** Status reads never reach the car: they read
  Home Assistant's states, which the integration refreshes by polling the
  car every 10 minutes, without waking it. After Home Assistant starts with
  the car asleep, they are `unknown` until the car is read, and the reads
  say so; but tesla_fleet 2026.12.4's covers (the trunks, the windows,
  the charge port) read `open` then (it computes "closed" as the value
  being closed, and no value is not). While its lock, from the same
  reading, is `unknown`, their states are left out (`fleet_cover`). The
  rear trunk's open and close are one toggle (`actuate_trunk`), skipped by
  the position the integration reads, which, the car asleep, is from
  before it slept: a close from a stale "open" would open a shut trunk.
  So before either, Home Assistant is asked to read the car
  (`update_entity`), and the call is refused (`Unread`) unless that
  worked, the car was read online (`binary_sensor.state` on) and the lock
  is known (an entity gone, 404, is not: Home Assistant answers 200 to an
  update of an entity it no longer has); refused too if the lock or the
  online entity is missing, and (`Disagree`) if Fleet Telemetry's trunk
  reads otherwise. "Online" is not proof of a fresh reading: rate-limited
  by Tesla (429), the integration keeps its last data and the state it
  read, so a reading from before can still pass; only telemetry, when set
  up, is checked against it. Waking the car first (Wake) makes it
  readable. Home Assistant refreshes the car at most once in 10 s (its
  coordinator's debouncer): a refresh asked for within that, as a trunk
  command's right after a Wake, is queued, run when the 10 s end, and
  answered at once; so then the reading is waited for (up to the 10 s and
  10 more for the refresh), not taken for the car unread, and the trunk's
  position after it is the one checked. The position read must be open
  or closed: unknown, the toggle could go either way, and is not sent.
  Missing or gone, the lock and online entities say to find the car
  again in Settings, not to wake it. Wake through
  Home Assistant asks it to read the car first (it skips the wake,
  answering it done, when its reading, maybe minutes old, says online),
  then presses, then asks it to read the car at once
  (`homeassistant.update_entity` on the lock: the car's entities share one
  reading), rather than at the next poll. That reading is best effort: the
  car woke, so Wake succeeded even when it fails, and it is given 10 s,
  not a command's 90, so the queue behind it does not wait on it; a
  failed press is said alone, the readings having changed nothing. A
  command of several calls (both seats) that fails after some were done
  says which were (`PartlyDone`). The rear trunk's open or close, which
  `tesla_fleet` skips when it reads the trunk there already (its command is
  a toggle) while still answering done, fails instead (`Skipped`): the
  reading may be old. An entity Home Assistant no longer has (renamed) is
  said as such, not as a sleeping car. One registry entry another
  integration wrote oddly (a numeric unique ID) is skipped, not the whole
  list. An address pasted with a page's path is saved as its origin. A
  new token never goes to the address before: it is stored for its own
  (`core/bound.rs`, below).
- **Time.** Home Assistant answers a service call once it is done, and the
  integration first wakes a sleeping car (waiting up to 30 s, besides its
  calls to Tesla): calls may take 90 s; status reads, 30 s. Connecting
  takes 10 s at most, so an unreachable server says so at once; finding
  the car's entities, a minute at most (a request's own limit ends at the
  WebSocket's upgrade). The dashboard's status is one command (below), so
  an unreachable server is waited for once a reading, nothing to remember
  between them. Quitting drops a command under way through
  Home Assistant or Tesla rather than wait for it (only those: a key being
  generated finishes), its internet link closed by a guard. The control
  loop's own tasks (a connect, a login, a check, a forget, an app key's
  download; tokio-util's `TaskTracker`) are waited for at quit: their
  network waits end at once (`Core::until_quit`), before anything is
  written, and their writes (the vault's, the config's) finish. Tesla's
  token refresh and its save run as a task of their own
  (`Core::unstoppable`), which a command cut short or quitting does not
  drop: once Tesla answers, the old refresh token is spent, and only the
  new one, saved, keeps the login. Quitting waits for it.
- **Calls.** Each command is one or more REST service calls
  (`POST /api/services/lock/unlock` with `entity_id`), with the token as a
  bearer. Its arguments are read by the Bluetooth path's own parser
  (`protocol_commands::parse`: a temperature in °F, `true` for on, ...)
  and the plan made from those values. A status read asks for all the
  states it may use at once (a dry run of its reader notes each one it
  could ask for), not one after another; the reply is then built from
  them, with no request of its own. Home Assistant's errors are shown
  as it gives them. A call lost after it was sent (no answer in 90 s, a
  dropped connection) may have been carried out: it says so and asks to
  check the car.
  So does a proxy's 502, 504 or Cloudflare's 524: its timeout (nginx's is
  60 s) is under the call's, and Home Assistant may still be running it.
  Home Assistant skips an entity it does not have, or cannot reach, and
  still answers 200: each call's entity is read first, and one gone (404)
  or `unavailable` is refused, not sent (`unknown` is fine: a button's
  state, a sleeping car's). The answer must be the JSON list of states
  changed; and a redirect is never followed (its own client): followed, a
  POST becomes a GET of a captive portal or login page, whose 200 would
  pass for done. Finding the car follows none either, as its WebSocket
  sends the token in a message, which a redirect would carry to whoever
  answers. Every request goes through one function (`ha::exchange`): a
  redirect stops it, said with where it pointed, and an http address moved
  to https on the same host says so, to connect with that; a service call's
  answer lost once sent is said uncertain, a reading's a failure.
- **Secrets kept** (`core/secret.rs`, the token and Tesla's refresh
  token alike): Sailfish Secrets will not overwrite a secret, so a store
  deletes the old one first. One the vault then refuses is kept in memory
  and stored at its next use. Each is stored with what it is for
  (`core/bound.rs`, `{"for": ..., "token": ...}`): Home Assistant's token
  with the origin it was given for, Tesla's refresh token with the app
  (client ID) that logged in. It is used only there: a connect or login
  whose settings were not saved after it (the config's write failed), or a
  command reading between its two writes, finds a token for something else
  and refuses it ("connect again" / "log in again"), never sending it to
  the server before. So the two writes need no order, no lock held across
  them, and no rollback. A bare token, an earlier version's (whose
  rollback kept it with its settings), is taken as the saved settings' and
  stored bound at once. A read or save the vault refused (the unlock prompt dismissed) is not
  tried again for 10 s, as the private key's (`KEY_PROMPT_PAUSE`): the
  dashboard's next reading, or coming back to the app, would bring the
  prompt straight back. A secret kept unsaved is used from memory
  meanwhile.
- **The token** is a long-lived access token, kept in Sailfish Secrets
  (`home_assistant_token`, next to the private key; `keyvault.c` takes the
  secret's name), never in the config or the UI. It is read from there once,
  on the first command, which may show the unlock prompt; behind an async
  lock, so a second caller waits for it without holding up one of the
  runtime's workers.
- **Off and forget.** "Bluetooth only" keeps Home Assistant's address, the
  car's entities and the token (`remote.mode` beside `remote.home_assistant`
  in the config): someone saving mobile data turns it back on without
  connecting again. Only "Forget Home Assistant", behind a remorse timer,
  deletes the token from Sailfish Secrets (`electric_eel_vault_delete`) and
  the settings, and turns the mode off once that worked: Settings saves no
  mode of its own for it, so a refused delete leaves the mode as it was.
  A way chosen in Settings but not set up yet (not connected, not logged
  in) saves nothing: Settings says it is not in effect, and which way
  commands still go; the notes on a way kept go by the one in effect,
  not by the one shown.

## Away from the car: Tesla's Fleet API

For those without Home Assistant (`fleet.rs`), with the user's own
developer app at developer.tesla.com.

- **Login.** OAuth's authorization code flow with PKCE, in a
  `Sailfish.WebView` page (`FleetLoginPage.qml`, Sailjail's `WebView`
  permission), pushed once the page stack is not busy (pushed during
  another page's transition, it would be lost). The page stops at the redirect address registered in the
  app and hands it back, so nothing need be served there; the core checks
  the login's state and exchanges the code. The car check after it
  (`has_car`) refuses the login only on a definite answer: lost to the
  network or Tesla busy (429, 5xx), the login is kept, as its code is
  spent. Every request to Tesla goes without following redirects. That exchange is the only use of
  the client secret (Tesla authenticates clients only by `client_secret_post`),
  which is not kept: refreshing needs only the client ID (the login's copy
  is wiped; the request's JSON and the form sent are copies only freed).
  Once the code is caught, and when the page closes, Tesla's web session
  is cleared (the browser's own "clear cookies and site data",
  `clear-private-data` to the web engine), so a forgotten login does not
  come back by itself. A login left pending (its page's cancel lost to a
  full queue) is wiped after 15 minutes, its client secret with it. A
  login whose settings are not saved is never used with the app before
  (its refresh token is bound to its client ID, `core/bound.rs`): log in
  again is asked for. A code Tesla refuses says so, not that a login
  expired. A login is said to have found the car only when the check did,
  and refused only when it says the car is not on the account or the
  account is in the other region: any other failure (the network, a 408,
  a 429, a 5xx, an answer not understood) keeps the login (the code is
  spent) and says the car was not checked; one whose refresh token the
  vault refused says it is not stored yet.
- **Tokens.** The refresh token is in Sailfish Secrets
  (`fleet_refresh_token`), the access token only in memory, refreshed 5
  minutes before it expires. Refresh tokens are single use: the new one is
  saved before the access token is used (at login too: one the vault
  refuses is kept in memory, as below), and refreshes, logins and logouts
  are serialized, a login holding the lock from its start (a second refresh would spend a spent token; a refresh must
  not bring back a login forgotten or replaced meanwhile). Saving deletes
  the old secret first (Sailfish Secrets will not overwrite one), so a
  refresh token the vault did not take is kept in memory: it is the login,
  used for the next refresh and saved again at the next use. A refresh
  answered without a new refresh token keeps the one spent (OAuth lets
  the server keep it valid), and an `expires_in` written otherwise than a
  whole number (a fraction, a string) is read, or taken as 8 hours: the
  tokens issued are never dropped for its form. An access
  token Tesla refuses before it expires (401) is dropped, and the command
  tried once more with a new one. One unused for 3 months expires: Settings
  asks to log in again.
- **The car.** A login checks the car is on the account with the list of
  its cars, and, the car not on it, with the car's own record (the list is
  paged, 100 cars a page; not on the account, Tesla answers 404): neither
  wakes a car.
- **Signing.** Commands are signed with the phone key, as over Bluetooth:
  Tesla relays a command signed by any key the car knows (tested with a key
  Tesla never registered for the app), so the app's own key is not needed.
- **Commands.** Out of Bluetooth range, a command runs on an *internet
  link*: an id with `EE_INTERNET_LINK` (the top bit) set, on which the Go
  library authenticates as vehicle-command's internet connector does
  (HMAC, 10 s latency). Rust carries each of its messages to
  `api/1/vehicles/{vin}/signed_command` and the car's answer back
  (`fleet::serve_link`); its requests come on their own channel, so the
  radio's link never takes them, and its operations go to the library
  directly, not through the radio (whose Connect would look for the car over
  Bluetooth). The session's car connection is the internet link's alone:
  it is ended after each command (its car sessions kept in Go's cache,
  below), and Bluetooth's never runs on this session (`Its own session`). A request lost after it was sent is uncertain,
  not unsent: it may have run, so it is not repeated. Key management stays
  on Bluetooth.
- **Sessions.** Every message through Tesla is billed, and a fresh session
  costs a handshake before the command. The Go library keeps the car's
  sessions between internet links (vehicle-command's `cache`, in memory,
  never used by Bluetooth links), so a command is one `signed_command`. A
  stale one (the car slept, or Bluetooth used the key since) is refused
  with fresh session info, and vehicle-command retries, as its own tools
  with a session cache do. After an operation through Tesla failed (not
  cancelled), its sessions are not kept (`tesla.go` `staleInternet`): one
  the car keeps refusing would be saved again at each disconnect, and
  every command fail, each billed; the next pays one handshake. The sessions are kept with wall-clock times
  only (`tesla.go` `wallTimeOnly`): the car's clock is reckoned from them,
  and Go's monotonic clock stops while the phone sleeps, so a session kept
  with it would date its next messages behind the car's clock by the time
  asleep, expired for the car (a retry, a second billed message). A command
  through Tesla reads the VIN and key without the phone key's gate: a
  phone key starting (a vault prompt) does not hold it up. Quitting waits
  for its links' stopped servers, which hold the session too, before the
  session is destroyed.
- **Status.** The dashboard's status (one command, below) comes from one
  `vehicle_data` (charge, climate and vehicle state); `fleet::status` turns
  it into the car's own replies, as `ha::read_all` does. Diagnostics' single
  reads are one `vehicle_data` each. Its `vehicle_name`
  names the car. The dashboard reads it on opening when the last reading
  is more than five minutes old, or on Refresh.
- **Waking.** A command or status read first asks Tesla for the car's
  state (its record: never wakes it, and free, unlike a refused request).
  Asleep, it fails saying so: waking costs the most of Tesla's budget, so
  only Wake does it. Wake checks the state first too, and is done at once
  for a car already online; else `wake_up`, then the state until online, up to a
  minute; a check lost to the network, timed out (408), refused for now (429) or failed
  on Tesla's side meanwhile is asked again). A token refused while waiting
  is replaced and the wait goes on: `wake_up`, billed, is sent once. A
  car Tesla reports offline is woken all the same (Wake is the user's, and
  it may come back); still offline at the end, the answer says so (no
  connection to Tesla), not "try again in a minute".
- **Destinations** shared from a map go through Tesla too when logged in
  and away from the car (Home Assistant's integration has none to send),
  and, as a command, when Bluetooth did not send one (`Way`, `Route`, as
  commands: the queue that found the way passes it on, not decided again).
- **The right car.** A command carries the VIN configured when it was asked
  for (`Core::run_for`): one that waited while the VIN changed is refused,
  and one through Tesla is signed for the car whose state it checked or
  not at all.
- **Time asleep counts.** The access token's expiry is on `CLOCK_BOOTTIME`
  (`clock::BootInstant`): `Instant` stops while the phone sleeps, so a
  token from before a night asleep would look fresh. Nothing else Tesla
  answered is kept: the status is one request a reading.
- **Its own session.** Signed commands through Tesla run on a Go session
  of their own (`ProtocolClient::run_over_internet`, `Inner::internet`),
  not the phone key's: the library's session holds one car connection at
  a time, Bluetooth's or an internet link's, so sharing it meant holding
  the radio's lock through each command, ending the phone key's car
  connection first, and keeping the phone key's stops and recycles (a
  resume, a phone-key restart, saving Settings) waiting for the command,
  which they would otherwise cut. Apart, none of that is needed: those
  stops never touch a command through Tesla. The session is kept between
  commands (Go caches the car's sessions in it, sparing a billed
  handshake), made again when the VIN or key changes, and ended at quit.
- **Bluetooth first.** A command meant for Tesla whose phone key connected
  while it got ready (its checks are requests to Tesla) goes over
  Bluetooth instead.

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
  ElectricEel for every Google link, nor `maps.app.goo.gl`, whose short
  links hold no place (the car would get the URL). A Google link shared
  from elsewhere is Google's by its domain, in any country
  (`google.it`, `maps.google.co.uk`; not `google.example.com`); its
  directions' destination is read even with a slash after it. A link of the other map
  hosts with no point nor address in it (an OpenStreetMap `/node/ID`, a
  Waze `to=place.ID`) is refused (`share::opened_map_link`) rather than
  sent to the car as an address; Apple's `coordinate=`/`address=` and
  Waze's `to=ll.` are read. `x-scheme-handler/geo` adds `geo:`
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
- **One page at a time.** Links, and destinations other apps share, wait
  in `harbour-electric-eel.qml` until the page stack is not busy: a page pushed during another's transition is
  lost. `components/StackGate.qml` does the waiting, there and for the Tesla
  login page, Settings' "What's new" and the one shown after an update
  (`ChangelogLauncher.qml`). A link whose page is open already (the navigation page, an app
  key's for the same domain) shows it again (`Links.showOpen`), not a
  second one.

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
actions: open the release page, skip this version, don't check again. No
identifier is sent, but GitHub sees the phone's IP address. The app's other
internet uses are the ones the user sets up or asks for: Home Assistant,
Tesla's Fleet API, and an app's public key from a `tesla.com/_ak` link.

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
  use; graviola is asked first (`graviola::util::is_cpu_supported`, its own
  list), and a CPU without them skips the update check, with a log line,
  rather than end the app. An answer is read up to 1 MiB
  (`http::MAX_ANSWER`; an app's key file, 8 KiB): Home Assistant's,
  Tesla's and GitHub's are kilobytes, and more would fill the phone's
  memory. Certificates are checked against the phone's own store
  (`rustls-platform-verifier`).
- **The notification's actions** call back over the app's D-Bus name, as the
  status notification's do. They take no arguments and act only on the release
  the core reported, since any session process can call them. The release page
  is built from the version, not taken from GitHub's answer.

## What's new

`helper/src/changelog.rs`, `ChangelogPage.qml`. The changes shown are the
RPM spec's `%changelog`, built into the core, so the changelog is written
once, in English, and the release job's check that its newest entry is the
tagged version also covers what the app shows. `build.rs` parses the
`%changelog` (`src/changelog_parse.rs`, which the tests share) and builds
in the finished entries, a static array of `Release` (version, its
number, date and changes, without the packager's name and address):
nothing is parsed or made at run time but the version the user last saw.
The build fails on a changelog the app could not show (an entry without
changes, a date or version it cannot read) or whose newest entry is not
this version's.

- **Once per version.** The config's `seen_version` is the version whose
  changes were shown. A new install starts at its own version, so it shows
  nothing; a config from before this setting reads as `""`, an update, which
  shows the running version's changes. When it differs from the running
  version, `config_loaded` says `changelog_pending`, and the window
  (`ChangelogLauncher.qml`) asks for the versions after it (`changelog`,
  `unseen`), then shows them the first time it is in the foreground (the
  phone key may start the app in the background), and marks them seen
  (`changelog_seen`). It shows them at most once per run: `changelog_pending`
  turns false only with the next `config_loaded`. A request the queue
  refused (`changelogFailed`) marks nothing and is made again the next time
  the app is in front.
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
helper/src/core/remote.rs         the core's side of Home Assistant and Tesla
helper/src/{ha,fleet,reply,http,appkey}.rs   Home Assistant, Tesla's Fleet API,
                                  their status replies, HTTP client, app keys
helper/src/vault.rs               private key storage (Sailfish Secrets / tests)
helper/src/test_server.rs         tests' HTTP servers (the fakes of Tesla, Home
                                  Assistant, GitHub and key hosts are handlers)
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
