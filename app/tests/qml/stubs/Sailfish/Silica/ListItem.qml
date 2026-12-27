import QtQuick 2.0
// The long press menu and its remorse timer are the shell's: the action
// runs at once here.
Item {
    id: listItem
    width: parent ? parent.width : 0
    height: contentHeight
    property real contentHeight: 80
    property var menu: null
    signal clicked()
    function remorseAction(text, action) { action() }
}
