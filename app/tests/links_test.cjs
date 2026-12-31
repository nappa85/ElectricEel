const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const { loadLibrary } = require("./qml_helpers.cjs");

const links = loadLibrary("Links.js");
const desktop = fs.readFileSync(path.join(__dirname, "../harbour-electric-eel.desktop"), "utf8");
const receiver = fs.readFileSync(path.join(__dirname, "../src/linkreceiver.cpp"), "utf8");
const receiverHeader = fs.readFileSync(path.join(__dirname, "../src/linkreceiver.h"), "utf8");

test("an app-key link names its domain", () => {
    for (const [url, domain] of [
        ["https://tesla.com/_ak/example.com", "example.com"],
        ["https://www.tesla.com/_ak/My-HA.DuckDNS.org", "my-ha.duckdns.org"],
        ["https://tesla.com/_ak/example.com?utm=x", "example.com"],
        ["https://tesla.com/_ak/example.com/", "example.com"],
        ["  https://tesla.com/_ak/example.com  ", "example.com"],
    ])
        assert.equal(links.appKeyDomain(url), domain, url);
    for (const url of ["https://tesla.com/_ak/", "https://tesla.com/model3", "https://evil.com/tesla.com/_ak/x.com",
                       "https://tesla.com.evil.com/_ak/x.com"])
        assert.equal(links.appKeyDomain(url), "", url);
});

test("links go to the app-key page, the browser or the navigation page", () => {
    assert.equal(links.route("https://tesla.com/_ak/example.com"), "appKey");
    assert.equal(links.route("https://www.tesla.com/model3"), "browser");
    assert.equal(links.route("https://tesla.com"), "browser");
    for (const url of ["https://maps.app.goo.gl/abc", "https://maps.google.com/?q=45.5,9.2", "geo:45.5,9.2",
                       "https://www.openstreetmap.org/#map=15/45.5/9.2", "https://maps.apple.com/?daddr=Milano"])
        assert.equal(links.route(url), "navigation", url);
});

test("a link opened twice shows its page again", () => {
    const stack = (pages) => ({
        pages,
        popped: null,
        get currentPage() { return this.pages[this.pages.length - 1]; },
        find(matches) { return this.pages.slice().reverse().find(matches) || null; },
        pop(page) { this.popped = page; this.pages = this.pages.slice(0, this.pages.indexOf(page) + 1); },
    });
    const appKey = { objectName: "appKeyPage", domain: "example.com" };
    const isIt = (domain) => (page) => page.objectName === "appKeyPage" && page.domain === domain;
    // Under another page: popped to.
    const below = stack([{ objectName: "first" }, appKey, { objectName: "keys" }]);
    assert.equal(links.showOpen(below, isIt("example.com")), appKey);
    assert.equal(below.currentPage, appKey);
    // On top already: nothing popped.
    const top = stack([{ objectName: "first" }, appKey]);
    assert.equal(links.showOpen(top, isIt("example.com")), appKey);
    assert.equal(top.popped, null);
    // Another domain's: none, so a page of its own is pushed.
    assert.equal(links.showOpen(top, isIt("other.org")), null);
});

test("the desktop entry hands links to the object the app registers", () => {
    const field = (name) => (desktop.match(new RegExp(`^${name}=(.*)$`, "m")) || [])[1];
    assert.equal(field("X-Maemo-Service"), "org.electriceel.harbour-electric-eel");
    // The bus name Sailjail activates: OrganizationName.ApplicationName.
    assert.equal(field("X-Maemo-Service"), `${field("OrganizationName")}.${field("ApplicationName")}`);
    assert.equal(field("X-Maemo-Object-Path"), "/org/electriceel/Link");
    assert.match(receiver, /QStringLiteral\("\/org\/electriceel\/Link"\)/);
    assert.equal(field("X-Maemo-Method"), "org.electriceel.Link1.openUrl");
    assert.match(receiverHeader, /Q_CLASSINFO\("D-Bus Interface", "org\.electriceel\.Link1"\)/);
    assert.match(receiverHeader, /Q_SCRIPTABLE void openUrl\(const QStringList &urls\)/);
    // No arguments: Sailfish Secrets identifies the app by its command line.
    // The bare name: the Harbour validator refuses a path or more arguments.
    assert.equal(field("ExecDBus"), "harbour-electric-eel");
    assert.equal(field("Exec"), "harbour-electric-eel");
    const types = field("MimeType").split(";").filter(Boolean);
    assert.ok(types.includes("x-url-handler/tesla.com"));
    assert.ok(types.includes("x-url-handler/www.tesla.com"));
    assert.ok(types.includes("x-scheme-handler/geo"));
    // Never a general host: every one of its links would offer ElectricEel.
    for (const host of ["www.google.com", "google.com", "goo.gl"])
        assert.ok(!types.includes(`x-url-handler/${host}`), host);
    for (const type of types)
        assert.match(type, /^(x-url-handler\/[a-z0-9.-]+|x-scheme-handler\/geo)$/, type);
});
