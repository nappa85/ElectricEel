# Formal verification

Three tools, for three kinds of question: [Kani](#kani-the-code) proves
properties of the Rust code itself, function by function; [Quint](#quint-the-phone-key-lifecycle)
checks the design of the phone-key lifecycle, where several tasks
interact, and of [the radio](#quint-the-radio-while-the-phone-sleeps);
[Miri](#miri-the-unsafe-code) runs the unit tests looking for undefined
behaviour in the `unsafe` code.

## Kani: the code

Parts of the Rust core are checked with [Kani](https://model-checking.github.io/kani/),
a bounded model checker. A Kani proof looks like a unit test, but its inputs
are symbolic: `kani::any()` stands for every value of its type at once, and
Kani proves the assertions hold for all of them, or produces a
counterexample. Panics, arithmetic overflow and out-of-bounds slicing are
checked everywhere without any assertion.

The proofs run on the code the app ships. They live in a `proofs.rs` child
module beside the code they check, compiled only under `cfg(kani)`, so
normal builds and tests do not see them.

### Running

```sh
cargo install --locked kani-verifier@0.69.0   # once; pinned, as in CI
cargo kani setup                              # once; downloads Kani's toolchain
cd helper
cargo kani -j 4 --output-format terse         # every proof
cargo kani --harness proximity_policy         # one proof
```

Kani compiles with its own nightly toolchain, not `rust-toolchain.toml`.
`kani::cover!` statements in the proofs show the interesting cases are
reachable, so a proof cannot pass by assuming everything away: each must
report `SATISFIED`.

### What is proved

| Proof | Property |
| --- | --- |
| `phone_key::proofs::proximity_policy` | Over every sequence of 6 calls, any timing and any argument: a connection is only allowed to the target of the latest advertisement, if it was not "far" and is at most 4 s old; retries back off 1, 2, 4, … 60 s, or after a dropped link come 1 s later at the earliest, however many dropped before, and only once the car is heard again; "near" needs a strong advertisement or a live link first and lasts at most 15 s past the latest presence; departure is reported only for a near car and never early; no target is kept while away. |
| `phone_key::proofs::proximity_invariant_holds_at_start`, `proximity_invariant_is_inductive` | The same policy without a bound on the number of calls, by induction: a new `Proximity` satisfies an invariant (no target while away, a near car has been seen, no stored time in the future, a retry pending exactly while there is a backoff of 1, 2, 4 … 60 s), and any call at any later time keeps it. Each call also keeps its promise: a car not seen for 15 s always departs, departure is reported only for a near car, no connection is allowed within 1 s of a failure, and after a dropped link the retry is due in exactly 1 s. |
| `phone_key::proofs::away_deadline_matches_specification` | `AwayDeadline` matches a specification written over the whole call history (with and without a VIN, two generations, 5 calls): a departure is confirmed 180 s after the first `Far`, never early, never twice, never for another session, never after `Inside`, `Stopped` or `Restarted`. |
| `phone_key::proofs::retry_awake_policy` | Over every sequence of 6 calls, any timing and any inputs, against the call history: the phone is kept awake for retries only while the car is near and the key not connected, and at most 60 s from the first call of that approach; every approach starts awake; once released, it stays released until the approach ends. |
| `phone_key::proofs::retry_awake_is_inductive` | The same without a bound on the number of calls: a call continuing an approach never moves its start, so the 60 s cap counts from the approach's first call, and any other call clears it. |
| `phone_key::proofs::inside_needs_settled_link_and_fresh_report` | "Inside" needs a link up for 45 s and a fresh (≤ 30 s) positive vehicle report. |
| `lifecycle::proofs::start_decisions`, `maintenance_decisions` | The lifecycle rules: presence is left alone only while it runs, never started without a paired VIN and key, and retired first exactly when it was started but died; only a `Stopped` of the current generation counts, and a restart needs the phone key on, a due retry and presence not running. |
| `config::proofs::config_version_round_trips_and_orders` | Every schema byte round-trips, and only bytes above the current schema count as newer (so a newer config is never rewritten). |
| `config::proofs::notification_actions_keep_first_distinct_choices` | The quick-action list keeps the first 3 distinct choices in order, and normalizing is idempotent. |
| `framing::proofs::next_message_is_what_the_length_says` | For any bytes from the car, up to more than the longest message (1,024 bytes): nothing panics, a message is exactly the bytes its length announces, a longer length is refused, and what is kept waiting is always shorter than one message. |
| `framing::proofs::split_messages_come_back` | Two framed messages (2 bytes and 1, any content) come back whole, once and in order, wherever the stream is split in two and with the longest gap allowed (1 s). |
| `framing::proofs::a_gap_starts_over` | Once the gap is longer, whatever 3 bytes were waiting do not affect the next message. |
| `ids::proofs::vin_parses_exactly_iso_3779` | `Vin` accepts exactly 17 characters of `A-HJ-NPR-Z0-9` (the regex it replaced) and keeps them as given; they are ASCII, so printing a `Vin` never panics. |
| `ids::proofs::address_parses_exactly_bluez_format` | `BtAddress` accepts exactly `BlueZ`'s `AA:BB:CC:DD:EE:FF` format and prints back as its input. |
| `ids::proofs::address_text_round_trips` | Every `BtAddress` prints in that format and parses back to itself, and distinct addresses print differently. |
| `ids::proofs::key_name_at_full_length`, `key_name_short_texts`, `key_name_over_limit_is_rejected` | `KeyName` accepts exactly what the regex it replaced did (`^[A-Za-z0-9 ._-]*$` on trimmed text, at most 64 bytes) and reads back as its input: proved at the full 64 bytes, at every length up to 4 (empty and one-character edge cases), and by rejecting any 65-byte text. |
| `ids::proofs::other_lengths_are_rejected` | Both parsers reject every text that is not 17 bytes (checked up to 18). The 17-byte proofs above use ASCII text: a non-ASCII byte fails the same per-byte check as any other excluded byte. |
| `keylog::proofs::days_from_civil_never_panics` | No log file name can make the retention date arithmetic overflow. Kani found that a name with a huge year (`phone-key-9223372036854775807-03-01.log`) did: years are now limited to the four digits log names have. |
| `protocol_commands::proofs::accepted_temperatures_are_within_car_range` | Every accepted temperature, Celsius or Fahrenheit, is within 15–28 °C. |
| `protocol_commands::proofs::delay_never_panics_and_is_at_most_an_hour` | No `f64` (NaN, infinities, negative zero) panics the delay conversion; accepted delays are at most one hour. |
| `protocol_commands::proofs::unit_split_never_panics` | Splitting a unit suffix never panics on any UTF-8 text. |

### Exhaustive tests instead of proofs

When an input domain is small, a unit test that walks all of it proves as
much as Kani and runs faster than the SAT solver: that every date from
0000-01-01 to 9999-12-31 maps to its exact day count is checked that way
(`keylog::tests::days_from_civil_counts_every_calendar_day`). Kani symbolic
64-bit division over the same range did not finish in 10 minutes.

### Limits

- **Bounded.** Call sequences, list lengths and strings are bounded (the
  constants at the top of each proof). Properties beyond the bound are
  covered by the unit tests, not proved, except where an inductive proof
  removes the bound (`proximity_invariant_is_inductive`).
- **Time.** `Proximity`, `AwayDeadline` and `RetryAwake` are generic over a
  `Moment` (`Instant` in the app) so the proofs can use a symbolic clock; the
  clock mirrors `Instant`'s overflow panic and saturating `duration_since`.
- **Framing.** The rule for one message is proved at full size; putting
  blocks together in a growing buffer only for the short messages above.
- **Out of reach.** Regex matching (log redaction), float
  parsing, p256 key handling, file I/O, threads, and the Go and Qt sides are
  not modelled. Concurrency and lifecycle across threads are checked with
  the Quint model below instead.

## Quint: the phone-key lifecycle

`helper/model/phone_key_lifecycle.qnt` is a [Quint](https://quint-lang.org/)
model of how presence is started, stopped and restarted: `Core`
(`core.rs`), `ProtocolClient` (`protocol_client.rs`) and the runtime's two
loops (`runtime.rs`). Unlike the Kani proofs it does not run the Rust code:
it restates the design. Two things keep the two in step:

- **Shared rules.** The lifecycle's decisions are pure functions in
  `helper/src/lifecycle.rs` (when to start, when to restart, which events
  are stale). `Core` and the runtime only gather facts and carry them out,
  and the model states the same three rules under matching names
  (`startDecision`, `maintainDecision`, `isCurrent`).
- **Trace replay.** `core::replay_tests::code_follows_the_lifecycle_model`
  replays 40 committed model runs (`helper/model/traces`) against `Core`
  over the fake Go library and compares the state after every step (see
  [below](#trace-replay)). A change to either side that the other does not
  follow fails `cargo test`.

Each step of the model is one atomic piece of a thread's or a task's work.
The BLE executor's steps are what it does while holding `phone_key_gate`;
where it lets go of the gate mid-operation (between maintenance and the
restart, after a resume, around the NFC wait of pairing) the operation is
split in two, so the others can act in between. The others are the control
loop task, the presence controller task, the Go library (whose sessions can
fail at any moment) and the GUI thread (shutdown).

### Running

```sh
npm install --prefix ~/.local/share/quint @informalsystems/quint@0.35.1   # once; pinned, as in CI
cd helper/model
quint run phone_key_lifecycle.qnt --invariant=safety --max-steps=25       # random simulation, seconds
JAVA_HOME=/path/to/jdk-17-or-later \
  quint verify phone_key_lifecycle.qnt --invariant=safety --max-steps=10  # every interleaving, ~4 min
```

(`quint` is `~/.local/share/quint/node_modules/.bin/quint` after the install
above.) `quint verify` downloads Apalache on first use; it needs Java 17 or
later. A single property can be checked by name instead of `safety`.

### Trace replay

`helper/model/generate-traces.sh` writes the traces with `quint run --mbt`,
which records in every state the action taken and the random choices made.
They are runs of `replayStep` rather than `step`: the real presence
controller reacts to a failed session or a shutdown in its own task,
promptly but not at a moment a test can choose, so in `replayStep` its
reaction comes in the same step. Every other action is the same one the
exhaustive check uses.

For each step the replay does the action for real (starting, maintenance,
a resume, which keeps a link a command left up on a session that runs,
pairing in its three parts, settings, key generation, a
command, a session failing, draining events, shutdown) with the fake
library scripted from the model's choices (a start or stop that fails, a
pairing the car refuses), then compares configuration, key, the phone-key
flags, retry, generation, mode, the session slot, the controller task
and queued `Stopped` events.

After changing the model, regenerate and commit the traces
(`QUINT=... helper/model/generate-traces.sh`); CI checks they are current.
The seeds are fixed, so the same model gives the same traces.

### What is checked

For every interleaving of up to 10 steps (`quint verify`), from any
initial configuration (VIN set or not, paired or not, key or not):

| Property | Meaning |
| --- | --- |
| `presenceIdentity` | Presence only ever runs for the configured, paired VIN and the current key. |
| `enabledOnlyWhenEligible` | The CPU lease is only wanted for a paired VIN with a key. |
| `controllerIsCurrent` | A running presence controller always belongs to the current session generation. |
| `lossIsNoticed` | Lost presence is never forgotten: whenever the phone key is on and the executor is between operations, presence works or a restart is already on its way. |
| `noStaleRetire` | A stale `Stopped` event never retires presence that works. |
| `shutdownIsClean` | After shutdown no controller runs, no session is open and no lease is wanted. |

The model found that `noStaleRetire` did not hold. If presence died just
before pairing, its `Stopped` event could still be waiting for the
executor when pairing restarted presence in the same generation, and the
executor then retired the fresh presence and restarted it once more.
Pairing now retires the session after stopping presence, as key
generation already did
(`core::tests::stopped_before_pairing_cannot_retire_presence_started_by_pairing`
replays the trace).

The replay in turn found the model wrong: the real controller turns
presence `mode` off whenever it exits, and the model only did so on a
watcher failure. The model now follows the code, and the exhaustive check
was repeated on it.

### Limits

- **A model, checked against the code by example.** The replay covers
  the 40 committed runs, not every behaviour; a difference outside them
  goes unnoticed until a trace reaches it. The timing of the real
  controller's reactions is not replayed (see `replayStep`).
- **Bounded.** `quint verify` covers interleavings of up to 10 steps;
  longer runs are only sampled by `quint run`.
- **Abstracted.** Time is reduced to "the retry deadline is due or not";
  the lease task, events other than `Stopped`, the vault, vehicle
  addresses and the add-key-request restart inside `ProtocolClient::run`
  are left out. Lock ordering (deadlocks) is not modelled.

## Quint: the radio while the phone sleeps

`helper/model/radio.qnt` models the radio with "Let the phone sleep" on and
the car waited for by address: the watcher (`bluez/watcher.rs`), the link
and how it ends (`bluez/link.rs`), the radio's connect and disconnect
(`bluez/radio.rs`), the presence controller's connect, retry and
keep-awake decisions (`protocol_client.rs`, `phone_key.rs` `Proximity` and
`RetryAwake`) and the lease rule (`core.rs` `cpu_lease_wanted`). BlueZ, the
car and the phone's suspend are the environment: the car comes and goes,
links come up and drop at any moment, requests fail at once or time out,
and the Go library may give up on a link during any operation. Like the
lifecycle model it restates the code, and a [trace replay](#replaying-the-radio-model)
checks that the two stay in step.

Time is reduced to "a deadline is due or not", and every deadline is
measured in awake time: a suspended phone runs no timers (`Instant` stops
in suspend), and the kernel's 40 s limit on a pending connection counts
awake time too. Only Bluetooth events wake it: a connection that completes
or fails, a link that drops, an advertisement while discovery runs.

### Running

```sh
cd helper/model
quint run radio.qnt --invariant=safety --max-steps=30                  # random simulation, seconds
JAVA_HOME=/path/to/jdk-17-or-later \
  quint verify radio.qnt --invariant=safety --max-steps=10             # every interleaving, ~3.5 min
quint run radio.qnt --invariant=sleepHasWaker --max-steps=30 --mbt     # a counterexample, see below
```

### Replaying the radio model

`helper/model/generate-traces.sh` also writes 30 runs of the radio model's
`replayStep` to `helper/model/radio-traces` (fixed seed; CI checks they
are current). `bluez::replay_tests::code_follows_the_radio_model` runs each
one against the phone key as the app runs it: `ProtocolClient`'s presence
controller, the radio (watcher, connect, link) over the fake bluetoothd
with `ConnectDevice`, and the fake Go library. Presence and the watcher
run on a frozen clock (`clock.rs`), so no deadline passes unless the
trace says so.

The code reacts to an event in its own tasks, promptly but not at a
moment a test can pick. In `replayStep` these reactions (the watcher
resuming, the link's task seeing a drop or Go's close, the controller's
pass, a connection, a handshake, a status poll) all come before the next
event or deadline. The replay does each event for real: the car in range
or not (whether `Device1.Connect` succeeds), a pending request that
completes or fails, a link that drops, an advertisement. It makes each
deadline pass by moving that one deadline into the past: the watcher's
retry wait, hold refresh and the age of its pending request, and the
controller's target age, retry backoff, departure, keep-awake cap and
status poll. The model's choices script the fake Go library before the
event they follow: a handshake or status poll that fails, and whether Go
closes the link as unusable. Then the replay waits for the code to reach
the model's state and stay there, and compares the link to the car, the
watcher (paused, pending request, fast failures, discovery), requests left
to bluetoothd, the link and Go's close, the links reported lost, the
phone key (connected, near, target, retry, keep-awake episode), whether
the CPU lease is wanted (`cpu_lease_wanted`), and that every scripted Go
outcome was used. A run takes about 25 s.

The replay found four places where the code's threads raced, so that the
outcome depended on timing; the code now does one thing each time:

- **A connection to a link that was already gone paused the watcher
  first.** Pausing abandons the request the watcher has pending, and
  bluetoothd turns the requests after an abandoned one down until it gives
  up on it. The connection now checks that a reported link is still up
  before it pauses the watcher.
- **A link was reported twice when it came up**: on its `Connected`
  signal, and on the reply to the watcher's request, which field logs show
  130 to 380 ms later. If the connection made between the two failed, the
  second report brought back the target the failure had dropped. A link is
  now reported once.
- **After a link was lost, presence retried at once on the target from
  before it**: the gone link, or an advertisement already used. That
  paused the watcher just as the link's end resumed it, and whether the
  request the watcher had just made reached bluetoothd depended on thread
  timing. A lost link now takes its target with it
  (`Proximity::link_lost`), as a failed connection already did.
- **A status poll that found the key disconnected left the reconnection
  to the controller's next tick**, a timer, which stops in suspend. The
  next pass now follows at once.

It also found the model wrong: the model chose between adopting the
watcher's link and `Device1.Connect` by whether the watcher had fallen
back to discovery, the code by the target. The model now keeps the target's
kind.

### What is checked

For every interleaving of up to 10 steps (`quint verify`, in CI):

| Property | Meaning |
| --- | --- |
| `watcherFollowsLink` | The watcher never stays paused once there is no link: with no operation running and no link up, it looks for the car or a `Resume` is on its way. |
| `noClosedLinkReused` | An operation never goes on over a link the Go library has closed. |
| `goCloseHonoured` | A link Go closed ends the way Go said, unless the car dropped it first: an unusable link is not released silently. |
| `lossReportedOnce` | A dropped or unusable link is reported exactly once, a released one never. |
| `keyNeedsLink` | Once the controller has read its observations, the phone key never believes it is connected without a link. |

To see that the properties can fail, three earlier bugs were put back into
a copy of the model one at a time: a link Go closed counted as usable
(`Link::is_up` before the fix), our close overtaking Go's "unusable", and a
link that ends without resuming the watcher. Random simulation found a
violation of `safety` for each.

### What does not hold: `sleepHasWaker`

`sleepHasWaker` asks that while the phone sleeps, something will wake it
when it has to act: a connection request is pending, discovery runs, or the
key is connected. It is not part of `safety`, because it fails in two ways,
both in the shipped code (0.5.5 too):

- **The wait after a fast failure.** A request that fails at once is
  repeated after a wait of 2 s, doubling up to 30 s (`Pending::Waiting`).
  The wait is a timer; when the car is not near, nothing keeps the phone
  awake, so it can suspend with no request pending, and a car arriving
  then wakes nothing. Apalache finds it in 2 steps. The 0.5.5 logs of
  15-17 December show it 28 to 55 times a day: the phone fell asleep less
  than 2 s of awake time after a fast failure, so before the retry, for 7
  to 23 minutes a day in all and up to 189 s at a time. Other wakeups add
  up the awake time, so the retry is late, not lost. A request refused
  because Bluetooth is off is the exception: switching Bluetooth on ends the
  wait, and such refusals do not count towards falling back to discovery.
- **The `RetryAwake` cap.** With the car near and its link up and held, a
  connection retry still in its backoff and the 60 s of `RetryAwake` used,
  the phone sleeps with nothing left to wake it: the link is already up,
  and the retry is a timer. That is the 0.5.2 field case the keep-awake was
  added for, back once the cap is spent.

### Limits

- **A model, checked against the code by example.** The replay covers the
  30 committed runs, not every behaviour. Each deadline is made to pass on
  its own, so how long each one is, and their order in real time, is not
  checked; the controller's 1 s tick does not run. Reactions are replayed
  only where the code settles the same way whatever their order.
- **Bounded.** `quint verify` covers interleavings of up to 10 steps;
  longer runs are only sampled by `quint run`.
- **Abstracted.** One configuration (sleep allowed, `ConnectDevice`
  available, the car's address known); no watcher start or failure, no
  D-Bus connection loss, no `Device1.Connect` fallback or `AlreadyExists`
  handling, no message traffic on the link, no cancellation. Fast failures
  fall back to discovery after 2 instead of 20. The model's fixed timing
  facts: a held link is reported again (every second) before the 4 s and
  15 s presence deadlines.
- **Assumed: work started by an event ends before the phone suspends.**
  Queued commands and observations, a connection the controller can start
  at once and an operation in progress all keep the model awake. The field
  logs show events handled promptly; an operation that waits on its own
  timers (polling for services) could in fact be suspended in the middle.
- **BlueZ and the car are assumptions.** That an advertisement during
  discovery wakes the phone, for example, comes from the field logs, not
  from a specification.

## Miri: the unsafe code

[Miri](https://github.com/rust-lang/miri) runs the unit tests in an
interpreter that checks every memory access: dangling and misaligned
pointers, reads of uninitialized memory, data races, leaks, and the
aliasing rules (Stacked Borrows) that `unsafe` code must keep. It covers
the C ABI glue in `tesla_ble.rs` (callbacks, raw pointers, the fake Go
library), `ffi.rs`, `protocol_client.rs` and the libc calls in
`keylog.rs`.

```sh
rustup toolchain install nightly-2026-12-24 --component miri,rust-src   # once; pinned, as in CI
cargo install --locked cargo-nextest@0.9.154                            # once; pinned, as in CI
cd helper
MIRIFLAGS=-Zmiri-disable-isolation cargo +nightly-2026-12-24 miri nextest run --all-features --lib \
    -E 'test(/^(tesla_ble|protocol_client|ffi|keylog|suspendlog|core|runtime)::/)'
```

nextest runs each test in its own process, so the interpreted tests run on
every core at once instead of one after the other.

Only the modules with `unsafe` code, or calling into it, are run: Miri
interprets every instruction, and the whole suite takes well over half an
hour, most of it in code where it would only re-check the standard
library.

Miri found that a `Session` kept its callback state in a `Box` while Go's
callback thread read the same state through a raw pointer: a `Box` claims
unique access, so the compiler could have assumed nothing else touched
it. The state is now an `Arc`, with Go holding a reference of its own
until `destroy` returns.

Tests Miri cannot run are marked `#[cfg_attr(miri, ignore = "...")]` with the
reason: tests on the async runtime (Tokio runs under Miri, but its worker
threads outlive the test, which Miri reports at exit, and its real-time waits
are too slow there), loading a shared library, the kernel clocks and `/sys` of
the suspend log, and tests too slow under the interpreter. `Core` is async,
so its tests drive it with `rt::test_block_on`: under Miri that is a runtime of
the test's own, on its thread, which leaves nothing running when the test
ends. Only a test whose work runs on the shared runtime's tasks (a protocol
session) is marked as above. The CPU keepalive
tests, which start a D-Bus daemon, are outside the modules above. `fsync` is
skipped under Miri (`config::sync`), which only affects durability, not memory.
Out of reach are the C side of the vault (`keyvault.c`), the Go library and Qt.

