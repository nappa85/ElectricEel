import QtQuick 2.6
import Sailfish.Silica 1.0

// A command's reply, one label/value row each (CommandResult.js rows()).
Page {
    id: page
    property string title
    property var rows: []

    SilicaListView {
        anchors.fill: parent
        model: page.rows
        header: PageHeader { title: page.title }

        delegate: DetailItem {
            label: modelData.label
            value: modelData.value
        }

        ViewPlaceholder {
            enabled: page.rows.length === 0
            text: qsTr("Nothing to show")
        }

        VerticalScrollDecorator {}
    }
}
