const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");

// The Label whose `text` binding starts with `start`, as source.
function label(file, start) {
    const source = fs.readFileSync(path.join(__dirname, "../qml", file.includes("/") ? file : `pages/${file}`), "utf8");
    const at = source.indexOf(start);
    assert.ok(at >= 0, `${file}: no ${start}`);
    const open = source.lastIndexOf("Label {", at);
    return source.slice(open, at);
}

test("names the user gave are shown as text, never as markup", () => {
    // "<b>Car</b>" or an unclosed tag would render, or hide the rest.
    for (const [file, start] of [
        ["KeysPage.qml", "text: item.name.length > 0 ? item.name"],
        ["KeysPage.qml", "text: item.name.length > 0\n"],
        ["SchedulesPage.qml", "text: [modelData.once"],
        ["FirstPage.qml", "text: page.vehicleName.length > 0 ? page.vehicleName"],
    ]) {
        assert.match(label(file, start), /textFormat: Text\.PlainText/, `${file}: ${start}`);
    }
});

test("what the backend says is shown as text, never as markup", () => {
    // A configuration error or the phone key's status may quote a file, a
    // server or BlueZ: "<" in it would render, or hide the rest.
    for (const [file, start] of [
        ["components/ConfigErrorBanner.qml", "text: banner.client ? banner.client.configError"],
        ["PairingPage.qml", "text: teslaClient.phoneKeyStatus.length > 0"],
    ]) {
        assert.match(label(file, start), /textFormat: Text\.PlainText/, `${file}: ${start}`);
    }
});
