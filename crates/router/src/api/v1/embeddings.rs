//! OpenAI-compatible embeddings (`POST /v1/embeddings`).

use axum::{
    Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use bicycle_protocol::{
    openai::{
        EmbeddingObject, EmbeddingValue, EmbeddingsRequest, EmbeddingsResponse, EmbeddingsUsage,
        OBJECT_EMBEDDING, OBJECT_LIST,
    },
    v1::EmbedRequest,
};

use crate::{
    api::{
        OpenAiJson,
        errors::{embed_error_response, openai_error},
    },
    inference::embeddings::dispatch_embed,
    state::AppState,
};

/// `POST /v1/embeddings`: embed one or many inputs.
pub async fn embeddings(
    State(state): State<AppState>,
    OpenAiJson(req): OpenAiJson<EmbeddingsRequest>,
) -> Response {
    if state.repo.get(&req.model).is_none() {
        return openai_error(
            StatusCode::NOT_FOUND,
            "invalid_request_error",
            format!("The model `{}` does not exist.", req.model),
            Some("model"),
            Some("model_not_found"),
        );
    }
    if req.input.is_tokens() {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "Token ID inputs are not supported; send text instead.",
            Some("input"),
            Some("unsupported_parameter"),
        );
    }
    let Some(inputs) = req.texts() else {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "`input` must be a non-empty string or a non-empty array of non-empty strings.",
            Some("input"),
            Some("invalid_value"),
        );
    };

    let as_base64 = req.wants_base64();
    let dimensions = req.dimensions;
    let worker_request = EmbedRequest {
        model_id: req.model.clone(),
        inputs,
    };

    let embed_response = match dispatch_embed(&state.inference(), &worker_request).await {
        Ok(response) => response,
        Err(err) => return embed_error_response(err),
    };

    let data = embed_response
        .embeddings
        .into_iter()
        .map(|frame| {
            let mut vector = frame.vector;
            if let Some(dimensions) = dimensions
                && vector.len() > dimensions as usize
            {
                vector.truncate(dimensions as usize);
            }
            EmbeddingObject {
                object: OBJECT_EMBEDDING.to_owned(),
                index: frame.index,
                embedding: EmbeddingValue::from_vector(vector, as_base64),
            }
        })
        .collect();

    Json(EmbeddingsResponse {
        object: OBJECT_LIST.to_owned(),
        data,
        model: req.model,
        usage: EmbeddingsUsage {
            prompt_tokens: embed_response.prompt_tokens,
            total_tokens: embed_response.prompt_tokens,
        },
    })
    .into_response()
}
