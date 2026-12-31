// The pairing page: the key it shows, and the configuration after pairing.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const vm = require("node:vm");

const { pairingSource } = require("./qml_sources.cjs");

test("PairingPage lists the keys on the Keys page, readable", () => {
    // The raw list-keys JSON is gone: the button opens KeysPage, which reads
    // the reply (CommandResult.keys) and names and removes keys. The page
    // runs no list-keys of its own, so a VIN change leaves no reply behind.
    const listButton = pairingSource.match(/text: qsTr\("List Enrolled Keys"\)([\s\S]*?)\n            \}/);
    assert.ok(listButton, "List Enrolled Keys button must be discoverable");
    assert.match(listButton[1], /pageStack\.push\(Qt\.resolvedUrl\("KeysPage\.qml"\)/);
    assert.doesNotMatch(pairingSource, /"list-keys"/);
});

test("PairingPage shows the configured key instead of a cached PEM", () => {
    // Bug (original): onConfigLoaded only assigned the PEM when hasKey was
    // true, so a deleted key stayed visible and kept Pair enabled. The PEM
    // now comes from TeslaClient.publicKeyPem, which configload_test.cpp
    // verifies is cleared for has_key=false; the page must bind to it.
    assert.match(pairingSource, /property string publicKeyPem:\s*teslaClient \? teslaClient\.publicKeyPem/);
    assert.doesNotMatch(pairingSource, /page\.publicKeyPem\s*=/, "PairingPage must not cache its own PEM copy");
});
