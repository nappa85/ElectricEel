# Tesla BLE C ABI

Public header: `helper/session/abi/tesla_ble.h`.

The production Harbour application uses the private Go library through the Rust
wrapper. ABI v5 covers operations, the link (Bluetooth's, or an internet link
carried over Tesla's servers), observations and diagnostics. The
library has no Bluetooth of its own: Rust owns the radio. The former standalone
daemon and its legacy transport have been removed.

## Current operations

- Vehicle session on the link Rust opened, with VCSEC or infotainment
  authentication.
- Explicit disconnection.
- VCSEC body-controller state (protobuf-derived JSON with defaults emitted).
- Navigation to typed GPS coordinates or destination text.
- Enable/disable the independent passive-entry authentication responder.
- Submit enrollment and verify requested-key enrollment/authentication.
- Execute the full BLE command catalogue with typed integer/enum, floating-point
  and byte parameters. Fleet-only `rename-key`/`product-info` report unsupported.
- Read signer public-point bytes for key-identity verification without Bluetooth.

There is no automatic connection on a query, idle timer, proximity state machine,
key-file I/O, presence controller or application reconnect schedule in the new
library. Rust supplies a VIN and a 32-byte big-endian P-256 private scalar. Go
copies and validates those inputs before create returns.

## The link

Rust's radio (`helper/src/bluez`) keeps the GATT link. vehicle-command reaches it
through its own transport interface, `connector.Connector`, implemented by
`helper/session/library/link.go`. Messages cross whole: Rust adds the length
prefix and splits them into blocks, and puts the car's notifications together.

| From Rust | Meaning |
| --- | --- |
| `ee_link_open(link)` | A link is up; the next `EE_CONNECT` uses it. Links are numbered, increasing, one at a time. |
| `ee_link_receive(link, message)` | The car sent a message. In order, from the link's task. |
| `ee_link_sent(link, send, result, detail)` | Answers `EE_LINK_SEND`. |
| `ee_link_down(link)` | The link is gone, whoever ended it. |

| Callback | Meaning |
| --- | --- |
| `EE_LINK_SEND` | Send `payload` over `link`; `request` numbers the send. |
| `EE_LINK_CLOSE` | End `link`: `value` 0, Go is done with it; 1, its stream can no longer be trusted. |

- **A send ends in one of three ways.** `EE_SENT`; `EE_NOT_SENT`, when the car
  cannot have received it; `EE_SEND_UNCERTAIN`, when it may have. Only a
  rejected block length proves that a block did not arrive, so any other failed
  write is uncertain. So is a send whose deadline passes or whose link drops
  while Go waits. The operation then reports `EE_UNCERTAIN`, and the link is
  ended: its stream may hold part of a message.
- **Neither side waits for the other to stop.** Go's send also ends with its
  deadline, a cancellation or `ee_link_down`. Rust answers sends and delivers
  messages from the link's own task, never from a callback.
- `EE_LINK_CLOSE` comes before the completion of the operation that gave up on
  the link. Rust ends the link later, in its own task, but no longer uses it
  from the callback on.
- Calls and callbacks for another link than the current one are ignored, so late
  ones are harmless.

## Internet links

A link whose id has `EE_INTERNET_LINK` (bit 63) set is carried over Tesla's
Fleet API instead of Bluetooth, for commands out of range. The same calls and
callbacks serve it: Rust posts each `EE_LINK_SEND` payload to
`api/1/vehicles/{vin}/signed_command` and hands the car's answer back with
`ee_link_receive` (`helper/src/fleet.rs` `serve_link`). Its ids are numbered
apart from the radio's.

- **Authentication.** On an internet link Go authenticates as
  vehicle-command's internet connector does (HMAC, a longer allowed
  latency), not as over Bluetooth (GCM).
- **Its own session.** Rust runs internet links on a session of their own
  (`ProtocolClient::run_over_internet`), never the phone key's: on the
  phone key's, the radio's link would take its requests. On that session
  the requests of internet links come on their own channel
  (`Session::internet_events`).
- **Sends.** `EE_NOT_SENT` when the request never left the phone,
  `EE_SEND_UNCERTAIN` when it may have reached Tesla (a lost answer): the
  operation then reports `EE_UNCERTAIN` and is not repeated.
- **The car's sessions** are kept between internet links, in memory
  (vehicle-command's cache, with wall-clock times: Go's monotonic clock
  stops while the phone sleeps), so a command is one billed message. After
  an operation on an internet link failed (not cancelled), they are
  dropped: the next link makes them anew.

Rust's `protocol_client.rs` owns the controller/retry/idle tasks and pairing
orchestration. `phone_key.rs` holds pure proximity/inside policy;
`protocol_commands.rs` is the single command-argument validator (ranges, arity,
units) and builds the typed operations; `keys.rs` owns
RustCrypto P-256 and compatible SEC1/PKCS8 persistence. Go's passive responder
attaches before authentication and is independent of foreground operations.

## Async and lifetime contract

- Create performs no Bluetooth I/O and emits no callbacks.
- Handles identify sessions; requests use nonzero, strictly increasing IDs.
- Submit copies all input bytes and returns immediately with admission status.
- Empty `ee_bytes` are `{NULL, 0}` in both directions. Go holds `data` as a
  pointer: a non-null invalid one (such as Rust's `0x1` for an empty slice)
  aborts the process when Go copies that goroutine's stack.
- One operation is admitted at a time. Rust owns higher-level queues and policy.
- Rejected submissions do not emit completion; accepted operations emit one
  terminal completion under normal/recoverable execution.
- Completion can race submit return. Register Rust pending state before calling C.
- Callbacks are serialized per session and run on Go-managed threads. They copy
  data into Rust channels; they do not perform file I/O, call Qt, block or re-enter
  the library. Buffers are borrowed only until the callback returns.
- Operation results distinguish cancellation, timeout, not-connected, Bluetooth
  off, authentication failure (including `ErrKeyNotPaired` and inactive-key
  faults), internal bugs and uncertain success. Radio-off and adapter errors are
  permanent and not retried. A command on a dropped link reports not-connected
  and never reconnects silently. Cancellation cannot undo a sent vehicle
  command.
- Dropping the Rust operation future requests cancellation. The completion still
  drains even if that future's receiver has gone away.
- Stop is asynchronous and idempotent. It rejects new work and cancels active work.
- Destroy requires stop first and blocks until backend teardown and return from
  the stopped callback. Only then may Rust free the callback context.
- A stuck teardown or teardown panic does not fabricate a successful stopped
  barrier. Ownership remains alive; this failure needs diagnostics and repair.
- Successfully loaded Go libraries stay loaded for the application's lifetime.
  The Rust loader is unsafe because callers must trust both code and ABI signatures.

Rust ends a session in three steps (`protocol_client::close`): `Session::stop`
(non-blocking), then `close`, which waits until the car is disconnected and the
radio has cleaned up, then Drop, which calls `ee_session_destroy` and blocks
until no callback still runs. Only then is the callback data freed. Drop runs
under `rt::blocking`, so a worker hands its other tasks over while it waits.

## Fault handling

Recoverable operation panics produce a diagnostic with panic value, Go stack,
operation and request ID, then an internal-bug completion and session stop. Rust
does not accept further operations on faulted state. Teardown panics are logged
without claiming resources were released. This does not contain fatal Go runtime
errors or all dependency-owned goroutine panics.

There is no process-global Go logger, and Go writes no log files. Diagnostics
arrive as observations of kind 6 on a bounded Rust channel. Rust maintenance
writes them to the daily logger; overflow is counted/reported. Logger detachment waits for
borrowed callbacks before releasing their context.

The radio's reports (advertisements, link drops, watcher failures) join the same
queue on the Rust side. Advertisements coalesce. Other raw observation overflow faults the session
rather than silently losing an authoritative transition. Derived phone-key
snapshots coalesce by kind; stopped state has a separate priority slot. Command
completions and stop/destroy ownership barriers are never lossy queues.

## Host verification

CI runs these on every push (`ffi` job in `.github/workflows/ci.yml`). From the
repository root, with any scratch directory:

```sh
out="$(mktemp -d)"
CC=gcc GOEXPERIMENT=cgocheck2 bash helper/session/build-library.sh "$out/libteslable.so"
TESLA_BLE_TEST_LIBRARY="$out/libteslable.so" \
  cargo test --locked --manifest-path helper/Cargo.toml --lib --features runtime -- --include-ignored
cargo clippy --locked --manifest-path helper/Cargo.toml --lib --features app-entry -- -D warnings
```

From `helper/session` (same `$out`):

```sh
CC=gcc go test -race ./...
gcc -Wall -Wextra -Werror -I abi abi/smoke.c \
  -L "$out" -lteslable -Wl,-rpath,"$out" \
  -pthread -o "$out/teslable-smoke"
"$out/teslable-smoke"
```

The C smoke test and Rust integration tests call the real Go library without
Bluetooth. `teslas_library_talks_over_rusts_link` runs the whole chain against a
fake BlueZ on a private `dbus-daemon`: an authentication request from the car, a
handshake to it, a failed write and dropped links. The others verify configuration rejection, typed outcomes, ID handling,
copied inputs and stop/destroy behaviour. Go race tests additionally exercise
cancellation, submit/stop races, panic diagnostics and callback-return barriers.

## Sailfish target proof

On 2026-10-13 the library was cross-built using the locally available
`coderus/sailfishos-platform-sdk-aarch64` image and the
`SailfishOS-5.2.0.15-aarch64` target. The real C smoke executable passed under
Scratchbox2's target execution environment.

The Qt runtime integration test also passes under SDK target execution: the real
Rust entrypoint, Qt adapter and Go runtime coexist, Go callbacks return typed
public-key data and shutdown crosses the callback-return barrier. This is not a
substitute for a real-device Sailjail/Bluetooth field pass.

Use host Go outside sb2 with its C compiler wrapped by sb2:

```sh
GOOS=linux GOARCH=arm64 CGO_ENABLED=1 \
  CC='sb2 -t SailfishOS-5.2.0.15-aarch64 gcc' \
  go build -buildmode=c-shared -o /home/mersdk/build/libteslable.so ./cmd/teslable
```

The source, Go installation/module cache, build output and `TMPDIR` must be
accessible under paths visible to both the host tools and sb2 (paths under
`/home/mersdk` worked). Running the host Go executable itself inside sb2 did not.
Read-only checkouts mounted with a different owner need `-buildvcs=false`;
both `helper/build-go-library-sdk.sh` and `helper/session/build-library.sh`
build with `-buildvcs=false -trimpath`.

ELF inspection found AArch64 shared-object output, `NODELETE`, dependencies on
`libc.so.6` and `libresolv.so.2`, and required GLIBC versions through 2.34. That
proves compatibility with the SDK used for this check, not every older Sailfish
release. The moderator's 5.1 target and actual device/Sailjail behaviour still
require a field pass. The rebuilt RPM passes all Harbour sections on SDK 5.2.

## Application packaging

`helper/make-app-bundle.sh` stages Rust and invokes `helper/build-go-library-sdk.sh`
to cross-build/strip Go with the SDK compiler. qmake installs only
`lib/libteslable.so`, so stale `app/bin` products cannot ship. The RPM strips both
ELF files and installs the private library as 0644. Narrow private-library metadata
exclusions retain allowed Qt/system dependencies; explicit Qt package requirements
and versioned runtime requirements are removed.

Hardware verification and outstanding field checks are tracked in
[ble-field-test.md](ble-field-test.md) and [limitations.md](limitations.md).
