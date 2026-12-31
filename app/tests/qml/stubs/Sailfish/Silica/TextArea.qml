import QtQuick 2.0
// Silica's multi-line text field.
Item {
    property string text
    property string label
    property string placeholderText
    property int inputMethodHints
    width: parent ? parent.width : 540
    height: 160
}
