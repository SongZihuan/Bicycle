//! OpenAI-compatible embeddings (`POST /v1/embeddings`).

use axum::{
    Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use bicycle_protocol::{
    openai::{
        Base64Embedding, Base64EmbeddingVector, CreateBase64EmbeddingResponse,
        CreateEmbeddingResponse, Embedding, EmbeddingUsage, OBJECT_EMBEDDING, OBJECT_LIST,
        embedding_is_tokens, embedding_texts, encode_base64, wants_base64,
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
    OpenAiJson(req): OpenAiJson<bicycle_protocol::openai::EmbeddingsRequest>,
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
    if embedding_is_tokens(&req.input) {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "Token ID inputs are not supported; send text instead.",
            Some("input"),
            Some("unsupported_parameter"),
        );
    }
    let Some(inputs) = embedding_texts(&req.input) else {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            "`input` must be a non-empty string or a non-empty array of non-empty strings.",
            Some("input"),
            Some("invalid_value"),
        );
    };

    let as_base64 = wants_base64(&req);
    let dimensions = req.dimensions;
    let model_name = req.model.clone();
    let worker_request = EmbedRequest {
        model_id: req.model,
        inputs,
    };

    let embed_response = match dispatch_embed(&state.inference(), &worker_request).await {
        Ok(response) => response,
        Err(err) => return embed_error_response(err),
    };

    let prompt_tokens = embed_response.prompt_tokens;
    let usage = EmbeddingUsage {
        prompt_tokens,
        total_tokens: prompt_tokens,
    };
    if as_base64 {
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
                Base64Embedding {
                    object: OBJECT_EMBEDDING.to_owned(),
                    index: frame.index,
                    embedding: Base64EmbeddingVector(encode_base64(&vector)),
                }
            })
            .collect();
        Json(CreateBase64EmbeddingResponse {
            object: OBJECT_LIST.to_owned(),
            model: model_name,
            data,
            usage,
        })
        .into_response()
    } else {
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
                Embedding {
                    object: OBJECT_EMBEDDING.to_owned(),
                    index: frame.index,
                    embedding: vector,
                }
            })
            .collect();
        Json(CreateEmbeddingResponse {
            object: OBJECT_LIST.to_owned(),
            model: model_name,
            data,
            usage,
        })
        .into_response()
    }
}
