//! A secret kept in the vault, with its copy in memory: Home Assistant's
//! access token, Tesla's refresh token. Sailfish Secrets will not
//! overwrite a secret, so a store deletes the old one first: one the vault
//! then refuses is gone from there. It is kept in memory, `unsaved`, and
//! stored again at the next use. What a secret is for is kept with it
//! (`bound.rs`), not by the order of writes.

use super::rt;
use crate::vault::KeyVault;
use std::sync::Arc;
use zeroize::Zeroizing;

pub(crate) struct StoredSecret {
    vault: Arc<dyn KeyVault>,
    held: Option<Zeroizing<String>>,
    /// `held` is not in the vault.
    unsaved: bool,
    /// For the log.
    what: &'static str,
    /// Why the vault refused this secret's last read or save.
    refused: Option<String>,
    /// The vault's last refused prompt, this secret's or another's (the
    /// key's, the other token's: one locked collection): neither a read nor
    /// a save is tried again on its own while it pauses them (the
    /// dashboard's next reading would bring the prompt back at once).
    pause: Arc<super::PromptPause>,
}

impl StoredSecret {
    pub(crate) fn new(
        vault: Arc<dyn KeyVault>,
        what: &'static str,
        pause: Arc<super::PromptPause>,
    ) -> Self {
        Self {
            vault,
            held: None,
            unsaved: false,
            what,
            refused: None,
            pause,
        }
    }

    /// The secret, if there is one: the copy in memory (stored again first
    /// if the vault lost it), else the vault's. A read is the user's: it
    /// may show the unlock prompt.
    pub(crate) fn get(&mut self) -> Result<Option<Zeroizing<String>>, String> {
        self.retry_save();
        if self.held.is_none() {
            if let Some(error) = self.paused() {
                return Err(error);
            }
            let shown = self.pause.showing();
            let loaded = rt::blocking(|| self.vault.load(true));
            drop(shown);
            self.note(loaded.as_ref().err());
            self.held = loaded?.as_ref().map(text);
        }
        Ok(self.held.clone())
    }

    /// Stores again a secret the vault lost, if any: not while a refusal
    /// pauses it (each try may show the prompt, and wait for it).
    pub(crate) fn retry_save(&mut self) {
        if self.paused().is_some() {
            return;
        }
        if let (true, Some(secret)) = (self.unsaved, self.held.as_ref()) {
            let shown = self.pause.showing();
            let stored = rt::blocking(|| self.vault.store(secret.as_bytes()));
            drop(shown);
            self.note(stored.as_ref().err());
            self.unsaved = stored.is_err();
        }
    }

    /// Why the vault refused last, while that pauses prompts.
    fn paused(&self) -> Option<String> {
        self.pause.paused()
    }

    /// Notes how the vault answered: a refusal starts the pause, an answer
    /// ends it.
    fn note(&mut self, refused: Option<&String>) {
        match refused {
            Some(why) => self.pause.refused(why),
            None => self.pause.clear(),
        }
        self.refused = refused.cloned();
    }

    /// Replaces the secret with `secret`: whether the vault took it.
    /// Refused, it is kept in memory and stored at the next use.
    pub(crate) fn set(&mut self, secret: Zeroizing<String>) -> Result<(), String> {
        let shown = self.pause.showing();
        let stored = rt::blocking(|| self.vault.store(secret.as_bytes()));
        drop(shown);
        if let Err(error) = &stored {
            crate::keylog::log(
                "core",
                &format!("{} not saved, kept until saved: {error}", self.what),
            );
        }
        self.note(stored.as_ref().err());
        self.unsaved = stored.is_err();
        self.held = Some(secret);
        stored
    }

    /// Why the secret held is not in the vault, if it is not (the vault
    /// refused its last save): said, as quitting would lose it.
    pub(crate) fn unsaved(&self) -> Option<String> {
        self.unsaved.then(|| {
            self.refused
                .clone()
                .unwrap_or_else(|| "secure storage refused it".into())
        })
    }

    /// Ends a refusal's pause, for tests that try again at once.
    #[cfg(test)]
    pub(crate) fn end_pause(&mut self) {
        self.pause.clear();
    }

    /// Deletes the secret, from the vault and memory.
    pub(crate) fn forget(&mut self) -> Result<(), String> {
        let shown = self.pause.showing();
        let deleted = rt::blocking(|| self.vault.delete());
        drop(shown);
        // Refused (the prompt dismissed): the pause starts, as for a read.
        if let Err(error) = &deleted {
            self.pause.refused(error);
        }
        deleted?;
        self.held = None;
        self.unsaved = false;
        self.refused = None;
        Ok(())
    }
}

/// A secret's bytes as text.
fn text(bytes: &Zeroizing<Vec<u8>>) -> Zeroizing<String> {
    Zeroizing::new(String::from_utf8_lossy(bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn secret(dir: &std::path::Path) -> (StoredSecret, std::path::PathBuf) {
        let vault: Arc<dyn KeyVault> = Arc::new(crate::vault::TestVault::in_dir(dir));
        let file = dir.join("test-vault-home_assistant_token");
        (
            StoredSecret::new(
                vault.secret(crate::vault::HOME_ASSISTANT_TOKEN),
                "token",
                Arc::default(),
            ),
            file,
        )
    }

    fn writable(file: &std::path::Path, yes: bool) {
        let mode = if yes { 0o600 } else { 0o400 };
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    /// A secret the vault refuses is kept, and stored at its next use.
    #[test]
    fn a_refused_secret_is_kept_until_saved() {
        let dir = tempfile::tempdir().unwrap();
        let (mut secret, file) = secret(dir.path());
        std::fs::write(&file, "old").unwrap();
        writable(&file, false);
        assert!(secret.set(Zeroizing::new("new".into())).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "old");
        writable(&file, true);
        // After the pause a refusal starts (`a_refused_save_is_not_tried_again_at_once`).
        secret.end_pause();
        assert_eq!(
            secret.get().unwrap().as_deref().map(String::as_str),
            Some("new")
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "new");
    }

    /// A forget the vault refused (its prompt dismissed) starts the pause,
    /// as a refused read or save does: the next read would prompt at once.
    #[cfg_attr(miri, ignore = "reads a kernel clock, outside Miri")]
    #[test]
    fn a_refused_forget_starts_the_pause() {
        struct NoDelete;
        impl KeyVault for NoDelete {
            fn load(&self, _: bool) -> Result<Option<Zeroizing<Vec<u8>>>, String> {
                Ok(None)
            }
            fn store(&self, _: &[u8]) -> Result<(), String> {
                Ok(())
            }
            fn delete(&self) -> Result<(), String> {
                Err("locked".into())
            }
            fn secret(&self, _: &'static std::ffi::CStr) -> Arc<dyn KeyVault> {
                unreachable!()
            }
        }
        let mut secret = StoredSecret::new(Arc::new(NoDelete), "token", Arc::default());
        assert!(secret.forget().is_err());
        assert_eq!(secret.paused().as_deref(), Some("locked"));
    }

    /// A vault that holds `old` but refuses to read or store (the unlock
    /// prompt dismissed); it deletes. It counts its reads.
    struct Locked(
        std::sync::Mutex<Option<&'static str>>,
        std::sync::atomic::AtomicUsize,
        std::sync::atomic::AtomicUsize,
    );

    impl KeyVault for Locked {
        fn load(&self, _: bool) -> Result<Option<Zeroizing<Vec<u8>>>, String> {
            self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err("locked".into())
        }
        fn store(&self, _: &[u8]) -> Result<(), String> {
            self.2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err("locked".into())
        }
        fn delete(&self) -> Result<(), String> {
            *self.0.lock().unwrap() = None;
            Ok(())
        }
        fn secret(&self, _: &'static std::ffi::CStr) -> Arc<dyn KeyVault> {
            unreachable!()
        }
    }

    /// The unlock prompt dismissed, the secret is not asked for again at
    /// once: four reads in a row make one prompt, not four.
    #[cfg_attr(miri, ignore = "reads a kernel clock, outside Miri")]
    #[test]
    fn a_dismissed_prompt_does_not_come_straight_back() {
        let vault = Arc::new(Locked(
            std::sync::Mutex::new(Some("old")),
            0.into(),
            0.into(),
        ));
        let mut secret = StoredSecret::new(vault.clone(), "token", Arc::default());
        for _ in 0..4 {
            assert_eq!(secret.get().unwrap_err(), "locked");
        }
        assert_eq!(vault.1.load(std::sync::atomic::Ordering::SeqCst), 1);
        // Once the pause is over, asked again.
        *crate::sync::lock(&secret.pause.0) = Some((
            crate::clock::BootInstant::ago(super::super::KEY_PROMPT_PAUSE),
            "locked".into(),
        ));
        assert!(secret.get().is_err());
        assert_eq!(vault.1.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// A save the vault refused is not tried again at each read, each try
    /// a prompt: the same pause as a refused read.
    #[cfg_attr(miri, ignore = "reads a kernel clock, outside Miri")]
    #[test]
    fn a_refused_save_is_not_tried_again_at_once() {
        use std::sync::atomic::Ordering::SeqCst;
        let vault = Arc::new(Locked(
            std::sync::Mutex::new(Some("old")),
            0.into(),
            0.into(),
        ));
        let mut secret = StoredSecret::new(vault.clone(), "token", Arc::default());
        assert!(secret.set(Zeroizing::new("new".into())).is_err());
        for _ in 0..4 {
            // Kept in memory: still usable.
            assert_eq!(
                secret.get().unwrap().as_deref().map(String::as_str),
                Some("new")
            );
        }
        assert_eq!(vault.2.load(SeqCst), 1);
        // Once the pause is over, stored again.
        *crate::sync::lock(&secret.pause.0) = Some((
            crate::clock::BootInstant::ago(super::super::KEY_PROMPT_PAUSE),
            "locked".into(),
        ));
        secret.retry_save();
        assert_eq!(vault.2.load(SeqCst), 2);
    }
}
