const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const desktop = fs.readFileSync(path.join(__dirname, "../harbour-electric-eel.desktop"), "utf8");
const spec = fs.readFileSync(path.join(__dirname, "../rpm/harbour-electric-eel.spec"), "utf8");

test("the web view is declared: Sailjail's permission and the packages", () => {
    assert.match(desktop, /^Permissions=.*\bWebView\b/m);
    assert.match(spec, /^Requires:\s+sailfish-components-webview-qt5$/m);
});
