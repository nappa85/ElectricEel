import QtQuick 2.0
import QtTest 1.0
import "../../qml/pages"

// KeysPage: the names ElectricEel keeps for the car's keys (the car keeps
// none), and when it saves or drops them.
TestCase {
    id: test
    name: "KeysPage"
    width: 540
    height: 960
    when: windowShown

    QtObject {
        id: client
        property string vin: "VIN"
        property string publicKeyPem: ""
        property var keyNames: ({})
        property var commands: []
        property var names: []
        signal commandFinished(string requestId, bool ok, string stdOut, string stdErr, int exitCode)
        signal commandError(string requestId, string message)
        function newRequestId(prefix, vin) { return prefix + ":" + commands.length }
        function runCommand(requestId, cmd, args, refresh) {
            commands = commands.concat([{ id: requestId, cmd: cmd, args: args }])
        }
        function setKeyName(publicKey, name) { names = names.concat([{ key: publicKey, name: name }]) }
    }

    Component {
        id: pageComponent
        KeysPage {}
    }

    // Two keys: points 04 11.. and 04 22.., as list-keys gives them.
    function point(value) {
        var s = String.fromCharCode(4)
        for (var i = 0; i < 64; i++)
            s += String.fromCharCode(value)
        return s
    }
    function pointHex(value) {
        return "04" + new Array(65).join(value.toString(16))
    }
    function listKeys() {
        return JSON.stringify([
            { publicKey: { PublicKeyRaw: Qt.btoa(point(0x11)) }, slot: 1, keyRole: "ROLE_OWNER",
              metadataForKey: { keyFormFactor: "KEY_FORM_FACTOR_CLOUD_KEY" } },
            { publicKey: { PublicKeyRaw: Qt.btoa(point(0x22)) }, slot: 2, keyRole: "ROLE_DRIVER",
              metadataForKey: { keyFormFactor: "KEY_FORM_FACTOR_NFC_CARD" } }
        ])
    }

    function init() {
        client.commands = []
        client.names = []
        client.keyNames = {}
    }

    function texts(item, out) {
        for (var i = 0; i < item.children.length; i++) {
            var child = item.children[i]
            if (typeof child.text === "string" && child.text.length > 0)
                out.push(child.text)
            texts(child, out)
        }
        return out
    }

    function loaded() {
        var page = createTemporaryObject(pageComponent, test, { teslaClient: client, width: 540, height: 960 })
        compare(client.commands[0].cmd, "list-keys")
        client.commandFinished(client.commands[0].id, true, listKeys(), "", 0)
        compare(page.keys.length, 2)
        return page
    }

    function test_a_named_key_shows_its_name_the_others_their_kind() {
        client.keyNames = (function() { var n = {}; n[pointHex(0x11)] = "Home Assistant"; return n })()
        var page = loaded()
        var list = findChild(page, "keyList")
        verify(list, "no list")
        tryCompare(list, "count", 2)
        list.forceLayout()
        wait(10)
        var shown = texts(list.contentItem, []).join("\n")
        verify(shown.indexOf("Home Assistant") >= 0, shown)
        // The unnamed card reads by role and type, as before.
        verify(shown.indexOf("Driver · Key card") >= 0, shown)
    }

    function test_a_name_given_when_adding_is_saved_once_the_car_has_the_key() {
        var page = loaded()
        page.pendingKey = "/home/user/Downloads/tablet.pem"
        page.pendingName = "Garage tablet"
        page.run("add-key", ["/home/user/Downloads/tablet.pem", "owner", "cloud_key"])
        compare(client.names.length, 0)
        client.commandFinished(client.commands[1].id, true, "", "", 0)
        compare(client.names, [{ key: "/home/user/Downloads/tablet.pem", name: "Garage tablet" }])
        compare(client.commands[2].cmd, "list-keys")
    }

    function test_a_key_the_car_refused_gets_no_name() {
        var page = loaded()
        page.pendingKey = "/home/user/Downloads/tablet.pem"
        page.pendingName = "Garage tablet"
        page.run("add-key", ["/home/user/Downloads/tablet.pem", "owner", "cloud_key"])
        client.commandFinished(client.commands[1].id, false, "", "not an owner", 1)
        compare(client.names.length, 0)
        compare(page.pendingName, "")
    }
}
