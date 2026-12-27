import QtQuick 2.0
import QtTest 1.0
import "../../qml/pages"

// ChangelogPage: each version with its date and changes, newest first.
TestCase {
    id: test
    name: "ChangelogPage"
    width: 540
    height: 960
    when: windowShown

    Component {
        id: pageComponent
        ChangelogPage {}
    }

    function texts(item, out) {
        for (var i = 0; i < item.children.length; i++) {
            var child = item.children[i]
            if (typeof child.text === "string" && child.text.length > 0)
                out.push(child.text)
            texts(child, out)
        }
        return out
    }

    function test_each_version_shows_its_changes() {
        var page = createTemporaryObject(pageComponent, test, { width: 540, height: 960, releases: [
            { version: "0.8.0", date: "2026-12-27", changes: ["Control the car out of range", "Name keys"] },
            { version: "0.7.1", date: "2026-12-26", changes: ["Fix the first request"] }
        ] })
        var list = findChild(page, "changelogList")
        verify(list, "no list")
        tryCompare(list, "count", 2)
        list.forceLayout()
        wait(10)
        var shown = texts(list.contentItem, [])
        var all = shown.join("\n")
        verify(all.indexOf("• Control the car out of range") >= 0, all)
        verify(all.indexOf("• Fix the first request") >= 0, all)
        // The version heads its changes, with the date in the locale.
        var heading = shown.filter(function(t) { return t.indexOf("0.8.0") === 0 })[0]
        verify(heading !== undefined, all)
        verify(heading.indexOf("·") > 0, heading)
        verify(heading.indexOf("2026") > 0 || heading.indexOf("26") > 0, heading)
    }

    function test_a_date_is_read_as_the_local_day() {
        var page = createTemporaryObject(pageComponent, test, { width: 540, height: 960 })
        var expected = Qt.formatDate(new Date(2026, 11, 27), Qt.DefaultLocaleShortDate)
        compare(page.shownDate("2026-12-27"), expected)
        compare(page.shownDate(""), "")
        compare(page.shownDate("not-a-date"), "")
    }
}
