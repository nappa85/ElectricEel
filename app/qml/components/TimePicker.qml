import QtQuick 2.6
import Sailfish.Silica 1.0

// Sailfish's time picker for a time of day in minutes after midnight,
// 24-hour: `pick(minutes, done)` calls `done` with the time chosen.
QtObject {
    function pick(minutes, done) {
        var picker = pageStack.push("Sailfish.Silica.TimePickerDialog", {
            hour: Math.floor(minutes / 60),
            minute: minutes % 60,
            hourMode: DateTime.TwentyFourHours
        })
        picker.accepted.connect(function() { done(picker.hour * 60 + picker.minute) })
    }
}
