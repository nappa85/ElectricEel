import QtQuick 2.6

// "What's new" once per version, the first time the app is in the
// foreground after an update: the phone key may have started it in the
// background. Shown, it is marked seen (Rust's changelog.rs).
Item {
    id: launcher

    property var client
    // The window's pageStack: busy while a page moves, push().
    property var stack
    property bool active: false

    property string request: ""
    property var unseen: null
    // At most once per run: marking it seen is asynchronous, and until
    // Rust's next config_loaded changelogPending still reads true (the
    // push's own busy change would ask again, opening it twice).
    property bool shown: false

    onActiveChanged: launcher.check()
    // Opened in the foreground, active is true from the start: no change.
    Component.onCompleted: launcher.check()

    function check() {
        if (!launcher.active || !launcher.client || !launcher.stack)
            return
        if (launcher.unseen !== null) {
            if (launcher.stack.busy)
                return
            var releases = launcher.unseen
            launcher.unseen = null
            launcher.shown = true
            if (releases.length > 0)
                launcher.stack.push(Qt.resolvedUrl("pages/ChangelogPage.qml"), { releases: releases })
            launcher.client.markChangelogSeen()
            return
        }
        if (launcher.shown || !launcher.client.changelogPending || launcher.request.length > 0)
            return
        launcher.request = launcher.client.newRequestId("changelog")
        launcher.client.requestChangelog(launcher.request, true)
    }

    Connections {
        target: launcher.client
        ignoreUnknownSignals: true
        onChangelogPendingChanged: launcher.check()
        onChangelogReceived: {
            if (requestId !== launcher.request)
                return
            launcher.request = ""
            launcher.unseen = releases
            launcher.check()
        }
    }

    Connections {
        target: launcher.stack
        ignoreUnknownSignals: true
        onBusyChanged: launcher.check()
    }
}
