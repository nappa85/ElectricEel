//! Where the private key is kept: Sailfish Secrets in the app, a stand-in in
//! tests. The app reads the key once at startup and writes it only when a key
//! is generated or replaced from the pairing page; the phone key uses the copy
//! in memory. The first read after a boot needs the system unlock prompt (see
//! `app/src/keyvault.c` and `docs/architecture.md`).

use std::ffi::CStr;
use std::sync::Arc;
use zeroize::Zeroizing;

/// The longest a vault read, store or delete takes, all its D-Bus calls
/// together, the user at the unlock prompt included (`keyvault.c`
/// `VAULT_INTERACTIVE_TIMEOUT_SECONDS`, one deadline for the session).
#[cfg(feature = "runtime")]
pub(crate) const PROMPT_LIMIT: std::time::Duration = std::time::Duration::from_secs(60);

/// Storage for a secret: the PEM-encoded private key, or another by name.
pub(crate) trait KeyVault: Send + Sync {
    /// The stored key, `Ok(None)` when nothing is stored, or an error when the
    /// storage can't be read (daemon missing, collection locked). Only an
    /// `interactive` read may show the system unlock prompt: pass it only when
    /// the user is acting in the app, never from background work.
    fn load(&self, interactive: bool) -> Result<Option<Zeroizing<Vec<u8>>>, String>;
    /// Stores `secret`, replacing any stored key. May show the unlock prompt:
    /// a key is only written on behalf of the user.
    fn store(&self, secret: &[u8]) -> Result<(), String>;
    /// Deletes the secret; already gone is not an error. May show the
    /// unlock prompt: only on behalf of the user.
    fn delete(&self) -> Result<(), String>;
    /// Another secret in the same storage, by its name.
    fn secret(&self, name: &'static CStr) -> Arc<dyn KeyVault>;
}

/// The private key's secret.
#[cfg(all(feature = "app-entry", not(test)))]
pub(crate) const PHONE_KEY: &CStr = c"phone_key";
/// Home Assistant's long-lived access token (`ha.rs`).
pub(crate) const HOME_ASSISTANT_TOKEN: &CStr = c"home_assistant_token";
/// The Fleet API's refresh token (`fleet.rs`): replaced at each refresh.
pub(crate) const FLEET_REFRESH_TOKEN: &CStr = c"fleet_refresh_token";

/// Sailfish Secrets through the C helper in `app/src/keyvault.c`: the
/// secret `name` in the app's collection.
#[cfg(all(feature = "app-entry", not(test)))]
pub(crate) struct SailfishVault {
    pub(crate) name: &'static CStr,
}

#[cfg(all(feature = "app-entry", not(test)))]
mod sailfish {
    use std::ffi::CStr;
    use std::os::raw::{c_char, c_int};

    use zeroize::Zeroizing;

    const OK: c_int = 0;
    const NOT_FOUND: c_int = 1;

    extern "C" {
        fn electric_eel_vault_load(
            name: *const c_char,
            interactive: c_int,
            data: *mut *mut u8,
            length: *mut usize,
            error: *mut *mut c_char,
        ) -> c_int;
        fn electric_eel_vault_store(
            name: *const c_char,
            data: *const u8,
            length: usize,
            error: *mut *mut c_char,
        ) -> c_int;
        fn electric_eel_vault_delete(name: *const c_char, error: *mut *mut c_char) -> c_int;
        fn electric_eel_vault_free(data: *mut u8, length: usize);
        fn electric_eel_vault_free_error(error: *mut c_char);
    }

    /// Takes ownership of a C error string.
    fn error_text(error: *mut c_char) -> String {
        if error.is_null() {
            return "secret storage failed".into();
        }
        // SAFETY: the helper returns a NUL-terminated string it allocated.
        let text = unsafe { CStr::from_ptr(error) }
            .to_string_lossy()
            .into_owned();
        unsafe { electric_eel_vault_free_error(error) };
        text
    }

    impl super::KeyVault for super::SailfishVault {
        fn load(&self, interactive: bool) -> Result<Option<Zeroizing<Vec<u8>>>, String> {
            let mut data = std::ptr::null_mut();
            let mut length = 0;
            let mut error = std::ptr::null_mut();
            // SAFETY: out-pointers are valid for the call.
            let status = unsafe {
                electric_eel_vault_load(
                    self.name.as_ptr(),
                    c_int::from(interactive),
                    &raw mut data,
                    &raw mut length,
                    &raw mut error,
                )
            };
            match status {
                OK if data.is_null() => Ok(Some(Zeroizing::new(Vec::new()))),
                OK => {
                    // SAFETY: the helper returned `length` readable bytes.
                    let secret = Zeroizing::new(
                        unsafe { std::slice::from_raw_parts(data, length) }.to_vec(),
                    );
                    unsafe { electric_eel_vault_free(data, length) };
                    Ok(Some(secret))
                }
                NOT_FOUND => Ok(None),
                _ => Err(error_text(error)),
            }
        }

        fn store(&self, secret: &[u8]) -> Result<(), String> {
            let mut error = std::ptr::null_mut();
            // SAFETY: `secret` is valid for `secret.len()` bytes.
            let status = unsafe {
                electric_eel_vault_store(
                    self.name.as_ptr(),
                    secret.as_ptr(),
                    secret.len(),
                    &raw mut error,
                )
            };
            if status == OK {
                Ok(())
            } else {
                Err(error_text(error))
            }
        }

        fn delete(&self) -> Result<(), String> {
            let mut error = std::ptr::null_mut();
            // SAFETY: the name is NUL-terminated; the out-pointer is valid.
            let status = unsafe { electric_eel_vault_delete(self.name.as_ptr(), &raw mut error) };
            if status == OK {
                Ok(())
            } else {
                Err(error_text(error))
            }
        }

        fn secret(&self, name: &'static CStr) -> std::sync::Arc<dyn super::KeyVault> {
            std::sync::Arc::new(super::SailfishVault { name })
        }
    }
}

/// Test stand-in: a file, so a reopened core finds what it stored, with
/// switches to simulate an unavailable daemon. A locked vault opens only for
/// an interactive read, like the real collection after a boot. Its secrets
/// (`secret`) share its collection: locked, unavailable and prompting
/// together.
#[cfg(test)]
pub(crate) struct TestVault {
    path: std::path::PathBuf,
    pub(crate) fail_load: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) fail_store: std::sync::atomic::AtomicBool,
    pub(crate) locked: Arc<std::sync::atomic::AtomicBool>,
    pub(crate) quiet_loads: std::sync::atomic::AtomicUsize,
    /// Interactive loads: the system prompts shown.
    pub(crate) prompts: Arc<std::sync::atomic::AtomicUsize>,
    /// While set, an interactive load waits: its prompt is on screen.
    pub(crate) hold_prompt: Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(test)]
impl TestVault {
    pub(crate) fn in_dir(dir: &std::path::Path) -> Self {
        Self::named(dir, "test-vault.pem")
    }

    fn named(dir: &std::path::Path, file: &str) -> Self {
        Self {
            path: dir.join(file),
            fail_load: Arc::default(),
            fail_store: false.into(),
            locked: Arc::default(),
            quiet_loads: 0.into(),
            prompts: Arc::default(),
            hold_prompt: Arc::default(),
        }
    }

    pub(crate) fn stored(&self) -> Option<Vec<u8>> {
        std::fs::read(&self.path).ok()
    }
}

#[cfg(test)]
impl KeyVault for TestVault {
    fn load(&self, interactive: bool) -> Result<Option<Zeroizing<Vec<u8>>>, String> {
        use std::sync::atomic::Ordering;
        if interactive {
            self.prompts.fetch_add(1, Ordering::SeqCst);
            while self.hold_prompt.load(Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        } else {
            self.quiet_loads.fetch_add(1, Ordering::SeqCst);
        }
        if self.fail_load.load(Ordering::SeqCst) {
            return Err("secrets daemon unavailable".into());
        }
        if self.locked.load(Ordering::SeqCst) {
            if !interactive {
                return Err("collection is locked".into());
            }
            self.locked.store(false, Ordering::SeqCst);
        }
        Ok(self.stored().map(Zeroizing::new))
    }

    fn store(&self, secret: &[u8]) -> Result<(), String> {
        use std::sync::atomic::Ordering;
        if self.fail_store.load(Ordering::SeqCst) {
            return Err("secrets daemon unavailable".into());
        }
        std::fs::write(&self.path, secret).map_err(|error| error.to_string())
    }

    fn delete(&self) -> Result<(), String> {
        match std::fs::remove_file(&self.path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error.to_string()),
            _ => Ok(()),
        }
    }

    fn secret(&self, name: &'static CStr) -> Arc<dyn KeyVault> {
        let dir = self
            .path
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."));
        Arc::new(Self {
            fail_load: Arc::clone(&self.fail_load),
            locked: Arc::clone(&self.locked),
            prompts: Arc::clone(&self.prompts),
            hold_prompt: Arc::clone(&self.hold_prompt),
            ..Self::named(dir, &format!("test-vault-{}", name.to_string_lossy()))
        })
    }
}
