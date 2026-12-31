import QtQuick 2.0
// Silica's secondary button: text, an icon, a click.
Item {
    property string text
    readonly property SecondaryButtonIcon icon: SecondaryButtonIcon {}
    signal clicked
}
