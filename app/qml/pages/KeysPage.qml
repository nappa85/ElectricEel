import QtQuick 2.6
import Sailfish.Silica 1.0
import "../js/CommandCatalog.js" as Catalog
import "../js/CommandResult.js" as Result
import "../components"

// The keys enrolled in the car (list-keys), readable: the name given here
// (the car keeps none), role, type and a short fingerprint, this phone's own
// key marked. A key is renamed or removed with a long press (not this
// phone's: removing it would end the phone key), one is added from the
// pull-down menu.
CarListPage {
    id: page
    readonly property var keys: page.items

    // What the core keeps as a key's name (core.rs set_key_name): one line
    // of up to 64 characters. Refused there, a name would only be logged.
    readonly property var keyNamePattern: /^[^\x00-\x1f\x7f]{0,64}$/

    prefix: "keys"
    listName: "keyList"
    readCommand: "list-keys"
    readReply: function (stdOut) { return Result.keys(stdOut, page.teslaClient.publicKeyHex) }
    runningTexts: ({ "read": qsTr("Reading the car's keys..."), "add-key": qsTr("Adding the key..."),
                     "remove-key": qsTr("Removing the key...") })
    doneTexts: ({ "add-key": qsTr("Key added"), "remove-key": qsTr("Key removed") })
    addText: qsTr("Add key")
    emptyText: qsTr("No keys")
    notReadText: qsTr("Keys not read")

    onAddRequested: page.addKey()

    // A name (a rename, or given with an add) not saved; saved after all
    // (a rename tried again), its failure is over.
    KeyNameFailure {
        client: page.teslaClient
        onFailed: {
            page.statusOk = false
            page.message = message
        }
        onCleared: {
            page.statusOk = true
            page.message = ""
        }
    }

    function addKey() {
        var def = Catalog.copyCommand(Catalog.findCommand("add-key"))
        // The name is ElectricEel's, not add-key's: taken off before it runs.
        def.args.unshift({ name: "NAME", type: "string", optional: true, pattern: page.keyNamePattern,
                           label: qsTr("Name"), placeholder: qsTr("e.g. Garage tablet") })
        var dialog = pageStack.push(Qt.resolvedUrl("ArgumentDialog.qml"), { commandDef: def, teslaClient: page.teslaClient })
        dialog.accepted.connect(function() {
            var values = dialog.values.slice(1)
            page.message = ""
            // The name goes with the add: the core reads the key once,
            // and names the point the car got once it has it.
            page.run("add-key", "add-key", values,
                     { keyName: String(dialog.values[0] || "").trim() })
        })
    }

    function renameKey(point, name) {
        var def = { id: "rename-key", label: qsTr("Rename key"), args: [
            { name: "NAME", type: "string", optional: true, def: name, pattern: page.keyNamePattern,
              label: qsTr("Name"), placeholder: qsTr("e.g. Garage tablet") }] }
        // No client: a rename changes this phone's settings only, and
        // does not wait for a car command (`ArgumentDialog.waiting`).
        var dialog = pageStack.push(Qt.resolvedUrl("ArgumentDialog.qml"), { commandDef: def })
        dialog.accepted.connect(function() {
            teslaClient.setKeyName(point, String(dialog.values[0] || ""))
        })
    }

    delegate: ListItem {
        id: item
        contentHeight: Theme.itemSizeMedium
        menu: modelData.own ? null : keyMenu

        property string name: modelData.own ? qsTr("This phone")
                              : (page.teslaClient.keyNames[modelData.pointHex] || "")

        function remove() {
            var point = modelData.pointHex
            page.afterRemorse(qsTr("Removing key"), function() { page.run("remove-key", "remove-key", [point]) })
        }

        Column {
            x: Theme.horizontalPageMargin
            width: parent.width - 2 * Theme.horizontalPageMargin
            anchors.verticalCenter: parent.verticalCenter
            Label {
                width: parent.width
                truncationMode: TruncationMode.Fade
                color: modelData.own ? Theme.highlightColor : Theme.primaryColor
                // A key's name is the user's text, not markup.
                textFormat: Text.PlainText
                text: item.name.length > 0 ? item.name : modelData.role + " · " + modelData.type
            }
            Label {
                width: parent.width
                truncationMode: TruncationMode.Fade
                font.pixelSize: Theme.fontSizeExtraSmall
                color: Theme.secondaryColor
                textFormat: Text.PlainText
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
                    enabled: page.idle
                    onClicked: item.remove()
                }
            }
        }
    }
}
