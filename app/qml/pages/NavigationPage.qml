import QtQuick 2.6
import Sailfish.Silica 1.0
import "../components"

// Send a destination to the car navigation over Bluetooth (see
// docs/navigation-share.md). Entry points: the app pulley menu,
// Sailfish Share (X-Share-Methods "destination" in the .desktop, handled
// in harbour-electric-eel.qml), or plain copy-paste from any app —
// including Android apps, whose sharesheets can't list Harbour apps
// directly (Jolla hardcodes that bridge for its own apps only), but whose
// clipboard IS shared with native apps via the Sailfish keyboard.
//
// Transport is the signed nav action, exactly like lock/unlock: over
// Bluetooth near the car, through Tesla's Fleet API away from it when
// logged in (Settings). Coordinates go as field-53 NavigationGpsRequest,
// anything else as field-21 NavigationRequest text the car resolves.
Page {
    id: page
    objectName: "navigationPage"
    property var teslaClient
    readonly property string vin: teslaClient ? teslaClient.vin : ""
    // Prefilled by the Share handler (harbour-electric-eel.qml) or left
    // empty for manual paste/typing.
    property string initialText: ""

    property bool sending: false
    property bool previewing: false
    property string previewText: ""
    property string resultText: ""
    // Per-page request ids so two NavigationPages on the stack never consume
    // each other's replies (fixed "nav:preview"/"nav:send" collided).
    property string pendingPreviewId: ""
    property string pendingSendId: ""
    // The text sent (`pendingSendId`'s): its answer names it when the field
    // shows another destination by then (a share that came meanwhile).
    property string sentText: ""

    // Called by openNavigation() when this page is already on top: replace
    // the text and re-preview instead of stacking another page.
    // A send under way is kept: its answer (a failure, maybe) still
    // comes, naming the destination it was for.
    function setSharedText(text) {
        destField.text = text
        page.pendingPreviewId = ""
        page.previewing = false
        if (!page.sending)
            page.resultText = ""
        page.preview()
    }

    function preview() {
        if (page.previewing)
            return
        if (!page.sending)
            page.resultText = ""
        if (destField.text.trim().length === 0) {
            page.previewText = qsTr("Paste or type a destination first.")
            return
        }
        page.previewing = true
        page.previewText = qsTr("Checking...")
        page.pendingPreviewId = teslaClient.newRequestId("nav:preview", page.vin)
        teslaClient.previewDestination(page.pendingPreviewId, destField.text)
    }

    function send() {
        if (page.sending)
            return
        var text = destField.text
        if (text.trim().length === 0) {
            page.resultText = qsTr("Nothing to send.")
            return
        }
        page.sending = true
        page.resultText = ""
        page.sentText = text
        page.pendingSendId = teslaClient.newRequestId("nav:send", page.vin)
        teslaClient.shareDestination(page.pendingSendId, text)
    }

    // A send under way was for the previous car (its ID carries the VIN):
    // its answer is dropped. A preview is of the text, not of a car: kept
    // (the first configuration, coming after a map link opened the page,
    // would drop its preview).
    onVinChanged: {
        page.pendingSendId = ""
        page.sending = false
        page.resultText = ""
    }

    Connections {
        target: teslaClient
        onDestinationPreviewed: {
            if (requestId !== page.pendingPreviewId)
                return
            page.previewing = false
            page.pendingPreviewId = ""
            if (!ok) {
                page.previewText = qsTr("Cannot use this: %1").arg(errorMessage)
                return
            }
            if (kind === "gps")
                page.previewText = qsTr("Coordinates %1, %2 — navigation will start there.")
                    .arg(value1).arg(value2)
            else
                page.previewText = qsTr("Address \"%1\" — the car will look it up.").arg(value1)
        }
        onShareFinished: {
            if (requestId !== page.pendingSendId)
                return
            page.sending = false
            page.pendingSendId = ""
            // Another destination in the field by now: the answer says
            // which it is for, never passing for the new one's.
            var other = destField.text !== page.sentText
            var said = other ? "\"" + page.sentText.trim() + "\": " : ""
            page.resultText = ok ? said + (output.length ? output : qsTr("OK"))
                                 : qsTr("Send failed: %1").arg(said + errorMessage)
        }
    }

    // Preview is local parsing and needs no configuration.
    Component.onCompleted: {
        if (page.initialText.length > 0) {
            destField.text = page.initialText
            page.preview()
        }
    }

    SilicaFlickable {
        anchors.fill: parent
        contentHeight: column.height

        Column {
            id: column
            width: parent.width
            spacing: Theme.paddingLarge

            PageHeader { title: qsTr("Car Navigation") }

            ConfigErrorBanner { client: teslaClient }

            TextArea {
                id: destField
                width: parent.width
                label: qsTr("Destination")
                placeholderText: qsTr("Paste address, coordinates, or map link")
                // Multi-line: Android shares often arrive as
                // "Name\n\nhttps://..." — keep everything, the parser
                // prefers an embedded map URL over surrounding text.
                // Edited, the preview was of the text before: dropped, a
                // pending one's answer too.
                onTextChanged: {
                    page.previewText = ""
                    page.pendingPreviewId = ""
                    page.previewing = false
                }
            }

            Button {
                anchors.horizontalCenter: parent.horizontalCenter
                text: qsTr("Preview")
                enabled: !page.sending && !page.previewing
                onClicked: page.preview()
            }

            NoteLabel {
                font.pixelSize: Theme.fontSizeSmall
                visible: page.previewText.length > 0
                text: page.previewText
            }

            Button {
                anchors.horizontalCenter: parent.horizontalCenter
                text: qsTr("Send to Car")
                // One command at a time, any page's (Rust refuses one then).
                enabled: teslaClient.configReady && !page.sending && !teslaClient.actionRunning
                onClicked: page.send()
            }

            BusyIndicator {
                anchors.horizontalCenter: parent.horizontalCenter
                running: page.sending
                visible: running
            }

            NoteLabel {
                font.pixelSize: Theme.fontSizeSmall
                color: Theme.secondaryHighlightColor
                visible: page.resultText.length > 0
                text: page.resultText
            }

            SectionHeader { text: qsTr("Notes") }

            NoteLabel {
                // With a Tesla login, a destination away from the car goes
                // through Tesla's servers (core.rs share_destination).
                text: teslaClient && teslaClient.remoteMode === "fleet_api" && teslaClient.remoteUsable
                      ? qsTr("Near the car this uses Bluetooth, like lock/unlock. " +
                             "Away from it, the destination goes through Tesla's " +
                             "servers, as set up in Settings.")
                      : qsTr("This uses Bluetooth, like lock/unlock — the car must " +
                             "be in range, no internet needed on either side.")
            }

            NoteLabel {
                text: qsTr("Coordinates are sent exactly; addresses and links are " +
                           "looked up by the car itself, so unusual spellings may " +
                           "resolve differently than on your phone. From Android " +
                           "apps: copy the address or link, then paste it above.")
            }
        }
    }
}
