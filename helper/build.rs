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
}
