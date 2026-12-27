//! Rust owns the private key. It lives in Sailfish Secrets (see `vault.rs`)
//! and in memory as a [`PrivateKey`]; Go receives copied scalar bytes only.
//! Only the public half is a file (`public_key.pem`): it is not secret.
use p256::{
    elliptic_curve::{sec1::ToSec1Point, Generate},
    pkcs8::{DecodePrivateKey, DecodePublicKey, EncodePublicKey, LineEnding},
    PublicKey, SecretKey,
};
use std::io::{Seek, Write};
use std::path::Path;
use std::sync::Arc;

/// The phone's private key, shared without copying the scalar. `SecretKey`
/// zeroizes itself when the last clone is dropped.
#[derive(Clone)]
pub(crate) struct PrivateKey(Arc<SecretKey>);

impl PrivateKey {
    pub(crate) fn generate() -> Self {
        Self(Arc::new(SecretKey::generate()))
    }

    /// Parses a SEC1 or PKCS#8 PEM private key.
    pub(crate) fn from_pem(pem: &[u8]) -> Result<Self, String> {
        let pem =
            std::str::from_utf8(pem).map_err(|_| "invalid private key: not text".to_string())?;
        SecretKey::from_sec1_pem(pem)
            .or_else(|_| SecretKey::from_pkcs8_pem(pem))
            .map(|key| Self(Arc::new(key)))
            .map_err(|error| format!("invalid private key: {error}"))
    }

    /// The SEC1 PEM stored in the vault.
    pub(crate) fn to_pem(&self) -> Result<zeroize::Zeroizing<String>, String> {
        self.0
            .to_sec1_pem(LineEnding::LF)
            .map_err(|error| error.to_string())
    }

    pub(crate) fn public_pem(&self) -> Result<String, String> {
        self.0
            .public_key()
            .to_public_key_pem(LineEnding::LF)
            .map_err(|error| error.to_string())
    }

    /// The uncompressed SEC1 public point.
    pub(crate) fn public_point(&self) -> Vec<u8> {
        self.0.public_key().to_sec1_point(false).as_bytes().to_vec()
    }

    pub(crate) fn scalar(&self) -> zeroize::Zeroizing<[u8; 32]> {
        zeroize::Zeroizing::new(<[u8; 32]>::from(self.0.to_bytes()))
    }
}

/// Keys are the same identity when their public points match.
impl PartialEq for PrivateKey {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.public_point() == other.public_point()
    }
}

impl std::fmt::Debug for PrivateKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PrivateKey(<redacted>)")
    }
}

/// Reads a private key file written by an older version.
pub(crate) fn load_file(path: &Path) -> Result<PrivateKey, String> {
    let pem = zeroize::Zeroizing::new(std::fs::read(path).map_err(|error| error.to_string())?);
    PrivateKey::from_pem(&pem)
}

/// Overwrites a private key file with zeros, then deletes it. Best effort on
/// flash storage, which may keep the old blocks: the point is that no file
/// with the key remains readable.
pub(crate) fn scrub_file(path: &Path) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new().write(true).open(path)?;
    let length = file.metadata()?.len();
    file.rewind()?;
    let zeros = [0u8; 4096];
    let mut left = length;
    while left > 0 {
        let chunk = usize::try_from(left.min(zeros.len() as u64)).unwrap_or(zeros.len());
        file.write_all(&zeros[..chunk])?;
        left -= chunk as u64;
    }
    crate::config::sync(&file)?;
    drop(file);
    std::fs::remove_file(path)?;
    if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
        crate::config::sync(&std::fs::File::open(dir)?)?;
    }
    Ok(())
}

/// Writes the public half of `key` to `public`.
pub(crate) fn write_public(key: &PrivateKey, public: &Path) -> Result<String, String> {
    let pem = key.public_pem()?;
    crate::config::write_atomic(public, pem.as_bytes()).map_err(|error| error.to_string())?;
    Ok(pem.trim().into())
}

/// Test fixture: a key pair in the file layout of older versions.
/// A public key's point as lowercase hex, the form `add-key` and
/// `remove-key` take inline and key names are kept by.
pub(crate) fn hex(point: &[u8]) -> String {
    point.iter().fold(String::new(), |mut hex, b| {
        use std::fmt::Write;
        let _ = write!(hex, "{b:02x}");
        hex
    })
}

#[cfg(test)]
pub(crate) fn write_legacy_files(private: &Path, public: &Path) -> PrivateKey {
    let key = PrivateKey::generate();
    crate::config::write_atomic(private, key.to_pem().unwrap().as_bytes()).unwrap();
    write_public(&key, public).unwrap();
    key
}

pub(crate) fn public_bytes(path: &Path) -> Result<Vec<u8>, String> {
    parse_public(&std::fs::read(path).map_err(|error| error.to_string())?)
}

/// [`public_bytes`] of a file's contents.
pub(crate) fn parse_public(data: &[u8]) -> Result<Vec<u8>, String> {
    if let Ok(key) = PublicKey::from_sec1_bytes(data) {
        return Ok(key.to_sec1_point(false).as_bytes().to_vec());
    }
    let text = std::str::from_utf8(data).map_err(|error| error.to_string())?;
    if let Ok(key) = PublicKey::from_public_key_pem(text) {
        return Ok(key.to_sec1_point(false).as_bytes().to_vec());
    }
    let text = text.trim();
    if text.len() == 130 && text.is_ascii() {
        let bytes: Result<Vec<u8>, _> = (0..130)
            .step_by(2)
            .map(|index| u8::from_str_radix(&text[index..index + 2], 16))
            .collect();
        if let Ok(bytes) = bytes {
            if let Ok(key) = PublicKey::from_sec1_bytes(&bytes) {
                return Ok(key.to_sec1_point(false).as_bytes().to_vec());
            }
        }
    }
    Err("invalid public key".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pem_round_trip_keeps_the_identity() {
        let key = PrivateKey::generate();
        let restored = PrivateKey::from_pem(key.to_pem().unwrap().as_bytes()).unwrap();
        assert_eq!(restored, key);
        assert_eq!(*restored.scalar(), *key.scalar());
        assert_ne!(PrivateKey::generate(), key);
        assert!(PrivateKey::from_pem(b"corrupt").is_err());
        assert_eq!(format!("{key:?}"), "PrivateKey(<redacted>)");
    }
    #[test]
    fn legacy_file_loads_and_scrubs() {
        let dir = tempfile::tempdir().unwrap();
        let private = dir.path().join("private.pem");
        let public = dir.path().join("public.pem");
        let key = write_legacy_files(&private, &public);
        assert_eq!(load_file(&private).unwrap(), key);
        assert_eq!(public_bytes(&public).unwrap(), key.public_point());
        scrub_file(&private).unwrap();
        assert!(!private.exists());
    }
    #[test]
    fn audit_private_key_path_must_not_be_accepted_as_public() {
        // A caller passing the private path (pair/add-key) must fail fast
        // with "invalid public key" instead of masking a file swap.
        let dir = tempfile::tempdir().unwrap();
        let private = dir.path().join("private.pem");
        let public = dir.path().join("public.pem");
        write_legacy_files(&private, &public);
        assert!(
            public_bytes(&private).is_err(),
            "public_bytes(private.pem) succeeded; a private key path must not satisfy a public-key load"
        );
    }
}
