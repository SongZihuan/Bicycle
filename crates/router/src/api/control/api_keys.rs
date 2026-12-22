//! API key management (`/control/api-keys`), guarded by the pairing token.
//!
//! Minting returns the secret exactly once; listing never does. This surface is
//! for the desktop UI only: clients use the keys on `/v1/*`.

use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use bicycle_protocol::openai::ErrorResponse;

use crate::{
    api::auth::authorize,
    control::api_keys::{ApiKeyView, CreateKeyRequest, CreatedKey, UpdateKeyRequest},
    state::AppState,
};
/// `GET /control/api-keys`
pub async fn list_keys(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<ApiKeyView>>, Response> {
    authorize(&state, &headers)?;
    Ok(Json(state.api_keys.list()))
}

/// `GET /control/api-keys/{id}`
pub async fn get_key(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<ApiKeyView>, Response> {
    authorize(&state, &headers)?;
    state
        .api_keys
        .get(&id)
        .map(Json)
        .ok_or_else(|| not_found(&id))
}

/// `POST /control/api-keys` with `{ name, scopes?, expires_at? }`.
pub async fn create_key(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<CreateKeyRequest>,
) -> Result<(StatusCode, Json<CreatedKey>), Response> {
    authorize(&state, &headers)?;
    let created = state.api_keys.create(&request).map_err(key_error)?;
    Ok((StatusCode::CREATED, Json(created)))
}

/// `PATCH /control/api-keys/{id}` with `{ name?, scopes?, enabled?, expires_at? }`.
pub async fn update_key(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(request): Json<UpdateKeyRequest>,
) -> Result<Json<ApiKeyView>, Response> {
    authorize(&state, &headers)?;
    state
        .api_keys
        .update(&id, &request)
        .map_err(key_error)?
        .map(Json)
        .ok_or_else(|| not_found(&id))
}

/// `DELETE /control/api-keys/{id}`
pub async fn delete_key(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, Response> {
    authorize(&state, &headers)?;
    if !state.api_keys.delete(&id).map_err(key_error)? {
        return Err(not_found(&id));
    }
    Ok(Json(serde_json::json!({ "deleted": id })))
}

/// `POST /control/api-keys/{id}/rotate`: new secret, same settings.
pub async fn rotate_key(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Json<CreatedKey>, Response> {
    authorize(&state, &headers)?;
    state
        .api_keys
        .rotate(&id)
        .map_err(key_error)?
        .map(Json)
        .ok_or_else(|| not_found(&id))
}

fn not_found(id: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(ErrorResponse::new(
            "invalid_request_error",
            format!("api key {id:?} not found"),
            None,
            Some("api_key_not_found"),
        )),
    )
        .into_response()
}

fn key_error(err: crate::control::access::api_keys::ApiKeyError) -> Response {
    let (status, kind, code) = match err {
        crate::control::access::api_keys::ApiKeyError::UnknownScope(_) => (
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "invalid_scope",
        ),
        _ => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "internal_error",
        ),
    };
    (
        status,
        Json(ErrorResponse::new(kind, err.to_string(), None, Some(code))),
    )
        .into_response()
}
