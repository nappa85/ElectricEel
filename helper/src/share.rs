//! Shared-destination parsing for navigation share (see
//! `docs/navigation-share.md`). Transport-agnostic: turns arbitrary
//! shared text (Sailfish Share, clipboard paste, URL open) into either exact
//! coordinates or an address string the car's nav resolves.
//!
//! This is the AUTHORITATIVE parser. The Go protocol library does NOT
//! re-parse URLs: it receives pre-parsed `navigate` args from `Core` (kind +
//! values), re-validates only shapes and ranges (defense in depth), and
//! executes the matching signed action. QML never parses either: it asks
//! the core (`preview_destination`) to show what will be sent. Keep it that
//! way — one parser, no drift.

use std::fmt;
use url::{form_urlencoded, Url};

/// A parsed share destination.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Destination {
    /// Exact coordinates. Sent as a field-53 BLE `NavigationGpsRequest`.
    LatLon { lat: f64, lon: f64 },
    /// Address / place text / opaque URL. Sent as a field-21 BLE
    /// `NavigationRequest` destination string for the car to resolve.
    Address(String),
}

/// Which [`Destination`] variant a preview describes; on the wire as
/// `"gps"` / `"address"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum DestinationKind {
    Gps,
    Address,
}

impl Destination {
    /// The preview payload: `(Gps, lat, lon)` or `(Address, text, "")`.
    pub(crate) fn preview(&self) -> (DestinationKind, String, String) {
        match self {
            Destination::LatLon { lat, lon } => {
                (DestinationKind::Gps, lat.to_string(), lon.to_string())
            }
            Destination::Address(addr) => (DestinationKind::Address, addr.clone(), String::new()),
        }
    }
}

/// Why shared text was rejected. Surfaced to the UI verbatim-adjacent, so
/// keep messages human-readable and free of input echo (the input can be a
/// 2000-char URL).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShareParseError {
    Empty,
    TooLong,
    OutOfRange,
    /// A link of a map the app opens (`harbour-electric-eel.desktop`) with
    /// no place in it the car could use (an OpenStreetMap node, a Waze
    /// place ID): the car would get the URL as an address.
    NoPlace,
}

impl fmt::Display for ShareParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ShareParseError::Empty => write!(f, "nothing to share: the text is empty"),
            ShareParseError::TooLong => write!(f, "shared text is too long (max 2000 characters)"),
            ShareParseError::OutOfRange => {
                write!(f, "coordinates out of range (lat -90..90, lon -180..180)")
            }
            ShareParseError::NoPlace => write!(
                f,
                "this map link has no place in it for the car: share the place's coordinates or address instead"
            ),
        }
    }
}

impl std::error::Error for ShareParseError {}

/// Maximum shared text, in characters, and maximum address sent, in bytes
/// (the car's limit). Generous: a Google Maps share URL with place name
/// fits in a few hundred; anything beyond is a paste accident.
pub(crate) const MAX_SHARE_TEXT_LEN: usize = 2000;

/// Parse arbitrary shared text into a [`Destination`].
///
/// Priority: embedded map URL (first `http(s)://` token) > `geo:` URI >
/// bare `lat,lon` pair > address text (first non-empty line). See the spike
/// doc §5 for the contract vectors.
pub(crate) fn parse_shared_text(input: &str) -> Result<Destination, ShareParseError> {
    match parse_destination(input)? {
        // The protocol rejects control characters in destination text (a
        // TAB in the shared line, or a decoded %0A/%09 in `q=`).
        Destination::Address(address) => {
            let address: String = address
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect();
            let address = address.trim();
            if address.is_empty() {
                return Err(ShareParseError::Empty);
            }
            // The car takes 2000 bytes (vehicle-command's
            // NavigateToDestination): 1000 characters of Chinese pass the
            // input's character limit, and would be refused only once sent.
            if address.len() > MAX_SHARE_TEXT_LEN {
                return Err(ShareParseError::TooLong);
            }
            Ok(Destination::Address(address.to_string()))
        }
        point @ Destination::LatLon { .. } => Ok(point),
    }
}

fn parse_destination(input: &str) -> Result<Destination, ShareParseError> {
    if input.chars().count() > MAX_SHARE_TEXT_LEN {
        return Err(ShareParseError::TooLong);
    }
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(ShareParseError::Empty);
    }

    // A maps URL anywhere in the text (Android shares often come as
    // "Name\n\nhttps://...") beats everything else: coordinates hidden in
    // it are exact, and a bare address line next to it is redundant.
    if let Some(url) = first_url_token(trimmed) {
        if let Some(dest) = parse_map_url(&url)? {
            return Ok(dest);
        }
        // Opaque URL (e.g. share.here.com): the car gets the URL itself.
        // Only fall through to geo:/bare/address when there is other text;
        // a lone URL is still a valid (if opaque) share. One of the maps
        // whose links the app opens is known to say nothing the car reads.
        let line = first_non_empty_line(trimmed);
        // Not even with words before it on its line ("Here:
        // https://osm.org/node/1"): that line, sent as an address, would
        // be the link again.
        if opened_map_link(&url) && line.is_some_and(|line| line.contains(url.as_str())) {
            return Err(ShareParseError::NoPlace);
        }
        if line == Some(url.as_str()) {
            return Ok(Destination::Address(url));
        }
    }

    let first_line = first_non_empty_line(trimmed).unwrap_or(trimmed);

    // A geo: URI (RFC 5870, e.g. from Sailfish Maps / OSM share) or a bare
    // coordinate pair, on any line: exact, it beats a name before it
    // ("Home\ngeo:45.46,9.19").
    for line in trimmed.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some(rest) = strip_prefix_case_insensitive(line, "geo:") {
            // The URI ends at a space ("geo:45.46,9.19 Casa": a label),
            // but in its query (`?q=Piazza del Duomo`, unencoded).
            let rest = match rest.find(char::is_whitespace) {
                Some(space) if !rest[..space].contains('?') => &rest[..space],
                _ => rest,
            };
            if let Some(dest) = parse_geo_uri(rest)? {
                return Ok(dest);
            }
            if line == first_line {
                return Err(ShareParseError::Empty);
            }
        } else if line == first_line || written_as_coordinates(line) {
            if let Ok(Some(point)) = point(line) {
                return Ok(point);
            }
        }
    }
    // "999,999" (out of range) is refused, not routed to the wrong
    // continent as an "address" as "1600 Amphitheatre..." (not numeric) is.
    point(first_line)?;

    Ok(Destination::Address(first_line.to_string()))
}

/// `Ok(Some)` = parsed, `Err` = empty destination or out-of-range coordinates.
fn parse_geo_uri(rest: &str) -> Result<Option<Destination>, ShareParseError> {
    let (coords_part, query_part) = match rest.find('?') {
        Some(i) => (&rest[..i], Some(&rest[i + 1..])),
        None => (rest, None),
    };
    // Some apps write the comma percent-encoded (`geo:48.8%2C2.2`).
    let decoded = percent_encoding::percent_decode_str(coords_part).decode_utf8_lossy();
    let coords_part: &str = &decoded;
    // Strip optional `;crs=`/`;u=` parameters.
    let coords_part = match coords_part.find(';') {
        Some(i) => &coords_part[..i],
        None => coords_part,
    };
    // RFC 5870 allows an optional third coordinate (altitude); ignore it.
    let coords_part = match coords_part.split(',').collect::<Vec<_>>().as_slice() {
        [lat, lon, altitude] if number(altitude).is_some() => {
            &coords_part[..lat.len() + 1 + lon.len()]
        }
        _ => coords_part,
    };
    // Query may carry the real destination when coords are 0,0.
    let query_addr = query_part
        .and_then(|q| query_param(q, "q"))
        .filter(|s| !s.trim().is_empty());

    match point(coords_part)? {
        // `geo:0,0?q=...` is an address search, not a point in the Gulf of
        // Guinea. Android's `geo:0,0?q=lat,lng(label)` carries the point
        // itself.
        Some(Destination::LatLon { lat, lon }) if lat == 0.0 && lon == 0.0 => {
            if let Some(addr) = query_addr {
                return Ok(Some(destination_value(&addr)?));
            }
            return Err(ShareParseError::Empty);
        }
        Some(point) => return Ok(Some(point)),
        None => {}
    }
    // `geo:?q=lat,lon`: the point, else the search.
    if let Some(addr) = query_addr {
        return Ok(Some(destination_value(&addr)?));
    }
    Ok(None)
}

/// Try a URL from a share payload. Host-agnostic on purpose: instead of a
/// per-service allowlist, structural rules extract coordinates from any
/// map URL, and anything unparseable stays shareable address text
/// (returned as `None` here; the caller sends the URL itself).
///
/// A bare "first two floats" scan would be simpler but silently wrong:
/// OSM `#map=17/lat/lon` leads with the zoom, `ll` precedes the portal
/// `pll` in intel links, viewports precede `!3d/!4d` destinations, and
/// addresses like "Via Roma 45, ..." contain small numbers. Instead, in
/// order, what was asked for before where the map was
/// (`docs/navigation-share.md` lists each step):
/// - explicit destinations (`pll`, `destination`, `daddr`), then a map
///   site's directions (`directions_destination`);
/// - a search that is a point (`q`, `loc:` too), Google's `!3dLAT!4dLON`,
///   `lat`+`lon`, a place's own point (`coordinate`, Apple's `ll`);
/// - a search's text, then Google's `/maps/search/TEXT`;
/// - only then the map's centre: `ll`/`cp` elsewhere than Apple, the path's
///   `/@lat,lon` (Google's `/maps/place/TEXT` if none), the `#map=`
///   fragment. Other numeric path segments are never used, and free text
///   is NEVER float-scanned (house numbers would hijack it).
///
/// Never errors on opaque URLs — an unparseable URL is still shareable text
/// (returned as `None` here; the caller sends the URL itself). Coordinate-
/// looking values that are out of range DO error (`OutOfRange`), matching
/// the bare-pair contract: a `daddr=999,999` must fail fast like bare
/// "999,999", never become `Address("999,999")` for the geocoder.
fn parse_map_url(url: &str) -> Result<Option<Destination>, ShareParseError> {
    let parsed = Url::parse(url).ok();
    let Some(parsed) = parsed else {
        return Ok(None);
    };
    let params: Vec<_> = parsed
        .query_pairs()
        .chain(form_urlencoded::parse(
            parsed.fragment().unwrap_or("").as_bytes(),
        ))
        .collect();
    let param = |key: &str| {
        params
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_ref())
    };

    if MapSite::of(&parsed) == Some(MapSite::Yandex) {
        return yandex(&param);
    }
    // A destination may be coordinates OR text; neither may be overridden by
    // an origin or viewport just because those happen to be numeric.
    for key in ["pll", "destination", "daddr"] {
        if let Some(value) = param(key).filter(|v| !v.trim().is_empty()) {
            return Ok(Some(destination_value(value)?));
        }
    }
    if let Some(destination) = directions_destination(&parsed, &param)? {
        return Ok(Some(destination));
    }
    // Search coordinates take precedence over the map center. Text searches
    // remain a fallback when a URL includes an exact place coordinate.
    for key in ["q", "query"] {
        if let Some(value) = param(key).map(search).filter(|v| !v.is_empty()) {
            if let Some(point) = point(value)? {
                return Ok(Some(point));
            }
        }
    }
    if let Some(point) = google_3d4d_coords(parsed.path())? {
        return Ok(Some(point));
    }
    // lat + lon split across two params.
    let lat_val = ["lat", "latitude", "mlat"]
        .iter()
        .find_map(|k| param(k))
        .map(|v| v.trim().to_string());
    let lon_val = ["lon", "lng", "long", "longitude", "mlon"]
        .iter()
        .find_map(|k| param(k))
        .map(|v| v.trim().to_string());
    if let (Some(lat_s), Some(lon_s)) = (lat_val, lon_val) {
        if let (Some(lat), Some(lon)) = (number(&lat_s), number(&lon_s)) {
            return in_range(lat, lon).map(Some);
        }
    }
    // A place's own point: Apple's `coordinate=`, and its `ll=` (a shared
    // place carries it). Elsewhere `ll=` and Bing's `cp=` are the map's
    // centre, read after the search text below.
    let site = MapSite::of(&parsed);
    let apple = site == Some(MapSite::Apple);
    let points: &[&str] = if apple {
        &["coordinate", "ll"]
    } else {
        &["coordinate"]
    };
    for &key in points {
        if let Some(value) = param(key).filter(|v| !v.trim().is_empty()) {
            if let Some(point) = point(value)? {
                return Ok(Some(point));
            }
        }
    }
    // A named text param (address or opaque link target) becomes the
    // address (Apple's `address=`), before any map view: what was searched
    // for, not where the map was. Apple's `q=` is the place's label
    // ("Home") next to its `address=`.
    let keys = if apple {
        ["address", "q", "query"]
    } else {
        ["q", "query", "address"]
    };
    for key in keys {
        if let Some(val) = param(key) {
            let text = search(val).to_string();
            if !text.is_empty() {
                return Ok(Some(Destination::Address(text)));
            }
        }
    }
    // Google's search page: `/maps/search/TEXT/@view`, the text what was
    // looked for, the view only where the map was. (A place page's view is
    // centred on the place: its `@` is read below, its text if none.)
    let google = site == Some(MapSite::Google);
    if let Some(text) = google_path_text(&parsed, "search").filter(|_| google) {
        return Ok(Some(destination_value(&text)?));
    }
    // Otherwise the caller sends the whole URL.
    map_view(&parsed, &param, apple, google)
}

/// Where the map was, last: what a link says only of its view. The map's
/// centre elsewhere than Apple's (`ll=`, Bing's `cp=`), the path's
/// `/@lat,lon` (a Google place page's text if none), the `#map=` fragment.
/// Path segments are never scanned: `/forum/12/34/` or `/2024/05/` are not
/// coordinates.
fn map_view<'a>(
    parsed: &Url,
    param: &dyn Fn(&str) -> Option<&'a str>,
    apple: bool,
    google: bool,
) -> Result<Option<Destination>, ShareParseError> {
    for key in ["ll", "cp"].iter().filter(|_| !apple) {
        if let Some(value) = param(key).filter(|v| !v.trim().is_empty()) {
            if let Some(point) = point(value)? {
                return Ok(Some(point));
            }
        }
    }
    // A Google place page that is itself a point: that point, not where
    // the map was panned.
    let place = google_path_text(parsed, "place").filter(|_| google);
    if let Some(point) = place.as_deref().map(point).transpose()?.flatten() {
        return Ok(Some(point));
    }
    if let Some(point) = url_path_at_coords(parsed.path())? {
        return Ok(Some(point));
    }
    if let Some(text) = place {
        return Ok(Some(destination_value(&text)?));
    }
    // `#map=zoom/lat/lon` anywhere; a bare `#zoom/lat/lon` only on a map
    // site's page: another's `#3/1/2` is its own (a book's chapter).
    let bare = MapSite::of(parsed).is_some();
    map_fragment_coords(parsed.fragment().unwrap_or(""), bare)
}

/// A directions link's destination, for the map sites that write them
/// (`MapSite`): Waze's or OpenStreetMap's `to=`, OpenStreetMap's `route=`'s
/// last point, Google's `/maps/dir/`'s last place. One without
/// (`NoPlace`) is never read from its map view, which is where the route
/// was drawn. `None`: no directions link (another site's `to=` or `/dir/`
/// is its own business).
fn directions_destination<'a>(
    url: &Url,
    param: &dyn Fn(&str) -> Option<&'a str>,
) -> Result<Option<Destination>, ShareParseError> {
    let Some(site) = MapSite::of(url) else {
        return Ok(None);
    };
    // `to=`: Waze's `ll.LAT,LON` (its `place.ID` names no point), or
    // OpenStreetMap's directions' place, coordinates or text.
    let to = param("to").map(str::trim).filter(|v| !v.is_empty());
    if let (Some(value), MapSite::Waze | MapSite::OpenStreetMap) = (to, site) {
        if let Some(pair) = value.strip_prefix("ll.") {
            if let Some(point) = point(pair)? {
                return Ok(Some(point));
            }
        } else if !value.starts_with("place.") {
            return Ok(Some(destination_value(value)?));
        }
    }
    // OpenStreetMap's directions: `route=FROM;TO`, the last point the
    // destination. Only the start given (`FROM;`), it goes nowhere yet: the
    // start is not where to send the car.
    let route = param("route").filter(|_| site == MapSite::OpenStreetMap);
    if let Some(last) = route.and_then(|route| {
        let points: Vec<&str> = route.split(';').map(str::trim).collect();
        match points.as_slice() {
            [_, .., last] if !last.is_empty() => Some(*last),
            _ => None,
        }
    }) {
        if let Some(point) = point(last)? {
            return Ok(Some(point));
        }
    }
    // Google's directions: `/maps/dir/FROM/TO/@view...`, the last place
    // before the view.
    if let Some(last) = google_directions_destination(url).filter(|_| site == MapSite::Google) {
        return Ok(Some(destination_value(&last)?));
    }
    // A directions link without a destination read above: its map view is
    // where the route was drawn, not where it goes.
    if site.directions(url, param) {
        return Err(ShareParseError::NoPlace);
    }
    Ok(None)
}

/// Whether a line after the first reads as coordinates: two decimals,
/// separated by `,` or `;` ("45.4642, 9.19"). Plain numbers there are no
/// point: a meeting's time ("10 30"), a house number.
fn written_as_coordinates(line: &str) -> bool {
    let Some((lat, lon)) = line.split_once([',', ';']) else {
        return false;
    };
    let decimal = |field: &str| {
        let field = field.trim();
        field.contains('.') && number(field).is_some()
    };
    decimal(lat) && decimal(lon)
}

/// `value` as a point when it is a coordinate pair (`numeric_pair`) in
/// range; refused (`OutOfRange`) when it is a pair out of range, never
/// sent as an address; `None` when no pair.
fn point(value: &str) -> Result<Option<Destination>, ShareParseError> {
    numeric_pair(value)
        .map(|(lat, lon)| in_range(lat, lon))
        .transpose()
}

/// A point, in range; out of range refused (`OutOfRange`). Every point the
/// parser reads comes through here.
fn in_range(lat: f64, lon: f64) -> Result<Destination, ShareParseError> {
    if valid_latlon(lat, lon) {
        Ok(Destination::LatLon { lat, lon })
    } else {
        Err(ShareParseError::OutOfRange)
    }
}

/// The map sites whose links the parser knows by more than their
/// coordinates (their directions, their place links).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MapSite {
    Google,
    OpenStreetMap,
    Waze,
    Apple,
    /// Its `ll` and `pt` write the longitude first (`yandex`).
    Yandex,
}

impl MapSite {
    fn of(url: &Url) -> Option<Self> {
        let host = url.host_str()?.to_ascii_lowercase();
        let host = host.strip_prefix("www.").unwrap_or(&host);
        match host {
            "openstreetmap.org" | "osm.org" => Some(Self::OpenStreetMap),
            "waze.com" => Some(Self::Waze),
            "maps.apple.com" => Some(Self::Apple),
            // maps.google.com, maps.google.it, ...: all maps.
            _ if host.strip_prefix("maps.").is_some_and(google_domain) => Some(Self::Google),
            // google.com, google.it, ...: its maps only.
            _ if google_domain(host) && url.path().starts_with("/maps") => Some(Self::Google),
            // maps.yandex.ru, ...: all maps.
            _ if host
                .strip_prefix("maps.")
                .is_some_and(|rest| brand_domain(rest, "yandex")) =>
            {
                Some(Self::Yandex)
            }
            // yandex.ru, yandex.com, yandex.com.tr, ...: its maps only
            // (`/maps`, `/web-maps`).
            _ if brand_domain(host, "yandex")
                && ["/maps", "/web-maps"]
                    .iter()
                    .any(|maps| url.path().starts_with(maps)) =>
            {
                Some(Self::Yandex)
            }
            _ => None,
        }
    }

    /// Whether `url` asks for directions there: Google's `/maps/dir/`,
    /// OpenStreetMap's `/directions`, Waze's `/live-map/directions`, a
    /// start (`saddr=`) on Google's or Apple's.
    fn directions<'a>(self, url: &Url, param: &dyn Fn(&str) -> Option<&'a str>) -> bool {
        let segments: Vec<&str> = url.path_segments().map_or_default(Iterator::collect);
        let start = param("saddr").is_some_and(|v| !v.trim().is_empty());
        match self {
            Self::Google => start || segments.windows(2).any(|pair| pair == ["maps", "dir"]),
            Self::Apple => start,
            Self::OpenStreetMap => segments.first() == Some(&"directions"),
            Self::Waze => segments.contains(&"directions"),
            // Its route (`rtext`) is read with its other parameters (`yandex`).
            Self::Yandex => false,
        }
    }
}

/// Whether `host` is Google's own, in a country or not: `google.com`,
/// `google.it`, `google.co.uk`, `google.com.br`; not `google.example.com`.
fn google_domain(host: &str) -> bool {
    brand_domain(host, "google")
}

/// Whether `host` is `brand`'s own, in a country or not (`google_domain`).
fn brand_domain(host: &str, brand: &str) -> bool {
    let Some(country) = host
        .strip_prefix(brand)
        .and_then(|rest| rest.strip_prefix('.'))
    else {
        return false;
    };
    let label = |label: &str| {
        (2..=3).contains(&label.len()) && label.bytes().all(|b| b.is_ascii_alphabetic())
    };
    match country.split('.').collect::<Vec<_>>().as_slice() {
        [top] => label(top),
        // A country's second level: co.uk, com.br.
        [second, top] => matches!(*second, "co" | "com") && top.len() == 2 && label(top),
        _ => false,
    }
}

/// A Yandex Maps link (yandex.com/dev/yandex-apps-launch-maps): a route's
/// end (`rtext=lat,lon~lat,lon`, latitude first; only its start given,
/// `NoPlace`), else the object asked about ("What's here?",
/// `whatshere[point]=lon,lat`), a place selected on the map
/// (`poi[point]=lon,lat`, as its links write it; not in Yandex's
/// documentation), the placemark (`pt=lon,lat`), the search
/// (`text`), the map's centre (`ll=lon,lat`). Those write the longitude
/// first: read as `lat,lon`, a Moscow link would send the car to Iran.
fn yandex<'a>(
    param: &impl Fn(&str) -> Option<&'a str>,
) -> Result<Option<Destination>, ShareParseError> {
    let given = |key: &str| param(key).map(str::trim).filter(|v| !v.is_empty());
    // From, then each stop: the last is where it goes. Left empty (only
    // the start given: `rtext=A~`), it goes nowhere yet; the start is not
    // where to send the car, nor the map's centre where the route was drawn.
    if let Some(route) = given("rtext") {
        let points: Vec<&str> = route.split('~').map(str::trim).collect();
        return match points.as_slice() {
            [_, .., last] if !last.is_empty() => Ok(Some(destination_value(last)?)),
            _ => Err(ShareParseError::NoPlace),
        };
    }
    // The object asked about, else a place selected on the map (its
    // card: `mode=poi`).
    for key in ["whatshere[point]", "poi[point]"] {
        if let Some(found) = given(key).map(longitude_first).transpose()? {
            return Ok(found);
        }
    }
    // The first placemark, its style after its coordinates (`37.6,55.7,pm2rdm`).
    if let Some(point) = given("pt").and_then(|points| points.split('~').next()) {
        if let Some(found) = longitude_first(point)? {
            return Ok(Some(found));
        }
    }
    // A search typed as a pair is one (latitude first, as typed); out of
    // range, refused.
    if let Some(text) = given("text") {
        return Ok(Some(destination_value(text)?));
    }
    match given("ll") {
        Some(centre) => longitude_first(centre),
        None => Ok(None),
    }
}

/// A `lon,lat` pair (Yandex's order), as a point; out of range refused;
/// not a pair, `None`.
fn longitude_first(value: &str) -> Result<Option<Destination>, ShareParseError> {
    let mut fields = value.split(',').map(number);
    let (Some(Some(lon)), Some(Some(lat))) = (fields.next(), fields.next()) else {
        return Ok(None);
    };
    in_range(lat, lon).map(Some)
}

/// The last place of a Google `/maps/dir/FROM/TO/@view/data=...` path,
/// decoded (`+` a space): its destination. None when only the start is
/// given.
fn google_directions_destination(url: &Url) -> Option<String> {
    let segments: Vec<&str> = url.path_segments()?.collect();
    let dir = segments
        .windows(2)
        .position(|pair| pair == ["maps", "dir"])?
        + 2;
    // From, then each stop: the last is where it goes. Left empty (only
    // the start given: `/maps/dir/Milano//@...`), it goes nowhere yet; the
    // start is not where to send the car.
    let mut places: Vec<String> = segments[dir..]
        .iter()
        .take_while(|segment| !segment.starts_with('@') && !is_google_flag(segment))
        .map(|segment| decode_segment(segment).trim().to_string())
        .collect();
    // The path's end: a slash after the last place (`/Milano/Torino/`)
    // leaves no place more.
    if dir + places.len() == segments.len() && places.last().is_some_and(String::is_empty) {
        places.pop();
    }
    match places.as_slice() {
        [_, .., last] if !last.is_empty() => Some(last.clone()),
        _ => None,
    }
}

/// Whether a Google path segment is one of its settings (`data=...`,
/// `am=t`, `entry=ttu`), not a place: a lowercase key, then `=`.
fn is_google_flag(segment: &str) -> bool {
    segment
        .split_once('=')
        .is_some_and(|(key, _)| !key.is_empty() && key.bytes().all(|b| b.is_ascii_lowercase()))
}

/// A path segment percent-decoded, `+` a space (as Google writes them).
/// A `+` written as `%2B` stays a `+`: the spaces are turned first.
fn decode_segment(segment: &str) -> String {
    percent_encoding::percent_decode_str(&segment.replace('+', " "))
        .decode_utf8_lossy()
        .into_owned()
}

/// Whether `url` is a link of a map the app opens (the hosts in
/// `harbour-electric-eel.desktop`) whose places it can read only from what
/// the link holds: one without a point or an address names none the car
/// knows (an OpenStreetMap `/node/ID`, a Waze `to=place.ID`). Google's are
/// left to the car, as other links.
fn opened_map_link(url: &str) -> bool {
    Url::parse(url).is_ok_and(|url| {
        matches!(
            MapSite::of(&url),
            Some(MapSite::Apple | MapSite::OpenStreetMap | MapSite::Waze)
        )
    })
}

/// A search's text, its `loc:` taken off (Google's `q=loc:lat,lon`).
fn search(value: &str) -> &str {
    let value = value.trim();
    value.strip_prefix("loc:").map_or(value, str::trim)
}

/// The text of a Google `/maps/{page}/TEXT` path (`search`, `place`),
/// decoded.
fn google_path_text(url: &Url, page: &str) -> Option<String> {
    let segments: Vec<&str> = url.path_segments()?.collect();
    let at = segments
        .windows(2)
        .position(|pair| pair[0] == "maps" && pair[1] == page)?;
    let text = decode_segment(segments.get(at + 2)?);
    let text = text.trim();
    (!text.is_empty() && !text.starts_with('@')).then(|| text.to_string())
}

/// `value` as a point if it is one, else as text; a pair out of range
/// is refused (`OutOfRange`), as a bare one is, never sent as an address.
fn destination_value(value: &str) -> Result<Destination, ShareParseError> {
    Ok(point(value)?.unwrap_or_else(|| Destination::Address(value.trim().to_string())))
}

/// Coordinates from a Leaflet/OSM map-view fragment: `map=zoom/lat/lon`,
/// or a bare `zoom/lat/lon` with `bare`, possibly followed by
/// `&layers=...`. Out-of-range coordinates are an error, like a bare
/// out-of-range pair.
fn map_fragment_coords(fragment: &str, bare: bool) -> Result<Option<Destination>, ShareParseError> {
    for part in fragment.split('&') {
        let Some(view) = part.strip_prefix("map=").or(bare.then_some(part)) else {
            continue;
        };
        let fields: Vec<&str> = view.split('/').collect();
        let [zoom, lat, lon] = fields.as_slice() else {
            continue;
        };
        let zoom_ok = number(zoom).is_some_and(|z| (0.0..=30.0).contains(&z));
        if let (true, Some(lat), Some(lon)) = (zoom_ok, number(lat), number(lon)) {
            return in_range(lat, lon).map(Some);
        }
    }
    Ok(None)
}

/// `text` as a finite number: Rust's float parsing takes "NaN", "inf" and
/// "infinity" for numbers, which in shared text are words ("Nan 55000").
fn number(text: &str) -> Option<f64> {
    text.trim().parse::<f64>().ok().filter(|n| n.is_finite())
}

/// Strict pair: the whole string must be exactly two numbers separated by
/// `,` `;` `~` `|` or whitespace (Bing `cp=lat~lon`, parenthesized copies),
/// in range or not (`point` tells) — this is what keeps "1600
/// Amphitheatre..." an address.
fn numeric_pair(s: &str) -> Option<(f64, f64)> {
    let s = s
        .trim()
        .trim_matches(|c: char| c == '(' || c == ')' || c == '[' || c == ']');
    // A trailing `(label)` names the point (`geo:0,0?q=lat,lng(label)`, Google
    // `?q=lat,lng(label)`); the closing parenthesis may already be trimmed.
    let s = s.split_once('(').map_or(s, |(pair, _)| pair).trim();
    if s.is_empty() {
        return None;
    }
    // The first of these the text has, in this order, else whitespace.
    let parts: Vec<&str> = match [',', ';', '~', '|']
        .into_iter()
        .find(|sep| s.contains(*sep))
    {
        Some(separator) => s.split(separator).collect(),
        None => s.split_whitespace().collect(),
    };
    if parts.len() != 2 {
        return None;
    }
    let lat = number(parts[0])?;
    let lon = number(parts[1])?;
    Some((lat, lon))
}

pub(crate) fn valid_latlon(lat: f64, lon: f64) -> bool {
    lat.is_finite()
        && lon.is_finite()
        && (-90.0..=90.0).contains(&lat)
        && (-180.0..=180.0).contains(&lon)
}

fn first_non_empty_line(s: &str) -> Option<&str> {
    s.lines().map(str::trim).find(|l| !l.is_empty())
}

/// First `http(s)://` token in the text (trailing punctuation trimmed). A
/// closing parenthesis is the link's own when it closes one opened in it
/// (Google's `/maps/search/Duomo+(Milano)`), else the text's around it.
fn first_url_token(s: &str) -> Option<String> {
    const AROUND: [char; 10] = ['<', '>', '"', '\'', '.', ',', ';', '!', '?', ':'];
    for token in s.split_whitespace() {
        let mut t = token
            .trim_start_matches(|c| c == '(' || AROUND.contains(&c))
            .trim_end_matches(AROUND);
        while t.ends_with(')') && t.matches(')').count() > t.matches('(').count() {
            t = t[..t.len() - 1].trim_end_matches(AROUND);
        }
        let lower = t.to_ascii_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") {
            return Some(t.to_string());
        }
    }
    None
}

/// Decoded value of a query parameter in a bare `a=1&b=2`
/// query string (geo: URIs).
fn query_param(query: &str, key: &str) -> Option<String> {
    form_urlencoded::parse(query.as_bytes())
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.into_owned())
}

/// `/@lat,lon` in a Google Maps path (also `/place/.../@lat,lon,zoom`): the
/// first that is a pair.
fn url_path_at_coords(url: &str) -> Result<Option<Destination>, ShareParseError> {
    let mut search = url;
    while let Some(i) = search.find("/@") {
        let after = &search[i + 2..];
        let end = after
            .find(|c: char| !c.is_ascii_digit() && c != '.' && c != '-' && c != ',' && c != '+')
            .unwrap_or(after.len());
        let nums: Vec<&str> = after[..end].split(',').collect();
        if nums.len() >= 2 {
            if let (Some(lat), Some(lon)) = (number(nums[0]), number(nums[1])) {
                return in_range(lat, lon).map(Some);
            }
        }
        search = after;
    }
    Ok(None)
}

/// Google's embedded `!3dLAT!4dLON` markers. Takes the LAST pair (most
/// specific = the destination, earlier ones are viewport hints).
fn google_3d4d_coords(url: &str) -> Result<Option<Destination>, ShareParseError> {
    let mut result = None;
    let mut search = url;
    while let Some(i) = search.find("!3d") {
        let lat_start = i + 3;
        let lat_end = search[lat_start..]
            .find('!')
            .map_or(search.len(), |j| lat_start + j);
        if let Some(j) = search[lat_end..].find("!4d") {
            let lon_start = lat_end + j + 3;
            let lon_end = search[lon_start..]
                .find('!')
                .map_or(search.len(), |k| lon_start + k);
            if let (Some(lat), Some(lon)) = (
                number(&search[lat_start..lat_end]),
                number(&search[lon_start..lon_end]),
            ) {
                result = Some((lat, lon));
            }
            search = &search[lon_end..];
        } else {
            break;
        }
    }
    result.map(|(lat, lon)| in_range(lat, lon)).transpose()
}

fn strip_prefix_case_insensitive<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.get(..prefix.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
    {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    /// RFC 5870 allows a third coordinate, the altitude
    /// (`geo:48.2010,16.3695,183`): it is ignored and the point used. (It
    /// was refused as empty: the pair parser saw three numbers.)
    #[test]
    fn geo_uri_with_altitude_is_a_point() {
        assert_eq!(
            crate::share::parse_shared_text("geo:48.2010,16.3695,183"),
            Ok(crate::share::Destination::LatLon {
                lat: 48.201,
                lon: 16.3695
            })
        );
    }

    /// Android's map intent `geo:0,0?q=lat,lng(label)` and Google's
    /// `?q=lat,lng(label)` are points: the `(label)` is ignored. (They went
    /// to the car's geocoder as "37.423,-122.084(Google)", and the link's
    /// closing parenthesis was cut, giving "45.1,9.2(Home".)
    #[test]
    fn coordinate_query_with_label_is_a_point() {
        assert_eq!(
            crate::share::parse_shared_text("geo:0,0?q=37.423,-122.084(Google)"),
            Ok(crate::share::Destination::LatLon {
                lat: 37.423,
                lon: -122.084
            })
        );
        assert_eq!(
            crate::share::parse_shared_text("https://maps.google.com/?q=45.1,9.2(Home)"),
            Ok(crate::share::Destination::LatLon {
                lat: 45.1,
                lon: 9.2
            })
        );
    }

    /// Ordinary links whose path has two numbers (`/forum/12/34/thread`,
    /// `/news/2024/05/...`) stay opaque (`Address(url)`): only a map's
    /// fragment (`#map=z/lat/lon`) is read as a view. (A path rule once sent
    /// the forum link to Chad, and refused the article as out of range.)
    #[test]
    fn numeric_path_segments_of_non_map_urls_stay_opaque() {
        for url in [
            "https://example.com/forum/12/34/thread",
            "https://example.com/news/2024/05/new-supercharger",
        ] {
            assert_eq!(
                crate::share::parse_shared_text(url),
                Ok(crate::share::Destination::Address(url.into())),
                "{url}"
            );
        }
    }

    /// An address never carries control characters (a TAB in the shared
    /// line, a decoded %0A/%09 in `q=`): Go's `NavigateAddress` refuses
    /// them, after the car was woken and its session set up. (The preview
    /// once said such a share would go.)
    #[test]
    fn address_destinations_never_contain_control_characters() {
        for text in [
            "Via Roma 1\tMilano",
            "https://maps.google.com/?q=Via+Roma%0AMilano",
            "geo:0,0?q=Via%09Roma",
        ] {
            let destination = crate::share::parse_shared_text(text);
            if let Ok(crate::share::Destination::Address(address)) = &destination {
                assert!(
                    !address.chars().any(char::is_control),
                    "{text:?} produced {destination:?}, which the protocol rejects"
                );
            }
        }
    }

    use super::*;

    fn latlon(lat: f64, lon: f64) -> Destination {
        Destination::LatLon { lat, lon }
    }

    fn addr(s: &str) -> Destination {
        Destination::Address(s.to_string())
    }

    #[test]
    fn review_unicode_addresses_do_not_panic() {
        for text in ["東京都千代田区", "🏠 Home", "a東京", "서울특별시"] {
            assert_eq!(parse_shared_text(text), Ok(addr(text)), "input {text:?}");
        }
    }

    #[test]
    fn review_directions_use_destination_not_origin_or_viewport() {
        let cases = [
            (
                "https://www.google.com/maps/dir/?api=1&origin=48.0,2.0&destination=48.8584,2.2945",
                latlon(48.8584, 2.2945),
            ),
            (
                "https://maps.apple.com/?saddr=48.0,2.0&daddr=48.8584,2.2945",
                latlon(48.8584, 2.2945),
            ),
            (
                "https://maps.google.com/?ll=48.0,2.0&daddr=Eiffel+Tower",
                addr("Eiffel Tower"),
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(parse_shared_text(input), Ok(expected), "input {input:?}");
        }
    }

    /// Directions links go where the route ends, never to the map's view
    /// (where the route was drawn); a search's text beats the view too.
    #[test]
    fn directions_go_to_the_destination_not_the_view() {
        let cases = [
            (
                "https://www.openstreetmap.org/directions?engine=fossgis_osrm_car&route=45.4642%2C9.19%3B45.0703%2C7.6869#map=9/45.3/8.4",
                latlon(45.0703, 7.6869),
            ),
            (
                "https://www.openstreetmap.org/directions?from=Milano&to=Torino#map=9/45.3/8.4",
                addr("Torino"),
            ),
            (
                "https://www.google.com/maps/dir/Milano/Torino/@45.2,8.4,9z/data=!3m1!4b1",
                addr("Torino"),
            ),
            (
                "https://www.google.com/maps/dir/45.4642,9.19/45.0703,7.6869/@45.2,8.4,9z",
                latlon(45.0703, 7.6869),
            ),
            (
                "https://www.google.com/maps/dir//Piazza+Castello,+Torino/@45.2,8.4,9z",
                addr("Piazza Castello, Torino"),
            ),
            // A slash at the end: no place after it.
            (
                "https://www.google.com/maps/dir/Milano/Torino/",
                addr("Torino"),
            ),
            // Google's maps in a country: their directions, not their view.
            (
                "https://maps.google.it/maps/dir/Milano/Torino/@45.2,8.4,9z",
                addr("Torino"),
            ),
            (
                "https://maps.google.co.uk/maps/dir/London/Bath/@51,-1,9z",
                addr("Bath"),
            ),
            (
                "https://www.openstreetmap.org/search?query=Piazza%20Castello#map=17/45.4/9.1",
                addr("Piazza Castello"),
            ),
        ];
        for (input, expected) in cases {
            assert_eq!(parse_shared_text(input), Ok(expected), "input {input:?}");
        }
        // No destination in it: refused, not its view.
        for input in [
            "https://www.openstreetmap.org/directions#map=9/45.3/8.4",
            // Only the start: never sent there.
            "https://www.openstreetmap.org/directions?route=45.46%2C9.19%3B#map=9/45.3/8.4",
            "https://www.openstreetmap.org/directions?route=45.46%2C9.19#map=9/45.3/8.4",
            "https://www.google.com/maps/dir/@45.2,8.4,9z",
        ] {
            assert_eq!(
                parse_shared_text(input),
                Err(ShareParseError::NoPlace),
                "input {input:?}"
            );
        }
        assert_eq!(
            parse_shared_text(
                "https://www.openstreetmap.org/directions?route=45.4%2C9.1%3B95.0%2C7.6"
            ),
            Err(ShareParseError::OutOfRange)
        );
    }

    /// What was looked for beats where the map was: Google's search and
    /// place paths, a search next to Google's map centre `ll=`; Google's
    /// `loc:` and a `geo:` search are points. Apple's `ll=` is its place's.
    #[test]
    fn a_search_goes_where_it_looked_not_to_the_map_view() {
        let addr = |a: &str| Destination::Address(a.into());
        let point = |lat, lon| Destination::LatLon { lat, lon };
        for (input, expected) in [
            (
                "https://www.google.com/maps/search/Via+Roma+1,+Milano/@41.9,12.5,12z",
                addr("Via Roma 1, Milano"),
            ),
            // A place page's view is centred on it: its point; no view, its text.
            (
                "https://www.google.com/maps/place/Duomo+di+Milano/@45.4642,9.1916,17z",
                point(45.4642, 9.1916),
            ),
            (
                "https://www.google.com/maps/place/Duomo+di+Milano",
                addr("Duomo di Milano"),
            ),
            (
                "https://www.google.com/maps?q=Via+Roma&ll=41.9,12.5",
                addr("Via Roma"),
            ),
            (
                "https://www.google.com/maps?q=loc:45.4,9.1",
                point(45.4, 9.1),
            ),
            ("geo:?q=45.4,9.1", point(45.4, 9.1)),
            (
                "https://maps.apple.com/?q=Eiffel+Tower&ll=48.8584,2.2945",
                point(48.8584, 2.2945),
            ),
        ] {
            assert_eq!(parse_shared_text(input), Ok(expected), "{input}");
        }
    }

    /// A place path that is a pair out of range is refused, as a bare one
    /// is; a link's own parentheses are kept, those around it are not; a
    /// `geo:` comma written `%2C` is a comma.
    #[test]
    fn odd_links_are_read_as_written() {
        assert_eq!(
            parse_shared_text("https://www.google.com/maps/place/999,999"),
            Err(ShareParseError::OutOfRange)
        );
        assert_eq!(
            parse_shared_text("https://www.google.com/maps/place/45.4,9.1"),
            Ok(Destination::LatLon {
                lat: 45.4,
                lon: 9.1
            })
        );
        for input in [
            "https://www.google.com/maps/search/Duomo+(Milano)",
            "(https://www.google.com/maps/search/Duomo+(Milano))",
            "See https://www.google.com/maps/search/Duomo+(Milano).",
        ] {
            assert_eq!(
                parse_shared_text(input),
                Ok(Destination::Address("Duomo (Milano)".into())),
                "{input}"
            );
        }
        assert_eq!(
            parse_shared_text("(https://www.google.com/maps/search/Duomo)"),
            Ok(Destination::Address("Duomo".into()))
        );
        assert_eq!(
            parse_shared_text("geo:48.8%2C2.2"),
            Ok(Destination::LatLon {
                lat: 48.8,
                lon: 2.2
            })
        );
    }

    /// Yandex writes the longitude first in `ll` and `pt`, the latitude
    /// first in a route (`rtext`); Google's directions may end in a
    /// coordinate pair or a flag segment (`am=t`); a `geo:` or a pair on
    /// a later line is the place; an address the car would refuse for its
    /// bytes is refused here, not after the preview passed it.
    #[test]
    fn links_read_as_their_sites_write_them() {
        let point = |lat, lon| Ok(Destination::LatLon { lat, lon });
        let cases = [
            (
                "https://yandex.ru/maps/?ll=37.617635,55.755814&z=10",
                point(55.755_814, 37.617_635),
            ),
            (
                "https://yandex.com/maps/213/moscow/?pt=37.6,55.7,pm2rdm&z=12",
                point(55.7, 37.6),
            ),
            (
                "https://yandex.ru/maps/?rtext=59.967870,30.242658~59.898495,30.299559&rtt=auto",
                point(59.898_495, 30.299_559),
            ),
            (
                "https://yandex.ru/maps/?text=Red+Square&ll=37.6,55.7",
                Ok(Destination::Address("Red Square".into())),
            ),
            (
                "https://yandex.ru/maps/?ll=200,55",
                Err(ShareParseError::OutOfRange),
            ),
            (
                "https://www.google.com/maps/dir/Milano/45.4642,9.19/@45.4,9.1,12z",
                point(45.4642, 9.19),
            ),
            (
                "https://www.google.com/maps/dir/Milano/Torino/am=t/data=!4m2",
                Ok(Destination::Address("Torino".into())),
            ),
            // Yandex's other addresses for its maps, longitude first too.
            (
                "https://maps.yandex.ru/?ll=37.617635,55.755814&z=10",
                point(55.755_814, 37.617_635),
            ),
            (
                "https://yandex.ru/web-maps/?ll=37.617635,55.755814&z=10",
                point(55.755_814, 37.617_635),
            ),
            // A Yandex route with only its start goes nowhere yet.
            (
                "https://yandex.ru/maps/?rtext=59.967870,30.242658~&rtt=auto",
                Err(ShareParseError::NoPlace),
            ),
            // "What's here?": the object's point (longitude first), not the
            // map's centre.
            (
                "https://yandex.ru/maps/?ll=30.3,59.9&whatshere[point]=37.444076,55.776788&whatshere[zoom]=17",
                point(55.776_788, 37.444_076),
            ),
            (
                "https://yandex.ru/maps/?ll=30.3,59.9&whatshere%5Bpoint%5D=37.444076,55.776788",
                point(55.776_788, 37.444_076),
            ),
            // A place selected on the map (a real link): its point, not the
            // map's centre.
            (
                "https://yandex.ru/maps/2/saint-petersburg/?ll=30.453928,59.910301&mode=poi&poi[point]=30.453753,59.910354&poi[uri]=ymapsbm1://org?oid=25470756727&z=19",
                point(59.910_354, 30.453_753),
            ),
            // A search that is a pair out of range is refused, as a bare one.
            (
                "https://yandex.ru/maps/?text=999,999",
                Err(ShareParseError::OutOfRange),
            ),
            // Another site's `#a/b/c` is its own business, not a map view.
            (
                "https://example.com/book#3/1/2",
                Ok(Destination::Address("https://example.com/book#3/1/2".into())),
            ),
            (
                "https://www.openstreetmap.org/#15/45.4642/9.19",
                point(45.4642, 9.19),
            ),
            (
                "https://example.com/map#map=15/45.4642/9.19",
                point(45.4642, 9.19),
            ),
            // Directions with only their start (`saddr=`): nowhere yet, not
            // the map view.
            (
                "https://maps.google.com/maps?saddr=Milano&ll=45.4,9.1",
                Err(ShareParseError::NoPlace),
            ),
            (
                "https://maps.apple.com/?saddr=Milano&ll=45.4,9.1",
                Err(ShareParseError::NoPlace),
            ),
            // A Google place page that is itself a point: that point, not
            // where the map was panned.
            (
                "https://www.google.com/maps/place/45.4642,9.19/@45.5,9.3,15z",
                point(45.4642, 9.19),
            ),
        ];
        let wrong: Vec<String> = cases
            .into_iter()
            .filter_map(|(input, expected)| {
                let read = parse_shared_text(input);
                (read != expected).then(|| format!("{input}: {read:?}, not {expected:?}"))
            })
            .collect();
        assert!(wrong.is_empty(), "{wrong:#?}");
        // 1000 characters, 3000 bytes: the car takes 2000 bytes at most.
        assert_eq!(
            parse_shared_text(&"東".repeat(1000)),
            Err(ShareParseError::TooLong)
        );
        assert!(parse_shared_text(&"東".repeat(600)).is_ok());
    }

    /// Shared text without a link: a `geo:` URI or coordinates written as
    /// such on any line, else the first line as it is.
    #[test]
    fn lines_read_as_they_are_written() {
        let point = |lat, lon| Ok(Destination::LatLon { lat, lon });
        let cases = [
            ("Home\ngeo:45.4642,9.19", point(45.4642, 9.19)),
            // A URI ends at a space: the words after it are its label.
            ("geo:45.46,9.19 Casa", point(45.46, 9.19)),
            (
                "geo:0,0?q=Piazza del Duomo, Milano",
                Ok(Destination::Address("Piazza del Duomo, Milano".into())),
            ),
            ("Duomo\n45.4642, 9.19", point(45.4642, 9.19)),
            // After the first line, plain numbers are no point: a meeting's
            // time, a house number.
            (
                "Riunione\n10 30\nVia Roma 1, Milano",
                Ok(Destination::Address("Riunione".into())),
            ),
            ("Duomo\n45 9", Ok(Destination::Address("Duomo".into()))),
            (
                "Duomo\n45.4642 9.19",
                Ok(Destination::Address("Duomo".into())),
            ),
            // The first line alone is read as before.
            ("10 30", point(10.0, 30.0)),
            // Words Rust's float parsing takes for numbers ("NaN", "inf")
            // are words: an address, not a pair out of range.
            ("Nan 55000", Ok(Destination::Address("Nan 55000".into()))),
            ("Inf 1", Ok(Destination::Address("Inf 1".into()))),
        ];
        for (input, expected) in cases {
            assert_eq!(parse_shared_text(input), expected, "{input}");
        }
    }

    /// A Google path segment: `+` a space, `%2B` a plus, UTF-8 escapes
    /// read, `&` and `=` kept as written.
    #[test]
    fn a_path_segment_is_decoded_as_google_writes_it() {
        assert_eq!(
            decode_segment("Piazza+Castello%2C+Torino"),
            "Piazza Castello, Torino"
        );
        assert_eq!(decode_segment("A%2BB"), "A+B");
        assert_eq!(decode_segment("Caf%C3%A9"), "Café");
        assert_eq!(decode_segment("Bar&Co=1"), "Bar&Co=1");
    }

    /// A Google directions link with only its start (`/maps/dir/Milano//`)
    /// goes nowhere: never to the start. Another site's `to=` or `/dir/`
    /// is not a map's directions.
    #[test]
    fn directions_are_read_only_where_maps_write_them() {
        for input in [
            "https://www.google.com/maps/dir/Milano//@45.2,8.4,9z",
            "https://www.google.com/maps/dir/Milano/",
            "https://www.google.it/maps/dir/Milano",
        ] {
            assert_eq!(
                parse_shared_text(input),
                Err(ShareParseError::NoPlace),
                "input {input:?}"
            );
        }
        assert_eq!(
            parse_shared_text("https://www.google.co.uk/maps/dir/London/Bath/@51,-1,9z").unwrap(),
            addr("Bath")
        );
        // Not a map's: the URL itself goes, as any other site's.
        for input in [
            "https://maps.google.example.com/maps/dir/Milano/Torino/",
            "https://google.evil.co.uk/maps/dir/Milano/Torino/",
            "https://example.com/share?to=bob",
            "https://example.com/dir/45.4,9.1",
            "https://example.com/directions?route=45.4%2C9.1%3B45.0%2C7.6",
        ] {
            assert_eq!(parse_shared_text(input), Ok(addr(input)), "input {input:?}");
        }
    }

    // The spike-doc §5 contract vectors.
    #[test]
    fn test_contract_vectors() {
        let cases: &[(&str, Destination)] = &[
            ("geo:48.8584,2.2945", latlon(48.8584, 2.2945)),
            ("geo:48.8584,2.2945?q=Eiffel+Tower", latlon(48.8584, 2.2945)),
            (
                "geo:0,0?q=1600+Amphitheatre+Parkway",
                addr("1600 Amphitheatre Parkway"),
            ),
            ("48.8584, 2.2945", latlon(48.8584, 2.2945)),
            (
                "https://maps.google.com/?q=48.8584,2.2945",
                latlon(48.8584, 2.2945),
            ),
            (
                "https://www.google.com/maps/place/Eiffel+Tower/@48.8584,2.2945,17z",
                latlon(48.8584, 2.2945),
            ),
            (
                "https://maps.apple.com/?q=Eiffel+Tower&ll=48.8584,2.2945",
                latlon(48.8584, 2.2945),
            ),
            (
                "https://www.openstreetmap.org/#map=17/48.8584/2.2945",
                latlon(48.8584, 2.2945),
            ),
            (
                "1600 Amphitheatre Parkway, Mountain View, CA",
                addr("1600 Amphitheatre Parkway, Mountain View, CA"),
            ),
            (
                "https://maps.google.com/?q=Eiffel+Tower",
                addr("Eiffel Tower"),
            ),
        ];
        for (input, want) in cases {
            let got = parse_shared_text(input)
                .unwrap_or_else(|e| panic!("input {input:?} should parse, got error {e}"));
            assert_eq!(&got, want, "input {input:?}");
        }

        assert_eq!(parse_shared_text(""), Err(ShareParseError::Empty));
        assert_eq!(parse_shared_text("   \n  "), Err(ShareParseError::Empty));
        // Out-of-range pairs must error, never become "addresses".
        assert_eq!(
            parse_shared_text("999,999"),
            Err(ShareParseError::OutOfRange)
        );
        assert_eq!(
            parse_shared_text("geo:999,999"),
            Err(ShareParseError::OutOfRange)
        );
        assert_eq!(
            parse_shared_text(&"x".repeat(2001)),
            Err(ShareParseError::TooLong)
        );
    }

    #[test]
    fn test_android_share_multiline_prefers_url() {
        // Timdorr-doc shape: "address\n\nhttps://...".
        let got =
            parse_shared_text("Eiffel Tower\n\nhttps://maps.google.com/?q=48.8584,2.2945").unwrap();
        assert_eq!(got, latlon(48.8584, 2.2945));
    }

    #[test]
    fn test_separators_and_whitespace() {
        assert_eq!(
            parse_shared_text("48.8584;2.2945").unwrap(),
            latlon(48.8584, 2.2945)
        );
        assert_eq!(
            parse_shared_text("48.8584 2.2945").unwrap(),
            latlon(48.8584, 2.2945)
        );
        assert_eq!(
            parse_shared_text("  48.8584 , 2.2945  ").unwrap(),
            latlon(48.8584, 2.2945)
        );
        assert_eq!(
            parse_shared_text("-33.8688, 151.2093").unwrap(),
            latlon(-33.8688, 151.2093)
        );
    }

    /// Links the app opens: Apple's newer place links carry the point,
    /// or the address; Waze's directions the point after `ll.`. None of
    /// them reaches the car as the URL itself.
    #[test]
    fn opened_map_links_give_the_place_not_the_url() {
        assert_eq!(
            parse_shared_text(
                "https://maps.apple.com/place?coordinate=45.4642,9.19&name=Duomo&address=Piazza%20del%20Duomo,%20Milano"
            )
            .unwrap(),
            latlon(45.4642, 9.19)
        );
        assert_eq!(
            parse_shared_text("https://maps.apple.com/?address=Piazza%20del%20Duomo,%20Milano")
                .unwrap(),
            addr("Piazza del Duomo, Milano")
        );
        // Its label is not where to go: the address is.
        assert_eq!(
            parse_shared_text("https://maps.apple.com/?q=Casa&address=Via%20Roma%201,%20Milano")
                .unwrap(),
            addr("Via Roma 1, Milano")
        );
        assert_eq!(
            parse_shared_text("https://www.waze.com/live-map/directions?to=ll.45.4%2C9.1").unwrap(),
            latlon(45.4, 9.1)
        );
        assert_eq!(
            parse_shared_text("https://waze.com/live-map/directions?to=ll.45.4,9.1&from=ll.1,2")
                .unwrap(),
            latlon(45.4, 9.1)
        );
        assert_eq!(
            parse_shared_text("https://waze.com/live-map/directions?to=ll.95.4,9.1"),
            Err(ShareParseError::OutOfRange)
        );
        // No point nor address in them: said, not sent as an address.
        for link in [
            "https://www.openstreetmap.org/node/123456",
            "https://osm.org/way/42",
            "https://waze.com/live-map/directions?to=place.ChIJabc",
            "https://maps.apple.com/place?place-id=I1234",
            // Words before it on its line: not sent as that line.
            "Here: https://www.openstreetmap.org/node/123456",
        ] {
            assert_eq!(
                parse_shared_text(link),
                Err(ShareParseError::NoPlace),
                "{link}"
            );
        }
        // An OpenStreetMap node with its map view still gives the point.
        assert_eq!(
            parse_shared_text("https://www.openstreetmap.org/node/123456#map=19/45.46/9.19")
                .unwrap(),
            latlon(45.46, 9.19)
        );
        // Another site's link still goes to the car as it is.
        assert_eq!(
            parse_shared_text("https://share.here.com/p/s-abc").unwrap(),
            addr("https://share.here.com/p/s-abc")
        );
    }

    /// Every map host the app claims (but Google's, left to the car) is one
    /// whose unreadable links are refused.
    #[test]
    fn every_claimed_map_host_is_known() {
        let desktop = include_str!("../../app/harbour-electric-eel.desktop");
        let hosts: Vec<&str> = desktop
            .lines()
            .find_map(|line| line.strip_prefix("MimeType="))
            .unwrap()
            .split(';')
            .filter_map(|mime| mime.strip_prefix("x-url-handler/"))
            .filter(|host| !host.contains("tesla.com") && !host.contains("google"))
            .collect();
        assert!(hosts.len() >= 5, "{hosts:?}");
        for host in hosts {
            assert!(opened_map_link(&format!("https://{host}/x")), "{host}");
        }
    }

    #[test]
    fn test_house_number_is_not_coordinates() {
        // Regression: a street address starting with a number must not
        // parse as a coordinate pair.
        assert_eq!(
            parse_shared_text("1600 Amphitheatre Parkway").unwrap(),
            addr("1600 Amphitheatre Parkway")
        );
    }

    #[test]
    fn test_no_silent_swap() {
        // 200°E is invalid; auto-swapping to (2.29, 48.85) would route to
        // the wrong continent. Reject instead.
        assert_eq!(
            parse_shared_text("48.8584, 200"),
            Err(ShareParseError::OutOfRange)
        );
    }

    #[test]
    fn test_osm_query_params() {
        assert_eq!(
            parse_shared_text("https://www.openstreetmap.org/?mlat=48.8584&mlon=2.2945").unwrap(),
            latlon(48.8584, 2.2945)
        );
    }

    #[test]
    fn test_google_3d4d_embedded() {
        let url = "https://www.google.com/maps/place/X/@48.0,2.0,17z/data=!3m1!4b1!4m6!3m5!1s0x0!7e2!8m2!3d48.8584!4d2.2945";
        assert_eq!(parse_shared_text(url).unwrap(), latlon(48.8584, 2.2945));
    }

    #[test]
    fn test_opaque_url_passes_through() {
        let url = "https://share.here.com/l/abc123";
        assert_eq!(parse_shared_text(url).unwrap(), addr(url));
    }

    #[test]
    fn test_generic_param_scan() {
        // Bing cp with tilde separator.
        assert_eq!(
            parse_shared_text("https://www.bing.com/maps?cp=48.8584~2.2945&lvl=16").unwrap(),
            latlon(48.8584, 2.2945)
        );
        // OSMAnd-style split lat/lon params.
        assert_eq!(
            parse_shared_text("http://osmand.net/go?lat=48.8584&lon=2.2945&z=15").unwrap(),
            latlon(48.8584, 2.2945)
        );
        // Zoom-first query order: singles can never match as pairs.
        assert_eq!(
            parse_shared_text("https://www.waze.com/ul?z=10&ll=48.8584,2.2945").unwrap(),
            latlon(48.8584, 2.2945)
        );
        // Tile z/x/y: last pair out of range, stays opaque, never coords.
        let tile = "https://tile.openstreetmap.org/17/65535/48351.png";
        assert_eq!(parse_shared_text(tile).unwrap(), addr(tile));
    }

    #[test]
    fn test_addresses_with_numbers_stay_addresses() {
        // The generic scan only applies inside URLs: bare text with small
        // numbers is an address, never silently hijacked as coordinates
        // (contrast OSM #map, where structure disambiguates).
        assert_eq!(
            parse_shared_text("Via Roma 45, 09125 Cagliari").unwrap(),
            addr("Via Roma 45, 09125 Cagliari")
        );
        assert_eq!(
            parse_shared_text("1600 Amphitheatre Parkway").unwrap(),
            addr("1600 Amphitheatre Parkway")
        );
    }

    #[test]
    fn test_geo_case_insensitive() {
        assert_eq!(
            parse_shared_text("GEO:48.8584,2.2945").unwrap(),
            latlon(48.8584, 2.2945)
        );
    }

    #[test]
    fn test_ingress_intel_links() {
        // Stock / IITC Mobile share: pll is the portal (destination).
        assert_eq!(
            parse_shared_text(
                "https://intel.ingress.com/intel?ll=48.85,2.29&z=17&pll=48.8584,2.2945"
            )
            .unwrap(),
            latlon(48.8584, 2.2945)
        );
        // IITC desktop permalink without /intel path.
        assert_eq!(
            parse_shared_text("https://intel.ingress.com/?pll=48.8584,2.2945&z=19").unwrap(),
            latlon(48.8584, 2.2945)
        );
        // No pll: fall back to the map center ll.
        assert_eq!(
            parse_shared_text("https://intel.ingress.com/intel?ll=48.8584,2.2945&z=17").unwrap(),
            latlon(48.8584, 2.2945)
        );
        // Portal name + link, the Android share shape.
        assert_eq!(
            parse_shared_text(
                "Tour Eiffel\n\nhttps://intel.ingress.com/intel?ll=48.85,2.29&z=17&pll=48.8584,2.2945"
            )
            .unwrap(),
            latlon(48.8584, 2.2945)
        );
    }

    #[test]
    fn test_percent_decoding_preserves_utf8() {
        // %C3%A9 is UTF-8 for é. Decoding each %XX byte as a latin-1 char
        // yields "CafÃ©" (two codepoints) instead of "Café".
        assert_eq!(query_param("q=Caf%C3%A9", "q").as_deref(), Some("Café"));
        assert_eq!(
            parse_shared_text("https://maps.google.com/?q=Caf%C3%A9").unwrap(),
            addr("Café")
        );
    }

    #[test]
    fn test_parenthesized_out_of_range_is_not_address() {
        // parse_latlon_pair trims ()/[] but looks_like_latlon_pair does not,
        // so a bracketed out-of-range pair falls through to Address instead
        // of OutOfRange and would be sent to the geocoder.
        assert_eq!(
            parse_shared_text("(999,999)"),
            Err(ShareParseError::OutOfRange)
        );
        assert_eq!(
            parse_shared_text("[999,999]"),
            Err(ShareParseError::OutOfRange)
        );
        assert_eq!(
            parse_shared_text("(48.8584, 200)"),
            Err(ShareParseError::OutOfRange)
        );
    }

    #[test]
    fn review_url_embedded_out_of_range_is_not_silent_address() {
        // Bare "999,999" is Err(OutOfRange) (see test_contract_vectors), but
        // a URL-embedded destination goes through destination_value(), which
        // maps ANY parse failure — including out-of-range — to
        // Address(value). "daddr=999,999" therefore becomes Ok(Address("999,999"))
        // and would be sent to the car geocoder as an address instead of
        // failing fast like the identical bare pair.
        for url in [
            "https://maps.google.com/?daddr=999,999",
            "https://www.google.com/maps/dir/?api=1&destination=999,999",
            "https://intel.ingress.com/?pll=999,999&z=19",
        ] {
            let got = parse_shared_text(url);
            assert_ne!(
                got,
                Ok(addr("999,999")),
                "URL-embedded out-of-range coords must not become a bare address: {url:?} got {got:?}"
            );
        }
    }

    #[test]
    fn production_path_coords_out_of_range_must_error_not_address() {
        // Bare "999,999" is Err(OutOfRange), and param-embedded "daddr=999,999"
        // is guarded by check_range — but path-embedded coordinates
        // ("/@lat,lon", "!3d/!4d", OSM "#map=z/lat/lon") silently fall through
        // to Ok(None) and become Ok(Address(url)) for a lone URL, routing an
        // obvious coordinate typo to the car geocoder instead of failing fast
        // like the identical bare pair.
        for url in [
            "https://www.google.com/maps/@999,999,17z",
            "https://www.google.com/maps/place/X/@48.0,2.0,17z/data=!3m1!4b1!4m6!3m5!1s0x0!7e2!8m2!3d999!4d999",
            "https://www.openstreetmap.org/#map=17/999/999",
            "https://www.openstreetmap.org/#map=17/200/2.2945",
        ] {
            let got = parse_shared_text(url);
            assert_eq!(
                got,
                Err(ShareParseError::OutOfRange),
                "path-embedded out-of-range coords must error like bare pairs: {url:?} got {got:?}"
            );
        }
    }

    #[test]
    fn production_geo_zero_without_query_must_error_not_literal() {
        // geo:0,0 without ?q= is the RFC 5870 "no destination" placeholder.
        // parse_geo_uri returns Ok(None) for it, and the caller falls through
        // to Ok(Address("geo:0,0")) — sending the literal string "geo:0,0" to
        // the car geocoder. It must fail instead of becoming an address.
        for input in ["geo:0,0", "geo:0,0;u=10", "GEO:0,0"] {
            let got = parse_shared_text(input);
            assert!(
                got.is_err(),
                "placeholder {input:?} must error, not become {got:?}"
            );
        }
    }
}
