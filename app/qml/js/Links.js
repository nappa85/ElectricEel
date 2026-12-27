.pragma library

// Where a link the system hands the app (src/linkreceiver.h) goes:
// "appKey" for tesla.com/_ak/<domain> (an app asking for a key), "browser"
// for other tesla.com pages (ElectricEel is listed for the whole host),
// "navigation" for the rest: map links and geo: URIs, sent to the car.
// ES5 only: Qt 5.6's engine.

var APP_KEY = /^https?:\/\/(www\.)?tesla\.com\/_ak\/([^\/?#\s]+)/i
var TESLA = /^https?:\/\/(www\.)?tesla\.com([\/?#]|$)/i

// The domain an app-key link names, lower case; "" when it names none.
function appKeyDomain(url) {
    var match = APP_KEY.exec(String(url).trim())
    return match ? match[2].toLowerCase() : ""
}

function route(url) {
    var text = String(url).trim()
    if (appKeyDomain(text).length > 0)
        return "appKey"
    if (TESLA.test(text))
        return "browser"
    return "navigation"
}
