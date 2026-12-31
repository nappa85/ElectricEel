import QtQuick 2.6
import Sailfish.Silica 1.0
import "../js/Loading.js" as Loading
import Nemo.DBus 2.0
import "../js/VehicleState.js" as VState
import "../js/CoverActions.js" as CoverActions
import "../components"

Page {
    id: page
    property var teslaClient

    property string statusText: qsTr("Loading current configuration...")

    // An outcome said (a save's or an export's, done or failed): the
    // configuration read again after it does not replace it with the key's
    // state. The next save or export says its own.
    property bool outcomeShown: false
    // The setting whose failure is said (`setting_not_saved`'s), if one is.
    property string failedSetting: ""
    // What the status line says when nothing else is: the key's state.
    property string keyStatusText: ""
    // Set while onConfigLoaded is repopulating the form so programmatic
    // field updates are not mistaken for user edits.
    property bool loadingConfig: false
    // "What's new" asked for from About.
    property string changelogRequest: ""
    // False until the first GetConfig reply actually lands. refreshConfig()
    // (below) is async - every field starts at its blank/default value, so
    // opening Settings and hitting Save before the reply arrives submitted
    // those defaults, including an empty VIN, and a blank VIN is treated as
    // "clear the VIN" further down the pipe (validate_config accepts it -
    // see helper/src/config.rs). That silently wiped a previously-configured
    // VIN. Gating Save on this makes that submission impossible instead of
    // just unlikely.
    property bool configReady: false
    property bool configLoading: true
    property string savedModel: ""
    // A name typed in the field and not sent (Rename) yet.
    property bool vehicleNameDirty: false
    // The fields Save saves, by name: edited since the configuration was
    // shown (a field edited is not overwritten by a reload).
    property var edited: ({})
    // The fields as Save sent them: one edited again while the save waited
    // stays edited when it is answered.
    property var sentValues: null

    // The fields Save saves: each one's name, item, the item's property, and
    // the value a configuration (`onConfigLoaded`'s) gives it. A field added
    // here is loaded, kept while edited and saved like the others.
    function savedFields() {
        return [
            { name: "vin", item: vinField, property: "text",
              loaded: function(config) { return config.vin } },
            { name: "model", item: modelField, property: "currentIndex",
              // The id kept for Save while the model is not picked ("" Auto).
              loaded: function(config) {
                  page.savedModel = config.model
                  return VState.modelIndex(config.model)
              } },
            { name: "keyName", item: keyNameField, property: "text",
              loaded: function(config) { return config.keyName } },
            { name: "connectTimeout", item: connectTimeoutSlider, property: "value",
              loaded: function(config) { return config.connectTimeoutSec } },
            { name: "commandTimeout", item: commandTimeoutSlider, property: "value",
              loaded: function(config) { return config.commandTimeoutSec } },
            { name: "coverLeft", item: coverLeftField, property: "currentIndex",
              loaded: function(config) { return CoverActions.indexOf(config.coverLeftAction, 0) } },
            { name: "coverRight", item: coverRightField, property: "currentIndex",
              loaded: function(config) { return CoverActions.indexOf(config.coverRightAction, 1) } }
        ]
    }

    function markEdited(name) {
        var edited = {}
        for (var key in page.edited)
            edited[key] = page.edited[key]
        edited[name] = true
        page.edited = edited
    }

    function currentValues() {
        var values = {}
        page.savedFields().forEach(function(field) { values[field.name] = field.item[field.property] })
        return values
    }

    // Shows `config` in each field not edited nor being edited. Being
    // edited counts only once a configuration was shown: a field tapped
    // before the first one came holds nothing of its own (what was typed
    // is `edited`), and left empty it would save an empty VIN, which Rust
    // takes for another car.
    function showConfig(config) {
        page.savedFields().forEach(function(field) {
            if (page.edited[field.name] || (page.configReady && field.item.activeFocus))
                return
            field.item[field.property] = field.loaded(config)
        })
    }

    // Saved: a field still as sent follows the configuration again (the
    // reload shows what Rust normalized); one edited since keeps its edit.
    function saved() {
        var sent = page.sentValues || {}
        var now = page.currentValues()
        var edited = {}
        page.savedFields().forEach(function(field) {
            edited[field.name] = !!page.edited[field.name] && now[field.name] !== sent[field.name]
        })
        page.edited = edited
        page.sentValues = null
    }

    function save() {
        // Saved in turn with the car's commands: after one under way over
        // Bluetooth, which may take a while.
        page.outcomeShown = false
        page.statusText = qsTr("Saving...")
        page.sentValues = page.currentValues()
        teslaClient.setConfig(vinField.text, page.edited.model && modelField.currentIndex >= 0 ? VState.MODELS[modelField.currentIndex].id : page.savedModel,
                              keyNameField.text,
                              connectTimeoutSlider.value, commandTimeoutSlider.value,
                              CoverActions.ACTIONS[coverLeftField.currentIndex].id,
                              CoverActions.ACTIONS[coverRightField.currentIndex].id)
    }
    // The car's name is read or set (`nameCommands`); `nameStatus` says
    // how it went.
    readonly property bool naming: !nameCommands.idle
    property string nameStatus: ""
    readonly property bool paired: teslaClient.hasKey && teslaClient.vin.length > 0

    // "address": bluetoothd offers Adapter1.ConnectDevice (started with -E),
    // so the phone key waits for the car without scanning. "scan": it does
    // not. "": not known yet or BlueZ unreachable.
    property string bluetoothWaitMode: ""
    // A systemd drop-in rather than "Experimental = true" in main.conf: on
    // Sailfish every /etc/bluetooth file belongs to the device adaptation
    // package without being marked %config, so an OS update silently
    // replaces it, and BlueZ reads no main.conf.d. ExecStart is the stock
    // line (checked on Sailfish OS 5.2, BlueZ 5.87) plus -E.
    readonly property string experimentalDropIn:
        "/etc/systemd/system/bluetooth.service.d/electriceel-experimental.conf"
    readonly property string experimentalCommand:
        "mkdir -p /etc/systemd/system/bluetooth.service.d && " +
        "printf '[Service]\\nExecStart=\\nExecStart=/usr/libexec/bluetooth/bluetoothd -n -E $TRACING\\n' " +
        "> " + experimentalDropIn + " && " +
        "systemctl daemon-reload && systemctl restart bluetooth"
    readonly property string experimentalUndoCommand:
        "rm -f " + experimentalDropIn + " && " +
        "systemctl daemon-reload && systemctl restart bluetooth"

    DBusInterface {
        id: bluezIntrospect
        bus: DBus.SystemBus
        service: "org.bluez"
        path: "/org/bluez"
        iface: "org.freedesktop.DBus.Introspectable"
    }

    // ConnectDevice is an experimental BlueZ method: it is only on the
    // adapters when bluetoothd runs with -E. That flag is daemon-wide, so
    // the first adapter answers for all of them.
    function probeBluetoothWaitMode() {
        bluezIntrospect.path = "/org/bluez"
        bluezIntrospect.typedCall("Introspect", [], function(xml) {
            var adapter = /<node name="(hci[0-9]+)"/.exec(xml)
            if (!adapter) {
                page.bluetoothWaitMode = ""
                return
            }
            bluezIntrospect.path = "/org/bluez/" + adapter[1]
            bluezIntrospect.typedCall("Introspect", [], function(adapterXml) {
                page.bluetoothWaitMode = adapterXml.indexOf('"ConnectDevice"') >= 0 ? "address" : "scan"
            }, function() { page.bluetoothWaitMode = "" })
        }, function() { page.bluetoothWaitMode = "" })
    }

    // Shows the switches as saved (each takes effect at once, below).
    function showSwitches() {
        Loading.during(page, function() {
            sleepSwitch.checked = teslaClient.phoneMaySleep
            updateSwitch.checked = teslaClient.updateCheck
            notificationSwitch.checked = teslaClient.notificationEnabled
            var actions = teslaClient.notificationActions
            for (var i = 0; i < notificationActionFields.count; i++) {
                var field = notificationActionFields.itemAt(i)
                if (field)
                    field.currentIndex = i < actions.length ? CoverActions.indexOf(actions[i], -1) + 1 : 0
            }
        })
    }

    // Notification settings take effect at once, like any Sailfish switch;
    // Rust echoes the saved state back through notificationSettingsChanged.
    function applyNotificationSettings() {
        if (page.loadingConfig)
            return
        teslaClient.setNotificationSettings(notificationSwitch.checked, page.chosenNotificationActions())
    }

    // Applies at once, like the notification settings; Rust echoes the saved
    // value back through phoneMaySleepChanged.
    function applyKeepAwake() {
        if (page.loadingConfig)
            return
        teslaClient.setPhoneMaySleep(sleepSwitch.checked)
    }

    // Applies at once; Rust echoes the saved value back through
    // updateCheckChanged.
    function applyUpdateCheck() {
        if (page.loadingConfig)
            return
        teslaClient.setUpdateCheck(updateSwitch.checked)
    }

    function chosenNotificationActions() {
        var actions = []
        for (var i = 0; i < notificationActionFields.count; i++) {
            var field = notificationActionFields.itemAt(i)
            if (field && field.currentIndex > 0)
                actions.push(CoverActions.ACTIONS[field.currentIndex - 1].id)
        }
        return actions
    }

    function runNameCommand(cmd, args, pendingText) {
        page.nameStatus = pendingText
        nameCommands.run(cmd, cmd, args)
    }

    CommandRunner {
        id: nameCommands
        client: page.teslaClient
        prefix: "settings"
        onFinished: {
            page.nameStatus = ok ? qsTr("Done") : error
            // Read: the car's name (its answer: the configuration saying
            // it comes after) shown, even the one known already (no change
            // said then), over a name typed and not sent.
            if (ok && what === "vehicle-name")
                vehicleNameField.text = stdOut.trim().length > 0 ? stdOut.trim() : teslaClient.vehicleName
        }
        // Another car: what was under way was the car before's.
        onCancelled: page.nameStatus = ""
    }

    Connections {
        target: teslaClient
        onConfigLoaded: {
            var config = {
                vin: teslaClient.vin, model: teslaClient.model, keyName: teslaClient.keyName,
                connectTimeoutSec: teslaClient.connectTimeoutSec,
                commandTimeoutSec: teslaClient.commandTimeoutSec,
                coverLeftAction: teslaClient.coverLeftAction,
                coverRightAction: teslaClient.coverRightAction
            }
            Loading.during(page, function() { page.showConfig(config) })
            // The switches too: a choice Rust dropped (a notification
            // action chosen twice) changes no property, so says nothing.
            page.showSwitches()
            page.configReady = true
            page.configLoading = false
            page.keyStatusText = teslaClient.hasKey ? qsTr("Key on file") : qsTr("No key yet - use Pair Vehicle from the main menu")
            if (!page.outcomeShown)
                page.statusText = page.keyStatusText
        }
        onConfigLoadError: {
            page.configLoading = false
            page.configReady = false
            page.statusText = message
        }
        onConfigSaved: {
            page.statusText = ok ? qsTr("Saved") : qsTr("Save failed: %1").arg(errorMessage)
            page.outcomeShown = true
            page.failedSetting = ""
            if (!ok) {
                // Nothing pending: Save may be pressed again.
                page.sentValues = null
                return
            }
            page.saved()
            teslaClient.refreshConfig()
        }
        // The car's name, read or set: shown, unless a name is being typed
        // or was typed and not sent yet (Read and Rename clear that).
        onVehicleNameChanged: {
            if (!vehicleNameField.activeFocus && !page.vehicleNameDirty)
                vehicleNameField.text = teslaClient.vehicleName
        }
        // Saved after all (a switch tried again): its failure is over; not
        // another's (an export, the changelog, another setting).
        onSettingSaved: {
            if (!page.outcomeShown || page.failedSetting !== setting)
                return
            page.outcomeShown = false
            page.failedSetting = ""
            page.statusText = page.keyStatusText
        }
        // Not saved: the switches show what is.
        onSettingNotSaved: {
            page.statusText = qsTr("Save failed: %1").arg(errorMessage)
            page.outcomeShown = true
            page.failedSetting = setting
            page.showSwitches()
            // Only the way out of range's own failure resets its box: an
            // unsaved choice there is not another setting's to drop.
            if (setting === "set_remote")
                remoteSettings.showRemote(teslaClient.remoteMode)
        }
        onNotificationSettingsChanged: page.showSwitches()
        onPhoneMaySleepChanged: page.showSwitches()
        onUpdateCheckChanged: page.showSwitches()
        onChangelogReceived: {
            if (requestId !== page.changelogRequest)
                return
            page.changelogRequest = ""
            // Pushed during a page transition, it would be lost.
            stackGate.run(function() {
                pageStack.push(Qt.resolvedUrl("ChangelogPage.qml"), { releases: releases })
            })
        }
        onChangelogFailed: {
            if (requestId !== page.changelogRequest)
                return
            page.changelogRequest = ""
            page.outcomeShown = true
            page.failedSetting = ""
            page.statusText = qsTr("What's new could not be shown: try again")
        }
        onAutomagicExportFinished: {
            page.outcomeShown = true
            page.failedSetting = ""
            page.statusText = ok
                ? qsTr("Exported to %1. In Automagic, use States → Import to select this folder, then Reload Daemon.").arg(path)
                : qsTr("Automagic export failed: %1").arg(errorMessage)
        }
    }

    Component.onCompleted: {
        // TeslaClient already holds the last configuration: show it at once.
        page.showSwitches()
        page.probeBluetoothWaitMode()
        vehicleNameField.text = teslaClient.vehicleName
        teslaClient.refreshConfig()
    }

    RemorsePopup { id: remorse }

    StackGate {
        id: stackGate
        stack: pageStack
    }

    SilicaFlickable {
        anchors.fill: parent
        contentHeight: column.height

        Column {
            id: column
            width: parent.width
            spacing: Theme.paddingLarge

            PageHeader { title: qsTr("Settings") }

            NoteLabel {
                text: page.statusText
            }

            BusyIndicator {
                anchors.horizontalCenter: parent.horizontalCenter
                // Spins until the first GetConfig reply lands (page.configReady
                // gates the Save button below) so the disabled Save reads as
                // "still loading" rather than "broken".
                running: page.configLoading
                visible: running
            }

            TextField {
                id: vinField
                width: parent.width
                label: qsTr("Vehicle VIN")
                // Not a real-looking VIN on purpose: a placeholder that
                // resembles an actual VIN (e.g. "5YJ3E1EA0PF000000") reads
                // as saved content at a glance on a blank field.
                placeholderText: qsTr("17-character VIN")
                EnterKey.iconSource: "image://theme/icon-m-enter-next"
                // Typing a VIN does not move the model picker: "Auto" already
                // derives the silhouette from the VIN, and preselecting a
                // guess would persist it as an explicit override on Save.
                onTextChanged: {
                    if (page.loadingConfig || (!activeFocus && !page.configReady))
                        return
                    page.markEdited("vin")
                }
            }

            // Model picker for the front-page car graphic. This is a real
            // config override, not just a display setting: the chosen id is
            // persisted (""/"Auto (from VIN)" guesses from the VIN on the
            // front page, anything else forces that model's silhouette). The
            // ids live in sync with helper/src/config.rs's VALID_MODELS.
            ComboBox {
                id: modelField
                width: parent.width
                label: qsTr("Front-page car model")
                description: qsTr("Auto selects the model from the VIN")
                onCurrentIndexChanged: {
                    if (!page.loadingConfig && page.configReady)
                        page.markEdited("model")
                }
                menu: ContextMenu {
                    Repeater {
                        model: VState.MODELS
                        MenuItem { text: modelData.name }
                    }
                }
            }

            TextField {
                id: keyNameField
                width: parent.width
                label: qsTr("Key name")
                placeholderText: qsTr("harbour-electric-eel")
                onTextChanged: {
                    if (!page.loadingConfig && activeFocus)
                        page.markEdited("keyName")
                }
            }

            Slider {
                id: connectTimeoutSlider
                width: parent.width
                label: qsTr("Connect timeout")
                // Max mirrors helper/src/config.rs's MAX_TIMEOUT_SEC (300),
                // so a saved value that high isn't silently clamped down to
                // the old 60 cap and then persisted as 60 on the next Save.
                minimumValue: 5
                maximumValue: 300
                stepSize: 1
                valueText: qsTr("%1 s").arg(value)
                onValueChanged: {
                    if (!page.loadingConfig && page.configReady)
                        page.markEdited("connectTimeout")
                }
            }

            Slider {
                id: commandTimeoutSlider
                width: parent.width
                label: qsTr("Command timeout")
                minimumValue: 2
                maximumValue: 300
                stepSize: 1
                valueText: qsTr("%1 s").arg(value)
                onValueChanged: {
                    if (!page.loadingConfig && page.configReady)
                        page.markEdited("commandTimeout")
                }
            }

            Button {
                anchors.horizontalCenter: parent.horizontalCenter
                text: qsTranslate("FirstPage", "Refresh")
                visible: !page.configReady && !page.configLoading
                onClicked: {
                    page.configLoading = true
                    teslaClient.refreshConfig()
                }
            }

            SectionHeader { text: qsTr("Cover actions") }

            ActionComboBox {
                id: coverLeftField
                label: qsTr("Left action")
                currentIndex: 0
                enabled: page.configReady
                onCurrentIndexChanged: {
                    if (!page.loadingConfig && page.configReady)
                        page.markEdited("coverLeft")
                }
            }

            ActionComboBox {
                id: coverRightField
                label: qsTr("Right action")
                currentIndex: 1
                enabled: page.configReady
                onCurrentIndexChanged: {
                    if (!page.loadingConfig && page.configReady)
                        page.markEdited("coverRight")
                }
            }

            SectionHeader { text: qsTr("Car name") }

            TextField {
                id: vehicleNameField
                width: parent.width
                label: qsTr("Name shown in the car")
                placeholderText: qsTr("Not read from the car yet")
                enabled: page.configReady
                EnterKey.iconSource: "image://theme/icon-m-enter-close"
                EnterKey.onClicked: focus = false
                onTextChanged: {
                    if (!page.loadingConfig && activeFocus)
                        page.vehicleNameDirty = true
                }
            }

            ButtonLayout {
                Button {
                    text: qsTr("Read from car")
                    enabled: page.paired && !page.naming
                    onClicked: {
                        page.vehicleNameDirty = false
                        page.runNameCommand("vehicle-name", [], qsTr("Reading name..."))
                    }
                }
                Button {
                    text: qsTr("Rename car")
                    enabled: page.paired && !page.naming
                             && vehicleNameField.text.trim().length > 0
                             && vehicleNameField.text.trim() !== teslaClient.vehicleName
                    onClicked: {
                        vehicleNameField.focus = false
                        page.vehicleNameDirty = false
                        page.runNameCommand("set-vehicle-name", [vehicleNameField.text.trim()],
                                            qsTr("Renaming car..."))
                    }
                }
            }

            NoteLabel {
                text: page.nameStatus.length > 0 ? page.nameStatus
                      : qsTr("Read over Bluetooth while the car is awake. Renaming changes the name in the car and the Tesla app.")
            }

            SectionHeader { text: qsTr("Phone key") }

            TextSwitch {
                id: sleepSwitch
                text: qsTr("Let the phone sleep while the car is away")
                // Only meaningful with ConnectDevice: without it the phone
                // must stay awake to scan for the car, and Rust keeps it
                // awake whatever this says.
                enabled: page.configReady && page.bluetoothWaitMode === "address"
                description: page.bluetoothWaitMode === "address"
                             ? qsTr("The phone sleeps until the car comes into range: the car's Bluetooth connection wakes it, and the car unlocks when you pull the handle. Off: the phone stays awake while the phone key is on, at a much higher battery cost.")
                             : qsTr("Needs Bluetooth experimental mode (below). Until it is on, the phone stays awake while the phone key is on, so that it can find the car.")
                onCheckedChanged: page.applyKeepAwake()
            }

            NoteLabel {
                color: Theme.secondaryHighlightColor
                visible: page.bluetoothWaitMode.length > 0
                text: page.bluetoothWaitMode === "address"
                      ? qsTr("Bluetooth experimental mode is on: while the car is away, the phone waits for it without scanning, so other Bluetooth devices nearby do not wake it.")
                      : qsTr("Bluetooth experimental mode is off: the phone has to scan for the car, so it stays awake while the phone key is on. To let it sleep and wait for the car, run this once as root (devel-su), then reopen ElectricEel. It restarts Bluetooth, and it may load other experimental BlueZ features too.")
            }

            NoteLabel {
                visible: page.bluetoothWaitMode === "address"
                color: Theme.secondaryHighlightColor
                text: qsTr("To turn it off, run this as root (devel-su).")
            }

            Label {
                id: experimentalCommandLabel
                x: Theme.horizontalPageMargin
                width: parent.width - 2 * Theme.horizontalPageMargin
                visible: page.bluetoothWaitMode.length > 0
                wrapMode: Text.WrapAnywhere
                font.family: "monospace"
                font.pixelSize: Theme.fontSizeExtraSmall
                color: Theme.highlightColor
                text: page.bluetoothWaitMode === "address"
                      ? page.experimentalUndoCommand
                      : page.experimentalCommand
            }

            Button {
                anchors.horizontalCenter: parent.horizontalCenter
                visible: page.bluetoothWaitMode.length > 0
                // "Copied" until the command shown changes.
                property string copied: ""
                text: copied === experimentalCommandLabel.text ? qsTr("Copied") : qsTr("Copy command")
                onClicked: {
                    Clipboard.text = experimentalCommandLabel.text
                    copied = experimentalCommandLabel.text
                }
            }

            RemoteSettings {
                id: remoteSettings
                teslaClient: page.teslaClient
                configReady: page.configReady
                remorsePopup: remorse
            }

            SectionHeader { text: qsTr("Status notification") }

            TextSwitch {
                id: notificationSwitch
                text: qsTr("Show status notification")
                description: qsTr("A silent notification in the Events view with the connection, battery and charging state, plus quick actions. Available while ElectricEel is running.")
                enabled: page.configReady
                onCheckedChanged: page.applyNotificationSettings()
            }

            Repeater {
                id: notificationActionFields
                model: 3
                ActionComboBox {
                    width: column.width
                    label: qsTr("Quick action %1").arg(index + 1)
                    noneText: qsTr("None")
                    currentIndex: 0
                    enabled: page.configReady && notificationSwitch.checked
                    onCurrentIndexChanged: page.applyNotificationSettings()
                }
            }

            SectionHeader { text: qsTr("Automagic") }

            NoteLabel {
                text: qsTr("Export hotspot flows to Documents, then import them in Automagic. Automagic turns the hotspot on for presence_inside and off for presence_away_confirmed. ElectricEel emits the latter 3 minutes after presence_far unless presence_inside arrives first; repeated presence_far events do not restart the timer. ElectricEel must stay running.")
            }

            Button {
                anchors.horizontalCenter: parent.horizontalCenter
                text: qsTr("Export Automagic flows")
                enabled: !teslaClient.automagicExportBusy
                onClicked: {
                    page.outcomeShown = false
                    page.statusText = qsTr("Exporting Automagic flows...")
                    teslaClient.exportAutomagicFlows()
                }
            }

            NoteLabel {
                text: qsTr("If you used Add Automagic flows in an earlier version, disable its old hotspot flows before importing this preset. Automagic lets you resolve matching IDs during import. Extra triggers are included for your own flows, such as launching an app.")
            }

            Button {
                anchors.horizontalCenter: parent.horizontalCenter
                text: qsTr("Save")
                // Disabled until the current config has actually loaded (see
                // page.configReady) - otherwise this fires against the
                // fields' blank/default values, not what's really saved.
                // Nor while a save waits for its answer: a second one would
                // leave nothing to compare the first's answer with, and the
                // fields marked edited for good (`saved`).
                enabled: page.configReady && page.sentValues === null
                onClicked: page.save()
            }

            Button {
                anchors.horizontalCenter: parent.horizontalCenter
                text: qsTr("Pairing & Keys")
                onClicked: pageStack.push(Qt.resolvedUrl("PairingPage.qml"), { teslaClient: teslaClient })
            }

            SectionHeader { text: qsTr("About") }

            NoteLabel {
                text: "ElectricEel " + teslaClient.appVersion
            }

            Button {
                anchors.horizontalCenter: parent.horizontalCenter
                text: qsTr("What's new")
                enabled: page.changelogRequest.length === 0
                onClicked: {
                    page.changelogRequest = teslaClient.newRequestId("settings:changelog")
                    teslaClient.requestChangelog(page.changelogRequest, false)
                }
            }

            TextSwitch {
                id: updateSwitch
                text: qsTr("Check for updates")
                description: qsTr("Once a day, asks GitHub for the latest release and notifies you when a newer one is out. GitHub sees your IP address.")
                enabled: page.configReady
                onCheckedChanged: page.applyUpdateCheck()
            }

        }
    }
}
