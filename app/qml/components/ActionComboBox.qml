import QtQuick 2.6
import Sailfish.Silica 1.0
import "../js/CoverActions.js" as CoverActions

// A choice of the actions a cover button or the notification runs
// (CoverActions.ACTIONS, by title), with `noneText` first when given: the
// one selector Settings shows for each of them.
ComboBox {
    property string noneText: ""
    width: parent ? parent.width : 0
    menu: ContextMenu {
        Repeater {
            model: noneText.length > 0 ? [{ title: noneText }].concat(CoverActions.ACTIONS)
                                       : CoverActions.ACTIONS
            MenuItem { text: modelData.title }
        }
    }
}
