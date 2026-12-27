import QtQuick 2.6
import Sailfish.Silica 1.0
import "../js/CommandText.js" as CommandText
import "../js/CommandResult.js" as Result

// An app (Home Assistant's Tesla Fleet, for one) asked for a key with a
// tesla.com/_ak/<domain> link: the key its domain publishes is added to the
// car as Tesla's own app adds it, a fleet manager key with no form factor
// (seen in the car's key list after Tesla's app enrolled one; with an owner
// cloud key, Tesla's servers did not report the key paired, and Fleet
// Telemetry refused the car). A fleet manager cannot add or remove keys. The
// phone signs the add-key with its owner key, so the phone key must be
// connected to the car.
Page {
    id: page
    property var teslaClient
    property string domain

    // The key's point, hex, once fetched.
    property string key: ""
    // "fetch", "add" or "" while nothing runs.
    property string running: ""
    property string requestId: ""
    property string status: ""
    property bool statusOk: true
    property bool added: false

    function fetch() {
        page.status = ""
        page.running = "fetch"
        page.requestId = teslaClient.newRequestId("appkey:fetch", teslaClient.vin)
        teslaClient.fetchAppKey(page.requestId, page.domain)
    }

    function add() {
        page.status = ""
        page.running = "add"
        page.requestId = teslaClient.newRequestId("appkey:add-key", teslaClient.vin)
        teslaClient.runCommand(page.requestId, "add-key",
                               [page.key, "fm", "unknown"], false)
    }

    Connections {
        target: page.teslaClient
        onAppKeyFetched: {
            if (requestId !== page.requestId)
                return
            page.running = ""
            page.requestId = ""
            page.key = ok ? key : ""
            page.statusOk = ok
            page.status = ok ? "" : qsTr("The key of %1 could not be read: %2").arg(page.domain).arg(errorMessage)
        }
        onCommandFinished: {
            if (requestId !== page.requestId)
                return
            page.running = ""
            page.requestId = ""
            page.statusOk = ok
            page.added = ok
            // The car keeps no names: the Keys page shows this one by its
            // app's domain.
            if (ok)
                teslaClient.setKeyName(page.key, page.domain)
            page.status = ok ? qsTr("Key added. The car lists it under Locks.")
                             : CommandText.failure(stdErr, exitCode)
        }
        onCommandError: {
            if (requestId !== page.requestId)
                return
            page.running = ""
            page.requestId = ""
            page.statusOk = false
            page.status = message
        }
    }

    Component.onCompleted: fetch()

    SilicaFlickable {
        anchors.fill: parent
        contentHeight: column.height + Theme.paddingLarge

        Column {
            id: column
            width: parent.width
            spacing: Theme.paddingMedium

            PageHeader { title: qsTr("Add App Key") }

            Label {
                x: Theme.horizontalPageMargin
                width: parent.width - 2 * Theme.horizontalPageMargin
                wrapMode: Text.Wrap
                textFormat: Text.PlainText
                color: Theme.highlightColor
                text: qsTr("%1 asks for a key to your car. Once added, that app can send commands to the car through Tesla's servers. Add it only if you set up that app yourself.").arg(page.domain)
            }

            DetailItem {
                label: qsTr("App")
                value: page.domain
            }
            DetailItem {
                label: qsTr("Key")
                value: page.key.length > 0 ? Result.fingerprint(page.key)
                       : page.running === "fetch" ? qsTr("Reading...") : "-"
            }

            Label {
                x: Theme.horizontalPageMargin
                width: parent.width - 2 * Theme.horizontalPageMargin
                wrapMode: Text.Wrap
                font.pixelSize: Theme.fontSizeExtraSmall
                color: Theme.secondaryColor
                text: qsTr("Added as Tesla's own app adds it: a fleet manager key, which controls the car but cannot manage keys.")
            }

            Button {
                anchors.horizontalCenter: parent.horizontalCenter
                text: page.key.length > 0 ? qsTr("Add to the car") : qsTr("Try again")
                visible: !page.added
                enabled: page.running.length === 0
                onClicked: page.key.length > 0 ? page.add() : page.fetch()
            }

            BusyIndicator {
                anchors.horizontalCenter: parent.horizontalCenter
                size: BusyIndicatorSize.Medium
                running: page.running.length > 0
                visible: running
            }

            Label {
                x: Theme.horizontalPageMargin
                width: parent.width - 2 * Theme.horizontalPageMargin
                visible: text.length > 0
                wrapMode: Text.Wrap
                textFormat: Text.PlainText
                color: page.statusOk ? Theme.highlightColor : Theme.errorColor
                text: page.running === "add" ? qsTr("Adding the key...") : page.status
            }

            Label {
                x: Theme.horizontalPageMargin
                width: parent.width - 2 * Theme.horizontalPageMargin
                visible: !page.added
                wrapMode: Text.Wrap
                font.pixelSize: Theme.fontSizeExtraSmall
                color: Theme.secondaryColor
                text: qsTr("The phone adds the key over Bluetooth: the phone key must be connected to the car.")
            }
        }
    }
}
