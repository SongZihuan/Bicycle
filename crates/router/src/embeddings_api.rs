//! OpenAI-compatible embeddings (`POST /v1/embeddings`).
//!
//! Batches of one or many inputs are routed to a worker running the model and
//! embedded in a single pass; the reply is one `EmbedResponse` frame. There
//! is no streaming variant in the OpenAI API.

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
    v1::{EmbedRequest, EmbedResponse, router_message, worker_message},
};
use tokio::time;

use crate::{
    chat::{ChatError, MAX_PLACEMENT_RETRIES, ensure_model_ready},
    http::{AppState, OpenAiJson, chat_error_response, openai_error},
    scheduler::RouteRequest,
    worker_link::RequestKind,
};

/// Scheduler session key for embedding batches. Embeddings carry no chat
/// state, so all of them share one placement slot per device.
const EMBED_SESSION_ID: &str = "embeddings";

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

    let embed_response = match dispatch_embed(&state, &worker_request).await {
        Ok(response) => response,
        Err(err) => return chat_error_response(err),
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

/// Route an embedding batch and wait for the worker's single reply frame.
///
/// Shared with the knowledge base, which embeds documents and queries on the
/// same worker pool.
pub(crate) async fn dispatch_embed(
    state: &AppState,
    request: &EmbedRequest,
) -> Result<EmbedResponse, ChatError> {
    let model_id = request.model_id.clone();
    let mut excluded: Vec<String> = Vec::new();
    let mut attempts = 0usize;

    loop {
        let (decision, switch, lease) = {
            let mut scheduler = state.scheduler.lock().await;
            let (decision, switch) = scheduler.route_and_hold_switch(
                &RouteRequest {
                    session_id: EMBED_SESSION_ID.to_owned(),
                    model_id: model_id.clone(),
                    preferred_device: None,
                },
                &excluded,
            )?;
            let lease = scheduler.reserve(&decision.device_id);
            (decision, switch, lease)
        };
        let device_id = decision.device_id.clone();

        // A worker without an embedding engine cannot serve this request:
        // skip it like any other unsuitable device. When nothing else is
        // left, the router fails fast instead of dispatching into an error.
        if !state.workers.supports_embeddings(&device_id).await {
            excluded.push(device_id.clone());
            state
                .scheduler
                .lock()
                .await
                .release_session(EMBED_SESSION_ID);
            if attempts >= MAX_PLACEMENT_RETRIES {
                return Err(ChatError::Worker {
                    code: bicycle_protocol::v1::ErrorCode::Internal as i32,
                    message: format!("worker {device_id:?} does not support embeddings"),
                });
            }
            attempts += 1;
            continue;
        }

        if decision.needs_load {
            // Held across the load so the worker stays unroutable even if
            // this request is cancelled.
            let result = {
                let _switch = switch;
                ensure_model_ready(state, &device_id, &model_id).await
            };
            if let Err(err) = result {
                excluded.push(device_id);
                state
                    .scheduler
                    .lock()
                    .await
                    .release_session(EMBED_SESSION_ID);
                if attempts >= MAX_PLACEMENT_RETRIES {
                    return Err(err);
                }
                attempts += 1;
                continue;
            }
        }

        let mut generation = match state
            .workers
            .dispatch(
                &device_id,
                RequestKind::Embed,
                router_message::Body::Embed(request.clone()),
            )
            .await
        {
            Ok(generation) => generation,
            Err(err) => {
                excluded.push(device_id);
                state
                    .scheduler
                    .lock()
                    .await
                    .release_session(EMBED_SESSION_ID);
                if attempts >= MAX_PLACEMENT_RETRIES {
                    return Err(ChatError::Link(err));
                }
                attempts += 1;
                continue;
            }
        };
        // The lease lives with the generation and is released when it ends.
        if let Some(lease) = lease {
            generation.hold(lease);
        }

        // The first frame is terminal: either the embeddings or an error.
        return match time::timeout(
            std::time::Duration::from_secs(state.config.api.ttft_timeout_secs),
            generation.next(),
        )
        .await
        {
            Ok(Some(frame)) => match frame.body {
                Some(worker_message::Body::EmbedResponse(response)) => Ok(response),
                Some(worker_message::Body::Error(error)) => Err(ChatError::Worker {
                    code: error.code,
                    message: error.message,
                }),
                _ => Err(ChatError::Worker {
                    code: bicycle_protocol::v1::ErrorCode::Protocol as i32,
                    message: "unexpected frame from worker".into(),
                }),
            },
            Ok(None) => Err(ChatError::Disconnected),
            Err(_) => Err(ChatError::Timeout),
        };
    }
}
