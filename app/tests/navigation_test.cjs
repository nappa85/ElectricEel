// The navigation page: previews and shares, and their replies.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const vm = require("node:vm");
const { loadFunctions, runHandler, runRootHandler } = require("./qml_helpers.cjs");
const { source, navigationSource } = require("./qml_sources.cjs");

test("a share arriving during a send keeps that send's answer, naming its destination", () => {
    // A second share while one is being sent: the first one's answer (a
    // failure, maybe) is still shown, and says which destination it was
    // for, so it never passes for the new one's.
    const page = {
        navSeq: 0, previewing: false, sending: true,
        pendingPreviewId: "", pendingSendId: "nav:send#1:VIN-A", sentText: "Old place",
        resultText: "", previewText: "old preview",
    };
    const destField = { text: "Old place" };
    const context = vm.createContext({
        page, destField,
        qsTr: (s) => s,
        teslaClient: { previewDestination: () => {}, shareDestination: () => {} },
    });
    vm.runInContext(`String.prototype.arg = function (v) { return this.replace("%1", v); };`, context);
    loadFunctions(navigationSource, ["preview", "setSharedText", "send"], context);
    context.setSharedText("New destination");
    assert.equal(page.pendingSendId, "nav:send#1:VIN-A", "the send under way was dropped");
    Object.assign(context, { requestId: "nav:send#1:VIN-A", ok: false, output: "", errorMessage: "car asleep" });
    runHandler(navigationSource, "onShareFinished", context);
    assert.equal(page.resultText, 'Send failed: "Old place": car asleep');
    assert.equal(page.sending, false);
});

test("NavigationPage successful share with empty output still confirms", () => {
    // Bug: onShareFinished does `ok ? output : ...` with no || "OK" fallback
    // (CategoryPage has `stdOut.length ? stdOut : "OK"`). An empty-output
    // success sets resultText="" which hides the label (visible: length>0),
    // so the user gets no confirmation. Desired: non-empty confirmation.
    const page = { pendingSendId: "id-1", sending: true, resultText: "", sentText: "here" };
    const context = vm.createContext({
        page, requestId: "id-1", ok: true, output: "", errorMessage: "", destField: { text: "here" },
        qsTr: (s) => s,
    });
    runHandler(navigationSource, "onShareFinished", context);
    assert.equal(page.sending, false);
    assert.ok(
        page.resultText.length > 0,
        "empty-output success left resultText empty; confirmation label stays hidden",
    );
});

test("a replacement share ignores the old preview and double send preserves correlation", () => {
    const requests = [];
    const page = {
        navSeq: 0, previewing: false, sending: false,
        pendingPreviewId: "", pendingSendId: "", resultText: "", previewText: "",
    };
    const context = vm.createContext({
        page, destField: { text: "" }, qsTr: (text) => text,
        teslaClient: {
            previewDestination: (id, text) => requests.push({ op: "preview", id, text }),
            shareDestination: (id, text) => requests.push({ op: "send", id, text }),
        },
    });
    loadFunctions(navigationSource, ["preview", "setSharedText", "send"], context);
    page.setSharedText("Old destination");
    const oldId = page.pendingPreviewId;
    page.setSharedText("New destination");
    assert.notEqual(page.pendingPreviewId, oldId);
    assert.equal(requests[1].text, "New destination");
    context.requestId = oldId;
    context.ok = false;
    runHandler(navigationSource, "onDestinationPreviewed", context);
    assert.equal(page.previewing, true);
    assert.equal(page.previewText, "Checking...");
    page.send();
    const sendId = page.pendingSendId;
    page.send();
    assert.equal(page.pendingSendId, sendId);
    assert.equal(requests.filter((request) => request.op === "send").length, 1);
});

test("NavigationPage scopes preview/send correlation to the VIN", () => {
    // Same VIN race as CategoryPage for previewDestination/shareDestination:
    // Rust executes against global config at execution time, so a preview
    // started on VIN A that completes after a switch to VIN B must be ignored.
    // Desired: pending IDs embed the VIN active at submit time.
    const page = {
        navSeq: 0, previewing: false, sending: false,
        pendingPreviewId: "", pendingSendId: "", resultText: "", previewText: "",
        vin: "VIN-A",
    };
    const context = vm.createContext({
        page,
        destField: { text: "Berlin" },
        Date: { now: () => 12345 },
        Math: { random: () => 0.42 },
        qsTr: (s) => s,
        teslaClient: {
            previewDestination: () => {},
            shareDestination: () => {},
        },
    });
    loadFunctions(navigationSource, ["preview", "send"], context);
    context.preview();
    context.send();
    assert.match(page.pendingPreviewId, /VIN-A/, `pendingPreviewId ${JSON.stringify(page.pendingPreviewId)} carries no VIN`);
    assert.match(page.pendingSendId, /VIN-A/, `pendingSendId ${JSON.stringify(page.pendingSendId)} carries no VIN`);
});

test("a VIN change drops the send's reply, not the preview's", () => {
    // A send was for the car before; a preview is of the text, and the
    // first configuration (empty VIN to the car's) would drop it.
    const qml = source("pages/NavigationPage.qml");
    const page = { vin: "VIN-B", pendingPreviewId: "preview:VIN-A", pendingSendId: "send:VIN-A", previewing: true, sending: true, previewText: "Checking...", resultText: "old", sentText: "Duomo" };
    const context = vm.createContext({ page, qsTr: (s) => s, requestId: "send:VIN-A", ok: true, output: "", errorMessage: "" });
    runRootHandler(qml, "onVinChanged", context);
    runHandler(qml, "onShareFinished", context);
    assert.equal(page.pendingSendId, "");
    assert.equal(page.sending, false);
    assert.equal(page.resultText, "", "the send's reply for the car before was shown");
    assert.equal(page.pendingPreviewId, "preview:VIN-A");
    assert.equal(page.previewing, true);
});

test("editing the destination drops the preview of the text before", () => {
    // The old preview stayed under the new text, as if it were its own.
    const handler = navigationSource.match(/onTextChanged:\s*\{([\s\S]*?)\n                \}/);
    assert.ok(handler, "the destination field's text handler must be discoverable");
    const page = { previewText: "Address: Via Roma 1", pendingPreviewId: "nav:preview:1", previewing: true };
    vm.runInContext(handler[1], vm.createContext({ page }));
    assert.equal(page.previewText, "");
    assert.equal(page.pendingPreviewId, "", "the preview pending would be shown for the new text");
    assert.equal(page.previewing, false);
});
