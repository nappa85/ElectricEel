import QtQuick 2.0
import QtTest 1.0
import "../../qml/cover"

// CoverPage: its two quick actions, each run by a second tap, one command
// at a time, with the dashboard's status read again after it.
TestCase {
    id: test
    name: "CoverPage"
    width: 270
    height: 440
    when: windowShown

    QtObject {
        id: client
        property string vin: "VIN-A"
        property string model: "model3"
        property bool hasKey: true
        property string configError: ""
        property string phoneKeyLink: "connected"
        property string coverLeftAction: "flash-lights"
        property string coverRightAction: "unlock"
        property var commands: []
        property int refreshes: 0
        function refreshConfig() { refreshes++ }
        signal commandFinished(string requestId, bool ok, string stdOut, string stdErr, int exitCode)
        signal commandError(string requestId, string message)
        function newRequestId(prefix, vin) { return prefix + "#" + commands.length + ":" + vin }
        function runCommand(requestId, cmd, args, refresh) {
            commands = commands.concat([{ id: requestId, cmd: cmd, refresh: refresh }])
        }
    }

    Component {
        id: coverComponent
        CoverPage {}
    }

    function init() {
        client.vin = "VIN-A"
        client.commands = []
        client.configError = ""
        client.refreshes = 0
    }

    // The enabled cover action lists' actions: a cover takes no other
    // input (a MouseArea on it is never tapped).
    function enabledActions(item) {
        var found = []
        for (var i = 0; i < item.children.length; i++) {
            var child = item.children[i]
            if (child.actions !== undefined && child.enabled)
                for (var j = 0; j < child.actions.length; j++)
                    found.push(child.actions[j])
        }
        return found
    }

    // The configuration not read: Retry is the cover's action, which a
    // cover can take, not a tap on its text, which it cannot.
    function test_a_configuration_error_is_retried_by_a_cover_action() {
        client.configError = "config.json is unreadable"
        var cover = createTemporaryObject(coverComponent, test, { teslaClient: client })
        var actions = enabledActions(cover)
        compare(actions.length, 1, "no retry action")
        actions[0].triggered()
        compare(client.refreshes, 1)
        client.configError = ""
        compare(enabledActions(cover).length, 2)
    }

    function test_two_taps_run_the_chosen_action_once_at_a_time() {
        var cover = createTemporaryObject(coverComponent, test, { teslaClient: client })
        compare(cover.leftAction, "flash-lights")
        compare(cover.rightAction, "unlock")
        cover.tapCoverAction("unlock")
        compare(client.commands.length, 0, "a single tap only arms")
        cover.tapCoverAction("unlock")
        compare(client.commands.length, 1)
        compare(client.commands[0].cmd, "unlock")
        // Its ID is unique, with the car's VIN; the dashboard reads again.
        verify(client.commands[0].id.indexOf("VIN-A") >= 0)
        compare(client.commands[0].refresh, true)
        verify(cover.commandBusy)
        // Busy: another action waits for this one's answer.
        cover.tapCoverAction("flash-lights")
        cover.tapCoverAction("flash-lights")
        compare(client.commands.length, 1)
        client.commandFinished(client.commands[0].id, true, "", "", 0)
        verify(!cover.commandBusy)
        cover.tapCoverAction("unlock")
        cover.tapCoverAction("unlock")
        compare(client.commands.length, 2)
        verify(client.commands[1].id !== client.commands[0].id)
        // The first command's answer again does not end the second.
        client.commandFinished(client.commands[0].id, true, "", "", 0)
        client.commandError(client.commands[0].id, "late")
        verify(cover.commandBusy)
        client.commandError(client.commands[1].id, "out of range")
        verify(!cover.commandBusy)
        verify(cover.commandFailure.indexOf("out of range") >= 0, cover.commandFailure)
    }

    // Asked for the car configured before: its answer is not shown.
    function test_an_answer_for_the_car_before_is_dropped() {
        var cover = createTemporaryObject(coverComponent, test, { teslaClient: client })
        cover.runCoverCommand("unlock")
        client.vin = "VIN-B"
        verify(!cover.commandBusy)
        client.commandError(client.commands[0].id, "stale")
        compare(cover.commandFailure, "")
    }
}
