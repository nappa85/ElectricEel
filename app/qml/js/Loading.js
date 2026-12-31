.pragma library

// Runs `change`, a change of a page's controls to what is saved, with
// `owner.loadingConfig` set meanwhile: their handlers see it and do not
// save it again. Restored after, even if `change` throws.
function during(owner, change) {
    var was = owner.loadingConfig
    owner.loadingConfig = true
    try {
        change()
    } finally {
        owner.loadingConfig = was
    }
}
