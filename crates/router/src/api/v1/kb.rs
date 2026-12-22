//! `POST /v1/kb/query`: retrieval-augmented answer with citations.

use axum::{Json, extract::State};

use crate::{
    kb::service::{self, KbQueryRequest, KbQueryResponse, KbServiceError},
    state::AppState,
};

/// Retrieve from a collection and generate a cited answer.
/// Authentication (API key + inference scope) is applied by the `/v1` router layer.
pub async fn query(
    State(state): State<AppState>,
    Json(req): Json<KbQueryRequest>,
) -> Result<Json<KbQueryResponse>, KbServiceError> {
    Ok(Json(service::query(&state.kb_context(), req).await?))
}
