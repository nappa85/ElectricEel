import QtQuick 2.6
import Sailfish.Silica 1.0
import Sailfish.Pickers 1.0
import "../js/CommandResult.js" as Result

// Builds an input form from a CommandCatalog command's `args` array and,
// on accept, fills `values` with one string per arg (in order) ready to
// pass straight to TeslaClient.runCommand(). One dialog handles every
// tesla-control subcommand's argument shape instead of one per command.
Dialog {
    id: dialog

    property var commandDef
    property var values: []
    property bool formValid: false

    // The value of argument `i`, as its field holds it. Fields keep their
    // values themselves: a Repeater hands each delegate a copy of its
    // `commandDef.args` element (modelData), so values written there never
    // reached `commandDef.args`, every required field read as empty and Run
    // never enabled. Nor can they live on `commandDef`'s own objects: set
    // through pageStack.push, Qt 6 copies it on every read.
    function valueAt(i) {
        var loader = argRepeater.itemAt(i)
        return loader && loader.item && loader.item.argValue !== undefined
            ? String(loader.item.argValue) : ""
    }

    // Recompute formValid. Called from each field's value handlers and from
    // Component.onCompleted: a canAccept binding could not see the fields'
    // values through valueAt().
    function revalidate() {
        if (!commandDef) {
            formValid = false
            return
        }
        for (var i = 0; i < commandDef.args.length; i++) {
            var a = commandDef.args[i]
            var value = valueAt(i).trim()
            if (!a.optional && value.length === 0) {
                formValid = false
                return
            }
            if (value.length > 0 && a.pattern && !a.pattern.test(value)) {
                formValid = false
                return
            }
            if (value.length > 0 && (a.type === "int" || a.type === "float")) {
                var numeric = value
                if (a.sendSuffix && numeric.slice(-a.sendSuffix.length) === a.sendSuffix)
                    numeric = numeric.slice(0, -a.sendSuffix.length)
                var pattern = a.type === "int" ? /^[+-]?\d+$/ : /^[+-]?(?:\d+(?:\.\d*)?|\.\d+)(?:[eE][+-]?\d+)?$/
                var number = Number(numeric)
                if (!pattern.test(numeric) || !isFinite(number)
                        || (a.min !== undefined && number < a.min)
                        || (a.max !== undefined && number > a.max)) {
                    formValid = false
                    return
                }
            }
        }
        // Cross-field rule: schedule-remove TYPE=id requires a numeric ID.
        // ID is optional in the catalog (omitted for home/work/other), so
        // the loop above passes TYPE=id with ID=""; the backend would then
        // reject ["id"] with "missing schedule ID" after a BLE round-trip.
        for (var j = 0; j < commandDef.args.length; j++) {
            if (commandDef.args[j].name === "TYPE" && valueAt(j) === "id") {
                for (var k = 0; k < commandDef.args.length; k++) {
                    if (commandDef.args[k].name === "ID" && valueAt(k).trim().length === 0) {
                        formValid = false
                        return
                    }
                }
            }
        }
        formValid = true
    }

    // What the user reads for an argument and for one of its values: the
    // catalog's translated label, else the protocol's own name.
    function fieldLabel(spec) {
        if (!spec)
            return ""
        return (spec.label || spec.name) + (spec.optional ? qsTr(" (optional)") : "")
    }
    function choiceLabel(spec, value) {
        if (value === "")
            return qsTr("(not set)")
        var index = spec && spec.values ? spec.values.indexOf(value) : -1
        return index >= 0 && spec.labels ? spec.labels[index] : value
    }

    // Decimals for a slider step so the label round-trips the sent value:
    // step 0.5 -> 1 decimal, step 1e-6 -> 6 decimals. The old
    // `step < 1 ? 1 : 0` showed 48.9 for a 48.8584 send.
    function sliderDecimals(step) {
        if (!step || !isFinite(step))
            return 0
        var parts = String(step).toLowerCase().split("e")
        var fraction = (parts[0].split(".")[1] || "").length
        return Math.max(0, fraction - (parts.length > 1 ? Number(parts[1]) : 0))
    }

    canAccept: dialog.formValid

    Component.onCompleted: dialog.revalidate()

    SilicaFlickable {
        anchors.fill: parent
        contentHeight: column.height + Theme.paddingLarge

        Column {
            id: column
            width: parent.width
            spacing: Theme.paddingMedium

            // In the column, so the fields start below it whatever its
            // height: with a title and an accept text it is taller than the
            // fixed offset the fields used to start at, and covered the first.
            DialogHeader {
                title: commandDef ? commandDef.label : ""
                acceptText: qsTr("Run")
            }

            Repeater {
                id: argRepeater
                objectName: "argRepeater"
                model: commandDef ? commandDef.args : []

                delegate: Loader {
                    width: column.width
                    property var argSpec: modelData
                    sourceComponent: {
                        if (modelData.type === "hidden") return hiddenField
                        if (modelData.type === "time") return timeField
                        if (modelData.type === "file") return fileField
                        if (modelData.type === "enum") return enumField
                        if (modelData.type === "pin") return pinField
                        // Catalog opt-out for ranges a slider cannot resolve
                        // (coordinates: one pixel would be kilometres).
                        if (modelData.input === "text") return textField
                        // Sliders always have *some* value under the thumb,
                        // so an optional numeric field can't use one - it
                        // would always send a value, never really skip it
                        // (see textField's onAccepted skip-when-empty logic,
                        // which a slider can never trigger). Fall back to
                        // free text, which starts empty unless a def is set.
                        if ((modelData.type === "int" || modelData.type === "float")
                                && modelData.min !== undefined && modelData.max !== undefined
                                && !modelData.optional)
                            return sliderField
                        return textField
                    }
                    onLoaded: {
                        // Loader completes the item before assigning argSpec.
                        // Initialize the value here too: an unchanged enum
                        // index or zero-valued slider emits no value change.
                        var value = ""
                        if (argSpec.type === "enum" && !argSpec.optional && argSpec.values.length)
                            value = argSpec.values[0]
                        else if (argSpec.def !== undefined)
                            value = String(argSpec.def)
                        else if (!argSpec.optional && argSpec.min !== undefined)
                            value = String(argSpec.min)
                        if (!argSpec.optional && (argSpec.type === "int" || argSpec.type === "float"))
                            value += argSpec.sendSuffix || ""
                        item.argSpec = argSpec
                        item.argValue = value
                        dialog.revalidate()
                    }
                }
            }
        }
    }

    Component {
        id: enumField
        ComboBox {
            property var argSpec
            property string argValue: ""
            // Optional enums get a real "not set" choice at index 0, whose
            // value is "" so the backend retains its default while later
            // arguments keep their positions. Without this, an optional enum always
            // has *some* selected value (menus have no "nothing selected"
            // state) and so was never actually skippable.
            property var choices: argSpec ? (argSpec.optional ? [""].concat(argSpec.values) : argSpec.values) : []
            label: dialog.fieldLabel(argSpec)
            menu: ContextMenu {
                Repeater {
                    model: choices
                    MenuItem { text: dialog.choiceLabel(argSpec, modelData) }
                }
            }
            onCurrentIndexChanged: {
                if (argSpec && choices.length) argValue = choices[currentIndex]
                dialog.revalidate()
            }
            Component.onCompleted: {
                if (argSpec && choices.length) argValue = choices[0]
                dialog.revalidate()
            }
        }
    }

    Component {
        id: pinField
        TextField {
            property var argSpec
            property string argValue: ""
            label: dialog.fieldLabel(argSpec)
            placeholderText: argSpec && argSpec.placeholder ? argSpec.placeholder : ""
            echoMode: TextInput.Password
            inputMethodHints: Qt.ImhDigitsOnly
            onTextChanged: {
                if (argSpec) argValue = text
                dialog.revalidate()
            }
        }
    }

    Component {
        id: sliderField
        Column {
            property var argSpec
            property string argValue: ""
            width: parent.width
            spacing: Theme.paddingSmall

            // Field title on its own row instead of the Slider's built-in
            // label: Silica lays the built-in label and valueText out on the
            // same line at the top of the Slider, where a long title runs
            // straight into the value. A separate Label above the Slider
            // keeps the two apart no matter how wide the title is.
            Label {
                width: parent.width
                wrapMode: Text.Wrap
                font.pixelSize: Theme.fontSizeExtraSmall
                color: Theme.secondaryColor
                text: argSpec ? (dialog.fieldLabel(argSpec) + (argSpec.unit ? (" (" + argSpec.unit + ")") : "")) : ""
            }

            Slider {
                width: parent.width
                minimumValue: argSpec ? argSpec.min : 0
                maximumValue: argSpec ? argSpec.max : 100
                stepSize: argSpec && argSpec.step ? argSpec.step : 1
                value: argSpec && argSpec.def !== undefined ? argSpec.def : minimumValue
                // Decimals derive from the step so the label round-trips the
                // sent value (see sliderDecimals above).
                valueText: value.toFixed(dialog.sliderDecimals(argSpec ? argSpec.step : 0))
                // sendSuffix is for values tesla-control wants glued directly to
                // the number with no space (e.g. "21C", "600s") - distinct from
                // `unit`, which is display-only text shown in the label (e.g.
                // "°C") and would be invalid if sent as-is.
                onValueChanged: {
                    if (argSpec) argValue = value.toFixed(dialog.sliderDecimals(argSpec.step || 0)) + (argSpec.sendSuffix || "")
                    dialog.revalidate()
                }
                Component.onCompleted: {
                    if (argSpec) argValue = value.toFixed(dialog.sliderDecimals(argSpec.step || 0)) + (argSpec.sendSuffix || "")
                    dialog.revalidate()
                }
            }
        }
    }

    Component {
        id: textField
        TextField {
            property var argSpec
            property string argValue: ""
            label: dialog.fieldLabel(argSpec)
            placeholderText: argSpec && argSpec.placeholder ? argSpec.placeholder : ""
            text: argSpec && argSpec.def !== undefined ? String(argSpec.def) : ""
            onTextChanged: {
                if (argSpec) argValue = text
                dialog.revalidate()
            }
            Component.onCompleted: {
                if (argSpec) argValue = text
                dialog.revalidate()
            }
        }
    }

    // A value the user does not choose, such as this phone's own key
    // (CategoryPage fills it in as the argument's `def`).
    Component {
        id: hiddenField
        Item {
            property var argSpec
            property string argValue: ""
            height: 0
            visible: false
        }
    }

    // A time of day. Sent as "HH:MM", or as minutes after midnight when the
    // argument says `send: "minutes"`.
    Component {
        id: timeField
        ValueButton {
            id: timeButton
            property var argSpec
            property string argValue: ""
            readonly property bool asMinutes: !!argSpec && argSpec.send === "minutes"
            readonly property int minutes: {
                if (argValue.length === 0)
                    return 0
                if (asMinutes)
                    return Number(argValue) || 0
                var parts = argValue.split(":")
                return Number(parts[0]) * 60 + Number(parts[1])
            }
            width: parent ? parent.width : 0
            label: dialog.fieldLabel(argSpec)
            value: Result.clock(minutes)
            onArgValueChanged: dialog.revalidate()
            onClicked: {
                var picker = pageStack.push("Sailfish.Silica.TimePickerDialog", {
                    hour: Math.floor(minutes / 60),
                    minute: minutes % 60,
                    hourMode: DateTime.TwentyFourHours
                })
                picker.accepted.connect(function() {
                    var chosen = picker.hour * 60 + picker.minute
                    timeButton.argValue = timeButton.asMinutes ? String(chosen) : Result.clock(chosen)
                })
            }
        }
    }

    // A file's path, typed or chosen with the system's file picker.
    Component {
        id: fileField
        Column {
            id: fileColumn
            property var argSpec
            property string argValue: ""
            width: parent ? parent.width : 0

            TextField {
                id: pathField
                width: parent.width
                label: dialog.fieldLabel(fileColumn.argSpec)
                placeholderText: fileColumn.argSpec && fileColumn.argSpec.placeholder ? fileColumn.argSpec.placeholder : ""
                text: fileColumn.argValue
                onTextChanged: {
                    fileColumn.argValue = text
                    dialog.revalidate()
                }
            }
            Button {
                anchors.horizontalCenter: parent.horizontalCenter
                text: qsTr("Choose file")
                onClicked: pageStack.push(filePicker, { field: pathField })
            }
        }
    }

    Component {
        id: filePicker
        FilePickerPage {
            property Item field
            nameFilters: ["*.pem", "*.pub", "*.txt"]
            onSelectedContentPropertiesChanged: {
                if (field && selectedContentProperties && selectedContentProperties.filePath)
                    field.text = selectedContentProperties.filePath
            }
        }
    }

    onAccepted: {
        var out = []
        for (var i = 0; i < commandDef.args.length; i++)
            out.push(valueAt(i).trim())
        while (out.length > 0 && commandDef.args[out.length - 1].optional
               && out[out.length - 1] === "")
            out.pop()
        values = out
    }
}
