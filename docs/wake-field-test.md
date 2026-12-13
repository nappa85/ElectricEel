# Pending-connect field test

Tests passive mode: while the car is away, ElectricEel keeps a connection
request to the car pending instead of scanning. The kernel then scans only for
the car's address, so other Bluetooth devices no longer wake the phone. With
bluetoothd started with `-E` (Settings shows "Bluetooth experimental mode is
on") the request goes by address (`Adapter1.ConnectDevice`) and passive mode
starts at once; without it, it starts after the first connection and uses
`Device1.Connect`, which falls back to scanning once BlueZ forgets the car.
The recorder logs every suspend/resume and what woke the phone; it takes no
wakelock.

About 2 minutes at the car, in two short visits.

## At the desk

1. Install the build under test, close ElectricEel fully and reopen it
   (answer the unlock prompt after a reboot). Settings → turn on **Let the phone sleep
   while the car is away** (needs Bluetooth experimental mode). Leave ElectricEel open for the whole test (background is fine).
2. Charger and USB unplugged.
3. Copy `docs/wake-field-test.sh` from the same source tree to the phone and
   start the recorder:
   ```
   devel-su sh ./wake-field-test.sh start
   ```
   Fix any `FAIL` line and start again. Then lock the screen, leave the phone
   untouched for 5 minutes and run `devel-su sh ./wake-field-test.sh status`:
   go to the car only on `GO` (the phone suspends and the recorder survives
   it).

## The walk: CAR → BACK 10 → CAR

1. **CAR.** Walk to the car, stand by the door for about a minute, pull the
   handle once. Lock it with the key card. (This first connection is what
   switches ElectricEel to pending-connect mode.)
2. **BACK 10.** Walk back to the desk. Screen off, 10 minutes untouched.
3. **CAR.** Walk to the car and pull the handle **as soon as you get
   there**. If it doesn't unlock, pull again every few seconds for up to a
   minute, still without touching the phone. Lock it with the key card.

Screen off and phone in your pocket throughout.

## Back at the desk

```
devel-su sh ./wake-field-test.sh stop
```
Answer the three questions, then send the `.tar.gz` it prints (it contains
the VIN).

## What the results tell us

- `phone-key-*.log`: `watcher ConnectDevice available` at start (with `-E`);
  `watcher passive: continuous discovery stopped, connection to … kept
  pending`; any `pending connect ended after … (byAddress=…)` lines show the
  kernel giving up and the request being reissued; on each visit `watcher
  pending connect: vehicle connected after …` followed by `connect adopted
  link`.
- `hci.btsnoop`: scanning with filter policy "ignore not in accept list"
  while the car is away, and whether the car's advertisement woke the phone.
- `timeline.log` during BACK 10: how often Bluetooth woke the phone. For
  reference, with continuous discovery (0.4.0 field test) it was 43 of 60
  wakeups in 16 minutes.

# ConnectDevice test (`start cd`)

Needs bluetoothd started with `-E` (experimental D-Bus API). ElectricEel stays
**closed**: the recorder itself keeps an `Adapter1.ConnectDevice` to the car
pending, re-issued as soon as one ends, and logs to `connectdevice.log`. The
car will not unlock (no ElectricEel session): carry the key card.

1. `devel-su`, then `CAR=AA:BB:CC:DD:EE:FF sh ./wake-field-test.sh start cd` (the
   car's Bluetooth address, uppercase), screen off, 5 minutes at the desk.
2. Walk to the car, stand by it about 30 seconds, walk back.
3. 5 more minutes at the desk, then `devel-su sh ./wake-field-test.sh stop`.

`connectdevice.log` and `hci.btsnoop` show when each request was issued, when
the kernel gave up, and when the link came up relative to the car's first
advertisement.
