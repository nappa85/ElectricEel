const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");

// The phone runs Qt 5.6 (the Sailfish SDK's 5.6.3), CI's QML engine 5.15:
// what came after 5.6 passes CI and fails on the phone. Its JavaScript is
// ES5 (ES6+ came with Qt 5.12).
const qmlRoot = path.join(__dirname, "../qml");

function files(dir) {
    return fs.readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
        const full = path.join(dir, entry.name);
        if (entry.isDirectory()) return files(full);
        return /\.(qml|js)$/.test(entry.name) ? [full] : [];
    });
}

// Code without comments or string contents, near enough for these checks.
function code(text) {
    return text
        .replace(/\/\*[\s\S]*?\*\//g, "")
        .replace(/"(?:[^"\\\n]|\\.)*"|'(?:[^'\\\n]|\\.)*'/g, '""')
        .replace(/\/\/.*$/gm, "");
}

const NEWER = [
    [/\bQt\.callLater\b/, "Qt.callLater (Qt 5.8): use a Timer with interval 0"],
    [/^import QtQuick 2\.(?:[7-9]|\d\d)\b/m, "QtQuick past 2.6 (Qt 5.7+)"],
    [/^import QtQml 2\.(?:[3-9]|\d\d)\b/m, "QtQml past 2.2 (Qt 5.7+)"],
    [/=>/, "an arrow function (ES6: Qt 5.12)"],
    [/`/, "a template literal (ES6: Qt 5.12)"],
    [/(?:^|[;{(\s])(?:let|const)\s+[A-Za-z_$]/m, "let/const (ES6: Qt 5.12)"],
];

test("the QML and JavaScript use nothing newer than Qt 5.6", () => {
    const found = [];
    for (const file of files(qmlRoot)) {
        const text = code(fs.readFileSync(file, "utf8"));
        for (const [pattern, what] of NEWER)
            if (pattern.test(text)) found.push(`${path.relative(qmlRoot, file)}: ${what}`);
    }
    assert.deepEqual(found, []);
});

test("the check finds what it looks for", () => {
    const text = code('Qt.callLater(f)\nvar s = "a => b" // c => d\nconst x = 1');
    const hits = NEWER.filter(([pattern]) => pattern.test(text)).map(([, what]) => what);
    assert.equal(hits.length, 2, hits.join("; "));
});
