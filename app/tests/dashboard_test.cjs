// The dashboard (FirstPage): its status reading, actions and what it shows.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const vm = require("node:vm");
const { loadFunctions, runHandler, runRootHandler } = require("./qml_helpers.cjs");
const { qmlRoot, read, source, firstPageSource, categorySource, vehicleStateSource, library, loadCatalog, extractFunction } = require("./qml_sources.cjs");

function dashboard() {
    const requests = [];
    const context = vm.createContext({ qsTr: (s) => s, console });
    vm.runInContext(vehicleStateSource.replace(/^\.pragma library\s*$/m, ""), context);
    context.VState = context;
    context.page = {
        vin: "VIN A", model: "", hasKey: true, vehicleStatus: context.emptyStatus(),
        statusBeforeToggle: null, statusStage: "", statusRequestId: "", statusError: "",
       
    };
    context.teslaClient = {
        helperAvailable: true,
        runCommand: (id, command, args) => requests.push({ id, command, args }),
        readStatus: (id) => requests.push({ id, command: "status", args: [] }),
    };
    loadFunctions(firstPageSource, ["runStatus", "refreshStatus", "readAfterInterruption", "remoteRefreshAfterRead", "maybeRemoteRefresh"], context);
    return { context, requests };
}

function finishReading(context) {
    assert.equal(context.page.statusStage, "status");
    context.requestId = context.page.statusRequestId;
    context.ok = true;
    context.stdOut = JSON.stringify({ body: { vehicleLockState: "VEHICLELOCKSTATE_LOCKED" } });
    context.stdErr = "";
    context.exitCode = 0;
    runHandler(firstPageSource, "onCommandFinished", context);
}

test("a refresh requested while a status chain is running is not lost", () => {
    // Bug: refreshStatus() returns early while statusStage is non-empty, so a
    // status_refresh_requested that lands mid-chain (Rust emits it 2.5 s
    // after any refresh_status command, e.g. a CategoryPage Unlock queued
    // behind the chain that opening the category itself started) is dropped.
    // The running chain's body/closures legs were read BEFORE the command,
    // so the dashboard ends showing the pre-command state with "Updated just
    // now". Desired: remember the request and re-run once the chain ends.
    const { context, requests } = dashboard();
    context.refreshStatus();
    const onRefresh = firstPageSource.match(/onStatusRefreshRequested:\s*([^\n]+)/);
    assert.ok(onRefresh, "onStatusRefreshRequested must be discoverable");
    // The reading in flight (begun before the command) when it lands.
    vm.runInContext(onRefresh[1], context);
    finishReading(context);
    assert.equal(requests.length, 2, "a refresh asked for during a reading was dropped; dashboard keeps pre-command telemetry");
    assert.equal(requests[1].command, "status");
});

test("an unchanged config reply does not start a BLE status chain", () => {
    // Bug: FirstPage.onConfigLoaded called refreshStatus() unconditionally.
    // configLoaded is broadcast, and CategoryPage, SettingsPage, PairingPage,
    // NavigationPage and the cover all called refreshConfig() on creation, so
    // merely opening a category queued 4 serial BLE round-trips (body,
    // closures, climate, charge) in front of the command the user is about
    // to tap. With the car out of range each leg waits connect+command
    // timeout, delaying e.g. Honk by minutes. Desired: a config reply for
    // the same VIN/key with telemetry already present issues no command.
    //
    // The dashboard now binds to TeslaClient's vin/hasKey properties, whose
    // change signals fire only for a different value (configload_test.cpp
    // checks that an identical config_loaded emits none). Any remaining
    // configLoaded handler must not refresh for unchanged values, and page
    // activation must not re-read the vehicle either.
    const { context, requests } = dashboard();
    context.page.vehicleStatus = context.mergeBodyControllerState(
        context.page.vehicleStatus, '{"vehicleLockState":"VEHICLELOCKSTATE_LOCKED"}');
    Object.assign(context, { vin: "VIN A", model: "", hasKey: true });
    if (/onConfigLoaded:/.test(firstPageSource))
        runHandler(firstPageSource, "onConfigLoaded", context);
    assert.equal(requests.length, 0, `unchanged config started ${requests.map((r) => r.command).join(", ")}`);
    assert.doesNotMatch(firstPageSource, /PageStatus\.Active[\s\S]{0,120}refresh/,
        "returning to the dashboard must not trigger a config/status re-read");
    const triggers = Array.from(firstPageSource.matchAll(/\n    (on[A-Z]\w*Changed):\s*\{[\s\S]*?\n    \}/g), (m) => m);
    for (const trigger of triggers) {
        // In front again, the app runs the refresh a VIN or key change
        // asked for in the background, and only that.
        if (trigger[1] === "onAppActiveChanged")
            assert.match(trigger[0], /if \(page\.appActive && page\.activeRefreshDue\) \{[\s\S]*?page\.refreshStatus\(\)/);
        else if (/refreshStatus\(\)/.test(trigger[0]))
            assert.ok(["onVinChanged", "onHasKeyChanged"].includes(trigger[1]),
                `${trigger[1]} starts a status chain without a VIN/key change`);
    }
});

test("dashboard and category charging indicator agree with toggle logic on Starting/Calibrating", () => {
    // Bug: CommandCatalog.nearlyCharging() treats Starting/Calibrating as
    // charging (category shows "Stop Charging"), but FirstPage battery label
    // and CategoryPage subtitle only check === "Charging", so during those
    // states the dashboard says "80%" with no charging hint while the
    // category offers Stop. Desired: all three agree.
    const catalog = loadCatalog();
    for (const state of ["Starting", "Calibrating"]) {
        assert.equal(
            vm.runInContext(`nearlyCharging({chargingState: "${state}"})`, catalog),
            true,
            `catalog must treat ${state} as charging`,
        );
    }
    // Both indicators ask the catalog's own test, the one the toggles use
    // (checked above), not a copy that could miss a state.
    const code = (source) => source.split("\n").filter((line) => !/^\s*\/\//.test(line)).join("\n");
    for (const source of [firstPageSource, categorySource]) {
        assert.match(code(source), /Catalog\.nearlyCharging\(/, "the charging indicator decides on its own");
        assert.doesNotMatch(code(source), /chargingState\s*===/, "a charging test of its own");
    }
});

test("FirstPage shows the parts read while keeping a failed part's warning", () => {
    // A partly read status still shows its new telemetry, and keeps the
    // failed part's warning (AUDIT-1) until the next refresh.
    const requests = [];
    const context = vm.createContext({ qsTr: (s) => s, console });
    vm.runInContext(
        fs.readFileSync(path.join(qmlRoot, "js/VehicleState.js"), "utf8").replace(/^\.pragma library\s*$/m, ""),
        context,
    );
    context.VState = context;
    context.page = {
        vin: "VIN", hasKey: true, vehicleStatus: context.emptyStatus(),
        statusBeforeToggle: null, statusStage: "", statusRequestId: "", statusError: "",
        statusSeq: 0, statusInstance: "test",
    };
    context.teslaClient = {
        helperAvailable: true,
        runCommand: (id, command, args) => requests.push({ id, command, args }),
        readStatus: (id) => requests.push({ id, command: "status", args: [] }),
    };
    loadFunctions(firstPageSource, ["runStatus", "refreshStatus", "readAfterInterruption", "remoteRefreshAfterRead", "maybeRemoteRefresh"], context);
    context.refreshStatus();
    // The body controller's part fails, the others are read.
    context.requestId = context.page.statusRequestId;
    context.ok = true;
    context.stdOut = JSON.stringify({
        closures: { closuresState: { locked: true } },
        climate: { climateState: { insideTempCelsius: 21 } },
        charge: { chargeState: { batteryLevel: 80 } },
        errors: { body: "transient VCSEC timeout" },
    });
    context.stdErr = "transient VCSEC timeout";
    context.exitCode = 0;
    runHandler(firstPageSource, "onCommandFinished", context);
    assert.equal(context.page.vehicleStatus.batteryLevel, 80);
    assert.equal(context.page.statusError, "transient VCSEC timeout");
});

test("FirstPage hard toggle failure re-fetches instead of leaving a stale icon", () => {
    // Bug: submit() queue-full emits commandError locally without Rust ever
    // seeing the op, so Rust's delayed statusRefreshRequested never arrives.
    // onCommandError restores statusBeforeToggle but never calls
    // refreshStatus(), despite its own comment claiming it "re-fetches the
    // same way onCommandFinished does". Desired: a new status request.
    const requests = [];
    const context = vm.createContext({ qsTr: (s) => s, console });
    vm.runInContext(
        fs.readFileSync(path.join(qmlRoot, "js/VehicleState.js"), "utf8").replace(/^\.pragma library\s*$/m, ""),
        context,
    );
    context.VState = context;
    context.page = {
        vin: "VIN", hasKey: true, vehicleStatus: { ...context.emptyStatus(), locked: true },
        statusBeforeToggle: null, statusStage: "", statusRequestId: "", statusError: "",
        statusSeq: 0, statusInstance: "test",
    };
    context.teslaClient = {
        helperAvailable: true,
        runCommand: (id, command, args) => requests.push({ id, command, args }),
        readStatus: (id) => requests.push({ id, command: "status", args: [] }),
    };
    loadFunctions(firstPageSource, ["runStatus", "setOptimistic", "startAction", "toggle", "toggleLock", "refreshStatus", "readAfterInterruption", "remoteRefreshAfterRead", "maybeRemoteRefresh"], context);
    context.toggleLock();
    const afterToggle = requests.length;
    assert.equal(afterToggle, 1);
    context.requestId = context.page.statusRequestId;
    context.message = "Control runtime unavailable or request queue full";
    runHandler(firstPageSource, "onCommandError", context);
    assert.ok(
        requests.length > afterToggle,
        `toggle hard-failure issued no re-fetch (requests stayed at ${afterToggle}); dashboard keeps the never-requested optimistic icon`,
    );
});

test("a failed dashboard action keeps its error through the refresh after it", () => {
    // The lock failed; Rust's refresh 2.5 s later cleared the error, as if
    // the lock had never been refused.
    const requests = [];
    const context = vm.createContext({ qsTr: (s) => s, console });
    vm.runInContext(
        fs.readFileSync(path.join(qmlRoot, "js/VehicleState.js"), "utf8").replace(/^\.pragma library\s*$/m, ""),
        context,
    );
    context.VState = context;
    context.CommandText = { failure: (stdErr) => stdErr };
    context.page = {
        vin: "VIN", hasKey: true, vehicleStatus: { ...context.emptyStatus(), locked: false },
        statusBeforeToggle: null, statusStage: "", statusRequestId: "", statusError: "", actionError: "",
        statusSeq: 0, statusInstance: "test",
    };
    context.teslaClient = {
        helperAvailable: true,
        runCommand: (id, command, args) => requests.push({ id, command, args }),
        readStatus: (id) => requests.push({ id, command: "status", args: [] }),
    };
    loadFunctions(firstPageSource, ["runStatus", "setOptimistic", "startAction", "toggle", "toggleLock", "refreshStatus", "readAfterInterruption", "remoteRefreshAfterRead", "maybeRemoteRefresh"], context);
    context.toggleLock();
    context.requestId = context.page.statusRequestId;
    context.ok = false;
    context.stdOut = "";
    context.stdErr = "vehicle not nearby";
    context.exitCode = 1;
    runHandler(firstPageSource, "onCommandFinished", context);
    assert.equal(context.page.actionError, "vehicle not nearby");
    // Rust's refresh after the command: its four reads succeed.
    context.refreshStatus();
    for (const payload of ['{"vehicleLockState":"VEHICLELOCKSTATE_UNLOCKED"}', '{"closuresState":{}}',
                           '{"climateState":{}}', '{"chargeState":{}}']) {
        context.requestId = context.page.statusRequestId;
        context.ok = true;
        context.stdOut = payload;
        context.stdErr = "";
        runHandler(firstPageSource, "onCommandFinished", context);
    }
    assert.equal(context.page.statusStage, "");
    assert.equal(context.page.actionError, "vehicle not nearby", "the refresh cleared the lock's error");
    // The next action clears it.
    context.toggleLock();
    assert.equal(context.page.actionError, "");
    // As does one that went through from the cover: the error would hide
    // the status for good.
    context.page.statusStage = "";
    context.page.statusRequestId = "";
    context.page.actionError = "vehicle not nearby";
    context.requestId = "cover:lock";
    context.ok = true;
    runHandler(firstPageSource, "onCommandFinished", context);
    assert.equal(context.page.actionError, "");
});

test("configuration changes refresh the status only in the foreground", () => {
    // Started at boot, the config can arrive before the phone key's state:
    // a refresh then would go through Tesla or Home Assistant in the
    // background (unlock prompt, billed read). It waits for the app to be
    // in front.
    for (const handler of ["onVinChanged", "onHasKeyChanged"]) {
        let refreshes = 0;
        const page = {
            appActive: false, activeRefreshDue: false, statusStage: "", vin: "VIN B",
            vehicleStatus: {}, refreshStatus: () => refreshes++,
        };
        const context = vm.createContext({
            page, VState: { emptyStatus: () => ({}) }, configRefresh: { restart: () => page.refreshForConfigNow() },
        });
        loadFunctions(firstPageSource, ["refreshWhenActive", "refreshForConfig", "refreshForConfigNow"], context);
        runRootHandler(firstPageSource, handler, context);
        assert.equal(refreshes, 0, `${handler} refreshed in the background`);
        assert.equal(page.activeRefreshDue, true, `${handler} forgot the refresh`);
        page.appActive = true;
        runRootHandler(firstPageSource, handler, context);
        assert.equal(refreshes, 1, `${handler} did not refresh in front`);
    }
});

// --- 1. toggleLock with unknown state sends unlock but shows locked --------
// emptyStatus().locked is null. Previously, the optimistic flip painted a
// closed padlock for an unlock command. Displayed state must match intent.
test("toggleLock with unknown state must display the unlock it sends", () => {
    const toggleLock = `${extractFunction(firstPageSource, "toggle")}\n${extractFunction(firstPageSource, "toggleLock")}`;
    // optimistic() is kept as a deprecated wrapper; the fixed toggleLock
    // uses setOptimistic(). Provide both so the test runs the live code path.
    let optimistic = "";
    try {
        optimistic = extractFunction(firstPageSource, "optimistic");
    } catch {}
    let setOptimistic = "";
    try {
        setOptimistic = extractFunction(firstPageSource, "setOptimistic");
    } catch {}
    const context = vm.createContext({
        page: { vehicleStatus: { locked: null }, statusStage: "", statusSeq: 0,
            statusInstance: "test", statusRequestId: "", vin: "VIN" },
        VState: { clone: (s) => ({ ...s }) },
        teslaClient: { newRequestId: () => "status#test:VIN", runCommand: function (id, cmd) { this.last = cmd; } },
    });
    vm.runInContext(`${extractFunction(firstPageSource, "runStatus")}\n${extractFunction(firstPageSource, "startAction")}\n${setOptimistic}\n${optimistic}\n${toggleLock}`, context);
    context.page.startAction = context.startAction;
    context.page.toggle = context.toggle;
    vm.runInContext("toggleLock()", context);
    const sent = vm.runInContext("teslaClient.last", context);
    const shown = vm.runInContext("page.vehicleStatus.locked", context);
    assert.equal(sent, "unlock", "unknown state must send unlock");
    assert.equal(
        shown,
        false,
        `displayed locked=${shown} contradicts sent ${sent}`,
    );
});

// --- 4. Battery icon boundaries --------------------------------------------
// Previously strict comparisons rendered 90% with the 75 icon. Tier tops
// must belong to the higher icon.
test("battery icon tiers include their boundary values", () => {
    const fn = extractFunction(firstPageSource, "batteryIconSource");
    function liveIcon(level) {
        const context = vm.createContext({ page: { vehicleStatus: { batteryLevel: level } } });
        vm.runInContext(`${fn}\nthis.__icon = batteryIconSource();`, context);
        return vm.runInContext("__icon", context);
    }
    assert.ok(firstPageSource.includes("batteryIconSource"), "batteryIconSource must exist");
    assert.equal(
        liveIcon(90),
        "../../img/icons/battery100.svg",
        "90% must render the full icon",
    );
    assert.equal(
        liveIcon(60),
        "../../img/icons/battery75.svg",
        "60% must render the 75 icon",
    );
});

test("switching VIN clears previous vehicle telemetry before choosing a toggle command", () => {
    const root = path.join(__dirname, "../qml");
    const source = fs.readFileSync(path.join(root, "pages/FirstPage.qml"), "utf8");
    const context = vm.createContext({ qsTr: (text) => text, console, configRefresh: { restart: () => {} } });
    vm.runInContext(fs.readFileSync(path.join(root, "js/VehicleState.js"), "utf8")
        .replace(/^\.pragma library\s*$/m, ""), context);
    context.VState = {
        emptyStatus: context.emptyStatus,
        clone: context.clone,
    };
    const oldStatus = context.emptyStatus();
    oldStatus.locked = false;
    oldStatus.batteryLevel = 83;
    oldStatus.updatedAt = Date.now();
    context.page = {
        vin: "5YJ3E1EA0PF000000", model: "", hasKey: true,
        vehicleStatus: oldStatus, statusStage: "", statusBeforeToggle: null,
        refreshStatus: () => {},
        refreshWhenActive: () => {},
        refreshForConfig: () => {},
       
    };
    const commands = [];
    context.teslaClient = { runCommand: (_id, cmd) => commands.push(cmd) };
    loadFunctions(source, ["runStatus", "setOptimistic", "startAction", "toggle", "toggleLock", "readAfterInterruption", "remoteRefreshAfterRead", "maybeRemoteRefresh"], context);
    // The page's vin binds to TeslaClient.vin; a new value runs onVinChanged.
    context.page.vin = "7SAYGDEE0PF000001";
    context.page.model = "modely";
    runRootHandler(source, "onVinChanged", context);
    assert.equal(context.page.vehicleStatus.locked, null, "new VIN inherited old car's unlocked state");
    assert.equal(context.page.vehicleStatus.batteryLevel, null, "new VIN inherited old car's battery reading");
    assert.equal(context.page.vehicleStatus.updatedAt, 0, "new VIN inherited old car's freshness timestamp");
    context.requestId = "status:body#old-vehicle";
    context.ok = true;
    context.stdOut = '{}';
    runHandler(source, "onCommandFinished", context);
    context.message = "stale failure";
    runHandler(source, "onCommandError", context);
    assert.equal(context.page.statusStage, "", "old replies must not start a new refresh chain");
    assert.equal(context.page.statusError, "", "old errors must not overwrite the new VIN's status");
    vm.runInContext("toggleLock()", context);
    assert.deepEqual(commands, ["unlock"], "unknown new-car lock state must use the dashboard's initial unlock behavior");
});

for (const hardFailure of [false, true]) {
    test(`a failed dashboard toggle restores confirmed state (${hardFailure ? "transport" : "vehicle"} failure)`, () => {
        const confirmed = { locked: true };
        let refreshes = 0;
        const page = {
            vin: "VIN", statusSeq: 0, statusInstance: "test", statusRequestId: "",
            vehicleStatus: confirmed, statusBeforeToggle: null, statusStage: "", statusError: "",
            actionError: "",
        };
        const context = vm.createContext({
            page, VState: { clone: (state) => ({ ...state }) },
            teslaClient: { runCommand: () => {} },
            refreshStatus: () => { refreshes++; },
            ok: false, stdErr: "Vehicle refused", exitCode: 1, message: "Transport failed",
        });
        loadFunctions(firstPageSource, ["runStatus", "setOptimistic", "startAction", "toggle", "toggleLock", "readAfterInterruption", "remoteRefreshAfterRead", "maybeRemoteRefresh"], context);
        context.toggleLock();
        assert.equal(page.vehicleStatus.locked, false);
        context.requestId = page.statusRequestId;
        runHandler(firstPageSource, hardFailure ? "onCommandError" : "onCommandFinished", context);
        assert.equal(page.vehicleStatus, confirmed);
        // The action's error, apart from the status reading's.
        assert.equal(page.actionError, hardFailure ? "Transport failed" : "Vehicle refused");
        assert.equal(page.statusError, "");
        assert.equal(page.statusStage, "");
        assert.equal(page.statusBeforeToggle, null);
        assert.equal(refreshes, hardFailure ? 1 : 0);
    });
}
