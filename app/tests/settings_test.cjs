// Settings: what its fields load, keep and save, and what it says.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const vm = require("node:vm");
const { loadFunctions, runHandler, loadLibrary, runConfigLoaded } = require("./qml_helpers.cjs");
const { read, source, settingsSource, vehicleStateSource, coverActionsSource, library } = require("./qml_sources.cjs");

test("saving after typing a VIN keeps Auto instead of persisting the guess", () => {
    // Bug: AUDIT-4 stopped vinField from marking modelDirty, but Save still
    // sends VState.MODELS[modelField.currentIndex].id. Typing a VIN moves the
    // ComboBox to the guessed model, so Save persists e.g. "model3" as an
    // explicit override although the user never picked a model; a later VIN
    // change keeps the wrong silhouette. Desired: without an explicit pick
    // (modelDirty false) Save sends the loaded model ("" = Auto).
    const VState = library(vehicleStateSource);
    const saved = [];
    const page = { loadingConfig: false, configReady: true, edited: {}, savedModel: "", guessingModel: false };
    const context = vm.createContext({
        page, VState, CoverActions: library(coverActionsSource), qsTr: (s) => s,
        activeFocus: true, text: "5YJ3E1EA0PF000000",
        vinField: { text: "5YJ3E1EA0PF000000" },
        modelField: { currentIndex: VState.modelIndex("") },
        keyNameField: { text: "phone" },
        connectTimeoutSlider: { value: 20 }, commandTimeoutSlider: { value: 5 },
        coverLeftField: { currentIndex: 0 }, coverRightField: { currentIndex: 1 },
        teslaClient: { setConfig: (...args) => saved.push(args) },
    });
    loadFunctions(settingsSource, ["savedFields", "markEdited", "currentValues", "showConfig", "saved", "save"], context);
    const vinBlock = settingsSource.match(/id:\s*vinField[\s\S]*?onTextChanged:\s*\{([\s\S]*?)\n                \}/);
    assert.ok(vinBlock, "vinField.onTextChanged must be discoverable");
    vm.runInContext(`(function() { ${vinBlock[1]} })()`, context);
    assert.equal(!!page.edited.model, false);
    context.save();
    assert.equal(saved.length, 1);
    assert.equal(saved[0][1], "", `auto-guessed ${JSON.stringify(saved[0][1])} persisted as an explicit model`);
});

test("SettingsPage does not clobber a dirty user edit on a late config reply", () => {
    // Bug: onConfigLoaded unconditionally assigns vinField.text etc. Open
    // Settings, type a new VIN, delayed first reply lands -> edit lost.
    // loadingConfig only suppresses model auto-guess, not the overwrite.
    // Desired: a focused/dirty field keeps the user's edit.
    const page = { loadingConfig: false, configReady: true, configLoading: false, statusText: "", edited: {}, showSwitches() {} };
    const vinField = { text: "user-typed-VIN", activeFocus: true };
    const context = vm.createContext({
        page,
        vinField,
        modelField: { currentIndex: 0 },
        keyNameField: { text: "user-typed-name", activeFocus: true },
        connectTimeoutSlider: { value: 20 },
        commandTimeoutSlider: { value: 5 },
        coverLeftField: {},
        coverRightField: {},
        coverLeftAction: "trunk-open",
        coverRightAction: "frunk-open",
        CoverActions: { indexOf: (_, fallback) => fallback },
        vin: "OLD-VIN-FROM-DELAYED-REPLY",
        model: "",
        keyName: "old-name",
        connectTimeoutSec: 20,
        commandTimeoutSec: 5,
        hasKey: false,
        publicKeyPem: "",
        qsTr: (s) => s,
        VState: { modelIndex: () => 0 },
        Loading: require("./qml_helpers.cjs").loadLibrary("Loading.js"),
    });
    loadFunctions(settingsSource, ["savedFields", "markEdited", "currentValues", "showConfig", "saved", "save"], context);
    runConfigLoaded(settingsSource, context);
    assert.equal(vinField.text, "user-typed-VIN", `late reply overwrote dirty VIN edit with ${JSON.stringify(vinField.text)}`);
});

test("a failed save stays said through the configuration read after it", () => {
    // Rust says the setting was not saved, then the configuration again:
    // its reload said "Key on file" over the failure at once.
    const page = {
        loadingConfig: false, configReady: true, configLoading: false, statusText: "", edited: {},
        outcomeShown: false,
        showSwitches() {},
    };
    const context = vm.createContext({
        page,
        vinField: { text: "", activeFocus: false },
        modelField: { currentIndex: 0 },
        keyNameField: { text: "", activeFocus: false },
        connectTimeoutSlider: { value: 20 },
        commandTimeoutSlider: { value: 5 },
        coverLeftField: {},
        coverRightField: {},
        coverLeftAction: "trunk-open",
        coverRightAction: "frunk-open",
        CoverActions: { indexOf: (_, fallback) => fallback },
        remoteSettings: { showRemote() {} },
        teslaClient: { remoteMode: "off" },
        vin: "VIN", model: "", keyName: "", connectTimeoutSec: 20, commandTimeoutSec: 5,
        hasKey: true, publicKeyPem: "", errorMessage: "the disk is full",
        qsTr: (s) => s,
        VState: { modelIndex: () => 0 },
        Loading: require("./qml_helpers.cjs").loadLibrary("Loading.js"),
    });
    vm.runInContext(`String.prototype.arg = function (v) { return this.replace("%1", v); };`, context);
    loadFunctions(settingsSource, ["savedFields", "markEdited", "currentValues", "showConfig", "saved", "save"], context);
    context.setting = "set_notification";
    runHandler(settingsSource, "onSettingNotSaved", context);
    runConfigLoaded(settingsSource, context);
    assert.equal(page.statusText, "Save failed: the disk is full");
    // Another setting saved: this one's failure stays said.
    context.setting = "set_update_check";
    runHandler(settingsSource, "onSettingSaved", context);
    assert.equal(page.statusText, "Save failed: the disk is full");
    // The switch tried again, and saved: its failure is over.
    context.setting = "set_notification";
    runHandler(settingsSource, "onSettingSaved", context);
    assert.equal(page.statusText, "Key on file");
    runHandler(settingsSource, "onSettingNotSaved", context);
    // A save that went through says so, through the configuration read
    // after it.
    context.ok = true;
    context.teslaClient.refreshConfig = () => {};
    runHandler(settingsSource, "onConfigSaved", context);
    runConfigLoaded(settingsSource, context);
    assert.equal(page.statusText, "Saved");
});

test("a car name typed and not sent is kept when the car's name comes", () => {
    // Typed, the field left, then the dashboard's reading brings the name:
    // the typing was overwritten.
    const vehicleNameField = { text: "Teresa 2", activeFocus: false };
    const page = { vehicleNameDirty: true };
    const context = vm.createContext({ page, vehicleNameField, teslaClient: { vehicleName: "Teresa" } });
    runHandler(settingsSource, "onVehicleNameChanged", context);
    assert.equal(vehicleNameField.text, "Teresa 2");
    // Nothing typed: the car's name is shown.
    page.vehicleNameDirty = false;
    runHandler(settingsSource, "onVehicleNameChanged", context);
    assert.equal(vehicleNameField.text, "Teresa");
});

test("a VIN field tapped before the configuration came gets the saved VIN", () => {
    // Left empty, Save would send "", which Rust takes for another car:
    // unpaired, its name, address and Home Assistant entities cleared.
    const page = { loadingConfig: false, configReady: false, configLoading: true, statusText: "",
                   edited: {}, outcomeShown: false };
    const vinField = { text: "", activeFocus: true };
    const context = vm.createContext({
        page, vinField,
        modelField: { currentIndex: 0 }, keyNameField: { text: "", activeFocus: false },
        connectTimeoutSlider: { value: 20 }, commandTimeoutSlider: { value: 5 },
        coverLeftField: {}, coverRightField: {},
        CoverActions: { indexOf: (_, fallback) => fallback },
        VState: { modelIndex: () => 0 },
    });
    loadFunctions(settingsSource, ["savedFields", "showConfig"], context);
    const config = { vin: "5YJ3E1EA0PF000000", model: "", keyName: "phone", connectTimeoutSec: 20,
                     commandTimeoutSec: 5, coverLeftAction: "", coverRightAction: "" };
    context.showConfig(config);
    assert.equal(vinField.text, "5YJ3E1EA0PF000000");
    // Shown once, a field being edited keeps what it holds.
    page.configReady = true;
    vinField.text = "5YJ3E1EA0PF00";
    context.showConfig(config);
    assert.equal(vinField.text, "5YJ3E1EA0PF00");
});

test("Save waits for the answer to the save before", () => {
    const button = settingsSource.match(/text: qsTr\("Save"\)[\s\S]*?enabled: ([^\n]+)/)[1];
    assert.match(button, /page\.sentValues === null/);
    // A failed save frees it.
    assert.match(settingsSource, /if \(!ok\) \{\s*\/\/[^\n]*\n\s*page\.sentValues = null/);
});

test("typing a VIN must not persist the auto-guess as an explicit model", () => {
    // SettingsPage.vinField.onTextChanged sets modelDirty=true while
    // auto-selecting guessModel(text). Save then stores e.g. "model3"
    // instead of ""/Auto, defeating Auto and freezing the guess against
    // later VIN changes. Only an explicit ComboBox pick should mark dirty.
    const vinBlock = settingsSource.match(/id:\s*vinField[\s\S]*?onTextChanged:\s*\{([\s\S]*?)\n                \}/);
    assert.ok(vinBlock, "vinField.onTextChanged must be discoverable");
    assert.doesNotMatch(
        vinBlock[1],
        /markEdited\("model"\)/,
        "VIN typing marks modelDirty; auto-guess is persisted as an explicit override instead of Auto",
    );
    // Changing currentIndex programmatically emits the same signal as a
    // manual selection. Exercise it so removing only the assignment above
    // cannot accidentally leave Auto broken through the ComboBox handler.
    const modelBlock = settingsSource.match(/id:\s*modelField[\s\S]*?onCurrentIndexChanged:\s*\{([\s\S]*?)\n                \}/);
    assert.ok(modelBlock);
    const page = { loadingConfig: false, configReady: true, edited: {} };
    const context = vm.createContext({
        page, activeFocus: true, text: "5YJ3E1EA0PF000000",
        VState: { guessModel: () => "model3", modelIndex: () => 3 },
    });
    loadFunctions(settingsSource, ["markEdited"], context);
    const indexChanged = vm.runInContext(`(function() { ${modelBlock[1]} })`, context);
    context.modelField = { set currentIndex(value) { indexChanged(); } };
    vm.runInContext(`(function() { ${vinBlock[1]} })()`, context);
    assert.equal(page.edited.vin, true);
    assert.equal(!!page.edited.model, false, "auto-guess triggered dirty through currentIndexChanged");
    indexChanged();
    assert.equal(page.edited.model, true, "explicit model selection must still be saved");
});

test("settings preserves blurred dirty fields and an unknown model sentinel", () => {
    const qml = source("pages/SettingsPage.qml");
    const page = { edited: { vin: true, keyName: true }, configReady: true, showSwitches() {} };
    const vinField = { text: "edited VIN", activeFocus: false };
    const keyNameField = { text: "edited name", activeFocus: false };
    const modelField = { currentIndex: 0 };
    const context = vm.createContext({ page, vinField, keyNameField, modelField, connectTimeoutSlider: {}, commandTimeoutSlider: {}, coverLeftField: {}, coverRightField: {}, coverLeftAction: "trunk-open", coverRightAction: "frunk-open", CoverActions: { indexOf: (_, fallback) => fallback }, vin: "old VIN", model: "future-model", keyName: "old name", connectTimeoutSec: 20, commandTimeoutSec: 5, hasKey: true, VState: { modelIndex: () => -1 }, Loading: require("./qml_helpers.cjs").loadLibrary("Loading.js"), qsTr: (s) => s });
    loadFunctions(qml, ["savedFields", "markEdited", "currentValues", "showConfig", "saved", "save"], context);
    runConfigLoaded(qml, context);
    assert.equal(vinField.text, "edited VIN");
    assert.equal(keyNameField.text, "edited name");
    assert.equal(modelField.currentIndex, -1);
    assert.equal(page.savedModel, "future-model");
});

test("an edit made while a save waits is kept when the save is answered", () => {
    const qml = source("pages/SettingsPage.qml");
    const page = { edited: { vin: true, keyName: true }, configReady: true, showSwitches() {} };
    const fields = {
        vinField: { text: "5YJ3E1EA0PF000001" }, modelField: { currentIndex: 0 },
        keyNameField: { text: "Phone" }, connectTimeoutSlider: { value: 20 },
        commandTimeoutSlider: { value: 5 }, coverLeftField: { currentIndex: 0 }, coverRightField: { currentIndex: 1 },
    };
    let refreshed = 0;
    const context = vm.createContext({
        page, ...fields, qsTr: (s) => s,
        teslaClient: { refreshConfig: () => refreshed++ },
    });
    loadFunctions(qml, ["savedFields", "markEdited", "currentValues", "showConfig", "saved", "save"], context);
    page.sentValues = context.currentValues();
    // Typed again while the save waited in line.
    fields.keyNameField.text = "Phone 2";
    Object.assign(context, { ok: true, errorMessage: "" });
    runHandler(qml, "onConfigSaved", context);
    assert.equal(page.edited.vin, false, "the saved VIN follows the configuration again");
    assert.equal(page.edited.keyName, true, "the edit made since Save would be overwritten");
    assert.equal(refreshed, 1);
});

test("Read from car shows the car's name over a name typed, even one known", () => {
    // The name read was the one known: no change said, the typing stayed,
    // under "Done".
    const handler = settingsSource.match(/id: nameCommands[\s\S]*?onFinished:\s*\{([\s\S]*?)\n        \}/);
    assert.ok(handler, "the name runner's answer handler must be discoverable");
    const page = { nameStatus: "" };
    const vehicleNameField = { text: "Teresa 2" };
    vm.runInContext(handler[1], vm.createContext({
        page, vehicleNameField, teslaClient: { vehicleName: "Teresa" }, qsTr: (s) => s,
        what: "vehicle-name", ok: true, stdOut: "Teresa\n", error: "",
    }));
    assert.equal(vehicleNameField.text, "Teresa");
    assert.equal(page.nameStatus, "Done");
});
