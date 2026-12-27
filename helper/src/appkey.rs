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
/// least two. Anything else (a port, a path, credentials) is refused: the
/// link names a domain, nothing more.
pub(crate) fn valid_domain(domain: &str) -> bool {
    let labels: Vec<&str> = domain.split('.').collect();
    domain.len() <= 253
        && labels.len() >= 2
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
    #[error("{0}")]
    Http(#[from] reqwest::Error),
    #[error("redirected away from https")]
    Insecure,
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
    fetch(&crate::http::client()?, &key_url(&domain), true).await
}

async fn fetch(
    client: &reqwest::Client,
    url: &str,
    https_only: bool,
) -> Result<String, FetchError> {
    let mut response = client.get(url).send().await?.error_for_status()?;
    if https_only && response.url().scheme() != "https" {
        return Err(FetchError::Insecure);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > MAX_BYTES {
            return Err(FetchError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    let point = crate::keys::parse_public(&body).map_err(FetchError::Key)?;
    Ok(point.iter().fold(String::new(), |mut hex, b| {
        use std::fmt::Write;
        let _ = write!(hex, "{b:02x}");
        hex
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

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

    /// Serves `body` once, with `status`, on a local port.
    async fn serve_once(status: &'static str, body: Vec<u8>) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 4096];
            let _ = stream.read(&mut request).await.unwrap();
            let head = format!(
                "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(head.as_bytes()).await.unwrap();
            stream.write_all(&body).await.unwrap();
        });
        format!("http://{address}/.well-known/appspecific/com.tesla.3p.public-key.pem")
    }

    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn a_published_key_is_read_as_its_point() {
        let key = crate::keys::PrivateKey::generate();
        let pem = key.public_pem().unwrap();
        let hex = rt::test_block_on(async {
            let url = serve_once("200 OK", pem.into_bytes()).await;
            fetch(&crate::http::client().unwrap(), &url, false).await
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
                fetch(&crate::http::client().unwrap(), &url, false).await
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
            fetch(&crate::http::client().unwrap(), &url, true).await
        })
        .unwrap_err();
        assert!(matches!(error, FetchError::Insecure), "{error}");
    }

    #[test]
    fn a_link_that_names_no_domain_fetches_nothing() {
        let error = rt::test_block_on(fetch_for("example.com/../x")).unwrap_err();
        assert!(matches!(error, FetchError::Domain), "{error}");
    }
}
