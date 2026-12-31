import QtQuick 2.6
import Sailfish.Silica 1.0
import "../components"

// A list the car keeps, read with one command, changed with others (the
// Keys and Schedules pages): the read, its errors, the changes one at a
// time, and the list read again after each that went through. A page sets
// what it reads and how (`readCommand`, `readArgs`, `readReply`), what its
// changes say (`runningTexts`, `doneTexts`), and its `delegate`.
Page {
    id: page
    property var teslaClient
    property string title

    property var items: []
    property bool loaded: false
    // What runs now ("read", or the change's name; "" when idle).
    readonly property string running: commands.running
    // Whether a change or a read may start (`CommandRunner.idle`).
    // Nothing starts while a removal counts down either: Silica's popup
    // takes one action at a time, and a second would drop the first
    // unsaid (a key thought revoked would stay on the car); a command
    // started meanwhile would have its place when the removal fires.
    readonly property bool idle: commands.idle && !page.removing
    readonly property bool removing: removal.counting
    property string message: ""
    property bool statusOk: true
    // Why the list was not read, kept apart from `message`: a change that
    // went through stays said when the reading after it fails (away from
    // the car, reads are Bluetooth only), so it is not tried again.
    property string readError: ""

    // Request IDs are "<prefix>:<command>".
    property string prefix: "list"
    property string readCommand
    property var readArgs: []
    // The items in the car's reply to the read; throws when it cannot be
    // read.
    property var readReply: function (stdOut) { return [] }
    // What each command says while it runs, by name ("read" too), and once
    // it went through.
    property var runningTexts: ({})
    property var doneTexts: ({})

    property string addText
    property string emptyText
    property string emptyHint
    property string notReadText
    property string listName
    property Component delegate

    signal addRequested()

    // As CommandRunner's.
    function run(what, commandId, values, options) {
        commands.run(what, commandId, values, options)
    }

    // Runs `action` after the remorse countdown saying `text`. The page's,
    // not a row's (`ListItem.remorseAction`): the list read again after a
    // removal makes new rows, which would take a countdown still running
    // with them.
    function afterRemorse(text, action) {
        removal.execute(text, action)
    }

    RemorsePopup { id: remorse }
    RemorseGuard {
        id: removal
        popup: remorse
    }

    // A read refused as another command ran: read again once none runs,
    // what was said of a change before it kept (a removal's failure).
    property bool readWhenIdle: false
    onIdleChanged: {
        if (page.idle && page.readWhenIdle) {
            page.readWhenIdle = false
            page.readError = ""
            run("read", page.readCommand, page.readArgs)
        }
    }

    function refresh() {
        page.message = ""
        page.readError = ""
        run("read", page.readCommand, page.readArgs)
    }

    // Another car: the list and what was said of it are the car before's.
    // Read again once the runner dropped the command under way (it hears
    // the change too, in no set order): a timer, not Qt.callLater (Qt 5.8;
    // the phone has 5.6).
    Connections {
        target: page.teslaClient
        ignoreUnknownSignals: true
        onVinChanged: {
            // A removal counting down was for the car before's key or
            // schedule: sent now, it would go to this car.
            removal.cancel()
            page.items = []
            page.loaded = false
            page.message = ""
            page.readError = ""
            page.readWhenIdle = false
            newCarRead.restart()
        }
    }
    Timer {
        id: newCarRead
        interval: 0
        onTriggered: page.refresh()
    }

    CommandRunner {
        id: commands
        client: page.teslaClient
        prefix: page.prefix
        onFinished: page.finished(what, ok, stdOut, error, busy)
    }

    function finished(what, ok, stdOut, error, busy) {
        if (what === "read") {
            // Refused as another command ran (opened meanwhile): read once
            // it ended.
            page.readWhenIdle = !ok && busy === true && !page.idle
            if (ok) {
                try {
                    page.items = page.readReply(stdOut)
                    page.loaded = true
                    page.readError = ""
                } catch (e) {
                    page.readError = qsTr("The car's answer could not be read")
                }
            } else {
                page.readError = error
            }
            return
        }
        page.statusOk = ok
        page.message = ok ? (page.doneTexts[what] || "") : error
        // Failed too: one timed out may have been done (a key removed, a
        // schedule saved), and a retry next to the old list would repeat it.
        // Not after one refused as another ran: nothing changed.
        if (page.running.length === 0 && busy !== true)
            run("read", page.readCommand, page.readArgs)
    }

    Component.onCompleted: refresh()

    SilicaListView {
        id: list
        objectName: page.listName
        anchors.fill: parent
        model: page.items
        delegate: page.delegate

        PullDownMenu {
            busy: page.running.length > 0
            MenuItem {
                text: page.addText
                enabled: page.idle
                onClicked: page.addRequested()
            }
            MenuItem {
                text: qsTr("Refresh")
                enabled: page.idle
                onClicked: page.refresh()
            }
        }

        header: Column {
            width: list.width
            PageHeader { title: page.title }
            NoteLabel {
                visible: text.length > 0
                // What runs is no failure, whatever the one before said.
                color: page.running.length > 0 || page.statusOk ? Theme.highlightColor : Theme.errorColor
                text: page.running.length > 0 ? (page.runningTexts[page.running] || "") : page.message
            }
            NoteLabel {
                visible: text.length > 0
                color: Theme.errorColor
                text: page.running === "read" ? "" : page.readError
            }
        }

        ViewPlaceholder {
            enabled: page.items.length === 0 && page.idle
            text: page.loaded ? page.emptyText : page.notReadText
            hintText: page.loaded ? page.emptyHint
                                  : qsTr("Pull down to try again, once the phone key is connected to the car")
        }

        BusyIndicator {
            anchors.centerIn: parent
            size: BusyIndicatorSize.Large
            running: page.running === "read" && page.items.length === 0
        }

        VerticalScrollDecorator {}
    }
}
