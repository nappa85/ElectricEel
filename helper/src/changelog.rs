//! What changed in each version, for "What's new": the RPM spec's
//! `%changelog`, built into the core, so the one changelog written is the
//! one shown (the release job checks its newest entry is this version's).
//!
//! The app shows the versions the user has not seen once, when it is first
//! opened after an update (`Config::seen_version`), and all of them from
//! Settings. The changelog is in English: it is written once per release.

use serde::Serialize;

const SPEC: &str = include_str!("../../app/rpm/harbour-electric-eel.spec");

/// One version's entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Release {
    /// `0.8.0`, without the RPM release.
    pub(crate) version: String,
    /// `2026-12-27`, for the UI to show in the user's locale.
    pub(crate) date: String,
    pub(crate) changes: Vec<String>,
}

/// `major.minor.patch`, for ordering.
fn triple(version: &str) -> Option<(u32, u32, u32)> {
    let mut parts = version.trim().split('.').map(|p| p.parse::<u32>().ok());
    let triple = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(triple)
}

/// The spec's `Sun Dec 27 2026` as `2026-12-27`.
fn iso_date(weekday_month_day_year: &str) -> Option<String> {
    let mut words = weekday_month_day_year.split_whitespace().skip(1);
    let name = words.next()?;
    let month = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ]
    .iter()
    .position(|m| *m == name)?
        + 1;
    let day: u32 = words.next()?.parse().ok()?;
    let year: u32 = words.next()?.parse().ok()?;
    Some(format!("{year:04}-{month:02}-{day:02}"))
}

/// The entries of a spec's `%changelog`, newest first as written:
/// `* <date> <packager> - <version>-<release>` headers, `- ` changes, and
/// indented lines continuing a change. The packager is not kept.
fn parse(spec: &str) -> Vec<Release> {
    let mut releases: Vec<Release> = Vec::new();
    let Some((_, log)) = spec.split_once("\n%changelog\n") else {
        return releases;
    };
    for line in log.lines() {
        if let Some(header) = line.strip_prefix("* ") {
            let Some((dated, release)) = header.rsplit_once(" - ") else {
                continue;
            };
            let version = release.split('-').next().unwrap_or_default().trim();
            let date = dated
                .split_whitespace()
                .take(4)
                .collect::<Vec<_>>()
                .join(" ");
            releases.push(Release {
                version: version.to_string(),
                date: iso_date(&date).unwrap_or_default(),
                changes: Vec::new(),
            });
        } else if let Some(change) = line.strip_prefix("- ") {
            if let Some(release) = releases.last_mut() {
                release.changes.push(change.trim().to_string());
            }
        } else if line.starts_with(char::is_whitespace) && !line.trim().is_empty() {
            if let Some(change) = releases.last_mut().and_then(|r| r.changes.last_mut()) {
                change.push(' ');
                change.push_str(line.trim());
            }
        }
    }
    releases
}

/// Every version's entry, newest first.
pub(crate) fn releases() -> Vec<Release> {
    parse(SPEC)
}

/// The entries the user has not seen, newest first: those after `seen` up to
/// this version. An unknown `seen` (a config from before "What's new")
/// shows this version's only.
pub(crate) fn unseen(seen: &str) -> Vec<Release> {
    unseen_in(releases(), seen, env!("CARGO_PKG_VERSION"))
}

fn unseen_in(releases: Vec<Release>, seen: &str, current: &str) -> Vec<Release> {
    let Some(current) = triple(current) else {
        return Vec::new();
    };
    let seen = triple(seen);
    releases
        .into_iter()
        .filter(|release| {
            triple(&release.version).is_some_and(|version| {
                version <= current && seen.map_or(version == current, |seen| version > seen)
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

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
                version: "0.8.0".into(),
                date: "2026-12-27".into(),
                changes: vec!["Control the car out of range".into(), "Name keys".into()],
            }
        );
        assert_eq!(releases.len(), 3);
        // The packager is not shown.
        assert!(!format!("{releases:?}").contains("example.com"));
    }

    /// The shipped spec: its newest entry is this version's, and every
    /// entry is readable.
    #[test]
    fn the_shipped_changelog_is_this_versions() {
        let releases = releases();
        assert_eq!(releases[0].version, env!("CARGO_PKG_VERSION"));
        for release in &releases {
            assert!(triple(&release.version).is_some(), "{release:?}");
            assert_eq!(release.date.len(), 10, "{release:?}");
            assert!(!release.changes.is_empty(), "{release:?}");
        }
    }

    #[test]
    fn what_is_new_is_what_came_after_the_seen_version() {
        let versions = |seen: &str, current: &str| -> Vec<String> {
            unseen_in(parse(SAMPLE), seen, current)
                .into_iter()
                .map(|r| r.version)
                .collect()
        };
        assert_eq!(versions("0.7.0", "0.8.0"), ["0.8.0", "0.7.1"]);
        assert_eq!(versions("0.7.1", "0.8.0"), ["0.8.0"]);
        assert_eq!(versions("0.8.0", "0.8.0"), Vec::<String>::new());
        // From before "What's new": this version's only.
        assert_eq!(versions("", "0.8.0"), ["0.8.0"]);
        // A downgrade shows nothing newer than what runs.
        assert_eq!(versions("0.8.0", "0.7.1"), Vec::<String>::new());
    }
}
