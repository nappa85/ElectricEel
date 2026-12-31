pragma Singleton
import QtQuick 2.0
QtObject {
    property real paddingSmall: 6
    property real paddingMedium: 12
    property real paddingLarge: 24
    property real itemSizeMedium: 80
    property real itemSizeLarge: 110
    property real fontSizeExtraSmall: 20
    property real fontSizeSmall: 24
    property real fontSizeMedium: 28
    property color secondaryColor: "gray"
    property color primaryColor: "white"
    property color highlightColor: "cyan"
    property color errorColor: "red"
    property real horizontalPageMargin: 24
    property real itemSizeSmall: 60
    property color secondaryHighlightColor: "teal"
    property color highlightBackgroundColor: "navy"
    property real iconSizeMedium: 64
    property real iconSizeSmall: 32
    property real iconSizeSmallPlus: 48
    property real itemSizeExtraLarge: 140
    property real fontSizeTiny: 16
    function rgba(color, opacity) { var c = Qt.lighter(color, 1.0); return Qt.rgba(c.r, c.g, c.b, opacity) }
}
