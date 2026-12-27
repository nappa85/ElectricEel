import QtQuick 2.0
Item {
    property real minimumValue: 0
    property real maximumValue: 100
    property real stepSize: 1
    property real value: 0
    property string valueText
    width: parent ? parent.width : 540
    height: 80
}
