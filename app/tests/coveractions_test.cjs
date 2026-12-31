const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const vm = require("node:vm");
const { loadFunctions, loadLibrary, runConfigLoaded } = require("./qml_helpers.cjs");

function catalogue() {
    const context = vm.createContext({ qsTr: text => text });
    const source = fs.readFileSync(path.join(__dirname, "../qml/js/CoverActions.js"), "utf8");
    vm.runInContext(source.replace(/^\.pragma library\s*/, ""), context);
    return context;
}

test("cover catalogue matches the Rust enum and all custom icons exist", () => {
    const actions = catalogue();
    const rust = fs.readFileSync(path.join(__dirname, "../../helper/src/cover_action.rs"), "utf8");
    const variants = rust.match(/enum CoverAction \{([^}]+)\}/)[1];
    const ids = Array.from(variants.matchAll(/^\s*(\w+),/gm), match =>
        match[1].replace(/[A-Z]/g, (letter, offset) => (offset ? "-" : "") + letter.toLowerCase()));
    assert.deepEqual(Array.from(actions.ACTIONS, action => action.id), ids);
    for (const action of actions.ACTIONS) {
        if (!action.icon.startsWith("image://"))
            assert.ok(fs.existsSync(path.resolve(__dirname, "../qml/cover", action.icon)));
    }
    assert.equal(actions.action(null, 0).id, "frunk-open");
    assert.equal(actions.action("unknown", 1).id, "trunk-open");
});

test("settings loads cover choices without overwriting unsaved edits", () => {
    const source = fs.readFileSync(path.join(__dirname, "../qml/pages/SettingsPage.qml"), "utf8");
    const context = vm.createContext({
        CoverActions: catalogue(), qsTr: text => text,
        page: { edited: {}, showSwitches() {} },
        VState: { modelIndex: () => 0 },
        Loading: require("./qml_helpers.cjs").loadLibrary("Loading.js"),
        vinField: {}, modelField: {}, keyNameField: {},
        connectTimeoutSlider: {}, commandTimeoutSlider: {},
        coverLeftField: { currentIndex: 0 }, coverRightField: { currentIndex: 1 },
        vin: "VIN", model: "model3", keyName: "phone", hasKey: true,
        connectTimeoutSec: 20, commandTimeoutSec: 5,
        coverLeftAction: "honk", coverRightAction: "flash-lights",
    });
    loadFunctions(source, ["savedFields", "markEdited", "currentValues", "showConfig", "saved", "save"], context);
    runConfigLoaded(source, context);
    assert.equal(context.coverLeftField.currentIndex, 5);
    assert.equal(context.coverRightField.currentIndex, 4);
    context.page.markEdited("coverLeft");
    context.coverLeftField.currentIndex = 2;
    runConfigLoaded(source, context);
    assert.equal(context.coverLeftField.currentIndex, 2);
});
