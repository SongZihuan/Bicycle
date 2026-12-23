//! Process-level wiring for embedding the agent or running it standalone.
//!
//! A router embeds the library and calls [`AgentRuntime::spawn`]; the
//! `bicycle-llm` binary uses the same runtime for its CLI. Nothing here knows
//! about the router's internal state: the agent reaches models through the
//! provider API only.

use std::{path::PathBuf, sync::Arc, time::Duration};

use tokio::sync::mpsc;

use crate::{
    agent::{Agent, AgentError, AgentEvent, AgentOptions, AgentOutcome},
    context::ContextManager,
    mcp::{McpConfig, McpManager, McpTools},
    provider::{HttpProvider, ProviderConfig, ProviderError, ProviderKind},
    workspace::{Workspace, WorkspaceError},
};

/// Environment variable names understood by [`RuntimeConfig::from_env`].
pub mod env {
    pub const PROVIDER: &str = "BICYCLE_LLM_PROVIDER";
    pub const BASE_URL: &str = "BICYCLE_LLM_BASE_URL";
    pub const API_KEY: &str = "BICYCLE_LLM_API_KEY";
    pub const MODEL: &str = "BICYCLE_LLM_MODEL";
    pub const WORKSPACE: &str = "BICYCLE_LLM_WORKSPACE";
    pub const CONTEXT: &str = "BICYCLE_LLM_CONTEXT";
    pub const MAX_OUTPUT: &str = "BICYCLE_LLM_MAX_OUTPUT";
    pub const MAX_ROUNDS: &str = "BICYCLE_LLM_MAX_ROUNDS";
    pub const TIMEOUT_SECS: &str = "BICYCLE_LLM_TIMEOUT_SECS";
    pub const MCP_CONFIG: &str = "BICYCLE_LLM_MCP_CONFIG";
}

/// Everything needed to start one embedded agent.
#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    pub provider: ProviderConfig,
    pub agent: AgentOptions,
    pub workspace: PathBuf,
    /// Optional stdio MCP servers exposed as agent tools.
    pub mcp: McpConfig,
}

impl RuntimeConfig {
    pub fn new(provider: ProviderConfig, workspace: impl Into<PathBuf>) -> Self {
        Self {
            provider,
            agent: AgentOptions::default(),
            workspace: workspace.into(),
            mcp: McpConfig::default(),
        }
    }

    /// Configuration from `BICYCLE_LLM_*` variables with local defaults.
    pub fn from_env() -> Self {
        let kind = std::env::var(env::PROVIDER)
            .ok()
            .and_then(|value| ProviderKind::parse(&value))
            .unwrap_or(ProviderKind::OpenAi);
        let base_url =
            std::env::var(env::BASE_URL).unwrap_or_else(|_| "http://127.0.0.1:8443".to_owned());
        let model = std::env::var(env::MODEL).unwrap_or_else(|_| "default".to_owned());
        let api_key = std::env::var(env::API_KEY).unwrap_or_default();
        let timeout = std::env::var(env::TIMEOUT_SECS)
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .map(Duration::from_secs)
            .unwrap_or(crate::provider::DEFAULT_TIMEOUT);
        let provider = ProviderConfig::new(kind, base_url, model)
            .with_api_key(api_key)
            .with_timeout(timeout);

        let workspace = std::env::var(env::WORKSPACE)
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
        let mut agent = AgentOptions::default();
        if let Some(context) = env_usize(env::CONTEXT) {
            agent.budget.window_tokens = context.max(512);
        }
        if let Some(max_output) = env_usize(env::MAX_OUTPUT) {
            agent.max_output_tokens = max_output.max(1) as u32;
        }
        if let Some(rounds) = env_usize(env::MAX_ROUNDS) {
            agent.max_rounds = rounds.max(1);
        }
        let mcp = std::env::var(env::MCP_CONFIG)
            .map(|path| load_mcp(&path))
            .unwrap_or_default();
        Self {
            provider,
            agent,
            workspace,
            mcp,
        }
    }
}

fn env_usize(name: &str) -> Option<usize> {
    std::env::var(name).ok()?.trim().parse().ok()
}

/// Load stdio MCP server definitions; a broken file only disables MCP.
pub fn load_mcp(path: &str) -> McpConfig {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) => {
            tracing::warn!(path, %err, "cannot read MCP config");
            return McpConfig::default();
        }
    };
    match toml::from_str(&text) {
        Ok(config) => config,
        Err(err) => {
            tracing::warn!(path, %err, "invalid MCP config");
            McpConfig::default()
        }
    }
}

/// Failures starting or running an embedded agent.
#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error(transparent)]
    Provider(#[from] ProviderError),
    #[error(transparent)]
    Workspace(#[from] WorkspaceError),
    #[error(transparent)]
    Agent(#[from] AgentError),
}

/// Owns a configuration and starts independent agent jobs.
#[derive(Debug, Clone)]
pub struct AgentRuntime {
    config: RuntimeConfig,
}

impl AgentRuntime {
    pub fn new(config: RuntimeConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &RuntimeConfig {
        &self.config
    }

    /// Start a stateful multi-turn session sharing this configuration.
    ///
    /// Unlike [`run_once`](Self::run_once), the returned [`AgentSession`] keeps
    /// conversation context, session digest, recall index and MCP connections
    /// across prompts, and consolidates history after every completed turn.
    pub async fn session(&self) -> Result<AgentSession, RuntimeError> {
        AgentSession::new(self.config.clone()).await
    }

    /// Run one prompt to completion in a fresh session (no cross-turn memory).
    pub async fn run_once(&self, prompt: &str) -> Result<AgentOutcome, RuntimeError> {
        let provider = HttpProvider::new(self.config.provider.clone())?;
        let workspace = Workspace::open(self.config.workspace.clone())?;
        if self.config.mcp.servers.is_empty() {
            let mut agent = Agent::new(provider, workspace, self.config.agent.clone());
            return agent.run(prompt).await.map_err(RuntimeError::Agent);
        }
        let manager = Arc::new(McpManager::connect(&self.config.mcp).await);
        let tools = McpTools::new(manager);
        let mut agent = Agent::with_tools(provider, workspace, self.config.agent.clone(), tools);
        agent.run(prompt).await.map_err(RuntimeError::Agent)
    }

    /// Answer a question about a file with bounded, line-cited reading.
    pub async fn deep_read(
        &self,
        path: &str,
        question: &str,
    ) -> Result<crate::agent::DeepReadOutcome, RuntimeError> {
        let provider = HttpProvider::new(self.config.provider.clone())?;
        let workspace = Workspace::open(self.config.workspace.clone())?;
        let mut agent = Agent::new(provider, workspace, self.config.agent.clone());
        agent
            .deep_read(path, question)
            .await
            .map_err(RuntimeError::Agent)
    }

    /// Start one prompt in a Tokio task. The router uses this instead of
    /// owning the agent's lifecycle.
    pub fn spawn(
        &self,
        prompt: impl Into<String>,
    ) -> tokio::task::JoinHandle<Result<AgentOutcome, RuntimeError>> {
        let runtime = self.clone();
        let prompt = prompt.into();
        tokio::spawn(async move { runtime.run_once(&prompt).await })
    }
}

/// A multi-turn session with persistent context, recall and MCP connections.
pub struct AgentSession {
    config: RuntimeConfig,
    mcp_tools: McpTools,
    events: Option<mpsc::UnboundedSender<AgentEvent>>,
    agent: Agent<HttpProvider, McpTools>,
}

impl AgentSession {
    /// Build a session, connecting any configured stdio MCP servers.
    pub async fn new(config: RuntimeConfig) -> Result<Self, RuntimeError> {
        Self::with_events(config, None).await
    }

    /// Build a session that also emits progress [`AgentEvent`]s.
    pub async fn with_events(
        config: RuntimeConfig,
        events: Option<mpsc::UnboundedSender<AgentEvent>>,
    ) -> Result<Self, RuntimeError> {
        let mcp_tools = McpTools::new(Arc::new(McpManager::connect(&config.mcp).await));
        let agent = build_session_agent(&config, &mcp_tools, events.clone())?;
        Ok(Self {
            config,
            mcp_tools,
            events,
            agent,
        })
    }

    /// Run one user turn and consolidate session memory afterwards.
    pub async fn send(&mut self, prompt: &str) -> Result<AgentOutcome, RuntimeError> {
        self.agent.run(prompt).await.map_err(RuntimeError::Agent)
    }

    /// Answer a question about a file with bounded, line-cited reading.
    pub async fn deep_read(
        &mut self,
        path: &str,
        question: &str,
    ) -> Result<crate::agent::DeepReadOutcome, RuntimeError> {
        self.agent
            .deep_read(path, question)
            .await
            .map_err(RuntimeError::Agent)
    }

    pub fn context(&self) -> &ContextManager {
        self.agent.context()
    }

    /// Clear conversation history and session digest while keeping MCP servers
    /// alive (no subprocess respawn).
    pub fn reset(&mut self) -> Result<(), RuntimeError> {
        self.agent = build_session_agent(&self.config, &self.mcp_tools, self.events.clone())?;
        Ok(())
    }
}

fn build_session_agent(
    config: &RuntimeConfig,
    mcp_tools: &McpTools,
    events: Option<mpsc::UnboundedSender<AgentEvent>>,
) -> Result<Agent<HttpProvider, McpTools>, RuntimeError> {
    let provider = HttpProvider::new(config.provider.clone())?;
    let workspace = Workspace::open(config.workspace.clone())?;
    let mut agent = Agent::with_tools(provider, workspace, config.agent.clone(), mcp_tools.clone());
    if let Some(events) = events {
        agent = agent.with_events(events);
    }
    Ok(agent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn session_reset_keeps_agent_ready_without_network_calls() {
        let dir = std::env::temp_dir().join(format!(
            "bicycle-llm-session-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        let provider =
            ProviderConfig::new(ProviderKind::OpenAi, "http://127.0.0.1:9/v1", "edge-model");
        let config = RuntimeConfig::new(provider, &dir);
        let mut session = AgentSession::new(config).await.expect("session builds");
        assert_eq!(session.context().current_turn(), 0);
        session.reset().expect("reset rebuilds agent");
        assert_eq!(session.context().current_turn(), 0);
        assert!(
            session.context().segments().next().is_some(),
            "system prompt re-pinned"
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
