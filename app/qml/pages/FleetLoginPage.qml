import QtQuick 2.6
import Sailfish.Silica 1.0
import Sailfish.WebView 1.0
import Sailfish.WebEngine 1.0

// Tesla's login page for the Fleet API, inside ElectricEel: once Tesla
// sends the browser to the redirect address, the page stops there and hands
// the address (with its code) back, so nothing need be served at it. The
// code is useless without the login's PKCE verifier, which never leaves the
// core.
WebViewPage {
    id: page
    property var teslaClient
    property string loginUrl
    property string redirectUri
    property bool done: false

    // The redirect address, with the login's answer in its query.
    signal redirected(string url)

    function caught(url) {
        // Rust decides (fleet::is_redirect), as it does again with the code.
        if (page.done || !page.teslaClient.isFleetRedirect(String(url), page.redirectUri))
            return
        page.done = true
        webView.stop()
        page.forgetSession()
        page.redirected(String(url))
        page.leave()
    }

    // Tesla's web session (cookies and site data, as the browser's own
    // "Clear cookies and site data"): with the code, the app needs it no
    // more, and a forgotten login must not come back by itself at the next
    // one. Also when the page goes without a login.
    function forgetSession() {
        WebEngine.notifyObservers("clear-private-data", "cookies-and-site-data")
    }
    Component.onDestruction: page.forgetSession()

    // Back to Settings once the page is in: a pop during its own push (a
    // saved Tesla session redirects at once) would be ignored.
    function leave() {
        if (page.done && !pageStack.busy && page.status === PageStatus.Active)
            pageStack.pop()
    }
    onStatusChanged: page.leave()

    Connections {
        target: pageStack
        onBusyChanged: page.leave()
    }

    WebView {
        id: webView
        anchors.fill: parent
        url: page.loginUrl
        onUrlChanged: page.caught(url)
    }
}
