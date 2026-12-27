const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const { loadLibrary } = require("./qml_helpers.cjs");

const login = loadLibrary("FleetLogin.js");
const desktop = fs.readFileSync(path.join(__dirname, "../harbour-electric-eel.desktop"), "utf8");
const spec = fs.readFileSync(path.join(__dirname, "../rpm/harbour-electric-eel.spec"), "utf8");

test("the login page stops at the redirect address, whatever Tesla's answer", () => {
    const redirect = "https://eel.example.com/electriceel/callback";
    for (const url of [
        "https://eel.example.com/electriceel/callback?code=abc&state=xyz",
        "https://eel.example.com/electriceel/callback/?code=abc",
        "https://EEL.example.com:443/electriceel/callback?error=access_denied",
        "https://eel.example.com/electriceel/callback#fragment",
    ])
        assert.equal(login.isRedirect(url, redirect), true, url);
    for (const url of [
        "https://auth.tesla.com/oauth2/v3/authorize?redirect_uri=https://eel.example.com/electriceel/callback",
        "https://eel.example.com/electriceel/other",
        "https://eel.example.com:8443/electriceel/callback",
        "http://eel.example.com/electriceel/callback",
        "https://eel.example.com.evil.com/electriceel/callback",
        "about:blank",
        "",
    ])
        assert.equal(login.isRedirect(url, redirect), false, url);
    // A bare host, with or without the slash the browser adds.
    assert.equal(login.isRedirect("https://eel.example.com/?code=1", "https://eel.example.com"), true);
    assert.equal(login.isRedirect("https://eel.example.com?code=1", "https://eel.example.com/"), true);
});

test("the web view is declared: Sailjail's permission and the packages", () => {
    assert.match(desktop, /^Permissions=.*\bWebView\b/m);
    assert.match(spec, /^Requires:\s+sailfish-components-webview-qt5$/m);
});
