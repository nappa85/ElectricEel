#[path = "src/changelog_parse.rs"]
mod changelog_parse;

// Regenerates the C header for the app-facing ABI in `ffi.rs` whenever the
// crate is built. The header is consumed by app/src/teslaclient.cpp (via the
// include path wired in app/harbour-electric-eel.pro). cbindgen runs on the
// host (it's parse-only); only the resulting header is used by the target
// cross-compile.
fn main() {
    let crate_dir = std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR set by cargo");
    let out = std::path::Path::new(&crate_dir).join("electriceelcore.h");
    cbindgen::Builder::new()
        .with_crate(crate_dir)
        .with_config(cbindgen::Config {
            language: cbindgen::Language::C,
            export: cbindgen::ExportConfig {
                exclude: vec![
                    "electric_eel_ui_prepare".into(),
                    "electric_eel_ui_run".into(),
                    "electric_eel_ui_cleanup".into(),
                    "electric_eel_vault_load".into(),
                    "electric_eel_vault_store".into(),
                    "electric_eel_vault_delete".into(),
                    "electric_eel_vault_free".into(),
                    "electric_eel_vault_free_error".into(),
                ],
                ..Default::default()
            },
            ..Default::default()
        })
        .generate()
        .expect("cbindgen should generate the union header")
        .write_to_file(out);
    // cbindgen parses the whole crate (module tree from lib.rs, #[repr(C)]
    // types in any module), so any source change can alter the header.
    // A directory path makes cargo rerun when anything under src/ changes.
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=Cargo.toml");
    changelog();
}

// "What's new" (`src/changelog.rs`): the RPM spec's `%changelog`, parsed
// here (`src/changelog_parse.rs`) and built in as finished entries: nothing
// is parsed or made at run time. The packager's name and email are not
// kept. A changelog the app could not show, or without this version's
// entry first, fails the build.
fn changelog() {
    use std::fmt::Write;
    let spec_path = "../app/rpm/harbour-electric-eel.spec";
    println!("cargo:rerun-if-changed={spec_path}");
    let spec = std::fs::read_to_string(spec_path).expect("the RPM spec is readable");
    let entries = changelog_parse::parse(&spec).unwrap_or_else(|error| panic!("{error}"));
    assert!(!entries.is_empty(), "the RPM spec has no %changelog");
    let current = std::env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION set by cargo");
    assert_eq!(
        entries[0].version, current,
        "the RPM spec's newest %changelog entry is not this version's: add it"
    );
    let numbers = |version: &str| {
        changelog_parse::version_numbers(version)
            .unwrap_or_else(|| panic!("%changelog version {version:?} is not major.minor.patch"))
    };
    let mut out = String::from("pub(crate) static RELEASES: &[Release] = &[\n");
    for entry in &entries {
        let (major, minor, patch) = numbers(&entry.version);
        assert_eq!(
            entry.date.len(),
            10,
            "%changelog {}: its date was not read",
            entry.version
        );
        assert!(
            !entry.changes.is_empty(),
            "%changelog {}: no changes",
            entry.version
        );
        let _ = writeln!(
            out,
            "    Release {{ version: {:?}, number: Version::new({major}, {minor}, {patch}), date: {:?}, changes: &{:?} }},",
            entry.version, entry.date, entry.changes
        );
    }
    out.push_str("];\n");
    let (major, minor, patch) = numbers(&current);
    let _ = writeln!(
        out,
        "pub(crate) const CURRENT: Version = Version::new({major}, {minor}, {patch});"
    );
    let target = std::path::Path::new(&std::env::var("OUT_DIR").expect("OUT_DIR set by cargo"))
        .join("changelog.rs");
    std::fs::write(target, out).expect("OUT_DIR is writable");
}
