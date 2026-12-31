import QtQuick 2.6

// One countdown at a time on a page's remorse popup (`popup`): Silica's
// takes one action at a time, and a second would drop the first unsaid.
// `counting` holds the page's other removals (and Forget buttons) while one
// counts down; a cancelled countdown frees them.
QtObject {
    id: guard
    property var popup
    property bool counting: false

    // Runs `action` once the countdown saying `text` ends.
    function execute(text, action) {
        guard.counting = true
        guard.popup.execute(text, function() {
            guard.counting = false
            action()
        })
    }

    // Drops the countdown, if one runs (another car: it was the car before's).
    function cancel() {
        if (guard.counting)
            guard.popup.cancel()
        guard.counting = false
    }

    property Connections canceled: Connections {
        target: guard.popup
        ignoreUnknownSignals: true
        onCanceled: guard.counting = false
    }
}
