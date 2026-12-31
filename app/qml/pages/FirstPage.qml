import QtQuick 2.6
import Sailfish.Silica 1.0
import "../js/CommandCatalog.js" as Catalog
import "../js/CommandText.js" as CommandText
import "../js/VehicleState.js" as VState
import "../components"

Page {
    id: page
    property var teslaClient

    // The configuration lives in TeslaClient; these only name it locally.
    readonly property string vin: teslaClient ? teslaClient.vin : ""
    readonly property string model: teslaClient ? teslaClient.model : ""
    readonly property bool hasKey: teslaClient ? teslaClient.hasKey : false
    readonly property string vehicleName: teslaClient ? teslaClient.vehicleName : ""

    // Live dashboard state. refreshStatus() reads it in one command
    // (TeslaClient.readStatus: Rust reads its parts the way commands go).
    // statusStage is what is in flight ("status", or "toggle" for an
    // action), so the UI shows one busy indicator and never stacks requests.
    property var vehicleStatus: VState.emptyStatus()
    property var statusBeforeToggle: null
    property string statusStage: ""
    property string statusRequestId: ""
    // A refresh requested while a reading runs (e.g. Rust's post-command
    // refresh) reads again once it ends, as it may have read the state
    // before the command.
    property bool refreshPending: false
    // Set from stdErr when a status part fails. Climate/charge/closures go
    // through Infotainment and fail on a sleeping vehicle; lock/unlock and
    // body-controller-state use VCSEC and still work then (see
    // VehicleState.js).
    property string statusError: ""
    // Why the dashboard's last action (lock, climate...) failed: apart from
    // the status reading's error, so the refresh after it keeps it. The next
    // action here clears it, as does a command that went through anywhere
    // (the cover, the notification) or a refresh asked for by hand: it
    // would hide the status for good.
    property string actionError: ""
    // Monotonic tick bumped by statusAgeTimer below, so the "Updated Xm ago"
    // label recomputes between refreshes.
    property int statusAgeTick: 0

    // While the phone key runs, commands go over its connection: until the
    // car is connected a refresh could only fail with "vehicle not nearby".
    // It waits instead, and the connection brings the status by itself: the
    // phone key's status polls push the body reading (vehicleStatusReceived),
    // and the infotainment legs run once per connection while the app is in
    // the foreground (they keep the car's infotainment awake, so they are not
    // repeated).
    readonly property bool phoneKeyConnected: teslaClient
        ? (teslaClient.phoneKeyLink === "connected" || teslaClient.phoneKeyLink === "authorized")
        : false
    // Out of Bluetooth range with Home Assistant or Tesla's Fleet API set
    // up, the status comes from there instead (Rust's ha.rs or fleet.rs
    // answers the status legs): the dashboard does not wait for the car then.
    // Only when that way can take commands (remoteUsable): after a VIN
    // change Home Assistant has no entities until connected again.
    readonly property bool throughHomeAssistant: teslaClient
        ? teslaClient.remoteMode === "home_assistant" && teslaClient.remoteUsable
          && !page.phoneKeyConnected
        : false
    readonly property bool throughFleet: teslaClient
        ? teslaClient.remoteMode === "fleet_api" && teslaClient.remoteUsable
          && !page.phoneKeyConnected
        : false
    readonly property bool throughRemote: page.throughHomeAssistant || page.throughFleet
    readonly property bool waitingForCar: teslaClient
        ? teslaClient.phoneKeyActive && !page.phoneKeyConnected && !page.throughRemote
        : false
    property bool connectRefreshDue: false
    readonly property bool appActive: Qt.application.state === Qt.ApplicationActive

    // Read once every binding on the link is updated: run now, this would
    // still see the page waiting for the car (`waitingForCar`), and read
    // nothing. A timer, not Qt.callLater (Qt 5.8; the phone has 5.6).
    onPhoneKeyConnectedChanged: {
        page.connectRefreshDue = page.phoneKeyConnected
        connectRefresh.restart()
    }
    Timer {
        id: connectRefresh
        interval: 0
        onTriggered: page.maybeConnectRefresh()
    }

    // The status reading was cut short or refused (one command at a time:
    // Rust's `Slot`) for an action or another reading, here or on another
    // page, the cover or the notification: read again once that ended.
    property bool readInterrupted: false
    // Waits a little past Rust's settle delay (`REFRESH_AFTER_COMMAND`,
    // 2.5 s): an action asking for it has Rust read again by itself, and
    // that read (`refreshStatus`) is the one; else this one reads.
    Timer {
        id: interruptedRead
        interval: 3000
        onTriggered: {
            if (page.readInterrupted) {
                page.readInterrupted = false
                page.refreshWhenActive()
            }
        }
    }
    function readAfterInterruption() {
        if (page.readInterrupted && !teslaClient.actionRunning)
            interruptedRead.restart()
    }

    // Whether one of the dashboard's actions may start now: not while an
    // action runs (Rust would refuse it). A status reading under way gives
    // way: it is dropped (its late answers no longer match), and the
    // action's own refresh reads the car again after it.
    function startAction() {
        if (teslaClient.actionRunning || page.statusStage === "toggle")
            return false
        if (page.statusStage.length > 0) {
            page.statusStage = ""
            page.statusRequestId = ""
            page.refreshPending = false
        }
        return true
    }
    onAppActiveChanged: {
        if (page.appActive && page.activeRefreshDue) {
            page.activeRefreshDue = false
            page.refreshStatus()
        }
        page.maybeConnectRefresh()
        page.maybeRemoteRefresh()
    }
    // A refresh the configuration asked for while the app was in the
    // background (started at boot, its config arriving before the phone
    // key's state): run once it is in front. In the background it could go
    // through Tesla or Home Assistant, show the unlock prompt for the token
    // and spend a billed read.
    property bool activeRefreshDue: false
    function refreshWhenActive() {
        if (page.appActive)
            page.refreshStatus()
        else
            page.activeRefreshDue = true
    }
    onThroughRemoteChanged: {
        page.refreshForConfig(false)
    }

    // Through Home Assistant, opening the app reads the status when the last
    // reading is more than a minute old: it costs the car nothing. Through
    // Tesla, when it is more than five: a sleeping car costs nothing (Rust
    // asks Tesla's servers first, which is free), an awake one a billed read
    // of Tesla's monthly allowance.
    // A refresh the way out of range asked for while another reading ran
    // (the link lost mid-read): read once that one ends. Only then: a
    // reading that failed is not read again at once (the car asleep, the
    // server down), its failure stays said.
    property bool remoteRefreshSkipped: false
    function maybeRemoteRefresh() {
        if (!page.appActive || !page.throughRemote)
            return
        if (page.statusStage.length > 0) {
            page.remoteRefreshSkipped = true
            return
        }
        var stale = page.throughFleet ? 300000 : 60000
        if (Date.now() - VState.lastReadAt(page.vehicleStatus) < stale)
            return
        page.refreshStatus()
    }
    onWaitingForCarChanged: {
        // A failure from before the phone key reported its state.
        if (page.waitingForCar && page.statusStage.length === 0)
            page.statusError = ""
    }

    function maybeConnectRefresh() {
        if (!page.connectRefreshDue || !page.appActive || !page.phoneKeyConnected)
            return
        if (page.statusStage.length > 0) {
            page.refreshPending = true
            page.connectRefreshDue = false
            return
        }
        page.connectRefreshDue = false
        page.refreshStatus()
    }

    Timer {
        id: statusAgeTimer
        interval: 30000
        repeat: true
        // Only in front: in the background nothing shows the age. Back in
        // front, it is redrawn at once.
        running: page.vehicleStatus.updatedAt > 0 && page.appActive
        onRunningChanged: if (running) page.statusAgeTick++
        onTriggered: page.statusAgeTick++
    }

    // Rust schedules the post-toggle settle delay before asking this dashboard
    // to render a fresh reading. The label-age timer above only redraws.

    // A reading ended: the way out of range's, if it asked meanwhile.
    function remoteRefreshAfterRead() {
        if (!page.remoteRefreshSkipped)
            return
        page.remoteRefreshSkipped = false
        page.maybeRemoteRefresh()
    }

    function refreshStatus() {
        if (page.statusStage.length > 0) {
            page.refreshPending = true
            return
        }
        page.refreshPending = false
        // This read is the one an interruption waited for.
        page.readInterrupted = false
        interruptedRead.stop()
        if (page.waitingForCar) {
            page.statusError = ""
            return
        }
        if (!page.hasKey) {
            page.statusError = qsTr("No key: generate and pair a key first")
            return
        }
        if (page.vin.length === 0) {
            page.statusError = qsTr("No VIN configured")
            return
        }
        page.statusError = ""
        // This read is the one any refresh due was for (opening the app,
        // the phone key connecting): they would read again just after.
        page.activeRefreshDue = false
        page.connectRefreshDue = false
        page.remoteRefreshSkipped = false
        runStatus("status")
    }

    // The car's name comes with the status: over Bluetooth Rust reads it
    // after the parts while unknown, through Tesla with its data. Not a
    // command of the page's own, which held the one command's place.

    // The way the status reads in flight were sent, and the way the reading
    // shown came: "home_assistant", "fleet_api" or "" (Bluetooth). The
    // label names the reading's, not the way a next read would take.
    property string statusRequestVia: ""
    property string readingVia: ""

    // What the status line says of `statusError`. A sleeping car is a guess
    // over Bluetooth only: Home Assistant's and Tesla's errors say what
    // they are (one that cannot be reached, a car asleep), as does one
    // naming the sleep already; no advice is added to them.
    function statusErrorText() {
        if (page.statusRequestVia.length > 0 || /asleep/i.test(page.statusError))
            return page.statusError
        return qsTr("Status unavailable (%1). Vehicle may be asleep - try Wake Vehicle (Attention), then Refresh Status.").arg(page.statusError)
    }

    function runStatus(stage, command, args, refresh) {
        page.statusRequestVia = page.throughHomeAssistant ? "home_assistant"
                              : page.throughFleet ? "fleet_api" : ""
        if (stage === "toggle")
            page.actionError = ""
        page.statusStage = stage
        page.statusRequestId = teslaClient.newRequestId("status:" + stage, page.vin)
        if (stage === "status")
            teslaClient.readStatus(page.statusRequestId)
        else
            teslaClient.runCommand(page.statusRequestId, command, args, refresh || false)
    }

    // Sets field to an explicit value on a clone of vehicleStatus and
    // assigns it (a plain in-place mutation wouldn't trigger the QML
    // property's change notification), so the icon reflects the command
    // we're about to send immediately rather than waiting for Rust's
    // post-command refresh, which stays authoritative.
    //
    // Takes the intended value explicitly: flipping `!current` inverts
    // unknown null into a confident true (`!null === true`).
    function setOptimistic(field, value) {
        page.statusBeforeToggle = page.vehicleStatus
        var next = VState.clone(page.vehicleStatus)
        next[field] = value
        page.vehicleStatus = next
    }

    // A quick action's toggle: `field` shown as `on` at once (restored if
    // it fails), `onCommand` or `offCommand` sent.
    function toggle(field, on, onCommand, offCommand) {
        if (!page.startAction())
            return
        setOptimistic(field, on)
        runStatus("toggle", on ? onCommand : offCommand, [], true)
    }

    // The padlock shows locked unless we *know* the car is unlocked
    // (`locked === false`), so unknown sends unlock, matching the icon.
    function toggleLock() {
        page.toggle("locked", page.vehicleStatus.locked === false, "lock", "unlock")
    }

    function toggleClimate() {
        page.toggle("isClimateOn", !page.vehicleStatus.isClimateOn, "climate-on", "climate-off")
    }

    // Unknown (null) windows close: venting is only offered when the car
    // reported them closed.
    function toggleWindows() {
        page.toggle("windowsOpen", page.vehicleStatus.windowsOpen === false, "windows-vent", "windows-close")
    }

    // A quick action that only opens (the frunk, the rear trunk).
    function open(command) {
        if (!page.startAction())
            return
        runStatus("toggle", command, [], true)
    }

    function quickAction(action) {
        if (action === "lock") toggleLock()
        else if (action === "climate") toggleClimate()
        else if (action === "frunk") open("frunk-open")
        else if (action === "trunk") open("trunk-open")
        else if (action === "windows") toggleWindows()
    }

    function batteryIconSource() {
        var level = page.vehicleStatus.batteryLevel
        if (level === null) return "../../img/icons/battery5.svg"
        if (level >= 90) return "../../img/icons/battery100.svg"
        if (level >= 60) return "../../img/icons/battery75.svg"
        if (level >= 40) return "../../img/icons/battery50.svg"
        if (level >= 10) return "../../img/icons/battery10.svg"
        return "../../img/icons/battery5.svg"
    }

    // A different VIN is a different car: drop its telemetry, optimistic
    // snapshot and pending replies (their request IDs carry the old VIN).
    // Unchanged configuration replies change no property and so start no
    // BLE traffic.
    onVinChanged: {
        page.vehicleStatus = VState.emptyStatus()
        page.statusBeforeToggle = null
        page.statusStage = ""
        page.statusRequestId = ""
        page.statusError = ""
        page.actionError = ""
        page.refreshForConfig(true)
    }

    // One reading for one configuration, once every property of it is
    // notified: TeslaClient says the VIN first, then the key and the way out
    // of range (Home Assistant's entities are the car before's until then,
    // and so `waitingForCar`), and each asked for its own reading (at
    // startup two, through Tesla two billed reads). `all`: read whatever
    // the last reading's age (a VIN or key change), else only as
    // `maybeRemoteRefresh` does. A timer, not Qt.callLater (Qt 5.8; the
    // phone has 5.6).
    property bool configReadAll: false
    function refreshForConfig(all) {
        if (all)
            page.configReadAll = true
        configRefresh.restart()
    }
    function refreshForConfigNow() {
        var all = page.configReadAll
        page.configReadAll = false
        if (all)
            page.refreshWhenActive()
        else
            page.maybeRemoteRefresh()
    }
    Timer {
        id: configRefresh
        interval: 0
        onTriggered: page.refreshForConfigNow()
    }

    onHasKeyChanged: {
        if (page.statusStage.length === 0)
            page.refreshForConfig(true)
    }

    Connections {
        target: teslaClient
        onStatusRefreshRequested: page.refreshStatus()
        onActionRunningChanged: {
            page.readAfterInterruption()
        }
        onVehicleStatusReceived: {
            if (vin !== page.vin || command !== "body-controller-state")
                return
            // A lock/unlock in flight shows its intended state; Rust's
            // post-command refresh settles it.
            if (page.statusStage === "toggle")
                return
            page.vehicleStatus = VState.mergeBodyControllerState(page.vehicleStatus, stdOut)
            // Pushed by the phone key's own link.
            page.readingVia = ""
        }
        onCommandFinished: {
            // Another command ended (an action, or a reading not counted as
            // one): the one a refused reading gave way to, maybe.
            if (requestId !== page.statusRequestId) {
                page.readAfterInterruption()
                // A command of the user's went through.
                if (ok)
                    page.actionError = ""
            }
            if (requestId !== page.statusRequestId || page.statusStage.length === 0)
                return
            if (page.statusStage === "toggle") {
                if (!ok) {
                    page.actionError = CommandText.failure(stdErr, exitCode)
                    if (page.statusBeforeToggle !== null)
                        page.vehicleStatus = page.statusBeforeToggle
                }
                page.statusBeforeToggle = null
                // Success or not, Rust re-fetches after the telemetry settles
                // (the command can "succeed" over BLE without the vehicle
                // confirming), so the dashboard reflects reality.
                page.statusStage = ""
                page.statusRequestId = ""
                return
            }
            // Cut short or refused for an action: no error, read again
            // after it (`readInterrupted`).
            if (!ok && exitCode === CommandText.EXIT_BUSY) {
                page.statusStage = ""
                page.statusRequestId = ""
                page.readInterrupted = true
                // Refused for a reading not counted as an action: if it
                // already ended, no other end comes to retry after.
                page.readAfterInterruption()
                return
            }
            // As Rust says it went: the route can change between the send
            // and its turn (the phone key connected meanwhile). Its error
            // text goes by it too (`statusErrorText`).
            if (typeof via === "string")
                page.statusRequestVia = via
            // The parts read; a part not read (the infotainment asleep,
            // the body controller answering) says why, as a failure does.
            if (ok) {
                page.vehicleStatus = VState.mergeStatus(page.vehicleStatus, stdOut)
                page.readingVia = page.statusRequestVia
            }
            // The link lost meanwhile: the dashboard waits for the car, and
            // says so, not the failure (`statusErrorText`).
            if (!ok || stdErr.length > 0)
                page.statusError = page.waitingForCar ? "" : CommandText.failure(stdErr, exitCode)
            page.statusStage = ""
            page.statusRequestId = ""
            if (page.refreshPending) {
                refreshStatus()
            } else {
                // The way out of range taken meanwhile (the link lost): its
                // reading, which waited for this one.
                page.remoteRefreshAfterRead()
            }
        }
        onCommandError: {
            if (requestId !== page.statusRequestId)
                page.readAfterInterruption()
            if (requestId !== page.statusRequestId || page.statusStage.length === 0)
                return
            var wasToggle = page.statusStage === "toggle"
            if (wasToggle) {
                if (page.statusBeforeToggle !== null)
                    page.vehicleStatus = page.statusBeforeToggle
                page.statusBeforeToggle = null
                page.actionError = message
            } else if (page.statusError.length === 0 && !page.waitingForCar) {
                page.statusError = message
            }
            page.statusStage = ""
            page.statusRequestId = ""
            // Local submission failures never reach Rust's settle scheduler.
            if (wasToggle || page.refreshPending)
                refreshStatus()
            else
                page.remoteRefreshAfterRead()
        }
    }

    SilicaListView {
        id: listView
        anchors.fill: parent
        model: Catalog.CATEGORIES

        // The header grows after the first layout (config, banners, status
        // rows arrive asynchronously) and ListView keeps the first category
        // in place, which would open the page scrolled past the header and
        // the pull-down menu. Stay at the top until the user scrolls.
        property bool userScrolled: false
        onMovementStarted: userScrolled = true

        header: Column {
            width: listView.width
            onHeightChanged: if (!listView.userScrolled) listView.positionViewAtBeginning()

            PageHeader {
                title: "ElectricEel"
            }

            ConfigErrorBanner {
                client: teslaClient
            }

            BackgroundItem {
                width: parent.width
                height: Theme.itemSizeMedium
                onClicked: pageStack.push(Qt.resolvedUrl("SettingsPage.qml"), { teslaClient: teslaClient })

                Column {
                    anchors.verticalCenter: parent.verticalCenter
                    anchors.left: parent.left
                    anchors.leftMargin: Theme.horizontalPageMargin
                    anchors.right: parent.right
                    anchors.rightMargin: Theme.horizontalPageMargin

                    Label {
                        // The car's own name once read, else the VIN. A
                        // name is the user's text, not markup.
                        textFormat: Text.PlainText
                        text: page.vehicleName.length > 0 ? page.vehicleName
                              : page.vin.length > 0 ? page.vin : qsTr("No VIN configured")
                        color: page.vin.length > 0 ? Theme.primaryColor : Theme.secondaryColor
                    }
                    Label {
                        text: page.hasKey ? qsTr("Key ready") : qsTr("No key - tap for Settings / Pairing")
                        font.pixelSize: Theme.fontSizeExtraSmall
                        color: page.hasKey ? Theme.secondaryHighlightColor : Theme.secondaryColor
                    }
                }
            }

            // Car graphic + battery / climate readouts. The icon set and
            // presentation mirror the harbour-tcarint app this project shares
            // its icon style with.
            Rectangle {
                width: parent.width
                height: carColumn.height + Theme.paddingMedium * 2
                visible: page.hasKey && page.vin.length > 0
                color: Theme.rgba(Theme.highlightBackgroundColor, 0.08)

                Column {
                    id: carColumn
                    width: parent.width - Theme.horizontalPageMargin * 2
                    anchors.horizontalCenter: parent.horizontalCenter
                    anchors.verticalCenter: parent.verticalCenter
                    spacing: Theme.paddingSmall

                    Image {
                        id: carImage
                        width: parent.width * 0.85
                        height: Theme.itemSizeExtraLarge * 1.5
                        anchors.horizontalCenter: parent.horizontalCenter
                        fillMode: Image.PreserveAspectFit
                        // An explicit config model override wins; otherwise
                        // the VIN is parsed for the model.
                        source: VState.carImageSource(page.model, page.vin)
                        sourceSize: Qt.size(width * 2, height * 2)
                    }

                    Row {
                        anchors.horizontalCenter: parent.horizontalCenter
                        spacing: Theme.paddingMedium

                        Icon {
                            id: batteryIcon
                            source: page.batteryIconSource()
                            height: Theme.iconSizeSmallPlus
                            width: height
                        }

                        Label {
                            id: batteryLabel
                            anchors.verticalCenter: batteryIcon.verticalCenter
                            font.pixelSize: Theme.fontSizeSmall
                            color: Theme.primaryColor
                            text: page.vehicleStatus.batteryLevel === null ? "--" :
                                  (page.vehicleStatus.batteryLevel + "%" +
                                   // Charging, Starting and Calibrating match the charging toggle.
                                   (Catalog.nearlyCharging(page.vehicleStatus) ? qsTr(" • charging") : ""))
                        }

                        Label {
                            id: tempLabel
                            anchors.verticalCenter: batteryIcon.verticalCenter
                            visible: page.vehicleStatus.insideTemp !== null
                            font.pixelSize: Theme.fontSizeSmall
                            color: Theme.secondaryColor
                            text: visible ? qsTr("• %1°C").arg(page.vehicleStatus.insideTemp.toFixed(0)) : ""
                        }
                    }

                    Row {
                        width: carColumn.width
                        spacing: Theme.paddingSmall

                        BusyIndicator {
                            size: BusyIndicatorSize.ExtraSmall
                            running: page.statusStage.length > 0
                            visible: running
                        }
                        Label {
                            width: parent.width - Theme.itemSizeSmall
                            wrapMode: Text.Wrap
                            horizontalAlignment: Text.AlignHCenter
                            font.pixelSize: Theme.fontSizeTiny
                            color: (page.statusError.length > 0 || page.actionError.length > 0)
                                   && page.statusStage.length === 0 ? Theme.highlightColor : Theme.secondaryColor
                            // Home Assistant's or Tesla's error text: never markup.
                            textFormat: Text.PlainText
                            text: {
                                // Read the periodic tick so elapsed time recomputes
                                // between refreshes (see statusAgeTimer above).
                                var _ = page.statusAgeTick
                                var age = VState.minutesAgo(page.vehicleStatus.updatedAt)
                                if (page.statusStage.length > 0)
                                    return qsTr("Updating...")
                                if (page.actionError.length > 0)
                                    return page.actionError
                                if (page.statusError.length > 0)
                                    return page.statusErrorText()
                                if (page.waitingForCar && age < 0)
                                    return qsTr("Waiting for the car: the status updates when the phone key connects")
                                if (page.waitingForCar && age === 0)
                                    return qsTr("Updated just now, waiting for the car")
                                if (page.waitingForCar)
                                    return qsTr("Updated %1m ago, waiting for the car").arg(age)
                                if (age < 0)
                                    return qsTr("Pull down to refresh status")
                                if (page.readingVia === "home_assistant" && age === 0)
                                    return qsTr("Updated just now, through Home Assistant")
                                if (page.readingVia === "home_assistant")
                                    return qsTr("Updated %1m ago, through Home Assistant").arg(age)
                                if (page.readingVia === "fleet_api" && age === 0)
                                    return qsTr("Updated just now, through Tesla's servers")
                                if (page.readingVia === "fleet_api")
                                    return qsTr("Updated %1m ago, through Tesla's servers").arg(age)
                                if (age === 0)
                                    return qsTr("Updated just now")
                                return qsTr("Updated %1m ago").arg(age)
                            }
                        }
                    }
                }
            }

            // Quick actions straight on the front page. Each icon mirrors the
            // vehicle's actual state (closed padlock when locked, highlighted
            // fan/window when climate/windows are on), not the action a tap
            // triggers. Frunk and trunk stay plain "open" actions: their
            // icons show no state (the status's closures say it).
            Rectangle {
                width: parent.width
                height: quickRow.height + Theme.paddingMedium * 2
                visible: page.hasKey && page.vin.length > 0
                color: Theme.rgba(Theme.highlightBackgroundColor, 0.08)

                Row {
                    id: quickRow
                    anchors.horizontalCenter: parent.horizontalCenter
                    anchors.verticalCenter: parent.verticalCenter
                    spacing: Theme.paddingSmall
                    readonly property real buttonSize: Math.min(Theme.itemSizeMedium,
                        (parent.width - Theme.horizontalPageMargin * 2 - spacing * 4) / 5)

                    Repeater {
                        model: [
                            { action: "lock", highlighted: page.vehicleStatus.locked === true,
                              icon: page.vehicleStatus.locked === false ? "../../img/icons/lock_open.svg" : "../../img/icons/lock.svg" },
                            { action: "climate", highlighted: page.vehicleStatus.isClimateOn === true,
                              icon: "../../img/icons/fan1.svg" },
                            { action: "frunk", highlighted: false, icon: "../../img/icons/frunk.svg" },
                            { action: "trunk", highlighted: false, icon: "../../img/icons/trunk.svg" },
                            { action: "windows", highlighted: page.vehicleStatus.windowsOpen === true,
                              icon: "../../img/icons/window.svg" }
                        ]

                        SecondaryButton {
                            width: quickRow.buttonSize
                            height: quickRow.buttonSize
                            icon.height: Theme.iconSizeSmallPlus
                            icon.width: Theme.iconSizeSmallPlus
                            icon.source: modelData.icon
                            icon.color: "#5f6368"
                            icon.highlightColor: "white"
                            icon.highlighted: modelData.highlighted
                            // An action at a time (any page's); a status
                            // reading gives way (`startAction`).
                            enabled: !teslaClient.actionRunning && page.statusStage !== "toggle"
                            onClicked: page.quickAction(modelData.action)
                        }
                    }
                }
            }

            SectionHeader { text: qsTr("Categories") }
        }

        delegate: BackgroundItem {
            width: listView.width
            height: Theme.itemSizeMedium

            onClicked: pageStack.push(Qt.resolvedUrl("CategoryPage.qml"), {
                teslaClient: teslaClient,
                categoryId: modelData.id,
                categoryTitle: modelData.title,
                dashboard: page
            })

            Icon {
                id: categoryIcon
                source: modelData.icon
                height: Theme.iconSizeSmallPlus
                width: height
                color: "#5f6368"
                anchors.verticalCenter: parent.verticalCenter
                anchors.left: parent.left
                anchors.leftMargin: Theme.horizontalPageMargin
            }

            Label {
                anchors.verticalCenter: parent.verticalCenter
                anchors.left: categoryIcon.right
                anchors.leftMargin: Theme.paddingMedium
                anchors.right: forwardIcon.left
                anchors.rightMargin: Theme.paddingMedium
                text: modelData.title
                truncationMode: TruncationMode.Fade
            }

            Icon {
                id: forwardIcon
                source: "../../img/icons/arrow_forward.svg"
                height: Theme.iconSizeSmall
                width: height
                color: "#5f6368"
                anchors.verticalCenter: parent.verticalCenter
                anchors.right: parent.right
                anchors.rightMargin: Theme.horizontalPageMargin
            }
        }

        PullDownMenu {
            MenuItem {
                text: qsTr("Send Destination")
                onClicked: pageStack.push(Qt.resolvedUrl("NavigationPage.qml"), { teslaClient: teslaClient })
            }
            MenuItem {
                text: qsTr("Pair Vehicle")
                onClicked: pageStack.push(Qt.resolvedUrl("PairingPage.qml"), { teslaClient: teslaClient })
            }
            MenuItem {
                text: qsTr("Settings")
                onClicked: pageStack.push(Qt.resolvedUrl("SettingsPage.qml"), { teslaClient: teslaClient })
            }
            MenuItem {
                text: qsTr("Refresh Status")
                visible: page.hasKey && page.vin.length > 0
                onClicked: {
                    page.actionError = ""
                    page.refreshStatus()
                }
            }
        }

        VerticalScrollDecorator {}
    }
}
