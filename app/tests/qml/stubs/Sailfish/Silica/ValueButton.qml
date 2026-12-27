import QtQuick 2.0
Item {
    property string label
    property string value
    signal clicked
    width: parent ? parent.width : 540
    height: 80
}
