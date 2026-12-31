import QtQuick 2.0
import QtTest 1.0
import "../../qml/pages"
import "../../qml/components"

// StackGate: what changes the page stack waits until it is free, in order.
TestCase {
    id: test
    name: "StackGate"
    when: windowShown

    QtObject {
        id: stack
        property bool busy: false
    }

    StackGate {
        id: gate
        stack: stack
    }

    function test_actions_wait_for_a_free_stack_in_order() {
        var done = []
        stack.busy = true
        gate.run(function() { done.push("what's new") })
        gate.run(function() { done.push("link") })
        compare(done.length, 0, "ran during a transition")
        stack.busy = false
        compare(done, ["what's new", "link"])
        gate.run(function() { done.push("now") })
        compare(done.length, 3, "a free stack waited")
    }
}
