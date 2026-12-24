//! `POST /v1/kb/query`: retrieval-augmented answer with citations.

use axum::{
    Json,
    extract::State,
    response::{IntoResponse, Response},
};

use crate::{
    api::errors::kb_service_error_response,
    kb::service::{self, KbQueryRequest},
    state::AppState,
};

/// Retrieve from a collection and generate a cited answer.
/// Authentication (API key + inference scope) is applied by the `/v1` router layer.
pub async fn query(State(state): State<AppState>, Json(req): Json<KbQueryRequest>) -> Response {
    match service::query(&state.kb_context(), req).await {
        Ok(answer) => Json(answer).into_response(),
        Err(err) => kb_service_error_response(err),
    }
}
