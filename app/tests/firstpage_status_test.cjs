const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const vm = require("node:vm");
const { loadFunctions, runHandler, runRootHandler, loadLibrary } = require("./qml_helpers.cjs");

const root = path.join(__dirname, "../qml");
const source = fs.readFileSync(path.join(root, "pages/FirstPage.qml"), "utf8");

function dashboard() {
    const requests = [];
    const later = [];
    const context = vm.createContext({ qsTr: (text) => text, console, stdErr: "", exitCode: 0,
                                       configRefresh: { restart: () => later.push(() => context.refreshForConfigNow()) } });
    context.runLater = () => later.splice(0).forEach((f) => f());
    vm.runInContext(fs.readFileSync(path.join(root, "js/VehicleState.js"), "utf8")
        .replace(/^\.pragma library\s*$/m, ""), context);
    context.VState = context;
    context.page = {
        vin: "VIN A", hasKey: true, vehicleStatus: context.emptyStatus(),
        statusBeforeToggle: null, statusStage: "", statusRequestId: "", statusError: "",
        statusSeq: 0, statusInstance: "test", appActive: true,
        // Known: no name read after a reading, unless a test asks.
        vehicleName: "Teresa", throughRemote: false,
    };
    context.teslaClient = {
        helperAvailable: true,
        runCommand: (id, command, args) => requests.push({ id, command, args }),
        readStatus: (id) => requests.push({ id, command: "status", args: [] }),
    };
    loadFunctions(source, ["runStatus", "refreshStatus", "refreshWhenActive", "readAfterInterruption",
                           "refreshForConfig", "refreshForConfigNow",
                           "maybeRemoteRefresh", "remoteRefreshAfterRead"], context);
    return { context, requests };
}

test("a configuration read at startup is read once", () => {
    // Its VIN, its key and its way out of range (Tesla) are notified one
    // by one, and each asked for a reading: through Tesla, two billed
    // reads at every start.
    const { context, requests } = dashboard();
    Object.assign(context.page, { throughRemote: true, throughFleet: true });
    for (const handler of ["onVinChanged", "onHasKeyChanged", "onThroughRemoteChanged"])
        runRootHandler(source, handler, context);
    context.runLater();
    assert.equal(requests.length, 1, requests.map((r) => r.command).join(", "));
    // A way out of range set alone reads only a reading that is old.
    context.page.statusStage = "";
    requests.length = 0;
    context.page.vehicleStatus.bodyUpdatedAt = Date.now();
    runRootHandler(source, "onThroughRemoteChanged", context);
    context.runLater();
    assert.equal(requests.length, 0);
});

test("the status is one request, its parts merged, a duplicate reply ignored", () => {
    const { context, requests } = dashboard();
    context.refreshStatus();
    assert.equal(requests.length, 1);
    assert.equal(requests[0].command, "status");
    assert.equal(context.page.statusStage, "status");
    context.requestId = context.page.statusRequestId;
    context.ok = true;
    context.stdErr = "";
    context.stdOut = JSON.stringify({
        body: { vehicleLockState: "VEHICLELOCKSTATE_LOCKED" },
        closures: { closuresState: { locked: true } },
        climate: { climateState: { insideTempCelsius: 21 } },
        charge: { chargeState: { batteryLevel: 80 } },
    });
    runHandler(source, "onCommandFinished", context);
    assert.equal(context.page.statusStage, "");
    assert.equal(context.page.vehicleStatus.locked, true);
    assert.equal(context.page.vehicleStatus.batteryLevel, 80);
    assert.equal(context.page.vehicleStatus.insideTemp, 21);
    assert.equal(context.page.statusError, "");
    // The same reply again changes nothing and asks for nothing.
    runHandler(source, "onCommandFinished", context);
    assert.equal(requests.length, 1);
});

test("a part not read is said, the parts read shown", () => {
    // Over Bluetooth with the infotainment asleep: the body controller
    // answers, the three categories do not.
    const { context } = dashboard();
    context.refreshStatus();
    context.requestId = context.page.statusRequestId;
    context.ok = true;
    context.stdErr = "infotainment asleep";
    context.stdOut = JSON.stringify({
        body: { vehicleLockState: "VEHICLELOCKSTATE_UNLOCKED" },
        errors: { closures: "infotainment asleep", climate: "infotainment asleep", charge: "infotainment asleep" },
    });
    runHandler(source, "onCommandFinished", context);
    assert.equal(context.page.vehicleStatus.locked, false);
    assert.equal(context.page.statusError, "infotainment asleep");
});

test("late success and failure for a previous VIN cannot modify a new refresh", () => {
    const { context, requests } = dashboard();
    context.refreshStatus();
    const oldId = context.page.statusRequestId;
    // The page's vin binds to TeslaClient.vin; a new value runs onVinChanged.
    context.page.vin = "VIN B";
    runRootHandler(source, "onVinChanged", context);
    context.runLater();
    const newId = context.page.statusRequestId;
    assert.notEqual(newId, oldId);
    context.requestId = oldId;
    context.ok = true;
    context.stdOut = '{"vehicleLockState":"VEHICLELOCKSTATE_UNLOCKED"}';
    runHandler(source, "onCommandFinished", context);
    context.message = "old vehicle transport error";
    runHandler(source, "onCommandError", context);
    assert.equal(context.page.statusRequestId, newId);
    assert.equal(context.page.statusStage, "status");
    assert.equal(context.page.vehicleStatus.locked, null);
    assert.equal(context.page.statusError, "");
    assert.equal(requests.length, 2);
});

test("while the phone key waits for the car a refresh asks for nothing and clears old failures", () => {
    const { context, requests } = dashboard();
    context.page.waitingForCar = true;
    context.page.statusError = "vehicle not nearby";
    context.refreshStatus();
    assert.equal(requests.length, 0);
    assert.equal(context.page.statusStage, "");
    assert.equal(context.page.statusError, "");
});

test("the phone key's pushed body reading updates the dashboard, except mid-toggle or for another car", () => {
    const { context } = dashboard();
    context.vin = "VIN A";
    context.command = "body-controller-state";
    context.stdOut = '{"vehicleLockState":"VEHICLELOCKSTATE_LOCKED"}';
    runHandler(source, "onVehicleStatusReceived", context);
    assert.equal(context.page.vehicleStatus.locked, true);
    assert.ok(context.page.vehicleStatus.bodyUpdatedAt > 0);

    context.stdOut = '{"vehicleLockState":"VEHICLELOCKSTATE_UNLOCKED"}';
    context.page.statusStage = "toggle";
    runHandler(source, "onVehicleStatusReceived", context);
    assert.equal(context.page.vehicleStatus.locked, true, "a lock/unlock in flight keeps its intended state");

    context.page.statusStage = "";
    context.vin = "VIN B";
    runHandler(source, "onVehicleStatusReceived", context);
    assert.equal(context.page.vehicleStatus.locked, true, "another car's reading");

    context.vin = "VIN A";
    runHandler(source, "onVehicleStatusReceived", context);
    assert.equal(context.page.vehicleStatus.locked, false);
});

test("a connection refreshes the status once, in the foreground", () => {
    const { context, requests } = dashboard();
    loadFunctions(source, ["maybeConnectRefresh"], context);
    Object.assign(context.page, { connectRefreshDue: true, appActive: false, phoneKeyConnected: true });
    context.maybeConnectRefresh();
    assert.equal(requests.length, 0, "the app is in the background");

    context.page.appActive = true;
    context.maybeConnectRefresh();
    assert.equal(requests.length, 1);
    assert.equal(context.page.statusStage, "status");
    assert.equal(context.page.connectRefreshDue, false);

    context.maybeConnectRefresh();
    assert.equal(requests.length, 1, "once per connection");
});

test("the asleep advice goes only with a Bluetooth error that does not name the sleep", () => {
    const source = fs.readFileSync(path.join(__dirname, "../qml/pages/FirstPage.qml"), "utf8");
    const said = (via, error) => {
        const page = { statusRequestVia: via, statusError: error };
        const context = vm.createContext({ page, qsTr: (s) => s });
        vm.runInContext(`String.prototype.arg = function (v) { return this.replace("%1", v); };`, context);
        loadFunctions(source, ["statusErrorText"], context);
        return context.statusErrorText();
    };
    const unreachable = "Home Assistant cannot be reached: no answer in time";
    assert.equal(said("home_assistant", unreachable), unreachable);
    assert.equal(said("fleet_api", "The car is asleep: Wake Vehicle to read its status"),
                 "The car is asleep: Wake Vehicle to read its status");
    assert.match(said("", "timeout"), /may be asleep/);
    assert.equal(said("", "the car is asleep"), "the car is asleep");
});

test("a fresh partial reading through Tesla does not read the car again on each return", () => {
    // One value Tesla left out keeps its old age (updatedAt); the refresh
    // goes by when the car was last read, not by that value.
    const { context } = dashboard();
    let refreshes = 0;
    context.page.refreshStatus = () => { refreshes++; };
    context.page.throughRemote = true;
    context.page.throughFleet = true;
    loadFunctions(source, ["maybeRemoteRefresh"], context);
    const now = Date.now();
    const status = context.emptyStatus();
    status.updatedAt = now - 3600000;
    status.chargeUpdatedAt = now - 1000;
    context.page.vehicleStatus = status;
    context.maybeRemoteRefresh();
    assert.equal(refreshes, 0, "a billed read for an hour-old value left out");
    status.chargeUpdatedAt = now - 600000;
    context.maybeRemoteRefresh();
    assert.equal(refreshes, 1);
});

test("a VIN change refreshes once the rest of the configuration is in", () => {
    // TeslaClient notifies the VIN first: the way out of range (Home
    // Assistant's entities, the car before's) is not yet the new one's.
    const { context, requests } = dashboard();
    context.page.vin = "VIN B";
    runRootHandler(source, "onVinChanged", context);
    assert.equal(requests.length, 0, "the status was read with the car before's settings");
    context.runLater();
    assert.equal(requests.length, 1);
});

test("an action takes the place of the dashboard's status reading", () => {
    // The buttons are not disabled by a reading: at the car, Lock goes at
    // once, and the reading's late answer changes nothing.
    const { context, requests } = dashboard();
    context.page.vehicleStatus = { ...context.emptyStatus(), locked: false };
    loadFunctions(source, ["startAction", "setOptimistic", "toggle", "toggleLock"], context);
    context.refreshStatus();
    const reading = context.page.statusRequestId;
    assert.equal(context.page.statusStage, "status");
    context.toggleLock();
    assert.equal(requests[requests.length - 1].command, "lock");
    assert.equal(context.page.statusStage, "toggle");
    context.requestId = reading;
    context.ok = false;
    context.exitCode = 75;
    context.stdErr = "not read: a command was asked for meanwhile";
    runHandler(source, "onCommandFinished", context);
    assert.equal(context.page.statusStage, "toggle", "the cut reading ended the lock's wait");
    // While an action runs (any page's), none starts.
    context.teslaClient.actionRunning = true;
    context.page.statusStage = "";
    assert.equal(context.startAction(), false);
});

test("a reading cut short for another page's action reads again after it", () => {
    const { context } = dashboard();
    let refreshes = 0;
    context.page.refreshWhenActive = () => refreshes++;
    context.refreshStatus();
    context.requestId = context.page.statusRequestId;
    context.ok = false;
    context.exitCode = 75;
    context.stdErr = "not read: a command was asked for meanwhile";
    runHandler(source, "onCommandFinished", context);
    assert.equal(context.page.statusStage, "");
    assert.equal(context.page.statusError, "", "a cut reading is no error");
    context.teslaClient.actionRunning = false;
    runHandler(source, "onActionRunningChanged", context);
    assert.equal(refreshes, 0, "read before Rust's own refresh after the action");
    assert.ok(context.interruptedRead.running);
    // Rust's refresh did not come (an action not asking for one).
    runHandler(source, "onTriggered", context);
    assert.equal(refreshes, 1);
});

test("a reading interrupted by an action is read once after it, by Rust's refresh", () => {
    // Read twice (at the action's end and at Rust's refresh 2.5 s later),
    // through Tesla both would be billed.
    const { context, requests } = dashboard();
    context.refreshStatus();
    context.requestId = context.page.statusRequestId;
    context.ok = false;
    context.exitCode = 75;
    context.stdErr = "not read: a command was asked for meanwhile";
    context.teslaClient.actionRunning = true;
    runHandler(source, "onCommandFinished", context);
    context.teslaClient.actionRunning = false;
    runHandler(source, "onActionRunningChanged", context);
    // Rust's refresh after the action.
    context.refreshStatus();
    assert.equal(requests.filter((r) => r.command === "status").length, 2);
    assert.equal(context.interruptedRead.running, false);
    runHandler(source, "onTriggered", context);
    assert.equal(requests.filter((r) => r.command === "status").length, 2, "read twice");
});

test("a reading refused for another reading reads again once it ended", () => {
    // Not an action: `actionRunning` never changes, the dashboard would
    // stay as it was.
    const { context, requests } = dashboard();
    context.teslaClient.actionRunning = false;
    context.refreshStatus();
    context.requestId = context.page.statusRequestId;
    context.ok = false;
    context.exitCode = 75;
    context.stdErr = "not run: another command is running";
    runHandler(source, "onCommandFinished", context);
    // The other reading ends.
    context.requestId = "another-page-reading";
    context.ok = true;
    context.exitCode = 0;
    context.stdErr = "";
    runHandler(source, "onCommandFinished", context);
    assert.ok(context.interruptedRead.running);
    runHandler(source, "onTriggered", context);
    assert.equal(requests.filter((r) => r.command === "status").length, 2);
});

test("the dashboard sends no command of its own for the car's name", () => {
    // Rust reads it with the status (a reading gives an action its place);
    // a command of the page's own held the one command's place, the quick
    // actions disabled meanwhile.
    const { context, requests } = dashboard();
    context.page.vehicleName = "";
    context.refreshStatus();
    context.requestId = context.page.statusRequestId;
    context.ok = true;
    context.stdErr = "";
    context.stdOut = JSON.stringify({ body: { vehicleLockState: "VEHICLELOCKSTATE_LOCKED" } });
    runHandler(source, "onCommandFinished", context);
    assert.deepEqual(requests.map((r) => r.command), ["status"]);
    assert.ok(!/"vehicle-name"/.test(source), "FirstPage still reads the name itself");
});

test("the reading is labelled by the way Rust says it went", () => {
    // Sent for Home Assistant, the phone key connected before its turn:
    // it went over Bluetooth, and is not labelled Home Assistant's.
    const { context } = dashboard();
    context.page.throughHomeAssistant = true;
    context.refreshStatus();
    assert.equal(context.page.statusRequestVia, "home_assistant");
    context.requestId = context.page.statusRequestId;
    context.ok = true;
    context.stdOut = '{"vehicleLockState":"VEHICLELOCKSTATE_LOCKED"}';
    context.via = "";
    runHandler(source, "onCommandFinished", context);
    assert.equal(context.page.readingVia, "");
});

test("the dashboard's busy exit code is Rust's", () => {
    const runtime = fs.readFileSync(path.join(__dirname, "../../helper/src/runtime.rs"), "utf8");
    const rust = Number(runtime.match(/pub\(crate\) const EXIT_BUSY: i32 = (\d+);/)[1]);
    const text = loadLibrary("CommandText.js");
    assert.equal(text.EXIT_BUSY, rust);
    assert.doesNotMatch(source, /exitCode === 75\b|exitBusy: \d+/, "a second copy of the code");
});

test("opening the app with two refreshes due reads the car once", () => {
    // The configuration asked for one while in the background, and the
    // phone key connected meanwhile: both used to read, one after the other.
    const { context, requests } = dashboard();
    loadFunctions(source, ["maybeConnectRefresh", "maybeRemoteRefresh"], context);
    Object.assign(context.page, {
        phoneKeyConnected: true, activeRefreshDue: true, connectRefreshDue: true,
        throughRemote: false, waitingForCar: false,
    });
    runRootHandler(source, "onAppActiveChanged", context);
    context.requestId = context.page.statusRequestId;
    context.ok = true;
    context.stdErr = "";
    context.stdOut = JSON.stringify({ body: { vehicleLockState: "VEHICLELOCKSTATE_LOCKED" } });
    runHandler(source, "onCommandFinished", context);
    assert.equal(requests.filter((r) => r.command === "status").length, 1);
});

test("a link lost during a reading says the dashboard waits, or reads the way out of range", () => {
    // Over Bluetooth, the link drops mid-read: the dashboard now waits
    // for the car, and the read's failure is not said over that.
    const lost = (remote) => {
        const { context, requests } = dashboard();
        context.refreshStatus();
        context.requestId = context.page.statusRequestId;
        if (remote) {
            Object.assign(context.page, { throughRemote: true, throughHomeAssistant: true });
            runRootHandler(source, "onThroughRemoteChanged", context);
            context.runLater();
        } else {
            context.page.waitingForCar = true;
            runRootHandler(source, "onWaitingForCarChanged", context);
        }
        context.ok = false;
        context.exitCode = 1;
        context.stdErr = "vehicle not connected";
        context.stdOut = "";
        runHandler(source, "onCommandFinished", context);
        return { context, requests };
    };
    const waiting = lost(false);
    assert.equal(waiting.context.page.statusError, "", "a failure said over the wait for the car");
    // With Home Assistant set up, its reading follows.
    const remote = lost(true);
    assert.equal(remote.requests.length, 2, "no reading the way out of range");
});
