//! External upstream provider routing and relay.
//!
//! Keeps upstream targets (`[[upstreams]]` in `config.toml`) behind the same
//! `/v1` surfaces as local workers: clients send OpenAI or Anthropic requests
//! to the router, and the router either passes them straight through to a
//! matching-protocol upstream or translates request, response and SSE frames.

pub mod translate;

use std::{
    convert::Infallible,
    io,
    pin::Pin,
    sync::{Arc, OnceLock},
    time::Duration,
};

use axum::{
    body::{Body, Bytes},
    http::{HeaderMap, StatusCode, header},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_stream::{Stream, StreamExt, wrappers::ReceiverStream};

use bicycle_protocol::{
    anthropic::MessageCreateParams,
    openai::{self, CreateChatCompletionRequest, CreateCompletionRequest, ErrorResponse},
    responses::{self as responses_wire, CreateResponse},
};

use crate::{
    config::{UpstreamKind, UpstreamProvider},
    control::{models::repo::ModelRepository, nodes::scheduler::RouteError},
    conversations::store::{SessionStore, StoredResponse},
    inference::{
        chat::ChatError,
        embeddings::EmbedError,
        upstream::translate::{SseConverter, SseFrame, SseParser},
    },
};

/// Anthropic API version header sent to Anthropic upstreams.
pub const ANTHROPIC_VERSION: &str = "2023-06-01";

type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, reqwest::Error>> + Send>>;

/// Where a `/v1` model request should run.
#[derive(Debug)]
pub enum ModelTarget<'a> {
    /// Serve on local workers; `fallback` relays to an upstream when no worker
    /// can serve the model (before any response bytes are sent).
    Local {
        fallback: Option<&'a UpstreamProvider>,
    },
    /// Relay directly to this upstream provider.
    Upstream(&'a UpstreamProvider),
    /// Neither local repository nor any upstream claims this model.
    Unknown,
}

/// Find an upstream for `model`: exact `models` / `model_map` match first, then
/// a `"*"` wildcard provider (in configuration order).
pub fn match_upstream<'a>(
    providers: &'a [UpstreamProvider],
    model: &str,
) -> Option<&'a UpstreamProvider> {
    providers
        .iter()
        .find(|provider| provider.serves_exact(model))
        .or_else(|| {
            providers
                .iter()
                .find(|provider| provider.models.iter().any(|m| m == "*"))
        })
}

/// Decide whether a model is handled locally or relayed upstream.
pub fn resolve_target<'a>(
    providers: &'a [UpstreamProvider],
    repo: &ModelRepository,
    model: &str,
) -> ModelTarget<'a> {
    let matched = match_upstream(providers, model);
    let is_local = repo.get(model).is_some();
    if !is_local {
        return match matched {
            Some(provider) => ModelTarget::Upstream(provider),
            None => ModelTarget::Unknown,
        };
    }
    if let Some(provider) = matched.filter(|provider| provider.prefer) {
        return ModelTarget::Upstream(provider);
    }
    ModelTarget::Local { fallback: matched }
}

/// Local placement failures where falling back to an upstream makes sense:
/// no connected worker has the model, all candidate workers are unhealthy or
/// busy, or the chosen worker went offline before generation started.
pub fn can_fallback_to_upstream(err: &ChatError) -> bool {
    matches!(
        err,
        ChatError::Route(
            RouteError::NoWorkerForModel(_)
                | RouteError::AllWorkersUnhealthy(_)
                | RouteError::AllWorkersBusy(_)
        ) | ChatError::Link(crate::control::nodes::worker_link::LinkError::Offline(_))
    )
}

/// Same fallback check for embedding dispatch errors.
pub fn can_fallback_embed(err: &EmbedError) -> bool {
    matches!(
        err,
        EmbedError::Route(
            RouteError::NoWorkerForModel(_)
                | RouteError::AllWorkersUnhealthy(_)
                | RouteError::AllWorkersBusy(_)
        ) | EmbedError::Link(crate::control::nodes::worker_link::LinkError::Offline(_))
    )
}

/// Normalize `base_url` to a `<root>/v1` endpoint root (matches `bicycle-llm`).
pub fn api_root(base_url: &str) -> String {
    let base = base_url.trim().trim_end_matches('/');
    if base.ends_with("/v1") {
        base.to_owned()
    } else {
        format!("{base}/v1")
    }
}

fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        bicycle_protocol::tls::install_crypto_provider();
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .user_agent(concat!("bicycle-router/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("upstream HTTP client builds with static rustls config")
    })
}

/// Domain failure from an upstream HTTP call.
#[derive(Debug, thiserror::Error)]
pub enum UpstreamError {
    #[error("upstream HTTP {status}: {message}")]
    Status {
        status: u16,
        message: String,
        anthropic_kind: Option<String>,
    },
    #[error("upstream connection failed: {0}")]
    Transport(String),
    #[error("upstream did not start responding in time")]
    Timeout,
    #[error("invalid upstream response: {0}")]
    InvalidResponse(String),
}

impl UpstreamError {
    fn openai_status(&self) -> StatusCode {
        match self {
            Self::Status { status, .. } => {
                StatusCode::from_u16(*status).unwrap_or(StatusCode::BAD_GATEWAY)
            }
            Self::Timeout => StatusCode::GATEWAY_TIMEOUT,
            Self::Transport(_) | Self::InvalidResponse(_) => StatusCode::BAD_GATEWAY,
        }
    }

    fn openai_body(&self) -> ErrorResponse {
        match self {
            Self::Status {
                status, message, ..
            } => {
                let status = StatusCode::from_u16(*status).unwrap_or(StatusCode::BAD_GATEWAY);
                let kind = if status == StatusCode::TOO_MANY_REQUESTS {
                    "rate_limit_error"
                } else if status.is_client_error() {
                    "invalid_request_error"
                } else {
                    "server_error"
                };
                ErrorResponse::new(kind, message.clone(), None, Some("upstream_error"))
            }
            Self::Timeout => {
                ErrorResponse::new("timeout", self.to_string(), None, Some("upstream_timeout"))
            }
            Self::Transport(_) | Self::InvalidResponse(_) => ErrorResponse::new(
                "server_error",
                self.to_string(),
                None,
                Some("upstream_error"),
            ),
        }
    }

    fn anthropic_kind(&self) -> &'static str {
        match self {
            Self::Status { status: 429, .. } => "rate_limit_error",
            Self::Status { status, .. } if *status >= 500 => "overloaded_error",
            Self::Status { .. } => "invalid_request_error",
            Self::Timeout => "api_error",
            Self::Transport(_) | Self::InvalidResponse(_) => "api_error",
        }
    }

    pub fn into_openai_response(self) -> axum::response::Response {
        (self.openai_status(), axum::Json(self.openai_body())).into_response()
    }

    pub fn into_native_response(self) -> axum::response::Response {
        let status = self.openai_status();
        let kind = if status == StatusCode::TOO_MANY_REQUESTS {
            "rate_limit_error"
        } else if status.is_client_error() {
            "invalid_request_error"
        } else {
            "server_error"
        };
        let message = match &self {
            UpstreamError::Status { message, .. } => message.clone(),
            other => other.to_string(),
        };
        (
            status,
            axum::Json(json!({
                "error": {
                    "code": status.as_u16(),
                    "message": message,
                    "type": kind,
                }
            })),
        )
            .into_response()
    }

    pub fn into_anthropic_response(self) -> axum::response::Response {
        let kind = match &self {
            Self::Status {
                anthropic_kind: Some(kind),
                ..
            } if !kind.is_empty() => kind.clone(),
            _ => self.anthropic_kind().to_owned(),
        };
        let body = bicycle_protocol::anthropic::error_response(
            &kind,
            match &self {
                Self::Status { message, .. } => message.clone(),
                _ => self.to_string(),
            },
        );
        (self.openai_status(), axum::Json(body)).into_response()
    }
}

fn build_request(
    provider: &UpstreamProvider,
    endpoint: &str,
    body: Value,
) -> reqwest::RequestBuilder {
    let url = format!("{}{}", api_root(&provider.base_url), endpoint);
    build_url_request(provider, url, body)
}

/// Build an authenticated POST request to an exact upstream URL.
fn build_url_request(
    provider: &UpstreamProvider,
    url: String,
    body: Value,
) -> reqwest::RequestBuilder {
    let mut request = client().post(url).json(&body);
    match provider.kind {
        UpstreamKind::OpenAi => {
            if let Some(key) = provider.api_key() {
                request = request.bearer_auth(key);
            }
        }
        UpstreamKind::Anthropic => {
            request = request.header("anthropic-version", ANTHROPIC_VERSION);
            if let Some(key) = provider.api_key() {
                // Native Anthropic expects x-api-key; Bearer is accepted by
                // Anthropic-compatible gateways and custom auth proxies.
                request = request.header("x-api-key", &key).bearer_auth(key);
            }
        }
    }
    request
}

/// Send a JSON POST and verify a success status (otherwise parse upstream error).
async fn send_checked(
    provider: &UpstreamProvider,
    endpoint: &str,
    body: Value,
) -> Result<reqwest::Response, UpstreamError> {
    send_checked_with_hints(provider, endpoint, body, None).await
}

/// Client `anthropic-beta` / `anthropic-version` headers to forward on Anthropic upstream calls.
#[derive(Debug, Clone, Default)]
pub struct AnthropicHeaderHints {
    pub beta: Option<String>,
    pub version: Option<String>,
}

impl AnthropicHeaderHints {
    pub fn from_headers(headers: &HeaderMap) -> Self {
        Self {
            beta: headers
                .get("anthropic-beta")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned),
            version: headers
                .get("anthropic-version")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned),
        }
    }
}

async fn send_checked_with_hints(
    provider: &UpstreamProvider,
    endpoint: &str,
    body: Value,
    hints: Option<&AnthropicHeaderHints>,
) -> Result<reqwest::Response, UpstreamError> {
    let mut request = build_request(provider, endpoint, body)
        .build()
        .map_err(|err| UpstreamError::Transport(err.to_string()))?;
    if provider.kind == UpstreamKind::Anthropic
        && let Some(hints) = hints
    {
        if let Some(beta) = &hints.beta {
            request.headers_mut().insert(
                "anthropic-beta",
                axum::http::HeaderValue::from_str(beta)
                    .map_err(|err| UpstreamError::Transport(err.to_string()))?,
            );
        }
        if let Some(version) = &hints.version {
            request.headers_mut().insert(
                "anthropic-version",
                axum::http::HeaderValue::from_str(version)
                    .map_err(|err| UpstreamError::Transport(err.to_string()))?,
            );
        }
    }
    let timeout = Duration::from_secs(provider.timeout_secs.max(1));
    let response = tokio::time::timeout(timeout, client().execute(request))
        .await
        .map_err(|_| UpstreamError::Timeout)?
        .map_err(|err| UpstreamError::Transport(err.to_string()))?;
    check_upstream_response(response).await
}

async fn send_checked_builder(
    provider: &UpstreamProvider,
    request: reqwest::RequestBuilder,
) -> Result<reqwest::Response, UpstreamError> {
    let timeout = Duration::from_secs(provider.timeout_secs.max(1));
    let send = request.send();
    let response = tokio::time::timeout(timeout, send)
        .await
        .map_err(|_| UpstreamError::Timeout)?
        .map_err(|err| UpstreamError::Transport(err.to_string()))?;
    check_upstream_response(response).await
}

async fn check_upstream_response(
    response: reqwest::Response,
) -> Result<reqwest::Response, UpstreamError> {
    if response.status().is_success() {
        return Ok(response);
    }
    let status = response.status().as_u16();
    let bytes = response
        .bytes()
        .await
        .map_err(|err| UpstreamError::Transport(err.to_string()))?;
    let raw = String::from_utf8_lossy(&bytes);
    let parsed = serde_json::from_slice::<Value>(&bytes).ok();
    let message = parsed
        .as_ref()
        .and_then(|v| {
            v.pointer("/error/message")
                .and_then(Value::as_str)
                .or_else(|| v.get("message").and_then(Value::as_str))
        })
        .map(str::to_owned)
        .unwrap_or_else(|| truncate(&raw, 2000));
    let anthropic_kind = parsed
        .as_ref()
        .and_then(|v| v.pointer("/error/type").and_then(Value::as_str))
        .map(str::to_owned);
    Err(UpstreamError::Status {
        status,
        message,
        anthropic_kind,
    })
}

fn truncate(text: &str, max_chars: usize) -> String {
    let mut s: String = text.chars().take(max_chars).collect();
    if text.chars().count() > max_chars {
        s.push('…');
    }
    s
}

async fn read_json(resp: reqwest::Response) -> Result<Value, UpstreamError> {
    let bytes = resp
        .bytes()
        .await
        .map_err(|err| UpstreamError::Transport(err.to_string()))?;
    serde_json::from_slice(&bytes).map_err(|err| {
        UpstreamError::InvalidResponse(format!("{err}: {}", String::from_utf8_lossy(&bytes)))
    })
}

fn is_sse(resp: &reqwest::Response) -> bool {
    resp.headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("text/event-stream"))
}

/// Transparent raw SSE passthrough (native upstream ↔ native client protocol).
fn raw_sse_response(resp: reqwest::Response) -> Response {
    let headers = HeaderMap::from_iter([
        (
            header::CONTENT_TYPE,
            axum::http::HeaderValue::from_static("text/event-stream; charset=utf-8"),
        ),
        (
            header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("no-cache"),
        ),
        (
            axum::http::HeaderName::from_static("x-accel-buffering"),
            axum::http::HeaderValue::from_static("no"),
        ),
    ]);
    let stream = resp
        .bytes_stream()
        .map(|item| item.map_err(io::Error::other));
    (headers, Body::from_stream(stream)).into_response()
}

fn sse_event(frame: SseFrame) -> Event {
    // Field order matters for byte-level parity with `event: ...\ndata: ...`.
    match frame.event {
        Some(name) => Event::default().event(name).data(frame.data),
        None => Event::default().data(frame.data),
    }
}

/// Stream an upstream SSE body through a [`SseConverter`] into axum SSE events.
fn stream_through<S>(stream: ByteStream, mut converter: S) -> Response
where
    S: SseConverter + Send + 'static,
{
    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(32);
    tokio::spawn(async move {
        let mut stream = stream;
        let mut parser = SseParser::default();

        while let Some(item) = stream.next().await {
            let chunk = match item {
                Ok(chunk) => chunk,
                Err(err) => {
                    tracing::warn!(%err, "upstream SSE stream failed mid-flight");
                    for out in converter.fail("upstream stream interrupted") {
                        let _ = tx.send(Ok(sse_event(out))).await;
                    }
                    return;
                }
            };
            for frame in parser.feed(&chunk) {
                for out in converter.push(frame) {
                    if tx.send(Ok(sse_event(out))).await.is_err() {
                        return;
                    }
                }
            }
        }
        for frame in parser.flush() {
            for out in converter.push(frame) {
                if tx.send(Ok(sse_event(out))).await.is_err() {
                    return;
                }
            }
        }
        for out in converter.finish() {
            if tx.send(Ok(sse_event(out))).await.is_err() {
                break;
            }
        }
    });

    Sse::new(ReceiverStream::new(rx))
        .keep_alive(KeepAlive::default())
        .into_response()
}

// ============================================================================
// Surface relay entry points
// ============================================================================

/// Build an OpenAI chat body directly from the SDK request type.
fn chat_request_body(req: &CreateChatCompletionRequest, upstream_model: &str) -> Value {
    let mut value = serde_json::to_value(req).unwrap_or_else(|_| json!({}));
    value["model"] = Value::String(upstream_model.to_owned());
    value["stream"] = Value::Bool(openai::chat_is_streaming(req));
    value
}

/// `/v1/chat/completions` routed to an upstream.
pub async fn chat_completions(
    provider: &UpstreamProvider,
    req: &CreateChatCompletionRequest,
    upstream_model: &str,
    default_max_tokens: u32,
) -> Response {
    let public_model = req.model.as_str();
    match provider.kind {
        UpstreamKind::OpenAi => {
            let body = chat_request_body(req, upstream_model);
            match send_checked(provider, "/chat/completions", body).await {
                Ok(resp) => passthrough_or_json(resp).await,
                Err(err) => err.into_openai_response(),
            }
        }
        UpstreamKind::Anthropic => {
            let chat = chat_request_body(req, upstream_model);
            let body = match translate::chat_to_anthropic(&chat, upstream_model, default_max_tokens)
            {
                Ok(body) => body,
                Err(message) => {
                    return crate::api::errors::openai_error(
                        StatusCode::BAD_REQUEST,
                        "invalid_request_error",
                        message,
                        None,
                        Some("invalid_request"),
                    );
                }
            };
            match send_checked(provider, "/messages", body).await {
                Ok(resp) => {
                    if is_sse(&resp) {
                        stream_through(
                            Box::pin(resp.bytes_stream()),
                            translate::AnthropicToChatStream::new(
                                public_model,
                                openai::chat_include_usage(req),
                            ),
                        )
                    } else {
                        match read_json(resp).await.and_then(|msg| {
                            translate::anthropic_to_chat_message(
                                &msg,
                                public_model,
                                bicycle_protocol::time::now_unix(),
                            )
                            .map_err(UpstreamError::InvalidResponse)
                        }) {
                            Ok(chat_json) => axum::Json(chat_json).into_response(),
                            Err(err) => err.into_openai_response(),
                        }
                    }
                }
                Err(err) => err.into_openai_response(),
            }
        }
    }
}

async fn passthrough_or_json(resp: reqwest::Response) -> Response {
    if is_sse(&resp) {
        return raw_sse_response(resp);
    }
    match read_json(resp).await {
        Ok(value) => axum::Json(value).into_response(),
        Err(err) => err.into_openai_response(),
    }
}

/// Build an Anthropic `/v1/messages` body from SDK `MessageCreateParams` (extra
/// sampling keys retained by the SDK are preserved; `stream` comes from the HTTP body).
pub fn messages_request_body(
    req: &MessageCreateParams,
    upstream_model: &str,
    stream: bool,
) -> Value {
    let mut body = serde_json::to_value(req).unwrap_or_else(|_| json!({}));
    if let Some(map) = body.as_object_mut() {
        map.remove("session_id");
    }
    body["model"] = Value::String(upstream_model.to_owned());
    body["stream"] = Value::Bool(stream);
    body
}

/// `/v1/messages` routed to an upstream.
pub async fn messages(
    provider: &UpstreamProvider,
    req: &MessageCreateParams,
    stream: bool,
    upstream_model: &str,
    public_model: &str,
    default_max_tokens: u32,
    hints: Option<&AnthropicHeaderHints>,
) -> Response {
    match provider.kind {
        UpstreamKind::Anthropic => {
            let body = messages_request_body(req, upstream_model, stream);
            match send_checked_with_hints(provider, "/messages", body, hints).await {
                Ok(resp) => raw_passthrough_or_error(resp).await,
                Err(err) => err.into_anthropic_response(),
            }
        }
        UpstreamKind::OpenAi => {
            let mut anthropic_body = messages_request_body(req, upstream_model, stream);
            if let Some(max_tokens) = anthropic_body.get("max_tokens").and_then(Value::as_i64) {
                if max_tokens <= 0 {
                    anthropic_body["max_tokens"] = json!(default_max_tokens);
                }
            } else {
                anthropic_body["max_tokens"] = json!(default_max_tokens);
            }
            let chat_body = match translate::anthropic_to_chat(&anthropic_body, upstream_model) {
                Ok(body) => body,
                Err(message) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        axum::Json(bicycle_protocol::anthropic::error_response(
                            "invalid_request_error",
                            message,
                        )),
                    )
                        .into_response();
                }
            };
            match send_checked(provider, "/chat/completions", chat_body).await {
                Ok(resp) => {
                    if is_sse(&resp) {
                        stream_through(
                            Box::pin(resp.bytes_stream()),
                            translate::ChatToAnthropicStream::new(public_model),
                        )
                    } else {
                        match read_json(resp).await.and_then(|chat| {
                            translate::chat_to_anthropic_message(&chat, public_model)
                                .map_err(UpstreamError::InvalidResponse)
                        }) {
                            Ok(msg_json) => axum::Json(msg_json).into_response(),
                            Err(err) => err.into_anthropic_response(),
                        }
                    }
                }
                Err(err) => err.into_anthropic_response(),
            }
        }
    }
}

async fn raw_passthrough_or_error(resp: reqwest::Response) -> Response {
    if is_sse(&resp) {
        return raw_sse_response(resp);
    }
    match resp.bytes().await {
        Ok(bytes) => (
            [(header::CONTENT_TYPE, "application/json")],
            Body::from(bytes),
        )
            .into_response(),
        Err(err) => UpstreamError::Transport(err.to_string()).into_anthropic_response(),
    }
}

/// Build a native OpenAI `/responses` body from the SDK request, mapping the
/// public model id and explicit `stream` flag.
pub fn responses_request_body(req: &CreateResponse, upstream_model: &str) -> Value {
    let mut body = serde_json::to_value(req).unwrap_or_else(|_| json!({}));
    if let Some(map) = body.as_object_mut() {
        map.remove("session_id");
    }
    body["model"] = Value::String(upstream_model.to_owned());
    body["stream"] = Value::Bool(req.stream.unwrap_or(false));
    body
}

async fn cache_response_record(sessions: Option<&Arc<SessionStore>>, record: &StoredResponse) {
    if let Some(store) = sessions
        && let Err(err) = store.put_stored_response(record).await
    {
        tracing::warn!(%err, id = %record.id, "failed to cache upstream response");
    }
}

/// `/v1/responses` routed to an upstream.
///
/// OpenAI upstreams receive a **native** `/responses` request (non-stream and
/// SSE both passed through verbatim, preserving `reasoning`, `background`,
/// `previous_response_id`, native tools and Responses SSE events); non-stream
/// response ids are cached locally with their provider so
/// `GET/DELETE /v1/responses/{id}` know where to route. Anthropic upstreams
/// (which have no `/responses` API) are still bridged through `/messages`.
#[allow(clippy::too_many_arguments)]
pub async fn responses(
    provider: &UpstreamProvider,
    req: &CreateResponse,
    upstream_model: &str,
    public_model: &str,
    default_max_tokens: u32,
    sessions: Option<&Arc<SessionStore>>,
) -> Response {
    if provider.kind == UpstreamKind::OpenAi {
        let body = responses_request_body(req, upstream_model);
        return match send_checked(provider, "/responses", body).await {
            Ok(resp) => {
                if is_sse(&resp) {
                    raw_sse_response(resp)
                } else {
                    match read_json(resp).await {
                        Ok(value) => {
                            if req.store.unwrap_or(true)
                                && let Some(id) = value.get("id").and_then(Value::as_str)
                            {
                                let record = StoredResponse {
                                    id: id.to_owned(),
                                    model: public_model.to_owned(),
                                    status: value
                                        .get("status")
                                        .and_then(Value::as_str)
                                        .unwrap_or("completed")
                                        .to_owned(),
                                    body: value.clone(),
                                    input_items: Value::Null,
                                    context_messages: Value::Null,
                                    provider: provider.name.clone(),
                                    upstream_id: id.to_owned(),
                                };
                                cache_response_record(sessions, &record).await;
                            }
                            axum::Json(value).into_response()
                        }
                        Err(err) => err.into_openai_response(),
                    }
                }
            }
            Err(err) => err.into_openai_response(),
        };
    }

    let chat_body = match translate::responses_to_chat(req, upstream_model, default_max_tokens) {
        Ok(body) => body,
        Err(message) => {
            return crate::api::errors::openai_error(
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                message,
                Some("input"),
                Some("invalid_parameter"),
            );
        }
    };
    let response_id = format!("resp_{}", bicycle_protocol::session::new_request_id());

    {
        let anthropic_body =
            match translate::chat_to_anthropic(&chat_body, upstream_model, default_max_tokens) {
                Ok(body) => body,
                Err(message) => {
                    return crate::api::errors::openai_error(
                        StatusCode::BAD_REQUEST,
                        "invalid_request_error",
                        message,
                        None,
                        Some("invalid_parameter"),
                    );
                }
            };
        match send_checked(provider, "/messages", anthropic_body).await {
            Ok(resp) => {
                if is_sse(&resp) {
                    let converter = translate::ChainConverter {
                        first: translate::AnthropicToChatStream::new(public_model, true),
                        second: translate::ChatToResponsesStream::new(&response_id, public_model),
                    };
                    if req.store.unwrap_or(true) {
                        let (input_items, context_pairs) =
                            bridge_input_items_and_context(&chat_body);
                        let record = StoredResponse {
                            id: response_id.clone(),
                            model: public_model.to_owned(),
                            status: "completed".into(),
                            body: Value::Null,
                            input_items,
                            context_messages: Value::Null,
                            provider: String::new(),
                            upstream_id: String::new(),
                        };
                        return stream_responses_bridge_cached(
                            Box::pin(resp.bytes_stream()),
                            converter,
                            sessions.cloned(),
                            record,
                            context_pairs,
                        );
                    }
                    stream_through(Box::pin(resp.bytes_stream()), converter)
                } else {
                    let converted = read_json(resp)
                        .await
                        .map_err(|err| err.to_string())
                        .and_then(|msg| {
                            translate::anthropic_to_chat_message(
                                &msg,
                                public_model,
                                bicycle_protocol::time::now_unix(),
                            )
                        })
                        .and_then(|chat| {
                            translate::chat_to_response(&chat, &response_id, public_model)
                                .map_err(|err| err.to_string())
                        });
                    match converted {
                        Ok(mut response) => {
                            response.instructions = req
                                .instructions
                                .clone()
                                .map(responses_wire::Instructions::Text);
                            if req.store.unwrap_or(true)
                                && let Ok(body) = serde_json::to_value(&response)
                            {
                                let (input_items, context_pairs) =
                                    bridge_input_items_and_context(&chat_body);
                                let reply = json_response_reply_text(&body);
                                let record = StoredResponse {
                                    id: response.id.clone(),
                                    model: public_model.to_owned(),
                                    status: body
                                        .get("status")
                                        .and_then(Value::as_str)
                                        .unwrap_or("completed")
                                        .to_owned(),
                                    body,
                                    input_items,
                                    context_messages: context_pairs_value(&context_pairs, &reply),
                                    // Cached locally: upstream has no /responses/{id}.
                                    provider: String::new(),
                                    upstream_id: String::new(),
                                };
                                cache_response_record(sessions, &record).await;
                            }
                            axum::Json(response).into_response()
                        }
                        Err(message) => {
                            UpstreamError::InvalidResponse(message).into_openai_response()
                        }
                    }
                }
            }
            Err(err) => err.into_openai_response(),
        }
    }
}

fn message_content_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        other => other.to_string(),
    }
}

/// Build Responses `input_items` and flattened `[role, content]` context pairs
/// from the bridged chat request messages (for local cache records).
fn bridge_input_items_and_context(chat_body: &Value) -> (Value, Vec<(String, String)>) {
    let mut items = Vec::new();
    let mut pairs = Vec::new();
    if let Some(messages) = chat_body.get("messages").and_then(Value::as_array) {
        for (index, msg) in messages.iter().enumerate() {
            let role = msg
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("user")
                .to_owned();
            let text = message_content_text(msg.get("content").unwrap_or(&Value::Null));
            let part_type = if role == "assistant" {
                "output_text"
            } else {
                "input_text"
            };
            items.push(json!({
                "type": "message",
                "id": format!("msg_in_{index}"),
                "role": role,
                "status": "completed",
                "content": [{"type": part_type, "text": text}],
            }));
            pairs.push((role, text));
        }
    }
    (Value::Array(items), pairs)
}

fn context_pairs_value(pairs: &[(String, String)], reply: &str) -> Value {
    let mut all: Vec<(&str, &str)> = pairs
        .iter()
        .map(|(role, content)| (role.as_str(), content.as_str()))
        .collect();
    if !reply.is_empty() {
        all.push(("assistant", reply));
    }
    serde_json::to_value(&all).unwrap_or(Value::Null)
}

/// Extract text / tool-call summary from a Responses `response` JSON body.
fn json_response_reply_text(body: &Value) -> String {
    let mut text = String::new();
    if let Some(output) = body.get("output").and_then(Value::as_array) {
        for item in output {
            match item.get("type").and_then(Value::as_str) {
                Some("message") => {
                    if let Some(parts) = item.get("content").and_then(Value::as_array) {
                        for part in parts {
                            if let Some(t) = part.get("text").and_then(Value::as_str) {
                                if !text.is_empty() {
                                    text.push('\n');
                                }
                                text.push_str(t);
                            }
                        }
                    }
                }
                Some("function_call") => {
                    let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                    let args = item
                        .get("arguments")
                        .and_then(Value::as_str)
                        .unwrap_or("{}");
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(&format!("[tool call {name} {args}]"));
                }
                _ => {}
            }
        }
    }
    text
}

/// Anthropic→Chat→Responses SSE bridge that passes converted events through
/// verbatim while caching the completed response locally (`provider: ""`) so
/// retrieve/delete/input_items work for bridged streams too.
fn stream_responses_bridge_cached<S>(
    mut stream: ByteStream,
    mut converter: S,
    sessions: Option<Arc<SessionStore>>,
    mut record: StoredResponse,
    context_pairs: Vec<(String, String)>,
) -> Response
where
    S: SseConverter + Send + 'static,
{
    let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(32);
    tokio::spawn(async move {
        let mut parser = SseParser::default();
        while let Some(item) = stream.next().await {
            let chunk = match item {
                Ok(chunk) => chunk,
                Err(err) => {
                    tracing::warn!(%err, "upstream SSE stream failed mid-flight");
                    let failed = converter.fail("upstream stream interrupted");
                    let _ = forward_bridge_frames(
                        failed,
                        &tx,
                        sessions.as_ref(),
                        &mut record,
                        &context_pairs,
                    )
                    .await;
                    return;
                }
            };
            for frame in parser.feed(&chunk) {
                let out = converter.push(frame);
                if !forward_bridge_frames(out, &tx, sessions.as_ref(), &mut record, &context_pairs)
                    .await
                {
                    return;
                }
            }
        }
        for frame in parser.flush() {
            let out = converter.push(frame);
            if !forward_bridge_frames(out, &tx, sessions.as_ref(), &mut record, &context_pairs)
                .await
            {
                return;
            }
        }
        let tail = converter.finish();
        let _ =
            forward_bridge_frames(tail, &tx, sessions.as_ref(), &mut record, &context_pairs).await;
    });

    Sse::new(ReceiverStream::new(rx))
        .keep_alive(KeepAlive::default())
        .into_response()
}

async fn forward_bridge_frames(
    out: Vec<SseFrame>,
    tx: &mpsc::Sender<Result<Event, Infallible>>,
    sessions: Option<&Arc<SessionStore>>,
    record: &mut StoredResponse,
    context_pairs: &[(String, String)],
) -> bool {
    let mut to_save = None;
    for frame in &out {
        if frame.event.as_deref() == Some("response.completed")
            && let Ok(event) = serde_json::from_str::<Value>(&frame.data)
        {
            let body = event.get("response").cloned().unwrap_or(event);
            record.status = body
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("completed")
                .to_owned();
            let reply = json_response_reply_text(&body);
            record.context_messages = context_pairs_value(context_pairs, &reply);
            record.body = body;
            to_save = Some(record.clone());
        }
    }
    if let Some(record) = to_save {
        cache_response_record(sessions, &record).await;
    }
    for frame in out {
        if tx.send(Ok(sse_event(frame))).await.is_err() {
            return false;
        }
    }
    true
}

/// Percent-encode a path segment (e.g. a `resp_…` id).
fn encode_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.as_bytes() {
        let ch = *byte as char;
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            out.push(ch);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn openai_get_request(provider: &UpstreamProvider, url: String) -> reqwest::RequestBuilder {
    let mut request = client().get(url);
    if let Some(key) = provider.api_key() {
        request = request.bearer_auth(key);
    }
    request
}

fn with_query(mut url: String, query: Option<&str>) -> String {
    if let Some(query) = query.filter(|q| !q.is_empty()) {
        url.push('?');
        url.push_str(query);
    }
    url
}

/// `GET /responses/{id}` on a native OpenAI upstream (`query` forwarded raw,
/// e.g. `stream=true`).
pub async fn responses_retrieve(
    provider: &UpstreamProvider,
    upstream_id: &str,
    query: Option<&str>,
) -> Response {
    let url = with_query(
        format!(
            "{}/responses/{}",
            api_root(&provider.base_url),
            encode_segment(upstream_id)
        ),
        query,
    );
    let request = openai_get_request(provider, url);
    match send_checked_builder(provider, request).await {
        Ok(resp) => passthrough_or_json(resp).await,
        Err(err) => err.into_openai_response(),
    }
}

/// `DELETE /responses/{id}` on a native OpenAI upstream.
pub async fn responses_delete(provider: &UpstreamProvider, upstream_id: &str) -> Response {
    let url = format!(
        "{}/responses/{}",
        api_root(&provider.base_url),
        encode_segment(upstream_id)
    );
    let mut request = client().delete(url);
    if let Some(key) = provider.api_key() {
        request = request.bearer_auth(key);
    }
    match send_checked_builder(provider, request).await {
        Ok(resp) => passthrough_or_json(resp).await,
        Err(err) => err.into_openai_response(),
    }
}

/// `POST /responses/{id}/cancel` on a native OpenAI upstream.
pub async fn responses_cancel(provider: &UpstreamProvider, upstream_id: &str) -> Response {
    let endpoint = format!("/responses/{}/cancel", encode_segment(upstream_id));
    match send_checked(provider, &endpoint, json!({})).await {
        Ok(resp) => passthrough_or_json(resp).await,
        Err(err) => err.into_openai_response(),
    }
}

/// `GET /responses/{id}/input_items` on a native OpenAI upstream (`query`
/// forwarded raw, e.g. `limit` / `after`).
pub async fn responses_input_items(
    provider: &UpstreamProvider,
    upstream_id: &str,
    query: Option<&str>,
) -> Response {
    let url = with_query(
        format!(
            "{}/responses/{}/input_items",
            api_root(&provider.base_url),
            encode_segment(upstream_id)
        ),
        query,
    );
    let request = openai_get_request(provider, url);
    match send_checked_builder(provider, request).await {
        Ok(resp) => passthrough_or_json(resp).await,
        Err(err) => err.into_openai_response(),
    }
}

/// `POST /responses/input_tokens` on a native OpenAI upstream.
pub async fn responses_input_tokens(provider: &UpstreamProvider, body: Value) -> Response {
    match send_checked(provider, "/responses/input_tokens", body).await {
        Ok(resp) => passthrough_or_json(resp).await,
        Err(err) => err.into_openai_response(),
    }
}

/// `/v1/completions` routed to an upstream: native passthrough to OpenAI
/// `/completions`, or chat-template wrapping on Anthropic upstreams.
pub async fn completions(
    provider: &UpstreamProvider,
    req: &CreateCompletionRequest,
    upstream_model: &str,
    public_model: &str,
    default_max_tokens: u32,
) -> Response {
    let prompt = bicycle_protocol::openai::prompt_single(&req.prompt).unwrap_or("");
    match provider.kind {
        UpstreamKind::OpenAi => {
            let mut body = serde_json::to_value(req).unwrap_or_else(|_| json!({}));
            body["model"] = Value::String(upstream_model.to_owned());
            body["stream"] = Value::Bool(openai::completion_is_streaming(req));
            match send_checked(provider, "/completions", body).await {
                Ok(resp) => passthrough_or_json(resp).await,
                Err(err) => err.into_openai_response(),
            }
        }
        UpstreamKind::Anthropic => {
            let body = json!({
                "model": upstream_model,
                "max_tokens": req.max_tokens.unwrap_or(default_max_tokens),
                "messages": [{ "role": "user", "content": prompt }],
                "temperature": req.temperature,
                "top_p": req.top_p,
                "stop": req.stop,
                "stream": openai::completion_is_streaming(req),
            });
            let anthropic_body =
                match translate::chat_to_anthropic(&body, upstream_model, default_max_tokens) {
                    Ok(body) => body,
                    Err(message) => {
                        return crate::api::errors::openai_error(
                            StatusCode::BAD_REQUEST,
                            "invalid_request_error",
                            message,
                            None,
                            Some("invalid_parameter"),
                        );
                    }
                };
            match send_checked(provider, "/messages", anthropic_body).await {
                Ok(resp) => {
                    if is_sse(&resp) {
                        let converter = translate::ChainConverter {
                            first: translate::AnthropicToChatStream::new(public_model, true),
                            second: ChatToLegacyCompletionsStream::new(
                                public_model,
                                openai::completion_include_usage(req),
                            ),
                        };
                        stream_through(Box::pin(resp.bytes_stream()), converter)
                    } else {
                        match read_json(resp).await.and_then(|msg| {
                            translate::anthropic_to_chat_message(
                                &msg,
                                public_model,
                                bicycle_protocol::time::now_unix(),
                            )
                            .map_err(UpstreamError::InvalidResponse)
                        }) {
                            Ok(chat) => axum::Json(chat_completion_to_text_completion(&chat))
                                .into_response(),
                            Err(err) => err.into_openai_response(),
                        }
                    }
                }
                Err(err) => err.into_openai_response(),
            }
        }
    }
}

fn chat_completion_to_text_completion(chat: &Value) -> Value {
    let text = chat
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let finish = chat
        .pointer("/choices/0/finish_reason")
        .and_then(Value::as_str)
        .unwrap_or("stop");
    let legacy_finish = if finish == "length" { "length" } else { "stop" };
    let id = chat.get("id").and_then(Value::as_str).unwrap_or("");
    json!({
        "id": id.replacen("chatcmpl-", "cmpl-", 1),
        "object": "text_completion",
        "created": chat.get("created").and_then(Value::as_u64).unwrap_or(0),
        "model": chat.get("model").cloned().unwrap_or(Value::String(String::new())),
        "choices": [{
            "text": text,
            "index": 0,
            "logprobs": null,
            "finish_reason": legacy_finish,
        }],
        "usage": chat.get("usage").cloned().unwrap_or_else(|| json!({ "prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0 })),
    })
}

/// Convert OpenAI chat completion chunks into legacy `text_completion` chunks.
struct ChatToLegacyCompletionsStream {
    public_model: String,
    include_usage: bool,
    id: String,
    created: u64,
    usage: Option<Value>,
    done: bool,
}

impl ChatToLegacyCompletionsStream {
    fn new(public_model: &str, include_usage: bool) -> Self {
        Self {
            public_model: public_model.to_owned(),
            include_usage,
            id: format!("cmpl-{}", bicycle_protocol::session::new_request_id()),
            created: bicycle_protocol::time::now_unix(),
            usage: None,
            done: false,
        }
    }
}

impl SseConverter for ChatToLegacyCompletionsStream {
    fn push(&mut self, frame: SseFrame) -> Vec<SseFrame> {
        if self.done {
            return Vec::new();
        }
        if frame.data == openai::SSE_DONE {
            return self.finish();
        }
        let Ok(value) = serde_json::from_str::<Value>(&frame.data) else {
            return Vec::new();
        };
        if let Some(usage) = value.get("usage").filter(|u| !u.is_null()) {
            self.usage = Some(usage.clone());
        }
        let mut out = Vec::new();
        if let Some(choice) = value.pointer("/choices/0") {
            let text = choice
                .pointer("/delta/content")
                .and_then(Value::as_str)
                .unwrap_or("");
            let finish = choice.get("finish_reason").and_then(Value::as_str);
            if !text.is_empty() || finish.is_some() {
                let legacy_finish = match finish {
                    None => Value::Null,
                    Some("length") => Value::String("length".into()),
                    Some(_) => Value::String("stop".into()),
                };
                out.push(SseFrame::data_only(
                    json!({
                        "id": self.id,
                        "object": "text_completion",
                        "created": self.created,
                        "model": self.public_model,
                        "choices": [{ "text": text, "index": 0, "logprobs": null, "finish_reason": legacy_finish }],
                    })
                    .to_string(),
                ));
            }
        }
        out
    }

    fn fail(&mut self, message: &str) -> Vec<SseFrame> {
        if self.done {
            return Vec::new();
        }
        self.done = true;
        vec![
            SseFrame::data_only(
                json!({ "error": { "message": message, "type": "server_error" } }).to_string(),
            ),
            SseFrame::data_only(openai::SSE_DONE),
        ]
    }

    fn finish(&mut self) -> Vec<SseFrame> {
        if self.done {
            return Vec::new();
        }
        self.done = true;
        let mut out = Vec::new();
        if self.include_usage
            && let Some(usage) = &self.usage
        {
            out.push(SseFrame::data_only(
                json!({
                    "id": self.id,
                    "object": "text_completion",
                    "created": self.created,
                    "model": self.public_model,
                    "choices": [],
                    "usage": usage,
                })
                .to_string(),
            ));
        }
        out.push(SseFrame::data_only(openai::SSE_DONE));
        out
    }
}

/// `/v1/embeddings` routed to an upstream (OpenAI-compatible upstreams only).
pub async fn embeddings(
    provider: &UpstreamProvider,
    req: &bicycle_protocol::openai::EmbeddingsRequest,
    upstream_model: &str,
) -> Response {
    if provider.kind != UpstreamKind::OpenAi {
        return crate::api::errors::openai_error(
            StatusCode::BAD_REQUEST,
            "invalid_request_error",
            format!(
                "Upstream {:?} uses Anthropic's API, which has no embeddings endpoint.",
                provider.name
            ),
            Some("model"),
            Some("not_supported"),
        );
    }
    let mut body = serde_json::to_value(req).unwrap_or_else(|_| json!({}));
    body["model"] = Value::String(upstream_model.to_owned());
    match send_checked(provider, "/embeddings", body).await {
        Ok(resp) => match read_json(resp).await {
            Ok(value) => axum::Json(value).into_response(),
            Err(err) => err.into_openai_response(),
        },
        Err(err) => err.into_openai_response(),
    }
}

/// `/v1/messages/count_tokens` relayed to an Anthropic upstream.
pub async fn count_tokens(
    provider: &UpstreamProvider,
    body: Value,
    upstream_model: &str,
    hints: Option<&AnthropicHeaderHints>,
) -> Response {
    let mut body = body;
    body["model"] = Value::String(upstream_model.to_owned());
    match send_checked_with_hints(provider, "/messages/count_tokens", body, hints).await {
        Ok(resp) => match resp.bytes().await {
            Ok(bytes) => (
                [(header::CONTENT_TYPE, "application/json")],
                Body::from(bytes),
            )
                .into_response(),
            Err(err) => UpstreamError::Transport(err.to_string()).into_anthropic_response(),
        },
        Err(err) => err.into_anthropic_response(),
    }
}

/// Relay a native (llama.cpp non-OAI) JSON POST to an exact upstream URL.
///
/// SSE responses are passed through byte-for-byte (the upstream native event
/// format is already llama-server's); JSON bodies are returned unchanged.
pub async fn native_post(
    provider: &UpstreamProvider,
    url: String,
    body: Value,
) -> axum::response::Response {
    let response =
        match send_checked_builder(provider, build_url_request(provider, url, body)).await {
            Ok(response) => response,
            Err(err) => return err.into_native_response(),
        };
    if is_sse(&response) {
        return (
            [
                (header::CONTENT_TYPE, "text/event-stream"),
                (header::CACHE_CONTROL, "no-cache"),
            ],
            Body::from_stream(response.bytes_stream()),
        )
            .into_response();
    }
    match read_json(response).await {
        Ok(value) => axum::Json(value).into_response(),
        Err(err) => (
            StatusCode::BAD_GATEWAY,
            axum::Json(json!({
                "error": {
                    "code": 502,
                    "message": err.to_string(),
                    "type": "server_error",
                }
            })),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(
        name: &str,
        models: &[&str],
        map: &[(&str, &str)],
        prefer: bool,
    ) -> UpstreamProvider {
        UpstreamProvider {
            name: name.to_owned(),
            kind: UpstreamKind::OpenAi,
            base_url: "http://127.0.0.1:9000/v1/".into(),
            api_key: Some(" literal-key ".into()),
            models: models.iter().map(|m| (*m).to_owned()).collect(),
            model_map: map
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            prefer,
            ..UpstreamProvider::default()
        }
    }

    #[test]
    fn exact_match_beats_wildcard_and_wildcard_order_is_stable() {
        let wildcard = provider("catch-all", &["*"], &[], false);
        let exact = provider("exact", &["gpt-x"], &[], false);
        let providers = vec![wildcard.clone(), exact.clone()];
        assert_eq!(
            match_upstream(&providers, "gpt-x").map(|p| p.name.as_str()),
            Some("exact")
        );
        assert_eq!(
            match_upstream(&providers, "other-model").map(|p| p.name.as_str()),
            Some("catch-all")
        );
        assert!(match_upstream(&[wildcard], "anything").is_some());
        assert!(match_upstream(&[], "anything").is_none());
    }

    #[test]
    fn model_map_and_api_root_normalization() {
        let p = provider("m", &["alias"], &[("alias", "real-upstream-id")], false);
        assert!(p.serves("alias"));
        assert!(p.serves_exact("alias"));
        assert!(!p.serves("other"));
        assert_eq!(p.upstream_model("alias"), "real-upstream-id");
        assert_eq!(p.upstream_model("unmapped"), "unmapped");
        assert_eq!(p.api_key().as_deref(), Some("literal-key"));
        assert_eq!(
            api_root("http://localhost:8000"),
            "http://localhost:8000/v1"
        );
        assert_eq!(
            api_root("http://localhost:8000/v1/"),
            "http://localhost:8000/v1"
        );
        assert_eq!(
            api_root(" https://api.anthropic.com/v1 "),
            "https://api.anthropic.com/v1"
        );
    }

    #[test]
    fn resolve_target_prefers_upstream_only_when_configured_or_not_local() {
        let dir = std::env::temp_dir().join(format!(
            "bicycle-upstream-unit-{}-{}",
            std::process::id(),
            bicycle_protocol::session::new_request_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let repo = ModelRepository::open(dir.clone()).unwrap();

        let local_only = provider("up", &["local"], &[], false);
        // Model absent from repo -> Upstream even when prefer=false.
        assert!(matches!(
            resolve_target(&[local_only], &repo, "local"),
            ModelTarget::Upstream(_)
        ));
        assert!(matches!(
            resolve_target(&[provider("up", &["x"], &[], false)], &repo, "missing"),
            ModelTarget::Unknown
        ));
        let _ = std::fs::remove_dir_all(dir);
    }
}
