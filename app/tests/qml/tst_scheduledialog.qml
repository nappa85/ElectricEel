import QtQuick 2.0
import QtTest 1.0
import "../../qml/pages"

// ScheduleDialog: what it sends for a new and a changed schedule, when Save
// is allowed, and the car's location filling the place.
TestCase {
    id: test
    name: "ScheduleDialog"
    width: 540
    height: 960
    when: windowShown

    // TeslaClient's part the dialog uses.
    QtObject {
        id: client
        property string vin: "VIN"
        property var requests: []
        // As TeslaClient's: any command runs from its send to its answer.
        property bool actionRunning: false
        signal commandFinished(string requestId, bool ok, string stdOut, string stdErr, int exitCode)
        signal commandError(string requestId, string message)
        function newRequestId(prefix, vin) { return prefix + ":" + requests.length }
        function runCommand(requestId, cmd, args, refresh) {
            actionRunning = true
            requests = requests.concat([{ id: requestId, cmd: cmd, args: args }])
        }
        function finish(requestId, ok, stdOut, stdErr, exitCode) {
            actionRunning = false
            commandFinished(requestId, ok, stdOut, stdErr, exitCode)
        }
    }

    Component {
        id: dialogComponent
        ScheduleDialog {}
    }

    function init() {
        client.requests = []
        client.actionRunning = false
    }

    function field(dialog, label) {
        var found = null
        function walk(item) {
            for (var i = 0; i < item.children.length && !found; i++) {
                var child = item.children[i]
                if (child.label === label || child.text === label)
                    found = child
                else
                    walk(child)
            }
        }
        walk(dialog)
        verify(found, "no field " + label)
        return found
    }

    function test_a_new_schedule_starts_at_the_cars_location() {
        var dialog = createTemporaryObject(dialogComponent, test, { teslaClient: client, kind: "charge" })
        compare(client.requests.length, 1)
        compare(client.requests[0].cmd, "state")
        compare(client.requests[0].args, ["location"])
        verify(!dialog.canAccept, "Save allowed without a place")
        client.finish(client.requests[0].id, true,
                               JSON.stringify({ locationState: { latitude: 45.5, longitude: 9.25 } }), "", 0)
        compare(field(dialog, "Latitude").text, "45.5")
        compare(field(dialog, "Longitude").text, "9.25")
        verify(dialog.canAccept)
        dialog.accept()
        // Every day, from 22:00, no end, weekly, a new ID, enabled.
        compare(dialog.values, ["all", "22:00-", "45.5", "9.25", "", "", "true", ""])
    }

    function test_a_place_typed_meanwhile_is_kept() {
        var dialog = createTemporaryObject(dialogComponent, test, { teslaClient: client, kind: "charge" })
        compare(client.requests.length, 1)
        field(dialog, "Latitude").text = "41.9"
        field(dialog, "Longitude").text = "12.5"
        client.finish(client.requests[0].id, true,
                               JSON.stringify({ locationState: { latitude: 45.5, longitude: 9.25 } }), "", 0)
        compare(field(dialog, "Latitude").text, "41.9")
        compare(field(dialog, "Longitude").text, "12.5")
        compare(dialog.locationStatus, "")
    }

    // The place typed, the car's location no longer awaited still holds
    // the car: Save waits for it, or it would be refused with the dialog
    // closed, what was typed lost.
    function test_save_waits_for_the_location_no_longer_awaited() {
        var dialog = createTemporaryObject(dialogComponent, test, { teslaClient: client, kind: "charge" })
        field(dialog, "Latitude").text = "41.9"
        field(dialog, "Longitude").text = "12.5"
        verify(!dialog.canAccept, "Save allowed while the car's location is read")
        client.finish(client.requests[0].id, true,
                      JSON.stringify({ locationState: { latitude: 45.5, longitude: 9.25 } }), "", 0)
        verify(dialog.canAccept)
        compare(field(dialog, "Latitude").text, "41.9")
    }

    function test_a_changed_schedule_keeps_its_id() {
        var schedule = { id: "1735000000123456789", name: "Home", days: 62, start: 1320, end: 360, time: 0,
                         once: true, enabled: false, latitude: -33.5, longitude: 151.25 }
        var dialog = createTemporaryObject(dialogComponent, test,
                                           { teslaClient: client, kind: "charge", schedule: schedule })
        compare(client.requests.length, 0, "a changed schedule keeps its place")
        verify(dialog.canAccept)
        dialog.accept()
        compare(dialog.values, ["mon,tue,wed,thu,fri", "22:00-06:00", "-33.5", "151.25", "once",
                                "1735000000123456789", "false", "Home"])
    }

    // The day switches, Monday first, with their names.
    function daySwitches(dialog) {
        var found = []
        function walk(item) {
            for (var i = 0; i < item.children.length; i++) {
                var child = item.children[i]
                if (child.click !== undefined && child.checked !== undefined
                        && child.text !== "Start charging" && child.text !== "Stop charging"
                        && child.text !== "Enabled")
                    found.push(child)
                walk(child)
            }
        }
        walk(dialog)
        return found
    }

    function test_the_days_read_in_the_locale_monday_first() {
        var dialog = createTemporaryObject(dialogComponent, test, { teslaClient: client, kind: "charge",
            schedule: { id: "1", days: 2, start: 0, end: -1, time: 0, once: false, enabled: true, latitude: 1, longitude: 2 } })
        var days = daySwitches(dialog)
        compare(days.length, 7)
        compare(days[0].text, Qt.locale().dayName(1, 0))
        compare(days[6].text, Qt.locale().dayName(0, 0))
        verify(days[0].text.length > 3, "not a full day name: " + days[0].text)
        compare(days[0].checked, true)
        compare(days[1].checked, false)
    }

    function test_save_needs_a_day_a_time_and_a_place() {
        var schedule = { id: "7", name: "", days: 2, start: 60, end: -1, time: 0,
                         once: false, enabled: true, latitude: 1, longitude: 2 }
        var dialog = createTemporaryObject(dialogComponent, test,
                                           { teslaClient: client, kind: "charge", schedule: schedule })
        verify(dialog.canAccept)
        daySwitches(dialog)[0].click()
        verify(!dialog.canAccept, "Save allowed without a day")
        daySwitches(dialog)[0].click()
        verify(dialog.canAccept)
        field(dialog, "Start charging").click()
        verify(!dialog.canAccept, "Save allowed with neither start nor stop")
        field(dialog, "Start charging").click()
        field(dialog, "Latitude").text = "91"
        verify(!dialog.canAccept, "Save allowed with a latitude past the pole")
        // A decimal comma counts as a point.
        field(dialog, "Latitude").text = "45,5"
        verify(dialog.canAccept)
        dialog.accept()
        compare(dialog.values[2], "45.5")
    }

    function test_a_preconditioning_schedule_sends_its_time() {
        var schedule = { id: "3", name: "", days: 65, start: -1, end: -1, time: 450,
                         once: false, enabled: true, latitude: 1.5, longitude: 2.5 }
        var dialog = createTemporaryObject(dialogComponent, test,
                                           { teslaClient: client, kind: "precondition", schedule: schedule })
        dialog.accept()
        compare(dialog.values, ["sun,sat", "07:30", "1.5", "2.5", "", "3", "true", ""])
    }
}
