import QtQuick 2.0
import QtTest 1.0
import "../../qml/pages"
import "../../qml/js/CoverActions.js" as CoverActions
import "../../qml/components"

// ActionComboBox: the actions by title, "None" first only when asked, so
// an index means the same action in Settings' three selectors.
TestCase {
    id: test
    name: "ActionComboBox"
    when: windowShown

    Component { id: plain; ActionComboBox {} }
    Component { id: withNone; ActionComboBox { noneText: "None" } }

    function titles(box) {
        var out = []
        var items = box.menu.children
        for (var i = 0; i < items.length; i++)
            if (typeof items[i].text === "string")
                out.push(items[i].text)
        return out
    }

    function test_the_actions_and_none_first_when_asked() {
        var all = CoverActions.ACTIONS.map(function(action) { return action.title })
        compare(titles(createTemporaryObject(plain, test)), all)
        compare(titles(createTemporaryObject(withNone, test)), ["None"].concat(all))
    }
}
