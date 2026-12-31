import QtQuick 2.0
// Silica's page-wide remorse countdown. By default the action runs at once,
// and what ran is kept for the tests. With `deferred`, it counts down until
// `finish()`; as Silica's, a second `execute` meanwhile replaces the first
// action, which then never runs, and `cancel()` drops it (`canceled`).
Item {
    property var executed: []
    property bool deferred: false
    property var pending: null
    signal canceled()
    signal triggered()
    function execute(text, action) {
        executed = executed.concat([text])
        if (deferred) {
            pending = action
        } else {
            action()
            triggered()
        }
    }
    function finish() {
        var action = pending
        pending = null
        if (action) {
            action()
            triggered()
        }
    }
    function cancel() {
        if (pending) {
            pending = null
            canceled()
        }
    }
}
