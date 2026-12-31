import QtQuick 2.0
// What would be published, kept for the test.
QtObject {
    enum Urgency { Low, Normal, Critical }
    property string appName
    property string appIcon
    property string previewSummary
    property string previewBody
    property string summary
    property string body
    property int urgency
    property bool isTransient
    property int expireTimeout
    property var remoteActions: []
    property int published: 0
    signal closed(int reason)
    function publish() { published++ }
    function close() {}
}
