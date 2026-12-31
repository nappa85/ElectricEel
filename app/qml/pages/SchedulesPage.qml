import QtQuick 2.6
import Sailfish.Silica 1.0
import "../js/CommandResult.js" as Result

// The car's charge or preconditioning schedules (kind "charge" or
// "precondition"), read with `state`. Tap one to change it, long press to
// remove it; new ones come from the pull-down menu (ScheduleDialog.qml).
CarListPage {
    id: page
    property string kind: "charge"
    readonly property var schedules: page.items

    readonly property string stateCategory: kind === "charge" ? "charge-schedule" : "precondition-schedule"
    readonly property string addCommand: kind === "charge" ? "charging-schedule-add" : "precondition-schedule-add"
    readonly property string removeCommand: kind === "charge" ? "charging-schedule-remove" : "precondition-schedule-remove"

    prefix: "schedules"
    readCommand: "state"
    readArgs: [page.stateCategory]
    readReply: function (stdOut) { return Result.schedules(stdOut, page.kind) }
    runningTexts: ({ "read": qsTr("Reading the car's schedules..."), "save": qsTr("Saving the schedule..."),
                     "remove": qsTr("Removing the schedule...") })
    doneTexts: ({ "save": qsTr("Schedule saved"), "remove": qsTr("Schedule removed") })
    addText: qsTr("Add schedule")
    emptyText: qsTr("No schedules")
    emptyHint: qsTr("Pull down to add one")
    notReadText: qsTr("Schedules not read")

    onAddRequested: page.edit(null)

    function dayName(day) {
        return Qt.locale().dayName(day, Locale.ShortFormat)
    }

    function edit(schedule) {
        var dialog = pageStack.push(Qt.resolvedUrl("ScheduleDialog.qml"), {
            teslaClient: teslaClient, kind: page.kind, schedule: schedule
        })
        dialog.accepted.connect(function() {
            page.message = ""
            page.run("save", page.addCommand, dialog.values)
        })
    }

    delegate: ListItem {
        id: item
        contentHeight: Theme.itemSizeMedium
        enabled: page.idle
        onClicked: page.edit(modelData)
        menu: Component {
            ContextMenu {
                MenuItem {
                    text: qsTr("Remove")
                    onClicked: {
                        var id = modelData.id
                        page.afterRemorse(qsTr("Removing schedule"), function() {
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
                // The schedule's name is the user's text, not markup.
                textFormat: Text.PlainText
                text: [modelData.once ? qsTr("Once") : qsTr("Every week"),
                       modelData.enabled ? "" : qsTr("Off"),
                       modelData.name].filter(function(part) { return part.length > 0 }).join(" · ")
            }
        }
    }
}
