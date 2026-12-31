import QtQuick 2.6
import Sailfish.Silica 1.0
import "../js/Loading.js" as Loading

// Settings → "Away from the car": how commands reach the car out of
// Bluetooth range (Bluetooth only, Home Assistant, Tesla's servers), and
// connecting, logging in and forgetting each.
Column {
    id: section
    property var teslaClient
    property bool configReady: false
    // The page's, for the forgets.
    property var remorsePopup

    width: parent ? parent.width : 0

    // Set while the box is put back to what is saved, so it is not saved.
    property bool loadingConfig: false
    property string homeAssistantRequest: ""
    property string homeAssistantStatus: ""
    property bool homeAssistantOk: true
    // The Fleet API login or check under way, and what it said.
    property string fleetRequest: ""
    property string fleetStatus: ""
    property bool fleetOk: true
    // remoteBox's entries, as remote_mode names them.
    readonly property var remoteModes: ["off", "home_assistant", "fleet_api"]
    // The mode the box shows (saved or not yet).
    readonly property string shownRemote: section.remoteModes[remoteBox.currentIndex] || "off"
    readonly property var fleetRegions: ["europe", "north_america"]
    // The box shows a way not saved (not connected or logged in yet).
    readonly property bool choiceNotInEffect: section.configReady
                                              && section.shownRemote !== section.teslaClient.remoteMode
    // Home Assistant set up, but not the way in effect.
    readonly property bool homeAssistantKept: section.teslaClient.remoteMode !== "home_assistant"
                                              && section.teslaClient.homeAssistantUrl.length > 0

    // The box shows the way in effect, but for a choice still waiting for
    // its setup (Tesla picked, not logged in yet): a configuration coming
    // meanwhile (a forget's) does not drop it, and the login keeps it.
    // The saved region last shown (`loadRemote`).
    property string shownRegion: ""
    function loadRemote() {
        var waiting = section.configReady && !section.ready(section.shownRemote)
        Loading.during(section, function() {
            if (!waiting)
                remoteBox.currentIndex = Math.max(0, section.remoteModes.indexOf(section.teslaClient.remoteMode))
            if (homeAssistantUrlField.text.length === 0)
                homeAssistantUrlField.text = section.teslaClient.homeAssistantUrl
            if (fleetClientIdField.text.length === 0)
                fleetClientIdField.text = section.teslaClient.fleetClientId
            if (fleetRedirectField.text.length === 0)
                fleetRedirectField.text = section.teslaClient.fleetRedirectUri
            // Only a region saved since it was shown: another change (a
            // connect, a forget) leaves the one being chosen.
            var region = section.teslaClient.fleetRegion
            if (region.length > 0 && region !== section.shownRegion) {
                section.shownRegion = region
                fleetRegionBox.currentIndex = Math.max(0, section.fleetRegions.indexOf(region))
            }
        })
    }

    // Shows `mode` in the box without saving it (`applyRemote` is not
    // run): a forget turns the mode off itself, in Rust, once it worked.
    // With `onlyFrom`, only when `onlyFrom` is what the box shows.
    function showRemote(mode, onlyFrom) {
        if (onlyFrom !== undefined && section.remoteModes[remoteBox.currentIndex] !== onlyFrom)
            return
        Loading.during(section, function() {
            remoteBox.currentIndex = Math.max(0, section.remoteModes.indexOf(mode))
        })
    }

    // Whether `mode` can take effect: Bluetooth only always, the others
    // once connected or logged in (Rust's `Remote::ready` decides; this
    // only says what the page may ask for).
    function ready(mode) {
        return mode === "off"
                || (mode === "home_assistant" && section.teslaClient.homeAssistantUrl.length > 0)
                || (mode === "fleet_api" && section.teslaClient.fleetClientId.length > 0)
    }

    // Bluetooth only takes effect at once; the others too when connected
    // before, else once connected with the fields below.
    function applyRemote() {
        if (section.loadingConfig)
            return
        var mode = section.remoteModes[remoteBox.currentIndex]
        if (mode === section.teslaClient.remoteMode || !section.ready(mode))
            return
        section.homeAssistantStatus = ""
        section.fleetStatus = ""
        section.teslaClient.setRemote(mode)
    }

    // A connect or login (`connected`'s) went through, and Rust made it the
    // way out of range; another way chosen while it ran wins: the later
    // choice. One not set up gives the way in effect when the connect began
    // (`modeBefore`; "Bluetooth only" if none), as before connecting: the
    // page said commands still went that way. (The answer comes before the
    // configuration it saved: the box still shows the choice.)
    property string modeBefore: ""
    function keepChoice(connected) {
        var mode = section.shownRemote
        if (mode === connected)
            return
        var before = section.modeBefore.length > 0 ? section.modeBefore : "off"
        var kept = section.ready(mode) ? mode : before
        if (kept !== connected)
            section.teslaClient.setRemote(kept)
    }

    function startFleetLogin() {
        section.modeBefore = section.teslaClient.remoteMode
        section.fleetOk = true
        section.fleetStatus = ""
        section.fleetRequest = section.teslaClient.newRequestId("settings:fleet-login", section.teslaClient.vin)
        section.loginRedirect = fleetRedirectField.text.trim()
        section.teslaClient.startFleetLogin(section.fleetRequest, fleetClientIdField.text.trim(), fleetSecretField.text.trim(),
                                    section.loginRedirect, section.fleetRegions[fleetRegionBox.currentIndex])
    }

    function checkFleet() {
        section.fleetOk = true
        section.fleetStatus = qsTr("Checking the Tesla login...")
        section.fleetRequest = section.teslaClient.newRequestId("settings:fleet-check", section.teslaClient.vin)
        section.teslaClient.checkFleet(section.fleetRequest)
    }

    // A forget counting down (Settings' remorse popup takes one action at
    // a time: a second would drop the first unsaid).
    readonly property bool forgetting: forget.counting
    RemorseGuard {
        id: forget
        popup: section.remorsePopup
    }

    function forgetFleet() {
        forget.execute(qsTr("Forgetting the Tesla login"), function() {
            section.fleetStatus = ""
            fleetClientIdField.text = ""
            fleetSecretField.text = ""
            section.showRemote("off", "fleet_api")
            section.teslaClient.forgetFleet()
        })
    }

    function forgetHomeAssistant() {
        forget.execute(qsTr("Forgetting Home Assistant"), function() {
            section.homeAssistantStatus = ""
            homeAssistantUrlField.text = ""
            homeAssistantTokenField.text = ""
            section.showRemote("off", "home_assistant")
            section.teslaClient.forgetHomeAssistant()
        })
    }

    function connectHomeAssistant() {
        section.modeBefore = section.teslaClient.remoteMode
        section.homeAssistantOk = true
        section.homeAssistantStatus = qsTr("Looking for the car in Home Assistant...")
        section.homeAssistantRequest = section.teslaClient.newRequestId("settings:home-assistant", section.teslaClient.vin)
        section.teslaClient.connectHomeAssistant(section.homeAssistantRequest, homeAssistantUrlField.text.trim(),
                                         homeAssistantTokenField.text.trim())
    }

    Connections {
        target: section.teslaClient
        ignoreUnknownSignals: true
        onRemoteChanged: section.loadRemote()
        // Another car: what a connect or a check said was of the car before
        // ("Connected to … for it"). The labels say what holds now.
        onVinChanged: {
            section.homeAssistantStatus = ""
            section.homeAssistantOk = true
            section.fleetStatus = ""
            section.fleetOk = true
        }
        // The fields were cleared at once: a token still stored is said,
        // with its settings shown again (they are kept, and so is it).
        // The box shows the way in effect: the service, still set up, is
        // not a choice waiting for its setup.
        onForgotten: {
            if (ok)
                return
            section.loadRemote()
            if (service === "home_assistant") {
                section.homeAssistantOk = false
                section.homeAssistantStatus = errorMessage
            } else {
                section.fleetOk = false
                section.fleetStatus = errorMessage
            }
        }
        onHomeAssistantConnected: {
            if (requestId !== section.homeAssistantRequest)
                return
            section.homeAssistantRequest = ""
            section.homeAssistantOk = ok && warning.length === 0
            section.homeAssistantStatus = !ok ? errorMessage
                : warning.length > 0 ? qsTr("Connected, but %1.").arg(warning)
                : readings > 0
                  ? qsTr("Connected: Home Assistant has %1 of the car's controls and %2 telemetry readings.").arg(controls).arg(readings)
                  : qsTr("Connected: Home Assistant has %1 of the car's controls.").arg(controls)
            if (ok) {
                homeAssistantTokenField.text = ""
                section.keepChoice("home_assistant")
            }
        }
        onFleetLoginStarted: {
            if (requestId !== section.fleetRequest)
                return
            if (!ok) {
                section.fleetRequest = ""
                section.fleetOk = false
                section.fleetStatus = errorMessage
                return
            }
            section.openLoginPage(url)
        }
        onFleetConnected: {
            if (requestId !== section.fleetRequest)
                return
            // A login made Tesla the way (Rust saved it); a check changed
            // nothing, and a choice made meanwhile was saved already.
            var login = requestId.indexOf("settings:fleet-login") === 0
            section.fleetRequest = ""
            section.fleetOk = ok && warning.length === 0
            // Said checked only when it was (a check lost to the network
            // keeps the login, unchecked), stored only when it was.
            section.fleetStatus = !ok ? errorMessage
                : warning.length > 0 ? qsTr("Logged in, but %1.").arg(warning)
                : qsTr("Logged in: the car is on this Tesla account.")
            if (ok && login) {
                fleetSecretField.text = ""
                section.keepChoice("fleet_api")
            }
        }
    }

    // Tesla's login page for `url`, once the page stack is free: pushed
    // during another page's transition, it would be lost, and the login
    // button stay disabled.
    StackGate {
        id: stackGate
        stack: pageStack
    }

    // The redirect address the login under way was started with: the page
    // stops there, whatever the field says since.
    property string loginRedirect: ""

    function openLoginPage(url) {
        stackGate.run(function() { section.pushLoginPage(url) })
    }

    function pushLoginPage(url) {
        var request = section.fleetRequest
        if (request.length === 0)
            return
        var login = pageStack.push(Qt.resolvedUrl("../pages/FleetLoginPage.qml"),
                                   { teslaClient: section.teslaClient, loginUrl: url,
                                     redirectUri: section.loginRedirect })
        // Not pushed after all: nothing under way, the button free again.
        if (!login) {
            section.fleetRequest = ""
            section.teslaClient.cancelFleetLogin()
            return
        }
        login.redirected.connect(function(redirect) {
            section.fleetStatus = qsTr("Checking the Tesla login...")
            section.teslaClient.finishFleetLogin(request, redirect)
        })
        // Back without logging in: nothing under way any more. Only
        // once the page is off the stack: a page opened over it (a
        // link) makes it inactive too, and the login goes on.
        login.statusChanged.connect(function() {
            if (login.status !== PageStatus.Inactive || login.done || section.fleetRequest !== request)
                return
            var onStack = pageStack.find(function(candidate) { return candidate === login })
            if (onStack)
                return
            section.fleetRequest = ""
            // Its client secret goes too.
            section.teslaClient.cancelFleetLogin()
        })
    }

    Component.onCompleted: section.loadRemote()

    SectionHeader { text: qsTr("Away from the car") }

    ComboBox {
        id: remoteBox
        objectName: "remoteBox"
        width: parent.width
        label: qsTr("Commands out of range")
        description: qsTr("Out of Bluetooth range, commands can go through Tesla's servers: with Home Assistant's Tesla Fleet integration, or with your own Tesla developer app. In range, the phone key always uses Bluetooth.")
        enabled: section.configReady
        menu: ContextMenu {
            MenuItem { text: qsTr("Bluetooth only") }
            MenuItem { text: qsTr("Through Home Assistant") }
            MenuItem { text: qsTr("Through Tesla's servers") }
        }
        onCurrentIndexChanged: section.applyRemote()
    }

    // Chosen but not saved (not connected or logged in yet): what is in
    // effect is said, not what the box shows.
    NoteLabel {
        objectName: "remoteNotInEffect"
        visible: section.choiceNotInEffect
        color: Theme.errorColor
        text: section.teslaClient.remoteMode === "home_assistant"
              ? qsTr("Not in effect yet: out of range, commands still go through Home Assistant until this is set up.")
              : section.teslaClient.remoteMode === "fleet_api"
                ? qsTr("Not in effect yet: out of range, commands still go through Tesla's servers until this is set up.")
                : qsTr("Not in effect yet: out of range, no command goes until this is set up.")
    }

    Column {
        width: parent.width
        visible: section.shownRemote === "home_assistant"

        TextField {
            id: homeAssistantUrlField
            width: parent.width
            label: qsTr("Home Assistant address")
            placeholderText: "https://homeassistant.local:8123"
            inputMethodHints: Qt.ImhUrlCharactersOnly | Qt.ImhNoAutoUppercase | Qt.ImhNoPredictiveText
        }

        // Fine on the home network, but the token is in every
        // request: say so before it goes out unencrypted.
        NoteLabel {
            objectName: "plainHttpWarning"
            visible: /^\s*http:\/\//i.test(homeAssistantUrlField.text)
            color: Theme.highlightColor
            text: qsTr("This address is plain http: the token travels unencrypted. Use it only on your home network or through a VPN.")
        }

        PasswordField {
            id: homeAssistantTokenField
            width: parent.width
            label: qsTr("Long-lived access token")
            // Connecting again keeps the saved token when this is empty.
            placeholderText: section.teslaClient.homeAssistantUrl.length > 0
                             ? qsTr("Saved: leave empty to keep it") : qsTr("Access token")
        }

        NoteLabel {
            text: qsTr("Create the token in Home Assistant: your profile, Security, Long-lived access tokens. ElectricEel keeps it in the phone's secure storage.")
        }

        Button {
            anchors.horizontalCenter: parent.horizontalCenter
            text: section.teslaClient.homeAssistantUrl.length > 0 ? qsTr("Connect again") : qsTr("Connect")
            // Not while a Forget counts down: connected meanwhile, the
            // forget would then take it.
            enabled: section.configReady && section.homeAssistantRequest.length === 0
                     && !section.forgetting
                     && homeAssistantUrlField.text.trim().length > 0
                     && (homeAssistantTokenField.text.trim().length > 0
                         || section.teslaClient.homeAssistantUrl.length > 0)
            onClicked: section.connectHomeAssistant()
        }

        NoteLabel {
            visible: text.length > 0
            color: section.homeAssistantOk ? Theme.highlightColor : Theme.errorColor
            text: section.homeAssistantStatus.length > 0 ? section.homeAssistantStatus
                  : section.teslaClient.remoteMode !== "home_assistant" ? ""
                  // Its entities went with a VIN change: another car's.
                  : section.teslaClient.homeAssistantControls + section.teslaClient.homeAssistantReadings === 0
                    ? qsTr("Connected to %1 for another car: connect again to find this one.").arg(section.teslaClient.homeAssistantUrl)
                  : section.teslaClient.homeAssistantReadings > 0
                    ? qsTr("Connected to %1: %2 of the car's controls and %3 telemetry readings.").arg(section.teslaClient.homeAssistantUrl).arg(section.teslaClient.homeAssistantControls).arg(section.teslaClient.homeAssistantReadings)
                    : qsTr("Connected to %1: %2 of the car's controls.").arg(section.teslaClient.homeAssistantUrl).arg(section.teslaClient.homeAssistantControls)
        }
    }

    Column {
        width: parent.width
        visible: section.shownRemote === "fleet_api"

        TextField {
            id: fleetClientIdField
            width: parent.width
            label: qsTr("Client ID")
            placeholderText: qsTr("Your developer app's client ID")
            inputMethodHints: Qt.ImhNoAutoUppercase | Qt.ImhNoPredictiveText
        }

        PasswordField {
            id: fleetSecretField
            width: parent.width
            label: qsTr("Client secret")
            placeholderText: qsTr("Client secret")
        }

        TextField {
            id: fleetRedirectField
            objectName: "fleetRedirectField"
            width: parent.width
            label: qsTr("Redirect address")
            placeholderText: "https://example.com/electriceel/callback"
            inputMethodHints: Qt.ImhUrlCharactersOnly | Qt.ImhNoAutoUppercase | Qt.ImhNoPredictiveText
        }

        ComboBox {
            id: fleetRegionBox
            width: parent.width
            label: qsTr("Region")
            menu: ContextMenu {
                MenuItem { text: qsTr("Europe, Middle East, Africa") }
                MenuItem { text: qsTr("North America, Asia-Pacific") }
            }
        }

        NoteLabel {
            text: qsTr("At developer.tesla.com, add the redirect address to your app's allowed redirect URIs; nothing needs to be served there. The secret is used once, to log in, and not kept. Commands are signed with this phone's key, as over Bluetooth.")
        }

        Button {
            anchors.horizontalCenter: parent.horizontalCenter
            text: section.teslaClient.fleetClientId.length > 0 ? qsTr("Log in again") : qsTr("Log in")
            enabled: section.configReady && section.fleetRequest.length === 0
                     && !section.forgetting
                     && fleetClientIdField.text.trim().length > 0
                     && fleetSecretField.text.trim().length > 0
                     && fleetRedirectField.text.trim().length > 0
            onClicked: section.startFleetLogin()
        }

        Button {
            anchors.horizontalCenter: parent.horizontalCenter
            visible: section.teslaClient.fleetClientId.length > 0
            text: qsTr("Check the login")
            enabled: section.configReady && section.fleetRequest.length === 0
                     && !section.forgetting
            onClicked: section.checkFleet()
        }

        NoteLabel {
            visible: text.length > 0
            color: section.fleetOk ? Theme.highlightColor : Theme.errorColor
            text: section.fleetStatus.length > 0 ? section.fleetStatus
                  : section.teslaClient.remoteMode === "fleet_api"
                    ? qsTr("Logged in with the developer app %1.").arg(section.teslaClient.fleetClientId)
                    : ""
        }
    }

    NoteLabel {
        visible: section.homeAssistantKept
        text: qsTr("Home Assistant at %1 is kept, with its token: choosing it again needs no connecting.").arg(section.teslaClient.homeAssistantUrl)
    }

    Button {
        anchors.horizontalCenter: parent.horizontalCenter
        visible: section.teslaClient.homeAssistantUrl.length > 0
        text: qsTr("Forget Home Assistant")
        enabled: section.configReady && section.homeAssistantRequest.length === 0
                 && !section.forgetting
        onClicked: section.forgetHomeAssistant()
    }

    NoteLabel {
        visible: section.teslaClient.remoteMode !== "fleet_api" && section.teslaClient.fleetClientId.length > 0
        text: qsTr("The Tesla login is kept: choosing it again needs no logging in.")
    }

    Button {
        anchors.horizontalCenter: parent.horizontalCenter
        visible: section.teslaClient.fleetClientId.length > 0
        text: qsTr("Forget the Tesla login")
        enabled: section.configReady && section.fleetRequest.length === 0
                 && !section.forgetting
        onClicked: section.forgetFleet()
    }
}
