//! Conversation turn orchestration for the console (`/control/sessions`).
//!
//! Owns validation, the per-session single-flight lock, history replay,
//! persistence through [`TurnRecorder`] and the worker stream pump. Emits plain
//! domain [`SessionEvent`]s over a channel; the HTTP adapter only serializes
//! them into SSE frames.

use std::{collections::HashMap, sync::Arc, time::Duration};

use bicycle_protocol::v1::{
    ChatMessage, ErrorCode, FinishReason, GenerateRequest, SamplingParams, gen_event,
    worker_message,
};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::{
    config::RouterConfig,
    control::repo::ModelRepository,
    conversations::store::{MessageStatus, SessionError, SessionStore},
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
}

/// Validate and start a turn, returning the domain event stream.
///
/// The spawned task holds the session single-flight guard until the stream
/// ends and persists user/assistant messages via [`TurnRecorder`]. Dropping
/// the returned receiver cancels delivery and records the partial reply.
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
    // The request wins over the session's model. Agent profiles are a
    // separate control-plane concern and no longer influence router turns.
    let model_id = body.model_id.clone().unwrap_or_else(|| session.model_id.clone());
    if model_id.is_empty() {
        return Err(SendMessageError::ModelRequired);
    }
    if ctx.repo.get(&model_id).is_none() {
        return Err(SendMessageError::ModelNotFound(model_id));
    }

    let Some(session_guard) = ctx.runtimes.try_lock(id).await else {
        return Err(SendMessageError::SessionBusy);
    };

    // Save the user message first: it belongs to the prompt and must survive
    // a failed dispatch.
    let mut recorder = TurnRecorder::new(
        ctx.sessions.clone(),
        id.to_owned(),
        model_id.clone(),
        String::new(),
        Some(body.content.clone()),
    );
    let user_message_id = recorder.begin().await;

    // The store is the source of truth for the prompt: the UI only sends the
    // new message.
    let history = ctx.sessions.history(id, chat::MAX_HISTORY_MESSAGES).await?;
    let messages: Vec<ChatMessage> = history
        .into_iter()
        .map(|message| ChatMessage {
            role: message.role,
            content: message.content,
        })
        .collect();

    let api = &ctx.config.api;
    // Small models must not receive an unbounded transcript. The standalone
    // agent owns deeper compaction; the router still enforces a hard cap on
    // what it replays from the durable session.
    let messages = chat::fit_messages(
        messages,
        chat::history_budget(
            ctx.config.worker.default_ctx,
            body.max_tokens.unwrap_or(api.default_max_tokens),
        ),
    );
    let request = GenerateRequest {
        session_id: id.to_owned(),
        model_id: model_id.clone(),
        messages,
        sampling: Some(SamplingParams {
            temperature: body.temperature.unwrap_or(api.sampling.temperature),
            top_p: body.top_p.unwrap_or(api.sampling.top_p),
            top_k: body.top_k.unwrap_or(api.sampling.top_k),
            repeat_penalty: body.repeat_penalty.unwrap_or(api.sampling.repeat_penalty),
            seed: body.seed.unwrap_or(0),
            max_tokens: body.max_tokens.unwrap_or(api.default_max_tokens),
        }),
        grammar_gbnf: String::new(),
        chat_template_override: String::new(),
    };

    let overrides = chat::SamplingOverrides {
        temperature: body.temperature,
        top_p: body.top_p,
        top_k: body.top_k,
        max_tokens: body.max_tokens,
        repeat_penalty: body.repeat_penalty,
        seed: body.seed,
    };

    let dispatched =
        chat::dispatch_chat_with_sampling(&ctx.inference, id, &request, &overrides).await;
    let dispatched = match dispatched {
        Ok(dispatched) => dispatched,
        Err(err) => {
            recorder
                .finish(
                    "",
                    MessageStatus::Error,
                    "error",
                    None,
                    Some(&err.to_string()),
                )
                .await;
            return Err(err.into());
        }
    };
    recorder.set_device(&dispatched.device_id);

    let device_id = dispatched.device_id;
    let mut generation = dispatched.generation;
    let request_id = generation.request_id.clone();
    let ttft = Duration::from_secs(api.ttft_timeout_secs);
    let token_timeout = Duration::from_secs(api.token_timeout_secs);
    let (tx, rx) = mpsc::channel::<SessionEvent>(32);

    tokio::spawn(async move {
        // Keep the session single-flight until the stream ends.
        let _session_guard = session_guard;
        let mut timeout = ttft;
        let mut emitted = String::new();

        loop {
            let frame = match tokio::time::timeout(timeout, generation.next()).await {
                Err(_) => {
                    let assistant_id = recorder
                        .finish(
                            &emitted,
                            MessageStatus::Error,
                            "timeout",
                            None,
                            Some("worker_timeout"),
                        )
                        .await;
                    let _ = send_event(
                        &tx,
                        SessionEvent::Error {
                            code: ErrorCode::Internal as i32,
                            message: "the worker did not answer in time".into(),
                        },
                    )
                    .await;
                    send_saved(&tx, user_message_id, assistant_id).await;
                    break;
                }
                Ok(None) => {
                    let assistant_id = recorder
                        .finish(
                            &emitted,
                            MessageStatus::Error,
                            "error",
                            None,
                            Some("worker_disconnected"),
                        )
                        .await;
                    let _ = send_event(
                        &tx,
                        SessionEvent::Error {
                            code: ErrorCode::Internal as i32,
                            message: "the worker connection closed".into(),
                        },
                    )
                    .await;
                    send_saved(&tx, user_message_id, assistant_id).await;
                    break;
                }
                Ok(Some(frame)) => frame,
            };
            timeout = token_timeout;

            match frame.body {
                Some(worker_message::Body::GenEvent(event)) => match event.event {
                    Some(gen_event::Event::Started(started)) => {
                        let _ = send_event(
                            &tx,
                            SessionEvent::Started {
                                request_id: request_id.clone(),
                                device_id: device_id.clone(),
                                model_id: started.model_id,
                                prompt_tokens: started.prompt_tokens,
                                kv_reused: started.kv_reused,
                            },
                        )
                        .await;
                    }
                    Some(gen_event::Event::Token(token)) => {
                        emitted.push_str(&token.text);
                        if !send_event(&tx, SessionEvent::Token { text: token.text }).await {
                            // The client went away; keep what it saw.
                            recorder
                                .finish(&emitted, MessageStatus::Partial, "cancelled", None, None)
                                .await;
                            break;
                        }
                    }
                    Some(gen_event::Event::Finished(stats)) => {
                        let usage = bicycle_protocol::openai::usage(
                            stats.prompt_tokens,
                            stats.completion_tokens,
                        );
                        let finish = finish_name(stats.finish_reason);
                        let assistant_id = recorder
                            .finish(&emitted, MessageStatus::Complete, finish, Some(usage), None)
                            .await;
                        let _ = send_event(
                            &tx,
                            SessionEvent::Finished {
                                prompt_tokens: stats.prompt_tokens,
                                completion_tokens: stats.completion_tokens,
                                finish_reason: finish.to_owned(),
                            },
                        )
                        .await;
                        send_saved(&tx, user_message_id, assistant_id).await;
                        break;
                    }
                    Some(gen_event::Event::Error(err)) => {
                        let assistant_id = recorder
                            .finish(
                                &emitted,
                                MessageStatus::Error,
                                "error",
                                None,
                                Some(&err.message),
                            )
                            .await;
                        let _ = send_event(
                            &tx,
                            SessionEvent::Error {
                                code: err.code,
                                message: err.message,
                            },
                        )
                        .await;
                        send_saved(&tx, user_message_id, assistant_id).await;
                        break;
                    }
                    None => {}
                },
                Some(worker_message::Body::Error(err)) => {
                    let assistant_id = recorder
                        .finish(
                            &emitted,
                            MessageStatus::Error,
                            "error",
                            None,
                            Some(&err.message),
                        )
                        .await;
                    let _ = send_event(
                        &tx,
                        SessionEvent::Error {
                            code: err.code,
                            message: err.message,
                        },
                    )
                    .await;
                    send_saved(&tx, user_message_id, assistant_id).await;
                    break;
                }
                _ => {}
            }
        }

        // Dropping `tx` closes the channel; the HTTP adapter appends `[DONE]`.
        drop(tx);
    });

    Ok(rx)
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

fn finish_name(reason: i32) -> &'static str {
    match FinishReason::try_from(reason) {
        Ok(FinishReason::Length) => "length",
        Ok(FinishReason::Cancelled) => "cancelled",
        Ok(FinishReason::Error) => "error",
        _ => "stop",
    }
}

/// One single-flight lock per session, shared across HTTP handlers.
///
/// A phone has a single KV slot, so two generations of the same conversation
/// must never run at once. Locks live as long as the router process; deleting
/// a session only forgets its placement, not the lock.
#[derive(Debug, Clone, Default)]
pub struct SessionRuntimes {
    inner: Arc<tokio::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
}

impl SessionRuntimes {
    /// Take the session's lock when it is free; `None` means a generation is
    /// already running for that session.
    pub async fn try_lock(&self, session_id: &str) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        let lock = {
            let mut map = self.inner.lock().await;
            map.entry(session_id.to_owned()).or_default().clone()
        };
        lock.try_lock_owned().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
