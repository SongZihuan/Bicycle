//! Embedding placement and dispatch on the worker pool (domain layer).
//!
//! Shared by `POST /v1/embeddings`, knowledge-base ingestion/queries and
//! router-side tools. Knows nothing about HTTP.

use bicycle_protocol::v1::{EmbedRequest, EmbedResponse, router_message, worker_message};
use tokio::time;

use crate::inference::InferenceContext;
use crate::{
    control::nodes::scheduler::{RouteError, RouteRequest},
    control::nodes::worker_link::{LinkError, RequestKind},
    inference::chat::{ChatError, MAX_PLACEMENT_RETRIES, ensure_model_ready},
};

/// Domain failure of an embedding dispatch (independent of chat generation).
#[derive(Debug, thiserror::Error)]
pub enum EmbedError {
    #[error(transparent)]
    Route(#[from] RouteError),
    #[error(transparent)]
    Link(#[from] LinkError),
    #[error("{message}")]
    Worker { code: i32, message: String },
    #[error("{0}")]
    Load(String),
    #[error("loading the model timed out")]
    LoadTimeout,
    #[error("the worker did not answer in time")]
    Timeout,
    #[error("the worker connection closed")]
    Disconnected,
}

impl From<ChatError> for EmbedError {
    fn from(err: ChatError) -> Self {
        match err {
            ChatError::Route(err) => Self::Route(err),
            ChatError::Link(err) => Self::Link(err),
            ChatError::Worker { code, message } => Self::Worker { code, message },
            ChatError::Load(message) => Self::Load(message),
            ChatError::LoadTimeout => Self::LoadTimeout,
            ChatError::Timeout => Self::Timeout,
            ChatError::Disconnected => Self::Disconnected,
        }
    }
}

impl From<EmbedError> for ChatError {
    fn from(err: EmbedError) -> Self {
        match err {
            EmbedError::Route(err) => Self::Route(err),
            EmbedError::Link(err) => Self::Link(err),
            EmbedError::Worker { code, message } => Self::Worker { code, message },
            EmbedError::Load(message) => Self::Load(message),
            EmbedError::LoadTimeout => Self::LoadTimeout,
            EmbedError::Timeout => Self::Timeout,
            EmbedError::Disconnected => Self::Disconnected,
        }
    }
}

/// Scheduler session key for embedding batches. Embeddings carry no chat
/// ctx, so all of them share one placement slot per device.
const EMBED_SESSION_ID: &str = "embeddings";

/// Route an embedding batch and wait for the worker's single reply frame.
///
/// Shared with the knowledge base, which embeds documents and queries on the
/// same worker pool.
pub async fn dispatch_embed(
    ctx: &InferenceContext,
    request: &EmbedRequest,
) -> Result<EmbedResponse, EmbedError> {
    dispatch_embed_on(ctx, request, None).await
}

/// Like [`dispatch_embed`], preferring `preferred_device` when it can serve
/// `request.model_id` (falls back to the normal placement pool when busy,
/// offline or lacking the model).
pub async fn dispatch_embed_on(
    ctx: &InferenceContext,
    request: &EmbedRequest,
    preferred_device: Option<String>,
) -> Result<EmbedResponse, EmbedError> {
    let model_id = request.model_id.clone();
    let mut excluded: Vec<String> = Vec::new();
    let mut attempts = 0usize;

    loop {
        let (decision, switch, lease) = {
            let mut scheduler = ctx.scheduler.lock().await;
            let (decision, switch) = scheduler.route_and_hold_switch(
                &RouteRequest {
                    session_id: EMBED_SESSION_ID.to_owned(),
                    model_id: model_id.clone(),
                    preferred_device: preferred_device.clone(),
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
        if !ctx.workers.supports_embeddings(&device_id).await {
            excluded.push(device_id.clone());
            ctx.scheduler.lock().await.release_session(EMBED_SESSION_ID);
            if attempts >= MAX_PLACEMENT_RETRIES {
                return Err(EmbedError::Worker {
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
                ensure_model_ready(ctx, &device_id, &model_id).await
            };
            if let Err(err) = result.map_err(EmbedError::from) {
                excluded.push(device_id);
                ctx.scheduler.lock().await.release_session(EMBED_SESSION_ID);
                if attempts >= MAX_PLACEMENT_RETRIES {
                    return Err(err);
                }
                attempts += 1;
                continue;
            }
        }

        let mut generation = match ctx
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
                ctx.scheduler.lock().await.release_session(EMBED_SESSION_ID);
                if attempts >= MAX_PLACEMENT_RETRIES {
                    return Err(EmbedError::Link(err));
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
            std::time::Duration::from_secs(ctx.config.api.ttft_timeout_secs),
            generation.next(),
        )
        .await
        {
            Ok(Some(frame)) => match frame.body {
                Some(worker_message::Body::EmbedResponse(response)) => Ok(response),
                Some(worker_message::Body::Error(error)) => Err(EmbedError::Worker {
                    code: error.code,
                    message: error.message,
                }),
                _ => Err(EmbedError::Worker {
                    code: bicycle_protocol::v1::ErrorCode::Protocol as i32,
                    message: "unexpected frame from worker".into(),
                }),
            },
            Ok(None) => Err(EmbedError::Disconnected),
            Err(_) => Err(EmbedError::Timeout),
        };
    }
}
