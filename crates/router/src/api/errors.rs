//! Shared HTTP error envelopes: OpenAI `ErrorResponse` and console `ControlError`.
//!
//! Error-to-wire mapping lives here so domain services stay axum-free.

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use bicycle_protocol::{openai::ErrorResponse, v1::ErrorCode};
use serde::Serialize;

use crate::{
    control::{downloader::DownloadError, scheduler::RouteError, worker_link::LinkError},
    inference::{chat::ChatError, embeddings::EmbedError},
    kb::{KbError, service::KbServiceError},
};

pub(crate) fn worker_error_body(error_code: i32, message: String) -> ErrorResponse {
    let (kind, code) = worker_error_code(error_code);
    ErrorResponse::new(kind, message, None, Some(code))
}

pub(crate) fn worker_error(error_code: i32, message: String) -> Response {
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
    openai_error(status, kind, message, None, Some(code))
}

/// Map a placement failure onto the OpenAI error shape.
pub(crate) fn chat_error_response(err: ChatError) -> Response {
    match err {
        ChatError::Worker { code, message } => worker_error(code, message),
        ChatError::Route(RouteError::NoWorkerForModel(model)) => openai_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "service_unavailable",
            format!("No worker is online with model `{model}`."),
            None,
            Some("no_worker"),
        ),
        ChatError::Route(RouteError::AllWorkersUnhealthy(model)) => openai_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "service_unavailable",
            format!("Workers for `{model}` are not accepting requests (battery/thermal)."),
            None,
            Some("worker_unhealthy"),
        ),
        ChatError::Route(RouteError::AllWorkersBusy(model)) => openai_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "service_unavailable",
            format!("Workers for `{model}` are busy switching models."),
            None,
            Some("worker_busy"),
        ),
        ChatError::Link(LinkError::Offline(device)) => openai_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "service_unavailable",
            format!("Worker {device:?} is not connected."),
            None,
            Some("worker_unavailable"),
        ),
        ChatError::Link(LinkError::Busy(device)) => openai_error(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limit_error",
            format!("Worker {device:?} cannot accept more requests right now."),
            None,
            Some("worker_busy"),
        ),
        ChatError::Load(message) => openai_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "service_unavailable",
            message,
            None,
            Some("model_load_failed"),
        ),
        ChatError::LoadTimeout => openai_error(
            StatusCode::GATEWAY_TIMEOUT,
            "timeout",
            "Loading the model on the worker timed out.",
            None,
            Some("model_load_timeout"),
        ),
        ChatError::Timeout => openai_error(
            StatusCode::GATEWAY_TIMEOUT,
            "timeout",
            "The worker did not answer in time.",
            None,
            Some("worker_timeout"),
        ),
        ChatError::Disconnected => openai_error(
            StatusCode::BAD_GATEWAY,
            "server_error",
            "The worker connection closed.",
            None,
            Some("worker_disconnected"),
        ),
    }
}

/// Map an embedding failure onto the OpenAI error shape (same wire contract as chat).
pub(crate) fn embed_error_response(err: EmbedError) -> Response {
    chat_error_response(err.into())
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

#[derive(Debug, Clone, Serialize)]
pub struct ControlError {
    pub error: String,
}

pub(crate) fn bad_request(message: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(ControlError {
            error: message.to_owned(),
        }),
    )
        .into_response()
}

pub(crate) fn conflict(message: &str) -> Response {
    (
        StatusCode::CONFLICT,
        Json(ControlError {
            error: message.to_owned(),
        }),
    )
        .into_response()
}

pub(crate) fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(ControlError {
            error: "unauthorized".to_owned(),
        }),
    )
        .into_response()
}

pub(crate) fn internal(message: impl Into<String>) -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(ControlError {
            error: message.into(),
        }),
    )
        .into_response()
}

pub(crate) fn device_not_found(device_id: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(ControlError {
            error: format!("device {device_id:?} is not paired"),
        }),
    )
        .into_response()
}

pub(crate) fn link_error(err: LinkError) -> Response {
    let status = match err {
        LinkError::Offline(_) => StatusCode::NOT_FOUND,
        LinkError::Busy(_) => StatusCode::TOO_MANY_REQUESTS,
    };
    (
        status,
        Json(ControlError {
            error: err.to_string(),
        }),
    )
        .into_response()
}

pub(crate) fn model_not_found(model_id: &str) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(ControlError {
            error: format!("model {model_id:?} not found"),
        }),
    )
        .into_response()
}

pub(crate) fn download_error(err: DownloadError) -> Response {
    let status = match &err {
        DownloadError::AlreadyActive(_)
        | DownloadError::AlreadyPresent(_)
        | DownloadError::Busy(_)
        | DownloadError::InUse(_) => StatusCode::CONFLICT,
        DownloadError::Quota { .. } => StatusCode::INSUFFICIENT_STORAGE,
        DownloadError::InvalidManifest { .. } | DownloadError::UnknownSource(_) => {
            StatusCode::BAD_REQUEST
        }
        DownloadError::Io(_) | DownloadError::Json(_) | DownloadError::Http(_) => {
            StatusCode::INTERNAL_SERVER_ERROR
        }
    };
    (
        status,
        Json(ControlError {
            error: err.to_string(),
        }),
    )
        .into_response()
}

/// Require `Authorization: Bearer <pairing token>`.
pub(crate) fn openai_error(
    status: StatusCode,
    kind: &str,
    message: impl Into<String>,
    param: Option<&str>,
    code: Option<&str>,
) -> Response {
    (status, Json(ErrorResponse::new(kind, message, param, code))).into_response()
}

pub(crate) fn control_error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(serde_json::json!({ "error": message.into() }))).into_response()
}

pub(crate) fn kb_error(err: KbError) -> Response {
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
        KbError::Db(err) => control_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
        KbError::Io(err) => control_error(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    }
}

/// Map a domain [`KbServiceError`] onto the wire envelope used by KB endpoints.
///
/// Both `/v1/kb/query` and `/control/kb/query` historically returned the
/// OpenAI-shaped query errors; control management endpoints return
/// `ControlError` for validation and `chat_error_response` for worker embeds.
pub fn kb_service_error_response(err: KbServiceError) -> Response {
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
        KbServiceError::Kb(err) => kb_error(err),
        KbServiceError::Chat(err) => chat_error_response(err),
        KbServiceError::Embed(err) => embed_error_response(err),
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
