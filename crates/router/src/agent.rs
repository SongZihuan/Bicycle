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
    v1::{ChatMessage, EmbedRequest, GenerateRequest},
};
use serde_json::Value;

use crate::{
    chat::{self, AggregateError, ChatError},
    embeddings_api::dispatch_embed,
    http::AppState,
    kb::{DEFAULT_TOP_K, MAX_TOP_K, normalize},
    routing,
    tools::{self, Envelope, ToolSpec},
};

/// Bytes of one file returned to the model.
pub const MAX_FILE_BYTES: usize = 256 * 1024;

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
    let ttft = Duration::from_secs(state.config.api.ttft_timeout_secs);
    let token_timeout = Duration::from_secs(state.config.api.token_timeout_secs);
    let max_rounds = max_rounds.max(1);
    let mut prompt_tokens = 0u32;
    let mut completion_tokens = 0u32;

    // Cascade: when a tool-selector SLM is configured, it picks the first
    // tool and runs it before the executor starts, so the executor answers
    // with the result already in context. A declined or failed selection
    // falls through to the normal loop.
    if state.config.routing.enabled
        && let Some((text, Envelope::ToolCall { name, arguments })) =
            routing::select_tool(state, session_id, &request.messages, specs).await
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
            &text,
            &name,
            &arguments,
            true,
        )
        .await;
    }

    for round in 0..max_rounds {
        let dispatched =
            chat::dispatch_chat_with(state, session_id, request, preferred_device).await?;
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
    envelope_text: &str,
    name: &str,
    arguments: &Value,
    known: bool,
) -> Result<String, String> {
    let started = Instant::now();
    let result = if known {
        execute_tool(state, name, arguments).await
    } else {
        Err(format!("unknown tool {name:?}"))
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
) -> Result<String, String> {
    if !state.config.agent.permits(name) {
        return Err(format!(
            "tool {name:?} is not permitted by the [agent] configuration"
        ));
    }
    match name {
        "read_file" => read_file(&workspace_root(state), arguments),
        "kb_search" => kb_search(state, arguments).await,
        other => match state.mcp.call(other, arguments).await {
            Some(result) => result,
            None => Err(format!("unknown tool {other:?}")),
        },
    }
}

fn workspace_root(state: &AppState) -> PathBuf {
    state.config.data_dir.join("workspace")
}

/// Read a UTF-8-ish file confined to `root`.
fn read_file(root: &Path, arguments: &Value) -> Result<String, String> {
    let path = arguments
        .get("path")
        .and_then(Value::as_str)
        .ok_or("`path` is required")?;
    std::fs::create_dir_all(root).map_err(|err| format!("cannot create workspace: {err}"))?;
    let root = root
        .canonicalize()
        .map_err(|err| format!("cannot open workspace: {err}"))?;
    let target = root
        .join(path)
        .canonicalize()
        .map_err(|err| format!("cannot open {path:?}: {err}"))?;
    if !target.starts_with(&root) {
        return Err(format!("path {path:?} escapes the workspace"));
    }
    if !target.is_file() {
        return Err(format!("{path:?} is not a file"));
    }
    let bytes = std::fs::read(&target).map_err(|err| format!("cannot read {path:?}: {err}"))?;
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if text.len() > MAX_FILE_BYTES {
        let mut cut = MAX_FILE_BYTES;
        while cut > 0 && !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
        text.push_str("\n…（已截断）");
    }
    Ok(text)
}

/// Embed the query on a worker and search one collection.
async fn kb_search(state: &AppState, arguments: &Value) -> Result<String, String> {
    let collection_id = arguments
        .get("collection_id")
        .and_then(Value::as_str)
        .ok_or("`collection_id` is required")?;
    let query = arguments
        .get("query")
        .and_then(Value::as_str)
        .filter(|query| !query.trim().is_empty())
        .ok_or("`query` is required")?;
    let top_k = arguments
        .get("top_k")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_TOP_K, |value| value as usize)
        .clamp(1, MAX_TOP_K);

    let collection = state
        .kb
        .get_collection(collection_id)
        .await
        .map_err(|err| err.to_string())?
        .ok_or_else(|| format!("collection {collection_id:?} not found"))?;
    let request = EmbedRequest {
        model_id: collection.embedding_model,
        inputs: vec![query.to_owned()],
    };
    let response = dispatch_embed(state, &request)
        .await
        .map_err(|err| err.to_string())?;
    let mut vector = response
        .embeddings
        .into_iter()
        .next()
        .ok_or("the worker returned no embedding")?
        .vector;
    normalize(&mut vector);
    let hits = state
        .kb
        .search(collection_id, query, &vector, top_k)
        .await
        .map_err(|err| err.to_string())?;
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
    result: &Result<String, String>,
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
            error,
            elapsed_ms = elapsed.as_millis() as u64,
            "tool failed"
        ),
    }
    let (ok, outcome) = match result {
        Ok(output) => (true, output.as_str()),
        Err(error) => (false, error.as_str()),
    };
    if let Err(err) = state
        .audit
        .record(
            name,
            &arguments.to_string(),
            ok,
            outcome,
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
    use super::*;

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
        assert!(escaped.unwrap_err().contains("escapes"));

        let missing = read_file(&root, &serde_json::json!({ "path": "nope.txt" }));
        assert!(missing.is_err());

        std::fs::remove_dir_all(root).ok();
        std::fs::remove_file(outside).ok();
    }
}
