import QtQuick 2.0
// With both a title and an accept text, Silica's header is two rows: taller
// than Theme.itemSizeLarge.
Item {
    objectName: "dialogHeader"
    property string title
    property string acceptText
    width: parent ? parent.width : 540
    height: 2 * 110
}
