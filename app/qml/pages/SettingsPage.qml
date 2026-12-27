import QtQuick 2.6
import Sailfish.Silica 1.0
import Nemo.DBus 2.0
import "../js/VehicleState.js" as VState
import "../js/CoverActions.js" as CoverActions
import "../js/CommandText.js" as CommandText

Page {
    id: page
    property var teslaClient

    property string statusText: qsTr("Loading current configuration...")
    // Set while onConfigLoaded is repopulating the form so programmatic
    // field updates are not mistaken for user edits.
    property bool loadingConfig: false
    property string homeAssistantRequest: ""
    // "What's new" asked for from About.
    property string changelogRequest: ""
    property string homeAssistantStatus: ""
    property bool homeAssistantOk: true
    // The Fleet API login or check under way, and what it said.
    property string fleetRequest: ""
    property string fleetStatus: ""
    property bool fleetOk: true
    // remoteBox's entries, as remote_mode names them.
    readonly property var remoteModes: ["off", "home_assistant", "fleet_api"]
    readonly property var fleetRegions: ["europe", "north_america"]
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
    property bool vinDirty: false
    property bool modelDirty: false
    property bool keyNameDirty: false
    property bool connectTimeoutDirty: false
    property bool commandTimeoutDirty: false
    property bool coverLeftDirty: false
    property bool coverRightDirty: false
    property bool vehicleNameDirty: false
    // Read/rename requests for the car name, and their outcome.
    property string nameRequestId: ""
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

    function loadNotificationSettings() {
        var wasLoading = page.loadingConfig
        page.loadingConfig = true
        notificationSwitch.checked = teslaClient.notificationEnabled
        var actions = teslaClient.notificationActions
        for (var i = 0; i < notificationActionFields.count; i++) {
            var field = notificationActionFields.itemAt(i)
            if (field)
                field.currentIndex = i < actions.length ? CoverActions.indexOf(actions[i], -1) + 1 : 0
        }
        page.loadingConfig = wasLoading
    }

    // Notification settings take effect at once, like any Sailfish switch;
    // Rust echoes the saved state back through notificationSettingsChanged.
    function applyNotificationSettings() {
        if (page.loadingConfig)
            return
        teslaClient.setNotificationSettings(notificationSwitch.checked, page.chosenNotificationActions())
    }

    function loadKeepAwake() {
        var wasLoading = page.loadingConfig
        page.loadingConfig = true
        sleepSwitch.checked = teslaClient.phoneMaySleep
        page.loadingConfig = wasLoading
    }

    // Applies at once, like the notification settings; Rust echoes the saved
    // value back through phoneMaySleepChanged.
    function applyKeepAwake() {
        if (page.loadingConfig)
            return
        teslaClient.setPhoneMaySleep(sleepSwitch.checked)
    }

    function loadRemote() {
        var wasLoading = page.loadingConfig
        page.loadingConfig = true
        remoteBox.currentIndex = Math.max(0, page.remoteModes.indexOf(teslaClient.remoteMode))
        if (homeAssistantUrlField.text.length === 0)
            homeAssistantUrlField.text = teslaClient.homeAssistantUrl
        if (fleetClientIdField.text.length === 0)
            fleetClientIdField.text = teslaClient.fleetClientId
        if (teslaClient.fleetRegion.length > 0)
            fleetRegionBox.currentIndex = Math.max(0, page.fleetRegions.indexOf(teslaClient.fleetRegion))
        page.loadingConfig = wasLoading
    }

    // Bluetooth only takes effect at once; the others too when connected
    // before, else once connected with the fields below.
    function applyRemote() {
        if (page.loadingConfig)
            return
        var mode = page.remoteModes[remoteBox.currentIndex]
        var ready = mode === "off"
                || (mode === "home_assistant" && teslaClient.homeAssistantUrl.length > 0)
                || (mode === "fleet_api" && teslaClient.fleetClientId.length > 0)
        if (mode === teslaClient.remoteMode || !ready)
            return
        page.homeAssistantStatus = ""
        page.fleetStatus = ""
        teslaClient.setRemote(mode)
    }

    function startFleetLogin() {
        page.fleetOk = true
        page.fleetStatus = ""
        page.fleetRequest = teslaClient.newRequestId("settings:fleet-login", teslaClient.vin)
        teslaClient.startFleetLogin(page.fleetRequest, fleetClientIdField.text.trim(), fleetSecretField.text.trim(),
                                    fleetRedirectField.text.trim(), page.fleetRegions[fleetRegionBox.currentIndex])
    }

    function checkFleet() {
        page.fleetOk = true
        page.fleetStatus = qsTr("Checking the Tesla login...")
        page.fleetRequest = teslaClient.newRequestId("settings:fleet-check", teslaClient.vin)
        teslaClient.checkFleet(page.fleetRequest)
    }

    function forgetFleet() {
        remorse.execute(qsTr("Forgetting the Tesla login"), function() {
            page.fleetStatus = ""
            fleetClientIdField.text = ""
            fleetSecretField.text = ""
            if (remoteBox.currentIndex === 2)
                remoteBox.currentIndex = 0
            teslaClient.forgetFleet()
        })
    }

    function forgetHomeAssistant() {
        remorse.execute(qsTr("Forgetting Home Assistant"), function() {
            page.homeAssistantStatus = ""
            homeAssistantUrlField.text = ""
            homeAssistantTokenField.text = ""
            if (remoteBox.currentIndex === 1)
                remoteBox.currentIndex = 0
            teslaClient.forgetHomeAssistant()
        })
    }

    function connectHomeAssistant() {
        page.homeAssistantOk = true
        page.homeAssistantStatus = qsTr("Looking for the car in Home Assistant...")
        page.homeAssistantRequest = teslaClient.newRequestId("settings:home-assistant", teslaClient.vin)
        teslaClient.connectHomeAssistant(page.homeAssistantRequest, homeAssistantUrlField.text.trim(),
                                         homeAssistantTokenField.text.trim())
    }

    function loadUpdateCheck() {
        var wasLoading = page.loadingConfig
        page.loadingConfig = true
        updateSwitch.checked = teslaClient.updateCheck
        page.loadingConfig = wasLoading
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
        page.nameRequestId = teslaClient.newRequestId("settings:" + cmd, teslaClient.vin)
        teslaClient.runCommand(page.nameRequestId, cmd, args, false)
    }

    Connections {
        target: teslaClient
        onConfigLoaded: {
            page.loadingConfig = true
            if (!page.vinDirty && !vinField.activeFocus)
                vinField.text = vin
            if (!page.modelDirty && !modelField.activeFocus) {
                page.savedModel = model
                modelField.currentIndex = VState.modelIndex(model)
            }
            if (!page.keyNameDirty && !keyNameField.activeFocus)
                keyNameField.text = keyName
            if (!page.connectTimeoutDirty && !connectTimeoutSlider.activeFocus)
                connectTimeoutSlider.value = connectTimeoutSec
            if (!page.commandTimeoutDirty && !commandTimeoutSlider.activeFocus)
                commandTimeoutSlider.value = commandTimeoutSec
            if (!page.coverLeftDirty && !coverLeftField.activeFocus)
                coverLeftField.currentIndex = CoverActions.indexOf(coverLeftAction, 0)
            if (!page.coverRightDirty && !coverRightField.activeFocus)
                coverRightField.currentIndex = CoverActions.indexOf(coverRightAction, 1)
            page.loadingConfig = false
            page.configReady = true
            page.configLoading = false
            page.statusText = hasKey ? qsTr("Key on file") : qsTr("No key yet - use Pair Vehicle from the main menu")
        }
        onConfigLoadError: {
            page.configLoading = false
            page.configReady = false
            page.statusText = message
        }
        onConfigSaved: {
            page.statusText = ok ? qsTr("Saved") : qsTr("Save failed: %1").arg(errorMessage)
            if (!ok)
                return
            // The saved values are now the configuration: let the reload show
            // what Rust normalized (trimmed VIN/key name) and follow later
            // changes again.
            page.vinDirty = false
            page.modelDirty = false
            page.keyNameDirty = false
            page.connectTimeoutDirty = false
            page.commandTimeoutDirty = false
            page.coverLeftDirty = false
            page.coverRightDirty = false
            teslaClient.refreshConfig()
        }
        onVehicleNameChanged: {
            if (!vehicleNameField.activeFocus) {
                vehicleNameField.text = teslaClient.vehicleName
                page.vehicleNameDirty = false
            }
        }
        onNotificationSettingsChanged: page.loadNotificationSettings()
        onPhoneMaySleepChanged: page.loadKeepAwake()
        onUpdateCheckChanged: page.loadUpdateCheck()
        onRemoteChanged: page.loadRemote()
        onChangelogReceived: {
            if (requestId !== page.changelogRequest)
                return
            page.changelogRequest = ""
            pageStack.push(Qt.resolvedUrl("ChangelogPage.qml"), { releases: releases })
        }
        onHomeAssistantConnected: {
            if (requestId !== page.homeAssistantRequest)
                return
            page.homeAssistantRequest = ""
            page.homeAssistantOk = ok
            page.homeAssistantStatus = !ok ? errorMessage
                : readings > 0
                  ? qsTr("Connected: Home Assistant has %1 of the car's controls and %2 telemetry readings.").arg(controls).arg(readings)
                  : qsTr("Connected: Home Assistant has %1 of the car's controls.").arg(controls)
            if (ok)
                homeAssistantTokenField.text = ""
        }
        onFleetLoginStarted: {
            if (requestId !== page.fleetRequest)
                return
            if (!ok) {
                page.fleetRequest = ""
                page.fleetOk = false
                page.fleetStatus = errorMessage
                return
            }
            var login = pageStack.push(Qt.resolvedUrl("FleetLoginPage.qml"),
                                       { loginUrl: url, redirectUri: fleetRedirectField.text.trim() })
            var request = page.fleetRequest
            login.redirected.connect(function(redirect) {
                page.fleetStatus = qsTr("Checking the Tesla login...")
                teslaClient.finishFleetLogin(request, redirect)
            })
            // Back without logging in: nothing under way any more.
            login.statusChanged.connect(function() {
                if (login.status === PageStatus.Inactive && !login.done && page.fleetRequest === request)
                    page.fleetRequest = ""
            })
        }
        onFleetConnected: {
            if (requestId !== page.fleetRequest)
                return
            page.fleetRequest = ""
            page.fleetOk = ok
            page.fleetStatus = ok ? qsTr("Logged in: the car is on this Tesla account.") : errorMessage
            if (ok)
                fleetSecretField.text = ""
        }
        onCommandFinished: {
            if (requestId !== page.nameRequestId)
                return
            page.nameRequestId = ""
            page.nameStatus = ok ? qsTr("Done") : CommandText.failure(stdErr, exitCode)
        }
        onCommandError: {
            if (requestId !== page.nameRequestId)
                return
            page.nameRequestId = ""
            page.nameStatus = message
        }
        onAutomagicExportFinished: {
            page.statusText = ok
                ? qsTr("Exported to %1. In Automagic, use States → Import to select this folder, then Reload Daemon.").arg(path)
                : qsTr("Automagic export failed: %1").arg(errorMessage)
        }
    }

    Component.onCompleted: {
        // TeslaClient already holds the last configuration: show it at once.
        page.loadNotificationSettings()
        page.loadKeepAwake()
        page.loadUpdateCheck()
        page.loadRemote()
        page.probeBluetoothWaitMode()
        vehicleNameField.text = teslaClient.vehicleName
        teslaClient.refreshConfig()
    }

    RemorsePopup { id: remorse }

    SilicaFlickable {
        anchors.fill: parent
        contentHeight: column.height

        Column {
            id: column
            width: parent.width
            spacing: Theme.paddingLarge

            PageHeader { title: qsTr("Settings") }

            Label {
                anchors.left: parent.left
                anchors.right: parent.right
                anchors.margins: Theme.horizontalPageMargin
                wrapMode: Text.Wrap
                color: Theme.secondaryColor
                font.pixelSize: Theme.fontSizeExtraSmall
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
                // as saved content at a glance on a blank field - see
                // docs/limitations.md's Settings load/save race entry.
                placeholderText: qsTr("17-character VIN")
                EnterKey.iconSource: "image://theme/icon-m-enter-next"
                // Typing a VIN does not move the model picker: "Auto" already
                // derives the silhouette from the VIN, and preselecting a
                // guess would persist it as an explicit override on Save.
                onTextChanged: {
                    if (page.loadingConfig || (!activeFocus && !page.configReady))
                        return
                    page.vinDirty = true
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
                        page.modelDirty = true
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
                        page.keyNameDirty = true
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
                        page.connectTimeoutDirty = true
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
                        page.commandTimeoutDirty = true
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

            ComboBox {
                id: coverLeftField
                width: parent.width
                label: qsTr("Left action")
                currentIndex: 0
                enabled: page.configReady
                onCurrentIndexChanged: {
                    if (!page.loadingConfig && page.configReady)
                        page.coverLeftDirty = true
                }
                menu: ContextMenu {
                    Repeater {
                        model: CoverActions.ACTIONS
                        MenuItem { text: modelData.title }
                    }
                }
            }

            ComboBox {
                id: coverRightField
                width: parent.width
                label: qsTr("Right action")
                currentIndex: 1
                enabled: page.configReady
                onCurrentIndexChanged: {
                    if (!page.loadingConfig && page.configReady)
                        page.coverRightDirty = true
                }
                menu: ContextMenu {
                    Repeater {
                        model: CoverActions.ACTIONS
                        MenuItem { text: modelData.title }
                    }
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
                    enabled: page.paired && page.nameRequestId.length === 0
                    onClicked: {
                        page.vehicleNameDirty = false
                        page.runNameCommand("vehicle-name", [], qsTr("Reading name..."))
                    }
                }
                Button {
                    text: qsTr("Rename car")
                    enabled: page.paired && page.nameRequestId.length === 0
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

            Label {
                anchors.left: parent.left
                anchors.right: parent.right
                anchors.margins: Theme.horizontalPageMargin
                wrapMode: Text.Wrap
                color: Theme.secondaryColor
                font.pixelSize: Theme.fontSizeExtraSmall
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

            Label {
                x: Theme.horizontalPageMargin
                width: parent.width - 2 * Theme.horizontalPageMargin
                wrapMode: Text.Wrap
                color: Theme.secondaryHighlightColor
                font.pixelSize: Theme.fontSizeExtraSmall
                visible: page.bluetoothWaitMode.length > 0
                text: page.bluetoothWaitMode === "address"
                      ? qsTr("Bluetooth experimental mode is on: while the car is away, the phone waits for it without scanning, so other Bluetooth devices nearby do not wake it.")
                      : qsTr("Bluetooth experimental mode is off: the phone has to scan for the car, so it stays awake while the phone key is on. To let it sleep and wait for the car, run this once as root (devel-su), then reopen ElectricEel. It restarts Bluetooth, and it may load other experimental BlueZ features too.")
            }

            Label {
                x: Theme.horizontalPageMargin
                width: parent.width - 2 * Theme.horizontalPageMargin
                visible: page.bluetoothWaitMode === "address"
                wrapMode: Text.Wrap
                color: Theme.secondaryHighlightColor
                font.pixelSize: Theme.fontSizeExtraSmall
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

            SectionHeader { text: qsTr("Away from the car") }

            ComboBox {
                id: remoteBox
                width: parent.width
                label: qsTr("Commands out of range")
                description: qsTr("Out of Bluetooth range, commands can go through Tesla's servers: with Home Assistant's Tesla Fleet integration, or with your own Tesla developer app. In range, the phone key always uses Bluetooth.")
                enabled: page.configReady
                menu: ContextMenu {
                    MenuItem { text: qsTr("Bluetooth only") }
                    MenuItem { text: qsTr("Through Home Assistant") }
                    MenuItem { text: qsTr("Through Tesla's servers") }
                }
                onCurrentIndexChanged: page.applyRemote()
            }

            Column {
                width: parent.width
                visible: remoteBox.currentIndex === 1

                TextField {
                    id: homeAssistantUrlField
                    width: parent.width
                    label: qsTr("Home Assistant address")
                    placeholderText: "https://homeassistant.local:8123"
                    inputMethodHints: Qt.ImhUrlCharactersOnly | Qt.ImhNoAutoUppercase | Qt.ImhNoPredictiveText
                }

                PasswordField {
                    id: homeAssistantTokenField
                    width: parent.width
                    label: qsTr("Long-lived access token")
                    // Connecting again keeps the saved token when this is empty.
                    placeholderText: teslaClient.homeAssistantUrl.length > 0
                                     ? qsTr("Saved: leave empty to keep it") : qsTr("Access token")
                }

                Label {
                    x: Theme.horizontalPageMargin
                    width: parent.width - 2 * Theme.horizontalPageMargin
                    wrapMode: Text.Wrap
                    font.pixelSize: Theme.fontSizeExtraSmall
                    color: Theme.secondaryColor
                    text: qsTr("Create the token in Home Assistant: your profile, Security, Long-lived access tokens. ElectricEel keeps it in the phone's secure storage.")
                }

                Button {
                    anchors.horizontalCenter: parent.horizontalCenter
                    text: teslaClient.homeAssistantUrl.length > 0 ? qsTr("Connect again") : qsTr("Connect")
                    enabled: page.configReady && page.homeAssistantRequest.length === 0
                             && homeAssistantUrlField.text.trim().length > 0
                             && (homeAssistantTokenField.text.trim().length > 0
                                 || teslaClient.homeAssistantUrl.length > 0)
                    onClicked: page.connectHomeAssistant()
                }

                Label {
                    x: Theme.horizontalPageMargin
                    width: parent.width - 2 * Theme.horizontalPageMargin
                    visible: text.length > 0
                    wrapMode: Text.Wrap
                    textFormat: Text.PlainText
                    font.pixelSize: Theme.fontSizeExtraSmall
                    color: page.homeAssistantOk ? Theme.highlightColor : Theme.errorColor
                    text: page.homeAssistantStatus.length > 0 ? page.homeAssistantStatus
                          : teslaClient.remoteMode !== "home_assistant" ? ""
                          : teslaClient.homeAssistantReadings > 0
                            ? qsTr("Connected to %1: %2 of the car's controls and %3 telemetry readings.").arg(teslaClient.homeAssistantUrl).arg(teslaClient.homeAssistantControls).arg(teslaClient.homeAssistantReadings)
                            : qsTr("Connected to %1: %2 of the car's controls.").arg(teslaClient.homeAssistantUrl).arg(teslaClient.homeAssistantControls)
                }
            }

            Column {
                width: parent.width
                visible: remoteBox.currentIndex === 2

                TextField {
                    id: fleetClientIdField
                    width: parent.width
                    label: qsTr("Client ID")
                    placeholderText: qsTr("Your developer app's client ID")
                    inputMethodHints: Qt.ImhNoAutoUppercase | Qt.ImhNoPredictiveText
                }

                PasswordField {
                    id: fleetSecretField
                    width: parent.width
                    label: qsTr("Client secret")
                    placeholderText: qsTr("Client secret")
                }

                TextField {
                    id: fleetRedirectField
                    width: parent.width
                    label: qsTr("Redirect address")
                    placeholderText: "https://example.com/electriceel/callback"
                    inputMethodHints: Qt.ImhUrlCharactersOnly | Qt.ImhNoAutoUppercase | Qt.ImhNoPredictiveText
                }

                ComboBox {
                    id: fleetRegionBox
                    width: parent.width
                    label: qsTr("Region")
                    menu: ContextMenu {
                        MenuItem { text: qsTr("Europe, Middle East, Africa") }
                        MenuItem { text: qsTr("North America, Asia-Pacific") }
                    }
                }

                Label {
                    x: Theme.horizontalPageMargin
                    width: parent.width - 2 * Theme.horizontalPageMargin
                    wrapMode: Text.Wrap
                    font.pixelSize: Theme.fontSizeExtraSmall
                    color: Theme.secondaryColor
                    text: qsTr("At developer.tesla.com, add the redirect address to your app's allowed redirect URIs; nothing needs to be served there. The secret is used once, to log in, and not kept. Commands are signed with this phone's key, as over Bluetooth.")
                }

                Button {
                    anchors.horizontalCenter: parent.horizontalCenter
                    text: teslaClient.fleetClientId.length > 0 ? qsTr("Log in again") : qsTr("Log in")
                    enabled: page.configReady && page.fleetRequest.length === 0
                             && fleetClientIdField.text.trim().length > 0
                             && fleetSecretField.text.trim().length > 0
                             && fleetRedirectField.text.trim().length > 0
                    onClicked: page.startFleetLogin()
                }

                Button {
                    anchors.horizontalCenter: parent.horizontalCenter
                    visible: teslaClient.fleetClientId.length > 0
                    text: qsTr("Check the login")
                    enabled: page.configReady && page.fleetRequest.length === 0
                    onClicked: page.checkFleet()
                }

                Label {
                    x: Theme.horizontalPageMargin
                    width: parent.width - 2 * Theme.horizontalPageMargin
                    visible: text.length > 0
                    wrapMode: Text.Wrap
                    textFormat: Text.PlainText
                    font.pixelSize: Theme.fontSizeExtraSmall
                    color: page.fleetOk ? Theme.highlightColor : Theme.errorColor
                    text: page.fleetStatus.length > 0 ? page.fleetStatus
                          : teslaClient.remoteMode === "fleet_api"
                            ? qsTr("Logged in with the developer app %1.").arg(teslaClient.fleetClientId)
                            : ""
                }
            }

            Label {
                x: Theme.horizontalPageMargin
                width: parent.width - 2 * Theme.horizontalPageMargin
                visible: remoteBox.currentIndex !== 1 && teslaClient.homeAssistantUrl.length > 0
                wrapMode: Text.Wrap
                textFormat: Text.PlainText
                font.pixelSize: Theme.fontSizeExtraSmall
                color: Theme.secondaryColor
                text: qsTr("Home Assistant at %1 is kept, with its token: choosing it again needs no connecting.").arg(teslaClient.homeAssistantUrl)
            }

            Button {
                anchors.horizontalCenter: parent.horizontalCenter
                visible: teslaClient.homeAssistantUrl.length > 0
                text: qsTr("Forget Home Assistant")
                enabled: page.configReady && page.homeAssistantRequest.length === 0
                onClicked: page.forgetHomeAssistant()
            }

            Label {
                x: Theme.horizontalPageMargin
                width: parent.width - 2 * Theme.horizontalPageMargin
                visible: remoteBox.currentIndex !== 2 && teslaClient.fleetClientId.length > 0
                wrapMode: Text.Wrap
                textFormat: Text.PlainText
                font.pixelSize: Theme.fontSizeExtraSmall
                color: Theme.secondaryColor
                text: qsTr("The Tesla login is kept: choosing it again needs no logging in.")
            }

            Button {
                anchors.horizontalCenter: parent.horizontalCenter
                visible: teslaClient.fleetClientId.length > 0
                text: qsTr("Forget the Tesla login")
                enabled: page.configReady && page.fleetRequest.length === 0
                onClicked: page.forgetFleet()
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
                ComboBox {
                    width: column.width
                    label: qsTr("Quick action %1").arg(index + 1)
                    currentIndex: 0
                    enabled: page.configReady && notificationSwitch.checked
                    onCurrentIndexChanged: page.applyNotificationSettings()
                    menu: ContextMenu {
                        MenuItem { text: qsTr("None") }
                        Repeater {
                            model: CoverActions.ACTIONS
                            MenuItem { text: modelData.title }
                        }
                    }
                }
            }

            SectionHeader { text: qsTr("Automagic") }

            Label {
                anchors.left: parent.left
                anchors.right: parent.right
                anchors.margins: Theme.horizontalPageMargin
                wrapMode: Text.Wrap
                color: Theme.secondaryColor
                font.pixelSize: Theme.fontSizeExtraSmall
                text: qsTr("Export hotspot flows to Documents, then import them in Automagic. Automagic turns the hotspot on for presence_inside and off for presence_away_confirmed. ElectricEel emits the latter 3 minutes after presence_far unless presence_inside arrives first; repeated presence_far events do not restart the timer. ElectricEel must stay running.")
            }

            Button {
                anchors.horizontalCenter: parent.horizontalCenter
                text: qsTr("Export Automagic flows")
                enabled: !teslaClient.automagicExportBusy
                onClicked: {
                    page.statusText = qsTr("Exporting Automagic flows...")
                    teslaClient.exportAutomagicFlows()
                }
            }

            Label {
                anchors.left: parent.left
                anchors.right: parent.right
                anchors.margins: Theme.horizontalPageMargin
                wrapMode: Text.Wrap
                color: Theme.secondaryColor
                font.pixelSize: Theme.fontSizeExtraSmall
                text: qsTr("If you used Add Automagic flows in an earlier version, disable its old hotspot flows before importing this preset. Automagic lets you resolve matching IDs during import. Extra triggers are included for your own flows, such as launching an app.")
            }

            Button {
                anchors.horizontalCenter: parent.horizontalCenter
                text: qsTr("Save")
                // Disabled until the current config has actually loaded (see
                // page.configReady) - otherwise this fires against the
                // fields' blank/default values, not what's really saved.
                enabled: page.configReady
                onClicked: teslaClient.setConfig(vinField.text, page.modelDirty && modelField.currentIndex >= 0 ? VState.MODELS[modelField.currentIndex].id : page.savedModel,
                                                  keyNameField.text,
                                                  connectTimeoutSlider.value, commandTimeoutSlider.value,
                                                  CoverActions.ACTIONS[coverLeftField.currentIndex].id,
                                                  CoverActions.ACTIONS[coverRightField.currentIndex].id)
            }

            Button {
                anchors.horizontalCenter: parent.horizontalCenter
                text: qsTr("Pairing & Keys")
                onClicked: pageStack.push(Qt.resolvedUrl("PairingPage.qml"), { teslaClient: teslaClient })
            }

            SectionHeader { text: qsTr("About") }

            Label {
                anchors.left: parent.left
                anchors.right: parent.right
                anchors.margins: Theme.horizontalPageMargin
                wrapMode: Text.Wrap
                font.pixelSize: Theme.fontSizeExtraSmall
                color: Theme.secondaryColor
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
