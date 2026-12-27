import QtQuick 2.6
import Sailfish.Silica 1.0
import "../js/CommandCatalog.js" as Catalog
import "../js/CommandText.js" as CommandText
import "../js/CommandResult.js" as Result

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
    property string pendingCmd: ""
    property string pendingLabel: ""
    property string pendingId: ""
    property string lastResult: ""
    property bool lastOk: true
    // The readable rows of the last reply, shown on ResultPage when the
    // result line is tapped; empty when the line says it all.
    property var lastRows: []

    // Commands gated by status (see CommandCatalog's visibleWhen): only the
    // toggle action matching the current vehicle state is listed, so the page
    // mirrors reality instead of offering a mix of "on" and "off" rows.
    property var visibleCommands: page.category
                                   ? page.category.commands.filter(function(commandDef) {
                                         return commandDef.listed !== false && page.commandVisible(commandDef)
                                     })
                                   : []

    function commandVisible(commandDef) {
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

    // A pending reply belongs to the previous car (its ID carries that VIN).
    onVinChanged: {
        page.pendingCmd = ""
        page.pendingLabel = ""
        page.lastResult = ""
        page.lastRows = []
    }

    Connections {
        target: teslaClient
        onCommandFinished: {
            if (requestId !== page.pendingCmd)
                return
            page.pendingCmd = ""
            page.lastOk = ok
            if (ok) {
                var reply = Result.format(page.pendingId, stdOut, teslaClient.publicKeyPem)
                page.lastResult = reply.summary
                page.lastRows = reply.rows
            } else {
                page.lastResult = CommandText.failure(stdErr, exitCode)
                page.lastRows = []
            }
        }
        onCommandError: {
            if (requestId !== page.pendingCmd)
                return
            page.pendingCmd = ""
            page.lastOk = false
            page.lastResult = message
            page.lastRows = []
        }
    }

    function execute(commandDef, argValues) {
        page.pendingCmd = teslaClient.newRequestId(commandDef.id, page.vin)
        page.pendingId = commandDef.id
        page.pendingLabel = commandDef.label
        page.lastResult = ""
        page.lastRows = []
        teslaClient.runCommand(page.pendingCmd, commandDef.id, argValues || [],
                               Catalog.refreshesStatus(commandDef.id))
    }

    function openArgs(commandDef) {
        var dialog = pageStack.push(Qt.resolvedUrl("ArgumentDialog.qml"), { commandDef: page.commandWithStateDefaults(commandDef) })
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
        var copy = {
            id: commandDef.id,
            label: commandDef.label,
            fixedArgs: commandDef.fixedArgs,
            visibleWhen: commandDef.visibleWhen,
            args: (commandDef.args || []).map(function(a) {
                var c = {}
                for (var k in a)
                    c[k] = a[k]
                if (c.source === "ownPublicKey")
                    c.def = teslaClient.publicKeyPem
                var cur = c.stateDefault ? status[c.stateDefault] : undefined
                if (c.stateDefault && cur !== undefined && cur !== null
                        && (c.min === undefined || cur >= c.min)
                        && (c.max === undefined || cur <= c.max)) {
                    c.def = cur
                }
                return c
            })
        }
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
                visible: page.pendingCmd.length > 0 || page.lastResult.length > 0
                color: Theme.rgba(page.lastOk ? Theme.secondaryHighlightColor : Theme.highlightBackgroundColor,
                                  detailsArea.pressed ? 0.3 : 0.15)

                // A reply with details (vehicle state, session info) opens
                // them in full.
                MouseArea {
                    id: detailsArea
                    anchors.fill: parent
                    enabled: page.pendingCmd.length === 0 && page.lastRows.length > 0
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
                        running: page.pendingCmd.length > 0
                        visible: running
                    }
                    Label {
                        width: parent.width - (page.pendingCmd.length > 0 ? Theme.itemSizeSmall : 0)
                        wrapMode: Text.Wrap
                        font.pixelSize: Theme.fontSizeExtraSmall
                        color: page.lastOk ? Theme.primaryColor : Theme.highlightColor
                        text: page.pendingCmd.length > 0 ? qsTr("Running %1...").arg(page.pendingLabel) : page.lastResult
                    }
                }
            }
        }

        delegate: BackgroundItem {
            width: listView.width
            height: Theme.itemSizeMedium
            enabled: teslaClient.configReady && page.pendingCmd.length === 0

            onClicked: {
                if (modelData.page) {
                    var properties = { teslaClient: teslaClient, title: modelData.label }
                    for (var key in modelData.pageProperties)
                        properties[key] = modelData.pageProperties[key]
                    pageStack.push(Qt.resolvedUrl(modelData.page), properties)
                } else if (modelData.args && modelData.args.length > 0) {
                    page.openArgs(modelData)
                } else {
                    page.execute(modelData, modelData.fixedArgs || [])
                }
            }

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
