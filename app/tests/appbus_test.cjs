const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const { loadLibrary } = require("./qml_helpers.cjs");

test("the app's bus name is said once, as the .desktop file has it", () => {
    const bus = loadLibrary("AppBus.js");
    const desktop = fs.readFileSync(path.join(__dirname, "../harbour-electric-eel.desktop"), "utf8");
    assert.equal(desktop.match(/^X-Maemo-Service=(.+)$/m)[1].trim(), bus.SERVICE);
    for (const file of ["harbour-electric-eel.qml", "PhoneKeyEvents.qml", "StatusNotification.qml",
                        "UpdateNotification.qml"]) {
        const source = fs.readFileSync(path.join(__dirname, "../qml", file), "utf8");
        assert.ok(!source.includes(bus.SERVICE), `${file} spells the name out`);
        assert.ok(source.includes("AppBus.SERVICE"), `${file} does not use AppBus.SERVICE`);
    }
});
