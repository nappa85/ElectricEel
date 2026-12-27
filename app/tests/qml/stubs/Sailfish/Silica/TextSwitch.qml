import QtQuick 2.0
// As Silica's: a click toggles `checked`, then emits clicked.
Item {
    property string text
    property string description
    property bool checked
    signal clicked
    function click() {
        checked = !checked
        clicked()
    }
    width: parent ? parent.width : 540
    height: 80
}
