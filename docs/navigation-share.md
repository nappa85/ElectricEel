# Navigation share

Send a destination to the car navigation over Bluetooth. Entry points:
the pulley menu (Send Destination), Sailfish Share from any native app,
or copy-paste (including from Android apps — see below).

## Car protocol

Signed infotainment-domain actions over the live BLE session.
Field numbers and schemas:

- Field 53 `NavigationGpsRequest`: `double lat = 1`,
  `double lon = 2`, `RemoteNavTripOrder order = 3`
  (`UNKNOWN=0, REPLACE=1, PREPEND=2, APPEND=3`). Carries exact
  coordinates; order 0 (omitted on the wire) replaces the trip.
- Field 21 `NavigationRequest`: `string destination = 1`. Carries an
  address/place string the car resolves itself.
- Field 90 `NavigationWaypointsRequest`: `string waypoints = 1`
  (`refId:<Google Place ID>,...`, last entry is the destination) plus
  `TripPlanOptions`. Available in code (`NavigateToWaypoints`) but not
  wired to the UI: shares carry coordinates and addresses, never Place
  IDs, and resolving them needs the Google Places API (HTTP).

Provenance: field 90 matches upstream PR
`teslamotors/vehicle-command#443` (unmerged); fields 21/53 match
Teslemetry's extended `car_server.proto` (TESLEMETRY-EXT blocks),
exercised over BLE by their client. Details in
`vehicle-command-patch.md`.

Sending an address starts navigation immediately on the car; there is
no "preview on screen" mode for these actions.

## Destination parsing

One parser (`helper/src/share.rs`): shared text (max 2000 chars) becomes
`LatLon` or `Address`.

- `geo:lat,lon[,alt][?q=...]` (RFC 5870): coordinates win and an altitude
  is ignored (a comma written `%2C` is a comma); `geo:0,0?q=...` and
  `geo:?q=...` are a search: a point if `q` is a coordinate pair (Android's
  `geo:0,0?q=lat,lng(label)`), else address text.
- Without a map URL: a `geo:` URI on any line, else coordinates (`lat,lon`,
  `lat lon`, ...) on the first line, or on a later one written as
  coordinates are (two decimals with `,` or `;`: "Duomo\n45.4642, 9.19");
  plain numbers there are no point ("Riunione\n10 30" is a meeting's
  time). Else the first line, as an address.
- Map URLs, in this order (`share.rs` `parse_map_url`), each step only
  when the one before found nothing. Yandex Maps' links are read by their
  own rules (`yandex`), as Yandex documents them: a route's end
  (`rtext=lat,lon~lat,lon`; only its start given, refused), else the object
  of "What's here?" (`whatshere[point]=lon,lat`), a place selected on the
  map (`poi[point]=lon,lat`, as Yandex's links write it), the placemark
  (`pt=lon,lat`), the search (`text`, a pair in it a point), the map's
  centre (`ll=lon,lat`): all but `rtext` write the longitude first.
  1. a destination parameter (`pll`, the portal's point; `destination`,
     `daddr`), coordinates or text;
  2. a directions link's destination, for the map sites that write them
     (Google, Apple, OpenStreetMap, Waze; `MapSite`): Waze's or
     OpenStreetMap's `to=`, OpenStreetMap's `route=`'s last point, Google's
     `/maps/dir/`'s last place (a slash after it allowed). One with only its
     start (Google's or Apple's `saddr=` without `daddr=` too), or none, is
     refused, never read from its map view: that is where the route was
     drawn;
  3. a search that is a coordinate pair (`q`, `query`; Google's
     `q=loc:lat,lon` too);
  4. Google's `!3dLAT!4dLON`;
  5. `lat`+`lon` split across two parameters;
  6. a place's own point: `coordinate`, and on Apple's links `ll` (a shared
     place carries it);
  7. a search's text (`q`, `query`, `address`; on Apple's links `address`
     first: its `q` is the place's label);
  8. Google's search path `/maps/search/TEXT`: what was looked for, not
     the map's `@` view after it;
  9. only then where the map was: `ll` and Bing's `cp` elsewhere than
     Apple (the map's centre), the path's `/@lat,lon` (a Google place
     page is centred on its place; one whose place is itself a coordinate
     pair is that point, the view perhaps panned), Google's
     `/maps/place/TEXT` when it has no `@`, and a map-view fragment
     `#map=zoom/lat/lon` (OSM/Leaflet; the bare `#zoom/lat/lon` on the map
     sites only: another site's `#3/1/2` is its own).

  A value read as a point or text (a destination, a path's text) that is
  a coordinate pair out of range is refused, as a bare one is.

  A coordinate pair is exactly two in-range numbers, with any of `,` `;`
  `~` `|` or whitespace between them: singles like `z=17` never match.
  Numeric path segments are never read as coordinates: `/forum/12/34/` or
  `/2024/05/` stay opaque. A bare "first two floats" scan is deliberately
  NOT used: OSM leads with the zoom, `ll` precedes portal `pll`, viewports
  precede destinations, and addresses contain small numbers. Free text is
  never float-scanned. A link of another site with nothing read passes
  through as address text; one of the map sites the app opens with no
  place in it (an OpenStreetMap `/node/ID`, a Waze `to=place.ID`) is
  refused, even with words before it on its line. Google is recognised by
  its domain in any country (`google.it`, `maps.google.co.uk`).
  An embedded map URL beats surrounding text
  (Android shares often arrive as `Name\n\nhttps://...`); punctuation
  around it is not the link's, but a closing parenthesis that closes one
  opened in it is (`/maps/search/Duomo+(Milano)`).
- Bare `lat,lon` / `lat lon` / `lat;lon` (lat −90..90, lon −180..180).
  Out-of-range pairs are rejected, never auto-swapped and never treated
  as addresses.
- A trailing `(label)` after a coordinate pair is ignored, in `geo:` and
  Google `q=` values as well as in bare text (`45.1,9.2(Home)`).
- Anything else non-empty is address text. Control characters in address
  text (a TAB, or a decoded `%0A`/`%09`) become spaces, because the car
  protocol rejects them. Empty/oversize input is rejected before any radio
  use.

`LatLon` sends field 53, `Address` sends field 21. The Navigation page
previews which one will be sent before confirming.

## Sailfish Share reception

`.desktop` declares `X-Share-Methods=destination` with
`Capabilities=text/plain;text/x-url;`, `SupportsMultipleFiles=no`
(Sharing permission is default-granted; a `Share` permission entry
breaks Harbour QA). `X-Share-Methods` MUST sit in the `[Desktop Entry]`
group: `sailfish-share-update-cache` (which rebuilds the provider cache
`/var/lib/sailfish-share/desktopfiles.list` at install time) only reads
that group — the same key under `[X-Sailjail]` is silently ignored and
the cache stays empty. Reception is twofold: a `ShareProvider` for
well-formed shares, plus a `DBusAdaptor` on `/share/destination`
(iface `org.sailfishos.share`) for Browser/WebView links, which arrive
as `{type, linkTitle, status}` without the `name`/`data` keys
`ShareResource` requires. The app must already be running when the
share arrives; the handler brings it forward.

## Android apps

Third-party Harbour apps cannot appear in Android sharesheets. Verified
on-device (5.2.0.17): Jolla's own Messages/Browser/Email declare no
`X-Share-Methods` yet appear in the Android sharesheet, so that path is
not declarative and offers no hook a third party can use.
`apkd-launcher` only launches Android from native; the native Share UI
has no Android hooks. Clipboard is shared between Android and native
apps via the Sailfish keyboard, so the path from Android apps today is
copy → paste into the Navigation page. A future option needing no
Harbour or AppSupport changes on this side: a tiny standalone Android
companion APK (outside Harbour) with an `ACTION_SEND` filter that drops
the shared text into shared storage, which the Sailfish app watches and
surfaces as a tap-to-send notification.

## Test vectors

| input | result |
|---|---|
| `geo:48.8584,2.2945` | LatLon(48.8584, 2.2945) |
| `geo:48.8584,2.2945?q=Eiffel+Tower` | LatLon(48.8584, 2.2945) |
| `geo:0,0?q=1600+Amphitheatre+Parkway` | Address("1600 Amphitheatre Parkway") |
| `48.8584, 2.2945` | LatLon(48.8584, 2.2945) |
| `https://maps.google.com/?q=48.8584,2.2945` | LatLon(48.8584, 2.2945) |
| `https://www.google.com/maps/place/Eiffel+Tower/@48.8584,2.2945,17z` | LatLon(48.8584, 2.2945) |
| `https://maps.apple.com/?q=Eiffel+Tower&ll=48.8584,2.2945` | LatLon(48.8584, 2.2945) |
| `https://www.openstreetmap.org/#map=17/48.8584/2.2945` | LatLon(48.8584, 2.2945) |
| `1600 Amphitheatre Parkway, Mountain View, CA` | Address (same text) |
| `https://maps.google.com/?q=Eiffel+Tower` | Address("Eiffel Tower") |
| empty | error |
| `999,999` | error (out of range) |
| >2000 chars | error |
| `https://www.bing.com/maps?cp=48.8584~2.2945&lvl=16` | LatLon(48.8584, 2.2945) |
| `http://osmand.net/go?lat=48.8584&lon=2.2945&z=15` | LatLon(48.8584, 2.2945) |
| `https://www.waze.com/ul?z=10&ll=48.8584,2.2945` | LatLon(48.8584, 2.2945) |
| `https://tile.openstreetmap.org/17/65535/48351.png` | Address (full URL, opaque) |
| `Via Roma 45, 09125 Cagliari` | Address (same text, never hijacked) |
| `geo:48.2010,16.3695,183` | LatLon(48.201, 16.3695) (altitude ignored) |
| `geo:0,0?q=37.423,-122.084(Google)` | LatLon(37.423, -122.084) |
| `https://maps.google.com/?q=45.1,9.2(Home)` | LatLon(45.1, 9.2) |
| `https://example.com/forum/12/34/thread` | Address (full URL, opaque) |
| `https://example.com/news/2024/05/new-supercharger` | Address (full URL, opaque) |
| `Via Roma 1<TAB>Milano` | Address("Via Roma 1 Milano") |
| `https://maps.google.com/?q=Via+Roma%0AMilano` | Address("Via Roma Milano") |
| `https://maps.apple.com/place?coordinate=48.8584,2.2945&name=…` | LatLon(48.8584, 2.2945) |
| `https://maps.apple.com/?address=Champ+de+Mars,+Paris` | Address("Champ de Mars, Paris") |
| `https://www.waze.com/live-map/directions?to=ll.48.8584%2C2.2945` | LatLon(48.8584, 2.2945) |
| `https://www.openstreetmap.org/node/123456` | error (no place in it: a map the app opens, so never sent as the URL) |
| `https://waze.com/live-map/directions?to=place.ChIJ…` | error (no place in it) |
| `https://www.openstreetmap.org/directions?route=45.46%2C9.19%3B45.07%2C7.68#map=9/45.3/8.4` | LatLon(45.07, 7.68) (the route's end, not the view) |
| `https://www.google.com/maps/dir/Milano/Torino/@45.2,8.4,9z` | Address("Torino") |
| `https://www.openstreetmap.org/directions#map=9/45.3/8.4` | error (directions with no destination: never the view) |
| `https://www.google.com/maps/dir/Milano//@45.2,8.4,9z` | error (only the start: never sent there) |
| `https://maps.apple.com/?saddr=Milano&ll=45.4,9.1` | error (only the start: never the view) |
| `https://yandex.ru/maps/?rtext=59.967870,30.242658~59.898495,30.299559` | LatLon(59.898495, 30.299559) (the route's end) |
| `https://yandex.ru/maps/?rtext=59.967870,30.242658~` | error (only the start) |
| `https://yandex.ru/maps/?ll=30.3,59.9&whatshere[point]=37.444076,55.776788` | LatLon(55.776788, 37.444076) (longitude first) |
| `https://www.google.com/maps/place/45.4642,9.19/@45.5,9.3,15z` | LatLon(45.4642, 9.19) (the place, not the panned view) |
| `https://example.com/book#3/1/2` | Address (full URL: not a map site's fragment) |
| `https://example.com/share?to=bob` | Address (full URL: `to=`, `route=` and directions are read on the map sites only) |
| `https://www.openstreetmap.org/search?query=Piazza%20Castello#map=17/45.4/9.1` | Address("Piazza Castello") (the search beats the view) |
