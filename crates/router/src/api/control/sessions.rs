//! Chat session console API (`/control/sessions`).
//!
//! CRUD delegates to [`crate::conversations::store::SessionStore`]; message streaming delegates to the
//! domain turn service in [`crate::conversations::service`] and only encodes
//! the resulting domain events as SSE frames.

use std::convert::Infallible;

use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{
        IntoResponse, Response,
        sse::{Event, Sse},
    },
};
use bicycle_protocol::v1::ErrorCode;
use serde::{Deserialize, Serialize};
use tokio_stream::{StreamExt as _, wrappers::ReceiverStream};

use crate::{
    api::{auth::authorize, errors::ControlError},
    control::{scheduler::RouteError, worker_link::LinkError},
    conversations::{
        service::{self, SendMessageBody, SendMessageError},
        store::{MessagePage, SessionPage, SessionSummary},
    },
    inference::chat::ChatError,
    state::AppState,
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
        crate::agent::workspace::resolve_workspace(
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
        crate::agent::workspace::resolve_workspace(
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

/// `POST /control/sessions/{id}/messages` with `{ "content": "..." }`.
///
/// Streams [`SessionEvent`](service::SessionEvent)s as SSE and ends with `data: [DONE]`.
pub async fn send_message(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<SendMessageBody>,
) -> Response {
    if let Err(response) = authorize(&state, &headers) {
        return response;
    }
    match service::send_message_stream(&state.conversation_context(), &id, &body).await {
        Ok(rx) => {
            let frames = ReceiverStream::new(rx)
                .map(|event| {
                    let json = serde_json::to_string(&event).expect("session event serializes");
                    Ok::<Event, Infallible>(Event::default().data(json))
                })
                .chain(tokio_stream::once(Ok::<Event, Infallible>(
                    Event::default().data("[DONE]"),
                )));
            Sse::new(frames).into_response()
        }
        Err(err) => send_error_response(err),
    }
}

fn send_error_response(err: SendMessageError) -> Response {
    match err {
        SendMessageError::Dispatch(err) => chat_error(err),
        other => {
            let status = match &other {
                SendMessageError::SessionNotFound(_) | SendMessageError::ModelNotFound(_) => {
                    StatusCode::NOT_FOUND
                }
                SendMessageError::SessionBusy => StatusCode::CONFLICT,
                SendMessageError::Store(_) => StatusCode::INTERNAL_SERVER_ERROR,
                _ => StatusCode::BAD_REQUEST,
            };
            (
                status,
                Json(ControlError {
                    error: other.to_string(),
                }),
            )
                .into_response()
        }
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
