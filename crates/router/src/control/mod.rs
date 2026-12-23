//! PC control plane domain (no HTTP handlers live here).
//!
//! Split by sub-domain; always import from the canonical nested paths:
//! - [`access`]: pairing identity/tokens and API keys.
//! - [`models`]: model catalog repository (`models::repo`), catalog files
//!   (`models::catalog`) and downloads (`models::downloader`).
//! - [`nodes`]: discovery, device registry, worker links and scheduling.

pub mod access;
pub mod models;
pub mod nodes;
