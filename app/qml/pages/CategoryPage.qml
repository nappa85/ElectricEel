import QtQuick 2.6
import Sailfish.Silica 1.0
import "../js/CommandCatalog.js" as Catalog
import "../js/CommandResult.js" as Result
import "../components"

Page {
    id: page
    property var teslaClient
    property string categoryId
    property string categoryTitle
    readonly property string vin: teslaClient ? teslaClient.vin : ""
    // The dashboard page that owns the live vehicle reading. Rust's
    // post-command refresh updates it while this page is open, so toggle
    // rows and the subtitle follow the car instead of a push-time snapshot.
    property Item dashboard: null
    readonly property var vehicleStatus: dashboard ? dashboard.vehicleStatus : null

    property var category: Catalog.findCategory(categoryId)
    // A command runs (one at a time: the rows are disabled meanwhile).
    readonly property bool busy: commands.running.length > 0
    // A row may start one: none runs, and none counts down (`confirming`).
    readonly property bool idle: commands.idle && !confirming.counting
    property string pendingLabel: ""
    property string lastResult: ""
    property bool lastOk: true
    // The readable rows of the last reply, shown on ResultPage when the
    // result line is tapped; empty when the line says it all.
    property var lastRows: []

    // Commands gated by status (see CommandCatalog's visibleWhen): only the
    // toggle action matching the current vehicle state is listed, so the page
    // mirrors reality instead of offering a mix of "on" and "off" rows.
    // Assigned only when the rows change: a new list for every status
    // update (every 15 s while the phone key is linked) reset the view to
    // its top.
    property var visibleCommands: []
    function updateVisibleCommands() {
        var next = page.category
                ? page.category.commands.filter(function(commandDef) {
                      return page.commandVisible(commandDef)
                  })
                : []
        var same = next.length === page.visibleCommands.length
                && next.every(function(commandDef, i) { return commandDef === page.visibleCommands[i] })
        if (!same)
            page.visibleCommands = next
    }
    onVehicleStatusChanged: page.updateVisibleCommands()
    onCategoryChanged: page.updateVisibleCommands()
    Component.onCompleted: page.updateVisibleCommands()

    function commandVisible(commandDef) {
        if (commandDef.unlisted)
            return false
        if (!page.vehicleStatus || !commandDef.visibleWhen)
            return true
        return commandDef.visibleWhen(page.vehicleStatus)
    }

    function statusSubtitle() {
        if (!vehicleStatus)
            return ""
        if (categoryId === "climate") {
            if (vehicleStatus.insideTemp === null)
                return ""
            return qsTr("%1 • %2°C inside")
                .arg(vehicleStatus.isClimateOn ? qsTr("Climate on") : qsTr("Climate off"))
                .arg(vehicleStatus.insideTemp.toFixed(0))
        }
        if (categoryId === "charging") {
            if (vehicleStatus.batteryLevel === null)
                return ""
            return qsTr("%1% battery%2")
                .arg(vehicleStatus.batteryLevel)
                // Charging, Starting and Calibrating match the charging toggle.
                .arg(Catalog.nearlyCharging(vehicleStatus) ? qsTr(" • Charging") : "")
        }
        if (categoryId === "security") {
            if (vehicleStatus.locked === null)
                return ""
            return vehicleStatus.locked ? qsTr("Doors locked") : qsTr("Doors unlocked")
        }
        return ""
    }

    // A pending reply belongs to the previous car, as a countdown does.
    onVinChanged: {
        confirming.cancel()
        page.pendingLabel = ""
        page.lastResult = ""
        page.lastRows = []
    }

    CommandRunner {
        id: commands
        client: page.teslaClient
        prefix: "category"
        onFinished: page.finished(what, ok, stdOut, error)
    }

    function finished(command, ok, stdOut, error) {
        page.lastOk = ok
        if (ok) {
            var reply = Result.format(command, stdOut)
            page.lastResult = reply.summary
            page.lastRows = reply.rows
        } else {
            page.lastResult = error
            page.lastRows = []
        }
    }

    function execute(commandDef, argValues) {
        page.pendingLabel = commandDef.label
        page.lastResult = ""
        page.lastRows = []
        commands.run(commandDef.id, commandDef.id, argValues || [],
                     { refresh: Catalog.refreshesStatus(commandDef.id) })
    }

    // A row tapped: its page, its arguments' dialog, or the command, after
    // a countdown for one that cannot be undone (`Catalog.confirmed`).
    function tap(commandDef) {
        if (commandDef.page) {
            var properties = { teslaClient: teslaClient, title: commandDef.label }
            for (var key in commandDef.pageProperties)
                properties[key] = commandDef.pageProperties[key]
            pageStack.push(Qt.resolvedUrl(commandDef.page), properties)
        } else if (commandDef.args && commandDef.args.length > 0) {
            page.openArgs(commandDef)
        } else if (commandDef.remorse) {
            confirming.execute(commandDef.remorse, function() {
                page.execute(commandDef, commandDef.fixedArgs || [])
            })
        } else {
            page.execute(commandDef, commandDef.fixedArgs || [])
        }
    }

    RemorsePopup { id: remorsePopup }
    RemorseGuard {
        id: confirming
        popup: remorsePopup
    }

    function openArgs(commandDef) {
        var dialog = pageStack.push(Qt.resolvedUrl("ArgumentDialog.qml"), {
            commandDef: page.commandWithStateDefaults(commandDef), teslaClient: page.teslaClient })
        dialog.accepted.connect(function() {
            execute(commandDef, dialog.values)
        })
    }

    // Clones a commandDef whose args' `def` values are seeded from the
    // dashboard reading wherever the catalog marked a `stateDefault` field and
    // the reading exists and is within the arg's own min/max. Always a copy:
    // the catalog (CommandCatalog.js) is a shared library singleton. Falls
    // back to the catalog's hardcoded `def` when status isn't loaded.
    function commandWithStateDefaults(commandDef) {
        var status = page.vehicleStatus || {}
        var copy = Catalog.copyCommand(commandDef)
        copy.args.forEach(function(c) {
            if (c.source === "ownPublicKey")
                c.def = teslaClient.publicKeyPem
            var cur = c.stateDefault ? status[c.stateDefault] : undefined
            if (c.stateDefault && cur !== undefined && cur !== null
                    && (c.min === undefined || cur >= c.min)
                    && (c.max === undefined || cur <= c.max)) {
                c.def = cur
            }
        })
        return copy
    }

    SilicaListView {
        id: listView
        anchors.fill: parent
        model: page.visibleCommands

        header: Column {
            width: listView.width

            PageHeader { title: categoryTitle }

            ConfigErrorBanner { client: teslaClient }

            Label {
                width: parent.width - Theme.horizontalPageMargin * 2
                anchors.horizontalCenter: parent.horizontalCenter
                visible: text.length > 0
                wrapMode: Text.Wrap
                font.pixelSize: Theme.fontSizeExtraSmall
                color: Theme.secondaryColor
                text: page.statusSubtitle()
            }

            Rectangle {
                width: parent.width
                height: resultLabel.height + Theme.paddingMedium * 2
                visible: page.busy || page.lastResult.length > 0
                color: Theme.rgba(page.lastOk ? Theme.secondaryHighlightColor : Theme.highlightBackgroundColor,
                                  detailsArea.pressed ? 0.3 : 0.15)

                // A reply with details (vehicle state, session info) opens
                // them in full.
                MouseArea {
                    id: detailsArea
                    anchors.fill: parent
                    enabled: !page.busy && page.lastRows.length > 0
                    onClicked: pageStack.push(Qt.resolvedUrl("ResultPage.qml"),
                                              { title: page.pendingLabel, rows: page.lastRows })
                }

                Row {
                    id: resultLabel
                    anchors.left: parent.left
                    anchors.right: parent.right
                    anchors.margins: Theme.horizontalPageMargin
                    anchors.verticalCenter: parent.verticalCenter
                    spacing: Theme.paddingSmall

                    BusyIndicator {
                        size: BusyIndicatorSize.Small
                        running: page.busy
                        visible: running
                    }
                    Label {
                        width: parent.width - (page.busy ? Theme.itemSizeSmall : 0)
                        wrapMode: Text.Wrap
                        font.pixelSize: Theme.fontSizeExtraSmall
                        // What the car or a server said: never markup.
                        textFormat: Text.PlainText
                        color: page.lastOk ? Theme.primaryColor : Theme.highlightColor
                        text: page.busy ? qsTr("Running %1...").arg(page.pendingLabel) : page.lastResult
                    }
                }
            }
        }

        delegate: BackgroundItem {
            width: listView.width
            height: Theme.itemSizeMedium
            enabled: teslaClient.configReady && page.idle

            onClicked: page.tap(modelData)

            Label {
                anchors.verticalCenter: parent.verticalCenter
                anchors.left: parent.left
                anchors.leftMargin: Theme.horizontalPageMargin
                anchors.right: parent.right
                anchors.rightMargin: Theme.horizontalPageMargin
                text: modelData.label
                truncationMode: TruncationMode.Fade
            }
        }

        VerticalScrollDecorator {}
    }
}
