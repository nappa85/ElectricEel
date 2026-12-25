//! The update check: once a day, asks GitHub for the latest release and has
//! the UI notify when it is newer than this build (Settings → "Check for
//! updates"). It never wakes the phone for this: it looks again after an hour
//! the phone was awake, and checks when a day has passed on the wall clock.
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// A release version, `major.minor.patch`. Tags read as `v0.6.0`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Version {
    major: u32,
    minor: u32,
    patch: u32,
}

impl Version {
    /// This build's.
    pub(crate) fn installed() -> Self {
        env!("CARGO_PKG_VERSION")
            .parse()
            .expect("the crate version is major.minor.patch")
    }
}

#[derive(Debug, thiserror::Error)]
#[error("not a major.minor.patch version: {0:?}")]
pub(crate) struct BadVersion(String);

impl FromStr for Version {
    type Err = BadVersion;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let bad = || BadVersion(text.chars().take(32).collect());
        let digits = text.strip_prefix('v').unwrap_or(text);
        let mut parts = digits.split('.').map(|part| {
            // `u32::from_str` takes a leading `+`.
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return Err(bad());
            }
            part.parse::<u32>().map_err(|_| bad())
        });
        let (Some(major), Some(minor), Some(patch), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(bad());
        };
        Ok(Self {
            major: major?,
            minor: minor?,
            patch: patch?,
        })
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

impl Serialize for Version {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Version {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// The setting. On by default: a phone key gets fixes that matter.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum UpdateCheck {
    Off,
    /// `skip`: a release the user chose to skip. Only a newer one notifies.
    On {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        skip: Option<Version>,
    },
}

impl Default for UpdateCheck {
    fn default() -> Self {
        Self::On { skip: None }
    }
}

impl UpdateCheck {
    /// Whether `latest` is worth a notification.
    pub(crate) fn notifies(&self, installed: Version, latest: Version) -> bool {
        match self {
            Self::Off => false,
            Self::On { skip } => latest > installed && skip.is_none_or(|skip| latest > skip),
        }
    }
}

/// A day, on the wall clock.
const DAY_SECS: u64 = 24 * 60 * 60;

/// Whether a check is due at `now` (seconds since the epoch), the last one
/// done at `last`. A clock set back before the last check makes it due.
pub(crate) fn due(last: Option<u64>, now: u64) -> bool {
    last.is_none_or(|last| now < last || now - last >= DAY_SECS)
}

/// The release page of `version`. Built here, not taken from the answer: the
/// UI opens it in the browser.
pub(crate) fn release_page(version: Version) -> String {
    format!("https://github.com/nappa85/ElectricEel/releases/tag/v{version}")
}

/// The part of GitHub's answer used.
#[derive(Deserialize)]
struct LatestRelease {
    tag_name: String,
}

/// The latest release's version, from GitHub's answer.
fn parse_latest(body: &[u8]) -> Result<Version, CheckError> {
    let release: LatestRelease = serde_json::from_slice(body)?;
    Ok(release.tag_name.parse()?)
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum CheckError {
    #[cfg(feature = "runtime")]
    #[error("{0}")]
    Http(#[from] reqwest::Error),
    #[error("unexpected answer: {0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Version(#[from] BadVersion),
}

#[cfg(feature = "runtime")]
pub(crate) use check::UpdateChecker;

#[cfg(feature = "runtime")]
mod check {
    use super::{due, parse_latest, release_page, CheckError, UpdateCheck, Version};
    use crate::core::Core;
    use crate::keylog;
    use crate::notification::Notification;
    use crate::rt;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::{Duration, SystemTime};
    use tokio_util::sync::CancellationToken;

    const LATEST: &str = "https://api.github.com/repos/nappa85/ElectricEel/releases/latest";
    /// After the start: the phone key comes first.
    const FIRST_LOOK: Duration = Duration::from_mins(2);
    /// Between two looks, of the phone being awake: the runtime's clock
    /// stops while the phone sleeps, so this never wakes it.
    const LOOK_EVERY: Duration = Duration::from_hours(1);
    const TIMEOUT: Duration = Duration::from_secs(30);
    /// When the last check succeeded, in seconds since the epoch.
    const LAST_CHECK_FILE: &str = "update-checked";

    /// The update check's task, for the app's whole life.
    pub(crate) struct UpdateChecker {
        _task: rt::StoppedOnDrop,
    }

    impl UpdateChecker {
        /// `notify` hands the UI an [`Notification::UpdateAvailable`].
        pub(crate) fn start(
            core: Arc<Core>,
            notify: impl Fn(&Notification) + Send + Sync + 'static,
        ) -> Self {
            let task = rt::StoppedOnDrop::spawn(|stop| async move {
                run(&core, &stop, LATEST, FIRST_LOOK, &notify).await;
            });
            Self { _task: task }
        }
    }

    async fn run(
        core: &Core,
        stop: &CancellationToken,
        url: &str,
        first_look: Duration,
        notify: &(impl Fn(&Notification) + Sync),
    ) {
        if !cpu_supported() {
            keylog::log(
                "update",
                "this CPU lacks the crypto instructions TLS needs here: no update check",
            );
            return;
        }
        let client = match client() {
            Ok(client) => client,
            Err(error) => {
                keylog::log(
                    "update",
                    &format!("no HTTP client, no update check: {error}"),
                );
                return;
            }
        };
        let mut wait = first_look;
        loop {
            tokio::select! {
                () = stop.cancelled() => return,
                () = tokio::time::sleep(wait) => {}
            }
            wait = LOOK_EVERY;
            let setting = core.update_check();
            let now = now_secs();
            if setting == UpdateCheck::Off || !due(last_check(core.state_dir()), now) {
                continue;
            }
            let latest = tokio::select! {
                () = stop.cancelled() => return,
                latest = latest(&client, url) => latest,
            };
            match latest {
                // Tried again at the next look: a phone often has no network.
                Err(error) => keylog::log("update", &format!("check failed: {error}")),
                Ok(latest) => {
                    save_last_check(core.state_dir(), now);
                    let installed = Version::installed();
                    keylog::log("update", &format!("latest {latest}, installed {installed}"));
                    // Read again: the user may have skipped it meanwhile.
                    if core.update_check().notifies(installed, latest) {
                        notify(&Notification::UpdateAvailable {
                            version: latest.to_string(),
                            url: release_page(latest),
                        });
                    }
                }
            }
        }
    }

    /// Whether graviola, the TLS crypto, runs on this CPU: it asserts its
    /// CPU features at first use, and a panic would end the app (`panic =
    /// "abort"`). Its documented requirements; any other architecture has
    /// none of its code.
    fn cpu_supported() -> bool {
        #[cfg(target_arch = "aarch64")]
        {
            std::arch::is_aarch64_feature_detected!("neon")
                && std::arch::is_aarch64_feature_detected!("aes")
                && std::arch::is_aarch64_feature_detected!("pmull")
                && std::arch::is_aarch64_feature_detected!("sha2")
        }
        #[cfg(target_arch = "x86_64")]
        {
            std::arch::is_x86_feature_detected!("aes")
                && std::arch::is_x86_feature_detected!("ssse3")
                && std::arch::is_x86_feature_detected!("avx")
                && std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("adx")
                && std::arch::is_x86_feature_detected!("bmi2")
                && std::arch::is_x86_feature_detected!("pclmulqdq")
        }
        #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
        {
            false
        }
    }

    /// Only once [`cpu_supported`] said yes.
    fn client() -> Result<reqwest::Client, reqwest::Error> {
        // TLS crypto in Rust and assembly (graviola, by rustls' author): no
        // C compiler for the phone's build, post-quantum key exchange
        // included. Already installed by an earlier client: fine.
        let _ = rustls_graviola::default_provider().install_default();
        reqwest::Client::builder()
            // GitHub refuses requests without one.
            .user_agent(concat!("ElectricEel/", env!("CARGO_PKG_VERSION")))
            .timeout(TIMEOUT)
            .build()
    }

    async fn latest(client: &reqwest::Client, url: &str) -> Result<Version, CheckError> {
        let body = client
            .get(url)
            .header("Accept", "application/vnd.github+json")
            .send()
            .await?
            .error_for_status()?
            .bytes()
            .await?;
        parse_latest(&body)
    }

    fn now_secs() -> u64 {
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs())
    }

    fn last_check(dir: &Path) -> Option<u64> {
        std::fs::read_to_string(dir.join(LAST_CHECK_FILE))
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    fn save_last_check(dir: &Path, now: u64) {
        if let Err(error) = std::fs::write(dir.join(LAST_CHECK_FILE), format!("{now}\n")) {
            keylog::log("update", &format!("last check time not saved: {error}"));
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::sync::Mutex;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        /// Serves `body` once, with `status`, on a local port; `served`
        /// fires once the answer is sent.
        async fn serve_once(status: &'static str, body: &'static str) -> String {
            serve_once_then(status, body, tokio::sync::oneshot::channel().0).await
        }

        async fn serve_once_then(
            status: &'static str,
            body: &'static str,
            served: tokio::sync::oneshot::Sender<()>,
        ) -> String {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap();
            tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = vec![0; 4096];
                let _ = stream.read(&mut request).await.unwrap();
                let answer = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(answer.as_bytes()).await.unwrap();
                drop(stream);
                let _ = served.send(());
            });
            format!("http://{address}/releases/latest")
        }

        fn core(dir: &Path) -> Core {
            Core::new(dir, None).unwrap()
        }

        async fn run_once(core: &Core, url: &str) -> Vec<String> {
            let seen = Mutex::new(Vec::new());
            let stop = CancellationToken::new();
            let notify = |notification: &Notification| {
                if let Notification::UpdateAvailable { version, url } = notification {
                    seen.lock().unwrap().push(format!("{version} {url}"));
                }
            };
            // One look: stopped once the first one is over.
            tokio::select! {
                () = run(core, &stop, url, Duration::ZERO, &notify) => {}
                () = async {
                    while last_check(core.state_dir()).is_none() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                } => {}
                () = tokio::time::sleep(Duration::from_secs(10)) => panic!("no check"),
            }
            stop.cancel();
            seen.into_inner().unwrap()
        }

        #[cfg_attr(miri, ignore = "needs the network stack")]
        #[test]
        fn a_newer_release_is_notified_and_the_check_saved() {
            let dir = tempfile::tempdir().unwrap();
            let core = core(dir.path());
            let seen = rt::test_block_on(async {
                let url = serve_once("200 OK", r#"{"tag_name":"v999.0.0","name":"x"}"#).await;
                run_once(&core, &url).await
            });
            assert_eq!(
                seen,
                ["999.0.0 https://github.com/nappa85/ElectricEel/releases/tag/v999.0.0"]
            );
            assert!(last_check(dir.path()).is_some_and(|last| !due(Some(last), now_secs())));
        }

        #[cfg_attr(miri, ignore = "needs the network stack")]
        #[test]
        fn the_installed_release_is_not_notified() {
            let dir = tempfile::tempdir().unwrap();
            let core = core(dir.path());
            let body: &'static str = Box::leak(
                format!(r#"{{"tag_name":"v{}"}}"#, Version::installed()).into_boxed_str(),
            );
            let seen = rt::test_block_on(async {
                let url = serve_once("200 OK", body).await;
                run_once(&core, &url).await
            });
            assert_eq!(seen, Vec::<String>::new());
        }

        /// The real endpoint, over TLS checked against the system's
        /// certificates. By hand, with `ELECTRICEEL_TEST_GITHUB=1`: CI runs
        /// ignored tests, and its shared addresses hit GitHub's rate limit.
        #[ignore = "asks GitHub: run by hand"]
        #[test]
        fn github_answers_with_a_release() {
            if std::env::var_os("ELECTRICEEL_TEST_GITHUB").is_none() {
                eprintln!("skipped: set ELECTRICEEL_TEST_GITHUB=1 to ask GitHub");
                return;
            }
            let latest = rt::test_block_on(async { latest(&client().unwrap(), LATEST).await });
            assert!(latest.unwrap() >= "0.6.0".parse().unwrap());
        }

        /// A failed check is not saved: it is tried again at the next look.
        #[cfg_attr(miri, ignore = "needs the network stack")]
        #[test]
        fn a_failed_check_is_not_saved() {
            let dir = tempfile::tempdir().unwrap();
            let core = core(dir.path());
            rt::test_block_on(async {
                let (served, answered) = tokio::sync::oneshot::channel();
                let url = serve_once_then("503 Service Unavailable", "{}", served).await;
                let stop = CancellationToken::new();
                let notify = |_: &Notification| panic!("notified after a failure");
                let check = run(&core, &stop, &url, Duration::ZERO, &notify);
                tokio::pin!(check);
                // Answered: the check then fails and goes back to waiting
                // for its next look, which these polls give it time to reach.
                tokio::select! {
                    () = &mut check => unreachable!(),
                    _ = answered => {}
                }
                tokio::select! {
                    () = &mut check => unreachable!(),
                    () = tokio::time::sleep(Duration::from_millis(200)) => {}
                }
            });
            assert_eq!(last_check(dir.path()), None);
        }

        /// Off, nothing is asked: no request is made at all.
        #[cfg_attr(miri, ignore = "needs the network stack")]
        #[test]
        fn off_asks_nothing() {
            let dir = tempfile::tempdir().unwrap();
            let core = core(dir.path());
            core.set_update_check(UpdateCheck::Off).unwrap();
            rt::test_block_on(async {
                let stop = CancellationToken::new();
                // Nothing listens there: a request would fail and be logged,
                // but the check must not even look at the time.
                tokio::select! {
                    () = run(&core, &stop, "http://127.0.0.1:9/", Duration::ZERO, &|_: &Notification| {
                        panic!("notified while off")
                    }) => {}
                    () = tokio::time::sleep(Duration::from_millis(200)) => {}
                }
            });
            assert_eq!(last_check(dir.path()), None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(text: &str) -> Version {
        text.parse().unwrap()
    }

    #[test]
    fn versions_parse_from_tags_and_compare_numerically() {
        assert_eq!(v("v0.6.0").to_string(), "0.6.0");
        assert_eq!(v("1.2.3").to_string(), "1.2.3");
        assert!(v("0.10.0") > v("0.9.9"));
        assert!(v("1.0.0") > v("0.99.99"));
        for bad in [
            "",
            "v",
            "0.6",
            "0.6.0.1",
            "0.6.x",
            "v0.7.0-beta",
            "+1.0.0",
            "0.+6.0",
            " 0.6.0",
        ] {
            assert!(bad.parse::<Version>().is_err(), "{bad:?}");
        }
        // The crate's own parses.
        let _ = Version::installed();
    }

    #[test]
    fn only_a_newer_release_not_skipped_notifies() {
        let installed = v("0.6.0");
        let on = UpdateCheck::default();
        assert!(on.notifies(installed, v("0.6.1")));
        assert!(!on.notifies(installed, v("0.6.0")));
        assert!(!on.notifies(installed, v("0.5.9")));
        assert!(!UpdateCheck::Off.notifies(installed, v("9.0.0")));
        let skipping = UpdateCheck::On {
            skip: Some(v("0.7.0")),
        };
        assert!(!skipping.notifies(installed, v("0.7.0")));
        assert!(skipping.notifies(installed, v("0.7.1")));
    }

    #[test]
    fn a_check_is_due_after_a_day_or_a_clock_set_back() {
        assert!(due(None, 0));
        assert!(!due(Some(1_000), 1_000 + DAY_SECS - 1));
        assert!(due(Some(1_000), 1_000 + DAY_SECS));
        assert!(due(Some(1_000), 999));
    }

    #[test]
    fn the_setting_reads_and_writes_as_json() {
        let json = |check: &UpdateCheck| serde_json::to_string(check).unwrap();
        assert_eq!(json(&UpdateCheck::Off), r#"{"mode":"off"}"#);
        assert_eq!(json(&UpdateCheck::default()), r#"{"mode":"on"}"#);
        let skipping = UpdateCheck::On {
            skip: Some(v("0.7.0")),
        };
        assert_eq!(json(&skipping), r#"{"mode":"on","skip":"0.7.0"}"#);
        for check in [UpdateCheck::Off, UpdateCheck::default(), skipping] {
            assert_eq!(
                serde_json::from_str::<UpdateCheck>(&json(&check)).unwrap(),
                check
            );
        }
        assert!(serde_json::from_str::<UpdateCheck>(r#"{"mode":"on","skip":"x"}"#).is_err());
    }

    #[test]
    fn the_latest_release_is_read_from_githubs_answer() {
        assert_eq!(
            parse_latest(br#"{"tag_name":"v0.7.0","html_url":"https://x"}"#).unwrap(),
            v("0.7.0")
        );
        assert!(parse_latest(br#"{"tag_name":"nightly"}"#).is_err());
        assert!(parse_latest(b"<html>").is_err());
    }

    #[test]
    fn the_release_page_is_the_projects() {
        assert_eq!(
            release_page(v("0.7.0")),
            "https://github.com/nappa85/ElectricEel/releases/tag/v0.7.0"
        );
    }
}
