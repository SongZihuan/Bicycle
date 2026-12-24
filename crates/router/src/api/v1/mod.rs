//! `/v1/*` API-key-protected OpenAI- and Anthropic-compatible endpoints.

use axum::http::StatusCode;
pub mod anthropic;
pub mod chat;
pub mod completions;
pub mod conversations;
pub mod embeddings;
pub mod kb;
pub mod models;
pub mod responses;

use crate::api::errors::openai_error;
use axum::response::Response;
use axum::{
    Router, middleware,
    routing::{get, post},
};

use crate::{api::auth::require_api_key, state::AppState};

pub fn routes(state: &AppState) -> Router<AppState> {
    Router::new()
        // Models.
        .route("/v1/models", get(models::list_models))
        .route("/v1/models/{model_id}", get(models::get_model))
        // Inference.
        .route("/v1/chat/completions", post(chat::chat_completions))
        .route("/v1/messages", post(anthropic::messages))
        .route("/v1/messages/count_tokens", post(anthropic::count_tokens))
        .route("/v1/responses", post(responses::responses))
        .route(
            "/v1/responses/{response_id}",
            get(responses::retrieve_response).delete(responses::delete_response),
        )
        .route(
            "/v1/responses/{response_id}/cancel",
            post(responses::cancel_response),
        )
        .route(
            "/v1/responses/{response_id}/input_items",
            get(responses::list_response_input_items),
        )
        .route("/v1/completions", post(completions::completions))
        .route("/v1/embeddings", post(embeddings::embeddings))
        // Knowledge base assistant: retrieval + cited answer.
        .route("/v1/kb/query", post(kb::query))
        // Known but unsupported OpenAI surface: a structured error beats a
        // bare 404 from the router's fallback.
        .route("/v1/moderations", post(unsupported_endpoint))
        .route("/v1/images/generations", post(unsupported_endpoint))
        .route("/v1/images/edits", post(unsupported_endpoint))
        .route("/v1/images/variations", post(unsupported_endpoint))
        .route("/v1/audio/speech", post(unsupported_endpoint))
        .route("/v1/audio/transcriptions", post(unsupported_endpoint))
        .route("/v1/audio/translations", post(unsupported_endpoint))
        // Conversations (durable sessions).
        .route(
            "/v1/conversations",
            get(conversations::list_conversations).post(conversations::create_conversation),
        )
        .route(
            "/v1/conversations/{id}",
            get(conversations::get_conversation)
                .post(conversations::update_conversation)
                .patch(conversations::update_conversation)
                .delete(conversations::delete_conversation),
        )
        .route(
            "/v1/conversations/{id}/items",
            get(conversations::list_items).post(conversations::create_items),
        )
        .route(
            "/v1/conversations/{id}/items/{item_id}",
            get(conversations::get_item).delete(conversations::delete_item),
        )
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_api_key,
        ))
}

/// 501 for OpenAI endpoints this stack cannot serve (images, audio,
/// moderations): the generation workers only run text-in/text-out GGUF models.
pub async fn unsupported_endpoint() -> Response {
    openai_error(
        StatusCode::NOT_IMPLEMENTED,
        "invalid_request_error",
        "This endpoint is not supported: Bicycle workers serve text generation and embeddings only (images, audio and moderations need model types the router cannot run).",
        None,
        Some("not_supported"),
    )
}
