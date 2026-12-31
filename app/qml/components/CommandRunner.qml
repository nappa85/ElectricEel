import QtQuick 2.6
import "../js/CommandText.js" as CommandText

// Runs a page's car commands, one at a time: one asked for while another
// runs is not queued but refused at once (`finished` with the reason), as
// Rust refuses one while any command runs (`runtime.rs` `Slot`): none can
// land after one asked for later. `running` is what runs now ("" when
// idle); `finished` comes once per command, with the failure as text.
// `cancel` forgets it: an answer still to come is ignored. A new car (the
// client's VIN changed) cancels it itself, on every page: a pending reply
// belongs to the car before. Then `cancelled` comes, for the page to drop
// what it said of it ("Renaming car...").
Item {
    id: runner
    property var client
    // Request IDs are "<prefix>:<command>".
    property string prefix: "page"
    property string running: ""
    property string requestId: ""
    // Whether a command may start: none of this page's runs, and no action
    // anywhere else (the client's `actionRunning`: Rust refuses one then).
    readonly property bool idle: runner.running.length === 0
                                 && !(runner.client && runner.client.actionRunning)

    // `busy`: not run, as another command ran (here, or Rust's `EXIT_BUSY`).
    signal finished(string what, bool ok, string stdOut, string error, bool busy)
    signal cancelled(string what)

    // `what` names the command for the page ("remove", "list-keys", ...).
    // `options`: `refresh`, the dashboard reads the car's status again
    // after it; `keyName`, for add-key, the name the key gets once the car
    // has it.
    function run(what, commandId, values, options) {
        options = options || {}
        if (runner.running.length > 0) {
            runner.finished(what, false, "", qsTr("Another command is running: try again when it ends"), true)
            return
        }
        runner.running = what
        runner.requestId = runner.client.newRequestId(runner.prefix + ":" + commandId, runner.client.vin)
        runner.client.runCommand(runner.requestId, commandId, values, options.refresh === true,
                                 options.keyName || "")
    }

    function cancel() {
        runner.running = ""
        runner.requestId = ""
    }

    function done(ok, stdOut, error, busy) {
        var what = runner.running
        runner.cancel()
        runner.finished(what, ok, stdOut, error, busy === true)
    }

    Connections {
        target: runner.client
        ignoreUnknownSignals: true
        onCommandFinished: {
            if (requestId === runner.requestId)
                runner.done(ok, stdOut, CommandText.failure(stdErr, exitCode),
                            !ok && exitCode === CommandText.EXIT_BUSY)
        }
        onCommandError: {
            if (requestId === runner.requestId)
                runner.done(false, "", message)
        }
        onVinChanged: {
            var what = runner.running
            runner.cancel()
            if (what.length > 0)
                runner.cancelled(what)
        }
    }
}
