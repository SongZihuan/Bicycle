//! Conversation turn orchestration for the console (`/control/sessions`).
//!
//! Desktop session turns run on the `bicycle-llm` [`Agent`] loop (plain-chat or
//! tool-envelope mode according to the session's `AgentProfile`) backed by a
//! [`WorkerChatProvider`] that dispatches directly onto router workers. This
//! gives PC conversations the small-model context stack (watermark compaction,
//! evidence cards, gated recall and provenance-preserving digests) while keeping
//! native streaming, placement reporting, single-flight locking and SQLite
//! persistence intact.

use std::{
    collections::HashMap,
    hash::{Hash, Hasher},
    sync::Arc,
    time::Instant,
};

use bicycle_llm::{Agent, AgentEvent, AgentOptions, ContextBudget, NoTools};
use bicycle_protocol::{openai, v1::ErrorCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::mpsc;

use crate::{
    config::RouterConfig,
    control::{agents::AgentStore, models::repo::ModelRepository},
    conversations::{
        agent_provider::{MainCallStats, WorkerChatProvider},
        store::{MessageStatus, SessionError, SessionStore},
    },
    inference::{
        InferenceContext,
        chat::{self, ChatError, TurnRecorder},
    },
};

/// Dependencies for orchestrating one conversation turn.
#[derive(Clone)]
pub struct ConversationContext {
    pub config: Arc<RouterConfig>,
    pub repo: Arc<ModelRepository>,
    pub sessions: Arc<SessionStore>,
    pub runtimes: SessionRuntimes,
    pub inference: InferenceContext,
}

/// Body of `POST /control/sessions/{id}/messages`.
#[derive(Debug, Clone, Deserialize)]
pub struct SendMessageBody {
    pub content: String,
    /// Overrides the session's model for this turn (and stores it).
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default)]
    pub top_p: Option<f32>,
    #[serde(default)]
    pub top_k: Option<u32>,
    #[serde(default)]
    pub repeat_penalty: Option<f32>,
    #[serde(default)]
    pub seed: Option<u64>,
}

/// One persisted tool step on an assistant message. `ok = None` only appears
/// while a turn is in flight; stored traces always carry the final outcome.
#[derive(Debug, Clone, Serialize)]
pub struct ToolTraceEntry {
    pub name: String,
    pub arguments: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ok: Option<bool>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub output: String,
}

/// Step name used in the trace for model-call retry records (not a tool).
const RETRY_STEP_NAME: &str = "自动重试";

/// Update the running tool trace and map an agent event to a stream frame.
fn map_agent_event(
    event: AgentEvent,
    emitted: &mut String,
    tool_trace: &mut Vec<ToolTraceEntry>,
) -> Option<SessionEvent> {
    match event {
        AgentEvent::TokenDelta { text } => {
            emitted.push_str(&text);
            Some(SessionEvent::Token { text })
        }
        AgentEvent::ToolStarted { name, arguments } => {
            tool_trace.push(ToolTraceEntry {
                name: name.clone(),
                arguments: arguments.clone(),
                ok: None,
                output: String::new(),
            });
            Some(SessionEvent::ToolCall { name, arguments })
        }
        AgentEvent::ToolFinished { name, ok, output } => {
            if let Some(entry) = tool_trace
                .iter_mut()
                .rev()
                .find(|entry| entry.ok.is_none() && entry.name == name)
            {
                entry.ok = Some(ok);
                entry.output = output.clone();
            }
            Some(SessionEvent::ToolResult { name, ok, output })
        }
        AgentEvent::Retrying {
            retry,
            max_retries,
            delay_ms,
            reason,
        } => {
            tool_trace.push(ToolTraceEntry {
                name: RETRY_STEP_NAME.to_owned(),
                arguments: serde_json::json!({
                    "retry": retry,
                    "max_retries": max_retries,
                    "delay_ms": delay_ms,
                }),
                ok: Some(true),
                output: reason.clone(),
            });
            Some(SessionEvent::Retrying {
                retry,
                max_retries,
                delay_ms,
                reason,
            })
        }
        _ => None,
    }
}

fn tool_trace_json(trace: &[ToolTraceEntry]) -> Option<String> {
    if trace.is_empty() {
        None
    } else {
        serde_json::to_string(trace).ok()
    }
}

/// One frame of the native session stream (`data: {...}`).
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionEvent {
    Started {
        request_id: String,
        device_id: String,
        model_id: String,
        prompt_tokens: u32,
        kv_reused: bool,
    },
    Token {
        text: String,
    },
    ToolCall {
        name: String,
        arguments: Value,
    },
    ToolResult {
        name: String,
        ok: bool,
        output: String,
    },
    Retrying {
        retry: usize,
        max_retries: usize,
        delay_ms: u64,
        reason: String,
    },
    Finished {
        prompt_tokens: u32,
        completion_tokens: u32,
        finish_reason: String,
    },
    Error {
        code: i32,
        message: String,
    },
    Saved {
        user_message_id: Option<i64>,
        assistant_message_id: Option<i64>,
    },
}

/// Why a console message turn could not start.
#[derive(Debug, thiserror::Error)]
pub enum SendMessageError {
    #[error("content is required")]
    EmptyContent,
    #[error("model_id is required")]
    ModelRequired,
    #[error("session {0:?} not found")]
    SessionNotFound(String),
    #[error("model {0:?} not found")]
    ModelNotFound(String),
    #[error("another request is already running for this session")]
    SessionBusy,
    #[error(transparent)]
    Store(#[from] SessionError),
    #[error(transparent)]
    Dispatch(#[from] ChatError),
    #[error("workspace error: {0}")]
    Workspace(String),
}

/// Validate and start a turn, returning the domain event stream.
///
/// The spawned task holds the session single-flight guard until the stream
/// ends and persists user/assistant messages via [`TurnRecorder`]. Dropping
/// the returned receiver cancels the agent turn (stopping the worker) and
/// records the partial reply.
pub async fn send_message_stream(
    ctx: &ConversationContext,
    id: &str,
    body: &SendMessageBody,
) -> Result<mpsc::Receiver<SessionEvent>, SendMessageError> {
    if body.content.trim().is_empty() {
        return Err(SendMessageError::EmptyContent);
    }
    let session = ctx
        .sessions
        .get(id)
        .await?
        .ok_or_else(|| SendMessageError::SessionNotFound(id.to_owned()))?;
    let profile = AgentStore::new(ctx.sessions.pool())
        .effective(session.agent_id.as_deref())
        .await
        .unwrap_or_else(|err| {
            tracing::warn!(%err, "falling back to default agent profile");
            bicycle_llm::agent::profile::AgentProfile::fallback()
        });
    // Model precedence: explicit request override, session model, then profile.
    let model_id = body
        .model_id
        .clone()
        .filter(|m| !m.trim().is_empty())
        .or_else(|| (!session.model_id.is_empty()).then(|| session.model_id.clone()))
        .or_else(|| profile.model_id.clone().filter(|m| !m.trim().is_empty()))
        .ok_or(SendMessageError::ModelRequired)?;
    if ctx.repo.get(&model_id).is_none() {
        return Err(SendMessageError::ModelNotFound(model_id));
    }

    let Some(session_guard) = ctx.runtimes.try_lock(id).await else {
        return Err(SendMessageError::SessionBusy);
    };

    // Resolve the session workspace sandbox for read-only file tools.
    let extra_roots = crate::workspace::workspace_roots(&ctx.config, &ctx.sessions).await;
    let workspace_root = bicycle_llm::workspace::resolve_workspace(
        &ctx.config.data_dir.join("workspace"),
        &extra_roots,
        &session.workspace,
    )
    .map_err(|err| SendMessageError::Workspace(err.to_string()))?;

    let api = &ctx.config.api;
    let max_tokens = body.max_tokens.unwrap_or(api.default_max_tokens).max(1);
    let catalog_ctx = ctx
        .repo
        .load_n_ctx(&model_id, None, ctx.config.worker.default_ctx);
    let worker_statuses = ctx.inference.workers.list().await;
    let window_tokens = effective_session_window(&worker_statuses, &model_id, catalog_ctx);
    let budget = ContextBudget::new(
        window_tokens,
        max_tokens.min((window_tokens / 2) as u32).max(64) as usize,
    );
    let temperature = body.temperature.unwrap_or(api.sampling.temperature);
    let retry_policy = bicycle_llm::RetryPolicy {
        max_retries: ctx.config.agent.max_retries.min(10),
        base_delay_ms: ctx.config.agent.retry_base_delay_ms.max(1),
        max_delay_ms: ctx
            .config
            .agent
            .retry_max_delay_ms
            .max(ctx.config.agent.retry_base_delay_ms.max(1)),
    };

    // Fingerprint excludes per-turn sampling so temperature tweaks reuse context.
    let fingerprint = serde_json::json!({
        "model": model_id,
        "workspace": workspace_root.to_string_lossy(),
        "profile": profile.id,
        "system": profile.system_prompt,
        "rounds": profile.max_tool_rounds,
        "allowed": profile.allowed_tools,
        "denied": profile.denied_tools,
        "window": window_tokens,
        "agents_md": workspace_rules_digest(&workspace_root),
    })
    .to_string();

    // Load durable complete history for cache reconciliation / cold hydration.
    let complete_history: Vec<_> = ctx
        .sessions
        .messages(id)
        .await?
        .into_iter()
        .filter(|m| m.status == MessageStatus::Complete)
        .collect();
    let db_tail = complete_history.last().map(|m| (m.id, m.created_at));
    let db_count = complete_history.len();
    let db_hash = history_hash(&complete_history);

    let overrides = chat::SamplingOverrides {
        temperature: body.temperature,
        top_p: body.top_p,
        top_k: body.top_k,
        max_tokens: body.max_tokens,
        repeat_penalty: body.repeat_penalty,
        seed: body.seed,
    };

    let (agent_event_tx, agent_event_rx) = mpsc::unbounded_channel();
    let (notice_tx, notice_rx) = mpsc::unbounded_channel();
    let stats = Arc::new(std::sync::Mutex::new(MainCallStats::default()));

    // Reuse the cached agent when config and durable history match exactly;
    // otherwise build a fresh agent hydrated from durable messages.
    let cached = ctx.runtimes.take_agent(id).await;
    let mut agent = match cached {
        Some(entry)
            if entry.fingerprint == fingerprint
                && entry.synced_count == db_count
                && entry.synced_tail == db_tail
                && entry.history_hash == db_hash =>
        {
            let mut agent = entry.agent;
            agent.provider_mut().rebind(notice_tx, Arc::clone(&stats));
            agent.set_events(agent_event_tx);
            agent.options_mut().temperature = temperature;
            agent.options_mut().max_output_tokens = max_tokens;
            agent.options_mut().budget = budget;
            agent.options_mut().finalize_after_tools = true;
            agent.options_mut().retry = retry_policy;
            agent
        }
        _ => {
            let provider = WorkerChatProvider::new(
                ctx.inference.clone(),
                model_id.clone(),
                id.to_owned(),
                overrides,
                notice_tx,
                Arc::clone(&stats),
            );
            let workspace = bicycle_llm::workspace::Workspace::open(workspace_root)
                .map_err(|err| SendMessageError::Workspace(err.to_string()))?;
            let mut options = AgentOptions {
                budget,
                max_output_tokens: max_tokens,
                temperature,
                ..AgentOptions::default()
            };
            options.apply_profile(&profile);
            options.stream_tokens = true;
            options.finalize_after_tools = true;
            options.retry = retry_policy;
            let mut agent = Agent::new(provider, workspace, options).with_events(agent_event_tx);
            let history_messages: Vec<bicycle_llm::Message> = complete_history
                .iter()
                .map(|m| match m.role.as_str() {
                    "user" => bicycle_llm::Message::user(m.content.clone()),
                    _ => bicycle_llm::Message::assistant(m.content.clone()),
                })
                .collect();
            agent.restore_history(&history_messages);
            agent
        }
    };

    // Save the user message after agent memory is prepared so a failed
    // reconciliation never duplicates it.
    let mut recorder = TurnRecorder::new(
        ctx.sessions.clone(),
        id.to_owned(),
        model_id.clone(),
        String::new(),
        Some(body.content.clone()),
    );
    let user_message_id = recorder.begin().await;

    let prompt = body.content.clone();
    let sessions = ctx.sessions.clone();
    let runtimes = ctx.runtimes.clone();
    let session_id = id.to_owned();
    let (tx, rx) = mpsc::channel::<SessionEvent>(64);

    // `/init` slash command: scan the workspace and create/refresh AGENTS.md
    // without running a multi-round tool loop. Rules apply to this session
    // immediately and the exchange is persisted like a normal turn.
    if let Some(force) = bicycle_llm::agent::init::parse_init_command(&body.content) {
        let mut init_fingerprint: Value =
            serde_json::from_str(&fingerprint).unwrap_or_else(|_| serde_json::json!({}));
        tokio::spawn(async move {
            let _session_guard = session_guard;
            let init_result = {
                let init_fut = agent.init_agents_md(&prompt, force);
                tokio::pin!(init_fut);
                tokio::select! {
                    res = &mut init_fut => Some(res),
                    _ = tx.closed() => None,
                }
            };
            match init_result {
                Some(Ok(report)) => {
                    let delivered = if report.text.is_empty() {
                        true
                    } else {
                        send_event(
                            &tx,
                            SessionEvent::Token {
                                text: report.text.clone(),
                            },
                        )
                        .await
                    };
                    let prompt_tokens = report.usage.prompt_tokens;
                    let completion_tokens = report.usage.completion_tokens;
                    let usage = openai::usage(prompt_tokens, completion_tokens);
                    let assistant_id = recorder
                        .finish(
                            &report.text,
                            MessageStatus::Complete,
                            "stop",
                            Some(usage),
                            None,
                        )
                        .await;
                    if delivered {
                        let _ = send_event(
                            &tx,
                            SessionEvent::Finished {
                                prompt_tokens,
                                completion_tokens,
                                finish_reason: "stop".to_owned(),
                            },
                        )
                        .await;
                    }
                    send_saved(&tx, user_message_id, assistant_id).await;

                    let root = agent.workspace().root().to_path_buf();
                    if let Ok(all) = sessions.messages(&session_id).await {
                        let complete: Vec<_> = all
                            .into_iter()
                            .filter(|m| m.status == MessageStatus::Complete)
                            .collect();
                        let tail = complete.last().map(|m| (m.id, m.created_at));
                        let hash = history_hash(&complete);
                        init_fingerprint["agents_md"] = Value::from(workspace_rules_digest(&root));
                        runtimes
                            .put_agent(
                                session_id,
                                CachedSession {
                                    fingerprint: init_fingerprint.to_string(),
                                    synced_count: complete.len(),
                                    synced_tail: tail,
                                    history_hash: hash,
                                    agent,
                                    last_used: Instant::now(),
                                },
                            )
                            .await;
                    }
                }
                Some(Err(err)) => {
                    recorder.set_device("");
                    let assistant_id = recorder
                        .finish("", MessageStatus::Error, "error", None, Some(&err))
                        .await;
                    let _ = send_event(
                        &tx,
                        SessionEvent::Error {
                            code: ErrorCode::Internal as i32,
                            message: err,
                        },
                    )
                    .await;
                    send_saved(&tx, user_message_id, assistant_id).await;
                }
                None => {
                    // Client disconnected while `/init` was running: drop the
                    // agent without caching partial state; user message stays.
                    return;
                }
            }
            drop(tx);
        });
        return Ok(rx);
    }

    tokio::spawn(async move {
        // Keep the session single-flight until the stream ends.
        let _session_guard = session_guard;
        let mut agent_event_rx = agent_event_rx;
        let mut notice_rx = notice_rx;
        let mut emitted = String::new();
        let mut tool_trace: Vec<ToolTraceEntry> = Vec::new();
        let mut last_device = String::new();
        let mut prompt_tokens = 0u32;
        let mut started_sent = false;

        let mut run_result = None;
        let mut client_gone = false;
        {
            let run_fut = agent.run(&prompt);
            tokio::pin!(run_fut);
            loop {
                tokio::select! {
                    biased;
                    Some(notice) = notice_rx.recv() => {
                        last_device = notice.device_id.clone();
                        prompt_tokens = notice.prompt_tokens;
                        if started_sent {
                            continue;
                        }
                        started_sent = true;
                        if !send_event(&tx, SessionEvent::Started {
                            request_id: notice.request_id,
                            device_id: notice.device_id,
                            model_id: notice.model_id,
                            prompt_tokens: notice.prompt_tokens,
                            kv_reused: false,
                        }).await {
                            client_gone = true;
                            break;
                        }
                    }
                    Some(event) = agent_event_rx.recv() => {
                        if let Some(frame) = map_agent_event(event, &mut emitted, &mut tool_trace)
                            && !send_event(&tx, frame).await
                        {
                            client_gone = true;
                            break;
                        }
                    }
                    result = &mut run_fut => {
                        run_result = Some(result);
                        break;
                    }
                }
            }

            // Drain trailing agent events emitted just before completion.
            while let Ok(event) = agent_event_rx.try_recv() {
                if let Some(frame) = map_agent_event(event, &mut emitted, &mut tool_trace) {
                    let _ = tx.send(frame).await;
                }
            }
        }

        recorder.set_tool_trace(tool_trace_json(&tool_trace));

        let Some(result) = run_result else {
            // Client went away (or channel closed): persist partial reply and
            // whatever tool steps already ran.
            if !emitted.is_empty() || !tool_trace.is_empty() {
                recorder
                    .finish(&emitted, MessageStatus::Partial, "cancelled", None, None)
                    .await;
            }
            return;
        };

        match result {
            Ok(outcome) if !client_gone => {
                let st = stats.lock().map(|s| s.clone()).unwrap_or_default();
                if !st.device_id.is_empty() {
                    last_device = st.device_id;
                }
                if st.prompt_tokens > 0 {
                    prompt_tokens = st.prompt_tokens;
                }
                let completion_tokens = st.completion_tokens;
                let finish_reason = if st.finish_reason.is_empty() {
                    match outcome.finish {
                        bicycle_llm::FinishReason::Length => "length",
                        _ => "stop",
                    }
                    .to_owned()
                } else {
                    st.finish_reason
                };
                recorder.set_device(&last_device);
                let usage = openai::usage(prompt_tokens, completion_tokens);
                let assistant_id = recorder
                    .finish(
                        &outcome.text,
                        MessageStatus::Complete,
                        &finish_reason,
                        Some(usage),
                        None,
                    )
                    .await;
                let _ = send_event(
                    &tx,
                    SessionEvent::Finished {
                        prompt_tokens,
                        completion_tokens,
                        finish_reason,
                    },
                )
                .await;
                send_saved(&tx, user_message_id, assistant_id).await;

                // Put the consolidated agent back into the session cache with
                // a fresh durable-history watermark for next-turn matching.
                if let Ok(all) = sessions.messages(&session_id).await {
                    let complete: Vec<_> = all
                        .into_iter()
                        .filter(|m| m.status == MessageStatus::Complete)
                        .collect();
                    let tail = complete.last().map(|m| (m.id, m.created_at));
                    let hash = history_hash(&complete);
                    runtimes
                        .put_agent(
                            session_id,
                            CachedSession {
                                fingerprint,
                                synced_count: complete.len(),
                                synced_tail: tail,
                                history_hash: hash,
                                agent,
                                last_used: Instant::now(),
                            },
                        )
                        .await;
                }
            }
            Ok(outcome) => {
                // Client gone after run finished: keep the completed answer.
                recorder.set_device(&last_device);
                let assistant_id = recorder
                    .finish(&outcome.text, MessageStatus::Complete, "stop", None, None)
                    .await;
                send_saved(&tx, user_message_id, assistant_id).await;
            }
            Err(err) => {
                let message = err.to_string();
                recorder.set_device(&last_device);
                let assistant_id = recorder
                    .finish(
                        &emitted,
                        MessageStatus::Error,
                        "error",
                        None,
                        Some(&message),
                    )
                    .await;
                let _ = send_event(
                    &tx,
                    SessionEvent::Error {
                        code: ErrorCode::Internal as i32,
                        message,
                    },
                )
                .await;
                send_saved(&tx, user_message_id, assistant_id).await;
            }
        }
        // Dropping `tx` closes the channel; the HTTP adapter appends `[DONE]`.
        drop(tx);
    });

    Ok(rx)
}

/// Context window to budget against: when any online worker already serves
/// `model_id`, use the actual allocated context (`n_ctx`) reported by workers
/// (smallest across candidates, since the scheduler may pick any of them),
/// because worker auto-tuning may shrink it well below the catalog default.
/// Falls back to the catalog-resolved context (min 1024) when none is loaded.
fn effective_session_window(
    statuses: &[bicycle_protocol::v1::DeviceStatus],
    model_id: &str,
    catalog_ctx: u32,
) -> usize {
    let live = statuses
        .iter()
        .filter(|s| s.active_model == model_id)
        .map(|s| {
            s.engine_params
                .as_ref()
                .map(|p| p.n_ctx)
                .filter(|n| *n > 0)
                .unwrap_or(s.n_ctx)
        })
        .filter(|n| *n > 0)
        .min();
    match live {
        Some(n) => n as usize,
        None => catalog_ctx.max(1024) as usize,
    }
}

struct CachedSession {
    fingerprint: String,
    synced_count: usize,
    synced_tail: Option<(i64, i64)>,
    history_hash: u64,
    agent: Agent<WorkerChatProvider, NoTools>,
    last_used: Instant,
}

fn workspace_rules_digest(root: &std::path::Path) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for name in ["AGENTS.md", "AGENT.md", ".bicycleignore"] {
        name.hash(&mut hasher);
        if let Ok(text) = std::fs::read_to_string(root.join(name)) {
            text.hash(&mut hasher);
        }
    }
    hasher.finish()
}

fn history_hash(messages: &[crate::conversations::store::StoredMessage]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for m in messages {
        m.id.hash(&mut hasher);
        m.role.hash(&mut hasher);
        m.content.hash(&mut hasher);
    }
    hasher.finish()
}

async fn send_event(tx: &mpsc::Sender<SessionEvent>, event: SessionEvent) -> bool {
    tx.send(event).await.is_ok()
}

async fn send_saved(
    tx: &mpsc::Sender<SessionEvent>,
    user_message_id: Option<i64>,
    assistant_message_id: Option<i64>,
) {
    let _ = send_event(
        tx,
        SessionEvent::Saved {
            user_message_id,
            assistant_message_id,
        },
    )
    .await;
}

/// One single-flight lock per session, shared across HTTP handlers.
///
/// A phone has a single KV slot, so two generations of the same conversation
/// must never run at once. Locks live as long as the router process; deleting
/// a session only forgets its placement, not the lock.
#[derive(Clone, Default)]
pub struct SessionRuntimes {
    inner: Arc<tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    agents: Arc<tokio::sync::Mutex<HashMap<String, CachedSession>>>,
}

impl std::fmt::Debug for SessionRuntimes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionRuntimes").finish_non_exhaustive()
    }
}

impl SessionRuntimes {
    /// Max cached live session agents kept in memory across turns.
    const MAX_CACHED_AGENTS: usize = 32;

    async fn take_agent(&self, session_id: &str) -> Option<CachedSession> {
        self.agents.lock().await.remove(session_id)
    }

    async fn put_agent(&self, session_id: String, mut entry: CachedSession) {
        let mut map = self.agents.lock().await;
        entry.last_used = Instant::now();
        if map.len() >= Self::MAX_CACHED_AGENTS
            && !map.contains_key(&session_id)
            && let Some(oldest_key) = map
                .iter()
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| k.clone())
        {
            map.remove(&oldest_key);
        }
        map.insert(session_id, entry);
    }

    /// Drop a cached in-memory agent (session deleted or profile changed).
    pub async fn forget_agent(&self, session_id: &str) {
        self.agents.lock().await.remove(session_id);
    }

    /// Take the session's lock when it is free; `None` means a generation is
    /// already running for that session.
    pub async fn try_lock(&self, session_id: &str) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        let lock = {
            let mut map = self.inner.lock().await;
            map.entry(session_id.to_owned()).or_default().clone()
        };
        lock.try_lock_owned().ok()
    }

    /// Wait up to `timeout` for the session's lock; `None` on timeout.
    pub async fn lock_timeout(
        &self,
        session_id: &str,
        timeout: std::time::Duration,
    ) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        let lock = {
            let mut map = self.inner.lock().await;
            map.entry(session_id.to_owned()).or_default().clone()
        };
        tokio::time::timeout(timeout, lock.lock_owned()).await.ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_events_are_streamed_and_recorded_in_tool_trace() {
        let mut emitted = String::new();
        let mut trace = Vec::new();
        let mapped = map_agent_event(
            AgentEvent::Retrying {
                retry: 1,
                max_retries: 3,
                delay_ms: 1000,
                reason: "the worker did not answer in time".to_owned(),
            },
            &mut emitted,
            &mut trace,
        );
        assert!(matches!(
            mapped,
            Some(SessionEvent::Retrying {
                retry: 1,
                max_retries: 3,
                ..
            })
        ));
        assert_eq!(trace.len(), 1);
        assert_eq!(trace[0].name, RETRY_STEP_NAME);
        let json = tool_trace_json(&trace).unwrap();
        assert!(json.contains("\"自动重试\""));
        assert!(emitted.is_empty());
    }

    #[tokio::test]
    async fn session_locks_are_single_flight() {
        let runtimes = SessionRuntimes::default();
        let first = runtimes.try_lock("s1").await.expect("first lock");
        assert!(
            runtimes.try_lock("s1").await.is_none(),
            "one generation per session"
        );
        assert!(
            runtimes.try_lock("s2").await.is_some(),
            "sessions are independent"
        );
        drop(first);
        assert!(
            runtimes.try_lock("s1").await.is_some(),
            "released after the guard drops"
        );
    }

    #[test]
    fn session_window_uses_live_worker_n_ctx_over_catalog() {
        use bicycle_protocol::v1::{DeviceStatus, InferenceParams};
        let statuses = vec![
            DeviceStatus {
                active_model: "other-model".into(),
                n_ctx: 8192,
                ..Default::default()
            },
            DeviceStatus {
                active_model: "phi".into(),
                n_ctx: 2048,
                engine_params: Some(InferenceParams {
                    n_ctx: 2048,
                    ..Default::default()
                }),
                ..Default::default()
            },
        ];
        assert_eq!(effective_session_window(&statuses, "phi", 8192), 2048);
        // No worker has it loaded yet: catalog default applies (min 1024).
        assert_eq!(effective_session_window(&statuses, "missing", 8192), 8192);
        assert_eq!(effective_session_window(&statuses, "missing", 0), 1024);
        // Tiny live contexts are not inflated above the worker's real ceiling.
        let tiny = vec![DeviceStatus {
            active_model: "phi".into(),
            n_ctx: 512,
            ..Default::default()
        }];
        assert_eq!(effective_session_window(&tiny, "phi", 8192), 512);
    }

    #[tokio::test]
    async fn session_lock_timeout_queues_then_expires() {
        let runtimes = SessionRuntimes::default();
        let first = runtimes.try_lock("q1").await.expect("first lock");
        assert!(
            runtimes
                .lock_timeout("q1", std::time::Duration::from_millis(20))
                .await
                .is_none(),
            "busy session times out while held"
        );

        let waiter_runtimes = runtimes.clone();
        let waiter = tokio::spawn(async move {
            waiter_runtimes
                .lock_timeout("q1", std::time::Duration::from_secs(5))
                .await
                .is_some()
        });
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(
            !waiter.is_finished(),
            "waiter queues instead of failing fast"
        );
        drop(first);
        assert!(waiter.await.unwrap(), "waiter acquires after release");
    }
}
