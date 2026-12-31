import QtQuick 2.6
import Sailfish.Silica 1.0
import "../js/CommandResult.js" as Result
import "../components"

// Adds or changes one charge or preconditioning schedule. On accept,
// `values` holds the add command's arguments (CommandResult.scheduleArgs):
// SchedulesPage runs it. Changing a schedule sends its ID, which replaces it.
Dialog {
    id: dialog
    property var teslaClient
    property string kind: "charge"
    // As CommandResult.schedules() gives it; null for a new schedule.
    property var schedule: null
    property var values: []

    property int days: schedule ? schedule.days : 127
    property bool startOn: schedule ? schedule.start >= 0 : true
    property int startTime: schedule && schedule.start >= 0 ? schedule.start : 22 * 60
    property bool endOn: schedule ? schedule.end >= 0 : false
    property int endTime: schedule && schedule.end >= 0 ? schedule.end : 6 * 60
    property int readyTime: schedule ? schedule.time : 7 * 60 + 30

    // The car's location is asked for.
    readonly property bool locating: commands.running.length > 0
    property string locationStatus: ""
    // The car's location is being written into the fields.
    property bool placing: false

    // A typed coordinate as a number; a decimal comma counts as a point.
    function number(text) {
        var clean = String(text).trim().replace(",", ".")
        return clean.length > 0 ? Number(clean) : NaN
    }
    function coordinate(text, limit) {
        var value = number(text)
        return isFinite(value) && Math.abs(value) <= limit
    }

    // Saved once no command runs: the car's location, even no longer
    // awaited, holds Rust's place until it ends, and a save then would be
    // refused once this dialog has closed, what was typed lost.
    canAccept: commands.idle
               && (days & 127) !== 0
               && (kind !== "charge" || startOn || endOn)
               && coordinate(latitudeField.text, 90) && coordinate(longitudeField.text, 180)

    TimePicker { id: timePicker }

    // A place typed while the car's location is on its way wins: its
    // answer is no longer awaited.
    function typed() {
        if (dialog.placing || !dialog.locating)
            return
        commands.cancel()
        dialog.locationStatus = ""
    }

    function useCarLocation() {
        dialog.locationStatus = qsTr("Asking the car where it is...")
        commands.run("location", "state", ["location"])
    }

    CommandRunner {
        id: commands
        client: dialog.teslaClient
        prefix: "schedule"
        onFinished: dialog.located(ok, stdOut, error)
    }

    function located(ok, stdOut, error) {
        var place = null
        if (ok) {
            try {
                place = Result.location(stdOut)
            } catch (e) {
                place = null
            }
        }
        if (place) {
            dialog.placing = true
            latitudeField.text = String(place.latitude)
            longitudeField.text = String(place.longitude)
            dialog.placing = false
            dialog.locationStatus = qsTr("The car's location")
        } else {
            dialog.locationStatus = ok ? qsTr("The car did not report its location") : error
        }
    }

    // A new schedule starts where the car is.
    Component.onCompleted: {
        if (!schedule && teslaClient)
            useCarLocation()
    }

    onAccepted: {
        values = Result.scheduleArgs({
            id: schedule ? schedule.id : "",
            name: schedule ? schedule.name : "",
            days: days,
            start: startOn ? startTime : -1,
            end: endOn ? endTime : -1,
            time: readyTime,
            once: repeatBox.currentIndex === 1,
            enabled: enabledSwitch.checked,
            latitude: number(latitudeField.text),
            longitude: number(longitudeField.text)
        }, kind)
    }

    SilicaFlickable {
        anchors.fill: parent
        contentHeight: column.height + Theme.paddingLarge

        Column {
            id: column
            width: parent.width

            DialogHeader {
                title: dialog.schedule ? qsTr("Change schedule") : qsTr("New schedule")
                acceptText: qsTr("Save")
            }

            SectionHeader { text: qsTr("Days") }

            // Monday first, as a week reads in most locales; the bitmask is
            // Sunday first (bit 0).
            Repeater {
                model: [1, 2, 3, 4, 5, 6, 0]
                TextSwitch {
                    text: Qt.locale().dayName(modelData, Locale.LongFormat)
                    checked: (dialog.days & (1 << modelData)) !== 0
                    onClicked: dialog.days = checked ? (dialog.days | (1 << modelData))
                                                     : (dialog.days & ~(1 << modelData))
                }
            }

            SectionHeader { text: dialog.kind === "charge" ? qsTr("Charging") : qsTr("Time") }

            TextSwitch {
                visible: dialog.kind === "charge"
                text: qsTr("Start charging")
                checked: dialog.startOn
                onClicked: dialog.startOn = checked
            }
            ValueButton {
                visible: dialog.kind === "charge" && dialog.startOn
                label: qsTr("Start at")
                value: Result.clock(dialog.startTime)
                onClicked: timePicker.pick(dialog.startTime, function(m) { dialog.startTime = m })
            }
            TextSwitch {
                visible: dialog.kind === "charge"
                text: qsTr("Stop charging")
                checked: dialog.endOn
                onClicked: dialog.endOn = checked
            }
            ValueButton {
                visible: dialog.kind === "charge" && dialog.endOn
                label: qsTr("Stop at")
                value: Result.clock(dialog.endTime)
                onClicked: timePicker.pick(dialog.endTime, function(m) { dialog.endTime = m })
            }
            ValueButton {
                visible: dialog.kind !== "charge"
                label: qsTr("Ready at")
                value: Result.clock(dialog.readyTime)
                onClicked: timePicker.pick(dialog.readyTime, function(m) { dialog.readyTime = m })
            }

            ComboBox {
                id: repeatBox
                label: qsTr("Repeat")
                currentIndex: dialog.schedule && dialog.schedule.once ? 1 : 0
                menu: ContextMenu {
                    MenuItem { text: qsTr("Every week") }
                    MenuItem { text: qsTr("Only once") }
                }
            }

            TextSwitch {
                id: enabledSwitch
                text: qsTr("Enabled")
                checked: dialog.schedule ? dialog.schedule.enabled : true
            }

            SectionHeader { text: qsTr("Location") }

            NoteLabel {
                text: qsTr("The schedule applies only when the car is at this place.")
            }

            TextField {
                id: latitudeField
                width: parent.width
                label: qsTr("Latitude")
                inputMethodHints: Qt.ImhFormattedNumbersOnly
                text: dialog.schedule ? String(dialog.schedule.latitude) : ""
                onTextChanged: dialog.typed()
            }
            TextField {
                id: longitudeField
                width: parent.width
                label: qsTr("Longitude")
                inputMethodHints: Qt.ImhFormattedNumbersOnly
                text: dialog.schedule ? String(dialog.schedule.longitude) : ""
                onTextChanged: dialog.typed()
            }

            Button {
                anchors.horizontalCenter: parent.horizontalCenter
                text: qsTr("Use the car's location")
                enabled: commands.idle && !!dialog.teslaClient
                onClicked: dialog.useCarLocation()
            }

            NoteLabel {
                visible: text.length > 0
                color: Theme.highlightColor
                text: dialog.locationStatus.length > 0 ? dialog.locationStatus
                      : !commands.idle ? qsTr("Waiting for the car to answer: saving is possible once it does.")
                      : ""
            }
        }
    }
}
