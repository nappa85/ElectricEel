import QtQuick 2.0
import QtTest 1.0
import "../../qml/pages"
import "../../qml/js/CommandCatalog.js" as Catalog

// The real ArgumentDialog in a real QML engine, with stand-ins for the
// Sailfish components (stubs/). The Node tests run its functions on plain
// JavaScript objects, where a delegate's writes reach the catalog's
// arguments; in QML a Repeater hands each delegate a copy, which is how Run
// stayed disabled on every screen without any test noticing.
TestCase {
    id: test
    name: "ArgumentDialog"
    width: 540
    height: 960
    when: windowShown

    Component {
        id: dialogComponent
        ArgumentDialog {}
    }

    function command(categoryId, commandId) {
        var commands = Catalog.findCategory(categoryId).commands
        for (var i = 0; i < commands.length; i++)
            if (commands[i].id === commandId)
                return commands[i]
        fail("no command " + commandId)
    }

    // As CategoryPage.openArgs: a copy, handed over as a page property.
    function open(categoryId, commandId) {
        var def = command(categoryId, commandId)
        var dialog = createTemporaryObject(dialogComponent, test, {
            commandDef: JSON.parse(JSON.stringify(def))
        })
        verify(dialog)
        return dialog
    }

    function fields(dialog) {
        var repeater = findChild(dialog, "argRepeater")
        verify(repeater, "the argument repeater")
        var items = []
        for (var i = 0; i < repeater.count; i++)
            items.push(repeater.itemAt(i).item)
        return items
    }

    function test_required_text_enables_run_and_is_sent() {
        var dialog = open("keys", "add-key")
        var f = fields(dialog)
        compare(f.length, 3)
        verify(!dialog.canAccept, "Run enabled with an empty PUBLIC_KEY")
        // The file field: a path typed in, or put there by the file picker.
        f[0].children[0].text = "/home/defaultuser/Documents/key.pem"
        verify(dialog.canAccept, "Run still disabled with every required field filled")
        var accepted = false
        dialog.accepted.connect(function() { accepted = true })
        dialog.accept()
        verify(accepted)
        compare(dialog.values, ["/home/defaultuser/Documents/key.pem", "owner", "cloud_key"])
        f[2].currentIndex = 3
        dialog.accept()
        compare(dialog.values, ["/home/defaultuser/Documents/key.pem", "owner", "nfc_card"])
    }

    QtObject {
        id: busyClient
        property bool actionRunning: true
    }

    // Another command running: Run waits for it (Rust would refuse the
    // command, the dialog closed, what was typed lost).
    function test_run_waits_for_another_command() {
        var dialog = createTemporaryObject(dialogComponent, test, {
            commandDef: JSON.parse(JSON.stringify(command("keys", "add-key"))), teslaClient: busyClient
        })
        fields(dialog)[0].children[0].text = "/home/defaultuser/Documents/key.pem"
        verify(!dialog.canAccept, "Run enabled while another command runs")
        busyClient.actionRunning = false
        verify(dialog.canAccept)
        busyClient.actionRunning = true
    }

    function test_fields_and_choices_read_as_their_labels() {
        var dialog = open("climate", "seat-heater")
        var spec = command("climate", "seat-heater").args[0]
        compare(dialog.fieldLabel(spec), "Seat")
        compare(dialog.choiceLabel(spec, "2nd-row-center"), "Rear centre")
        // Not in the catalog: the protocol's own name.
        compare(dialog.fieldLabel({ name: "RAW" }), "RAW")
        compare(dialog.choiceLabel({ values: ["x"] }, "x"), "x")
        dialog.accept()
        compare(dialog.values, ["front-left", "off"])
    }

    function test_a_hidden_value_is_sent_without_a_field() {
        var def = JSON.parse(JSON.stringify(command("keys", "session-info")))
        def.args[0].def = "-----BEGIN PUBLIC KEY-----\nAAAA\n-----END PUBLIC KEY-----\n"
        var dialog = createTemporaryObject(dialogComponent, test, { commandDef: def })
        verify(dialog.canAccept, "Run disabled although the hidden key is set")
        compare(fields(dialog)[0].visible, false)
        dialog.accept()
        // Trimmed, as every value is (the backend trims it too).
        compare(dialog.values, [def.args[0].def.trim(), "vcsec"])
    }

    function test_a_time_is_sent_as_minutes_after_midnight() {
        var dialog = open("charging", "charging-schedule")
        var field = fields(dialog)[0]
        compare(field.value, "00:00")
        verify(dialog.canAccept)
        // As the time picker sets it.
        field.argValue = String(22 * 60 + 30)
        compare(field.value, "22:30")
        dialog.accept()
        compare(dialog.values, ["1350"])
    }

    function test_a_slider_with_a_default_can_run_at_once() {
        var dialog = open("charging", "charging-set-limit")
        verify(dialog.canAccept, "Run disabled although the slider has a value")
        dialog.accept()
        compare(dialog.values, ["80"])
        fields(dialog)[0].children[1].value = 90
        dialog.accept()
        compare(dialog.values, ["90"])
    }

    function test_the_fields_start_below_the_header() {
        var dialog = open("keys", "add-key")
        var header = findChild(dialog, "dialogHeader")
        verify(header, "the dialog header")
        var first = fields(dialog)[0]
        // Once the column has laid its children out.
        tryVerify(function() { return first.mapToItem(dialog, 0, 0).y > 0 }, 1000,
                  "the column never laid the fields out")
        var headerBottom = header.mapToItem(dialog, 0, header.height).y
        var firstTop = first.mapToItem(dialog, 0, 0).y
        verify(firstTop >= headerBottom,
               "the first field (y " + firstTop + ") starts under the header (bottom " + headerBottom + ")")
    }
}
