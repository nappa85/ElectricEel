const assert = require("node:assert/strict");
const crypto = require("node:crypto");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const { loadLibrary } = require("./qml_helpers.cjs");

const result = loadLibrary("CommandResult.js");
const catalog = loadLibrary("CommandCatalog.js");
const rust = fs.readFileSync(path.join(__dirname, "../../helper/src/protocol_commands.rs"), "utf8");

// A real P-256 key: its point as TeslaClient.publicKeyHex has it, and as
// list-keys reports it (protojson bytes: base64).
function key() {
    const { publicKey } = crypto.generateKeyPairSync("ec", { namedCurve: "P-256" });
    const pem = publicKey.export({ type: "spki", format: "pem" });
    const der = publicKey.export({ type: "spki", format: "der" });
    const point = der.subarray(der.length - 65);
    return { pem, point, base64: point.toString("base64"), hex: point.toString("hex") };
}

test("the key list reads roles, types and this phone's key", () => {
    const own = key();
    const other = key();
    const stdout = JSON.stringify([
        { publicKey: { PublicKeyRaw: own.base64 }, metadataForKey: { keyFormFactor: "KEY_FORM_FACTOR_ANDROID_DEVICE" },
          keyRole: "ROLE_OWNER", slot: 1 },
        // Slot 0 is omitted by protojson, as are unset fields.
        { publicKey: { PublicKeyRaw: other.base64 }, metadataForKey: { keyFormFactor: "KEY_FORM_FACTOR_CLOUD_KEY" },
          keyRole: "ROLE_DRIVER" },
        { publicKey: { PublicKeyRaw: other.base64.replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "") } },
    ]);
    const keys = Array.from(result.keys(stdout, own.hex));
    assert.equal(keys.length, 3);
    assert.equal(keys[0].role, "Owner");
    assert.equal(keys[0].type, "Android phone");
    assert.equal(keys[0].own, true);
    assert.equal(keys[0].pointHex, own.hex);
    assert.equal(keys[1].own, false);
    assert.equal(keys[1].slot, 0);
    assert.equal(keys[1].role, "Driver");
    assert.equal(keys[1].type, "App or service (cloud key)");
    // URL-safe, unpadded base64 reads the same.
    assert.equal(keys[2].pointHex, other.hex);
    assert.equal(keys[2].role, "No role");
    assert.equal(keys[2].type, "Unknown type");
    assert.equal(keys[1].fingerprint, other.hex.substr(2, 8) + "…" + other.hex.substr(126, 4));
    // Without the phone's own key, none is marked.
    assert.ok(Array.from(result.keys(stdout, "")).every((k) => !k.own));
    // Its hex is what remove-key takes inline (protocol_commands.rs public_key).
    assert.match(keys[1].pointHex, /^04[0-9a-f]{128}$/);
});

test("a state reply reads as label/value rows", () => {
    const stdout = JSON.stringify({ chargeState: {
        batteryLevel: 78, chargingState: { Charging: {} }, chargePortDoorOpen: false,
        chargerVoltage: 229.6789, chargeSchedules: [],
        preconditioningTimes: { allWeek: { weekdays: {} } },
    } });
    const reply = result.format("state", stdout);
    const rows = Object.fromEntries(Array.from(reply.rows, (r) => [r.label, r.value]));
    assert.equal(rows["Battery level"], "78");
    assert.equal(rows["Charging state"], "Charging");
    assert.equal(rows["Charge port door open"], "No");
    assert.equal(rows["Charger voltage"], "229.68");
    assert.equal(rows["Charge schedules"], "None");
    assert.equal(rows["Preconditioning times › All week"], "Weekdays");
    assert.equal(result.format("ping", "").summary, "Done");
    assert.equal(result.format("precondition-schedule-add", "1234").summary, "1234");
    assert.equal(result.format("x", "not json").summary, "not json");
    assert.equal(result.format("state", "{}").rows.length, 0);
});

test("schedules read from the car and go back as the add command's arguments", () => {
    const charge = JSON.stringify({ chargeScheduleState: { chargeSchedules: [
        { id: "1735000000123456789", name: "Home", daysOfWeek: 62, startEnabled: true, startTime: 1320,
          endEnabled: true, endTime: 360, enabled: true, latitude: 45.464211, longitude: 9.191383 },
        { id: "7", daysOfWeek: 127, endEnabled: true, endTime: 420, oneTime: true },
    ] } });
    const list = Array.from(result.schedules(charge, "charge"));
    assert.equal(list[0].id, "1735000000123456789", "64-bit IDs stay exact");
    assert.equal(result.scheduleTimes(list[0], "charge"), "22:00 – 06:00");
    assert.equal(result.scheduleTimes(list[1], "charge"), "Until 07:00");
    assert.equal(result.scheduleTimes({ start: -1, end: -1 }, "charge"), "–");
    assert.equal(list[1].start, -1);
    assert.equal(list[1].enabled, false);
    assert.deepEqual(Array.from(result.scheduleArgs(list[0], "charge")),
        ["mon,tue,wed,thu,fri", "22:00-06:00", "45.464211", "9.191383", "", "1735000000123456789", "true", "Home"]);
    assert.deepEqual(Array.from(result.scheduleArgs(list[1], "charge")),
        ["all", "-07:00", "0", "0", "once", "7", "false", ""]);
    const precondition = JSON.stringify({ preconditioningScheduleState: { preconditionSchedules: [
        { id: "3", daysOfWeek: 65, preconditionTime: 450, enabled: true, latitude: -33.5, longitude: 151.25 },
    ] } });
    const ready = Array.from(result.schedules(precondition, "precondition"))[0];
    assert.equal(result.scheduleTimes(ready, "precondition"), "Ready at 07:30");
    assert.deepEqual(Array.from(result.scheduleArgs(ready, "precondition")),
        ["sun,sat", "07:30", "-33.5", "151.25", "", "3", "true", ""]);
    // A new schedule sends no ID: the backend makes one.
    assert.equal(result.scheduleArgs({ id: "", days: 1, start: 60, end: -1, latitude: 1, longitude: 2 }, "charge")[5], "");
    assert.equal(Array.from(result.schedules("{}", "charge")).length, 0);
});

test("the schedule arguments are what the Rust parser reads", () => {
    // Each day name the dialog sends is one of protocol_commands.rs Days.
    const days = rust.match(/enum Days \{([\s\S]*?)\n    \}/);
    assert.ok(days, "Days extraction failed");
    for (const name of result.DAY_ARGS)
        assert.match(days[1], new RegExp(`serialize = "${name}"`), `${name} is not a Days name`);
    assert.match(days[1], /serialize = "all"/);
    // Days are a Sunday-first bitmask on both sides.
    assert.match(days[1], /Sunday = 1,/);
    assert.match(days[1], /Saturday = 64,/);
    // Positions: argumentdialog_test.cjs, against the Rust parser.
});

test("days, times and the car's location read as shown", () => {
    const short = (d) => ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"][d];
    assert.equal(result.days(127, short), "Every day");
    assert.equal(result.days(62, short), "Weekdays");
    assert.equal(result.days(65, short), "Sat, Sun", "Monday first, Sunday last");
    assert.equal(result.days(0, short), "No days");
    assert.equal(result.clock(0), "00:00");
    assert.equal(result.clock(1439), "23:59");
    assert.deepEqual({ ...result.location(JSON.stringify({ locationState: { latitude: 45.5, longitude: 9.25, heading: 90 } })) },
        { latitude: 45.5, longitude: 9.25 });
    assert.equal(result.location(JSON.stringify({ locationState: { heading: 90 } })), null);
});

test("every field and choice in the catalog has a readable label", () => {
    for (const category of catalog.CATEGORIES) {
        for (const command of category.commands) {
            for (const arg of command.args) {
                if (arg.type === "hidden") {
                    assert.ok(arg.source, `${command.id} ${arg.name}: a hidden value needs a source`);
                    continue;
                }
                assert.ok(arg.label, `${command.id} ${arg.name} has no label`);
                if (arg.type === "enum")
                    assert.equal(arg.labels && arg.labels.length, arg.values.length,
                        `${command.id} ${arg.name}: one label per value`);
            }
            // A one-tap row sends fixed values and opens no dialog.
            if (command.fixedArgs.length > 0)
                assert.equal(command.args.length, 0, `${command.id} has both fixed arguments and a dialog`);
        }
    }
});

test("the on/off rows send what the Rust parser accepts", () => {
    const switches = rust.match(/enum Switch \{([\s\S]*?)\n    \}/);
    assert.ok(switches, "Switch extraction failed");
    for (const category of catalog.CATEGORIES)
        for (const command of category.commands)
            for (const value of command.fixedArgs)
                assert.match(switches[1], new RegExp(`serialize = "${value}"|\\b${value[0].toUpperCase()}${value.slice(1)}\\b`, "i"),
                    `${command.id} sends ${value}`);
});

test("the car's location keeps its precision; other readings two decimals", () => {
    const rows = Array.from(result.format("state",
        JSON.stringify({ locationState: { latitude: 45.464211, longitude: 9.191383, heading: 90.256 } })).rows);
    const value = (label) => rows.find((row) => row.label === label).value;
    assert.equal(value("Latitude"), "45.464211");
    assert.equal(value("Longitude"), "9.191383");
    assert.equal(value("Heading"), "90.26");
});

test("a command copied to change keeps its patterns and leaves the catalog alone", () => {
    const catalog = loadLibrary("CommandCatalog.js");
    const original = { id: "x", label: "X", args: [{ name: "NAME", pattern: /^a+$/ }] };
    const copy = catalog.copyCommand(original);
    copy.args[0].def = "aa";
    copy.args.unshift({ name: "EXTRA" });
    assert.ok(copy.args[1].pattern.test("aaa"), "the pattern is no RegExp any more");
    assert.equal(original.args.length, 1);
    assert.equal(original.args[0].def, undefined);
});
