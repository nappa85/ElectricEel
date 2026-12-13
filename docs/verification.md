# Formal verification (Kani)

Parts of the Rust core are checked with [Kani](https://model-checking.github.io/kani/),
a bounded model checker. A Kani proof looks like a unit test, but its inputs
are symbolic: `kani::any()` stands for every value of its type at once, and
Kani proves the assertions hold for all of them, or produces a
counterexample. Panics, arithmetic overflow and out-of-bounds slicing are
checked everywhere without any assertion.

The proofs run on the code the app ships. They live in a `proofs.rs` child
module beside the code they check, compiled only under `cfg(kani)`, so
normal builds and tests do not see them.

## Running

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

## What is proved

| Proof | Property |
| --- | --- |
| `phone_key::proofs::proximity_policy` | Over every sequence of 6 calls, any timing and any argument: a connection is only allowed to the target of the latest advertisement, if it was not "far" and is at most 4 s old; retries back off 1, 2, 4, … 60 s; "near" needs a strong advertisement or a live link first and lasts at most 15 s past the latest presence; departure is reported only for a near car and never early; no target is kept while away. |
| `phone_key::proofs::away_deadline_matches_specification` | `AwayDeadline` matches a specification written over the whole call history (with and without a VIN, two generations, 5 calls): a departure is confirmed 180 s after the first `Far`, never early, never twice, never for another session, never after `Inside`, `Stopped` or `Restarted`. |
| `phone_key::proofs::inside_needs_settled_link_and_fresh_report` | "Inside" needs a link up for 45 s and a fresh (≤ 30 s) positive vehicle report. |
| `config::proofs::config_version_round_trips_and_orders` | Every schema byte round-trips, and only bytes above the current schema count as newer (so a newer config is never rewritten). |
| `config::proofs::notification_actions_keep_first_distinct_choices` | The quick-action list keeps the first 3 distinct choices in order, and normalizing is idempotent. |
| `ids::proofs::vin_parses_exactly_iso_3779` | `Vin` accepts exactly 17 characters of `A-HJ-NPR-Z0-9` (the regex it replaced) and keeps them as given; they are ASCII, so printing a `Vin` never panics. |
| `ids::proofs::address_parses_exactly_bluez_format` | `BtAddress` accepts exactly `BlueZ`'s `AA:BB:CC:DD:EE:FF` format and prints back as its input. |
| `ids::proofs::address_text_round_trips` | Every `BtAddress` prints in that format and parses back to itself, and distinct addresses print differently. |
| `ids::proofs::key_name_at_full_length`, `key_name_short_texts`, `key_name_over_limit_is_rejected` | `KeyName` accepts exactly what the regex it replaced did (`^[A-Za-z0-9 ._-]*$` on trimmed text, at most 64 bytes) and reads back as its input: proved at the full 64 bytes, at every length up to 4 (empty and one-character edge cases), and by rejecting any 65-byte text. |
| `ids::proofs::other_lengths_are_rejected` | Both parsers reject every text that is not 17 bytes (checked up to 18). The 17-byte proofs above use ASCII text: a non-ASCII byte fails the same per-byte check as any other excluded byte. |
| `keylog::proofs::days_from_civil_never_panics` | No log file name can make the retention date arithmetic overflow. Kani found that a name with a huge year (`phone-key-9223372036854775807-03-01.log`) did: years are now limited to the four digits log names have. |
| `protocol_commands::proofs::accepted_temperatures_are_within_car_range` | Every accepted temperature, Celsius or Fahrenheit, is within 15–28 °C. |
| `protocol_commands::proofs::delay_never_panics_and_is_at_most_an_hour` | No `f64` (NaN, infinities, negative zero) panics the delay conversion; accepted delays are at most one hour. |
| `protocol_commands::proofs::unit_split_never_panics` | Splitting a unit suffix never panics on any UTF-8 text. |

## Exhaustive tests instead of proofs

When an input domain is small, a unit test that walks all of it proves as
much as Kani and runs faster than the SAT solver: that every date from
0000-01-01 to 9999-12-31 maps to its exact day count is checked that way
(`keylog::tests::days_from_civil_counts_every_calendar_day`). Kani symbolic
64-bit division over the same range did not finish in 10 minutes.

## Limits

- **Bounded.** Call sequences, list lengths and strings are bounded (the
  constants at the top of each proof). Properties beyond the bound are
  covered by the unit tests, not proved.
- **Time.** `Proximity` and `AwayDeadline` are generic over a `Moment`
  (`Instant` in the app) so the proofs can use a symbolic clock; the clock
  mirrors `Instant`'s overflow panic and saturating `duration_since`.
- **Out of reach.** Regex matching (log redaction), float
  parsing, p256 key handling, file I/O, threads, and the Go and Qt sides are
  not modelled. Concurrency and lifecycle across threads are better checked
  with a model of the design (TLA+/Quint) than with Kani.
