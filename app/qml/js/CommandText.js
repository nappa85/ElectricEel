.pragma library

// One wording for a failed command reply across pages: the backend's stderr
// when it has one, otherwise the exit code.
// Rust's exit code for a command not run as another ran (`EXIT_BUSY`).
var EXIT_BUSY = 75

function failure(stdErr, exitCode) {
    return stdErr && stdErr.length > 0 ? stdErr : qsTr("exit code %1").arg(exitCode)
}
