import QtQuick 2.0
import QtTest 1.0
import "../../qml/pages"

// FirstPage, the dashboard, in a real QML engine: its bindings (the way
// out of range, waiting for the car) as the page computes them, not as a
// test sets them.
TestCase {
    id: test
    name: "FirstPage"
    width: 540
    height: 960
    when: windowShown

    QtObject {
        id: client
        property string vin: "VIN"
        property string model: ""
        property string vehicleName: "Teresa"
        property bool hasKey: true
        property bool configReady: true
        property string configError: ""
        property bool actionRunning: false
        property bool phoneKeyActive: true
        property string phoneKeyLink: "connected"
        property string remoteMode: "home_assistant"
        property bool remoteUsable: true
        property var reads: []
        property int ids: 0
        signal commandFinished(string requestId, bool ok, string stdOut, string stdErr, int exitCode, string via)
        signal commandError(string requestId, string message)
        signal statusRefreshRequested()
        signal vehicleStatusReceived(string vin, string command, string stdOut)
        function newRequestId(prefix, vin) { ids++; return prefix + "#" + ids + ":" + vin }
        function readStatus(id) { reads = reads.concat([id]) }
        function runCommand(id, cmd, args, refresh) {}
    }

    Component {
        id: pageComponent
        FirstPage {}
    }

    function init() {
        client.reads = []
        client.phoneKeyLink = "connected"
        client.remoteMode = "home_assistant"
        client.remoteUsable = true
    }

    function open() {
        var page = createTemporaryObject(pageComponent, test, { teslaClient: client, width: 540, height: 960 })
        // Its own reads at opening (the configuration, maybe one after
        // another) are not these tests'.
        for (var i = 0; i < 5; i++) {
            wait(20)
            if (page.statusRequestId.length > 0)
                client.commandFinished(page.statusRequestId, true, "{}", "", 0, "")
        }
        compare(page.statusStage, "")
        client.reads = []
        return page
    }

    // Over Bluetooth, the link lost mid-read with no way out of range: the
    // dashboard waits for the car, and says no failure over that.
    function test_a_link_lost_mid_read_waits_for_the_car() {
        client.remoteMode = "off"
        var page = open()
        page.refreshStatus()
        compare(client.reads.length, 1)
        client.phoneKeyLink = "disconnected"
        verify(page.waitingForCar)
        client.commandFinished(client.reads[0], false, "", "vehicle not connected", 1, "")
        compare(page.statusError, "")
    }

    // The phone key connecting with the app open reads the status: the
    // page waited for the car until then, and stops as it connects.
    function test_connecting_reads_the_status() {
        client.remoteMode = "off"
        client.phoneKeyLink = "disconnected"
        var page = open()
        if (!page.appActive)
            skip("the application is not active under this test runner")
        verify(page.waitingForCar)
        client.phoneKeyLink = "connected"
        tryVerify(function() { return client.reads.length === 1 }, 1000, "no reading")
    }

    // A reading away from the car that fails (the car asleep, the server
    // down) is not read again at once: its failure stays said, and Home
    // Assistant or Tesla is not asked again and again.
    function test_a_failed_remote_read_is_not_repeated() {
        client.phoneKeyLink = "disconnected"
        var page = open()
        if (!page.appActive)
            skip("the application is not active under this test runner")
        verify(page.throughRemote)
        page.refreshStatus()
        compare(client.reads.length, 1)
        client.commandFinished(client.reads[0], false, "", "Home Assistant cannot be reached", 1, "home_assistant")
        wait(20)
        compare(client.reads.length, 1, "read again at once")
        verify(page.statusError.length > 0)
    }

    // With Home Assistant set up, the link lost mid-read: its reading
    // follows the one that failed.
    function test_a_link_lost_mid_read_reads_the_way_out_of_range() {
        var page = open()
        if (!page.appActive)
            skip("the application is not active under this test runner")
        page.refreshStatus()
        compare(client.reads.length, 1)
        client.phoneKeyLink = "disconnected"
        verify(page.throughRemote)
        wait(20)
        client.commandFinished(client.reads[0], false, "", "vehicle not connected", 1, "")
        tryVerify(function() { return client.reads.length === 2 }, 1000, "no reading the way out of range")
    }
}
