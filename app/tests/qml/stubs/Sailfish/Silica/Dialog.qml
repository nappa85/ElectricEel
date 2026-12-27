import QtQuick 2.0
// Silica's Dialog: accept() emits accepted only while canAccept.
Item {
    width: 540
    height: 960
    property bool canAccept: true
    signal accepted
    function accept() {
        if (canAccept)
            accepted()
    }
}
