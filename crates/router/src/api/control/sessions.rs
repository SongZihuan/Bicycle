//! Chat session console API (`/control/sessions`).
//!
//! CRUD delegates to [`crate::conversations::store::SessionStore`]; message streaming delegates to the
//! domain turn service in [`crate::conversations::service`] and only encodes
//! the resulting domain events as SSE frames.

use std::convert::Infallible;

use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::sse::{Event, KeepAlive, Sse},
};
use axum_extra::extract::Query;
use serde::{Deserialize, Serialize};
use tokio_stream::{StreamExt as _, wrappers::ReceiverStream};

use crate::{
    api::{RouterError, auth::authorize},
    conversations::{
        service::{self, SendMessageBody},
        store::{MessagePage, SessionPage, SessionSummary},
    },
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
    /// Agent profile id; omitted keeps the default profile.
    #[serde(default)]
    pub agent_id: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct UpdateBody {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub workspace: Option<String>,
    /// Agent profile id; an empty string clears it back to the default.
    #[serde(default)]
    pub agent_id: Option<String>,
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
) -> Result<Json<SessionPage>, RouterError> {
    authorize(&state, &headers)?;
    let limit = query.limit.unwrap_or(SESSION_PAGE).clamp(1, MAX_PAGE);
    Ok(Json(
        state
            .sessions
            .list_page(limit, query.cursor.as_deref(), query.q.as_deref())
            .await?,
    ))
}

/// `POST /control/sessions` with `{ "model_id": "...", "title": "..." }`.
pub async fn create_session(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<CreateBody>,
) -> Result<(StatusCode, Json<SessionSummary>), RouterError> {
    authorize(&state, &headers)?;
    if body.model_id.trim().is_empty() {
        return Err(RouterError::bad_request("model_id is required"));
    }
    let title = body.title.as_deref().unwrap_or_default();
    let mut session = state.sessions.create(&body.model_id, title).await?;
    if let Some(workspace) = body.workspace.as_deref().map(str::trim)
        && !workspace.is_empty()
    {
        crate::workspace::resolve_workspace(
            &state.config.data_dir.join("workspace"),
            &state.workspace_roots().await,
            workspace,
        )?;
        state.sessions.set_workspace(&session.id, workspace).await?;
        session = state
            .sessions
            .get(&session.id)
            .await?
            .ok_or_else(|| RouterError::session_not_found(&session.id))?;
    }
    if let Some(agent_id) = body.agent_id.as_deref().map(str::trim)
        && !agent_id.is_empty()
    {
        if state.agents().get(agent_id).await?.is_none() {
            return Err(RouterError::bad_request(format!(
                "agent {agent_id:?} not found"
            )));
        }
        state
            .sessions
            .set_agent(&session.id, Some(agent_id))
            .await?;
        session = state
            .sessions
            .get(&session.id)
            .await?
            .ok_or_else(|| RouterError::session_not_found(&session.id))?;
    }
    Ok((StatusCode::CREATED, Json(session)))
}

/// `GET /control/sessions/{id}?before=&limit=`
pub async fn session_detail(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Query(query): Query<DetailQuery>,
) -> Result<Json<SessionDetail>, RouterError> {
    authorize(&state, &headers)?;
    let session = state
        .sessions
        .get(&id)
        .await?
        .ok_or_else(|| RouterError::session_not_found(&id))?;
    let limit = query.limit.unwrap_or(MESSAGE_PAGE).clamp(1, MAX_PAGE);
    let messages = state
        .sessions
        .messages_page(&id, query.before, limit)
        .await?;
    Ok(Json(SessionDetail { session, messages }))
}

/// `PATCH /control/sessions/{id}` with `{ "title": "...", "model_id": "..." }`.
pub async fn update_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<UpdateBody>,
) -> Result<Json<SessionSummary>, RouterError> {
    authorize(&state, &headers)?;

    if let Some(title) = body.title
        && !state.sessions.rename(&id, &title).await?
    {
        return Err(RouterError::session_not_found(&id));
    }
    if let Some(model_id) = body.model_id {
        if model_id.trim().is_empty() {
            return Err(RouterError::bad_request("model_id must not be empty"));
        }
        if !state.sessions.set_model(&id, &model_id).await? {
            return Err(RouterError::session_not_found(&id));
        }
        // The old placement (and its KV) no longer belongs to this session.
        state.scheduler.lock().await.release_session(&id);
    }
    if let Some(workspace) = body.workspace {
        let workspace = workspace.trim();
        crate::workspace::resolve_workspace(
            &state.config.data_dir.join("workspace"),
            &state.workspace_roots().await,
            workspace,
        )?;
        if !state.sessions.set_workspace(&id, workspace).await? {
            return Err(RouterError::session_not_found(&id));
        }
    }
    if let Some(agent_id) = body.agent_id {
        let agent_id = agent_id.trim();
        let agent_id = (!agent_id.is_empty()).then_some(agent_id);
        if let Some(agent_id) = agent_id
            && state.agents().get(agent_id).await?.is_none()
        {
            return Err(RouterError::bad_request(format!(
                "agent {agent_id:?} not found"
            )));
        }
        if !state.sessions.set_agent(&id, agent_id).await? {
            return Err(RouterError::session_not_found(&id));
        }
    }

    let session = state
        .sessions
        .get(&id)
        .await?
        .ok_or_else(|| RouterError::session_not_found(&id))?;
    state.runtimes.forget_agent(&id).await;
    Ok(Json(session))
}

/// `DELETE /control/sessions/{id}`
pub async fn delete_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, RouterError> {
    authorize(&state, &headers)?;
    if !state.sessions.delete(&id).await? {
        return Err(RouterError::session_not_found(&id));
    }
    state.scheduler.lock().await.release_session(&id);
    state.runtimes.forget_agent(&id).await;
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
) -> Result<Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>>, RouterError> {
    authorize(&state, &headers)?;
    let rx = service::send_message_stream(&state.conversation_context(), &id, &body).await?;
    let frames = ReceiverStream::new(rx)
        .map(|event| {
            let json = serde_json::to_string(&event).expect("session event serializes");
            Ok::<Event, Infallible>(Event::default().data(json))
        })
        .chain(tokio_stream::once(Ok::<Event, Infallible>(
            Event::default().data("[DONE]"),
        )));
    Ok(Sse::new(frames).keep_alive(KeepAlive::default()))
}

/// `POST /control/sessions/{id}/stop`: explicitly stop the running turn of a
/// session (unlike closing the SSE stream, which lets the turn finish).
pub async fn stop_message(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, RouterError> {
    authorize(&state, &headers)?;
    let stopped = state.runtimes.cancel_turn(&id);
    Ok(Json(serde_json::json!({ "stopped": stopped })))
}
