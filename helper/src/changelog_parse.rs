//! Reads the RPM spec's `%changelog`, and versions. Shared, through
//! `#[path]`, by `build.rs`, which parses the spec and builds the finished
//! entries into the core (`changelog.rs`); the library reads versions with
//! it (`update::Version`), its tests the spec. Nothing but the standard
//! library.

/// One version's entry, as the spec has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// `0.8.0`, without the RPM release.
    pub version: String,
    /// `2026-12-27`, for the UI to show in the user's locale.
    pub date: String,
    pub changes: Vec<String>,
}

/// `0.8.0` as its numbers, if it is `major.minor.patch`: digits only
/// (`u32`'s own parse takes `+1`), nothing around them.
pub fn version_numbers(version: &str) -> Option<(u32, u32, u32)> {
    let mut parts = version.split('.').map(|part| {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        part.parse::<u32>().ok()
    });
    let numbers = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(numbers)
}

/// The spec's `Sun Dec 27 2026` as `2026-12-27`.
pub fn iso_date(weekday_month_day_year: &str) -> Option<String> {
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
/// indented lines continuing a change. The packager is not kept. A header
/// not read is an error: skipped, its changes would land under the entry
/// before; so is any other line read as none of these (a change written
/// `-Fix`, one before any header, a continuation before any change):
/// skipped, it would vanish from the changelog shown.
pub fn parse(spec: &str) -> Result<Vec<Entry>, String> {
    let mut entries: Vec<Entry> = Vec::new();
    let Some((_, log)) = spec.split_once("\n%changelog\n") else {
        return Ok(entries);
    };
    for line in log.lines() {
        if let Some(header) = line.strip_prefix("* ") {
            let Some((dated, release)) = header.rsplit_once(" - ") else {
                return Err(format!(
                    "%changelog header without \" - <version>-<release>\": {line:?}"
                ));
            };
            let version = release.split('-').next().unwrap_or_default().trim();
            let date = dated
                .split_whitespace()
                .take(4)
                .collect::<Vec<_>>()
                .join(" ");
            entries.push(Entry {
                version: version.to_string(),
                date: iso_date(&date).unwrap_or_default(),
                changes: Vec::new(),
            });
        } else if let Some(change) = line.strip_prefix("- ") {
            let entry = entries
                .last_mut()
                .ok_or_else(|| format!("%changelog change before any header: {line:?}"))?;
            entry.changes.push(change.trim().to_string());
        } else if line.trim().is_empty() {
        } else if line.starts_with(char::is_whitespace) {
            let change = entries
                .last_mut()
                .and_then(|e| e.changes.last_mut())
                .ok_or_else(|| format!("%changelog continuation before any change: {line:?}"))?;
            change.push(' ');
            change.push_str(line.trim());
        } else {
            return Err(format!("%changelog line not read: {line:?}"));
        }
    }
    Ok(entries)
}
