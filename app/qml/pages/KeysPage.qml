import QtQuick 2.6
import Sailfish.Silica 1.0
import "../js/CommandCatalog.js" as Catalog
import "../js/CommandText.js" as CommandText
import "../js/CommandResult.js" as Result

// The keys enrolled in the car (list-keys), readable: the name given here
// (the car keeps none), role, type and a short fingerprint, this phone's own
// key marked. A key is renamed or removed with a long press (not this
// phone's: removing it would end the phone key), one is added from the
// pull-down menu.
Page {
    id: page
    property var teslaClient
    property string title

    property var keys: []
    property bool loaded: false
    // The command running now: "list-keys", "add-key" or "remove-key".
    property string running: ""
    property string requestId: ""
    property string status: ""
    property bool statusOk: true

    function run(commandId, values) {
        page.running = commandId
        page.requestId = teslaClient.newRequestId("keys:" + commandId, teslaClient.vin)
        teslaClient.runCommand(page.requestId, commandId, values, false)
    }

    function refresh() {
        page.status = ""
        run("list-keys", [])
    }

    // The name the key being added gets once the car has it.
    property string pendingKey: ""
    property string pendingName: ""

    function addKey() {
        var def = JSON.parse(JSON.stringify(Catalog.findCommand("add-key")))
        // The name is ElectricEel's, not add-key's: taken off before it runs.
        def.args.unshift({ name: "NAME", type: "string", optional: true,
                           label: qsTr("Name"), placeholder: qsTr("e.g. Garage tablet") })
        var dialog = pageStack.push(Qt.resolvedUrl("ArgumentDialog.qml"), { commandDef: def })
        dialog.accepted.connect(function() {
            var values = dialog.values.slice(1)
            page.pendingName = String(dialog.values[0] || "").trim()
            page.pendingKey = values[0]
            page.status = ""
            page.run("add-key", values)
        })
    }

    function renameKey(point, name) {
        var def = { id: "rename-key", label: qsTr("Rename key"), args: [
            { name: "NAME", type: "string", optional: true, def: name,
              label: qsTr("Name"), placeholder: qsTr("e.g. Garage tablet") }] }
        var dialog = pageStack.push(Qt.resolvedUrl("ArgumentDialog.qml"), { commandDef: def })
        dialog.accepted.connect(function() {
            teslaClient.setKeyName(point, String(dialog.values[0] || ""))
        })
    }

    function finished(ok, stdOut, error) {
        var command = page.running
        page.running = ""
        page.requestId = ""
        if (command === "list-keys") {
            if (ok) {
                try {
                    page.keys = Result.keys(stdOut, teslaClient.publicKeyPem)
                    page.loaded = true
                } catch (e) {
                    page.status = qsTr("The car's answer could not be read")
                    page.statusOk = false
                }
            } else {
                page.status = error
                page.statusOk = false
            }
            return
        }
        if (ok && command === "add-key" && page.pendingName.length > 0)
            teslaClient.setKeyName(page.pendingKey, page.pendingName)
        page.pendingKey = ""
        page.pendingName = ""
        page.statusOk = ok
        page.status = ok ? (command === "add-key" ? qsTr("Key added") : qsTr("Key removed")) : error
        if (ok)
            run("list-keys", [])
    }

    Connections {
        target: page.teslaClient
        onCommandFinished: {
            if (requestId === page.requestId)
                page.finished(ok, stdOut, CommandText.failure(stdErr, exitCode))
        }
        onCommandError: {
            if (requestId === page.requestId)
                page.finished(false, "", message)
        }
    }

    Component.onCompleted: refresh()

    SilicaListView {
        id: list
        objectName: "keyList"
        anchors.fill: parent
        model: page.keys

        PullDownMenu {
            busy: page.running.length > 0
            MenuItem {
                text: qsTr("Add key")
                enabled: page.running.length === 0
                onClicked: page.addKey()
            }
            MenuItem {
                text: qsTr("Refresh")
                enabled: page.running.length === 0
                onClicked: page.refresh()
            }
        }

        header: Column {
            width: list.width
            PageHeader { title: page.title }
            Label {
                x: Theme.horizontalPageMargin
                width: parent.width - 2 * Theme.horizontalPageMargin
                visible: text.length > 0
                wrapMode: Text.Wrap
                font.pixelSize: Theme.fontSizeExtraSmall
                color: page.statusOk ? Theme.highlightColor : Theme.errorColor
                text: page.running === "list-keys" ? qsTr("Reading the car's keys...")
                      : page.running === "add-key" ? qsTr("Adding the key...")
                      : page.running === "remove-key" ? qsTr("Removing the key...")
                      : page.status
            }
        }

        delegate: ListItem {
            id: item
            contentHeight: Theme.itemSizeMedium
            menu: modelData.own ? null : keyMenu

            property string name: modelData.own ? qsTr("This phone")
                                  : (page.teslaClient.keyNames[modelData.pointHex] || "")

            function remove() {
                var point = modelData.pointHex
                remorseAction(qsTr("Removing key"), function() { page.run("remove-key", [point]) })
            }

            Column {
                x: Theme.horizontalPageMargin
                width: parent.width - 2 * Theme.horizontalPageMargin
                anchors.verticalCenter: parent.verticalCenter
                Label {
                    width: parent.width
                    truncationMode: TruncationMode.Fade
                    color: modelData.own ? Theme.highlightColor : Theme.primaryColor
                    text: item.name.length > 0 ? item.name : modelData.role + " · " + modelData.type
                }
                Label {
                    width: parent.width
                    truncationMode: TruncationMode.Fade
                    font.pixelSize: Theme.fontSizeExtraSmall
                    color: Theme.secondaryColor
                    text: item.name.length > 0
                          ? modelData.role + " · " + modelData.type + " · " + modelData.fingerprint
                          : modelData.fingerprint
                }
            }

            Component {
                id: keyMenu
                ContextMenu {
                    MenuItem {
                        text: qsTr("Rename")
                        onClicked: page.renameKey(modelData.pointHex, item.name)
                    }
                    MenuItem {
                        text: qsTr("Remove")
                        enabled: page.running.length === 0
                        onClicked: item.remove()
                    }
                }
            }
        }

        ViewPlaceholder {
            enabled: page.keys.length === 0 && page.running.length === 0
            text: page.loaded ? qsTr("No keys") : qsTr("Keys not read")
            hintText: page.loaded ? "" : qsTr("Pull down to try again, once the phone key is connected to the car")
        }

        BusyIndicator {
            anchors.centerIn: parent
            size: BusyIndicatorSize.Large
            running: page.running === "list-keys" && page.keys.length === 0
        }

        VerticalScrollDecorator {}
    }
}
