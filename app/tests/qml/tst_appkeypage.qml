import QtQuick 2.0
import QtTest 1.0
import "../../qml/pages"

// AppKeyPage: what it asks for and what it adds to the car for an app's
// tesla.com/_ak/<domain> link.
TestCase {
    id: test
    name: "AppKeyPage"
    width: 540
    height: 960
    when: windowShown

    QtObject {
        id: client
        property string vin: "VIN"
        property var fetches: []
        property var commands: []
        property var names: []
        property var keyNames: ({})
        signal appKeyFetched(string requestId, bool ok, string key, string errorMessage)
        signal commandFinished(string requestId, bool ok, string stdOut, string stdErr, int exitCode)
        signal commandError(string requestId, string message)
        function newRequestId(prefix, vin) { return prefix + ":" + (fetches.length + commands.length) }
        function fetchAppKey(requestId, domain) { fetches = fetches.concat([{ id: requestId, domain: domain }]) }
        function setKeyName(publicKey, name) { names = names.concat([{ key: publicKey, name: name }]) }
        signal settingNotSaved(string setting, string errorMessage)
        signal settingSaved(string setting)
        function runCommand(requestId, cmd, args, refresh, keyName) {
            commands = commands.concat([{ id: requestId, cmd: cmd, args: args, keyName: keyName }])
        }
    }

    Component {
        id: pageComponent
        AppKeyPage {}
    }

    property string point: "04" + new Array(129).join("a")

    function init() {
        client.fetches = []
        client.commands = []
        client.names = []
        client.keyNames = {}
    }

    function find(item, test) {
        for (var i = 0; i < item.children.length; i++) {
            var child = item.children[i]
            if (test(child))
                return child
            var found = find(child, test)
            if (found)
                return found
        }
        return null
    }

    // As KeysPage's: Silica's Page.status must not be hidden.
    function test_the_page_keeps_silicas_status() {
        var page = createTemporaryObject(pageComponent, test, { teslaClient: client, domain: "example.com" })
        compare(typeof page.status, "number")
    }

    function test_the_published_key_is_added_as_tesla_adds_it() {
        var page = createTemporaryObject(pageComponent, test, { teslaClient: client, domain: "example.com" })
        compare(client.fetches.length, 1)
        compare(client.fetches[0].domain, "example.com")
        client.appKeyFetched(client.fetches[0].id, true, point, "")
        compare(page.key, point)
        var keyItem = find(page, function(c) { return c.label === "Key" })
        compare(keyItem.value, "aaaaaaaa…aaaa")
        page.add()
        compare(client.commands.length, 1)
        compare(client.commands[0].cmd, "add-key")
        compare(client.commands[0].args, [point, "fm", "unknown"])
        // The car keeps no names: the Keys page shows it by its domain.
        // The name goes with the add (named by the core once the car has
        // it), so leaving the page before it ends loses nothing.
        compare(client.commands[0].keyName, "example.com")
        client.commandFinished(client.commands[0].id, true, "", "", 0)
        verify(page.added)
        verify(page.statusOk)
        compare(client.names.length, 0)
        // Its name not saved: said.
        client.settingNotSaved("set_key_name", "disk full")
        verify(!page.statusOk)
        verify(page.message.indexOf("disk full") >= 0, page.message)
        // Another key's name saved since (the Keys page's) says nothing of
        // this one's: the failure stays said.
        client.settingSaved("set_key_name")
        verify(!page.statusOk, "said added after another key's rename")
        verify(page.message.indexOf("disk full") >= 0, page.message)
    }

    // Added to the car before: another car's page does not say it added.
    function test_another_car_is_not_said_to_have_the_key() {
        var page = createTemporaryObject(pageComponent, test, { teslaClient: client, domain: "example.com" })
        client.appKeyFetched(client.fetches[0].id, true, point, "")
        page.add()
        client.commandFinished(client.commands[0].id, true, "", "", 0)
        verify(page.added)
        client.vin = "OTHER"
        verify(!page.added)
        compare(page.message, "")
        client.vin = "VIN"
    }

    // Added again, a key keeps the name the user gave it.
    function test_a_key_added_again_keeps_its_name() {
        client.keyNames = (function() { var n = {}; n[point] = "Garage HA"; return n })()
        var page = createTemporaryObject(pageComponent, test, { teslaClient: client, domain: "example.com" })
        client.appKeyFetched(client.fetches[0].id, true, point, "")
        page.add()
        compare(client.commands[0].keyName, "")
        client.commandFinished(client.commands[0].id, true, "", "", 0)
        verify(page.added)
        compare(client.names.length, 0)
    }

    // A domain longer than a key name may be is cut to fit, not dropped.
    function test_a_long_domain_names_the_key_cut_to_fit() {
        var domain = new Array(8).join("abcdefghi.") + "example.com"
        var page = createTemporaryObject(pageComponent, test, { teslaClient: client, domain: domain })
        client.appKeyFetched(client.fetches[0].id, true, point, "")
        page.add()
        compare(client.commands[0].keyName.length, 64)
        compare(client.commands[0].keyName, domain.slice(0, 63) + "…")
    }

    function test_a_key_that_could_not_be_read_adds_nothing() {
        var page = createTemporaryObject(pageComponent, test, { teslaClient: client, domain: "example.com" })
        client.appKeyFetched(client.fetches[0].id, false, "", "404 Not Found")
        compare(page.key, "")
        verify(!page.statusOk)
        verify(page.message.indexOf("404 Not Found") >= 0, page.message)
        // Its button reads the key again instead.
        find(page, function(c) { return c.text === "Try again" }).clicked()
        compare(client.fetches.length, 2)
        compare(client.commands.length, 0)
    }

    function test_an_answer_for_another_request_is_ignored() {
        var page = createTemporaryObject(pageComponent, test, { teslaClient: client, domain: "example.com" })
        client.appKeyFetched("someone-else", true, point, "")
        compare(page.key, "")
    }
}
