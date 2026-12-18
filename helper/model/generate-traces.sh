#!/bin/sh
# Regenerates the traces core/replay_tests.rs and bluez/replay_tests.rs
# replay against the code (see docs/verification.md). Fixed seeds: the same model and Quint version
# always give the same traces, so CI can check the committed ones are
# current. Set QUINT to the quint command (default: quint on PATH).
set -e
cd "$(dirname "$0")"
QUINT="${QUINT:-quint}"
# The TypeScript simulator ships with Quint. The default Rust one is
# downloaded through the GitHub API on first use, which CI runners hit the
# rate limit of. The two draw different traces from the same seed.
rm -rf traces radio-traces
mkdir traces radio-traces
# A paired phone key, without shutdown: where most of the lifecycle happens.
$QUINT run --backend typescript phone_key_lifecycle.qnt --init=replayInit --step=replayStep \
    --invariant=safety --mbt --max-steps=24 --max-samples=30 --n-traces=30 \
    --seed=1 --out-itf='traces/steady_{seq}.itf.json' >/dev/null
# Any starting configuration, with shutdown.
$QUINT run --backend typescript phone_key_lifecycle.qnt --step=replayShutdownStep \
    --invariant=safety --mbt --max-steps=16 --max-samples=10 --n-traces=10 \
    --seed=2 --out-itf='traces/shutdown_{seq}.itf.json' >/dev/null
# The radio while the phone may sleep, from presence starting.
$QUINT run --backend typescript radio.qnt --step=replayStep \
    --invariant=safety --mbt --max-steps=40 --max-samples=30 --n-traces=30 \
    --seed=3 --out-itf='radio-traces/radio_{seq}.itf.json' >/dev/null
# Drop the creation time Quint stamps into every trace, which would make
# every regeneration differ.
node -e '
const fs = require("fs");
for (const path of ["traces", "radio-traces"].flatMap(
       (dir) => fs.readdirSync(dir).map((file) => dir + "/" + file))) {
  const trace = JSON.parse(fs.readFileSync(path, "utf8"));
  delete trace["#meta"].description;
  delete trace["#meta"].timestamp;
  fs.writeFileSync(path, JSON.stringify(trace) + "\n");
}'
