# Limitations

Facts about current behavior. Items are removed when fixed, not tracked
historically (see `git log` for history).

- Navigation share requires a real-car pass per firmware: the BLE
  encoding is byte-exact tested against the documented schema, but only
  the car proves a firmware version honors field-53/field-21 actions.
  Fallback: field-90 waypoints with pasted `refId:` Place IDs
  (`NavigateToWaypoints` is implemented, unwired). See
  `navigation-share.md`.
- Share reception requires the app running when the share arrives;
  Sailfish Share does not launch a closed app. The in-app Navigation
  page with copy-paste always works regardless.
- Android sharesheets cannot list the app (Jolla hardcodes that bridge
  for its own apps). From Android apps: copy, then paste into the
  Navigation page.
- `CommandCatalog.js` argument definitions are shared mutable
  singletons; the dialog overwrites `__value` on open. Cloned defs always
  drop the previous `__value` before applying state defaults, so stale
  values cannot survive across dialogs.
- `CommandCatalog.js` argument bounds and enum values are best-effort
  from public docs and only guide the dialog (e.g. the valet PIN must be
  4 digits). Rust's `protocol_commands::parse` is the authoritative
  argument validator, and vehicle firmware can still reject values it
  dislikes.
- QML files are not compiled by `mb2`; runtime QML errors remain
  possible despite a clean C++/Qt build.
- Only QML/JS user strings are translated; Rust/C++ diagnostics stay
  English. See `translations.md`.
- The C ABI migration passes host/SDK tests and Harbour validation on the
  Sailfish 5.2 target. Real-device Sailjail, NFC enrollment, passive entry,
  reconnect and suspend/resume still require a field pass before submission.
- Private key storage was tested against the real secrets daemon in the SDK
  container (store, read back, replace, locked after a daemon restart). The
  system unlock prompt needs polkit and the device lock UI, which the
  container lacks: the first-launch-after-boot prompt is untested until
  checked on a phone. The prompt must be answered within about 25 seconds
  (the D-Bus reply timeout of the Secrets C API).
- Bluetooth traffic does not wake a suspended phone (measured on a MediaTek
  device). With Keep phone awake set to Never, passive entry waits for an
  unrelated wakeup, up to a minute or more; Battery saver bounds the
  walk-up delay to its 30-second wakeup slot but keeps the phone awake
  while the car is in range, e.g. parked near home. Battery saver's
  wakeup cadence and range window are not yet field-tested.
- The private key is read once per app start. After a reboot, the phone key
  works only once ElectricEel has been opened and the unlock prompt confirmed.
