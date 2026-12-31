// VehicleState.js: how the car's replies merge into the dashboard's state.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const vm = require("node:vm");

const { qmlRoot, read, vehicleStateSource, library, loadVehicleState } = require("./qml_sources.cjs");

test("VehicleState.guessModel ignores surrounding whitespace", () => {
    // Bug: guessModel() uppercases but never trims, so a pasted " 5YJ3... "
    // (Settings VIN field, clipboard paste) misses every prefix and returns
    // "" instead of "model3". The car image falls back to default and the
    // model picker preselect is lost. Desired: trim before matching.
    const ctx = loadVehicleState();
    assert.equal(ctx.guessModel("5YJ3E1EA0PF000000"), "model3");
    assert.equal(
        ctx.guessModel("  5YJ3E1EA0PF000000  "),
        "model3",
        'pasted VIN with surrounding spaces mis-guesses to "" instead of "model3"',
    );
});

test("a Cybertruck's VIN is guessed a Cybertruck", () => {
    // Its WMI is 7G2 with C in position 4 (NHTSA's 2024 VIN decoder for
    // Tesla; its vPIC decodes 7G2C... as Cybertruck, 7G2Z... as nothing).
    const ctx = loadVehicleState();
    assert.equal(ctx.guessModel("7G2CEHED3RA000000"), "cybertruck");
});

test("VehicleState.modelIndex does not silently normalise unknown models to Auto", () => {
    // Bug: modelIndex(unknown) returns 0 (Auto). Settings assigns that to
    // currentIndex, so the next Save persists "" and destroys the saved
    // value (same clamp-then-persist shape as the timeout sliders once had).
    // Desired: unknown ids are distinguishable from Auto (e.g. -1) so the
    // caller can preserve/warn instead of overwriting.
    const state = vm.createContext({ qsTr: (s) => s });
    vm.runInContext(
        fs.readFileSync(path.join(qmlRoot, "js/VehicleState.js"), "utf8").replace(/^\.pragma library\s*$/m, ""),
        state,
    );
    assert.notEqual(state.modelIndex("future-model"), 0, 'modelIndex("future-model") === 0 (Auto); saving would erase the stored value');
});

test("empty body-controller-state payload must not refresh freshness", () => {
    // mergeClosuresState/mergeClimateState/mergeChargeState early-return
    // without bumping updatedAt when their wrapper is missing. Only
    // mergeBodyControllerState unconditionally markUpdated()s, so "{}" or an
    // unknown lock enum still makes the dashboard read "Updated just now"
    // with zero new data.
    const ctx = loadVehicleState();
    const base = ctx.emptyStatus();
    const out = ctx.mergeBodyControllerState(base, "{}");
    assert.equal(
        out.bodyUpdatedAt,
        0,
        "empty {} bumped bodyUpdatedAt; dashboard freshness must advance only on real telemetry",
    );
    assert.equal(
        out.updatedAt,
        0,
        "empty {} bumped aggregate updatedAt",
    );
    for (const payload of ['{"vehicleLockState":"UNKNOWN"}', '{"closureStatuses":{}}']) {
        const unchanged = ctx.mergeBodyControllerState(base, payload);
        assert.equal(unchanged.bodyUpdatedAt, 0, `${payload} contains no usable reading`);
        assert.equal(unchanged.locked, null);
    }
});

test("mergeClosuresState preserves known lock state when wrapper is missing", () => {
    const ctx = loadVehicleState();
    vm.runInContext("var base = emptyStatus(); base.locked = true; base.doorsOpen = true;", ctx);
    const out = vm.runInContext(
        'mergeClosuresState(base, JSON.stringify({error: "ble timeout"}))',
        ctx,
    );
    assert.equal(
        out.locked,
        true,
        "an error payload without closuresState must not flip a known locked=true to false",
    );
});

test("mergeClimateState preserves known climate state when wrapper is missing", () => {
    const ctx = loadVehicleState();
    vm.runInContext("var base = emptyStatus(); base.isClimateOn = true; base.insideTemp = 21.5;", ctx);
    const out = vm.runInContext('mergeClimateState(base, "{}")', ctx);
    assert.equal(
        out.isClimateOn,
        true,
        "an empty payload without climateState must not flip a known isClimateOn=true to false",
    );
});

test("mergeChargeState preserves known charge state when wrapper is missing", () => {
    const ctx = loadVehicleState();
    vm.runInContext(
        'var base = emptyStatus(); base.batteryLevel = 80; base.chargingState = "Charging";',
        ctx,
    );
    const out = vm.runInContext('mergeChargeState(base, "{}")', ctx);
    assert.equal(
        out.batteryLevel,
        80,
        "an empty payload without chargeState must not clear a known batteryLevel",
    );
    assert.equal(
        out.chargingState,
        "Charging",
        "an empty payload without chargeState must not clear a known chargingState",
    );
});

test("fresh body telemetry cannot refresh older climate and battery timestamps", () => {
    let now = 1000;
    const ctx = vm.createContext({ qsTr: (s) => s, console, Date: { now: () => now } });
    vm.runInContext(vehicleStateSource.replace(/^\.pragma library\s*$/m, ""), ctx);
    let status = ctx.mergeChargeState(ctx.emptyStatus(), '{"chargeState":{"batteryLevel":80}}');
    now = 2000;
    status = ctx.mergeClimateState(status, '{"climateState":{"insideTempCelsius":21}}');
    now = 3000;
    status = ctx.mergeBodyControllerState(status, '{"vehicleLockState":"VEHICLELOCKSTATE_LOCKED"}');
    assert.equal(status.bodyUpdatedAt, 3000);
    assert.equal(status.climateUpdatedAt, 2000);
    assert.equal(status.chargeUpdatedAt, 1000);
    assert.equal(status.updatedAt, 1000);
    status = ctx.mergeChargeState(status, '{}');
    assert.equal(status.chargeUpdatedAt, 1000, "missing category must preserve its real age");
    now = 4000;
    status = ctx.mergeChargeState(status, '{"chargeState":{"batteryLevel":81}}');
    assert.equal(status.updatedAt, 2000, "overall age advances only as the oldest category is refreshed");
});

test("a partial reply keeps the age of the values it did not carry", () => {
    let now = 1000;
    const ctx = vm.createContext({ qsTr: (s) => s, console, Date: { now: () => now } });
    vm.runInContext(vehicleStateSource.replace(/^\.pragma library\s*$/m, ""), ctx);
    let status = ctx.mergeChargeState(ctx.emptyStatus(), '{"chargeState":{"batteryLevel":80}}');
    // Five hours on, Home Assistant answers the charge port only (the
    // battery entity unavailable): the 80% is still five hours old.
    now = 1000 + 5 * 3600 * 1000;
    status = ctx.mergeChargeState(status, '{"chargeState":{"chargePortDoorOpen":true}}');
    assert.equal(status.batteryLevel, 80);
    assert.equal(status.chargePortOpen, true);
    assert.equal(status.updatedAt, 1000, "an old battery level passed for fresh");
    // A clone keeps the ages apart from the original.
    const copy = ctx.clone(status);
    now += 1000;
    ctx.mergeChargeState(copy, '{"chargeState":{"batteryLevel":79}}');
    assert.equal(status.readAt.batteryLevel, 1000);
    // Windows read unknown have no age to hold the dashboard's back.
    status = ctx.mergeClosuresState(status, '{"closuresState":{"locked":true}}');
    assert.equal(status.windowsOpen, null);
    assert.equal("windowsOpen" in status.readAt, false);
});

test("mergeClosuresState keeps windows it has no reading of unknown", () => {
    const ctx = loadVehicleState();
    vm.runInContext("var base = emptyStatus(); base.locked = true; base.windowsOpen = false;", ctx);
    // Home Assistant without a window reading: the lock only.
    const out = vm.runInContext(
        'mergeClosuresState(base, JSON.stringify({closuresState: {doorOpenTrunkRear: false}}))',
        ctx,
    );
    assert.equal(out.windowsOpen, null, "no window reading must not read as closed");
    assert.equal(out.locked, true, "no lock reading must not read as unlocked");
    assert.equal(out.trunkRearOpen, false);
    const closed = vm.runInContext(
        'mergeClosuresState(base, JSON.stringify({closuresState: {windowOpenDriverFront: false,' +
        ' windowOpenPassengerFront: false, windowOpenDriverRear: false, windowOpenPassengerRear: false}}))',
        ctx,
    );
    assert.equal(closed.windowsOpen, false);
    const open = vm.runInContext(
        'mergeClosuresState(base, JSON.stringify({closuresState: {windowOpenDriverRear: true}}))',
        ctx,
    );
    assert.equal(open.windowsOpen, true);
    const partly = vm.runInContext(
        'mergeClosuresState(base, JSON.stringify({closuresState: {windowOpenDriverFront: false}}))',
        ctx,
    );
    assert.equal(partly.windowsOpen, null, "three unknown windows must not read as closed");
});

test("climate, charge and the trunk keep what they had when a reading is missing", () => {
    const ctx = loadVehicleState();
    vm.runInContext("var base = emptyStatus(); base.isClimateOn = true; base.insideTemp = 21;" +
                    " base.chargePortOpen = true; base.chargingState = 'Charging'; base.trunkRearOpen = true;", ctx);
    const climate = vm.runInContext(
        'mergeClimateState(base, JSON.stringify({climateState: {driverTempSetting: 20}}))', ctx);
    assert.equal(climate.isClimateOn, true, "no climate reading must not read as off");
    assert.equal(climate.insideTemp, 21);
    assert.equal(climate.driverTempSetting, 20);
    const charge = vm.runInContext(
        'mergeChargeState(base, JSON.stringify({chargeState: {batteryLevel: 64.4, chargingAmps: 15.8}}))', ctx);
    assert.equal(charge.chargePortOpen, true, "no port reading must not read as closed");
    assert.equal(charge.chargingState, "Charging");
    assert.equal(charge.batteryLevel, 64);
    assert.equal(charge.chargeCurrent, 16, "amps are whole, as the slider sets them");
    const body = vm.runInContext(
        'mergeBodyControllerState(base, JSON.stringify({closureStatuses: {frontDriverDoor: "CLOSURESTATE_CLOSED"}}))', ctx);
    assert.equal(body.trunkRearOpen, true, "no trunk reading must not read as closed");
    // Nor a reading the car does not know.
    for (const state of ["CLOSURESTATE_UNKNOWN", "CLOSURESTATE_FAILED_UNLATCH"]) {
        const unknown = vm.runInContext(
            `mergeBodyControllerState(base, JSON.stringify({closureStatuses: {rearTrunk: "${state}"}}))`, ctx);
        assert.equal(unknown.trunkRearOpen, true, `${state} read as closed`);
    }
    const closed = vm.runInContext(
        'mergeBodyControllerState(base, JSON.stringify({closureStatuses: {rearTrunk: "CLOSURESTATE_CLOSED"}}))', ctx);
    assert.equal(closed.trunkRearOpen, false);
    // Over Bluetooth the car sends false explicitly.
    const off = vm.runInContext(
        'mergeClimateState(base, JSON.stringify({climateState: {isClimateOn: false}}))', ctx);
    assert.equal(off.isClimateOn, false);
});
