import QtQuick 2.0
// Silica's Page: `status` (PageStatus) is what a ListItem's remorse timer
// watches to run its action when the page is left, so a page must never
// declare a property of that name of its own.
Item {
    width: 540; height: 960
    property int status: 0
}
