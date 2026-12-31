import QtQuick 2.6
import Sailfish.Silica 1.0
import "../js/PhoneKeyState.js" as PhoneKey
import "../components"

Page {
    id: page
    property var teslaClient

    // Configuration comes from TeslaClient. configReady gates Generate Key:
    // clicking it before the load finished would run with no knowledge of
    // an already-enrolled key.
    readonly property string publicKeyPem: teslaClient ? teslaClient.publicKeyPem : ""
    readonly property string vin: teslaClient ? teslaClient.vin : ""
    readonly property bool hasVin: vin.length > 0
    readonly property bool configReady: teslaClient ? teslaClient.configReady : false
    // This page's own request running (its ID), "" if none. A page opened
    // during another's request shows that one's answer too.
    property string keyRequest: ""
    property string pairRequest: ""
    readonly property bool generating: keyRequest.length > 0
    readonly property bool pairing: pairRequest.length > 0
    // Any command running, this page's or another's (a pairing started
    // from a page since closed): Rust would refuse a new one as busy.
    // While "Replacing key" counts down too: what starts then would hold
    // the one command's place, and the replacement be refused.
    readonly property bool busy: (teslaClient ? teslaClient.actionRunning : false) || replacing.counting
    // Set when Rust says the stored key can't be used (unreadable, or not
    // the public key on file): only replacing it (generateKey(true))
    // recovers. Any other failure, "busy" included, keeps the key.
    property bool keyFailed: false
    property string pairStatus: ""

    // Whether `requestId` is one this page shows: its own, or any while it
    // has none of its own running.
    function answers(own, requestId) {
        return own.length === 0 || own === requestId
    }

    Connections {
        target: teslaClient
        onKeyGenerated: {
            if (!page.answers(page.keyRequest, requestId))
                return
            page.keyRequest = ""
            // Unusable until replaced: a replacement refused (busy) leaves
            // it so, and Replace Key stays.
            if (ok)
                page.keyFailed = false
            else if (unusable)
                page.keyFailed = true
            // TeslaClient republishes hasKey/publicKeyPem from the new config.
            teslaClient.refreshConfig()
            if (ok) {
                page.pairStatus = qsTr("Key generated. Tap \"Pair with Vehicle\", then tap your NFC card on the center console when prompted on the car's screen.")
            } else {
                page.pairStatus = qsTr("Key generation failed: %1").arg(errorMessage)
            }
        }
        onPaired: {
            if (!page.answers(page.pairRequest, requestId))
                return
            page.pairRequest = ""
            page.pairStatus = ok ? (qsTr("Paired.") + "\n" + output) : qsTr("Pairing failed: %1").arg(errorMessage)
            if (ok)
                teslaClient.refreshConfig()
        }
    }

    // The ID is set before submitting: a submit that fails answers at once.
    function generate(force) {
        page.keyRequest = teslaClient.newRequestId("pairing:generate_key", page.vin)
        teslaClient.generateKey(page.keyRequest, force)
    }

    function pair() {
        page.pairStatus = qsTr("Requesting pairing over BLE - approve on the car's touchscreen / NFC card now.")
        page.pairRequest = teslaClient.newRequestId("pairing:pair", page.vin)
        teslaClient.pair(page.pairRequest)
    }

    RemorsePopup { id: replaceRemorse }
    RemorseGuard {
        id: replacing
        popup: replaceRemorse
    }

    SilicaFlickable {
        anchors.fill: parent
        contentHeight: column.height

        Column {
            id: column
            width: parent.width
            spacing: Theme.paddingLarge

            PageHeader { title: qsTr("Pairing & Keys") }

            ConfigErrorBanner { client: teslaClient }

            NoteLabel {
                text: qsTr("Set the VIN in Settings first. Then generate a key, then pair it with the car over BLE - you'll need to be next to the vehicle and tap the NFC card on the center console to approve.")
            }

            Label {
                anchors.left: parent.left
                anchors.right: parent.right
                anchors.margins: Theme.horizontalPageMargin
                wrapMode: Text.Wrap
                // May quote BlueZ or the car: never markup.
                textFormat: Text.PlainText
                text: teslaClient.phoneKeyStatus.length > 0
                      ? teslaClient.phoneKeyStatus
                      : qsTr("Phone key starting...")
                font.pixelSize: Theme.fontSizeSmall
                color: PhoneKey.isError(teslaClient.phoneKeyLink)
                       ? Theme.highlightColor
                       : Theme.secondaryHighlightColor
            }

            NoteLabel {
                text: qsTr("Phone-key logs: %1").arg("Documents/ElectricEel/phone-key-YYYY-MM-DD.log")
            }

            BusyIndicator {
                anchors.horizontalCenter: parent.horizontalCenter
                // Spins until the first GetConfig reply lands (configReady
                // gates the Generate Key button) so the disabled button reads
                // as "still loading" rather than "broken".
                running: !page.configReady && teslaClient.configError.length === 0
                visible: running
            }

            Button {
                anchors.horizontalCenter: parent.horizontalCenter
                text: page.generating ? qsTr("Generating...") : qsTr("Generate Key")
                // Gated on configReady: clicking Generate Key before the
                // config loads would run without knowing a key already
                // exists. Also disabled while any command runs (a pairing
                // too): Rust would refuse it as busy.
                enabled: page.configReady && !page.busy
                onClicked: page.generate(false)
            }

            // Recovery for a key the core refused to reuse (unreadable or
            // mismatched files). Replacing unpairs this phone, so it is
            // confirmed with a cancellable remorse timer.
            Button {
                anchors.horizontalCenter: parent.horizontalCenter
                visible: page.keyFailed
                text: qsTr("Replace Key")
                enabled: page.configReady && !page.busy
                onClicked: replacing.execute(qsTr("Replacing key"), function() { page.generate(true) })
            }

            Label {
                anchors.left: parent.left
                anchors.right: parent.right
                anchors.margins: Theme.horizontalPageMargin
                wrapMode: Text.WrapAnywhere
                visible: page.publicKeyPem.length > 0
                font.pixelSize: Theme.fontSizeExtraSmall
                font.family: "monospace"
                text: page.publicKeyPem
            }

            Button {
                anchors.horizontalCenter: parent.horizontalCenter
                text: page.pairing ? qsTr("Waiting for NFC tap...") : qsTr("Pair with Vehicle")
                // VIN gate: pairing without a VIN can never succeed (the
                // session needs it for the BLE handshake).
                enabled: page.configReady && !page.busy && page.publicKeyPem.length > 0 && page.hasVin
                onClicked: page.pair()
            }

            BusyIndicator {
                anchors.horizontalCenter: parent.horizontalCenter
                running: page.pairing
                visible: running
            }

            NoteLabel {
                color: Theme.primaryColor
                text: page.pairStatus
            }

            SectionHeader { text: qsTr("Enrolled Keys") }

            // The car's keys, readable, on the page that names and removes
            // them.
            Button {
                anchors.horizontalCenter: parent.horizontalCenter
                text: qsTr("List Enrolled Keys")
                enabled: page.configReady && page.hasVin && !page.busy
                onClicked: pageStack.push(Qt.resolvedUrl("KeysPage.qml"), {
                    teslaClient: teslaClient,
                    title: qsTr("Enrolled Keys")
                })
            }
        }
    }
}
