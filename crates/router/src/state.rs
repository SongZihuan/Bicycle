//! Shared router state (`AppState`), injected into HTTP handlers and domain services.

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use tokio::sync::Mutex as AsyncMutex;

use crate::{
    config::RouterConfig,
    control::access::api_keys::ApiKeyStore,
    control::access::pairing::PairingManager,
    control::models::downloader::DownloadManager,
    control::models::repo::ModelRepository,
    control::nodes::registry::DeviceRegistry,
    control::nodes::scheduler::Scheduler,
    control::nodes::worker_link::ConnectionManager,
    conversations::{service::ConversationContext, service::SessionRuntimes, store::SessionStore},
    inference::InferenceContext,
};

/// Shared router state.
#[derive(Clone)]
pub struct AppState {
    pub config: Arc<RouterConfig>,
    pub repo: Arc<ModelRepository>,
    pub registry: Arc<Mutex<DeviceRegistry>>,
    /// Live worker connections.
    pub workers: ConnectionManager,
    /// Placement pool shared with the worker link.
    pub scheduler: Arc<AsyncMutex<Scheduler>>,
    /// Router identity and pairing token (also guards `/control/*`).
    pub pairing: Arc<PairingManager>,
    /// Client keys for `/v1/*` (the legacy config key is also accepted).
    pub api_keys: Arc<ApiKeyStore>,
    /// Durable chat history.
    pub sessions: Arc<SessionStore>,
    /// Document collections, chunks and embeddings for the RAG assistant.
    pub kb: Arc<bicycle_kb::KbStore>,
    /// One single-flight lock per session (a phone has a single KV slot).
    pub runtimes: SessionRuntimes,
    /// Model transfer queue and progress feed.
    pub downloads: DownloadManager,
}

impl AppState {
    /// Model invocation dependencies (`inference::*`).
    pub fn inference(&self) -> InferenceContext {
        InferenceContext::from(self)
    }

    /// Knowledge base service dependencies (`bicycle_kb::service::*`).
    pub fn kb_context(&self) -> bicycle_kb::service::KbContext<crate::inference::kb::RouterKbHost> {
        crate::inference::kb::context_from_state(self)
    }

    /// Conversation turn dependencies (`conversations::service::*`).
    pub fn conversation_context(&self) -> ConversationContext {
        ConversationContext::from(self)
    }

    /// Agent profile store over the shared sessions database.
    pub fn agents(&self) -> bicycle_llm::agent::store::AgentStore {
        bicycle_llm::agent::store::AgentStore::new(self.sessions.pool())
    }

    /// All extra workspace roots allowed besides `<data_dir>/workspace`:
    /// `[agent] workspace_roots` from config plus directories added from the
    /// console, canonicalized and deduplicated.
    pub async fn workspace_roots(&self) -> Vec<PathBuf> {
        crate::workspace::workspace_roots(&self.config, &self.sessions).await
    }
}

impl From<&AppState> for InferenceContext {
    fn from(state: &AppState) -> Self {
        Self {
            config: state.config.clone(),
            workers: state.workers.clone(),
            scheduler: state.scheduler.clone(),
            repo: state.repo.clone(),
        }
    }
}

impl From<&AppState> for ConversationContext {
    fn from(state: &AppState) -> Self {
        Self {
            config: state.config.clone(),
            repo: state.repo.clone(),
            sessions: state.sessions.clone(),
            runtimes: state.runtimes.clone(),
            inference: InferenceContext::from(state),
        }
    }
}
