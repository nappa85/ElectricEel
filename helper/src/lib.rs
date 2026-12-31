//! In-process control core for harbour-electric-eel (see `docs/architecture.md`).
//!
//! Built as a staticlib linked into the app. With `app-entry` it provides the
//! Rust application entrypoint: Rust owns the async runtime and all its tasks,
//! while Qt only submits actions and renders notifications through the small
//! C ABI in `ffi.rs`. The rlib form exists for the crate's own tests.

// Without `app-entry` nothing in the crate constructs the core (only tests
// and the C ABI exist), so most items have no non-test caller there.
#![cfg_attr(not(feature = "app-entry"), allow(dead_code))]

mod backoff;
mod ble;
// Shared with `build.rs` (through `#[path]`): the library reads versions
// with it, its tests the spec.
#[cfg_attr(not(test), allow(dead_code))]
mod changelog_parse;
mod clock;
pub mod commands;
pub mod config;
pub mod core;
mod cover_action;
pub mod error;
pub mod ffi;
mod framing;
mod ids;
pub mod keylog;
mod keys;
mod lifecycle;
mod phone_key;
mod protocol_client;
mod protocol_commands;
mod rt;
pub mod share;
mod sync;
pub mod tesla_ble;
mod update;
mod vault;

#[cfg(feature = "runtime")]
mod appkey;
#[cfg(feature = "runtime")]
mod automagic;
#[cfg(feature = "runtime")]
mod bluez;
#[cfg(feature = "runtime")]
mod changelog;
#[cfg(feature = "runtime")]
mod cpukeepalive;
#[cfg(feature = "runtime")]
mod dbus;
#[cfg(feature = "runtime")]
mod fleet;
#[cfg(feature = "runtime")]
mod ha;
#[cfg(feature = "runtime")]
mod http;
#[cfg(feature = "runtime")]
mod notification;
#[cfg(feature = "runtime")]
mod reply;
#[cfg(feature = "runtime")]
pub mod runtime;
#[cfg(feature = "runtime")]
mod suspendlog;
#[cfg(feature = "runtime")]
mod unlock;

#[cfg(all(feature = "app-entry", not(test)))]
mod app;
#[cfg(any(feature = "app-entry", test))]
mod crashlog;

#[cfg(all(test, feature = "runtime"))]
mod test_server;
