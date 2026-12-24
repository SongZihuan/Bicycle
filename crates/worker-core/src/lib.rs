//! Platform-independent phone worker logic.
//!
//! Everything here runs and is tested on the desktop; Android-specific
//! pieces (foreground service, JNI, `:llm` process) live in `apps/android/` and
//! a thin platform crate.

pub mod engine;
pub mod lifecycle;
pub mod model_admin;
pub mod runner;
pub mod session;
pub mod status;
pub mod store;
pub mod switch;
pub mod sync;
pub mod sync_hash;
