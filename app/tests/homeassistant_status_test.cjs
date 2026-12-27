const assert = require("node:assert/strict");
const test = require("node:test");
const { loadLibrary } = require("./qml_helpers.cjs");

const state = loadLibrary("VehicleState.js");

// The replies helper/src/ha.rs builds from Home Assistant's states, as its
// test status_reads_come_from_home_assistants_states checks them: the
// dashboard reads them with the same functions as the car's own replies.
const replies = {
    body: JSON.stringify({ vehicleLockState: "VEHICLELOCKSTATE_LOCKED", closureStatuses: { rearTrunk: "CLOSURESTATE_OPEN" } }),
    closures: JSON.stringify({ closuresState: { locked: true, doorOpenTrunkRear: true, windowOpenDriverFront: false } }),
    climate: JSON.stringify({ climateState: { insideTempCelsius: 22, driverTempSetting: 21, isClimateOn: true } }),
    charge: JSON.stringify({ chargeState: { batteryLevel: 78, chargingState: { Charging: {} }, chargePortDoorOpen: true, chargeLimitSoc: 80 } }),
};

test("Home Assistant's status replies fill the dashboard like the car's", () => {
    let status = state.emptyStatus();
    for (const leg of state.STATUS_LEGS)
        status = leg.merge(status, replies[leg.stage]);
    assert.equal(status.locked, true);
    assert.equal(status.trunkRearOpen, true);
    assert.equal(status.windowsOpen, false);
    assert.equal(status.insideTemp, 22);
    assert.equal(status.driverTempSetting, 21);
    assert.equal(status.isClimateOn, true);
    assert.equal(status.batteryLevel, 78);
    assert.equal(status.chargingState, "Charging");
    assert.equal(status.chargePortOpen, true);
    assert.equal(status.chargeLimitSoc, 80);
    // Unavailable in Home Assistant: left unknown, not zero.
    assert.equal(status.chargeCurrent, null);
    assert.ok(status.updatedAt > 0);
});

test("a body reply without trunks keeps the trunk reading", () => {
    let status = state.emptyStatus();
    status.trunkRearOpen = true;
    status = state.mergeBodyControllerState(status, JSON.stringify({ vehicleLockState: "VEHICLELOCKSTATE_UNLOCKED" }));
    assert.equal(status.locked, false);
    assert.equal(status.trunkRearOpen, true);
});
