import QtQuick 2.6
import Sailfish.Silica 1.0

// "What's new": each version's changes, newest first, as the RPM spec's
// %changelog has them (Rust's changelog.rs; written in English once per
// release). Opened by itself the first time the app is in the foreground
// after an update, with the versions not seen yet; from Settings, with all.
Page {
    id: page
    objectName: "changelogPage"

    // [{version, date: "2026-12-27", changes: [text]}]
    property var releases: []

    // The spec's date in the user's locale; read as a local date, so it is
    // never shown as the day before.
    function shownDate(iso) {
        var parts = String(iso).split("-")
        if (parts.length !== 3)
            return ""
        var date = new Date(Number(parts[0]), Number(parts[1]) - 1, Number(parts[2]))
        return isNaN(date.getTime()) ? "" : Qt.formatDate(date, Qt.DefaultLocaleShortDate)
    }

    SilicaListView {
        id: list
        objectName: "changelogList"
        anchors.fill: parent
        model: page.releases

        header: PageHeader { title: qsTr("What's new") }

        delegate: Column {
            id: release
            property var entry: modelData
            width: list.width
            spacing: Theme.paddingSmall

            SectionHeader {
                text: page.shownDate(release.entry.date).length > 0
                      ? release.entry.version + " · " + page.shownDate(release.entry.date)
                      : release.entry.version
            }

            Repeater {
                model: release.entry.changes
                delegate: Label {
                    x: Theme.horizontalPageMargin
                    width: release.width - 2 * Theme.horizontalPageMargin
                    wrapMode: Text.Wrap
                    textFormat: Text.PlainText
                    font.pixelSize: Theme.fontSizeSmall
                    color: Theme.highlightColor
                    text: "• " + modelData
                }
            }

            Item { width: 1; height: Theme.paddingMedium }
        }

        VerticalScrollDecorator {}
    }
}
