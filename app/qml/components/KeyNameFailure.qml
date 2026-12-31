import QtQuick 2.6

// A key's name not saved (`settingNotSaved` for "set_key_name"; the car
// has the key), said on the page through `failed`; once a later save of a
// name worked (`settingSaved`, any key's: Rust says not which), `cleared`,
// which only KeysPage, where names are saved, takes. KeysPage's and
// AppKeyPage's.
QtObject {
    id: watch
    property var client
    // The failure is said now.
    property bool shown: false
    signal failed(string message)
    signal cleared()

    property Connections settings: Connections {
        target: watch.client
        ignoreUnknownSignals: true
        onSettingNotSaved: {
            if (setting !== "set_key_name")
                return
            watch.shown = true
            watch.failed(qsTranslate("KeysPage", "The name was not saved: %1").arg(errorMessage))
        }
        onSettingSaved: {
            if (setting !== "set_key_name" || !watch.shown)
                return
            watch.shown = false
            watch.cleared()
        }
    }
}
