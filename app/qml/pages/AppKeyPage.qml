import QtQuick 2.6
import Sailfish.Silica 1.0
import "../js/CommandResult.js" as Result
import "../components"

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
    // Found by a second link for the same domain (harbour-electric-eel.qml).
    objectName: "appKeyPage"
    property var teslaClient
    property string domain

    // The key's point, hex, once fetched.
    property string key: ""
    // "fetch", "add" or "" while nothing runs.
    readonly property string running: page.fetchRequest.length > 0 ? "fetch" : commands.running
    property string fetchRequest: ""
    property string message: ""
    property bool statusOk: true
    property bool added: false

    // Another car: the key was added to the car before, not to this one.
    // (An add under way is dropped by `commands`, `cancelled`.)
    readonly property string vin: teslaClient ? teslaClient.vin : ""
    onVinChanged: {
        page.added = false
        page.statusOk = true
        page.message = ""
    }

    function fetch() {
        page.message = ""
        page.fetchRequest = teslaClient.newRequestId("appkey:fetch", teslaClient.vin)
        teslaClient.fetchAppKey(page.fetchRequest, page.domain)
    }

    function add() {
        page.message = ""
        // The car keeps no names: the Keys page shows this one by its
        // app's domain, unless it has a name already (added again, a name
        // the user gave stays). The name goes with the add, so leaving the
        // page before it ends does not lose it.
        commands.run("add", "add-key", [page.key, "fm", "unknown"],
                     { keyName: teslaClient.keyNames[page.key] ? "" : page.keyName(page.domain) })
    }

    CommandRunner {
        id: commands
        client: page.teslaClient
        prefix: "appkey"
        onFinished: page.addFinished(ok, error)
    }

    function addFinished(ok, error) {
        page.statusOk = ok
        page.added = ok
        page.message = ok ? qsTr("Key added. The car lists it under Locks.") : error
    }

    // The key is added, its name not saved; saved after all, the add's
    // success is said again.
    KeyNameFailure {
        client: page.teslaClient
        onFailed: {
            page.statusOk = false
            page.message = message
        }
        // Not cleared by a later save: this page names no key itself, and
        // one saved since is another's (Rust says not which).
    }

    Connections {
        target: page.teslaClient
        ignoreUnknownSignals: true
        onAppKeyFetched: {
            if (requestId !== page.fetchRequest)
                return
            page.fetchRequest = ""
            page.key = ok ? key : ""
            page.statusOk = ok
            page.message = ok ? "" : qsTr("The key of %1 could not be read: %2").arg(page.domain).arg(errorMessage)
        }
    }

    // The domain as the key's name, within what the core keeps (64
    // characters, core.rs set_key_name): a longer one is cut, with "…".
    function keyName(domain) {
        return domain.length <= 64 ? domain : domain.slice(0, 63) + "…"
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

            NoteLabel {
                font.pixelSize: Theme.fontSizeMedium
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

            NoteLabel {
                text: qsTr("Added as Tesla's own app adds it: a fleet manager key, which controls the car but cannot manage keys.")
            }

            Button {
                anchors.horizontalCenter: parent.horizontalCenter
                text: page.key.length > 0 ? qsTr("Add to the car") : qsTr("Try again")
                visible: !page.added
                enabled: page.running.length === 0 && commands.idle
                onClicked: page.key.length > 0 ? page.add() : page.fetch()
            }

            BusyIndicator {
                anchors.horizontalCenter: parent.horizontalCenter
                size: BusyIndicatorSize.Medium
                running: page.running.length > 0
                visible: running
            }

            NoteLabel {
                visible: text.length > 0
                font.pixelSize: Theme.fontSizeMedium
                color: page.statusOk ? Theme.highlightColor : Theme.errorColor
                text: page.running === "add" ? qsTr("Adding the key...") : page.message
            }

            NoteLabel {
                visible: !page.added
                text: qsTr("The phone adds the key over Bluetooth: the phone key must be connected to the car.")
            }
        }
    }
}
