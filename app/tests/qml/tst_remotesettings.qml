import QtQuick 2.0
import QtTest 1.0
import "../../qml/pages"
import Sailfish.Silica 1.0
import "../../qml/components"

// RemoteSettings: Tesla's login page, opened once the page stack is free.
TestCase {
    id: test
    name: "RemoteSettings"
    width: 540
    height: 960
    when: windowShown

    // Silica's page stack, as the section finds it: busy during a
    // transition; a push may come back empty.
    QtObject {
        id: pageStack
        property bool busy: false
        property var pushed: []
        property bool refuse: false
        function push(url, properties) {
            if (refuse)
                return null
            pushed = pushed.concat([properties])
            return fakeLogin.createObject(test)
        }
        function find(matches) { return null }
    }

    Component {
        id: fakeLogin
        QtObject {
            property int status: 0
            property bool done: false
            signal redirected(string url)
        }
    }

    QtObject {
        id: client
        property string vin: "VIN"
        property string remoteMode: "off"
        property string homeAssistantUrl: ""
        property int homeAssistantControls: 0
        property int homeAssistantReadings: 0
        property string fleetClientId: ""
        property string fleetRegion: "europe"
        property string fleetRedirectUri: ""
        property int cancels: 0
        property int requests: 0
        signal fleetLoginStarted(string requestId, bool ok, string url, string errorMessage)
        signal fleetConnected(string requestId, bool ok, string errorMessage, string warning)
        signal remoteChanged()
        signal forgotten(string service, bool ok, string errorMessage)
        signal homeAssistantConnected(string requestId, bool ok, int controls, int readings,
                                      string errorMessage, string warning)
        property var remotes: []
        function setRemote(mode) { remotes = remotes.concat([mode]) }
        function newRequestId(prefix, vin) { requests += 1; return prefix + ":" + requests }
        function startFleetLogin() {}
        function connectHomeAssistant() {}
        function cancelFleetLogin() { cancels += 1 }
    }

    Component {
        id: sectionComponent
        RemoteSettings { teslaClient: client; configReady: true; remorsePopup: popup }
    }

    RemorsePopup { id: popup; deferred: true }

    function init() {
        pageStack.busy = false
        pageStack.pushed = []
        pageStack.refuse = false
        client.cancels = 0
        client.remotes = []
    }

    // Asked while another page is on its way in: pushed once the stack is
    // free, not lost (the login button would stay disabled).
    function test_the_login_page_waits_for_the_page_stack() {
        var section = createTemporaryObject(sectionComponent, test)
        section.fleetRequest = "settings:fleet-login:1"
        pageStack.busy = true
        client.fleetLoginStarted("settings:fleet-login:1", true, "https://auth.tesla.com/x", "")
        compare(pageStack.pushed.length, 0)
        pageStack.busy = false
        compare(pageStack.pushed.length, 1)
        compare(pageStack.pushed[0].loginUrl, "https://auth.tesla.com/x")
        compare(section.fleetRequest, "settings:fleet-login:1")
    }

    // The redirect address edited after "Log in": the page stops at the
    // one the login was started with, which Tesla redirects to.
    function test_the_login_page_stops_at_the_redirect_it_was_started_with() {
        var section = createTemporaryObject(sectionComponent, test)
        var redirect = findChild(section, "fleetRedirectField")
        verify(redirect, "the redirect field")
        redirect.text = "https://example.com/callback"
        section.startFleetLogin()
        redirect.text = "https://example.com/edited"
        client.fleetLoginStarted(section.fleetRequest, true, "https://auth.tesla.com/x", "")
        compare(pageStack.pushed[0].redirectUri, "https://example.com/callback")
    }

    // Home Assistant in use, Tesla chosen but not logged in: nothing saved,
    // so Home Assistant is said in effect, not "kept" as if off.
    function test_a_choice_not_in_effect_says_what_is() {
        client.remoteMode = "home_assistant"
        client.homeAssistantUrl = "https://ha.example"
        var section = createTemporaryObject(sectionComponent, test)
        findChild(section, "remoteBox").currentIndex = 2
        compare(section.shownRemote, "fleet_api")
        var note = findChild(section, "remoteNotInEffect")
        verify(section.choiceNotInEffect)
        var note = findChild(section, "remoteNotInEffect")
        verify(note.text.indexOf("Home Assistant") >= 0, note.text)
        verify(!section.homeAssistantKept, "Home Assistant said kept while in use")
        client.remoteMode = "off"
        client.homeAssistantUrl = ""
    }

    // "Bluetooth only" picked while Home Assistant connects: the connect
    // made Home Assistant the way, the later choice puts it back.
    function test_a_choice_made_while_connecting_wins() {
        var section = createTemporaryObject(sectionComponent, test)
        var box = findChild(section, "remoteBox")
        box.currentIndex = 1
        section.homeAssistantRequest = "settings:home-assistant:1"
        box.currentIndex = 0
        client.homeAssistantConnected("settings:home-assistant:1", true, 2, 1, "", "")
        compare(client.remotes, ["off"])
        // Still Home Assistant in the box: nothing to put back.
        box.currentIndex = 1
        section.homeAssistantRequest = "settings:home-assistant:2"
        client.homeAssistantConnected("settings:home-assistant:2", true, 2, 1, "", "")
        compare(client.remotes, ["off"])
    }

    // Home Assistant in effect, connected again while Tesla (not logged
    // in) is picked: the connect keeps Home Assistant, as the page said,
    // not "Bluetooth only".
    function test_a_choice_not_ready_keeps_the_way_in_effect() {
        client.remoteMode = "home_assistant"
        var section = createTemporaryObject(sectionComponent, test)
        var box = findChild(section, "remoteBox")
        section.connectHomeAssistant()
        box.currentIndex = 2
        client.homeAssistantConnected(section.homeAssistantRequest, true, 2, 1, "", "")
        compare(client.remotes, [])
        client.remoteMode = "off"
    }

    // Tesla picked (not logged in yet) while Home Assistant is the way;
    // Home Assistant forgotten, then the login: the choice waited for its
    // setup through the configuration the forget brought, and holds.
    function test_a_choice_waiting_for_its_login_survives_a_forget() {
        client.remoteMode = "home_assistant"
        client.homeAssistantUrl = "http://ha"
        var section = createTemporaryObject(sectionComponent, test)
        var box = findChild(section, "remoteBox")
        box.currentIndex = 2
        compare(client.remotes, [])
        client.homeAssistantUrl = ""
        client.remoteMode = "off"
        client.remoteChanged()
        compare(section.shownRemote, "fleet_api", "the choice dropped by the forget's configuration")
        section.fleetRequest = "settings:fleet-login:1"
        client.fleetClientId = "id"
        client.fleetConnected("settings:fleet-login:1", true, "", "")
        compare(client.remotes, [])
        client.fleetClientId = ""
    }

    // A forget that failed shows the way in effect: not the service, as a
    // choice "not in effect yet" while it is set up.
    function test_a_failed_forget_shows_the_way_in_effect() {
        client.remoteMode = "off"
        client.homeAssistantUrl = "http://ha"
        var section = createTemporaryObject(sectionComponent, test)
        client.forgotten("home_assistant", false, "the vault refused")
        compare(section.shownRemote, "off")
        verify(!section.choiceNotInEffect)
        client.homeAssistantUrl = ""
    }

    // A forget counting down holds the other: the popup takes one action
    // at a time, and would drop the first unsaid.
    function test_a_forget_counting_down_holds_the_other() {
        var section = createTemporaryObject(sectionComponent, test)
        section.forgetHomeAssistant()
        verify(section.forgetting)
        popup.cancel()
        verify(!section.forgetting)
        section.forgetFleet()
        verify(section.forgetting)
        popup.cancel()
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

    // A region being chosen for a login stays chosen through a change to
    // the remote settings that is not the region's (a Home Assistant
    // connect, a forget).
    function test_a_region_being_chosen_survives_another_change() {
        client.fleetRegion = "europe"
        var section = createTemporaryObject(sectionComponent, test)
        var box = findRegionBox(section)
        verify(box !== null)
        compare(box.currentIndex, 0)
        box.currentIndex = 1
        client.homeAssistantUrl = "https://ha.example.com"
        client.remoteChanged()
        compare(box.currentIndex, 1, "the region chosen was reset")
        client.homeAssistantUrl = ""
    }

    function findRegionBox(item) {
        for (var i = 0; i < item.children.length; i++) {
            var child = item.children[i]
            if (child.label === "Region")
                return child
            var found = findRegionBox(child)
            if (found)
                return found
        }
        return null
    }

    // While a Forget counts down, nothing connects or logs in: done
    // meanwhile, the page said "Connected" and the forget then took it.
    function test_nothing_connects_while_a_forget_counts_down() {
        client.homeAssistantUrl = "https://ha.example.com"
        client.fleetClientId = "client"
        var section = createTemporaryObject(sectionComponent, test)
        var connect = button(section, "Connect again")
        var check = button(section, "Check the login")
        verify(connect !== null && check !== null)
        verify(check.enabled)
        section.forgetHomeAssistant()
        verify(section.forgetting)
        verify(!connect.enabled, "Connect offered during the countdown")
        verify(!check.enabled, "Check offered during the countdown")
        popup.cancel()
        verify(check.enabled)
        client.homeAssistantUrl = ""
        client.fleetClientId = ""
    }

    // "Check the login" ending after the selector moved changes nothing: a
    // check saved no route (a login does), and the choice was the user's.
    function test_a_check_leaves_the_route_alone() {
        client.remoteMode = "fleet_api"
        client.fleetClientId = "client-id"
        var section = createTemporaryObject(sectionComponent, test)
        section.fleetRequest = "settings:fleet-check:1"
        findChild(section, "remoteBox").currentIndex = 1
        client.fleetConnected("settings:fleet-check:1", true, "", "")
        compare(client.remotes, [])
        client.remoteMode = "off"
        client.fleetClientId = ""
    }

    // A login whose car was not checked (Tesla busy) is not said checked.
    function test_a_login_not_checked_is_not_said_checked() {
        var section = createTemporaryObject(sectionComponent, test)
        section.fleetRequest = "settings:fleet-login:1"
        client.fleetConnected("settings:fleet-login:1", true, "",
                              "the car was not checked (Tesla is busy): check the login later")
        verify(section.fleetStatus.indexOf("not checked") >= 0, section.fleetStatus)
        verify(section.fleetStatus.indexOf("the car is on this Tesla account") < 0)
        verify(!section.fleetOk)
        client.fleetConnected("settings:fleet-login:1", true, "", "")
    }

    // Another car: what a connect or a check said was of the car before,
    // and is not said of this one.
    function test_another_car_drops_what_was_said_of_the_one_before() {
        var section = createTemporaryObject(sectionComponent, test)
        section.homeAssistantStatus = "Connected to https://ha.example: 12 of the car's controls."
        section.fleetStatus = "The car was not found"
        section.fleetOk = false
        client.vin = "VIN B"
        compare(section.homeAssistantStatus, "")
        compare(section.fleetStatus, "")
        verify(section.fleetOk)
        client.vin = "VIN"
    }

    // Not pushed after all: nothing under way, the button free again.
    function test_a_login_page_not_pushed_frees_the_button() {
        var section = createTemporaryObject(sectionComponent, test)
        section.fleetRequest = "settings:fleet-login:1"
        pageStack.refuse = true
        client.fleetLoginStarted("settings:fleet-login:1", true, "https://auth.tesla.com/x", "")
        compare(section.fleetRequest, "")
        compare(client.cancels, 1)
    }
}
