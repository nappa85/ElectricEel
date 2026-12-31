//! What changed in each version, for "What's new": the RPM spec's
//! `%changelog`, built into the core, so the one changelog written is the
//! one shown (the release job checks its newest entry is this version's).
//!
//! The app shows the versions the user has not seen once, when it is first
//! opened after an update (`Config::seen_version`), and all of them from
//! Settings. The changelog is in English: it is written once per release.

use serde::Serialize;

use crate::update::Version;

/// One version's entry, built in finished (`build.rs`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Release {
    /// `0.8.0`, without the RPM release.
    pub(crate) version: &'static str,
    /// `version`, for ordering.
    #[serde(skip)]
    pub(crate) number: Version,
    /// `2026-12-27`, for the UI to show in the user's locale.
    pub(crate) date: &'static str,
    pub(crate) changes: &'static [&'static str],
}

/// The spec's `%changelog`, newest first (`RELEASES`), and this version
/// (`CURRENT`): written by `build.rs`.
mod built {
    use super::{Release, Version};
    include!(concat!(env!("OUT_DIR"), "/changelog.rs"));
}

/// Every version's entry, newest first.
pub(crate) fn releases() -> Vec<Release> {
    built::RELEASES.to_vec()
}

/// The entries the user has not seen, newest first: those after `seen` up to
/// this version. An unknown `seen` (a config from before "What's new")
/// shows this version's only.
pub(crate) fn unseen(seen: &str) -> Vec<Release> {
    unseen_in(built::RELEASES, seen, built::CURRENT)
        .copied()
        .collect()
}

/// Whether there is any: checked at each configuration load, without a copy.
pub(crate) fn any_unseen(seen: &str) -> bool {
    unseen_in(built::RELEASES, seen, built::CURRENT)
        .next()
        .is_some()
}

fn unseen_in<'a>(
    releases: &'a [Release],
    seen: &str,
    current: Version,
) -> impl Iterator<Item = &'a Release> {
    // The one thing read at run time: the version the user saw last, from
    // the configuration.
    let seen = seen.trim().parse::<Version>().ok();
    releases.iter().filter(move |release| {
        release.number <= current
            && seen.map_or(release.number == current, |seen| release.number > seen)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The parser `build.rs` runs, on a spec of the tests', as the
    /// entries it writes (leaked: built-in ones are static).
    fn parse(spec: &str) -> Vec<Release> {
        let leak = |text: String| -> &'static str { Box::leak(text.into_boxed_str()) };
        crate::changelog_parse::parse(spec)
            .unwrap()
            .into_iter()
            .map(|entry| {
                let (major, minor, patch) =
                    crate::changelog_parse::version_numbers(&entry.version).unwrap();
                Release {
                    number: Version::new(major, minor, patch),
                    version: leak(entry.version),
                    date: leak(entry.date),
                    changes: Box::leak(
                        entry
                            .changes
                            .into_iter()
                            .map(leak)
                            .collect::<Vec<_>>()
                            .into_boxed_slice(),
                    ),
                }
            })
            .collect()
    }

    const SAMPLE: &str = "Name: x\n\n%files\n/usr/bin/x\n\n%changelog\n\
        * Sun Dec 27 2026 Someone <someone@example.com> - 0.8.0-1\n\
        - Control the car\n  out of range\n\
        - Name keys\n\
        * Sat Dec 26 2026 Someone <someone@example.com> - 0.7.1-1\n\
        - Fix the first request\n\
        * Fri Dec 25 2026 Someone <someone@example.com> - 0.7.0-1\n\
        - Notify about updates\n";

    #[test]
    fn the_spec_changelog_is_read() {
        let releases = parse(SAMPLE);
        assert_eq!(
            releases[0],
            Release {
                version: "0.8.0",
                number: Version::new(0, 8, 0),
                date: "2026-12-27",
                changes: &["Control the car out of range", "Name keys"],
            }
        );
        assert_eq!(releases.len(), 3);
        // The packager is not shown.
        assert!(!format!("{releases:?}").contains("example.com"));
    }

    /// A header not read fails, rather than its changes landing under the
    /// entry before (the build stops on it: `build.rs`).
    #[test]
    fn a_header_not_read_is_an_error() {
        let spec = SAMPLE.replace(" - 0.7.1-1", " 0.7.1-1");
        let error = crate::changelog_parse::parse(&spec).unwrap_err();
        assert!(error.contains("0.7.1-1"), "{error}");
    }

    /// A line read as none of the changelog's (a change written `-Fix`,
    /// `+ Fix`, a change before any header, a continuation before any
    /// change) fails too, rather than vanish from the changelog shown.
    #[test]
    fn a_line_not_read_is_an_error() {
        for (from, to) in [
            ("- Name keys", "-Name keys"),
            ("- Name keys", "+ Name keys"),
            ("%changelog\n", "%changelog\n- Before any\n"),
            ("%changelog\n", "%changelog\n  before any\n"),
        ] {
            let spec = SAMPLE.replacen(from, to, 1);
            assert_ne!(spec, SAMPLE, "{to}");
            let error = crate::changelog_parse::parse(&spec);
            assert!(error.is_err(), "{to:?} dropped: {error:?}");
        }
        // A continuation of the header's entry, before its changes.
        let spec = SAMPLE.replacen("- Fix the first request", "  Fix the first request", 1);
        assert!(crate::changelog_parse::parse(&spec).is_err());
    }

    /// Built in finished, without the packager: no name or email in the
    /// binary, only versions, dates and changes; this version's first (the
    /// build checks it, and every entry: `build.rs`).
    #[test]
    fn the_built_in_changelog_names_no_packager() {
        for release in built::RELEASES {
            assert!(
                !release.version.contains('<') && !release.date.contains('<'),
                "{release:?}"
            );
        }
        assert_eq!(built::RELEASES[0].version, env!("CARGO_PKG_VERSION"));
        assert_eq!(built::CURRENT, Version::installed());
    }

    #[test]
    fn what_is_new_is_what_came_after_the_seen_version() {
        let releases = parse(SAMPLE);
        let versions = |seen: &str, current: &str| -> Vec<&'static str> {
            unseen_in(&releases, seen, current.parse().unwrap())
                .map(|r| r.version)
                .collect()
        };
        assert_eq!(versions("0.7.0", "0.8.0"), ["0.8.0", "0.7.1"]);
        assert_eq!(versions("0.7.1", "0.8.0"), ["0.8.0"]);
        assert_eq!(versions("0.8.0", "0.8.0"), Vec::<&str>::new());
        // From before "What's new": this version's only.
        assert_eq!(versions("", "0.8.0"), ["0.8.0"]);
        // A downgrade shows nothing newer than what runs.
        assert_eq!(versions("0.8.0", "0.7.1"), Vec::<&str>::new());
    }
}
