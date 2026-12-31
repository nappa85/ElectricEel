import QtQuick 2.0
import QtTest 1.0
import "../../qml"

// StatusNotification: an action from its buttons runs once at a time, with
// the dashboard's status read again after it, and says how it went.
TestCase {
    id: test
    name: "StatusNotification"
    when: windowShown

    QtObject {
        id: client
        property string vin: "VIN-A"
        property bool hasKey: true
        property bool configReady: true
        property bool notificationEnabled: true
        property var notificationActions: ["lock", "unlock"]
        property string vehicleName: "Eel"
        property string phoneKeyLink: "connected"
        property var commands: []
        signal commandFinished(string requestId, bool ok, string stdOut, string stdErr, int exitCode)
        signal commandError(string requestId, string message)
        signal notificationSettingsChanged()
        function newRequestId(prefix, vin) { return prefix + "#" + commands.length + ":" + vin }
        function runCommand(requestId, cmd, args, refresh) {
            commands = commands.concat([{ id: requestId, cmd: cmd, refresh: refresh }])
        }
    }

    Component {
        id: notificationComponent
        StatusNotification {}
    }

    function init() {
        client.vin = "VIN-A"
        client.commands = []
    }

    function test_an_action_runs_once_at_a_time_and_says_how_it_went() {
        var shown = createTemporaryObject(notificationComponent, test, { client: client })
        shown.runAction("lock")
        compare(client.commands.length, 1)
        compare(client.commands[0].cmd, "lock")
        compare(client.commands[0].refresh, true)
        verify(shown.busy)
        // One at a time; and only the actions offered.
        shown.runAction("unlock")
        shown.runAction("honk")
        compare(client.commands.length, 1)
        client.commandFinished(client.commands[0].id, true, "", "", 0)
        verify(!shown.busy)
        verify(shown.actionText.indexOf("done") >= 0, shown.actionText)
        shown.runAction("honk")
        compare(client.commands.length, 1, "an action not offered ran")
        shown.runAction("unlock")
        client.commandError(client.commands[1].id, "out of range")
        verify(shown.actionText.indexOf("out of range") >= 0, shown.actionText)
    }

    // Asked for the car configured before: its answer is not shown.
    function test_an_answer_for_the_car_before_is_dropped() {
        var shown = createTemporaryObject(notificationComponent, test, { client: client })
        shown.runAction("lock")
        client.vin = "VIN-B"
        verify(!shown.busy)
        client.commandError(client.commands[0].id, "stale")
        compare(shown.actionText, "")
    }
}
