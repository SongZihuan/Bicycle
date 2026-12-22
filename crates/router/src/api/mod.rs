//! HTTP transport adapters: route assembly, authentication, SSE and error
//! mapping onto OpenAI / Anthropic / console wire shapes.

pub mod auth;
pub mod control;
pub mod errors;
pub mod public;
pub mod sse;
pub mod v1;

pub use errors::RouterError;

use crate::api::errors::OpenAiError;
use crate::config::ApiConfig;
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Request},
    http::{HeaderValue, Method, StatusCode, header},
};
use tower_http::{cors::CorsLayer, trace::TraceLayer};

use crate::state::AppState;

/// Build the full axum router: `/v1` (API key), `/control` (pairing token) and
/// public model file routes.
pub fn build_router(state: AppState) -> Router {
    let cors = cors_layer(&state.config.api);
    let body_limit = state.config.api.max_body_mb.saturating_mul(1024 * 1024);

    Router::new()
        .merge(v1::routes(&state))
        .merge(control::routes(&state))
        .merge(public::routes())
        .layer(TraceLayer::new_for_http())
        .layer(DefaultBodyLimit::max(body_limit))
        .layer(cors)
        .with_state(state)
}

/// CORS: configured origins, or permissive when the list is empty (dev).
pub(crate) fn cors_layer(api: &ApiConfig) -> CorsLayer {
    if api.allowed_origins.is_empty() {
        return CorsLayer::permissive();
    }
    let origins: Vec<HeaderValue> = api
        .allowed_origins
        .iter()
        .filter_map(|origin| origin.parse().ok())
        .collect();
    CorsLayer::new()
        .allow_origin(origins)
        .allow_methods([Method::GET, Method::POST, Method::PATCH, Method::DELETE])
        .allow_headers([
            header::AUTHORIZATION,
            header::CONTENT_TYPE,
            axum::http::HeaderName::from_static("api-key"),
            axum::http::HeaderName::from_static("x-api-key"),
            axum::http::HeaderName::from_static("anthropic-version"),
            axum::http::HeaderName::from_static("anthropic-beta"),
        ])
}

/// JSON body extractor for `/v1/*` handlers.
///
/// Axum's built-in [`Json`] rejects type/value mismatches with a plain-text
/// 422; the OpenAI API returns HTTP 400 with a structured error object.
pub struct OpenAiJson<T>(pub T);

impl<S, T> axum::extract::FromRequest<S> for OpenAiJson<T>
where
    S: Send + Sync,
    T: serde::de::DeserializeOwned,
{
    type Rejection = OpenAiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        use axum::extract::rejection::JsonRejection;

        Json::<T>::from_request(req, state)
            .await
            .map(|Json(value)| Self(value))
            .map_err(|err| {
                let (status, code) = match &err {
                    JsonRejection::MissingJsonContentType(_) => (
                        StatusCode::UNSUPPORTED_MEDIA_TYPE,
                        "unsupported_content_type",
                    ),
                    JsonRejection::JsonSyntaxError(_) => (StatusCode::BAD_REQUEST, "invalid_json"),
                    JsonRejection::JsonDataError(_) => {
                        (StatusCode::BAD_REQUEST, "invalid_parameter")
                    }
                    JsonRejection::BytesRejection(inner) => (inner.status(), "payload_too_large"),
                    _ => (err.status(), "invalid_request"),
                };
                OpenAiError::new(
                    status,
                    "invalid_request_error",
                    err.body_text(),
                    None,
                    Some(code),
                )
            })
    }
}
