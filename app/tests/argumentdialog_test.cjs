// ArgumentDialog and the catalog's arguments: what a command is sent.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const vm = require("node:vm");
const { loadFunctions, loadLibrary } = require("./qml_helpers.cjs");
const { qmlRoot, read, categorySource, dialogSource, catalogSource, library, extractFunction, serialize } = require("./qml_sources.cjs");

test("schedule coordinates are typed, not picked with a 180-million-step slider", () => {
    // A slider over +-90/+-180 degrees moves ~30 km a pixel: a real place
    // cannot be picked. ScheduleDialog types them in text fields.
    const schedule = fs.readFileSync(path.join(__dirname, "../qml/pages/ScheduleDialog.qml"), "utf8");
    for (const field of ["latitudeField", "longitudeField"])
        assert.match(schedule, new RegExp(`TextField \\{\\s*id: ${field}`), `${field} is not typed`);
});

test("opening a dialog never writes form state into the shared catalog", () => {
    // Bug: commandWithStateDefaults() returns the catalog's own commandDef
    // when vehicleStatus is null (CategoryPage nulls it on a VIN change).
    // Seeding defaults from the dashboard then writes `def` on
    // CommandCatalog's .pragma library singletons, leaking one car's state
    // into every later dialog. Desired: always hand the dialog a private copy.
    const catalog = library(catalogSource);
    const commandDef = catalog.findCategory("charging").commands.find((c) => c.id === "charging-set-limit");
    const context = vm.createContext({ page: { vehicleStatus: null } });
    loadFunctions(categorySource, ["commandWithStateDefaults"], context);
    const forDialog = context.commandWithStateDefaults(commandDef);
    assert.notEqual(forDialog.args[0], commandDef.args[0], "dialog receives the shared catalog arg object and will mutate it");
});

test("ArgumentDialog rejects whitespace-only and non-numeric required input", () => {
    // Bug: revalidate() checks `length === 0` without trim() and performs no
    // numeric check for int/float text fields (schedule-remove ID,
    // precondition ID, DAYS/TIME). "   " or "abc" validates and only fails
    // after a BLE round-trip. Desired: trim + numeric guard like the backend.
    const revalidate = dialogSource.match(/function revalidate\(\) \{([\s\S]*?)\n    \}/);
    assert.ok(revalidate, "revalidate must be discoverable");
    for (const [value, kind] of [["   ", "whitespace"], ["abc", "non-numeric"]]) {
        const context = vm.createContext({
            commandDef: { args: [{ name: "ID", type: "int", __value: value }] },
            dialog: { formValid: true },
            formValid: true,
        });
        vm.runInContext(`function valueAt(i) { var v = commandDef.args[i].__value; return v === undefined ? "" : String(v); }\n${revalidate[0]}\nrevalidate();\nthis.__result = formValid;`, context);
        assert.equal(
            vm.runInContext("__result", context),
            false,
            `required int field ${JSON.stringify(value)} (${kind}) validated; backend rejects it only after BLE`,
        );
    }
});

test("slider initialization and changes send exactly the displayed precision", () => {
    const slider = dialogSource.match(/Slider\s*\{([\s\S]*?)\n            \}/);
    assert.ok(slider);
    const label = slider[1].match(/valueText:\s*([^\n]+)/);
    assert.ok(label);
    // Its first value too: the field's spec, assigned once loaded, moves
    // the slider to its default (`onLoaded`), which is a value change.
    for (const event of ["onValueChanged"]) {
        const handler = slider[1].match(new RegExp(`${event.replaceAll(".", "\\.")}:\\s*\\{([\\s\\S]*?)\\n                \\}`));
        assert.ok(handler);
        const context = vm.createContext({
            value: 48.858400000001,
            argSpec: { step: 0.000001, sendSuffix: "C" },
            dialog: { revalidate: () => {} },
        });
        loadFunctions(dialogSource, ["sliderDecimals"], context);
        context.dialog.sliderDecimals = context.sliderDecimals;
        const displayed = vm.runInContext(label[1], context);
        vm.runInContext(handler[1], context);
        assert.equal(context.argValue, displayed + "C");
        assert.equal(Number(displayed), 48.8584);
    }
});

test("the schedule dialog's arguments keep the Rust parser's positions", () => {
    // ScheduleDialog sends CommandResult.scheduleArgs: DAYS, TIME, LATITUDE,
    // LONGITUDE, then REPEAT, ID, ENABLED, NAME, each in its own slot
    // (helper/src/protocol_commands.rs reads them by position).
    const { loadLibrary } = require("./qml_helpers.cjs");
    const result = loadLibrary("CommandResult.js");
    const values = Array.from(result.scheduleArgs({ id: "12345", days: 127, start: 1320, end: -1,
        once: false, enabled: false, latitude: 48.8584, longitude: 2.2945, name: "Home" }, "charge"));
    assert.equal(values[4], "", "weekly is the empty REPEAT");
    assert.equal(values[5], "12345", "editing a schedule must send its ID in the ID slot");
    assert.equal(values[6], "false", "disabled must reach ENABLED");
    assert.equal(values[7], "Home");
    const rust = fs.readFileSync(path.join(__dirname, "../../helper/src/protocol_commands.rs"), "utf8");
    const arm = rust.match(/Command::ChargingScheduleAdd \| Command::PreconditionScheduleAdd => \{\s*arity\(args, (\d+), (\d+)\)/);
    assert.ok(arm, "Rust schedule-add arity extraction failed");
    assert.equal(values.length, Number(arm[2]), "every slot the parser reads, no more");
});

test("QML commands exist in the protocol library", () => {
    // The Go library's command table is the ABI catalog Rust mirrors (see
    // library/protocol_test.go); every UI command must be in it.
    const go = fs.readFileSync(path.join(__dirname, "../../helper/session/library/commands.go"), "utf8");
    const table = go.match(/var commandNames = \[\.\.\.\]string\{([\s\S]*?)\n\}/);
    assert.ok(table, "Go command table extraction failed");
    const names = new Set(Array.from(table[1].matchAll(/"([a-z0-9-]+)"/g), (m) => m[1]));
    assert.ok(names.size > 40, "Go command table extraction failed");
    const context = vm.createContext({ qsTr: (s) => s });
    vm.runInContext(catalogSource.replace(/^\.pragma library\s*$/m, ""), context);
    for (const category of context.CATEGORIES) {
        for (const command of category.commands) {
            if (command.page) {
                // A row that opens a page of its own: the page must exist.
                assert.ok(fs.existsSync(path.join(qmlRoot, "pages", command.page)), `missing page ${command.page}`);
                continue;
            }
            assert.ok(names.has(command.id), `missing backend command ${command.id}`);
        }
    }
});

test("omitted trailing optional arguments remain omitted", () => {
    const args = [
        { name: "A", type: "string" },
        { name: "B", type: "string", optional: true },
        { name: "C", type: "string", optional: true },
    ];
    assert.deepEqual(serialize(args, { A: "all" }), ["all"]);
    // A middle slot left empty keeps its position.
    assert.deepEqual(serialize(args, { A: "all", C: "7" }), ["all", "", "7"]);
});

test("Loader initializes unchanged defaults after component completion", () => {
    const loaded = dialogSource.match(/onLoaded:\s*\{([\s\S]*?)\n                    \}/);
    assert.ok(loaded, "Loader initialization handler must be discoverable");
    for (const [spec, expected] of [
        [{ type: "enum", values: ["left", "right"] }, "left"],
        [{ type: "float", min: -90, max: 90, def: 0 }, "0"],
        [{ type: "float", min: 15, max: 28, def: 21, sendSuffix: "C" }, "21C"],
    ]) {
        let validations = 0;
        // A value left over from before must be replaced.
        const item = { argValue: "stale" };
        const context = vm.createContext({ argSpec: spec, item, dialog: { revalidate() { validations++; } } });
        vm.runInContext(loaded[1], context);
        assert.equal(item.argValue, expected);
        assert.equal(spec.__value, undefined, "the argument definitions must stay read-only");
        assert.equal(item.argSpec, spec);
        assert.equal(validations, 1, "default fields must update form validity");
    }
});

// --- 2. Slider valueText truncates coordinate precision --------------------
// chargeScheduleAddArgs LATITUDE/LONGITUDE use step 0.000001. The dialog's
// sliderDecimals(step) helper must yield enough decimals to preserve a real
// coordinate (48.8584) through display -> parse.
test("coordinate slider display must round-trip the sent value", () => {
    const fn = extractFunction(dialogSource, "sliderDecimals");
    const context = vm.createContext({ Math });
    vm.runInContext(`${fn}\nthis.__dec = sliderDecimals(0.000001);`, context);
    const decimals = vm.runInContext("__dec", context);
    const value = 48.8584;
    const displayed = value.toFixed(decimals);
    assert.equal(
        Number(displayed),
        value,
        `step 0.000001 renders "${displayed}" for ${value}`,
    );
    // Coarse steps keep coarse labels.
    vm.runInContext("this.__dec05 = sliderDecimals(0.5);", context);
    assert.equal(vm.runInContext("__dec05", context), 1, "step 0.5 must yield 1 decimal");
});

// The dialog gives a number in a range a slider, which always has a value:
// a number cannot be left out. Only text is ever optional.
test("only text arguments are optional", () => {
    const context = vm.createContext({ qsTr: (s) => s });
    vm.runInContext(catalogSource.replace(/^\.pragma library\s*$/m, ""), context);
    const optional = [];
    for (const category of context.CATEGORIES)
        for (const command of category.commands)
            for (const a of command.args || [])
                if (a.optional && a.type !== "string")
                    optional.push(`${command.id} ${a.name}`);
    assert.deepEqual(optional, []);
    const keys = fs.readFileSync(path.join(qmlRoot, "pages/KeysPage.qml"), "utf8");
    for (const m of keys.matchAll(/\{[^{}]*optional: true[^{}]*\}/g))
        assert.match(m[0], /type: "string"/);
});
