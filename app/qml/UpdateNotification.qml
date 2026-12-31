import QtQuick 2.6
import Nemo.DBus 2.0
import Nemo.Notifications 1.0
import "js/AppBus.js" as AppBus

// Tells the user a newer release is out (Rust's update check, once a day:
// helper/src/update.rs). Its actions call back into this process over the
// app's own D-Bus name, as the status notification's do. They take no
// arguments and act only on the release shown: the D-Bus methods are
// reachable by any session process.
Item {
    id: root
    property var client: null

    readonly property string dbusService: AppBus.SERVICE
    readonly property string dbusPath: "/org/electriceel/Update"
    readonly property string dbusInterface: "org.electriceel.Update1"

    // The release last shown, empty once acted on or turned off.
    property string version: ""
    property string url: ""

    function show(newVersion, newUrl) {
        version = newVersion
        url = newUrl
        notification.summary = qsTr("ElectricEel %1 is available").arg(newVersion)
        notification.body = qsTr("Tap to open the release page.")
        notification.previewSummary = notification.summary
        notification.previewBody = notification.body
        notification.remoteActions = [{
            name: "default",
            displayName: qsTr("Open release page"),
            service: dbusService, path: dbusPath, iface: dbusInterface,
            method: "openRelease", arguments: []
        }, {
            name: "skip",
            displayName: qsTr("Skip this version"),
            service: dbusService, path: dbusPath, iface: dbusInterface,
            method: "skipVersion", arguments: []
        }, {
            name: "off",
            displayName: qsTr("Don't check again"),
            service: dbusService, path: dbusPath, iface: dbusInterface,
            method: "stopChecking", arguments: []
        }]
        notification.publish()
    }

    function hide() {
        if (version.length > 0)
            notification.close()
        version = ""
        url = ""
    }

    Notification {
        id: notification
        appName: "ElectricEel"
        appIcon: "harbour-electric-eel"
        urgency: Notification.Normal
        isTransient: false
        // Not cleared when closed: lipstick closes it when an action is
        // invoked, and that may arrive before the action's call.
    }

    DBusAdaptor {
        service: root.dbusService
        path: root.dbusPath
        iface: root.dbusInterface
        xml: '<interface name="org.electriceel.Update1">'
             + '<method name="openRelease"/>'
             + '<method name="skipVersion"/>'
             + '<method name="stopChecking"/>'
             + '</interface>'

        function openRelease() {
            if (root.url.length > 0)
                Qt.openUrlExternally(root.url)
            root.hide()
        }
        function skipVersion() {
            if (root.version.length > 0 && root.client)
                root.client.skipUpdate(root.version)
            root.hide()
        }
        function stopChecking() {
            if (root.client)
                root.client.setUpdateCheck(false)
            root.hide()
        }
    }

    Connections {
        target: root.client
        ignoreUnknownSignals: true
        onUpdateAvailable: root.show(version, url)
        // Turned off in Settings: what is shown goes too.
        onUpdateCheckChanged: {
            if (!root.client.updateCheck)
                root.hide()
        }
    }

    Component.onDestruction: root.hide()
}
