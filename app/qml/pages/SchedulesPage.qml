import QtQuick 2.6
import Sailfish.Silica 1.0
import "../js/CommandText.js" as CommandText
import "../js/CommandResult.js" as Result

// The car's charge or preconditioning schedules (kind "charge" or
// "precondition"), read with `state`. Tap one to change it, long press to
// remove it; new ones come from the pull-down menu (ScheduleDialog.qml).
Page {
    id: page
    property var teslaClient
    property string title
    property string kind: "charge"

    readonly property string stateCategory: kind === "charge" ? "charge-schedule" : "precondition-schedule"
    readonly property string addCommand: kind === "charge" ? "charging-schedule-add" : "precondition-schedule-add"
    readonly property string removeCommand: kind === "charge" ? "charging-schedule-remove" : "precondition-schedule-remove"

    property var schedules: []
    property bool loaded: false
    // "read", "save" or "remove" while one runs.
    property string running: ""
    property string requestId: ""
    property string status: ""
    property bool statusOk: true

    function run(what, commandId, values) {
        page.running = what
        page.requestId = teslaClient.newRequestId("schedules:" + commandId, teslaClient.vin)
        teslaClient.runCommand(page.requestId, commandId, values, false)
    }

    function refresh() {
        page.status = ""
        run("read", "state", [page.stateCategory])
    }

    function dayName(day) {
        return Qt.locale().dayName(day, Locale.ShortFormat)
    }

    function edit(schedule) {
        var dialog = pageStack.push(Qt.resolvedUrl("ScheduleDialog.qml"), {
            teslaClient: teslaClient, kind: page.kind, schedule: schedule
        })
        dialog.accepted.connect(function() {
            page.status = ""
            page.run("save", page.addCommand, dialog.values)
        })
    }

    function finished(ok, stdOut, error) {
        var what = page.running
        page.running = ""
        page.requestId = ""
        if (what === "read") {
            if (ok) {
                try {
                    page.schedules = Result.schedules(stdOut, page.kind)
                    page.loaded = true
                } catch (e) {
                    page.status = qsTr("The car's answer could not be read")
                    page.statusOk = false
                }
            } else {
                page.status = error
                page.statusOk = false
            }
            return
        }
        page.statusOk = ok
        page.status = ok ? (what === "save" ? qsTr("Schedule saved") : qsTr("Schedule removed")) : error
        if (ok)
            run("read", "state", [page.stateCategory])
    }

    Connections {
        target: page.teslaClient
        onCommandFinished: {
            if (requestId === page.requestId)
                page.finished(ok, stdOut, CommandText.failure(stdErr, exitCode))
        }
        onCommandError: {
            if (requestId === page.requestId)
                page.finished(false, "", message)
        }
    }

    Component.onCompleted: refresh()

    SilicaListView {
        id: list
        anchors.fill: parent
        model: page.schedules

        PullDownMenu {
            busy: page.running.length > 0
            MenuItem {
                text: qsTr("Add schedule")
                enabled: page.running.length === 0
                onClicked: page.edit(null)
            }
            MenuItem {
                text: qsTr("Refresh")
                enabled: page.running.length === 0
                onClicked: page.refresh()
            }
        }

        header: Column {
            width: list.width
            PageHeader { title: page.title }
            Label {
                x: Theme.horizontalPageMargin
                width: parent.width - 2 * Theme.horizontalPageMargin
                visible: text.length > 0
                wrapMode: Text.Wrap
                font.pixelSize: Theme.fontSizeExtraSmall
                color: page.statusOk ? Theme.highlightColor : Theme.errorColor
                text: page.running === "read" ? qsTr("Reading the car's schedules...")
                      : page.running === "save" ? qsTr("Saving the schedule...")
                      : page.running === "remove" ? qsTr("Removing the schedule...")
                      : page.status
            }
        }

        delegate: ListItem {
            id: item
            contentHeight: Theme.itemSizeMedium
            enabled: page.running.length === 0
            onClicked: page.edit(modelData)
            menu: Component {
                ContextMenu {
                    MenuItem {
                        text: qsTr("Remove")
                        onClicked: {
                            var id = modelData.id
                            item.remorseAction(qsTr("Removing schedule"), function() {
                                page.run("remove", page.removeCommand, ["id", id])
                            })
                        }
                    }
                }
            }

            Column {
                x: Theme.horizontalPageMargin
                width: parent.width - 2 * Theme.horizontalPageMargin
                anchors.verticalCenter: parent.verticalCenter
                Label {
                    width: parent.width
                    truncationMode: TruncationMode.Fade
                    color: modelData.enabled ? Theme.primaryColor : Theme.secondaryColor
                    text: Result.days(modelData.days, page.dayName) + " · " + Result.scheduleTimes(modelData, page.kind)
                }
                Label {
                    width: parent.width
                    truncationMode: TruncationMode.Fade
                    font.pixelSize: Theme.fontSizeExtraSmall
                    color: Theme.secondaryColor
                    text: [modelData.once ? qsTr("Once") : qsTr("Every week"),
                           modelData.enabled ? "" : qsTr("Off"),
                           modelData.name].filter(function(part) { return part.length > 0 }).join(" · ")
                }
            }
        }

        ViewPlaceholder {
            enabled: page.schedules.length === 0 && page.running.length === 0
            text: page.loaded ? qsTr("No schedules") : qsTr("Schedules not read")
            hintText: page.loaded ? qsTr("Pull down to add one")
                                  : qsTr("Pull down to try again, once the phone key is connected to the car")
        }

        BusyIndicator {
            anchors.centerIn: parent
            size: BusyIndicatorSize.Large
            running: page.running === "read" && page.schedules.length === 0
        }

        VerticalScrollDecorator {}
    }
}
