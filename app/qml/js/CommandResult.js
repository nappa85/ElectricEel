.pragma library

// Readable views of the commands' replies. The backend answers with the
// car's own protojson (camelCase field names, enums as their proto names,
// bytes as base64, 64-bit integers as strings); this turns it into a summary
// line and label/value rows for ResultPage.qml. ES5 only: Qt 5.6's engine.

var ROLES = {
    ROLE_OWNER: qsTr("Owner"),
    ROLE_DRIVER: qsTr("Driver"),
    ROLE_SERVICE: qsTr("Service"),
    ROLE_FM: qsTr("Fleet manager"),
    ROLE_VEHICLE_MONITOR: qsTr("Vehicle monitor"),
    ROLE_CHARGING_MANAGER: qsTr("Charging manager"),
    ROLE_GUEST: qsTr("Guest"),
    ROLE_NONE: qsTr("No role")
}

var FORM_FACTORS = {
    KEY_FORM_FACTOR_NFC_CARD: qsTr("Key card"),
    KEY_FORM_FACTOR_IOS_DEVICE: qsTr("iPhone"),
    KEY_FORM_FACTOR_ANDROID_DEVICE: qsTr("Android phone"),
    KEY_FORM_FACTOR_CLOUD_KEY: qsTr("App or service (cloud key)"),
    KEY_FORM_FACTOR_UNKNOWN: qsTr("Unknown type")
}

var BASE64 = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"

// Standard or URL-safe base64, padded or not, to an array of byte values.
function base64Bytes(text) {
    var clean = String(text || "").replace(/-/g, "+").replace(/_/g, "/").replace(/[^A-Za-z0-9+\/]/g, "")
    var bytes = []
    var buffer = 0
    var bits = 0
    for (var i = 0; i < clean.length; i++) {
        buffer = (buffer << 6) | BASE64.indexOf(clean.charAt(i))
        bits += 6
        if (bits >= 8) {
            bits -= 8
            bytes.push((buffer >> bits) & 0xff)
        }
    }
    return bytes
}

function hex(bytes) {
    var out = ""
    for (var i = 0; i < bytes.length; i++)
        out += (bytes[i] < 16 ? "0" : "") + bytes[i].toString(16)
    return out
}

// The 65-byte public point of a PEM public key (SubjectPublicKeyInfo: the
// point is the DER's last 65 bytes), as hex; "" when it is none.
function pemPointHex(pem) {
    var body = String(pem || "").replace(/-----[^-]+-----/g, "")
    var der = base64Bytes(body)
    if (der.length < 65 || der[der.length - 65] !== 4)
        return ""
    return hex(der.slice(der.length - 65))
}

// A short, stable way to tell keys apart on screen: the point's first and
// last hex digits, without the 04 prefix every uncompressed point has.
function fingerprint(pointHex) {
    if (pointHex.length !== 130)
        return pointHex
    return pointHex.substr(2, 8) + "…" + pointHex.substr(126, 4)
}

// list-keys: the car's key slots. `ownPem` marks this phone's key.
// Each key: { slot, role, type, pointHex, fingerprint, own }.
function keys(stdout, ownPem) {
    var list = JSON.parse(stdout)
    var own = pemPointHex(ownPem)
    var out = []
    for (var i = 0; i < list.length; i++) {
        var entry = list[i] || {}
        var point = hex(base64Bytes(entry.publicKey ? entry.publicKey.PublicKeyRaw : ""))
        var formFactor = entry.metadataForKey && entry.metadataForKey.keyFormFactor
                ? entry.metadataForKey.keyFormFactor : "KEY_FORM_FACTOR_UNKNOWN"
        var role = entry.keyRole || "ROLE_NONE"
        out.push({
            slot: entry.slot || 0,
            role: ROLES[role] || role,
            type: FORM_FACTORS[formFactor] || formFactor,
            pointHex: point,
            fingerprint: fingerprint(point),
            own: own.length > 0 && point === own
        })
    }
    return out
}

// "chargeLimitSoc" -> "Charge limit soc".
function humanize(name) {
    var words = String(name).replace(/_/g, " ").replace(/([a-z0-9])([A-Z])/g, "$1 $2").toLowerCase()
    return words.charAt(0).toUpperCase() + words.slice(1)
}

function isEmptyObject(value) {
    if (value === null || typeof value !== "object" || value instanceof Array)
        return false
    for (var key in value)
        return false
    return true
}

function scalar(value) {
    if (typeof value === "boolean")
        return value ? qsTr("Yes") : qsTr("No")
    if (typeof value === "number" && Math.floor(value) !== value)
        return String(Math.round(value * 100) / 100)
    return String(value)
}

// Flattens protojson into label/value rows. A oneof enum variant
// ({"Charging": {}}) reads as its name; nested messages prefix their fields
// with the message's name.
function rows(value, prefix, out) {
    out = out || []
    prefix = prefix || ""
    if (value instanceof Array) {
        if (value.length === 0)
            out.push({ label: prefix, value: qsTr("None") })
        for (var i = 0; i < value.length; i++)
            rows(value[i], prefix + (prefix.length ? " " : "") + "#" + (i + 1), out)
        return out
    }
    if (value !== null && typeof value === "object") {
        var keys = []
        for (var key in value)
            keys.push(key)
        if (keys.length === 1 && isEmptyObject(value[keys[0]])) {
            out.push({ label: prefix, value: humanize(keys[0]) })
            return out
        }
        for (var k = 0; k < keys.length; k++) {
            var label = humanize(keys[k])
            rows(value[keys[k]], prefix.length ? prefix + " › " + label : label, out)
        }
        return out
    }
    out.push({ label: prefix, value: scalar(value) })
    return out
}

// The car's state queries answer with a VehicleData message holding one
// category: its fields are shown without that wrapper.
function unwrap(object) {
    var keys = []
    for (var key in object)
        keys.push(key)
    if (keys.length === 1 && object[keys[0]] !== null && typeof object[keys[0]] === "object"
            && !(object[keys[0]] instanceof Array))
        return object[keys[0]]
    return object
}

// The reply of `commandId` as { summary, rows }: rows is empty when the
// summary says it all. `ownPem` is this phone's public key.
function format(commandId, stdout, ownPem) {
    var text = String(stdout || "").trim()
    if (text.length === 0)
        return { summary: qsTr("Done"), rows: [] }
    var data
    try {
        data = JSON.parse(text)
    } catch (e) {
        return { summary: text, rows: [] }
    }
    if (commandId === "list-keys") {
        var list = keys(text, ownPem)
        var keyRows = []
        for (var i = 0; i < list.length; i++)
            keyRows.push({
                label: list[i].role + " · " + list[i].type + (list[i].own ? " · " + qsTr("this phone") : ""),
                value: list[i].fingerprint
            })
        // No plural forms: lupdate does not mark JavaScript ones.
        return { summary: qsTr("Keys in the car: %1").arg(list.length), rows: keyRows }
    }
    if (typeof data !== "object" || data === null)
        return { summary: scalar(data), rows: [] }
    var flat = rows(unwrap(data))
    if (flat.length === 0)
        return { summary: qsTr("The car reported nothing"), rows: [] }
    return { summary: qsTr("Tap to show the details"), rows: flat }
}

// The days of a schedule's Sunday-first bitmask, in the locale's short
// names: "Mon, Wed" or "Every day". `dayName(i)` names day i, 0 = Sunday.
function days(mask, dayName) {
    if ((mask & 127) === 127)
        return qsTr("Every day")
    if ((mask & 127) === 62)
        return qsTr("Weekdays")
    var names = []
    // Monday first, Sunday last, as a week reads in most locales.
    for (var i = 1; i <= 7; i++) {
        var day = i % 7
        if (mask & (1 << day))
            names.push(dayName(day))
    }
    return names.length ? names.join(", ") : qsTr("No days")
}

// Minutes after midnight as "HH:MM".
function clock(minutes) {
    var m = Number(minutes) || 0
    var h = Math.floor(m / 60)
    var mm = m % 60
    return (h < 10 ? "0" : "") + h + ":" + (mm < 10 ? "0" : "") + mm
}

// The car's schedules from `state charge-schedule` or `state
// precondition-schedule` (kind "charge" or "precondition"), normalized:
// { id, name, days, start, end, time, once, enabled, latitude, longitude }.
// start/end are minutes after midnight, or -1 when not set (charge); time
// is the preconditioning time. IDs are 64-bit: kept as strings.
function schedules(stdout, kind) {
    var data = JSON.parse(stdout)
    var list = kind === "charge"
            ? ((data.chargeScheduleState || {}).chargeSchedules || [])
            : ((data.preconditioningScheduleState || {}).preconditionSchedules || [])
    var out = []
    for (var i = 0; i < list.length; i++) {
        var s = list[i] || {}
        out.push({
            id: s.id === undefined ? "0" : String(s.id),
            name: s.name || "",
            days: s.daysOfWeek || 0,
            start: s.startEnabled ? (s.startTime || 0) : -1,
            end: s.endEnabled ? (s.endTime || 0) : -1,
            time: s.preconditionTime || 0,
            once: !!s.oneTime,
            enabled: !!s.enabled,
            latitude: s.latitude || 0,
            longitude: s.longitude || 0
        })
    }
    return out
}

// A schedule's times, as a line: "22:00 – 06:00", "From 22:00", "Until
// 06:00" (charge) or "Ready at 07:30" (precondition).
function scheduleTimes(schedule, kind) {
    if (kind !== "charge")
        return qsTr("Ready at %1").arg(clock(schedule.time))
    if (schedule.start >= 0 && schedule.end >= 0)
        return clock(schedule.start) + " – " + clock(schedule.end)
    if (schedule.start >= 0)
        return qsTr("From %1").arg(clock(schedule.start))
    return qsTr("Until %1").arg(clock(schedule.end))
}

// The car's position from `state location`, or null when it has none.
function location(stdout) {
    var state = unwrap(JSON.parse(stdout))
    if (typeof state.latitude !== "number" || typeof state.longitude !== "number")
        return null
    return { latitude: state.latitude, longitude: state.longitude }
}

// The day names the backend reads (protocol_commands.rs Days), Sunday
// first as the car's bitmask is.
var DAY_ARGS = ["sun", "mon", "tue", "wed", "thu", "fri", "sat"]

// The arguments of charging-schedule-add / precondition-schedule-add, in
// the catalog's positional order (DAYS, TIME, LATITUDE, LONGITUDE, REPEAT,
// ID, ENABLED). `schedule` as schedules() returns it; a new one has id "".
function scheduleArgs(schedule, kind) {
    var days = []
    for (var day = 0; day < 7; day++)
        if (schedule.days & (1 << day))
            days.push(DAY_ARGS[day])
    var time = kind === "charge"
            ? (schedule.start >= 0 ? clock(schedule.start) : "") + "-" + (schedule.end >= 0 ? clock(schedule.end) : "")
            : clock(schedule.time)
    return [
        (schedule.days & 127) === 127 ? "all" : days.join(","),
        time,
        String(schedule.latitude),
        String(schedule.longitude),
        schedule.once ? "once" : "",
        schedule.id || "",
        schedule.enabled ? "true" : "false"
    ]
}
