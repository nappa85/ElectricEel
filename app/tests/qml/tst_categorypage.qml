import QtQuick 2.0
import QtTest 1.0
import "../../qml/pages"

// CategoryPage: its command, the status refresh after it, and the answer
// of a car configured before.
TestCase {
    id: test
    name: "CategoryPage"
    width: 540
    height: 960
    when: windowShown

    QtObject {
        id: client
        property string vin: "VIN-A"
        property string publicKeyPem: ""
        property string configError: ""
        property bool configReady: true
        property var commands: []
        signal commandFinished(string requestId, bool ok, string stdOut, string stdErr, int exitCode)
        signal commandError(string requestId, string message)
        function newRequestId(prefix, vin) { return prefix + "#" + commands.length + ":" + vin }
        function runCommand(requestId, cmd, args, refresh) {
            commands = commands.concat([{ id: requestId, cmd: cmd, args: args, refresh: refresh }])
        }
    }

    Component {
        id: pageComponent
        CategoryPage {}
    }

    function init() {
        client.vin = "VIN-A"
        client.commands = []
    }

    function page() {
        return createTemporaryObject(pageComponent, test, { teslaClient: client, categoryId: "security",
                                                            width: 540, height: 960 })
    }

    // As the dashboard's toggles: the status is read again after it.
    function test_a_command_asks_for_the_status_after_it() {
        var p = page()
        p.execute({ id: "lock", label: "Lock" }, [])
        compare(client.commands.length, 1)
        compare(client.commands[0].cmd, "lock")
        compare(client.commands[0].refresh, true)
        // Its ID carries the car's VIN.
        verify(client.commands[0].id.indexOf("VIN-A") >= 0, client.commands[0].id)
        verify(p.busy)
        client.commandFinished(client.commands[0].id, true, "", "", 0)
        verify(!p.busy)
        verify(p.lastOk)
        verify(p.lastResult.length > 0, "a success with no output says so")
    }

    // The page's remorse countdown (Silica's RemorsePopup).
    function remorse(item) {
        for (var i = 0; i < item.children.length; i++) {
            if (item.children[i].deferred !== undefined)
                return item.children[i]
        }
        return null
    }

    // Erasing the guest data cannot be undone: it counts down first, and
    // nothing else runs meanwhile.
    function test_erase_guest_data_counts_down_first() {
        var p = page()
        var erase = p.visibleCommands.filter(function(c) { return c.id === "erase-guest-data" })[0]
        verify(erase !== undefined)
        var popup = remorse(p)
        popup.deferred = true
        p.tap(erase)
        compare(client.commands.length, 0, "erased on one tap")
        verify(!p.idle, "another command offered during the countdown")
        popup.cancel()
        verify(p.idle)
        compare(client.commands.length, 0)
        p.tap(erase)
        popup.finish()
        compare(client.commands.length, 1)
        compare(client.commands[0].cmd, "erase-guest-data")
    }

    // KeysPage has the "Add key" form (with the key's name): the Keys
    // category lists only the page.
    function test_the_keys_category_does_not_list_add_key() {
        var p = createTemporaryObject(pageComponent, test, { teslaClient: client, categoryId: "keys",
                                                             width: 540, height: 960 })
        var ids = p.visibleCommands.map(function(commandDef) { return commandDef.id })
        verify(ids.indexOf("keys") >= 0, ids)
        verify(ids.indexOf("add-key") < 0, ids)
    }

    Item {
        id: dashboard
        property var vehicleStatus: ({ locked: true, batteryLevel: 80 })
    }

    // A status update that changes no row keeps the list (a new one reset
    // the view to its top every 15 s); one that changes what is offered
    // changes it.
    function test_a_status_update_keeps_the_rows_unless_they_change() {
        var p = createTemporaryObject(pageComponent, test, { teslaClient: client, categoryId: "security",
                                                             dashboard: dashboard, width: 540, height: 960 })
        var rows = p.visibleCommands
        dashboard.vehicleStatus = { locked: true, batteryLevel: 79 }
        verify(p.visibleCommands === rows, "the rows were made anew")
        dashboard.vehicleStatus = { locked: false, batteryLevel: 79 }
        verify(p.visibleCommands !== rows, "the rows did not follow the lock")
        dashboard.vehicleStatus = { locked: true, batteryLevel: 80 }
    }

    function test_a_failure_is_shown() {
        var p = page()
        p.execute({ id: "honk", label: "Honk" }, [])
        client.commandError(client.commands[0].id, "out of range")
        verify(!p.lastOk)
        compare(p.lastResult, "out of range")
    }

    // Asked for the car configured before: its answer is not this car's.
    function test_an_answer_for_the_car_before_is_dropped() {
        var p = page()
        p.execute({ id: "lock", label: "Lock" }, [])
        client.vin = "VIN-B"
        verify(!p.busy)
        client.commandFinished(client.commands[0].id, true, "stale", "", 0)
        compare(p.lastResult, "")
    }
}
