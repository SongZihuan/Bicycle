//! PC-side control plane for Bicycle.
//!
//! Responsibilities (see `docs/architecture.md` §5.1):
//!
//! - own the model repository (PC is the single source of truth),
//! - keep the device registry of paired phones,
//! - serve model files to phones over the LAN,
//! - expose an OpenAI-compatible API to local clients,
//! - schedule requests onto phone workers (V2).

pub mod api_keys;
pub mod api_keys_api;
pub mod chat;
pub mod config;
pub mod conversations_api;
pub mod discovery;
pub mod downloader;
pub mod http;
pub mod local_worker;
pub mod logging;
pub mod pairing;
pub mod registry;
pub mod repo;
pub mod scheduler;
pub mod server;
pub mod session;
pub mod session_api;
pub mod ui_api;
pub mod worker_link;
