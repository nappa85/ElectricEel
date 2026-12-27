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
- `CommandCatalog.js` argument definitions are shared singletons. The
  dialog never writes to them (its fields hold the values); CategoryPage
  still hands it a copy, since it seeds defaults from the dashboard.
- Vehicle state replies are shown with field names derived from the car's
  own (`chargeLimitSoc` reads "Charge limit soc"): they are many and not
  translated.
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
  Sailfish 5.2 target. Passive entry, reconnect and suspend/resume were
  field-tested on one Jolla Phone (Sailfish 5.2, BlueZ 5.87, MediaTek
  Bluetooth through `bluebinder`) with Bluetooth experimental mode on; other
  devices, and NFC enrollment, still need a field pass.
- Private key storage was tested against the real secrets daemon in the SDK
  container (store, read back, replace, locked after a daemon restart). The
  system unlock prompt needs polkit and the device lock UI, which the
  container lacks: the first-launch-after-boot prompt is untested until
  checked on a phone. The prompt must be answered within about 25 seconds
  (the D-Bus reply timeout of the Secrets C API).
- Letting the phone sleep needs Bluetooth experimental mode: `bluetoothd -E`,
  set up once as root with a systemd drop-in (the command is in Settings →
  Phone key). It exposes the experimental `Adapter1.ConnectDevice`, which
  keeps a connection to the car pending by address; when the car comes into
  range the connection wakes the phone. Without it, BlueZ forgets the car
  after a failed connection attempt and the phone can find it again only by
  scanning, which needs it awake: the phone key then keeps the phone awake
  whatever the setting says. `-E` also loads BlueZ's other experimental
  plugins. Measured with a sleeping phone (one Jolla Phone): about a second
  from the car appearing to the link, and the phone asleep 78–92% of the time
  while the car was away.
- A suspended phone is woken by the pending connection completing, not by
  advertisements: discovery results are not delivered while it sleeps.
- At the edge of range the link can drop within a second, with the phone
  sometimes still indoors; the pending connection is then re-issued at once.
  The kernel abandons a pending LE connection after 40 s of awake time; it is
  re-issued too. Each such link keeps the phone awake for retries for up to
  about 15 s, and an approach that keeps failing for up to 60 s.
- Bluetooth "ATT error: 0x0e" in the log is BlueZ failing a request that was
  still outstanding when the link dropped, not an answer from the car.
- After an app restart the car's address comes from `config.json`; it is
  learned on the first connection, so until then the car is found by
  scanning.
- The private key is read once per app start. After a reboot, the phone key
  works only once ElectricEel is running and its unlock prompt was confirmed. If
  it starts before the first unlock, it asks right after it.
