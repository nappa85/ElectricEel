import QtQuick 2.0
Item {
    property string label
    property string description
    property int currentIndex: 0
    property Item menu
    width: parent ? parent.width : 540
    height: 80
}
