import QtQuick 2.0
import QtTest 1.0
import "../../qml/pages"

// PairingPage: what it offers while a command runs, and which answers it
// shows. Replace Key unpairs the phone, so it is offered only for a key
// Rust says can't be used.
TestCase {
    id: test
    name: "PairingPage"
    width: 540
    height: 960
    when: windowShown

    QtObject {
        id: client
        property string vin: "VIN"
        property string publicKeyPem: "PEM"
        property bool configReady: true
        property string configError: ""
        property string phoneKeyStatus: ""
        property string phoneKeyLink: "unpaired"
        property bool actionRunning: false
        property var requests: []
        property int refreshes: 0
        signal keyGenerated(string requestId, bool ok, string publicKeyPem, string errorMessage, bool unusable)
        signal paired(string requestId, bool ok, string output, string errorMessage)
        // A submit refused (queue full) answers before returning.
        property bool refuseSubmit: false
        property int ids: 0
        function newRequestId(prefix, vin) { ids++; return prefix + "#" + ids + ":" + vin }
        function generateKey(id, force) {
            requests = requests.concat([{ id: id, force: force }])
            if (refuseSubmit)
                keyGenerated(id, false, "", "request queue full", false)
            else
                actionRunning = true
        }
        function pair(id) {
            requests = requests.concat([{ id: id }])
            if (refuseSubmit)
                paired(id, false, "", "request queue full")
            else
                actionRunning = true
        }
        function refreshConfig() { refreshes++ }
    }

    Component {
        id: pageComponent
        PairingPage {}
    }

    // A TestCase is hidden, and so would be every button on the page.
    function initTestCase() {
        test.visible = true
    }

    function init() {
        client.requests = []
        client.refreshes = 0
        client.actionRunning = false
        client.refuseSubmit = false
    }

    function button(item, text) {
        for (var i = 0; i < item.children.length; i++) {
            var child = item.children[i]
            if (child.text === text && typeof child.clicked === "function")
                return child
            var found = button(child, text)
            if (found)
                return found
        }
        return null
    }

    function open() {
        return createTemporaryObject(pageComponent, test, { teslaClient: client, width: 540, height: 960 })
    }

    // Generate Key refused as busy (a slow command through Home Assistant
    // holds the one command's place): the key is fine, so no Replace Key.
    function test_a_busy_refusal_offers_no_replacement() {
        var page = open()
        page.generate(false)
        client.actionRunning = false
        client.keyGenerated(client.requests[0].id, false, "", "Another command is running", false)
        verify(!page.keyFailed)
        verify(!button(page, "Replace Key").visible)
        verify(!page.generating)
    }

    function test_an_unusable_key_offers_a_replacement() {
        var page = open()
        page.generate(false)
        client.actionRunning = false
        client.keyGenerated(client.requests[0].id, false, "", "unreadable key", true)
        verify(page.keyFailed)
        verify(button(page, "Replace Key").visible)
    }

    // A replacement refused as busy: the key is still unusable, and
    // Replace Key stays.
    function test_a_refused_replacement_keeps_replace_key() {
        var page = open()
        page.generate(false)
        client.actionRunning = false
        client.keyGenerated(client.requests[0].id, false, "", "unreadable key", true)
        page.generate(true)
        client.actionRunning = false
        client.keyGenerated(client.requests[1].id, false, "", "Another command is running", false)
        verify(page.keyFailed)
        verify(button(page, "Replace Key").visible)
    }

    // A submit refused answers at once: the page is not left spinning.
    function test_a_request_refused_on_submit_ends() {
        var page = open()
        client.refuseSubmit = true
        page.generate(false)
        verify(!page.generating)
        page.pair()
        verify(!page.pairing)
    }

    // Any command running, this page's or another's: nothing is offered
    // that Rust would refuse.
    function test_nothing_is_offered_while_a_command_runs() {
        var page = open()
        client.actionRunning = true
        verify(!button(page, "Generate Key").enabled)
        verify(!button(page, "Pair with Vehicle").enabled)
        verify(!button(page, "List Enrolled Keys").enabled)
        client.actionRunning = false
        verify(button(page, "Generate Key").enabled)
        verify(button(page, "Pair with Vehicle").enabled)
    }

    // The page's remorse countdown (Silica's RemorsePopup).
    function remorse(item) {
        for (var i = 0; i < item.children.length; i++) {
            if (item.children[i].deferred !== undefined)
                return item.children[i]
        }
        return null
    }

    // While "Replacing key" counts down, nothing else starts: a pairing
    // tapped then would hold the one command's place, the replacement be
    // refused, and its answer cover the NFC instructions.
    function test_nothing_starts_while_a_replacement_counts_down() {
        var page = open()
        page.generate(false)
        client.actionRunning = false
        client.keyGenerated(client.requests[0].id, false, "", "unreadable key", true)
        var popup = remorse(page)
        popup.deferred = true
        button(page, "Replace Key").clicked()
        verify(!button(page, "Pair with Vehicle").enabled, "Pair offered during the countdown")
        verify(!button(page, "Generate Key").enabled)
        verify(!button(page, "Replace Key").enabled)
        // Cancelled, they are offered again.
        popup.cancel()
        verify(button(page, "Pair with Vehicle").enabled)
        // Done, the replacement runs.
        button(page, "Replace Key").clicked()
        popup.finish()
        compare(client.requests[1].force, true)
    }

    // The page reopened during a pairing started on one since closed: it
    // offers no second one, and shows the first one's answer.
    function test_a_page_reopened_during_a_pairing_shows_its_answer() {
        var first = open()
        var id = "pair:elsewhere"
        client.pair(id)
        first.destroy()
        wait(0)
        var page = open()
        verify(!button(page, "Pair with Vehicle").enabled)
        client.actionRunning = false
        client.paired(id, true, "added", "")
        compare(page.pairStatus, "Paired.\nadded")
        compare(client.refreshes, 1)
    }

    // A page with its own pairing running shows its answer, not another
    // request's.
    function test_a_pairing_is_ended_by_its_own_answer() {
        var page = open()
        page.pair()
        verify(page.pairing)
        client.paired("pair:other", false, "", "Another command is running")
        verify(page.pairing)
        client.actionRunning = false
        client.paired(client.requests[0].id, false, "", "no card")
        verify(!page.pairing)
        compare(page.pairStatus, "Pairing failed: no card")
    }
}
