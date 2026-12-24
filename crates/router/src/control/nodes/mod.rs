//! Worker node discovery, registry, connectivity and placement scheduling.

pub mod discovery;
#[cfg(feature = "local-embeddings")]
pub mod local_worker;
pub mod model_pull;
pub mod registry;
pub mod scheduler;
pub mod worker_link;
