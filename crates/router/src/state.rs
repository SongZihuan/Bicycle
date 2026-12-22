//! Shared router state (`AppState`), injected into HTTP handlers and domain services.

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use tokio::sync::Mutex as AsyncMutex;

use crate::{
    agent::audit::AuditLog,
    agent::mcp::McpManager,
    config::RouterConfig,
    control::api_keys::ApiKeyStore,
    control::downloader::DownloadManager,
    control::pairing::PairingManager,
    control::registry::DeviceRegistry,
    control::repo::ModelRepository,
    control::scheduler::Scheduler,
    control::worker_link::ConnectionManager,
    conversations::{service::ConversationContext, service::SessionRuntimes, store::SessionStore},
    inference::InferenceContext,
    kb::{KbStore, service::KbContext},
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
    pub kb: Arc<KbStore>,
    /// External MCP tool servers.
    pub mcp: Arc<McpManager>,
    /// Durable audit trail of router-side tool executions.
    pub audit: Arc<AuditLog>,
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

    /// Knowledge base service dependencies (`kb::service::*`).
    pub fn kb_context(&self) -> KbContext {
        KbContext::from(self)
    }

    /// Conversation turn dependencies (`conversations::service::*`).
    pub fn conversation_context(&self) -> ConversationContext {
        ConversationContext::from(self)
    }

    /// All extra workspace roots allowed besides `<data_dir>/workspace`:
    /// `[agent] workspace_roots` from config plus directories added from the
    /// console, canonicalized and deduplicated.
    pub async fn workspace_roots(&self) -> Vec<PathBuf> {
        let stored = self
            .sessions
            .list_workspace_roots()
            .await
            .unwrap_or_else(|err| {
                tracing::warn!(%err, "cannot load stored workspace roots");
                Vec::new()
            });
        let mut roots: Vec<PathBuf> = Vec::new();
        for root in self
            .config
            .agent
            .workspace_roots
            .iter()
            .cloned()
            .chain(stored)
        {
            if let Ok(canonical) = root.canonicalize()
                && !roots.contains(&canonical)
            {
                roots.push(canonical);
            }
        }
        roots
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

impl From<&AppState> for KbContext {
    fn from(state: &AppState) -> Self {
        Self {
            config: state.config.clone(),
            kb: state.kb.clone(),
            repo: state.repo.clone(),
            runtimes: state.runtimes.clone(),
            inference: InferenceContext::from(state),
        }
    }
}
