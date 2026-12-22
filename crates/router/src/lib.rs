//! PC-side control plane for Bicycle.
//!
//! Responsibilities (see `docs/architecture.md` §5.1):
//!
//! - own the model repository (PC is the single source of truth),
//! - keep the device registry of paired phones,
//! - serve model files to phones over the LAN,
//! - expose an OpenAI-compatible API to local clients,
//! - schedule requests onto phone workers (V2).

pub mod agent;
pub mod anthropic_api;
pub mod api_keys;
pub mod api_keys_api;
pub mod audit;
pub mod chat;
pub mod completions_api;
pub mod config;
pub mod control_api;
pub mod conversations_api;
pub mod discovery;
pub mod downloader;
pub mod embeddings_api;
pub mod grammar;
pub mod http;
pub mod kb;
pub mod kb_api;
pub mod local_worker;
pub mod logging;
pub mod logos;
pub mod mcp;
pub mod pairing;
mod private_file;
pub mod registry;
pub mod repo;
pub mod responses_api;
pub mod routing;
pub mod scheduler;
pub mod server;
pub mod session;
pub mod session_api;
pub mod tools;
pub mod worker_link;
pub mod workspace;
pub mod workspace_api;
