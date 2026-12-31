import QtQuick 2.6
import Sailfish.Silica 1.0
import Sailfish.Pickers 1.0
import "../js/CommandResult.js" as Result
import "../components"

// Builds an input form from a CommandCatalog command's `args` array and,
// on accept, fills `values` with one string per arg (in order) ready to
// pass straight to TeslaClient.runCommand(). One dialog handles every
// tesla-control subcommand's argument shape instead of one per command.
Dialog {
    id: dialog

    property var commandDef
    // The client, for whether another command runs (`actionRunning`).
    property var teslaClient: null
    // Run once no command runs: Rust would refuse it, the dialog closed,
    // what was typed lost.
    readonly property bool waiting: !!dialog.teslaClient && dialog.teslaClient.actionRunning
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

    // Recompute formValid. Called from each field's value handlers and once
    // a field is loaded (`onLoaded`): a canAccept binding could not see the
    // fields' values through valueAt().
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
        formValid = true
    }

    // What the user reads for an argument and for one of its values: the
    // catalog's translated label, else the protocol's own name.
    function fieldLabel(spec) {
        if (!spec)
            return ""
        return (spec.label || spec.name) + (spec.optional ? qsTr(" (optional)") : "")
    }
    // (An enum's values are all real choices: every enum the catalog has
    // is required.)
    function choiceLabel(spec, value) {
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

    canAccept: dialog.formValid && !dialog.waiting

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
                        // A number in a range: a slider. (Only text is ever
                        // optional: KeysPage's key name.)
                        if ((modelData.type === "int" || modelData.type === "float")
                                && modelData.min !== undefined && modelData.max !== undefined)
                            return sliderField
                        return textField
                    }
                    onLoaded: {
                        // Loader completes the item before assigning argSpec.
                        // Initialize the value here too: an unchanged enum
                        // index or zero-valued slider emits no value change.
                        var value = ""
                        if (argSpec.type === "enum" && argSpec.values.length)
                            value = argSpec.values[0]
                        else if (argSpec.def !== undefined)
                            value = String(argSpec.def)
                        else if (argSpec.min !== undefined)
                            value = String(argSpec.min)
                        if (argSpec.type === "int" || argSpec.type === "float")
                            value += argSpec.sendSuffix || ""
                        item.argSpec = argSpec
                        item.argValue = value
                        dialog.revalidate()
                    }
                }
            }

            NoteLabel {
                visible: dialog.waiting
                text: qsTr("Another command is running: Run is possible once it ends.")
            }
        }
    }

    Component {
        id: enumField
        ComboBox {
            property var argSpec
            property string argValue: ""
            // Every enum the catalog has is required: one of its values.
            property var choices: argSpec ? argSpec.values : []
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

    // A time of day, sent as minutes after midnight.
    Component {
        id: timeField
        ValueButton {
            id: timeButton
            property var argSpec
            property string argValue: ""
            readonly property int minutes: Number(argValue) || 0
            width: parent ? parent.width : 0
            label: dialog.fieldLabel(argSpec)
            value: Result.clock(minutes)
            onArgValueChanged: dialog.revalidate()
            TimePicker { id: timePicker }
            onClicked: timePicker.pick(minutes, function(chosen) {
                timeButton.argValue = String(chosen)
            })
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
