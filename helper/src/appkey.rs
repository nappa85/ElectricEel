//! Third-party app keys. An app (Home Assistant's Tesla Fleet, for one)
//! asks the owner to open `https://tesla.com/_ak/<domain>`; the domain
//! publishes the app's public key at a fixed path, which the phone adds to
//! the car (`add-key`, signed by this phone's owner key). Tesla's own app
//! does the same from the same link.

/// Where a domain publishes its app's public key.
pub(crate) fn key_url(domain: &str) -> String {
    format!("https://{domain}/.well-known/appspecific/com.tesla.3p.public-key.pem")
}

/// A host name: letters, digits and hyphens in dot-separated labels, at
/// least two, the last not all digits (no top-level domain is: RFC 3696,
/// so `192.168.1.10` is an address, not a name). Anything else (a port, a
/// path, credentials) is refused: the link names a domain, nothing more.
pub(crate) fn valid_domain(domain: &str) -> bool {
    let labels: Vec<&str> = domain.split('.').collect();
    domain.len() <= 253
        && labels.len() >= 2
        && labels
            .last()
            .is_some_and(|top| !top.bytes().all(|b| b.is_ascii_digit()))
        && labels.iter().all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

/// A PEM public key is a few hundred bytes.
const MAX_BYTES: usize = 8 * 1024;

#[derive(Debug, thiserror::Error)]
pub(crate) enum FetchError {
    #[error("not a domain name")]
    Domain,
    #[error("{0}")]
    Client(#[from] crate::http::ClientError),
    #[error("the key cannot be downloaded: {}", crate::http::cause(.0))]
    Http(#[from] reqwest::Error),
    #[error("redirected away from the app's domain, or from https")]
    Redirect,
    #[error("the key file is too large")]
    TooLarge,
    #[error("not a P-256 public key: {0}")]
    Key(String),
}

/// The public key `domain` publishes for its app, as the hex of its point
/// (the form `add-key` takes inline).
pub(crate) async fn fetch_for(domain: &str) -> Result<String, FetchError> {
    let domain = domain.trim().to_ascii_lowercase();
    if !valid_domain(&domain) {
        return Err(FetchError::Domain);
    }
    fetch(&client_for(&domain, true)?, &key_url(&domain)).await
}

/// A client for `domain`'s key. The key decides who controls the car, and
/// the domain is what the owner was shown: a redirect is followed only
/// within it, over https (`https_only`; plain http for tests' servers).
fn client_for(domain: &str, https_only: bool) -> Result<reqwest::Client, FetchError> {
    const MAX_REDIRECTS: usize = 5;
    let host = domain.to_string();
    let policy = reqwest::redirect::Policy::custom(move |attempt| {
        let allowed = attempt.url().host_str() == Some(host.as_str())
            && (!https_only || attempt.url().scheme() == "https")
            && attempt.previous().len() <= MAX_REDIRECTS;
        if allowed {
            attempt.follow()
        } else {
            attempt.stop()
        }
    });
    Ok(crate::http::builder()?
        .redirect(policy)
        .https_only(https_only)
        .build()?)
}

async fn fetch(client: &reqwest::Client, url: &str) -> Result<String, FetchError> {
    let response = client.get(url).send().await?;
    // A redirect not followed answers as itself.
    if response.status().is_redirection() {
        return Err(FetchError::Redirect);
    }
    let body = match crate::http::body(response.error_for_status()?, MAX_BYTES).await {
        Ok(body) => body,
        Err(crate::http::BodyError::Http(error)) => return Err(error.into()),
        Err(crate::http::BodyError::TooLarge(_)) => return Err(FetchError::TooLarge),
    };
    let point = crate::keys::parse_public(&body).map_err(FetchError::Key)?;
    Ok(crate::keys::hex(&point))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rt;

    #[test]
    fn only_a_domain_name_is_fetched_from() {
        for good in [
            "example.com",
            "home.example.co.uk",
            "my-ha.duckdns.org",
            "a1.b2",
        ] {
            assert!(valid_domain(good), "{good}");
        }
        for bad in [
            "",
            // An address, not a name: its last label all digits.
            "192.168.1.10",
            "10.0.0.1",
            "localhost",
            "example.com:8443",
            "example.com/x",
            "user@example.com",
            "-a.com",
            "a-.com",
            "a..com",
            ".a.com",
            "exa mple.com",
            "例え.jp",
        ] {
            assert!(!valid_domain(bad), "{bad}");
        }
        assert_eq!(
            key_url("example.com"),
            "https://example.com/.well-known/appspecific/com.tesla.3p.public-key.pem"
        );
    }

    /// The test servers' host.
    const LOCAL: &str = "127.0.0.1";

    /// The key's address on a server answering with a redirect to
    /// `location`.
    async fn serve_redirect(location: &str) -> String {
        let location = location.to_string();
        let base = crate::test_server::serve(move |_| {
            crate::test_server::Reply::text("302 Found", "").with("location", location.clone())
        })
        .await;
        format!("{base}/.well-known/appspecific/com.tesla.3p.public-key.pem")
    }

    /// The key's address on a server answering `body`, with `status`.
    async fn serve_once(status: &'static str, body: Vec<u8>) -> String {
        let base = crate::test_server::serve(move |_| {
            crate::test_server::Reply::text(status, body.clone())
        })
        .await;
        format!("{base}/.well-known/appspecific/com.tesla.3p.public-key.pem")
    }

    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_published_key_is_read_as_its_point() {
        let key = crate::keys::PrivateKey::generate();
        let pem = key.public_pem().unwrap();
        let hex = rt::test_block_on(async {
            let url = serve_once("200 OK", pem.into_bytes()).await;
            fetch(&client_for(LOCAL, false).unwrap(), &url).await
        })
        .unwrap();
        assert_eq!(hex.len(), 130);
        assert_eq!(
            crate::keys::parse_public(hex.as_bytes()).unwrap(),
            key.public_point()
        );
    }

    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn what_is_not_a_public_key_is_refused() {
        let key = crate::keys::PrivateKey::generate();
        for (status, body, expected) in [
            ("404 Not Found", b"no".to_vec(), "404"),
            (
                "200 OK",
                b"<html>hello</html>".to_vec(),
                "not a P-256 public key",
            ),
            // A private key is not what an app publishes.
            (
                "200 OK",
                key.to_pem().unwrap().as_bytes().to_vec(),
                "not a P-256 public key",
            ),
            ("200 OK", vec![b'a'; MAX_BYTES + 1], "too large"),
        ] {
            let error = rt::test_block_on(async {
                let url = serve_once(status, body).await;
                fetch(&client_for(LOCAL, false).unwrap(), &url).await
            })
            .unwrap_err()
            .to_string();
            assert!(error.contains(expected), "{status}: {error}");
        }
    }

    /// Plain http is refused outside tests: the key decides who controls
    /// the car.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_key_over_plain_http_is_refused() {
        let key = crate::keys::PrivateKey::generate();
        let error = rt::test_block_on(async {
            let url = serve_once("200 OK", key.public_pem().unwrap().into_bytes()).await;
            fetch(&client_for(LOCAL, true).unwrap(), &url).await
        })
        .unwrap_err();
        assert!(
            matches!(&error, FetchError::Http(e) if e.is_builder()),
            "{error}"
        );
    }

    /// A redirect is followed within the app's domain only: the key from
    /// elsewhere is not the domain's the owner was shown.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_redirect_leaves_not_the_apps_domain() {
        let key = crate::keys::PrivateKey::generate();
        let pem = key.public_pem().unwrap().into_bytes();
        let (within, away) = rt::test_block_on(async {
            let target = serve_once("200 OK", pem.clone()).await;
            let here = serve_redirect(&target).await;
            let within = fetch(&client_for(LOCAL, false).unwrap(), &here).await;
            // The same server, by another name.
            let target = serve_once("200 OK", pem).await.replace(LOCAL, "localhost");
            let there = serve_redirect(&target).await;
            let away = fetch(&client_for(LOCAL, false).unwrap(), &there).await;
            (within, away)
        });
        assert_eq!(
            crate::keys::parse_public(within.unwrap().as_bytes()).unwrap(),
            key.public_point()
        );
        assert!(matches!(away, Err(FetchError::Redirect)), "{away:?}");
    }

    #[test]
    fn a_link_that_names_no_domain_fetches_nothing() {
        let error = rt::test_block_on(fetch_for("example.com/../x")).unwrap_err();
        assert!(matches!(error, FetchError::Domain), "{error}");
    }
}
