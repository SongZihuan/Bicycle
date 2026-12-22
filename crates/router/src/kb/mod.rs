//! Knowledge base domain: chunk storage, vector retrieval and RAG orchestration.

pub mod chunk;
pub(crate) mod score;
pub mod service;
pub mod store;

pub use chunk::{DEFAULT_CHUNK_CHARS, DEFAULT_CHUNK_OVERLAP, chunk_text};
pub(crate) use score::normalize;
pub use store::{
    DB_FILE, DEFAULT_TOP_K, KbChunk, KbChunkHit, KbCollection, KbDocument, KbError, KbStore,
    MAX_TOP_K,
};
