//! Shared HTTP error envelopes: OpenAI `ErrorResponse` and console `ControlError`.
//!
//! Error-to-wire mapping lives here (as `IntoResponse` impls) so domain services
//! and domain error types stay axum-free while HTTP handlers can return the
//! domain error — or [`RouterError`] — directly and propagate with `?`.

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use bicycle_kb::{
    KbError,
    service::{KbServiceError, KbUpstreamError},
};
use bicycle_protocol::{openai::ErrorResponse, v1::ErrorCode};
use serde::Serialize;

use crate::{
    control::agents::AgentError,
    control::{
        api_keys::ApiKeyError, downloader::DownloadError, pairing::PairingError,
        registry::RegistryError, scheduler::RouteError, worker_link::LinkError,
    },
    conversations::{service::SendMessageError, store::SessionError},
    inference::{
        chat::{AggregateError, ChatError},
        embeddings::EmbedError,
    },
    workspace::WorkspaceError,
};

/// Console wire envelope: `{"error": "..."}`.
#[derive(Debug, Clone, Serialize)]
pub struct ControlError {
    pub error: String,
}

/// A typed OpenAI error envelope, ready to return from a handler or extractor.
#[derive(Debug, Clone)]
pub struct OpenAiError {
    pub status: StatusCode,
    pub kind: String,
    pub message: String,
    pub param: Option<String>,
    pub code: Option<String>,
}

impl OpenAiError {
    pub fn new(
        status: StatusCode,
        kind: impl Into<String>,
        message: impl Into<String>,
        param: Option<&str>,
        code: Option<&str>,
    ) -> Self {
        Self {
            status,
            kind: kind.into(),
            message: message.into(),
            param: param.map(str::to_owned),
            code: code.map(str::to_owned),
        }
    }

    pub fn bad_request(message: impl Into<String>, param: Option<&str>, code: &str) -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            message,
            param,
            Some(code),
        )
    }

    pub fn internal(err: impl std::fmt::Display) -> Self {
        tracing::error!(%err, "internal server error");
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "server_error",
            "Internal server error.",
            None,
            Some("internal_error"),
        )
    }
}

impl IntoResponse for OpenAiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(ErrorResponse::new(
                self.kind,
                self.message,
                self.param.as_deref(),
                self.code.as_deref(),
            )),
        )
            .into_response()
    }
}

impl From<OpenAiError> for Response {
    fn from(err: OpenAiError) -> Self {
        err.into_response()
    }
}

/// Convenience wrapper kept for callers that already return `Response`.
pub(crate) fn openai_error(
    status: StatusCode,
    kind: &str,
    message: impl Into<String>,
    param: Option<&str>,
    code: Option<&str>,
) -> Response {
    OpenAiError::new(status, kind, message, param, code).into_response()
}

pub(crate) fn worker_error_body(error_code: i32, message: String) -> ErrorResponse {
    let (kind, code) = worker_error_code(error_code);
    ErrorResponse::new(kind, message, None, Some(code))
}

pub(crate) fn worker_error(error_code: i32, message: String) -> Response {
    let (status, kind, message, param, code) = worker_error_parts(error_code, message);
    openai_error(status, kind, message, param, code)
}

fn worker_error_parts(
    error_code: i32,
    message: String,
) -> (
    StatusCode,
    &'static str,
    String,
    Option<&'static str>,
    Option<&'static str>,
) {
    let (kind, code) = worker_error_code(error_code);
    let status = match ErrorCode::try_from(error_code) {
        Ok(ErrorCode::Unauthorized) => StatusCode::UNAUTHORIZED,
        Ok(ErrorCode::ModelNotPresent) => StatusCode::NOT_FOUND,
        Ok(ErrorCode::QueueFull) => StatusCode::TOO_MANY_REQUESTS,
        Ok(ErrorCode::ContextOverflow | ErrorCode::Protocol) => StatusCode::BAD_REQUEST,
        Ok(
            ErrorCode::ModelSwitching
            | ErrorCode::OutOfMemory
            | ErrorCode::ThermalLimit
            | ErrorCode::BatteryLow
            | ErrorCode::SyncFailed,
        ) => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (status, kind, message, None, Some(code))
}

/// Shared OpenAI error body for an aggregation failure (used by SSE streams).
pub(crate) fn aggregate_error_body(err: &AggregateError) -> ErrorResponse {
    match err {
        AggregateError::Worker { code, message, .. } => worker_error_body(*code, message.clone()),
        AggregateError::Timeout { .. } => ErrorResponse::new(
            "timeout",
            "The worker did not answer in time.",
            None,
            Some("worker_timeout"),
        ),
        AggregateError::Disconnected { .. } => ErrorResponse::new(
            "server_error",
            "The worker connection closed before the request finished.",
            None,
            Some("worker_disconnected"),
        ),
    }
}

/// HTTP response for a non-streaming aggregation failure.
pub(crate) fn aggregate_error_response(err: &AggregateError) -> Response {
    match err {
        AggregateError::Worker { code, message, .. } => worker_error(*code, message.clone()),
        AggregateError::Timeout { .. } => openai_error(
            StatusCode::GATEWAY_TIMEOUT,
            "timeout",
            "The worker did not answer in time.",
            None,
            Some("worker_timeout"),
        ),
        AggregateError::Disconnected { .. } => openai_error(
            StatusCode::BAD_GATEWAY,
            "server_error",
            "The worker connection closed before the request finished.",
            None,
            Some("worker_disconnected"),
        ),
    }
}

fn worker_error_code(code: i32) -> (&'static str, &'static str) {
    match ErrorCode::try_from(code) {
        Ok(ErrorCode::Unauthorized) => ("invalid_request_error", "invalid_api_key"),
        Ok(ErrorCode::ModelNotPresent) => ("invalid_request_error", "model_not_found"),
        Ok(ErrorCode::ModelSwitching) => ("service_unavailable", "model_switching"),
        Ok(ErrorCode::OutOfMemory) => ("service_unavailable", "out_of_memory"),
        Ok(ErrorCode::QueueFull) => ("rate_limit_error", "queue_full"),
        Ok(ErrorCode::Cancelled) => ("invalid_request_error", "cancelled"),
        Ok(ErrorCode::ThermalLimit) => ("service_unavailable", "thermal_limit"),
        Ok(ErrorCode::BatteryLow) => ("service_unavailable", "battery_low"),
        Ok(ErrorCode::ContextOverflow) => ("invalid_request_error", "context_length_exceeded"),
        Ok(ErrorCode::SyncFailed) => ("service_unavailable", "sync_failed"),
        Ok(ErrorCode::Protocol) => ("invalid_request_error", "protocol_error"),
        _ => ("server_error", "internal_error"),
    }
}

pub(crate) fn control_error(status: StatusCode, message: impl Into<String>) -> Response {
    (
        status,
        Json(ControlError {
            error: message.into(),
        }),
    )
        .into_response()
}

fn bad_request(message: &str) -> Response {
    control_error(StatusCode::BAD_REQUEST, message)
}

fn unauthorized() -> Response {
    control_error(StatusCode::UNAUTHORIZED, "unauthorized")
}

/// Log the underlying error server-side and return a generic 500 body.
fn internal(err: impl std::fmt::Display) -> Response {
    tracing::error!(%err, "internal server error");
    control_error(StatusCode::INTERNAL_SERVER_ERROR, "internal server error")
}

// ---------------------------------------------------------------------------
// Domain errors with a single wire shape -> direct `IntoResponse` impls
// ---------------------------------------------------------------------------

/// Placement/generation failure on the OpenAI surface.
pub(crate) fn chat_error_parts(
    err: ChatError,
) -> (
    StatusCode,
    &'static str,
    String,
    Option<&'static str>,
    Option<&'static str>,
) {
    match err {
        ChatError::Worker { code, message } => worker_error_parts(code, message),
        ChatError::Route(RouteError::NoWorkerForModel(model)) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "service_unavailable",
            format!("No worker is online with model `{model}`."),
            None,
            Some("no_worker"),
        ),
        ChatError::Route(RouteError::AllWorkersUnhealthy(model)) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "service_unavailable",
            format!("Workers for `{model}` are not accepting requests (battery/thermal)."),
            None,
            Some("worker_unhealthy"),
        ),
        ChatError::Route(RouteError::AllWorkersBusy(model)) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "service_unavailable",
            format!("Workers for `{model}` are busy switching models."),
            None,
            Some("worker_busy"),
        ),
        ChatError::Link(LinkError::Offline(device)) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "service_unavailable",
            format!("Worker {device:?} is not connected."),
            None,
            Some("worker_unavailable"),
        ),
        ChatError::Link(LinkError::Busy(device)) => (
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limit_error",
            format!("Worker {device:?} cannot accept more requests right now."),
            None,
            Some("worker_busy"),
        ),
        ChatError::Load(message) => (
            StatusCode::SERVICE_UNAVAILABLE,
            "service_unavailable",
            message,
            None,
            Some("model_load_failed"),
        ),
        ChatError::LoadTimeout => (
            StatusCode::GATEWAY_TIMEOUT,
            "timeout",
            "Loading the model on the worker timed out.".to_owned(),
            None,
            Some("model_load_timeout"),
        ),
        ChatError::Timeout => (
            StatusCode::GATEWAY_TIMEOUT,
            "timeout",
            "The worker did not answer in time.".to_owned(),
            None,
            Some("worker_timeout"),
        ),
        ChatError::Disconnected => (
            StatusCode::BAD_GATEWAY,
            "server_error",
            "The worker connection closed.".to_owned(),
            None,
            Some("worker_disconnected"),
        ),
    }
}

impl IntoResponse for ChatError {
    fn into_response(self) -> Response {
        let (status, kind, message, param, code) = chat_error_parts(self);
        openai_error(status, kind, message, param, code)
    }
}

/// Embedding failure on the OpenAI surface (same wire contract as chat).
impl IntoResponse for EmbedError {
    fn into_response(self) -> Response {
        ChatError::from(self).into_response()
    }
}

/// Worker link failure on `/control/*` (note: `Offline` is 404 here, 503 in chat).
impl IntoResponse for LinkError {
    fn into_response(self) -> Response {
        let status = match &self {
            LinkError::Offline(_) => StatusCode::NOT_FOUND,
            LinkError::Busy(_) => StatusCode::TOO_MANY_REQUESTS,
        };
        control_error(status, self.to_string())
    }
}

impl IntoResponse for DownloadError {
    fn into_response(self) -> Response {
        let status = match &self {
            DownloadError::AlreadyActive(_)
            | DownloadError::AlreadyPresent(_)
            | DownloadError::Busy(_)
            | DownloadError::InUse(_) => StatusCode::CONFLICT,
            DownloadError::Quota { .. } => StatusCode::INSUFFICIENT_STORAGE,
            DownloadError::InvalidManifest { .. } | DownloadError::UnknownSource(_) => {
                StatusCode::BAD_REQUEST
            }
            DownloadError::Io(_) | DownloadError::Json(_) | DownloadError::Http(_) => {
                return internal(self);
            }
        };
        control_error(status, self.to_string())
    }
}

pub(crate) fn kb_error_into_response(err: KbError) -> Response {
    match err {
        KbError::CollectionNotFound(id) => control_error(
            StatusCode::NOT_FOUND,
            format!("collection {id:?} not found"),
        ),
        KbError::DocumentNotFound(id) => {
            control_error(StatusCode::NOT_FOUND, format!("document {id:?} not found"))
        }
        KbError::DimensionMismatch { expected, got } => control_error(
            StatusCode::BAD_REQUEST,
            format!("embedding dimension mismatch: expected {expected}, got {got}"),
        ),
        KbError::Db(err) => internal(err),
        KbError::Migrate(err) => internal(err),
        KbError::Io(err) => internal(err),
    }
}

/// API key store failure on `/control/api-keys` (keeps its OpenAI-shaped body).
impl IntoResponse for ApiKeyError {
    fn into_response(self) -> Response {
        match self {
            ApiKeyError::UnknownScope(_) => {
                let message = self.to_string();
                OpenAiError::new(
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    message,
                    None,
                    Some("invalid_scope"),
                )
                .into_response()
            }
            err => {
                tracing::error!(%err, "api key operation failed");
                OpenAiError::internal(&err).into_response()
            }
        }
    }
}

/// Message-turn failure on `POST /control/sessions/{id}/messages`.
impl IntoResponse for SendMessageError {
    fn into_response(self) -> Response {
        let status = match self {
            SendMessageError::Dispatch(err) => return control_chat_error(err),
            SendMessageError::Store(err) => return internal(err),
            SendMessageError::SessionNotFound(_) | SendMessageError::ModelNotFound(_) => {
                StatusCode::NOT_FOUND
            }
            SendMessageError::SessionBusy => StatusCode::CONFLICT,
            SendMessageError::EmptyContent | SendMessageError::ModelRequired => {
                StatusCode::BAD_REQUEST
            }
        };
        control_error(status, self.to_string())
    }
}

/// Status mapping for `ChatError` on the console session stream (404 offline).
fn control_chat_error(err: ChatError) -> Response {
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
    control_error(status, err.to_string())
}

/// Map a domain [`KbServiceError`] onto the wire envelope used by KB endpoints.
///
/// Both `/v1/kb/query` and `/control/kb/query` historically returned the
/// OpenAI-shaped query errors; control management endpoints return
/// `ControlError` for validation and the chat mapping for worker embeds.
pub(crate) fn kb_service_error_into_response(err: KbServiceError) -> Response {
    match err {
        KbServiceError::InvalidInput {
            message,
            param,
            code,
        } => match (param, code) {
            (None, None) => control_error(StatusCode::BAD_REQUEST, message),
            (param, code) => openai_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                message,
                param,
                code,
            ),
        },
        KbServiceError::ModelNotFound { model, openai } => {
            let message = format!("The model `{model}` does not exist.");
            if openai {
                openai_error(
                    StatusCode::NOT_FOUND,
                    "invalid_request_error",
                    message,
                    Some("model"),
                    Some("model_not_found"),
                )
            } else {
                control_error(StatusCode::NOT_FOUND, message)
            }
        }
        KbServiceError::CollectionNotFound { message, openai } => {
            if openai {
                openai_error(
                    StatusCode::NOT_FOUND,
                    "invalid_request_error",
                    message,
                    Some("collection_id"),
                    Some("collection_not_found"),
                )
            } else {
                control_error(StatusCode::NOT_FOUND, message)
            }
        }
        KbServiceError::Kb(err) => kb_error_into_response(err),
        KbServiceError::Upstream(KbUpstreamError {
            status,
            kind,
            message,
            param,
            code,
        }) => openai_error(
            StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            &kind,
            message,
            param.as_deref(),
            code.as_deref(),
        ),
        KbServiceError::SessionBusy => openai_error(
            StatusCode::CONFLICT,
            "invalid_request_error",
            "Another knowledge base query is already running for this collection.",
            None,
            Some("session_busy"),
        ),
        KbServiceError::WorkerFailed { code, message } => openai_error(
            StatusCode::BAD_GATEWAY,
            "server_error",
            format!("worker error ({code}): {message}"),
            None,
            Some("worker_error"),
        ),
        KbServiceError::Timeout => openai_error(
            StatusCode::GATEWAY_TIMEOUT,
            "server_error",
            "The worker did not answer in time.",
            None,
            Some("worker_timeout"),
        ),
        KbServiceError::Disconnected => openai_error(
            StatusCode::BAD_GATEWAY,
            "server_error",
            "The worker connection closed.",
            None,
            Some("worker_disconnected"),
        ),
    }
}

/// Compatibility wrapper returning `Response` for handlers not using `Result`.
pub fn kb_service_error_response(err: KbServiceError) -> Response {
    kb_service_error_into_response(err)
}

/// Compatibility wrappers for handlers returning `Response`.
pub(crate) fn chat_error_response(err: ChatError) -> Response {
    err.into_response()
}

pub(crate) fn embed_error_response(err: EmbedError) -> Response {
    err.into_response()
}

// ---------------------------------------------------------------------------
// RouterError: aggregated control-plane error for `/control/*` handlers
// ---------------------------------------------------------------------------

/// Aggregated error for the console control plane (`/control/*`).
///
/// Lets handlers return `Result<T, RouterError>` and use `?` directly on any
/// domain call below via `#[from]`. Ad-hoc validation/not-found/conflict
/// failures use `RouterError::bad_request`, `RouterError::not_found`,
/// `RouterError::conflict` or the dedicated variants. Wire rendering always
/// uses the console `ControlError` envelope (or a domain error's own
/// `IntoResponse`), and internal errors are logged rather than leaked.
#[derive(Debug, thiserror::Error)]
pub enum RouterError {
    #[error("{0}")]
    BadRequest(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Conflict(String),
    #[error("unauthorized")]
    Unauthorized,
    /// Preserve the OpenAI-shaped 404 historically sent by `/control/api-keys`.
    #[error("api key {0:?} not found")]
    ApiKeyNotFound(String),

    #[error(transparent)]
    Workspace(#[from] WorkspaceError),
    #[error(transparent)]
    Download(#[from] DownloadError),
    #[error(transparent)]
    Link(#[from] LinkError),
    #[error(transparent)]
    Kb(#[from] KbError),
    #[error(transparent)]
    KbService(#[from] KbServiceError),
    #[error(transparent)]
    ApiKey(#[from] ApiKeyError),
    #[error(transparent)]
    SendMessage(#[from] SendMessageError),
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error(transparent)]
    Agent(#[from] AgentError),
    #[error(transparent)]
    Registry(#[from] RegistryError),
    #[error(transparent)]
    Pairing(#[from] PairingError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl RouterError {
    pub(crate) fn bad_request(message: impl Into<String>) -> Self {
        Self::BadRequest(message.into())
    }

    pub(crate) fn not_found(message: impl Into<String>) -> Self {
        Self::NotFound(message.into())
    }

    pub(crate) fn conflict(message: impl Into<String>) -> Self {
        Self::Conflict(message.into())
    }

    pub(crate) fn model_not_found(model_id: &str) -> Self {
        Self::NotFound(format!("model {model_id:?} not found"))
    }

    pub(crate) fn device_not_found(device_id: &str) -> Self {
        Self::NotFound(format!("device {device_id:?} is not paired"))
    }

    pub(crate) fn session_not_found(session_id: &str) -> Self {
        Self::NotFound(format!("session {session_id:?} not found"))
    }

    pub(crate) fn api_key_not_found(id: &str) -> Self {
        Self::ApiKeyNotFound(id.to_owned())
    }
}

impl IntoResponse for RouterError {
    fn into_response(self) -> Response {
        match self {
            Self::BadRequest(message) => bad_request(&message),
            Self::NotFound(message) => control_error(StatusCode::NOT_FOUND, message),
            Self::Conflict(message) => control_error(StatusCode::CONFLICT, message),
            Self::Unauthorized => unauthorized(),
            Self::ApiKeyNotFound(id) => OpenAiError::new(
                StatusCode::NOT_FOUND,
                "invalid_request_error",
                format!("api key {id:?} not found"),
                None,
                Some("api_key_not_found"),
            )
            .into_response(),
            Self::Workspace(err) => match err {
                err @ (WorkspaceError::CreateRoot { .. } | WorkspaceError::OpenRoot { .. }) => {
                    internal(err)
                }
                other => bad_request(&other.to_string()),
            },
            Self::Download(err) => err.into_response(),
            Self::Link(err) => err.into_response(),
            Self::Kb(err) => kb_error_into_response(err),
            Self::KbService(err) => kb_service_error_into_response(err),
            Self::ApiKey(err) => err.into_response(),
            Self::SendMessage(err) => err.into_response(),
            Self::Session(err) => internal(err),
            Self::Agent(err) => match err {
                AgentError::Sqlite(err) => internal(err),
                AgentError::Invalid(message) => bad_request(&message),
                AgentError::NotFound(id) => {
                    control_error(StatusCode::NOT_FOUND, format!("agent {id:?} not found"))
                }
                AgentError::Protected => control_error(
                    StatusCode::CONFLICT,
                    "the default agent profile cannot be deleted",
                ),
            },
            Self::Registry(err) => internal(err),
            Self::Pairing(err) => internal(err),
            Self::Io(err) => internal(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        control::worker_link::LinkError, conversations::store::SessionError,
        inference::chat::ChatError, workspace::WorkspaceError,
    };
    use axum::{
        http::StatusCode,
        response::{IntoResponse, Response},
    };
    use std::io;

    async fn body_text(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn workspace_error_separates_client_faults_from_internal_failures() {
        let bad_request = RouterError::Workspace(WorkspaceError::PathEscape {
            path: "../x".to_owned(),
        })
        .into_response();
        assert_eq!(bad_request.status(), StatusCode::BAD_REQUEST);

        let internal_failure = RouterError::Workspace(WorkspaceError::CreateRoot {
            source: io::Error::other("/private/internal/path"),
        })
        .into_response();
        assert_eq!(internal_failure.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let text = body_text(internal_failure).await;
        assert!(text.contains("internal server error"), "{text}");
        assert!(!text.contains("/private/internal/path"), "{text}");
    }

    #[tokio::test]
    async fn router_error_aggregates_via_question_mark_and_renders_control_envelope() {
        fn workspace_call() -> Result<(), RouterError> {
            let result: Result<(), WorkspaceError> = Err(WorkspaceError::PathEscape {
                path: "../secret".to_owned(),
            });
            result?;
            Ok(())
        }
        fn store_call() -> Result<(), RouterError> {
            let result: Result<(), SessionError> =
                Err(SessionError::Sqlite(sqlx::Error::RowNotFound));
            result?;
            Ok(())
        }

        let response = workspace_call().unwrap_err().into_response();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = body_text(response).await;
        assert!(body.contains("escapes the workspace"), "{body}");

        let response = store_call().unwrap_err().into_response();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = body_text(response).await;
        assert_eq!(body, r#"{"error":"internal server error"}"#);
    }

    #[test]
    fn chat_and_link_errors_have_distinct_envelopes_per_surface() {
        let chat_link = ChatError::Link(LinkError::Offline("dev-1".to_owned())).into_response();
        assert_eq!(chat_link.status(), StatusCode::SERVICE_UNAVAILABLE);

        let console_link = LinkError::Offline("dev-1".to_owned()).into_response();
        assert_eq!(console_link.status(), StatusCode::NOT_FOUND);

        let aggregated_link =
            RouterError::from(LinkError::Offline("dev-1".to_owned())).into_response();
        assert_eq!(aggregated_link.status(), StatusCode::NOT_FOUND);
    }
}
