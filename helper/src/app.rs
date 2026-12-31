//! Executable entrypoint supplied by the Rust static library. Qt provides
//! platform setup and a UI callback; Rust owns Core for the whole UI lifetime.
use std::ffi::{c_void, CStr};
use std::os::raw::{c_char, c_int};

use crate::core::Core;
use crate::protocol_client::ProtocolClient;
use crate::runtime::Runtime;

extern "C" {
    fn electric_eel_ui_prepare(argc: c_int, argv: *mut *mut c_char) -> *const c_char;
    fn electric_eel_ui_run(core: *mut c_void) -> c_int;
    fn electric_eel_ui_cleanup();
}

/// Run the application lifecycle from the executable's forwarding entrypoint.
///
/// # Safety
/// `arguments` must contain `argument_count` valid C argument strings and remain
/// live until this function returns, as required by Qt's application setup.
#[no_mangle]
pub unsafe extern "C" fn electric_eel_app_main(
    argument_count: c_int,
    arguments: *mut *mut c_char,
) -> c_int {
    // Qt resolves Sailjail's writable paths before we load persisted state.
    let state = unsafe { electric_eel_ui_prepare(argument_count, arguments) };
    if state.is_null() {
        unsafe { electric_eel_ui_cleanup() };
        return 1;
    }
    let state = unsafe { CStr::from_ptr(state) }
        .to_string_lossy()
        .into_owned();
    // The log directory is known now: from here on a bad end leaves a trace.
    let run = crate::crashlog::start();
    let session = ProtocolClient::new("/usr/share/harbour-electric-eel/lib/libteslable.so".into());
    // The key is read from Sailfish Secrets now, while the phone is unlocked
    // (the user just launched the app), and kept in memory from then on.
    let vault = std::sync::Arc::new(crate::vault::SailfishVault {
        name: crate::vault::PHONE_KEY,
    });
    let result = match Core::with_vault(state, Some(session), vault) {
        Ok(core) => {
            // A panic anywhere, from the runtime's first task on, stops the
            // app cleanly: the UI is told, quits, and the runtime shuts down
            // below.
            let stop = std::sync::Arc::new(crate::runtime::Stop::default());
            let asked = std::sync::Arc::clone(&stop);
            crate::crashlog::on_panic(move |why| asked.request(why));
            let mut runtime = Box::new(Runtime::new(core, stop));
            // Rust starts all work; Qt only submits actions and receives updates.
            let result = unsafe { electric_eel_ui_run(std::ptr::addr_of_mut!(*runtime).cast()) };
            drop(runtime); // Wait for Rust's tasks and executor, and cross the Go shutdown barrier.
            result
        }
        Err(error) => {
            eprintln!("ElectricEel: core initialization failed: {error}");
            1
        }
    };
    unsafe { electric_eel_ui_cleanup() };
    run.finish();
    result
}
