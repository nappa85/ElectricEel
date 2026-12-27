import QtQuick 2.6
import Sailfish.Silica 1.0
import "../js/CommandText.js" as CommandText
import "../js/CommandResult.js" as Result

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

    property string locationRequest: ""
    property string locationStatus: ""

    // A typed coordinate as a number; a decimal comma counts as a point.
    function number(text) {
        var clean = String(text).trim().replace(",", ".")
        return clean.length > 0 ? Number(clean) : NaN
    }
    function coordinate(text, limit) {
        var value = number(text)
        return isFinite(value) && Math.abs(value) <= limit
    }

    canAccept: (days & 127) !== 0
               && (kind !== "charge" || startOn || endOn)
               && coordinate(latitudeField.text, 90) && coordinate(longitudeField.text, 180)

    function pickTime(minutes, done) {
        var picker = pageStack.push("Sailfish.Silica.TimePickerDialog", {
            hour: Math.floor(minutes / 60),
            minute: minutes % 60,
            hourMode: DateTime.TwentyFourHours
        })
        picker.accepted.connect(function() { done(picker.hour * 60 + picker.minute) })
    }

    function useCarLocation() {
        dialog.locationStatus = qsTr("Asking the car where it is...")
        dialog.locationRequest = teslaClient.newRequestId("schedule:location", teslaClient.vin)
        teslaClient.runCommand(dialog.locationRequest, "state", ["location"], false)
    }

    Connections {
        target: dialog.teslaClient
        onCommandFinished: {
            if (requestId !== dialog.locationRequest)
                return
            dialog.locationRequest = ""
            var place = null
            if (ok) {
                try {
                    place = Result.location(stdOut)
                } catch (e) {
                    place = null
                }
            }
            if (place) {
                latitudeField.text = String(place.latitude)
                longitudeField.text = String(place.longitude)
                dialog.locationStatus = qsTr("The car's location")
            } else {
                dialog.locationStatus = ok ? qsTr("The car did not report its location")
                                           : CommandText.failure(stdErr, exitCode)
            }
        }
        onCommandError: {
            if (requestId !== dialog.locationRequest)
                return
            dialog.locationRequest = ""
            dialog.locationStatus = message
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
                onClicked: dialog.pickTime(dialog.startTime, function(m) { dialog.startTime = m })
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
                onClicked: dialog.pickTime(dialog.endTime, function(m) { dialog.endTime = m })
            }
            ValueButton {
                visible: dialog.kind !== "charge"
                label: qsTr("Ready at")
                value: Result.clock(dialog.readyTime)
                onClicked: dialog.pickTime(dialog.readyTime, function(m) { dialog.readyTime = m })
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

            Label {
                x: Theme.horizontalPageMargin
                width: parent.width - 2 * Theme.horizontalPageMargin
                wrapMode: Text.Wrap
                font.pixelSize: Theme.fontSizeExtraSmall
                color: Theme.secondaryColor
                text: qsTr("The schedule applies only when the car is at this place.")
            }

            TextField {
                id: latitudeField
                width: parent.width
                label: qsTr("Latitude")
                inputMethodHints: Qt.ImhFormattedNumbersOnly
                text: dialog.schedule ? String(dialog.schedule.latitude) : ""
            }
            TextField {
                id: longitudeField
                width: parent.width
                label: qsTr("Longitude")
                inputMethodHints: Qt.ImhFormattedNumbersOnly
                text: dialog.schedule ? String(dialog.schedule.longitude) : ""
            }

            Button {
                anchors.horizontalCenter: parent.horizontalCenter
                text: qsTr("Use the car's location")
                enabled: dialog.locationRequest.length === 0 && !!dialog.teslaClient
                onClicked: dialog.useCarLocation()
            }

            Label {
                x: Theme.horizontalPageMargin
                width: parent.width - 2 * Theme.horizontalPageMargin
                visible: text.length > 0
                wrapMode: Text.Wrap
                font.pixelSize: Theme.fontSizeExtraSmall
                color: Theme.highlightColor
                text: dialog.locationStatus
            }
        }
    }
}
