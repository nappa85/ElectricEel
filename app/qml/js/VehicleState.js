// Parses the dashboard's status (TeslaClient.readStatus: Rust's `status`,
// one reply by part, each the protojson of `body-controller-state` or
// `state <category>`) into a flat status object the dashboard binds to.
//
// Two things that are easy to get wrong here, both confirmed against the
// v0.4.1 tag this project pins (cmd/tesla-control/commands.go,
// pkg/vehicle/state.go, pkg/protocol/protobuf/vehicle.proto) after the
// first version of this file got both wrong at once:
//
// 1. CATEGORY argument values are tesla-control's own short names ("charge",
//    "climate", "closures", ...), not the Fleet API's "_state"-suffixed
//    vehicle_data JSON section names. GetCategory() fails fast on an unknown
//    name (before any BLE I/O), so passing the wrong name looks like the
//    command silently does nothing rather than an obvious error.
// 2. `car.GetState()` returns a `VehicleData` wrapper message, so the
//    parsed JSON is `{"closuresState": {...fields...}}`, not the fields
//    directly at the top level - each merge* function below unwraps its
//    category's field first.
//
// Also, per vehicle.proto: every state category is served over the
// Infotainment domain (car.GetState's own doc comment), same as
// climate/charge commands - unlike lock/unlock and body-controller-state,
// which go through VCSEC and work even while infotainment is asleep. So all
// three legs of the dashboard refresh can fail while lock/unlock keep
// working fine, if the vehicle is asleep. FirstPage.qml surfaces that as a
// hint to wake the vehicle rather than a bare "?".
//
// The state fields the dashboard reads are optional in vehicle.proto
// (`oneof optional_...`), so the car sends a known false or 0 as such: a
// missing key means "unknown" - the car, Home Assistant or Tesla had no
// reading. merge* below keeps the previous value for a missing field (the
// windows read null: no reading of any of them). The body controller's
// closure states are plain enums, but its reply is serialized with
// EmitUnpopulated, so they are always present over Bluetooth.

.pragma library

// Tesla-model metadata for the car graphic on the front page. The `id`
// doubles as the value of config.json's `model` field (see helper/src/
// config.rs): "" is "Auto" (guess from VIN, override nothing), the rest
// force that model's silhouette. Keep MODELS, config.rs's VALID_MODELS and
// the trylist guessModel() below in sync when adding models.
var MODELS = [
    { id: "",           name: qsTr("Auto (from VIN)"), image: "" },
    { id: "model3",     name: qsTr("Model 3"),     image: "../../img/model3.png" },
    { id: "models",     name: qsTr("Model S"),     image: "../../img/models.png" },
    { id: "modelx",     name: qsTr("Model X"),     image: "../../img/modelx.png" },
    { id: "modely",     name: qsTr("Model Y"),     image: "../../img/modely.png" },
    { id: "cybertruck", name: qsTr("Cybertruck"),  image: "../../img/cybertruck.png" },
]

function findModel(id) {
    for (var i = 0; i < MODELS.length; i++) {
        if (MODELS[i].id === id)
            return { entry: MODELS[i], index: i }
    }
    return { entry: null, index: -1 }
}

function modelImage(id) {
    var found = findModel(id)
    if (found.entry && found.entry.image.length > 0)
        return found.entry.image
    // Unknown/empty id (and the Auto entry, which has no image of its own)
    // fall back to the Model 3 silhouette.
    return "../../img/model3.png"
}

function modelIndex(id) {
    var found = findModel(id)
    return found.index
}

// Effective model id to render on the front page: an explicit config
// override wins, otherwise the VIN guess (which modelImage() maps to the
// default silhouette when it comes back empty).
function effectiveModel(model, vin) {
    if (model && model.length > 0)
        return model
    return guessModel(vin)
}

// The front-page car graphic. Pass the config's `model` field and the VIN;
// ""/"Auto" falls through to a VIN-based guess.
function carImageSource(model, vin) {
    return modelImage(effectiveModel(model, vin))
}

// Best-effort VIN -> model. This is a heuristic, not an authoritative
// decode: over BLE this app has no way to ask the vehicle its model (the
// state categories tesla-control exposes contain no car-type field and
// product-info needs a Fleet API token), so the closest stable signal is
// the VIN's WMI/prefix. The patterns below are the most commonly seen
// modern Tesla VIN prefixes; anything that doesn't match (older or unusual
// builds) returns "" so the Settings override/default still applies. If a
// real VIN mis-guesses here, the manual model picker in Settings is the
// source of truth, not this function.
function guessModel(vin) {
    vin = (vin || "").trim().toUpperCase()
    if (vin.length < 4)
        return ""
    var table = [
        ["LRW3", "model3"],    // Shanghai Model 3 (LRW3E...)
        ["LRWY", "modely"],    // Shanghai Model Y (LRWY...)
        ["5YJ3", "model3"],    // Fremont Model 3 (5YJ3E...)
        ["5Y3",  "model3"],    // alternative Model 3 WMI
        ["5YJY", "modely"],    // Fremont Model Y 2020-21 (5YJYGD...)
        ["5YJX", "modelx"],    // Fremont Model X (5YJXC...)
        ["5YFY", "modely"],    // Fremont Model Y, alternative prefix
        ["5YFS", "models"],    // Fremont Model S (5YFS...)
        ["5YJS", "models"],    // Fremont Model S (5YJSA/R...)
        ["7SAS", "models"],    // Fremont Model S, 2021+ (7SAS...)
        ["7SAX", "modelx"],    // Fremont Model X, 2021+
        ["7SAY", "modely"],    // Fremont/Austin Model Y, 2021+
        ["7G2C", "cybertruck"],// Austin Cybertruck (7G2C...; NHTSA vPIC)
        ["7G2Y", "modely"],    // Austin Model Y (7G2: Tesla's Texas WMI; this 4th char unverified)
        ["XP7",  "modely"],    // Berlin Model Y (XP7: Tesla Brandenburg's WMI)
        ["LRW",  "modely"],    // Shanghai Model 3/Y, unknown 4th char
    ]
    for (var i = 0; i < table.length; i++) {
        if (vin.indexOf(table[i][0]) === 0)
            return table[i][1]
    }
    return ""
}

function emptyStatus() {
    return {
        // null = unknown: toggles then choose their safe/forward action.
        locked: null,
        trunkRearOpen: false,
        windowsOpen: null,
        insideTemp: null,
        isClimateOn: false,
        driverTempSetting: null,
        batteryLevel: null,
        chargingState: "",
        chargePortOpen: false,
        chargeLimitSoc: null,
        chargeCurrent: null,
        // The age of what is shown: the oldest of the readings it holds.
        updatedAt: 0,
        // When each field shown was read: a reply without it keeps its value
        // and its age (Home Assistant with one entity unavailable).
        readAt: {},
        // When each category last answered with a reading.
        bodyUpdatedAt: 0,
        closuresUpdatedAt: 0,
        climateUpdatedAt: 0,
        chargeUpdatedAt: 0
    }
}

function clone(status) {
    var copy = {}
    for (var k in status)
        copy[k] = status[k]
    copy.readAt = {}
    for (var field in status.readAt || {})
        copy.readAt[field] = status.readAt[field]
    return copy
}

// Sets a field from a reading, now: an unknown (null) one has no age.
function read(status, field, value) {
    status[field] = value
    if (value === null)
        delete status.readAt[field]
    else
        status.readAt[field] = Date.now()
}

// The category answered. The dashboard's age is that of the oldest field it
// shows: a fresh lock reply, or a charge reply with only the charge port,
// must not make an old battery reading fresh.
function markUpdated(status, category) {
    status[category + "UpdatedAt"] = Date.now()
    var oldest = 0
    for (var field in status.readAt) {
        var stamp = status.readAt[field]
        if (stamp > 0 && (oldest === 0 || stamp < oldest))
            oldest = stamp
    }
    status.updatedAt = oldest
}

// When the car was last read, any category: what a refresh through Home
// Assistant or Tesla goes by (a value one reply leaves out keeps its old age
// in `updatedAt`, and must not make each return to the app read again).
function lastReadAt(status) {
    var newest = 0
    var categories = ["body", "closures", "climate", "charge"]
    for (var i = 0; i < categories.length; i++)
        newest = Math.max(newest, status[categories[i] + "UpdatedAt"] || 0)
    return newest
}

function closureIsOpen(state) {
    return state === "CLOSURESTATE_OPEN"
        || state === "CLOSURESTATE_AJAR"
        || state === "CLOSURESTATE_OPENING"
}

// Whether the car knows the closure's position: closed (or closing) or
// open (`closureIsOpen`). UNKNOWN and FAILED_UNLATCH say neither.
function closureKnown(state) {
    return state === "CLOSURESTATE_CLOSED" || state === "CLOSURESTATE_CLOSING"
        || closureIsOpen(state)
}

// A reply as text (a command's output) or already read (a part of the
// status reply, `mergeStatus`): read once either way.
function replyOf(reply) {
    return typeof reply === "string" ? JSON.parse(reply) : reply
}

// Parses `body-controller-state` (VCSEC VehicleStatus). This is the lock
// and door readout that works while infotainment is asleep, so the lock
// toggle can send unlock/lock correctly without a prior `state closures`
// query. protojson enum names are the generated VCSEC constants.
function mergeBodyControllerState(status, jsonText) {
    var s = clone(status)
    try {
        var obj = replyOf(jsonText) || {}
        var lock = obj.vehicleLockState || ""
        var hasReading = false
        if (lock === "VEHICLELOCKSTATE_LOCKED" || lock === "VEHICLELOCKSTATE_INTERNAL_LOCKED") {
            read(s, "locked", true)
            hasReading = true
        } else if (lock === "VEHICLELOCKSTATE_UNLOCKED" || lock === "VEHICLELOCKSTATE_SELECTIVE_UNLOCKED") {
            read(s, "locked", false)
            hasReading = true
        }
        // Only touch closure fields when the payload actually carries them:
        // a lock-only reply must preserve the previous door/trunk reading
        // instead of clearing it to closed. An empty object carries no door
        // keys either, so it must also preserve rather than clear.
        if (obj.closureStatuses !== undefined && obj.closureStatuses !== null) {
            var c = obj.closureStatuses
            var knownKeys = ["frontDriverDoor", "frontPassengerDoor", "rearDriverDoor",
                "rearPassengerDoor", "frontTrunk", "rearTrunk"]
            var hasKnown = false
            for (var i = 0; i < knownKeys.length; i++) {
                if (knownKeys[i] in c) { hasKnown = true; break }
            }
            if (hasKnown) {
                hasReading = true
                // Home Assistant or Tesla may know the doors but not the
                // trunk, nor the car its position: keep what it was.
                if (c.rearTrunk !== undefined && closureKnown(c.rearTrunk))
                    read(s, "trunkRearOpen", closureIsOpen(c.rearTrunk))
            }
        }
        if (!hasReading)
            return s
        markUpdated(s, "body")
    } catch (e) {
        console.log("VehicleState: body-controller-state parse failed:", e, jsonText)
    }
    return s
}

function mergeClosuresState(status, jsonText) {
    var s = clone(status)
    try {
        var root = replyOf(jsonText)
        if (!root || !root.closuresState)
            return s
        var obj = root.closuresState
        // The car sends what it knows, false included (optional fields):
        // a missing one is unknown (Home Assistant or Tesla had no reading).
        // The lock and the trunk come with the body read too: keep its.
        if (obj.locked !== undefined)
            read(s, "locked", !!obj.locked)
        if (obj.doorOpenTrunkRear !== undefined)
            read(s, "trunkRearOpen", !!obj.doorOpenTrunkRear)
        var windows = [obj.windowOpenDriverFront, obj.windowOpenPassengerFront,
                       obj.windowOpenDriverRear, obj.windowOpenPassengerRear]
        var known = windows.filter(function (w) { return w !== undefined })
        // One open is open; closed needs all four known closed. Unknown is
        // null: the windows button then offers Close.
        read(s, "windowsOpen", known.some(function (w) { return !!w }) ? true
                             : known.length === windows.length ? false : null)
        markUpdated(s, "closures")
    } catch (e) {
        console.log("VehicleState: closures parse failed:", e, jsonText)
    }
    return s
}

function mergeClimateState(status, jsonText) {
    var s = clone(status)
    try {
        var root = replyOf(jsonText)
        if (!root || !root.climateState)
            return s
        var obj = root.climateState
        // Optional fields, as in closures: a missing one is unknown, and the
        // reading it had is kept.
        if (typeof obj.insideTempCelsius === "number")
            read(s, "insideTemp", obj.insideTempCelsius)
        if (typeof obj.driverTempSetting === "number")
            read(s, "driverTempSetting", obj.driverTempSetting)
        if (obj.isClimateOn !== undefined)
            read(s, "isClimateOn", !!obj.isClimateOn)
        markUpdated(s, "climate")
    } catch (e) {
        console.log("VehicleState: climate parse failed:", e, jsonText)
    }
    return s
}

// ChargingState is a proto oneof-of-empty-messages (vehicle.proto's
// "oneof type { Void Charging = 5; ... }" pattern used for several
// enum-like fields in this schema), not a plain string enum - protojson
// serializes the active variant as an object keyed by the variant's exact
// field name, e.g. {"Charging": {}}, not the string "Charging" or
// "CHARGING". Confirmed empirically (not guessed) by constructing a
// ChargeState_ChargingState_Charging via the v0.4.1 generated Go code and
// running it through protojson.Format directly. This is why a plain
// `obj.chargingState` read used to be compared against a string in
// FirstPage.qml and could never match - not a casing bug, a type one.
function oneofVariantName(oneofObj) {
    if (!oneofObj)
        return ""
    var keys = Object.keys(oneofObj)
    return keys.length ? keys[0] : ""
}

function mergeChargeState(status, jsonText) {
    var s = clone(status)
    try {
        var root = replyOf(jsonText)
        if (!root || !root.chargeState)
            return s
        var obj = root.chargeState
        // Whole percents: Home Assistant's telemetry sends the raw reading
        // (64.123456789...).
        // Optional fields, as in closures: a missing one is unknown, and
        // the reading it had is kept.
        if (typeof obj.batteryLevel === "number")
            read(s, "batteryLevel", Math.round(obj.batteryLevel))
        if (obj.chargingState !== undefined)
            read(s, "chargingState", oneofVariantName(obj.chargingState))
        if (obj.chargePortDoorOpen !== undefined)
            read(s, "chargePortOpen", !!obj.chargePortDoorOpen)
        // chargeLimitSoc is the car's configured charge limit in % (the
        // value charging-set-limit writes); chargeCurrent is the charging
        // current setting in A (what charging-set-amps writes), preferring
        // the "requested" current that persists when unplugged and falling
        // back to the currently-flowing amps while charging.
        if (typeof obj.chargeLimitSoc === "number")
            read(s, "chargeLimitSoc", Math.round(obj.chargeLimitSoc))
        // Whole amps, as the slider sets them: telemetry's flowing current
        // is a reading (15.8).
        var current = typeof obj.chargeCurrentRequest === "number" ? obj.chargeCurrentRequest
            : obj.chargingAmps
        if (typeof current === "number")
            read(s, "chargeCurrent", Math.round(current))
        markUpdated(s, "charge")
    } catch (e) {
        console.log("VehicleState: charge parse failed:", e, jsonText)
    }
    return s
}

// The dashboard's status parts, as Rust's `status` reply names them
// (core.rs STATUS_PARTS): the body controller (VCSEC: lock and doors, even
// while the infotainment sleeps) and the three infotainment categories.
var STATUS_PARTS = [
    { part: "body", merge: mergeBodyControllerState },
    { part: "closures", merge: mergeClosuresState },
    { part: "climate", merge: mergeClimateState },
    { part: "charge", merge: mergeChargeState },
]

// Merges Rust's `status` reply (one JSON object by part; "errors" for the
// parts not read) into `status`: each part read as its own reply would be.
function mergeStatus(status, jsonText) {
    var s = status
    var reply
    try {
        reply = JSON.parse(jsonText) || {}
    } catch (e) {
        console.log("VehicleState: status parse failed:", e, jsonText)
        return s
    }
    for (var i = 0; i < STATUS_PARTS.length; i++) {
        var part = reply[STATUS_PARTS[i].part]
        if (part !== undefined && part !== null)
            s = STATUS_PARTS[i].merge(s, part)
    }
    return s
}

// Returns -1 if there's no reading yet, so callers can hide the "updated
// ago" label entirely rather than showing a bogus "NaN minutes ago".
// Future timestamps (clock skew) clamp to 0 ("just now") instead of a
// negative age.
function minutesAgo(timestampMs) {
    if (!timestampMs)
        return -1
    var age = Math.floor((Date.now() - timestampMs) / 60000)
    return age < 0 ? 0 : age
}
