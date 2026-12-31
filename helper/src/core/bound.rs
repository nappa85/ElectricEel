//! A secret stored with what it is for: Home Assistant's token with the
//! origin it was given for, Tesla's refresh token with the app (client ID)
//! that logged in. It is used only there: a token whose settings were not
//! saved with it (the config's write failed after the vault's), or that a
//! command read between a connect's two writes, is refused, never sent to
//! the server before. So the two writes need no order, nor a rollback.
//!
//! In the vault as `{"for": "...", "token": "..."}`. A bare token is one
//! saved by an earlier version, when a rollback kept it with its settings:
//! taken as theirs, and stored bound at once.

use std::borrow::Cow;

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use super::secret::StoredSecret;

#[derive(Serialize, Deserialize)]
struct Bound<'a> {
    #[serde(rename = "for", borrow)]
    purpose: Cow<'a, str>,
    #[serde(borrow)]
    token: Cow<'a, str>,
}

/// `secret` as stored for `purpose`.
pub(super) fn bind(purpose: &str, secret: &str) -> Zeroizing<String> {
    // Written once into a buffer big enough: no copy left behind by a
    // growing one.
    let mut out = Zeroizing::new(Vec::with_capacity(2 * (purpose.len() + secret.len()) + 32));
    serde_json::to_writer(
        &mut *out,
        &Bound {
            purpose: Cow::Borrowed(purpose),
            token: Cow::Borrowed(secret),
        },
    )
    .expect("serialized into memory");
    Zeroizing::new(String::from_utf8(std::mem::take(&mut *out)).expect("JSON is UTF-8"))
}

/// What a stored value is for, and its secret: `None` for a bare one (an
/// earlier version's).
fn unbind(stored: &str) -> (Option<String>, Zeroizing<String>) {
    match serde_json::from_str::<Bound<'_>>(stored) {
        Ok(bound) => (
            Some(bound.purpose.into_owned()),
            Zeroizing::new(bound.token.into_owned()),
        ),
        Err(_) => (None, Zeroizing::new(stored.to_string())),
    }
}

/// The secret held for `purpose`: `missing` when there is none, `other`
/// when it is for something else. A bare one is taken as for `purpose`
/// and stored bound (refused by the vault, it is kept so until saved).
pub(super) fn secret_for(
    held: &mut StoredSecret,
    purpose: &str,
    missing: &str,
    other: &str,
) -> Result<Zeroizing<String>, String> {
    let stored = held.get()?.ok_or(missing)?;
    match unbind(&stored) {
        (Some(bound), secret) if bound == purpose => Ok(secret),
        (Some(_), _) => Err(other.into()),
        (None, secret) => {
            let _ = held.set(bind(purpose, &secret));
            Ok(secret)
        }
    }
}

/// The secret held, whatever it is for (tests).
#[cfg(test)]
pub(super) fn secret(held: &mut StoredSecret) -> Result<Option<Zeroizing<String>>, String> {
    Ok(held.get()?.map(|stored| unbind(&stored).1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bound_secret_reads_back_with_what_it_is_for() {
        let stored = bind("https://ha.example.com:8123", "abc.\"def\"\\");
        let (purpose, secret) = unbind(&stored);
        assert_eq!(purpose.as_deref(), Some("https://ha.example.com:8123"));
        assert_eq!(*secret, "abc.\"def\"\\");
        // An earlier version's bare token.
        let (purpose, secret) = unbind("eyJhbGciOi.payload.sig");
        assert_eq!(purpose, None);
        assert_eq!(*secret, "eyJhbGciOi.payload.sig");
    }
}
