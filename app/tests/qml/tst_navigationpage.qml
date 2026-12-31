import QtQuick 2.0
import QtTest 1.0
import "../../qml/pages"

// NavigationPage in a real QML engine: a share arriving while a send is
// under way.
TestCase {
    id: test
    name: "NavigationPage"
    width: 540
    height: 960
    when: windowShown

    QtObject {
        id: client
        property string vin: "VIN"
        property bool configReady: true
        property string configError: ""
        property bool actionRunning: false
        property string remoteMode: "off"
        property bool remoteUsable: false
        property var sent: []
        property var previews: []
        property int ids: 0
        signal destinationPreviewed(string requestId, bool ok, string kind, string value1, string value2, string errorMessage)
        signal shareFinished(string requestId, bool ok, string output, string errorMessage)
        function newRequestId(prefix, vin) { ids++; return prefix + "#" + ids + ":" + vin }
        function previewDestination(id, text) { previews = previews.concat([id]) }
        function shareDestination(id, text) { sent = sent.concat([{ id: id, text: text }]) }
    }

    Component {
        id: pageComponent
        NavigationPage {}
    }

    function init() {
        client.sent = []
        client.previews = []
    }

    // Opened from a map link before the configuration came: the VIN
    // arriving (empty to the car's) keeps the preview, which is of the
    // text, not of a car.
    function test_the_first_configuration_keeps_the_preview() {
        client.vin = ""
        var page = createTemporaryObject(pageComponent, test,
                                         { teslaClient: client, initialText: "Duomo", width: 540, height: 960 })
        compare(client.previews.length, 1)
        client.vin = "VIN"
        client.destinationPreviewed(client.previews[0], true, "address", "Duomo", "", "")
        verify(page.previewText.indexOf("Duomo") >= 0, page.previewText)
        verify(!page.previewing)
    }

    // A share arriving during a send keeps that send: its answer still
    // comes, and names its destination, the field showing another.
    function test_a_share_during_a_send_keeps_it() {
        var page = createTemporaryObject(pageComponent, test,
                                         { teslaClient: client, initialText: "Old place", width: 540, height: 960 })
        page.send()
        verify(page.sending)
        page.setSharedText("New place")
        verify(page.sending, "the send under way was dropped")
        client.shareFinished(client.sent[0].id, false, "", "car asleep")
        verify(!page.sending)
        compare(page.resultText, "Send failed: \"Old place\": car asleep")
        // The new one's preview was asked for.
        verify(client.previews.length >= 2)
    }
}
