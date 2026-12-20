//! Platform-independent phone worker logic.
//!
//! Everything here runs and is tested on the desktop; Android-specific
//! pieces (foreground service, JNI, `:llm` process) live in `android/` and
//! a thin platform crate.

pub mod engine;
pub mod lifecycle;
pub mod runner;
pub mod session;
pub mod store;
pub mod switch;
pub mod sync;
mod sync_hash;
