//! Standalone knowledge base domain for Bicycle: document chunking, SQLite
//! chunk/vector storage with hybrid vector + BM25 retrieval, and RAG query
//! orchestration with citations.
//!
//! The crate never talks to a worker or an HTTP server directly. Model
//! operations (model catalog lookup, `"auto"` routing, embeddings and chat
//! generation) go through the [`KbHost`](service::KbHost) trait, which an
//! embedder (such as `bicycle-router`) implements against its own runtime.

pub mod chunk;
mod db;
pub(crate) mod score;
pub mod service;
pub mod store;

pub use chunk::{DEFAULT_CHUNK_CHARS, DEFAULT_CHUNK_OVERLAP, chunk_text};
pub(crate) use score::normalize;
pub use store::{
    DB_FILE, DEFAULT_TOP_K, KbChunk, KbChunkHit, KbCollection, KbDocument, KbError, KbStore,
    MAX_TOP_K,
};
