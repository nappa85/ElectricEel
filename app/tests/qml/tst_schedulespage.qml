import QtQuick 2.0
import QtTest 1.0
import "../../qml/pages"

// SchedulesPage: what it says after a change and the reading that follows.
TestCase {
    id: test
    name: "SchedulesPage"
    width: 540
    height: 960
    when: windowShown

    QtObject {
        id: client
        property string vin: "VIN"
        property var commands: []
        signal commandFinished(string requestId, bool ok, string stdOut, string stdErr, int exitCode)
        signal commandError(string requestId, string message)
        function newRequestId(prefix, vin) { return prefix + ":" + commands.length }
        function runCommand(requestId, cmd, args, refresh) {
            commands = commands.concat([{ id: requestId, cmd: cmd, args: args }])
        }
    }

    Component {
        id: pageComponent
        SchedulesPage {}
    }

    // Saved through Tesla away from the car, where schedules are read over
    // Bluetooth only: the failed reading after it does not take "Schedule
    // saved" away (tried again, it would be a second schedule).
    function test_a_failed_reading_after_a_save_keeps_its_success() {
        var page = createTemporaryObject(pageComponent, test, { teslaClient: client, width: 540, height: 960 })
        compare(client.commands[0].cmd, "state")
        client.commandFinished(client.commands[0].id, false, "", "out of range", 1)
        compare(page.readError, "out of range")
        page.run("save", page.addCommand, ["1"])
        client.commandFinished(client.commands[1].id, true, "", "", 0)
        compare(page.message, "Schedule saved")
        compare(client.commands[2].cmd, "state")
        client.commandFinished(client.commands[2].id, false, "", "out of range", 1)
        compare(page.message, "Schedule saved")
        verify(page.statusOk)
        compare(page.readError, "out of range")
    }

    // A save that timed out may have been done: the list is read again,
    // so the error shows beside what the car has now.
    function test_a_failed_save_reads_the_list_again() {
        var page = createTemporaryObject(pageComponent, test, { teslaClient: client, width: 540, height: 960 })
        var first = client.commands.length
        client.commandFinished(client.commands[first - 1].id, true, '{"chargeScheduleState":{}}', "", 0)
        page.run("save", page.addCommand, ["1"])
        client.commandFinished(client.commands[first].id, false, "", "timed out", 1)
        compare(page.message, "timed out")
        verify(!page.statusOk)
        compare(client.commands.length, first + 2)
        compare(client.commands[first + 1].cmd, "state")
    }
}
