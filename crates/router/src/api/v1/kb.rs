//! `POST /v1/kb/query`: retrieval-augmented answer with citations.

use axum::{Json, extract::State, response::Response};

use bicycle_kb::service::{self, KbQueryRequest, KbQueryResponse};

use crate::{api::errors::kb_service_error_into_response, state::AppState};

/// Retrieve from a collection and generate a cited answer.
/// Authentication (API key + inference scope) is applied by the `/v1` router layer.
pub async fn query(
    State(state): State<AppState>,
    Json(req): Json<KbQueryRequest>,
) -> Result<Json<KbQueryResponse>, Response> {
    service::query(&state.kb_context(), req)
        .await
        .map(Json)
        .map_err(kb_service_error_into_response)
}
