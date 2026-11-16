//! Usage time-window and timezone projection.
//!
//! The calendar rule lives in the shared kernel SDK so the native accounting
//! engine and the WebAssembly kernel answer `window.project` identically; this
//! module is the accounting engine's stable import path for it.

pub use metera_sdk::window::{TimezoneTransition, UsageWindow};
