import QtQuick 2.0

// Runs what changes the page stack once it is free: a push or pop asked for
// during another page's transition is dropped by the stack, without an
// error. Actions run in the order asked, each once.
Item {
    id: gate
    visible: false

    property var stack
    property var pending: []

    function run(action) {
        gate.pending = gate.pending.concat([action])
        gate.next()
    }

    function next() {
        while (gate.pending.length > 0 && gate.stack && !gate.stack.busy) {
            var action = gate.pending[0]
            gate.pending = gate.pending.slice(1)
            action()
        }
    }

    Connections {
        target: gate.stack
        ignoreUnknownSignals: true
        onBusyChanged: gate.next()
    }
}
