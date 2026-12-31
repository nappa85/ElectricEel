import QtQuick 2.0
import QtTest 1.0
import "../../qml/pages"
import "../../qml/components"

// CommandRunner: one command at a time (another is refused, not queued),
// and a new car forgets the one of the car before, on every page using it.
TestCase {
    id: test
    name: "CommandRunner"

    QtObject {
        id: fakeClient
        property string vin: "VIN-A"
        property bool actionRunning: false
        property var commands: []
        signal commandFinished(string requestId, bool ok, string stdOut, string stdErr, int exitCode)
        signal commandError(string requestId, string message)
        function newRequestId(prefix, vin) { return prefix + ":" + vin + ":" + commands.length }
        function runCommand(requestId, cmd, args, refresh, keyName) {
            commands = commands.concat([{ id: requestId, cmd: cmd }])
        }
    }

    Component {
        id: runnerComponent
        CommandRunner { client: fakeClient }
    }

    SignalSpy { id: finished; signalName: "finished" }
    SignalSpy { id: cancelled; signalName: "cancelled" }

    function init() {
        fakeClient.vin = "VIN-A"
        fakeClient.actionRunning = false
        fakeClient.commands = []
    }

    function test_a_second_command_is_refused_not_queued() {
        var runner = createTemporaryObject(runnerComponent, test)
        finished.target = runner
        finished.clear()
        runner.run("remove", "remove-key", ["a"])
        runner.run("add", "add-key", ["b"])
        compare(fakeClient.commands.length, 1)
        compare(finished.count, 1)
        compare(finished.signalArguments[0][0], "add")
        compare(finished.signalArguments[0][1], false)
        compare(runner.running, "remove")
        verify(!runner.idle)
        fakeClient.commandFinished(fakeClient.commands[0].id, true, "", "", 0)
        compare(finished.count, 2)
        verify(runner.idle)
        // Another page's action running: not idle either.
        fakeClient.actionRunning = true
        verify(!runner.idle)
    }

    function test_a_new_car_cancels_what_runs() {
        var runner = createTemporaryObject(runnerComponent, test)
        finished.target = runner
        finished.clear()
        cancelled.target = runner
        cancelled.clear()
        runner.run("remove", "remove-key", ["a"])
        fakeClient.vin = "VIN-B"
        compare(runner.running, "")
        // Said, for the page to drop what it said of it.
        compare(cancelled.count, 1)
        compare(cancelled.signalArguments[0][0], "remove")
        // The old car's answer is ignored.
        fakeClient.commandFinished(fakeClient.commands[0].id, true, "", "", 0)
        compare(finished.count, 0)
        // Nothing under way: nothing said.
        fakeClient.vin = "VIN-C"
        compare(cancelled.count, 1)
    }
}
