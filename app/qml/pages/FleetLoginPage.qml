import QtQuick 2.6
import Sailfish.Silica 1.0
import Sailfish.WebView 1.0
import "../js/FleetLogin.js" as FleetLogin

// Tesla's login page for the Fleet API, inside ElectricEel: once Tesla
// sends the browser to the redirect address, the page stops there and hands
// the address (with its code) back, so nothing need be served at it. The
// code is useless without the login's PKCE verifier, which never leaves the
// core.
WebViewPage {
    id: page
    property string loginUrl
    property string redirectUri
    property bool done: false

    // The redirect address, with the login's answer in its query.
    signal redirected(string url)

    function caught(url) {
        if (page.done || !FleetLogin.isRedirect(String(url), page.redirectUri))
            return
        page.done = true
        webView.stop()
        page.redirected(String(url))
        pageStack.pop()
    }

    WebView {
        id: webView
        anchors.fill: parent
        url: page.loginUrl
        onUrlChanged: page.caught(url)
    }
}
