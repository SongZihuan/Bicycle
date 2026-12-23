//! PC-side control plane for Bicycle.
//!
//! Layering (see `docs/architecture.md`):
//!
//! - [`control`]: pairing & API keys (`access`), model catalog/downloads (`models`),
//!   discovery, registry, worker links and scheduling (`nodes`).
//! - [`inference`]: model placement, generation streaming, embeddings and routing policy.
//! - [`conversations`]: durable chat history and turn services.
//! - [`bicycle_kb`] (external crate): document chunk storage, vector retrieval and RAG services.
//! - [`workspace`]: sandboxed file access shared with `bicycle-llm`.
//! - [`api`]: HTTP transport adapters (`/v1`, `/control`, model file server).
//!
//! Unit tests live next to the code they test in `#[cfg(test)]` modules; `tests/`
//! only holds end-to-end and cross-module integration tests.
//!
//! [`http`] preserves the historical `http::{AppState, build_router}` path used
//! by the desktop shell and integration tests.

pub mod api;
pub mod config;
pub mod control;
pub mod conversations;
pub(crate) mod db;
pub mod http;
pub mod inference;
pub mod logging;
pub(crate) mod logos;
pub(crate) mod private_file;
pub mod server;
pub mod state;
pub mod workspace;
