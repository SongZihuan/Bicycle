//! API key management (`/control/api-keys`), guarded by the pairing token.
//!
//! Minting returns the secret exactly once; listing never does. This surface is
//! for the desktop UI only: clients use the keys on `/v1/*`.

use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
};

use crate::{
    api::{RouterError, auth::authorize},
    control::access::api_keys::{ApiKeyView, CreateKeyRequest, CreatedKey, UpdateKeyRequest},
    state::AppState,
};

/// `GET /control/api-keys`
pub async fn list_keys(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<ApiKeyView>>, RouterError> {
    authorize(&state, &headers)?;
    Ok(Json(state.api_keys.list()))
}

/// `GET /control/api-keys/{id}`
pub async fn get_key(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<ApiKeyView>, RouterError> {
    authorize(&state, &headers)?;
    state
        .api_keys
        .get(&id)
        .map(Json)
        .ok_or_else(|| RouterError::api_key_not_found(&id))
}

/// `POST /control/api-keys` with `{ name, scopes?, expires_at? }`.
pub async fn create_key(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<CreateKeyRequest>,
) -> Result<(StatusCode, Json<CreatedKey>), RouterError> {
    authorize(&state, &headers)?;
    let created = state.api_keys.create(&request)?;
    Ok((StatusCode::CREATED, Json(created)))
}

/// `PATCH /control/api-keys/{id}` with `{ name?, scopes?, enabled?, expires_at? }`.
pub async fn update_key(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(request): Json<UpdateKeyRequest>,
) -> Result<Json<ApiKeyView>, RouterError> {
    authorize(&state, &headers)?;
    state
        .api_keys
        .update(&id, &request)?
        .map(Json)
        .ok_or_else(|| RouterError::api_key_not_found(&id))
}

/// `DELETE /control/api-keys/{id}`
pub async fn delete_key(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, RouterError> {
    authorize(&state, &headers)?;
    if !state.api_keys.delete(&id)? {
        return Err(RouterError::api_key_not_found(&id));
    }
    Ok(Json(serde_json::json!({ "deleted": id })))
}

/// `POST /control/api-keys/{id}/rotate`: new secret, same settings.
pub async fn rotate_key(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<CreatedKey>, RouterError> {
    authorize(&state, &headers)?;
    state
        .api_keys
        .rotate(&id)?
        .map(Json)
        .ok_or_else(|| RouterError::api_key_not_found(&id))
}
