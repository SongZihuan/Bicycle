//! `GET/POST /control/agents` and `GET/PATCH/DELETE /control/agents/{id}`.
//!
//! Transport adapter over [`bicycle_llm::agent::store::AgentStore`]:
//! request/response shapes only, with validation and persistence in the
//! profile store.

use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};
use bicycle_llm::agent::profile::{AgentInput, AgentProfile};
use serde_json::{Value, json};

use crate::{
    api::{RouterError, auth::authorize},
    state::AppState,
};

/// `GET /control/agents`
pub async fn list_agents(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<AgentProfile>>, RouterError> {
    authorize(&state, &headers)?;
    Ok(Json(state.agents().list().await?))
}

/// `GET /control/agents/{id}`
pub async fn get_agent(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<AgentProfile>, RouterError> {
    authorize(&state, &headers)?;
    state
        .agents()
        .get(&id)
        .await?
        .map(Json)
        .ok_or_else(|| RouterError::not_found(format!("agent {id:?} not found")))
}

/// `POST /control/agents`
pub async fn create_agent(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<AgentInput>,
) -> Result<(StatusCode, Json<AgentProfile>), RouterError> {
    authorize(&state, &headers)?;
    let profile = state.agents().create(input).await?;
    Ok((StatusCode::CREATED, Json(profile)))
}

/// `PATCH /control/agents/{id}`
pub async fn update_agent(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(input): Json<AgentInput>,
) -> Result<Json<AgentProfile>, RouterError> {
    authorize(&state, &headers)?;
    Ok(Json(state.agents().update(&id, input).await?))
}

/// `DELETE /control/agents/{id}`
pub async fn delete_agent(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<Value>, RouterError> {
    authorize(&state, &headers)?;
    if !state.agents().delete(&id).await? {
        return Err(RouterError::not_found(format!("agent {id:?} not found")));
    }
    Ok(Json(json!({ "deleted": id })))
}
