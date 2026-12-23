//! PC control plane domain (no HTTP handlers live here).
//!
//! Split by sub-domain:
//! - [`access`]: pairing identity/tokens and API keys.
//! - [`models`]: model catalog repository and downloads.
//! - [`nodes`]: discovery, device registry, worker links and scheduling.
//!
//! Sub-modules are also re-exported at `control::<name>` for ergonomics.

pub mod access;
pub mod agents;
pub mod models;
pub mod nodes;

pub use access::{api_keys, pairing};
pub use agents::AgentStore;
pub use models::{downloader, repo};
#[cfg(feature = "local-worker")]
pub use nodes::local_worker;
pub use nodes::{discovery, model_pull, registry, scheduler, worker_link};
