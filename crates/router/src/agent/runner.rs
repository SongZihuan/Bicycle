//! Router-side agent loop.
//!
//! When a client asks the router to execute tools itself
//! (`auto_execute_tools: true`), the router generates one envelope at a time,
//! runs the requested tool, feeds the result back and repeats until the model
//! answers (or the round budget is spent). Every execution is audited under
//! the `bicycle::audit` tracing target.
//!
//! Router-side tools are deliberately small and sandboxed:
//!
//! - `read_file`: reads inside `<data_dir>/workspace` only;
//! - `kb_search`: embeds the query on a worker and searches a KB collection.

use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use bicycle_protocol::{
    openai::{FinishReason, ToolCall, Usage},
    v1::{ChatMessage, GenerateRequest},
};
use serde_json::Value;

use crate::{
    agent::{
        mcp::McpError,
        tools::{self, Envelope, ToolSpec},
        workspace::WorkspaceError,
    },
    inference::chat::{self, AggregateError, ChatError},
    inference::{InferenceContext, routing},
    kb::{DEFAULT_TOP_K, KbError, MAX_TOP_K, service::KbServiceError},
    state::AppState,
};
/// Why a router-side tool execution failed.
///
/// Display text is fed back to the model and persisted in the audit log.
#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    #[error("tool {name:?} is not permitted by the [agent] configuration")]
    NotPermitted { name: String },
    #[error("unknown tool {name:?}")]
    UnknownTool { name: String },
    #[error("{field} is required")]
    MissingArgument { field: &'static str },
    #[error(transparent)]
    Workspace(#[from] WorkspaceError),
    #[error(transparent)]
    Kb(#[from] KbError),
    #[error(transparent)]
    KbQuery(#[from] KbServiceError),
    #[error(transparent)]
    Mcp(#[from] McpError),
}

/// What one agent run ended with.
#[derive(Debug)]
pub struct AgentOutcome {
    pub text: String,
    pub tool_calls: Option<Vec<ToolCall>>,
    pub usage: Option<Usage>,
    pub finish: FinishReason,
}

/// Generate, execute tools, repeat until the model answers.
///
/// `request.messages` grows with each executed tool round; the caller owns it
/// and may persist it. On the last allowed round the tool call is returned to
/// the caller instead of being executed again.
pub async fn run_agent_loop(
    state: &AppState,
    session_id: &str,
    request: &mut GenerateRequest,
    specs: &[ToolSpec],
    max_rounds: usize,
    preferred_device: Option<&str>,
) -> Result<AgentOutcome, ChatError> {
    let inference = InferenceContext::from(state);
    let ttft = Duration::from_secs(state.config.api.ttft_timeout_secs);
    let token_timeout = Duration::from_secs(state.config.api.token_timeout_secs);
    let max_rounds = max_rounds.max(1);
    let mut prompt_tokens = 0u32;
    let mut completion_tokens = 0u32;
    // The session's workspace subdirectory scopes every router-side file tool.
    let workspace = session_workspace(state, session_id).await;

    // Cascade: when a tool-selector SLM is configured, it picks the first
    // tool and runs it before the executor starts, so the executor answers
    // with the result already in context. A declined or failed selection
    // falls through to the normal loop.
    if state.config.routing.enabled
        && let Some((text, Envelope::ToolCall { name, arguments })) =
            routing::select_tool(&inference, session_id, &request.messages, specs).await
        && specs.iter().any(|spec| spec.name == name)
    {
        tracing::info!(
            target: "bicycle::routing",
            tool = %name,
            "SLM selected the first tool"
        );
        let _ = execute_tool_round(
            state,
            session_id,
            &mut request.messages,
            &workspace,
            &text,
            &name,
            &arguments,
            true,
        )
        .await;
    }

    for round in 0..max_rounds {
        let dispatched =
            chat::dispatch_chat_with(&inference, session_id, request, preferred_device).await?;
        let mut generation = dispatched.generation;
        let aggregated = match chat::aggregate(&mut generation, None, ttft, token_timeout).await {
            Ok(aggregated) => aggregated,
            Err(AggregateError::Worker { code, message, .. }) => {
                return Err(ChatError::Worker { code, message });
            }
            Err(AggregateError::Timeout { .. }) => return Err(ChatError::Timeout),
            Err(AggregateError::Disconnected { .. }) => return Err(ChatError::Disconnected),
        };
        if let Some(usage) = aggregated.usage {
            prompt_tokens = prompt_tokens.saturating_add(usage.prompt_tokens);
            completion_tokens = completion_tokens.saturating_add(usage.completion_tokens);
        }
        let usage = || {
            (prompt_tokens + completion_tokens > 0)
                .then(|| Usage::new(prompt_tokens, completion_tokens))
        };

        match tools::parse_envelope(&aggregated.text) {
            Some(Envelope::Final(content)) => {
                return Ok(AgentOutcome {
                    text: content,
                    tool_calls: None,
                    usage: usage(),
                    finish: FinishReason::Stop,
                });
            }
            Some(Envelope::ToolCall { name, arguments }) => {
                let call = tools::tool_call(&name, &arguments);
                let known = specs.iter().any(|spec| spec.name == name);
                let _ = execute_tool_round(
                    state,
                    session_id,
                    &mut request.messages,
                    &workspace,
                    &aggregated.text,
                    &name,
                    &arguments,
                    known,
                )
                .await;
                if round + 1 == max_rounds {
                    return Ok(AgentOutcome {
                        text: String::new(),
                        tool_calls: Some(vec![call]),
                        usage: usage(),
                        finish: FinishReason::ToolCalls,
                    });
                }
            }
            None => {
                return Ok(AgentOutcome {
                    text: aggregated.text,
                    tool_calls: None,
                    usage: usage(),
                    finish: aggregated.finish,
                });
            }
        }
    }
    unreachable!("the loop returns on its last round")
}

/// Execute one envelope tool call, audit it, and append the exchange to the
/// conversation. Shared by the agent loop and the SLM cascade so permissions,
/// auditing and result formatting stay identical.
#[allow(clippy::too_many_arguments)]
async fn execute_tool_round(
    state: &AppState,
    session_id: &str,
    messages: &mut Vec<ChatMessage>,
    workspace: &Path,
    envelope_text: &str,
    name: &str,
    arguments: &Value,
    known: bool,
) -> Result<String, ToolError> {
    let started = Instant::now();
    let result = if known {
        execute_tool(state, name, arguments, workspace).await
    } else {
        Err(ToolError::UnknownTool {
            name: name.to_owned(),
        })
    };
    audit(
        state,
        session_id,
        name,
        arguments,
        &result,
        started.elapsed(),
    )
    .await;
    let output = match &result {
        Ok(output) => output.clone(),
        Err(error) => format!("工具执行失败：{error}"),
    };
    messages.push(ChatMessage {
        role: "assistant".to_owned(),
        content: envelope_text.to_owned(),
    });
    messages.push(ChatMessage {
        role: "user".to_owned(),
        content: format!("【工具结果：{name}】\n{output}"),
    });
    result.map(|_| output)
}

/// Execute one router-side tool by name.
///
/// `[agent]` permissions are enforced here, so every caller goes through the
/// same policy, and each execution is audited (log line + SQLite row).
pub async fn execute_tool(
    state: &AppState,
    name: &str,
    arguments: &Value,
    workspace: &Path,
) -> Result<String, ToolError> {
    if !state.config.agent.permits(name) {
        return Err(ToolError::NotPermitted {
            name: name.to_owned(),
        });
    }
    match name {
        "read_file" => read_file(workspace, arguments),
        "kb_search" => kb_search(state, arguments).await,
        other => match state.mcp.call(other, arguments).await {
            Some(result) => result.map_err(ToolError::Mcp),
            None => Err(ToolError::UnknownTool {
                name: other.to_owned(),
            }),
        },
    }
}

fn workspace_root(state: &AppState) -> PathBuf {
    state.config.data_dir.join("workspace")
}

/// Workspace root for a session: its metadata subdirectory inside the router
/// workspace, falling back to the root when unset or invalid.
async fn session_workspace(state: &AppState, session_id: &str) -> PathBuf {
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
    crate::agent::workspace::resolve_workspace(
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
    Ok(crate::agent::workspace::read_text(root, path)?.content)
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
    let kb_ctx = crate::kb::service::KbContext::from(state);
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

/// Audit one tool execution: a structured log line for live debugging and a
/// durable row for the `/control/audit` trail.
async fn audit(
    state: &AppState,
    session_id: &str,
    name: &str,
    arguments: &Value,
    result: &Result<String, ToolError>,
    elapsed: Duration,
) {
    match result {
        Ok(output) => tracing::info!(
            target: "bicycle::audit",
            tool = name,
            arguments = %arguments,
            ok = true,
            result_chars = output.chars().count(),
            elapsed_ms = elapsed.as_millis() as u64,
            "tool executed"
        ),
        Err(error) => tracing::warn!(
            target: "bicycle::audit",
            tool = name,
            arguments = %arguments,
            ok = false,
            error = %error,
            elapsed_ms = elapsed.as_millis() as u64,
            "tool failed"
        ),
    }
    let (ok, outcome) = match result {
        Ok(output) => (true, output.clone()),
        Err(error) => (false, error.to_string()),
    };
    if let Err(err) = state
        .audit
        .record(
            name,
            &arguments.to_string(),
            ok,
            &outcome,
            elapsed.as_millis() as i64,
            Some(session_id),
        )
        .await
    {
        tracing::warn!(%err, "cannot write the tool audit entry");
    }
}

#[cfg(test)]
mod tests {
    use super::read_file;
    use super::*;
    use crate::agent::{mcp::McpError, workspace::WorkspaceError};
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "bicycle-agent-{name}-{}-{}",
            std::process::id(),
            bicycle_protocol::session::new_request_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn read_file_stays_inside_the_workspace() {
        let root = temp_dir("read");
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

        let missing = read_file(&root, &serde_json::json!({ "path": "nope.txt" }));
        assert!(missing.is_err());

        std::fs::remove_dir_all(root).ok();
        std::fs::remove_file(outside).ok();
    }

    #[test]
    fn tool_error_preserves_domain_error_chain() {
        let io_err = std::io::Error::new(std::io::ErrorKind::PermissionDenied, "denied");
        let err = ToolError::Workspace(WorkspaceError::OpenPath {
            path: "secret.txt".to_owned(),
            source: io_err,
        });
        assert_eq!(err.to_string(), "cannot open \"secret.txt\": denied");
        // Transparent variants pass the chain through to the underlying `io::Error`.
        let root = std::error::Error::source(&err).expect("io error is exposed");
        assert_eq!(
            root.downcast_ref::<std::io::Error>().map(|err| err.kind()),
            Some(std::io::ErrorKind::PermissionDenied)
        );

        let mcp: ToolError = McpError::Closed.into();
        assert_eq!(mcp.to_string(), "MCP server closed the connection");
    }
}
