# Formal verification

Three tools, for three kinds of question: [Kani](#kani-the-code) proves
properties of the Rust code itself, function by function; [Quint](#quint-the-phone-key-lifecycle)
checks the design of the phone-key lifecycle, where several threads
interact; [Miri](#miri-the-unsafe-code) runs the unit tests looking for
undefined behaviour in the `unsafe` code.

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
cargo install --locked kani-verifier@0.68.0   # once; pinned, as in CI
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

Each step of the model is one atomic piece of a thread's work. The BLE
executor's steps are what it does while holding `phone_key_gate`; where it
lets go of the gate mid-operation (between maintenance and the restart,
after a resume, around the NFC wait of pairing) the operation is split in
two, so other threads can act in between. The other threads are the
control loop, the presence controller, the Go library (whose sessions can
fail at any moment) and the GUI thread (shutdown).

### Running

```sh
npm install --prefix ~/.local/share/quint @informalsystems/quint@0.35.0   # once; pinned, as in CI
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
controller reacts to a failed session or a shutdown on its own thread,
promptly but not at a moment a test can choose, so in `replayStep` its
reaction comes in the same step. Every other action is the same one the
exhaustive check uses.

For each step the replay does the action for real (starting, maintenance,
a resume, pairing in its three parts, settings, key generation, a
command, a session failing, draining events, shutdown) with the fake
library scripted from the model's choices (a start or stop that fails, a
pairing the car refuses), then compares configuration, key, the phone-key
flags, retry, generation, mode, the session slot, the controller thread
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
  the lease thread, events other than `Stopped`, the vault, vehicle
  addresses and the add-key-request restart inside `ProtocolClient::run`
  are left out. Lock ordering (deadlocks) is not modelled.

## Miri: the unsafe code

[Miri](https://github.com/rust-lang/miri) runs the unit tests in an
interpreter that checks every memory access: dangling and misaligned
pointers, reads of uninitialized memory, data races, leaks, and the
aliasing rules (Stacked Borrows) that `unsafe` code must keep. It covers
the C ABI glue in `tesla_ble.rs` (callbacks, raw pointers, the fake Go
library), `ffi.rs`, `protocol_client.rs` and the libc calls in
`keylog.rs`.

```sh
rustup toolchain install nightly-2026-11-24 --component miri,rust-src   # once; pinned, as in CI
cargo install --locked cargo-nextest@0.9.152                            # once; pinned, as in CI
cd helper
MIRIFLAGS=-Zmiri-disable-isolation cargo +nightly-2026-11-24 miri nextest run --all-features --lib \
    -E 'test(/^(tesla_ble|protocol_client|ffi|keylog|suspendlog|core|runtime|review_round3_tests)::/)'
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

Tests Miri cannot run are marked `#[cfg_attr(miri, ignore = "...")]` with
the reason: `async-io` timers (Miri has no `timerfd`), loading a shared
library, the kernel clocks and `/sys` of the suspend log, and tests too
slow under the interpreter. The CPU keepalive tests, which start a D-Bus
daemon, are outside the modules above. `fsync` is skipped under Miri
(`config::sync`), which only affects durability, not memory. Out of reach
are the C side of the vault (`keyvault.c`), the Go library and Qt.

