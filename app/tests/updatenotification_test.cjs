const assert = require("node:assert/strict");
const test = require("node:test");
const fs = require("node:fs");
const path = require("node:path");

const source = fs.readFileSync(path.join(__dirname, "../qml/UpdateNotification.qml"), "utf8");

// Any session process can call the app's D-Bus methods. With no arguments
// they can only act on the release Rust reported: no other URL is opened,
// no other version skipped.
test("the update notification's D-Bus methods take no arguments", () => {
    const xml = source.match(/xml: ('<interface[\s\S]*?'<\/interface>')/);
    assert.ok(xml, "the adaptor's interface");
    assert.doesNotMatch(xml[1], /<arg/);
    for (const method of ["openRelease", "skipVersion", "stopChecking"]) {
        assert.match(xml[1], new RegExp(`<method name="${method}"/>`));
        assert.match(source, new RegExp(`function ${method}\\(\\) \\{`));
    }
    const opened = [...source.matchAll(/Qt\.openUrlExternally\(([^)]*)\)/g)].map((m) => m[1]);
    assert.deepEqual(opened, ["root.url"]);
    assert.match(source, /root\.client\.skipUpdate\(root\.version\)/);
});

test("every notification action calls a method the adaptor serves", () => {
    const called = [...source.matchAll(/method: "(\w+)"/g)].map((m) => m[1]);
    assert.deepEqual(called, ["openRelease", "skipVersion", "stopChecking"]);
});
