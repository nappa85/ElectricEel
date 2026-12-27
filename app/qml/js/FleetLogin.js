.pragma library

// Whether the login's web view has reached the redirect address: the same
// scheme, host, port and path, whatever the query (Tesla's answer). A
// trailing slash a browser adds to a bare host does not matter. The core
// checks the answer again (fleet.rs), with the login's state.
function base(url) {
    var text = String(url).split("#")[0].split("?")[0].toLowerCase()
    var m = /^(https?):\/\/([^\/:]+)(?::(\d+))?(\/.*)?$/.exec(text)
    if (!m)
        return ""
    var port = m[3] || (m[1] === "https" ? "443" : "80")
    var path = (m[4] || "/").replace(/\/+$/, "")
    return m[1] + "://" + m[2] + ":" + port + path
}

function isRedirect(url, redirectUri) {
    var at = base(url)
    return at.length > 0 && at === base(redirectUri)
}
