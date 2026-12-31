import QtQuick 2.0
import QtTest 1.0
import "../../qml"

// ChangelogLauncher: "What's new" opens once, in the foreground, after an
// update.
TestCase {
    id: test
    name: "ChangelogLauncher"
    when: windowShown

    QtObject {
        id: fakeClient
        property bool changelogPending: false
        property var requests: []
        property int seen: 0
        signal changelogReceived(string requestId, var releases)
        signal changelogFailed(string requestId)
        function newRequestId(prefix) { return prefix + ":" + requests.length }
        function requestChangelog(requestId, unseen) { requests = requests.concat([requestId]) }
        function markChangelogSeen() { seen++ }
    }

    QtObject {
        id: fakeStack
        property bool busy: false
        property var pushed: []
        function push(url, properties) {
            pushed = pushed.concat([properties.releases])
            busy = true
        }
    }

    Component {
        id: launcherComponent
        ChangelogLauncher { client: fakeClient; stack: fakeStack }
    }

    function init() {
        fakeClient.changelogPending = false
        fakeClient.requests = []
        fakeClient.seen = 0
        fakeStack.busy = false
        fakeStack.pushed = []
    }

    function test_it_opens_once_though_seen_is_saved_later() {
        fakeClient.changelogPending = true
        var launcher = createTemporaryObject(launcherComponent, test)
        // In the background: not yet.
        compare(fakeClient.requests.length, 0)
        launcher.active = true
        compare(fakeClient.requests.length, 1)
        fakeClient.changelogReceived(fakeClient.requests[0], [{ version: "0.8.0", date: "2026-12-27", changes: ["New"] }])
        compare(fakeStack.pushed.length, 1)
        compare(fakeClient.seen, 1)
        // The push ends while Rust has not yet answered that it is seen.
        fakeStack.busy = false
        launcher.active = false
        launcher.active = true
        compare(fakeClient.requests.length, 1)
        compare(fakeStack.pushed.length, 1)
    }

    function test_it_waits_for_the_page_stack() {
        fakeClient.changelogPending = true
        fakeStack.busy = true
        var launcher = createTemporaryObject(launcherComponent, test, { active: true })
        fakeClient.changelogReceived(fakeClient.requests[0], [{ version: "0.8.0", date: "", changes: ["New"] }])
        compare(fakeStack.pushed.length, 0)
        fakeStack.busy = false
        compare(fakeStack.pushed.length, 1)
    }

    function test_opened_in_the_foreground_it_asks_at_once() {
        fakeClient.changelogPending = true
        createTemporaryObject(launcherComponent, test, { active: true })
        compare(fakeClient.requests.length, 1)
    }

    // A request that could not be sent marks nothing seen, and is made
    // again the next time the app is in front.
    function test_a_request_not_sent_is_made_again() {
        fakeClient.changelogPending = true
        var launcher = createTemporaryObject(launcherComponent, test, { active: true })
        fakeClient.changelogFailed(fakeClient.requests[0])
        compare(fakeClient.seen, 0)
        compare(fakeStack.pushed.length, 0)
        launcher.active = false
        launcher.active = true
        compare(fakeClient.requests.length, 2)
    }

    function test_nothing_is_due_nothing_opens() {
        createTemporaryObject(launcherComponent, test, { active: true })
        compare(fakeClient.requests.length, 0)
        compare(fakeStack.pushed.length, 0)
    }
}
