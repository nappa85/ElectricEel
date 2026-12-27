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
        signal appKeyFetched(string requestId, bool ok, string key, string errorMessage)
        signal commandFinished(string requestId, bool ok, string stdOut, string stdErr, int exitCode)
        signal commandError(string requestId, string message)
        function newRequestId(prefix, vin) { return prefix + ":" + (fetches.length + commands.length) }
        function fetchAppKey(requestId, domain) { fetches = fetches.concat([{ id: requestId, domain: domain }]) }
        function runCommand(requestId, cmd, args, refresh) {
            commands = commands.concat([{ id: requestId, cmd: cmd, args: args }])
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

    function test_the_published_key_is_added_as_a_cloud_key() {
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
        compare(client.commands[0].args, [point, "owner", "cloud_key"])
        client.commandFinished(client.commands[0].id, true, "", "", 0)
        verify(page.added)
        verify(page.statusOk)
    }

    function test_the_driver_role_can_be_chosen() {
        var page = createTemporaryObject(pageComponent, test, { teslaClient: client, domain: "example.com" })
        client.appKeyFetched(client.fetches[0].id, true, point, "")
        find(page, function(c) { return c.label === "Role" }).currentIndex = 1
        page.add()
        compare(client.commands[0].args, [point, "driver", "cloud_key"])
    }

    function test_a_key_that_could_not_be_read_adds_nothing() {
        var page = createTemporaryObject(pageComponent, test, { teslaClient: client, domain: "example.com" })
        client.appKeyFetched(client.fetches[0].id, false, "", "404 Not Found")
        compare(page.key, "")
        verify(!page.statusOk)
        verify(page.status.indexOf("404 Not Found") >= 0, page.status)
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
