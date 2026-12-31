// QML handlers of TeslaClient's signals get the signal's arguments by the
// parameter names in teslaclient.h. A name renamed there (or misspelt in a
// handler) resolves to nothing, and would break only on the phone. The QML
// tests' stand-in clients must declare the same names, or they test
// handlers against arguments the app never passes.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");

const root = path.join(__dirname, "..");

/// Each signal of teslaclient.h with its parameter names, in order.
function headerSignals() {
    const header = fs.readFileSync(path.join(root, "src/teslaclient.h"), "utf8");
    const block = header.split(/^signals:/m)[1].split(/^(private|public|protected)\b/m)[0];
    const signals = new Map();
    for (const match of block.replace(/\/\/[^\n]*/g, "").matchAll(/void\s+(\w+)\s*\(([^)]*)\)\s*;/g)) {
        const params = match[2].split(",").map((p) => p.trim()).filter(Boolean)
            .map((p) => p.match(/(\w+)\s*$/)[1]);
        signals.set(match[1], params);
    }
    return signals;
}

function qmlFiles(dir) {
    return fs.readdirSync(dir, { withFileTypes: true }).flatMap((entry) => {
        const full = path.join(dir, entry.name);
        if (entry.isDirectory()) return qmlFiles(full);
        return entry.name.endsWith(".qml") ? [full] : [];
    });
}

/// The text from `open` (an opening brace) to its closing brace.
function braced(text, open) {
    let depth = 0;
    for (let i = open; i < text.length; i++) {
        if (text[i] === "{") depth++;
        else if (text[i] === "}" && --depth === 0) return text.slice(open, i + 1);
    }
    throw new Error("unbalanced braces");
}

/// The Connections blocks whose target is the client.
function clientConnections(source) {
    const blocks = [];
    for (const match of source.matchAll(/Connections\s*\{/g)) {
        const block = braced(source, match.index + match[0].length - 1);
        if (/target:\s*[\w.]*(teslaClient|client)\b/.test(block)) blocks.push(block);
    }
    return blocks;
}

/// Each `onSignal:` handler's body in `block` (a braced body or one line).
function handlers(block) {
    const found = [];
    for (const match of block.matchAll(/\n\s*on([A-Z]\w*):\s*/g)) {
        const start = match.index + match[0].length;
        const body = block[start] === "{" ? braced(block, start) : block.slice(start).split("\n")[0];
        found.push({ signal: match[1][0].toLowerCase() + match[1].slice(1), body });
    }
    return found;
}

const KEYWORDS = new Set(("var let const if else return function for while do break continue new "
    + "typeof instanceof in of true false null undefined this try catch finally throw switch case "
    + "default delete void").split(" "));
const GLOBALS = new Set(("qsTr qsTranslate Qt console JSON Math String Number Boolean Date Object "
    + "Array parseInt parseFloat isNaN Theme pageStack Error RegExp encodeURIComponent "
    + "decodeURIComponent").split(" "));

/// The names a handler in `source` may use besides the signal's
/// arguments: the file's ids, properties, functions, signals and
/// imported libraries.
function inScope(source) {
    const names = new Set();
    const add = (regex) => { for (const m of source.matchAll(regex)) names.add(m[1]); };
    add(/\bid:\s*(\w+)/g);
    add(/\bproperty\s+[\w<>.]+\s+(\w+)/g);
    add(/\bfunction\s+(\w+)/g);
    add(/\bsignal\s+(\w+)/g);
    add(/\bimport\s+"[^"]+"\s+as\s+(\w+)/g);
    add(/\bimport\s+[\w.]+\s+[\d.]+\s+as\s+(\w+)/g);
    return names;
}

/// Identifiers the body reads freely: not a member (`.x`), not an object
/// key (`x:` in a literal), not a local, not in strings or comments.
function freeNames(body) {
    const code = body
        .replace(/\/\/[^\n]*/g, "")
        .replace(/"(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*'/g, '""');
    const locals = new Set();
    for (const m of code.matchAll(/\b(?:var|let|const)\s+(\w+)/g)) locals.add(m[1]);
    for (const m of code.matchAll(/function\s*\w*\s*\(([^)]*)\)/g))
        m[1].split(",").map((p) => p.trim()).filter(Boolean).forEach((p) => locals.add(p));
    const names = new Set();
    for (const m of code.matchAll(/(^|[^.\w$])([A-Za-z_$][\w$]*)\b(\s*:(?!:))?/g)) {
        const [, , name, key] = m;
        if (key || locals.has(name) || KEYWORDS.has(name) || GLOBALS.has(name)) continue;
        names.add(name);
    }
    return names;
}

test("client signal handlers use only the signal's parameter names", () => {
    const signals = headerSignals();
    assert.ok(signals.get("commandFinished")?.includes("stdOut"), "header signals not read");
    const problems = [];
    let checked = 0;
    for (const file of qmlFiles(path.join(root, "qml"))) {
        const source = fs.readFileSync(file, "utf8");
        const scope = inScope(source);
        for (const block of clientConnections(source)) {
            for (const { signal, body } of handlers(block)) {
                const params = signals.get(signal);
                if (!params) {
                    // A property's change signal has no arguments to name.
                    if (!signal.endsWith("Changed"))
                        problems.push(`${path.relative(root, file)}: on${signal} is no signal of TeslaClient`);
                    continue;
                }
                checked++;
                for (const name of freeNames(body)) {
                    if (!params.includes(name) && !scope.has(name))
                        problems.push(`${path.relative(root, file)}: ${signal} handler reads '${name}', `
                            + `not one of (${params.join(", ")})`);
                }
            }
        }
    }
    assert.ok(checked > 20, `only ${checked} handlers found`);
    assert.deepEqual(problems, []);
});

test("the QML tests' stand-in clients declare the header's parameter names", () => {
    const signals = headerSignals();
    const problems = [];
    for (const file of qmlFiles(path.join(root, "tests/qml")).filter((f) => !f.includes("stubs"))) {
        const source = fs.readFileSync(file, "utf8");
        for (const m of source.matchAll(/\bsignal\s+(\w+)\s*\(([^)]*)\)/g)) {
            const params = signals.get(m[1]);
            if (!params) continue;
            const declared = m[2].split(",").map((p) => p.trim()).filter(Boolean)
                .map((p) => p.split(/\s+/).pop());
            // A stand-in may leave out trailing arguments its page ignores.
            if (declared.some((name, i) => name !== params[i]))
                problems.push(`${path.relative(root, file)}: ${m[1]}(${declared.join(", ")}) `
                    + `but teslaclient.h has (${params.join(", ")})`);
        }
    }
    assert.deepEqual(problems, []);
});
