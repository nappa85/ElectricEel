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
        property string publicKeyHex: ""
        property bool actionRunning: false
        property var keyNames: ({})
        property var commands: []
        property var names: []
        signal commandFinished(string requestId, bool ok, string stdOut, string stdErr, int exitCode)
        signal commandError(string requestId, string message)
        signal settingNotSaved(string setting, string errorMessage)
        signal settingSaved(string setting)
        function newRequestId(prefix, vin) { return prefix + ":" + commands.length }
        function runCommand(requestId, cmd, args, refresh, keyName) {
            commands = commands.concat([{ id: requestId, cmd: cmd, args: args, keyName: keyName }])
        }
        function setKeyName(publicKey, name) { names = names.concat([{ key: publicKey, name: name }]) }
    }

    Component {
        id: pageComponent
        KeysPage {}
    }

    // Silica's page stack: the dialog pushed, accepted at once.
    QtObject {
        id: pageStack
        property var pushed: []
        function push(url, properties) {
            pushed = pushed.concat([properties])
            return dialogComponent.createObject(test)
        }
    }
    Component {
        id: dialogComponent
        QtObject {
            property var values: ["Garage tablet"]
            signal accepted()
        }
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

    // Another car: the car before's keys are not shown as its, and its own
    // are read.
    function test_another_car_drops_the_list_and_reads_its_own() {
        var page = loaded()
        client.vin = "VIN B"
        compare(page.keys.length, 0)
        wait(50)
        compare(client.commands.length, 2)
        compare(client.commands[1].cmd, "list-keys")
        client.vin = "VIN"
    }

    // Silica's Page.status (PageStatus) runs a removal's remorse timer
    // when the page is left: a page property of that name hid it, and a
    // removal swiped away from was never sent.
    function test_the_page_keeps_silicas_status() {
        var page = loaded()
        compare(typeof page.status, "number")
    }

    function findRow(item) {
        for (var i = 0; i < item.children.length; i++) {
            var child = item.children[i]
            if (typeof child.remove === "function" && child.name !== undefined && child.menu !== null)
                return child
            var found = findRow(child)
            if (found)
                return found
        }
        return null
    }

    // A row's removal counts down on the page's remorse, not the row's:
    // the list read again after an earlier removal replaces the rows.
    function test_a_removal_counts_down_on_the_page() {
        var page = loaded()
        var row = findRow(page)
        verify(row, "a removable key row")
        row.remove()
        var popups = []
        function collect(item) {
            for (var i = 0; i < item.children.length; i++) {
                if (item.children[i].executed !== undefined)
                    popups.push(item.children[i])
                collect(item.children[i])
            }
        }
        collect(page)
        compare(popups.length, 1)
        compare(popups[0].executed, ["Removing key"])
        compare(client.commands[client.commands.length - 1].cmd, "remove-key")
    }

    // A removal refused as another command ran (the cover's, the
    // notification's, as its countdown ended) is said, and stays said: the
    // key is still on the car. Nothing changed, so nothing is read again.
    function test_a_removal_refused_as_busy_stays_said() {
        var page = loaded()
        findRow(page).remove()
        var removal = client.commands[client.commands.length - 1]
        compare(removal.cmd, "remove-key")
        client.actionRunning = true
        client.commandFinished(removal.id, false, "", "Another command is running", 75)
        verify(!page.statusOk)
        verify(page.message.indexOf("Another command") >= 0, page.message)
        compare(client.commands[client.commands.length - 1].cmd, "remove-key", "read again")
        client.actionRunning = false
        verify(page.message.indexOf("Another command") >= 0, "the refusal no longer said")
    }

    // Silica's popup takes one action at a time: a second removal while one
    // counts down would drop the first unsaid. Nothing starts meanwhile;
    // a cancelled countdown frees the page.
    function test_a_removal_counting_down_holds_the_others() {
        var page = loaded()
        var popup = null
        function find(item) {
            for (var i = 0; i < item.children.length && !popup; i++) {
                if (item.children[i].executed !== undefined)
                    popup = item.children[i]
                else
                    find(item.children[i])
            }
        }
        find(page)
        popup.deferred = true
        findRow(page).remove()
        verify(!page.idle, "another removal could start")
        popup.cancel()
        verify(page.idle)
        findRow(page).remove()
        popup.finish()
        compare(client.commands[client.commands.length - 1].cmd, "remove-key")
    }

    // A removal counting down when the car changes is dropped: sent at the
    // end of its countdown, it would remove a key of the new car.
    function test_a_removal_counting_down_is_dropped_for_another_car() {
        var page = loaded()
        var popup = null
        function find(item) {
            for (var i = 0; i < item.children.length && !popup; i++) {
                if (item.children[i].executed !== undefined)
                    popup = item.children[i]
                else
                    find(item.children[i])
            }
        }
        find(page)
        popup.deferred = true
        findRow(page).remove()
        var sent = client.commands.length
        client.vin = "VIN B"
        popup.finish()
        wait(50)
        for (var i = sent; i < client.commands.length; i++)
            verify(client.commands[i].cmd !== "remove-key", "removed on the new car")
        client.vin = "VIN"
    }

    // Two removals in quick succession (each after its remorse timer): one
    // command at a time, so the second is refused while the first runs,
    // and said; the first's answer is read, then the list.
    function test_a_second_removal_while_one_runs_is_refused() {
        var page = loaded()
        page.run("remove-key", "remove-key", [pointHex(0x11)])
        page.run("remove-key", "remove-key", [pointHex(0x22)])
        compare(client.commands.length, 2, "the second removal was sent beside the first")
        verify(!page.statusOk)
        verify(page.message.indexOf("Another command") >= 0, page.message)
        client.commandFinished(client.commands[1].id, true, "", "", 0)
        compare(page.message, "Key removed")
        compare(client.commands[2].cmd, "list-keys")
        client.commandFinished(client.commands[2].id, true, listKeys(), "", 0)
        compare(client.commands.length, 3)
        compare(page.running, "")
    }

    // A name given when adding goes with that add: the core names the key
    // it read once the car has it (runtime.rs run_command), so the page
    // names nothing itself.
    function test_an_add_keeps_its_name() {
        var page = loaded()
        page.run("add-key", "add-key", ["/home/user/Downloads/tablet.pem", "fm", "unknown"],
                 { keyName: "Garage" })
        compare(client.commands[1].cmd, "add-key")
        compare(client.commands[1].keyName, "Garage")
        client.commandFinished(client.commands[1].id, true, "", "", 0)
        compare(client.names.length, 0)
        // Its name not saved comes after the add's answer (runtime.rs
        // FollowUp::KeyNameNotSaved): said, not covered by "Key added",
        // nor by the list read after it.
        client.settingNotSaved("set_key_name", "disk full")
        client.commandFinished(client.commands[2].id, true, listKeys(), "", 0)
        verify(!page.statusOk)
        verify(page.message.indexOf("disk full") >= 0, page.message)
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

    // Away from the car the add goes through Tesla but the list is
    // Bluetooth only: the reading after it fails, and "Key added" stays,
    // so the key is not added again.
    function test_a_failed_reading_after_an_add_keeps_its_success() {
        var page = loaded()
        page.run("add-key", "add-key", [pointHex(0x33), "owner", "cloud_key"])
        client.commandFinished(client.commands[1].id, true, "", "", 0)
        compare(client.commands[2].cmd, "list-keys")
        client.commandFinished(client.commands[2].id, false, "", "out of range", 1)
        compare(page.message, "Key added")
        verify(page.statusOk)
        compare(page.readError, "out of range")
        // Read again, the error goes.
        page.refresh()
        client.commandFinished(client.commands[3].id, true, listKeys(), "", 0)
        compare(page.readError, "")
    }

    // Opened while another command ran: its read, refused, is read again
    // once that command ends.
    function test_a_list_opened_during_another_command_is_read_after_it() {
        client.actionRunning = true
        var page = createTemporaryObject(pageComponent, test, { teslaClient: client, width: 540, height: 960 })
        compare(client.commands.length, 1)
        client.commandFinished(client.commands[0].id, false, "", "Another command is running", 75)
        compare(client.commands.length, 1)
        client.actionRunning = false
        compare(client.commands.length, 2)
        compare(client.commands[1].cmd, "list-keys")
        // Any other failure is said, not read again.
        client.commandFinished(client.commands[1].id, false, "", "out of range", 1)
        client.actionRunning = true
        client.actionRunning = false
        compare(client.commands.length, 2)
        compare(page.readError, "out of range")
    }

    // A rename changes only this phone's settings: it is not held back
    // while a car command runs.
    function test_a_rename_does_not_wait_for_a_car_command() {
        var page = loaded()
        client.actionRunning = true
        pageStack.pushed = []
        page.renameKey(pointHex(0x22), "")
        compare(pageStack.pushed.length, 1)
        verify(!pageStack.pushed[0].teslaClient, "the dialog waits for car commands")
        client.actionRunning = false
    }

    // A name not saved (a rename, or given with an add) is said.
    function test_a_name_not_saved_is_said() {
        var page = loaded()
        client.settingNotSaved("set_key_name", "disk full")
        verify(!page.statusOk)
        verify(page.message.indexOf("disk full") >= 0, page.message)
        // Another setting's is not this page's.
        page.message = ""
        client.settingNotSaved("set_update_check", "x")
        compare(page.message, "")
        // Saved after all: the failure is no longer said.
        client.settingNotSaved("set_key_name", "disk full")
        client.settingSaved("set_update_check")
        verify(page.message.length > 0)
        client.settingSaved("set_key_name")
        compare(page.message, "")
        verify(page.statusOk)
    }
}
