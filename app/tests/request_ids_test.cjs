// Request IDs: each page's replies are its own.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const vm = require("node:vm");
const { loadFunctions } = require("./qml_helpers.cjs");
const { navigationSource } = require("./qml_sources.cjs");

test("a destination is sent with the request ID the client gives", () => {
    // Unique IDs are TeslaClient::newRequestId's (configload_test.cpp checks
    // two in the same millisecond differ): the page must use the one it
    // gets, for its prefix and car, not make its own.
    const given = [];
    const sent = [];
    const context = vm.createContext({
        page: { requestSeq: 0, navSeq: 0, sending: false, vin: "VIN" },
        destField: { text: "Destination" },
        teslaClient: {
            newRequestId: (prefix, vin) => {
                const id = `given-${given.length}`;
                given.push({ id, prefix, vin });
                return id;
            },
            runCommand: (id) => sent.push(id),
            shareDestination: (id) => sent.push(id),
        },
    });
    loadFunctions(navigationSource, ["send"], context);
    context.send();
    assert.equal(given.length, 1);
    assert.deepEqual(sent, [given[0].id]);
    assert.equal(given[0].vin, "VIN");
});
