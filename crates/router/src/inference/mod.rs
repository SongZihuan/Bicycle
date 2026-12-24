//! Model invocation domain: placement, generation pump, embeddings, small-model
//! routing and grammar constraints.

pub mod chat;
pub mod embeddings;
pub mod grammar;
pub mod kb;
pub mod metrics;
pub mod routing;
pub mod tool_stream;
pub mod tools;
pub mod upstream;

use std::sync::Arc;

use tokio::sync::Mutex as AsyncMutex;

use crate::{
    config::RouterConfig,
    control::{
        models::repo::ModelRepository, nodes::scheduler::Scheduler,
        nodes::worker_link::ConnectionManager,
    },
};

/// Dependencies needed to place and run model generations and embeddings.
/// Decouples model invocation from the HTTP-level `AppState` aggregate.
#[derive(Clone)]
pub struct InferenceContext {
    pub config: Arc<RouterConfig>,
    pub workers: ConnectionManager,
    pub scheduler: Arc<AsyncMutex<Scheduler>>,
    pub repo: Arc<ModelRepository>,
}
