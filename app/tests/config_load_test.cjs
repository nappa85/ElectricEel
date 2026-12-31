// A configuration that failed to load: every page stays safe.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const vm = require("node:vm");
const { runHandler } = require("./qml_helpers.cjs");
const { qmlRoot, source, firstPageSource, categorySource, navigationSource, pairingSource, coverSource } = require("./qml_sources.cjs");

test("every command surface handles a failed config load", () => {
    // Bug: only FirstPage and SettingsPage handled a failed get_config
    // (queue full), so other surfaces stayed disabled/spinning with no
    // message or retry. TeslaClient now publishes configError; every
    // command surface must render it (pages via the shared banner).
    const firstPageSource = fs.readFileSync(path.join(qmlRoot, "pages/FirstPage.qml"), "utf8");
    for (const [name, source] of [
        ["FirstPage", firstPageSource],
        ["CategoryPage", categorySource],
        ["NavigationPage", navigationSource],
        ["PairingPage", pairingSource],
    ]) {
        assert.match(
            source,
            /ConfigErrorBanner\s*\{\s*client:\s*teslaClient\s*\}/,
            `${name} does not show the configuration error; a queue-full get_config leaves it disabled with no message`,
        );
    }
    assert.match(coverSource, /teslaClient\.configError/, "CoverPage does not show the configuration error");
    const banner = fs.readFileSync(path.join(qmlRoot, "components/ConfigErrorBanner.qml"), "utf8");
    assert.match(banner, /client\.configError/);
    assert.match(banner, /refreshConfig\(\)/, "the banner must offer a retry");
});

test("failed config loads preserve settings fields and keep Save disabled", () => {
    const source = fs.readFileSync(path.join(__dirname, "../qml/pages/SettingsPage.qml"), "utf8");
    const context = vm.createContext({
        page: { configReady: false, configLoading: true, statusText: "Loading" },
        vinField: { text: "saved VIN" },
        keyNameField: { text: "saved key name" },
        message: "Request queue full",
    });
    runHandler(source, "onConfigLoadError", context);
    assert.equal(context.page.configReady, false);
    assert.equal(context.page.configLoading, false);
    assert.equal(context.page.statusText, "Request queue full");
    assert.equal(context.vinField.text, "saved VIN");
    assert.equal(context.keyNameField.text, "saved key name");
    // Save's own binding, evaluated on the page as the failure left it.
    const save = source.match(/text: qsTr\("Save"\)[\s\S]*?\n\s*enabled: ([^\n]+)/);
    assert.ok(save, "the Save button's enabled binding must be discoverable");
    context.page.sentValues = null;
    assert.equal(vm.runInContext(save[1], context), false, "Save enabled after a failed load");
    context.page.configReady = true;
    assert.equal(vm.runInContext(save[1], context), true, "Save never enabled: the test checks nothing");
});
