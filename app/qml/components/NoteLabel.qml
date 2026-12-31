import QtQuick 2.0
import Sailfish.Silica 1.0

// A note under a control or a section: small, secondary, wrapped, within
// the page margins. (Not Silica's InfoLabel, a page's large placeholder.)
// Plain text: a note may show what a server said (an error), never markup.
Label {
    x: Theme.horizontalPageMargin
    width: parent.width - 2 * Theme.horizontalPageMargin
    wrapMode: Text.Wrap
    color: Theme.secondaryColor
    font.pixelSize: Theme.fontSizeExtraSmall
    textFormat: Text.PlainText
}
