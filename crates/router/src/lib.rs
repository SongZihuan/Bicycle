//! PC-side control plane for Bicycle.
//!
//! Layering (see `docs/architecture.md`):
//!
//! - [`control`]: pairing & API keys (`access`), model catalog/downloads (`models`),
//!   discovery, registry, worker links and scheduling (`nodes`).
//! - [`inference`]: model placement, generation streaming, embeddings and routing policy.
//! - [`conversations`]: durable chat history and turn services.
//! - [`kb`]: document chunk storage, vector retrieval and RAG services.
//! - [`agent`]: router-side tool loop, MCP client and tool audit trail.
//! - [`api`]: HTTP transport adapters (`/v1`, `/control`, model file server).
//!
//! [`http`] preserves the historical `http::{AppState, build_router}` path used
//! by the desktop shell and integration tests.

pub mod agent;
pub mod api;
pub mod config;
pub mod control;
pub mod conversations;
pub mod db;
pub mod http;
pub mod inference;
pub mod kb;
pub mod state;

pub mod logging;
pub mod logos;
pub mod private_file;
pub mod server;
