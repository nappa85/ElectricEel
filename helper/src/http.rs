//! The app's HTTP client, for the update check, app keys, Home Assistant and
//! Tesla's Fleet API: reqwest on the
//! Tokio runtime, TLS by rustls with graviola's crypto (Rust and assembly:
//! no C compiler for the phone's build, post-quantum key exchange included),
//! certificates checked against the phone's own store.
use std::time::Duration;

pub(crate) const TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long an unused connection is kept (awake time).
const IDLE: Duration = Duration::from_secs(30);

#[derive(Debug, thiserror::Error)]
pub(crate) enum ClientError {
    #[error("this CPU lacks the crypto instructions TLS needs here")]
    Cpu,
    #[error("{}", cause(.0))]
    Build(#[from] reqwest::Error),
}

/// The app's client, following redirects, if TLS can run here: the update
/// check's, once a day, which needs no connections kept.
pub(crate) fn client() -> Result<reqwest::Client, ClientError> {
    Ok(builder()?.build()?)
}

/// The app's client for Home Assistant and Tesla, if TLS can run here: a
/// redirect is answered as it is, not followed (every request carries a
/// token; followed, a POST turns into a GET of wherever it points, a
/// captive portal or a login proxy, whose 200 would pass for the command
/// done). One, shared, so requests reuse its connections (a command through
/// Tesla is several). A new one after the phone slept: the pool's idle
/// timer stops during sleep, so it would reuse a connection the server or
/// the network dropped meanwhile, and wait for it. Tests build one each:
/// each test has its own runtime, and a connection lives on the one that
/// opened it.
pub(crate) fn client_without_redirects() -> Result<reqwest::Client, ClientError> {
    let settings =
        |builder: reqwest::ClientBuilder| builder.redirect(reqwest::redirect::Policy::none());
    #[cfg(not(test))]
    {
        static ANSWERING: Shared = std::sync::Mutex::new(None);
        shared(&ANSWERING, settings)
    }
    #[cfg(test)]
    Ok(settings(builder()?).build()?)
}

/// A shared client, and the time asleep it was built at.
#[cfg(not(test))]
type Shared = std::sync::Mutex<Option<(reqwest::Client, Option<Duration>)>>;

/// The client kept in `slot`, or a new one (`settings` on the app's) after
/// a sleep.
#[cfg(not(test))]
fn shared(
    slot: &Shared,
    settings: impl FnOnce(reqwest::ClientBuilder) -> reqwest::ClientBuilder,
) -> Result<reqwest::Client, ClientError> {
    let asleep = crate::suspendlog::asleep();
    let mut shared = crate::sync::lock(slot);
    if let Some((client, built)) = shared.as_ref() {
        // Kept unless the phone slept since (a second or more; unreadable
        // clocks count as a sleep).
        let slept = crate::suspendlog::asleep_between(*built, asleep);
        if slept.is_some_and(|slept| slept < Duration::from_secs(1)) {
            return Ok(client.clone());
        }
    }
    let client = settings(builder()?).build()?;
    *shared = Some((client.clone(), asleep));
    Ok(client)
}

/// The app's client settings, for a client of its own (app keys' redirect
/// rules), if TLS can run here.
pub(crate) fn builder() -> Result<reqwest::ClientBuilder, ClientError> {
    if !cpu_supported() {
        return Err(ClientError::Cpu);
    }
    // Already installed by an earlier client: fine.
    let _ = rustls_graviola::default_provider().install_default();
    Ok(reqwest::Client::builder()
        // GitHub refuses requests without one.
        .user_agent(concat!("ElectricEel/", env!("CARGO_PKG_VERSION")))
        .timeout(TIMEOUT)
        // A server that cannot be reached says so in seconds, not at the
        // request's own time limit (Home Assistant's are up to 90 s).
        .connect_timeout(CONNECT_TIMEOUT)
        .pool_idle_timeout(IDLE))
}

/// Whether graviola runs on this CPU: it asserts its CPU features at first
/// use, and a panic would stop the app (`crashlog::on_panic`). Its own test.
fn cpu_supported() -> bool {
    graviola::util::is_cpu_supported()
}

/// What went wrong with a request, in words: reqwest's own message only
/// says the request failed ("error sending request for url ..."); the cause
/// is in its sources.
pub(crate) fn cause(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        return "no answer in time".into();
    }
    let mut cause: &dyn std::error::Error = error;
    while let Some(source) = cause.source() {
        cause = source;
    }
    cause.to_string()
}

/// The most of an answer read: Home Assistant's, Tesla's and GitHub's are
/// kilobytes; more is not theirs (a proxy's page, a stream), and would
/// fill the phone's memory.
pub(crate) const MAX_ANSWER: usize = 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub(crate) enum BodyError {
    #[error("{}", cause(.0))]
    Http(#[from] reqwest::Error),
    #[error("the answer is larger than {0} bytes")]
    TooLarge(usize),
}

impl BodyError {
    /// As a service's error type `E` says it: a request's failure as its
    /// own (`From<reqwest::Error>`), an answer too large as `protocol`'s.
    pub(crate) fn into_error<E: From<reqwest::Error>>(self, protocol: fn(String) -> E) -> E {
        match self {
            Self::Http(error) => error.into(),
            too_large @ Self::TooLarge(_) => protocol(too_large.to_string()),
        }
    }
}

/// `response`'s body, up to `limit` bytes: a larger one fails as it
/// arrives (or at once, when its length is said).
pub(crate) async fn body(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, BodyError> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(BodyError::TooLarge(limit));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len() + chunk.len() > limit {
            return Err(BodyError::TooLarge(limit));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// The start of a server's answer `text` not read otherwise (not its JSON
/// error, an HTML page): enough to say what it is, not a page of it.
pub(crate) fn excerpt(text: &str) -> String {
    text.trim().chars().take(200).collect()
}

/// [`body`] as text (UTF-8, what is not replaced), at most `MAX_ANSWER`.
pub(crate) async fn text(response: reqwest::Response) -> Result<String, BodyError> {
    let body = body(response, MAX_ANSWER).await?;
    Ok(String::from_utf8(body)
        .unwrap_or_else(|invalid| String::from_utf8_lossy(invalid.as_bytes()).into_owned()))
}

/// Whether the request `error` ended certainly never reached the server
/// (no connection, or never built): one lost after it was sent may have
/// been carried out, and repeating an unlock or a trunk is the user's call.
pub(crate) fn not_sent(error: &reqwest::Error) -> bool {
    error.is_connect() || error.is_builder()
}

/// Whether a request answered `status` may still have been carried out,
/// where the server answers its own failures as server errors only when
/// it may have passed the command on (Tesla's, as vehicle-command reads
/// them): any server error. A client error (4xx) was refused, not run.
pub(crate) fn may_have_run(status: reqwest::StatusCode) -> bool {
    status.is_server_error()
}

/// Whether `status` is a proxy's that stopped waiting for the server
/// behind it (502 its connection dropped, 504 its timeout, Cloudflare's
/// 524), which may still be running the request. Home Assistant's own 500
/// is its answer, a failure ("Vehicle is offline"): only this is
/// uncertain there (`ha::call_service`).
pub(crate) fn proxy_gave_up(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 502 | 504 | 524)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tesla's server errors may have run a command; Home Assistant's own
    /// 500 is a failure, only a proxy's giving up is uncertain there.
    #[test]
    fn which_answers_may_have_run() {
        let status = |code| reqwest::StatusCode::from_u16(code).unwrap();
        assert!(may_have_run(status(500)) && may_have_run(status(502)));
        assert!(!may_have_run(status(400)) && !may_have_run(status(302)));
        assert!(proxy_gave_up(status(504)) && proxy_gave_up(status(524)));
        assert!(!proxy_gave_up(status(500)));
    }

    /// An answer over the limit is refused, not read whole into memory.
    #[cfg_attr(miri, ignore = "needs the network stack")]
    #[test]
    fn an_answer_too_large_is_not_read() {
        use crate::test_server::Reply;
        let read = |limit| {
            crate::rt::test_block_on(async move {
                let base =
                    crate::test_server::serve(|_| Reply::text("200 OK", vec![b'a'; 2000])).await;
                let response = client().unwrap().get(&base).send().await.unwrap();
                body(response, limit).await
            })
        };
        assert!(matches!(read(1999), Err(BodyError::TooLarge(1999))));
        assert_eq!(read(2000).unwrap().len(), 2000);
    }
}
