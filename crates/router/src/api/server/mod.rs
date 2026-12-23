//! llama.cpp `llama-server`-style HTTP endpoints layered onto the router.
//!
//! Models the native (non-OpenAI) surface of `third_party/llama.cpp/tools/server`
//! (`/completion`, `/props`, `/slots`, `/metrics`, `/embedding`, `/rerank`,
//! `/infill`, `/apply-template`, `/models/load` …) alongside aliases for the
//! non-`/v1` OpenAI routes, while keeping Bicycle's existing phone-facing
//! `GET /models` manifest list and `/healthz` intact.
//!
//! Where Bicycle's worker protocol exposes a capability, requests run on local
//! workers (or matching upstreams). Capabilities the worker RPC cannot express
//! (vocabulary tokenization, KV-slot file persistence, LoRA hot-swap, TTS) return
//! llama-server's native structured error envelope instead of fabricated data.

pub mod completion;
pub mod info;
pub mod models;
pub mod template;
pub mod vectors;

use axum::{
    Json, Router, middleware,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::json;

use crate::{
    api::{auth::require_api_key, errors::openai_error, v1},
    state::AppState,
};
use axum::http::StatusCode;

/// Build llama-server routes: public health probes plus API-key-protected native endpoints.
pub fn routes(state: &AppState) -> Router<AppState> {
    let public = Router::new()
        .route("/health", get(info::health))
        .route("/v1/health", get(info::health));

    let protected = Router::new()
        .route("/completion", post(completion::completion))
        .route("/completions", post(completion::completion))
        .route("/infill", post(completion::infill))
        .route("/props", get(info::get_props).post(info::post_props))
        .route("/slots", get(info::get_slots))
        .route("/slots/{id_slot}", post(info::post_slot_action))
        .route("/metrics", get(info::get_metrics))
        .route(
            "/lora-adapters",
            get(info::get_lora_adapters).post(info::post_lora_adapters),
        )
        .route("/embedding", post(vectors::embedding))
        .route("/embeddings", post(vectors::embedding))
        .route("/rerank", post(vectors::rerank))
        .route("/reranking", post(vectors::rerank))
        .route("/v1/rerank", post(vectors::rerank))
        .route("/v1/reranking", post(vectors::rerank))
        .route("/apply-template", post(template::apply_template))
        .route("/tokenize", post(template::tokenize))
        .route("/detokenize", post(template::detokenize))
        .route(
            "/chat/completions/input_tokens",
            post(template::chat_input_tokens),
        )
        .route(
            "/v1/chat/completions/input_tokens",
            post(template::chat_input_tokens),
        )
        .route(
            "/responses/input_tokens",
            post(template::responses_input_tokens),
        )
        .route(
            "/v1/responses/input_tokens",
            post(template::responses_input_tokens),
        )
        .route(
            "/v1/chat/completions/control",
            post(info::chat_completions_control),
        )
        .route("/models/load", post(models::load_model))
        .route("/models/unload", post(models::unload_model))
        .route(
            "/models",
            post(models::create_model).delete(models::delete_model),
        )
        .route("/models/sse", get(models::models_sse))
        .route("/models/status", get(models::list_models_status))
        // Non-/v1 aliases that llama-server registers next to the /v1 routes.
        .route("/chat/completions", post(chat_completions_alias))
        .route("/responses", post(responses_alias))
        .route("/tts", post(native_tts_unsupported))
        .route("/audio/speech", post(native_tts_unsupported))
        .route(
            "/audio/transcriptions",
            post(audio_transcriptions_unsupported),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_api_key,
        ));

    public.merge(protected)
}

async fn chat_completions_alias(
    axum::extract::State(state): axum::extract::State<AppState>,
    crate::api::OpenAiJson(req): crate::api::OpenAiJson<
        bicycle_protocol::openai::CreateChatCompletionRequest,
    >,
) -> Response {
    v1::chat::chat_completions(axum::extract::State(state), crate::api::OpenAiJson(req)).await
}

async fn responses_alias(
    axum::extract::State(state): axum::extract::State<AppState>,
    crate::api::OpenAiJson(req): crate::api::OpenAiJson<
        bicycle_protocol::responses::CreateResponse,
    >,
) -> Response {
    v1::responses::responses(axum::extract::State(state), crate::api::OpenAiJson(req)).await
}

async fn native_tts_unsupported() -> Response {
    not_supported(
        "Text-to-speech is not supported: Bicycle workers serve text generation and embeddings only.",
    )
}

async fn audio_transcriptions_unsupported() -> Response {
    openai_error(
        StatusCode::NOT_IMPLEMENTED,
        "invalid_request_error",
        "This endpoint is not supported: audio transcription needs model types the router cannot run.",
        None,
        Some("not_supported"),
    )
}

/// llama-server native error envelope: `{"error": {"code", "message", "type"}}`.
pub fn native_error(status: StatusCode, kind: &str, message: impl Into<String>) -> Response {
    (
        status,
        Json(json!({
            "error": {
                "code": status.as_u16(),
                "message": message.into(),
                "type": kind,
            }
        })),
    )
        .into_response()
}

pub fn invalid_request(message: impl Into<String>) -> Response {
    native_error(StatusCode::BAD_REQUEST, "invalid_request_error", message)
}

pub fn not_supported(message: impl Into<String>) -> Response {
    native_error(StatusCode::NOT_IMPLEMENTED, "not_supported_error", message)
}

pub fn not_found(message: impl Into<String>) -> Response {
    native_error(StatusCode::NOT_FOUND, "not_found_error", message)
}

pub fn unavailable(message: impl Into<String>) -> Response {
    native_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "unavailable_error",
        message,
    )
}

/// JSON body extractor returning llama-server's native error shape on failure.
pub struct LlamaJson<T>(pub T);

impl<S, T> axum::extract::FromRequest<S> for LlamaJson<T>
where
    S: Send + Sync,
    T: serde::de::DeserializeOwned,
{
    type Rejection = Response;

    async fn from_request(req: axum::extract::Request, state: &S) -> Result<Self, Self::Rejection> {
        use axum::extract::rejection::JsonRejection;

        Json::<T>::from_request(req, state)
            .await
            .map(|Json(value)| Self(value))
            .map_err(|err| {
                let status = match &err {
                    JsonRejection::MissingJsonContentType(_) => StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    JsonRejection::JsonSyntaxError(_) | JsonRejection::JsonDataError(_) => {
                        StatusCode::BAD_REQUEST
                    }
                    _ => err.status(),
                };
                native_error(status, "invalid_request_error", err.body_text())
            })
    }
}

/// Default model when a native endpoint omits `model`: an active worker model,
/// else the first repository manifest.
pub async fn default_model_id(state: &AppState, requested: Option<&str>) -> Option<String> {
    if let Some(model) = requested.map(str::trim).filter(|m| !m.is_empty()) {
        return Some(model.to_owned());
    }
    for status in state.workers.list().await {
        if !status.active_model.is_empty() {
            return Some(status.active_model);
        }
    }
    state
        .repo
        .list_by_type(bicycle_protocol::manifest::ModelType::Chat)
        .first()
        .map(|manifest| manifest.id.clone())
}

/// Default embedding model for native `/embeddings` and `/rerank`: explicit
/// `model` > an online worker's active embedding model > the PC repository's
/// preferred embedding model. Never falls back to a chat model.
pub async fn default_embedding_model_id(
    state: &AppState,
    requested: Option<&str>,
) -> Option<String> {
    if let Some(model) = requested.map(str::trim).filter(|m| !m.is_empty()) {
        return Some(model.to_owned());
    }
    let repo = &state.repo;
    for status in state.workers.list().await {
        if !status.active_model.is_empty()
            && repo
                .get(&status.active_model)
                .is_some_and(|manifest| manifest.is_embedding())
        {
            return Some(status.active_model);
        }
    }
    repo.default_embedding_model().map(|manifest| manifest.id)
}

/// Rough input token estimate used by `*/input_tokens` endpoints (same heuristic
/// as local `/v1/messages/count_tokens`).
pub fn estimate_text_tokens(text: &str) -> u64 {
    u64::try_from(bicycle_llm::context::estimate_tokens(text)).unwrap_or(u64::MAX)
}

/// Status and native error type for a chat failure (shared by unary and SSE errors).
pub fn chat_error_status(err: &crate::inference::chat::ChatError) -> (StatusCode, &'static str) {
    use bicycle_protocol::v1::ErrorCode;

    if matches!(
        err,
        crate::inference::chat::ChatError::Worker { code, .. }
            if *code == ErrorCode::ContextOverflow as i32
    ) {
        return (StatusCode::BAD_REQUEST, "exceed_context_size_error");
    }
    let status = match err {
        crate::inference::chat::ChatError::Route(_) => StatusCode::SERVICE_UNAVAILABLE,
        crate::inference::chat::ChatError::Timeout
        | crate::inference::chat::ChatError::LoadTimeout => StatusCode::GATEWAY_TIMEOUT,
        crate::inference::chat::ChatError::Worker { code, .. } if *code == 400 => {
            StatusCode::BAD_REQUEST
        }
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    let kind = if status.is_server_error() {
        "server_error"
    } else {
        "invalid_request_error"
    };
    (status, kind)
}

/// Shared error mapping for chat/embed failures to the native llama-server shape.
pub fn chat_error_native(err: crate::inference::chat::ChatError) -> Response {
    let (status, kind) = chat_error_status(&err);
    native_error(status, kind, err.to_string())
}

pub fn embed_error_native(err: crate::inference::embeddings::EmbedError) -> Response {
    let status = match &err {
        crate::inference::embeddings::EmbedError::Route(_) => StatusCode::SERVICE_UNAVAILABLE,
        crate::inference::embeddings::EmbedError::Timeout
        | crate::inference::embeddings::EmbedError::LoadTimeout => StatusCode::GATEWAY_TIMEOUT,
        crate::inference::embeddings::EmbedError::Worker { code, .. }
            if *code == bicycle_protocol::v1::ErrorCode::ContextOverflow as i32 =>
        {
            StatusCode::BAD_REQUEST
        }
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    let kind = if matches!(
        &err,
        crate::inference::embeddings::EmbedError::Worker { code, .. }
            if *code == bicycle_protocol::v1::ErrorCode::ContextOverflow as i32
    ) {
        "exceed_context_size_error"
    } else if status.is_server_error() {
        "server_error"
    } else {
        "invalid_request_error"
    };
    native_error(status, kind, err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inference::chat::ChatError;

    #[test]
    fn context_overflow_maps_to_native_exceed_context_size_error() {
        let (status, kind) = chat_error_status(&ChatError::Worker {
            code: bicycle_protocol::v1::ErrorCode::ContextOverflow as i32,
            message: "context full".to_owned(),
        });
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(kind, "exceed_context_size_error");
    }
}
