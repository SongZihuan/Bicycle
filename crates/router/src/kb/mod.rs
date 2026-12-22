//! Knowledge base domain: chunk storage, vector retrieval and RAG orchestration.

pub mod chunk;
pub mod score;
pub mod service;
pub mod store;

pub use chunk::*;
pub use score::*;
pub use store::*;
