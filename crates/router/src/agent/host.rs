//! Router adapter for the agent loop: connects [`AgentHost`] to [`AppState`].
//!
//! Owns the router-specific side of tool execution (`read_file` sandbox,
//! `kb_search` retrieval, MCP forwarding, session workspace resolution and
//! SQLite audit persistence). Permission policy and round budgeting live in
//! the loop, so this adapter never executes a tool the loop refused.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use bicycle_protocol::{
    openai::Stop,
    v1::{ChatMessage, GenerateRequest},
};
use serde_json::Value;

use crate::{
    agent::{
        runner::{AgentHost, ToolAudit, ToolError},
        tools::{Envelope, ToolSpec},
        workspace,
    },
    inference::chat::{self, AggregateError, Aggregated, ChatError},
    inference::{InferenceContext, routing},
    kb::{DEFAULT_TOP_K, KbError, MAX_TOP_K, service::KbContext},
    state::AppState,
};

/// [`AgentHost`] backed by the router's inference, KB, MCP and audit services.
pub struct RouterAgentHost<'a> {
    state: &'a AppState,
}

impl<'a> RouterAgentHost<'a> {
    pub fn new(state: &'a AppState) -> Self {
        Self { state }
    }
}

impl AgentHost for RouterAgentHost<'_> {
    async fn run_turn(
        &self,
        request: &GenerateRequest,
        stop: Option<&Stop>,
        preferred_device: Option<&str>,
    ) -> Result<Aggregated, ChatError> {
        let ttft = Duration::from_secs(self.state.config.api.ttft_timeout_secs);
        let token_timeout = Duration::from_secs(self.state.config.api.token_timeout_secs);
        let inference = InferenceContext::from(self.state);
        let dispatched =
            chat::dispatch_chat_with(&inference, &request.session_id, request, preferred_device)
                .await?;
        let mut generation = dispatched.generation;
        chat::aggregate(&mut generation, stop, ttft, token_timeout)
            .await
            .map_err(|err| match err {
                AggregateError::Worker { code, message, .. } => ChatError::Worker { code, message },
                AggregateError::Timeout { .. } => ChatError::Timeout,
                AggregateError::Disconnected { .. } => ChatError::Disconnected,
            })
    }

    async fn select_tool(
        &self,
        session_id: &str,
        messages: &[ChatMessage],
        specs: &[ToolSpec],
    ) -> Option<(String, Envelope)> {
        if !self.state.config.routing.enabled {
            return None;
        }
        let inference = InferenceContext::from(self.state);
        routing::select_tool(&inference, session_id, messages, specs).await
    }

    async fn execute(
        &self,
        workspace: &Path,
        name: &str,
        arguments: &Value,
    ) -> Result<String, ToolError> {
        match name {
            "read_file" => read_file(workspace, arguments),
            "kb_search" => kb_search(self.state, arguments).await,
            other => match self.state.mcp.call(other, arguments).await {
                Some(result) => result.map_err(ToolError::Mcp),
                None => Err(ToolError::UnknownTool {
                    name: other.to_owned(),
                }),
            },
        }
    }

    async fn audit(&self, record: ToolAudit<'_>) {
        let elapsed_ms = record.elapsed.as_millis() as u64;
        match record.result {
            Ok(output) => tracing::info!(
                target: "bicycle::audit",
                tool = record.name,
                arguments = %record.arguments,
                ok = true,
                result_chars = output.chars().count(),
                elapsed_ms,
                "tool executed"
            ),
            Err(error) => tracing::warn!(
                target: "bicycle::audit",
                tool = record.name,
                arguments = %record.arguments,
                ok = false,
                error = %error,
                elapsed_ms,
                "tool failed"
            ),
        }
        let error_text;
        let (ok, outcome) = match record.result {
            Ok(output) => (true, output.as_str()),
            Err(error) => {
                error_text = error.to_string();
                (false, error_text.as_str())
            }
        };
        if let Err(err) = self
            .state
            .audit
            .record(&crate::agent::audit::NewAuditEntry {
                tool: record.name,
                arguments: &record.arguments.to_string(),
                ok,
                outcome,
                elapsed_ms: record.elapsed.as_millis() as i64,
                session_id: Some(record.session_id),
            })
            .await
        {
            tracing::warn!(%err, "cannot write the tool audit entry");
        }
    }
}

fn workspace_root(state: &AppState) -> PathBuf {
    state.config.data_dir.join("workspace")
}

/// Workspace root for a session: its metadata subdirectory inside the router
/// workspace, falling back to the root when unset or invalid.
pub async fn session_workspace(state: &AppState, session_id: &str) -> PathBuf {
    let root = workspace_root(state);
    let relative = state
        .sessions
        .metadata(session_id)
        .await
        .ok()
        .flatten()
        .and_then(|metadata| {
            metadata
                .get("workspace")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default();
    workspace::resolve_workspace(
        &root,
        &state.config.agent.workspace_roots,
        &relative,
    )
    .unwrap_or_else(|err| {
        tracing::warn!(session_id, %err, "cannot resolve session workspace; using default root");
        root
    })
}

/// Read a UTF-8-ish file confined to `root`.
fn read_file(root: &Path, arguments: &Value) -> Result<String, ToolError> {
    let path = arguments
        .get("path")
        .and_then(Value::as_str)
        .ok_or(ToolError::MissingArgument { field: "`path`" })?;
    Ok(workspace::read_text(root, path)?.content)
}

/// Embed the query on a worker and search one collection.
async fn kb_search(state: &AppState, arguments: &Value) -> Result<String, ToolError> {
    let collection_id = arguments
        .get("collection_id")
        .and_then(Value::as_str)
        .ok_or(ToolError::MissingArgument {
            field: "`collection_id`",
        })?;
    let query = arguments
        .get("query")
        .and_then(Value::as_str)
        .filter(|query| !query.trim().is_empty())
        .ok_or(ToolError::MissingArgument { field: "`query`" })?;
    let top_k = arguments
        .get("top_k")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_TOP_K, |value| value as usize)
        .clamp(1, MAX_TOP_K);

    let collection = state
        .kb
        .get_collection(collection_id)
        .await?
        .ok_or_else(|| ToolError::Kb(KbError::CollectionNotFound(collection_id.to_owned())))?;
    let kb_ctx = KbContext::from(state);
    let hits = crate::kb::service::retrieve(&kb_ctx, &collection, query, top_k).await?;
    if hits.is_empty() {
        return Ok("（没有检索到相关内容）".to_owned());
    }
    Ok(hits
        .iter()
        .enumerate()
        .map(|(index, hit)| {
            format!(
                "[{}] {}（片段 {}，score {:.3}）\n{}",
                index + 1,
                hit.document_name,
                hit.chunk_index,
                hit.score,
                hit.text
            )
        })
        .collect::<Vec<_>>()
        .join("\n\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn read_file_stays_inside_the_workspace() {
        let root = std::env::temp_dir().join(format!(
            "bicycle-agent-host-{}-{}",
            std::process::id(),
            bicycle_protocol::session::new_request_id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("notes.txt"), "年假 10 天").unwrap();
        let outside = root.parent().unwrap().join(format!(
            "outside-{}.txt",
            bicycle_protocol::session::new_request_id()
        ));
        std::fs::write(&outside, "secret").unwrap();

        let text = read_file(&root, &serde_json::json!({ "path": "notes.txt" })).unwrap();
        assert_eq!(text, "年假 10 天");

        let escaped = read_file(
            &root,
            &serde_json::json!({ "path": format!("../{}", outside.file_name().unwrap().to_string_lossy()) }),
        );
        assert!(escaped.unwrap_err().to_string().contains("escapes"));

        assert!(read_file(&root, &serde_json::json!({ "path": "nope.txt" })).is_err());

        std::fs::remove_dir_all(root).ok();
        std::fs::remove_file(outside).ok();
    }
}
