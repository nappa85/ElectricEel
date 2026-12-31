// The app's QML and JS sources the tests run, and the helpers several
// subject files share: read once, named alike everywhere.
const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const vm = require("node:vm");

const qmlRoot = path.join(__dirname, "../qml");
const read = (rel) => fs.readFileSync(path.join(qmlRoot, rel), "utf8");
// `source("pages/X.qml")`: a source by its path under qml/.
const source = read;

const firstPageSource = read("pages/FirstPage.qml");
const categorySource = read("pages/CategoryPage.qml");
const settingsSource = read("pages/SettingsPage.qml");
const navigationSource = read("pages/NavigationPage.qml");
const pairingSource = read("pages/PairingPage.qml");
const dialogSource = read("pages/ArgumentDialog.qml");
const coverSource = read("cover/CoverPage.qml");
const vehicleStateSource = read("js/VehicleState.js");
const catalogSource = read("js/CommandCatalog.js");
const coverActionsSource = read("js/CoverActions.js");

// A `.pragma library` source run in a context of its own.
function library(code, extra = {}) {
    const context = vm.createContext({ qsTr: (s) => s, console, Date, Math, ...extra });
    vm.runInContext(code.replace(/^\.pragma library\s*$/m, ""), context);
    return context;
}
const loadVehicleState = (extra = {}) => library(vehicleStateSource, extra);
const loadCatalog = () => library(catalogSource);

// A command of the catalog, and its argument `argName`.
function catalogArg(commandId, argName) {
    const catalog = loadCatalog();
    for (const category of catalog.CATEGORIES)
        for (const command of category.commands)
            if (command.id === commandId)
                return { command, arg: command.args.find((a) => a.name === argName) };
    throw new Error(`${commandId} not in catalog`);
}

// A page function's source, by name.
function extractFunction(code, name) {
    const re = new RegExp(`function ${name}\\([^)]*\\) \\{([\\s\\S]*?)\\n    \\}`);
    const m = code.match(re);
    assert.ok(m, `${name} must be discoverable in source`);
    return m[0];
}

// ArgumentDialog's acceptance: the command's arguments as it sends them,
// each field holding `input`'s value.
const acceptanceHandler = dialogSource.match(/onAccepted:\s*\{([\s\S]*?)\n    \}/);
assert.ok(acceptanceHandler, "ArgumentDialog acceptance handler must be discoverable");
function serialize(args, input) {
    const context = vm.createContext({ qsTr: (s) => s });
    args.forEach((arg) => { arg.__value = input[arg.name] ?? ""; });
    context.commandDef = { args };
    context.valueAt = (i) => String(args[i].__value ?? "");
    vm.runInContext(acceptanceHandler[1], context);
    return Array.from(context.values);
}

module.exports = {
    qmlRoot, read, source,
    firstPageSource, categorySource, settingsSource, navigationSource, pairingSource,
    dialogSource, coverSource, vehicleStateSource, catalogSource, coverActionsSource,
    library, loadVehicleState, loadCatalog, catalogArg, extractFunction, acceptanceHandler, serialize,
};
