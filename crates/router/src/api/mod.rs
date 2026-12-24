//! HTTP transport adapters: route assembly, authentication, SSE and error
//! mapping onto OpenAI / Anthropic / console wire shapes.

pub mod auth;
pub mod control;
pub mod errors;
pub mod public;
pub mod server;
pub mod sse;
pub mod v1;

pub use errors::RouterError;

use crate::api::errors::OpenAiError;
use crate::config::ApiConfig;
use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, Request},
    http::{HeaderName, HeaderValue, Method, StatusCode, header},
    response::Response,
};
use tower::ServiceBuilder;
use tower_http::{
    catch_panic::CatchPanicLayer,
    compression::{
        CompressionLayer,
        predicate::{NotForContentType, Predicate, SizeAbove},
    },
    cors::CorsLayer,
    request_id::{MakeRequestUuid, PropagateRequestIdLayer, RequestId, SetRequestIdLayer},
    sensitive_headers::SetSensitiveRequestHeadersLayer,
    trace::TraceLayer,
};

use crate::state::AppState;

const X_REQUEST_ID: HeaderName = HeaderName::from_static("x-request-id");

/// Build the full axum router: `/v1` (API key), `/control` (pairing token) and
/// public model file routes.
pub fn build_router(state: AppState) -> Router {
    let cors = cors_layer(&state.config.api);
    let body_limit = state.config.api.max_body_mb.saturating_mul(1024 * 1024);

    // Layers run top to bottom on the request and bottom to top on the
    // response: the request ID is assigned first so tracing, CORS and every
    // rejection below share it.
    let middleware = ServiceBuilder::new()
        .layer(SetRequestIdLayer::x_request_id(MakeRequestUuid))
        .layer(PropagateRequestIdLayer::x_request_id())
        .layer(SetSensitiveRequestHeadersLayer::new([
            header::AUTHORIZATION,
            HeaderName::from_static("api-key"),
            HeaderName::from_static("x-api-key"),
        ]))
        .layer(
            TraceLayer::new_for_http().make_span_with(|request: &Request<Body>| {
                let request_id = request
                    .extensions()
                    .get::<RequestId>()
                    .and_then(|id| id.header_value().to_str().ok())
                    .unwrap_or("-");
                tracing::info_span!(
                    "http.request",
                    method = %request.method(),
                    path = request.uri().path(),
                    request_id,
                )
            }),
        )
        .layer(cors)
        .layer(DefaultBodyLimit::max(body_limit))
        // Compress JSON responses for clients that accept gzip. Never touch
        // SSE streams or raw file downloads (byte ranges must stay exact).
        .layer(
            CompressionLayer::new().compress_when(
                SizeAbove::new(512)
                    .and(NotForContentType::GRPC)
                    .and(NotForContentType::IMAGES)
                    .and(NotForContentType::SSE)
                    .and(NotForContentType::const_new("application/octet-stream")),
            ),
        )
        // Turn handler panics into a JSON 500 instead of dropping the socket.
        .layer(CatchPanicLayer::custom(panic_response));

    Router::new()
        .merge(v1::routes(&state))
        .merge(control::routes(&state))
        .merge(server::routes(&state))
        .merge(public::routes())
        .layer(middleware)
        .with_state(state)
}

/// Map a caught handler panic to a logged JSON 500 response.
fn panic_response(err: Box<dyn std::any::Any + Send + 'static>) -> Response {
    let message = err
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| err.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("unknown panic");
    tracing::error!(%message, "HTTP handler panicked");
    errors::control_error(StatusCode::INTERNAL_SERVER_ERROR, "internal server error")
}

/// CORS: configured origins, or permissive when the list is empty (dev).
pub(crate) fn cors_layer(api: &ApiConfig) -> CorsLayer {
    let expose = [X_REQUEST_ID, header::ACCEPT_RANGES, header::CONTENT_RANGE];
    if api.allowed_origins.is_empty() {
        return CorsLayer::permissive().expose_headers(expose);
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
            X_REQUEST_ID,
            axum::http::HeaderName::from_static("api-key"),
            axum::http::HeaderName::from_static("x-api-key"),
            axum::http::HeaderName::from_static("anthropic-version"),
            axum::http::HeaderName::from_static("anthropic-beta"),
            axum::http::HeaderName::from_static("anthropic-dangerous-direct-browser-access"),
            axum::http::HeaderName::from_static("x-stainless-lang"),
            axum::http::HeaderName::from_static("x-stainless-os"),
            axum::http::HeaderName::from_static("x-stainless-arch"),
            axum::http::HeaderName::from_static("x-stainless-runtime"),
            axum::http::HeaderName::from_static("x-stainless-runtime-version"),
            axum::http::HeaderName::from_static("x-stainless-package-version"),
            axum::http::HeaderName::from_static("x-stainless-async"),
        ])
        .expose_headers(expose)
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

/// JSON body extractor for Anthropic `/v1/messages*` handlers, returning the
/// Anthropic error envelope (`{"type":"error","error":{...}}`) on bad bodies.
/// Body extractor for `/v1/messages` returning the SDK [`anthropic::types::messages::MessageCreateParams`]
/// plus the `stream` flag (the SDK type intentionally ignores `stream` in its body deserializer).
pub struct MessagesJson(
    pub bicycle_protocol::anthropic::MessageCreateParams,
    pub bool,
);

impl<S> axum::extract::FromRequest<S> for MessagesJson
where
    S: Send + Sync,
{
    type Rejection = axum::response::Response;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        use axum::extract::rejection::JsonRejection;
        use axum::response::IntoResponse;

        let value = match Json::<serde_json::Value>::from_request(req, state).await {
            Ok(Json(value)) => value,
            Err(err) => {
                let status = match &err {
                    JsonRejection::MissingJsonContentType(_) => StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    JsonRejection::JsonSyntaxError(_) | JsonRejection::JsonDataError(_) => {
                        StatusCode::BAD_REQUEST
                    }
                    _ => err.status(),
                };
                return Err((
                    status,
                    Json(bicycle_protocol::anthropic::error_response(
                        "invalid_request_error",
                        err.body_text(),
                    )),
                )
                    .into_response());
            }
        };
        let stream = match value.get("stream").filter(|v| !v.is_null()) {
            None => false,
            Some(v) => match v.as_bool() {
                Some(flag) => flag,
                None => {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        Json(bicycle_protocol::anthropic::error_response(
                            "invalid_request_error",
                            "stream: input should be a valid boolean",
                        )),
                    )
                        .into_response());
                }
            },
        };
        match serde_json::from_value::<bicycle_protocol::anthropic::MessageCreateParams>(value) {
            Ok(params) => Ok(Self(params, stream)),
            Err(err) => Err((
                StatusCode::BAD_REQUEST,
                Json(bicycle_protocol::anthropic::error_response(
                    "invalid_request_error",
                    err.to_string(),
                )),
            )
                .into_response()),
        }
    }
}

pub struct AnthropicJson<T>(pub T);

impl<S, T> axum::extract::FromRequest<S> for AnthropicJson<T>
where
    S: Send + Sync,
    T: serde::de::DeserializeOwned,
{
    type Rejection = axum::response::Response;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        use axum::extract::rejection::JsonRejection;
        use axum::response::IntoResponse;

        Json::<T>::from_request(req, state)
            .await
            .map(|Json(value)| Self(value))
            .map_err(|err| {
                let (status, kind) = match &err {
                    JsonRejection::MissingJsonContentType(_) => {
                        (StatusCode::UNSUPPORTED_MEDIA_TYPE, "invalid_request_error")
                    }
                    JsonRejection::JsonSyntaxError(_) | JsonRejection::JsonDataError(_) => {
                        (StatusCode::BAD_REQUEST, "invalid_request_error")
                    }
                    _ => (err.status(), "invalid_request_error"),
                };
                (
                    status,
                    Json(bicycle_protocol::anthropic::error_response(
                        kind,
                        err.body_text(),
                    )),
                )
                    .into_response()
            })
    }
}
