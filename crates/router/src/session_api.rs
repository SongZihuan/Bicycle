//! Chat session API (`/control/sessions`): durable history behind the chat page.
//!
//! Generation itself stays on `/v1/chat/completions` (OpenAI compatible); this
//! surface only lists, reads, renames, re-models and deletes conversations.
//! Everything is guarded by the router's pairing token, like the rest of
//! `/control/*`.

use std::{convert::Infallible, time::Duration};

use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{
        IntoResponse, Response,
        sse::{Event, Sse},
    },
};
use bicycle_protocol::{
    openai::Usage,
    v1::{
        ChatMessage, ErrorCode, FinishReason, GenerateRequest, SamplingParams, gen_event,
        worker_message,
    },
};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;

use crate::{
    chat::{self, ChatError, TurnRecorder},
    control_api::{ControlError, authorize},
    http::AppState,
    scheduler::RouteError,
    session::{MessagePage, MessageStatus, SessionPage, SessionSummary},
    worker_link::LinkError,
};

/// Default / maximum page sizes.
const SESSION_PAGE: usize = 50;
const MESSAGE_PAGE: usize = 100;
const MAX_PAGE: usize = 500;

#[derive(Debug, Clone, Deserialize)]
pub struct ListQuery {
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub q: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DetailQuery {
    #[serde(default)]
    pub before: Option<i64>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct CreateBody {
    pub model_id: String,
    #[serde(default)]
    pub title: Option<String>,
    /// Workspace subdirectory for tools and `@` selection ("" = root).
    #[serde(default)]
    pub workspace: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct UpdateBody {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub workspace: Option<String>,
}

/// One conversation with a page of its messages.
#[derive(Debug, Clone, Serialize)]
pub struct SessionDetail {
    pub session: SessionSummary,
    pub messages: MessagePage,
}

/// `GET /control/sessions?limit=&cursor=&q=`
pub async fn list_sessions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<ListQuery>,
) -> Result<Json<SessionPage>, Response> {
    authorize(&state, &headers)?;
    let limit = query.limit.unwrap_or(SESSION_PAGE).clamp(1, MAX_PAGE);
    state
        .sessions
        .list_page(limit, query.cursor.as_deref(), query.q.as_deref())
        .await
        .map(Json)
        .map_err(internal)
}

/// `POST /control/sessions` with `{ "model_id": "...", "title": "..." }`.
pub async fn create_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CreateBody>,
) -> Result<(StatusCode, Json<SessionSummary>), Response> {
    authorize(&state, &headers)?;
    if body.model_id.trim().is_empty() {
        return Err(bad_request("model_id is required"));
    }
    let title = body.title.as_deref().unwrap_or_default();
    let mut session = state
        .sessions
        .create(&body.model_id, title)
        .await
        .map_err(internal)?;
    if let Some(workspace) = body.workspace.as_deref().map(str::trim)
        && !workspace.is_empty()
    {
        crate::workspace::resolve_workspace(
            &state.config.data_dir.join("workspace"),
            &state.config.agent.workspace_roots,
            workspace,
        )
        .map_err(|err| bad_request(&err))?;
        state
            .sessions
            .set_workspace(&session.id, workspace)
            .await
            .map_err(internal)?;
        session = state
            .sessions
            .get(&session.id)
            .await
            .map_err(internal)?
            .ok_or_else(|| not_found(&session.id))?;
    }
    Ok((StatusCode::CREATED, Json(session)))
}

/// `GET /control/sessions/{id}?before=&limit=`
pub async fn session_detail(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Query(query): Query<DetailQuery>,
) -> Result<Json<SessionDetail>, Response> {
    authorize(&state, &headers)?;
    let session = state
        .sessions
        .get(&id)
        .await
        .map_err(internal)?
        .ok_or_else(|| not_found(&id))?;
    let limit = query.limit.unwrap_or(MESSAGE_PAGE).clamp(1, MAX_PAGE);
    let messages = state
        .sessions
        .messages_page(&id, query.before, limit)
        .await
        .map_err(internal)?;
    Ok(Json(SessionDetail { session, messages }))
}

/// `PATCH /control/sessions/{id}` with `{ "title": "...", "model_id": "..." }`.
pub async fn update_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<UpdateBody>,
) -> Result<Json<SessionSummary>, Response> {
    authorize(&state, &headers)?;

    if let Some(title) = body.title {
        if !state.sessions.rename(&id, &title).await.map_err(internal)? {
            return Err(not_found(&id));
        }
    }
    if let Some(model_id) = body.model_id {
        if model_id.trim().is_empty() {
            return Err(bad_request("model_id must not be empty"));
        }
        if !state
            .sessions
            .set_model(&id, &model_id)
            .await
            .map_err(internal)?
        {
            return Err(not_found(&id));
        }
        // The old placement (and its KV) no longer belongs to this session.
        state.scheduler.lock().await.release_session(&id);
    }
    if let Some(workspace) = body.workspace {
        let workspace = workspace.trim();
        crate::workspace::resolve_workspace(
            &state.config.data_dir.join("workspace"),
            &state.config.agent.workspace_roots,
            workspace,
        )
        .map_err(|err| bad_request(&err))?;
        if !state
            .sessions
            .set_workspace(&id, workspace)
            .await
            .map_err(internal)?
        {
            return Err(not_found(&id));
        }
    }

    let session = state
        .sessions
        .get(&id)
        .await
        .map_err(internal)?
        .ok_or_else(|| not_found(&id))?;
    Ok(Json(session))
}

/// `DELETE /control/sessions/{id}`
pub async fn delete_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, Response> {
    authorize(&state, &headers)?;
    if !state.sessions.delete(&id).await.map_err(internal)? {
        return Err(not_found(&id));
    }
    state.scheduler.lock().await.release_session(&id);
    Ok(Json(serde_json::json!({ "deleted": id })))
}

// ============================================================================
// Generation
// ============================================================================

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

/// `POST /control/sessions/{id}/messages` with `{ "content": "..." }`.
///
/// Streams [`SessionEvent`]s as SSE and persists the turn. The stream ends
/// with `data: [DONE]`.
pub async fn send_message(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<SendMessageBody>,
) -> Result<Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>>, Response> {
    authorize(&state, &headers)?;
    if body.content.trim().is_empty() {
        return Err(bad_request("content is required"));
    }
    let session = state
        .sessions
        .get(&id)
        .await
        .map_err(internal)?
        .ok_or_else(|| not_found(&id))?;
    let model_id = body
        .model_id
        .clone()
        .unwrap_or_else(|| session.model_id.clone());
    if model_id.is_empty() {
        return Err(bad_request("model_id is required"));
    }
    if state.repo.get(&model_id).is_none() {
        return Err(model_not_found(&model_id));
    }

    let Some(session_guard) = state.runtimes.try_lock(&id).await else {
        return Err(conflict(
            "another request is already running for this session",
        ));
    };

    // Save the user message first: it belongs to the prompt and must survive
    // a failed dispatch.
    let mut recorder = TurnRecorder::new(
        state.sessions.clone(),
        id.clone(),
        model_id.clone(),
        String::new(),
        Some(body.content.clone()),
    );
    let user_message_id = recorder.begin().await;

    // The store is the source of truth for the prompt: the UI only sends the
    // new message.
    let history = state
        .sessions
        .history(&id, chat::MAX_HISTORY_MESSAGES)
        .await
        .map_err(internal)?;
    let messages: Vec<ChatMessage> = history
        .into_iter()
        .map(|message| ChatMessage {
            role: message.role,
            content: message.content,
        })
        .collect();

    let api = &state.config.api;
    let request = GenerateRequest {
        session_id: id.clone(),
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

    let dispatched = match chat::dispatch_chat(&state, &id, &request).await {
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
            return Err(chat_error(err));
        }
    };
    recorder.set_device(&dispatched.device_id);

    let device_id = dispatched.device_id;
    let mut generation = dispatched.generation;
    let request_id = generation.request_id.clone();
    let ttft = Duration::from_secs(api.ttft_timeout_secs);
    let token_timeout = Duration::from_secs(api.token_timeout_secs);
    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(32);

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
                        &SessionEvent::Error {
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
                        &SessionEvent::Error {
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
                            &SessionEvent::Started {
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
                        if !send_event(&tx, &SessionEvent::Token { text: token.text }).await {
                            // The client went away; keep what it saw.
                            recorder
                                .finish(&emitted, MessageStatus::Partial, "cancelled", None, None)
                                .await;
                            break;
                        }
                    }
                    Some(gen_event::Event::Finished(stats)) => {
                        let usage = Usage::new(stats.prompt_tokens, stats.completion_tokens);
                        let finish = finish_name(stats.finish_reason);
                        let assistant_id = recorder
                            .finish(&emitted, MessageStatus::Complete, finish, Some(usage), None)
                            .await;
                        let _ = send_event(
                            &tx,
                            &SessionEvent::Finished {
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
                            &SessionEvent::Error {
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
                        &SessionEvent::Error {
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

        // Dropping the generation sends Stop for anything still running.
        let _ = tx.send(Ok(Event::default().data("[DONE]"))).await;
    });

    Ok(Sse::new(ReceiverStream::new(rx)))
}

async fn send_event(tx: &mpsc::Sender<Result<Event, Infallible>>, event: &SessionEvent) -> bool {
    let data = serde_json::to_string(event).expect("session event serializes");
    tx.send(Ok(Event::default().data(data))).await.is_ok()
}

async fn send_saved(
    tx: &mpsc::Sender<Result<Event, Infallible>>,
    user_message_id: Option<i64>,
    assistant_message_id: Option<i64>,
) {
    let _ = send_event(
        tx,
        &SessionEvent::Saved {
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

fn chat_error(err: ChatError) -> Response {
    let status = match &err {
        ChatError::Worker { code, .. } => match ErrorCode::try_from(*code) {
            Ok(ErrorCode::ContextOverflow | ErrorCode::Protocol) => StatusCode::BAD_REQUEST,
            Ok(ErrorCode::ModelNotPresent) => StatusCode::NOT_FOUND,
            Ok(ErrorCode::QueueFull) => StatusCode::TOO_MANY_REQUESTS,
            _ => StatusCode::SERVICE_UNAVAILABLE,
        },
        ChatError::Route(
            RouteError::NoWorkerForModel(_)
            | RouteError::AllWorkersUnhealthy(_)
            | RouteError::AllWorkersBusy(_),
        ) => StatusCode::SERVICE_UNAVAILABLE,
        ChatError::Link(LinkError::Offline(_)) => StatusCode::NOT_FOUND,
        ChatError::Link(LinkError::Busy(_)) => StatusCode::TOO_MANY_REQUESTS,
        ChatError::Load(_) => StatusCode::SERVICE_UNAVAILABLE,
        ChatError::LoadTimeout | ChatError::Timeout => StatusCode::GATEWAY_TIMEOUT,
        ChatError::Disconnected => StatusCode::BAD_GATEWAY,
    };
    (
        status,
        Json(ControlError {
            error: err.to_string(),
        }),
    )
        .into_response()
}

fn bad_request(message: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(ControlError {
            error: message.to_owned(),
        }),
    )
        .into_response()
}

fn conflict(message: &str) -> Response {
    (
        StatusCode::CONFLICT,
        Json(ControlError {
            error: message.to_owned(),
        }),
    )
        .into_response()
}

fn model_not_found(model_id: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(ControlError {
            error: format!("model {model_id:?} not found"),
        }),
    )
        .into_response()
}

fn not_found(id: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(ControlError {
            error: format!("session {id:?} not found"),
        }),
    )
        .into_response()
}

fn internal(err: impl std::fmt::Display) -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(ControlError {
            error: err.to_string(),
        }),
    )
        .into_response()
}
